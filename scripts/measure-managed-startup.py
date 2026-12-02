#!/usr/bin/env python3
"""Compare a release executable with its registered launcher in an isolated home."""
import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import tempfile
import time


COUNTERS = {
    "Linux": ("logicalReadBytes", "storageReadBytes", "maxRssKiB"),
    "Darwin": ("blockInputOperations", "maxRssKiB"),
    "Windows": ("readTransferBytes", "readOperations", "peakJobCommitKiB", "processes"),
}


def compile_probe(home, system):
    source = Path(__file__).resolve()
    if system == "Windows":
        source = source.with_name("measure-managed-startup-windows.c")
        probe = home / "probe.exe"
        if shutil.which("cl"):
            command = ["cl", "/nologo", "/O2", f"/Fe{probe}", source]
        else:
            command = ["cc", "-O2", "-municode", "-o", probe, source]
    else:
        source = source.with_suffix(".c")
        probe = home / "probe"
        command = ["cc", "-O2", "-o", probe, source]
    subprocess.run(command, cwd=home, stdout=subprocess.DEVNULL, check=True)
    return probe


def sample(probe, binary, env, counters):
    if probe is None:
        # spawn creates a fresh Darwin process. exec in the launcher preserves its PID
        # and lets wait4 charge both images to the same sample.
        actions = [(os.POSIX_SPAWN_OPEN, 1, os.devnull, os.O_WRONLY, 0)]
        start = time.perf_counter_ns()
        executable = os.fspath(binary)
        child = os.posix_spawn(executable, [executable, "-V"], env, file_actions=actions)
        _, status, usage = os.wait4(child, 0)
        elapsed = time.perf_counter_ns() - start
        if os.waitstatus_to_exitcode(status) != 0:
            raise ValueError(f"{binary} exited with wait status {status}")
        return {"wallMs": elapsed / 1e6, "blockInputOperations": usage.ru_inblock,
                "maxRssKiB": usage.ru_maxrss // 1024}
    fields = subprocess.check_output([probe, binary], env=env, text=True, timeout=60).split()
    wall_ns, *values = map(int, fields)
    if len(values) != len(counters):
        raise ValueError(f"unexpected sampler output: {fields}")
    return {"wallMs": wall_ns / 1e6, **dict(zip(counters, values))}


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as file:
        for chunk in iter(lambda: file.read(64 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def measure(binary, home, repetitions, cache):
    env = {**os.environ, "HOME": str(home), "XDG_DATA_HOME": str(home / "data"),
           "CODEX_USAGE_MONIT_STATE_DIR": str(home / "state"),
           "CODEX_USAGE_MONIT_CONFIG_DIR": str(home / "config"),
           "CODEX_USAGE_MONIT_CACHE_DIR": str(home / "cache")}
    system = platform.system()
    if system == "Windows":
        env.update(LOCALAPPDATA=str(home / "data"), USERPROFILE=str(home))
    probe = None if system == "Darwin" else compile_probe(home, system)
    counters = COUNTERS[system]
    digest = sha256(binary)

    def output(path, *args):
        return subprocess.check_output([path, *args], env=env, encoding="utf-8").strip()

    # Mirror tests/update_cli.rs. Use the actual immutable installation and registration
    # format without running a service manager or changing the caller's installation.
    direct = Path(output(binary, "remote-agent", "install", "--sha256", digest)).resolve()
    if not any(home.samefile(parent) for parent in direct.parents):
        raise ValueError(f"installation escaped the temporary home: {direct}")
    selected = json.loads((direct.parent / "build.json").read_text())
    entry = home / "bin" / direct.name
    entry.parent.mkdir()
    shutil.copy2(direct, entry)
    registration = direct.parents[2] / "installation.json"
    # Rust's canonical Windows path includes its verbatim prefix.
    launcher_path = json.loads(output(entry, "update", "status", "--format", "json"))["executable"]
    registration.write_text(json.dumps({"schemaVersion": 1, "executable": launcher_path,
                                        "launcherSha256": digest, "selected": selected}))
    registration.chmod(0o600)
    dispatched = json.loads(output(entry, "update", "status", "--format", "json"))["executable"]
    if (any(sha256(path) != digest for path in (entry, direct))
            or selected["sha256"] != digest or not direct.samefile(dispatched)):
        raise ValueError("registered launcher did not dispatch to the measured immutable binary")
    paths = {"direct": direct, "managed": entry}
    version = output(direct, "-V")
    for path in paths.values():
        if output(path, "-V") != version:
            raise ValueError("executables report different versions")
        for _ in range(3):
            sample(probe, path, env, counters)
    runs = {key: [] for key in paths}
    for index in range(repetitions):
        order = list(paths) if index % 2 == 0 else list(reversed(paths))
        for key in order:
            if cache == "evict-executables":
                # Request eviction for the two private copies only. Filesystem and
                # lower storage caches may retain data; storageReadBytes records the outcome.
                for path in paths.values():
                    with path.open("rb") as file:
                        os.fsync(file.fileno())
                        os.posix_fadvise(file.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
            observation = sample(probe, paths[key], env, counters)
            if system == "Windows" and observation["processes"] != (2 if key == "managed" else 1):
                raise ValueError(f"unexpected Windows {key} process count: {observation}")
            runs[key].append(observation)
    summary = {}
    for key, samples in runs.items():
        summary[key] = {}
        for metric in samples[0]:
            values = sorted(row[metric] for row in samples)
            summary[key][metric] = {"p50": statistics.median(values),
                                    "p95": values[math.ceil(0.95 * len(values)) - 1]}
    return {"platform": platform.platform(), "architecture": platform.machine(),
            "target": selected["target"], "version": version, "sha256": digest,
            "buildId": selected["buildId"], "sizeBytes": binary.stat().st_size,
            "cache": cache, "repetitions": repetitions, "summary": summary, "samples": runs}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="binary built with cargo build --release --locked")
    parser.add_argument("--repetitions", type=int, default=31)
    parser.add_argument("--cache", choices=["warm", "evict-executables"], default="warm")
    args = parser.parse_args()
    if platform.system() not in COUNTERS:
        parser.error("requires Linux, macOS or Windows")
    if platform.system() == "Linux" and not Path("/proc/self/io").is_file():
        parser.error("requires Linux procfs process I/O counters")
    if args.cache == "evict-executables" and platform.system() != "Linux":
        parser.error("--cache evict-executables requires Linux posix_fadvise")
    if args.repetitions < 1:
        parser.error("--repetitions must be positive")
    with tempfile.TemporaryDirectory(prefix="monit-startup-") as home:
        print(json.dumps(measure(args.binary.resolve(), Path(home).resolve(), args.repetitions, args.cache),
                         indent=2))


if __name__ == "__main__":
    main()
