#!/usr/bin/env python3
"""Compare a Linux release executable with its registered launcher in an isolated home."""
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


def sample(probe, binary, env):
    fields = subprocess.check_output([probe, binary], env=env, text=True).split()
    wall_ns, logical, physical, rss = map(int, fields)
    return {"wallMs": wall_ns / 1e6, "logicalReadBytes": logical,
            "storageReadBytes": physical, "maxRssKiB": rss}


def measure(binary, home, repetitions, cache):
    env = {**os.environ, "HOME": str(home), "XDG_DATA_HOME": str(home / "data"),
           "CODEX_USAGE_MONIT_STATE_DIR": str(home / "state"),
           "CODEX_USAGE_MONIT_CONFIG_DIR": str(home / "config"),
           "CODEX_USAGE_MONIT_CACHE_DIR": str(home / "cache")}
    probe = home / "probe"
    subprocess.run(["cc", "-O2", "-o", probe, Path(__file__).with_suffix(".c")], check=True)
    with binary.open("rb") as file:
        digest = hashlib.file_digest(file, "sha256").hexdigest()

    def output(path, *args):
        return subprocess.check_output([path, *args], env=env, text=True).strip()

    # Mirror tests/update_cli.rs. Use the actual immutable installation and registration
    # format without running a service manager or changing the caller's installation.
    direct = Path(output(binary, "remote-agent", "install", "--sha256", digest))
    if not direct.is_relative_to(home):
        raise ValueError(f"installation escaped the temporary home: {direct}")
    selected = json.loads((direct.parent / "build.json").read_text())
    entry = home / "bin/codex-usage-monit"
    entry.parent.mkdir()
    shutil.copy2(direct, entry)
    registration = direct.parents[2] / "installation.json"
    registration.write_text(json.dumps({"schemaVersion": 1, "executable": str(entry),
                                        "launcherSha256": digest, "selected": selected}))
    registration.chmod(0o600)
    if selected["sha256"] != digest or json.loads(output(entry, "update", "status", "--format", "json"))["executable"] != str(direct):
        raise ValueError("registered launcher did not dispatch to the measured immutable binary")
    paths = {"direct": direct, "managed": entry}
    version = output(direct, "-V")
    for path in paths.values():
        if output(path, "-V") != version:
            raise ValueError("executables report different versions")
        for _ in range(3):
            sample(probe, path, env)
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
            runs[key].append(sample(probe, paths[key], env))
    summary = {}
    for key, samples in runs.items():
        summary[key] = {}
        for metric in samples[0]:
            values = sorted(row[metric] for row in samples)
            summary[key][metric] = {"p50": statistics.median(values),
                                    "p95": values[math.ceil(0.95 * len(values)) - 1]}
    return {"platform": platform.platform(), "version": version, "sha256": digest,
            "buildId": selected["buildId"], "sizeBytes": binary.stat().st_size,
            "cache": cache, "summary": summary, "samples": runs}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="binary built with cargo build --release --locked")
    parser.add_argument("--repetitions", type=int, default=31)
    parser.add_argument("--cache", choices=["warm", "evict-executables"], default="warm")
    args = parser.parse_args()
    if platform.system() != "Linux" or not Path("/proc/self/io").is_file():
        parser.error("requires Linux procfs process I/O counters")
    if args.repetitions < 1:
        parser.error("--repetitions must be positive")
    with tempfile.TemporaryDirectory(prefix="monit-startup-") as home:
        print(json.dumps(measure(args.binary.resolve(), Path(home).resolve(), args.repetitions, args.cache),
                         indent=2))


if __name__ == "__main__":
    main()
