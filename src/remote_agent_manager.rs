//! Stable bootstrap discovery and explicit, version-isolated agent deployment.
//! This is deliberately independent from the framed data protocol. It does not
//! negotiate or translate older data protocols.

use crate::release::preparation::{
    AgentManifest, LAYOUT, LocalStaging, MAX_INFO, TIMEOUT, nonce, preparation_script,
    safe_diagnostic, successful, verify_match,
};
use crate::release::{BuildIdentity, checksum};
use crate::remote_transport::{SSH_OPTIONS, SshCommandEnvironment};
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

#[cfg(test)]
type CommandRunner<'a> = &'a dyn Fn(&Command) -> Result<Output>;

pub(crate) struct AgentConnection<'a> {
    host: &'a str,
    environment: &'a SshCommandEnvironment,
    deadline: Instant,
    #[cfg(test)]
    runner: Option<CommandRunner<'a>>,
}

impl<'a> AgentConnection<'a> {
    pub fn new(host: &'a str, environment: &'a SshCommandEnvironment) -> Result<Self> {
        crate::remotes_config::validate_remote_host_input("agent", host, "codex-usage-monit")
            .map_err(anyhow::Error::msg)?;
        ensure!(
            host.bytes()
                .all(|byte| byte.is_ascii_alphanumeric()
                    || matches!(byte, b'.' | b'_' | b'-' | b'@')),
            "agent_host_invalid: deployment requires an ASCII SSH alias containing only letters, digits, '.', '_', '-' or '@'"
        );
        Ok(Self {
            host,
            environment,
            deadline: Instant::now() + TIMEOUT,
            #[cfg(test)]
            runner: None,
        })
    }

    fn output(&self, command: &mut Command, timeout: Duration, limit: usize) -> Result<Output> {
        self.output_with_stdin(command, timeout, limit, Stdio::null())
    }

    fn output_with_stdin(
        &self,
        command: &mut Command,
        timeout: Duration,
        limit: usize,
        stdin: Stdio,
    ) -> Result<Output> {
        let remaining = self
            .deadline
            .saturating_duration_since(Instant::now())
            .min(timeout);
        ensure!(
            !remaining.is_zero(),
            "agent_operation_timeout: exceeded five-minute operation budget"
        );
        self.environment.apply(command);
        #[cfg(test)]
        if let Some(runner) = self.runner {
            return runner(command);
        }
        crate::bounded_process::output_cancellable_with_stdin(
            command,
            remaining,
            limit,
            stdin,
            || self.environment.cancellation_requested(),
        )
        .context("agent_command_failed")
    }

    fn ssh(&self, script: &str) -> Result<Output> {
        let mut command = Command::new(self.environment.resolve_program()?);
        command
            .args(SSH_OPTIONS)
            .arg("--")
            .arg(self.host)
            .arg(script);
        self.output(&mut command, Duration::from_secs(45), MAX_INFO)
    }

    /// The same target-machine updater is used by local CLI and remote TUI.
    pub fn update_node(
        &self,
        installed: &str,
        scope: crate::update::UpdateScope,
        adopt: bool,
        allow_dev_build: bool,
    ) -> Result<crate::update::UpdateReport> {
        crate::remotes_config::validate_agent_executable(installed).map_err(anyhow::Error::msg)?;
        let scope_name = match scope {
            crate::update::UpdateScope::Sync => "sync",
            crate::update::UpdateScope::Node => "node",
        };
        let mut args = vec!["update", "apply", "--scope", scope_name, "--format", "json"];
        if adopt {
            args.push("--adopt");
        }
        if allow_dev_build {
            args.push("--allow-dev-build");
        }
        let mut command = Command::new(self.environment.resolve_program()?);
        command.args(SSH_OPTIONS).arg("--").arg(self.host).arg(
            crate::remote_transport::remote_executable_command(installed, &args)?,
        );
        let output = self.output(&mut command, Duration::from_secs(240), MAX_INFO)?;
        // Partial results are structured so the caller can preserve a completed
        // service replacement even if CLI activation still needs attention.
        if !matches!(output.status.code(), Some(0..=2)) || output.stdout.is_empty() {
            successful(&output, "agent_node_update_failed")?;
        }
        let report: crate::update::UpdateReport = serde_json::from_slice(&output.stdout)
            .context("agent_node_update_invalid: invalid update result")?;
        // A visible PowerShell sole invocation normalizes native partial exit 2
        // to SSH exit 1. Interpret that only for this explicit Windows wrapper
        // and a parsed partial report; retain the actual process status above.
        let validation_exit_code = if crate::remote_transport::is_windows_executable_path(installed)
            && output.status.code() == Some(1)
            && report.outcome == "partial"
        {
            Some(2)
        } else {
            output.status.code()
        };
        crate::update::validate_apply_report(
            &report,
            &BuildIdentity::local(),
            Path::new(installed),
            scope,
            validation_exit_code,
        )?;
        Ok(report)
    }

    pub fn inspect(&self, executable: &str, sha256: bool) -> Result<Option<BuildIdentity>> {
        crate::remotes_config::validate_agent_executable(executable).map_err(anyhow::Error::msg)?;
        let mut args = vec!["remote-agent", "info"];
        if sha256 {
            args.push("--sha256");
        }
        let output = self.ssh(&crate::remote_transport::remote_executable_command(
            executable, &args,
        )?)?;
        if !output.status.success() {
            let diagnostic = safe_diagnostic(&output.stderr);
            if output.status.code() != Some(255)
                && (output.status.code() == Some(127)
                    || diagnostic.contains("unrecognized subcommand")
                    || diagnostic.contains("unexpected argument 'info'")
                    || diagnostic.contains("not recognized")
                    || diagnostic.contains("command not found")
                    || diagnostic.contains("No such file or directory"))
            {
                return Ok(None);
            }
            bail!(
                "agent_discovery_failed: SSH exit {:?}: {diagnostic}",
                output.status.code()
            );
        }
        let info: BuildIdentity = serde_json::from_slice(&output.stdout)
            .context("agent_info_invalid: expected bootstrap JSON (check shell startup output)")?;
        info.validate()?;
        Ok(Some(info))
    }

    fn target(&self, executable: &str) -> Result<String> {
        if let Some(info) = self.inspect(executable, false)? {
            // Linux release agents are static musl binaries even when the
            // existing installation came from a native GNU development build.
            return Ok(info.target.replace("-linux-gnu", "-linux-musl"));
        }
        let output = self.ssh("uname -s -m")?;
        if output.status.success() {
            return target_from_uname(&String::from_utf8_lossy(&output.stdout));
        }
        ensure!(
            output.status.code() != Some(255),
            "agent_platform_failed: {}",
            safe_diagnostic(&output.stderr)
        );
        // Fixed dollar-free code passes unchanged through cmd and PowerShell.
        let output = self.ssh(&powershell("[Console]::Write([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString())"))?;
        ensure!(
            output.status.success(),
            "agent_platform_failed: {}",
            safe_diagnostic(&output.stderr)
        );
        ensure!(
            String::from_utf8_lossy(&output.stdout).trim() == "X64",
            "agent_target_unsupported: Windows agent currently requires x64"
        );
        Ok("x86_64-pc-windows-msvc".into())
    }

    /// Official mode downloads directly on the SSH host. No local artifact,
    /// environment override, current-executable copy or upload fallback exists.
    pub fn deploy(&self, executable: &str) -> Result<String> {
        let target = self.target(executable)?;
        let mut required = BuildIdentity::local();
        required.target = target;
        let stage = format!(".codex-usage-monit-release-{}", nonce()?);
        let windows = required.target.contains("windows");
        let candidate = if windows {
            format!(".\\{stage}\\agent.exe")
        } else {
            format!("./{stage}/agent")
        };
        let mut prepared = false;
        let result = (|| {
            let local = LocalStaging::new()?;
            let input_path = local.0.join("bootstrap");
            let script = release_script(&required, &stage)?;
            LAYOUT.write_atomically(&input_path, script.as_bytes())?;
            let output = if windows {
                self.prepare_windows_release(&script, &input_path)?
            } else {
                let mut command = Command::new(self.environment.resolve_program()?);
                command
                    .args(SSH_OPTIONS)
                    .arg("--")
                    .arg(self.host)
                    .arg("python3 -");
                self.output_with_stdin(
                    &mut command,
                    TIMEOUT,
                    MAX_INFO,
                    Stdio::from(fs::File::open(input_path)?),
                )?
            };
            successful(&output, "agent_release_prepare_failed")?;
            prepared = true;
            let manifest: AgentManifest = serde_json::from_slice(&output.stdout)
                .context("agent_release_invalid: remote bootstrap returned invalid metadata")?;
            validate_manifest(&manifest, &required.target)?;
            if !output.stderr.is_empty() {
                eprintln!("warning: {}", safe_diagnostic(&output.stderr));
            }
            self.install_candidate(&candidate, &required, &manifest.sha256)
        })();
        let cleanup = if windows {
            windows_stage_cleanup(&stage, &["agent.exe", "manifest.json"])
        } else {
            format!(
                "if [ -d ./{stage} ]; then rm -f ./{stage}/agent ./{stage}/manifest.json && rmdir ./{stage}; fi"
            )
        };
        if prepared
            && self
                .ssh(&cleanup)
                .and_then(|output| successful(&output, "agent_release_cleanup_failed"))
                .is_err()
        {
            eprintln!(
                "warning: agent_release_cleanup_failed: staging directory {stage} may remain on the remote host"
            );
        }
        result
    }

    fn prepare_windows_release(&self, script: &str, input: &Path) -> Result<Output> {
        let stage = format!(".codex-usage-monit-bootstrap-{}", nonce()?);
        let mut receive = Command::new(self.environment.resolve_program()?);
        receive
            .args(SSH_OPTIONS)
            .arg("--")
            .arg(self.host)
            .arg(windows_bootstrap_receiver(&stage, script)?);
        let received = self.output_with_stdin(
            &mut receive,
            Duration::from_secs(30),
            MAX_INFO,
            Stdio::from(fs::File::open(input)?),
        )?;
        // A failed receiver owns its own cleanup. Do not delete a preexisting
        // stage when it refused to create one.
        successful(&received, "agent_bootstrap_receive_failed")?;
        let result = (|| {
            ensure!(
                received.stdout.is_empty(),
                "agent_bootstrap_receive_invalid: unexpected stdout (check shell startup output)"
            );
            let mut execute = Command::new(self.environment.resolve_program()?);
            execute
                .args(SSH_OPTIONS)
                .arg("--")
                .arg(self.host)
                .arg(windows_bootstrap_file(&stage));
            self.output(&mut execute, TIMEOUT, MAX_INFO)
        })();
        if self
            .ssh(&windows_stage_cleanup(&stage, &["bootstrap.ps1"]))
            .and_then(|output| successful(&output, "agent_bootstrap_cleanup_failed"))
            .is_err()
        {
            eprintln!(
                "warning: agent_bootstrap_cleanup_failed: private staging directory {stage} may remain on the remote host"
            );
        }
        result
    }

    /// Explicit development-only upload. The operator trusts the supplied
    /// local build; matching metadata/checksums are not publisher authentication.
    pub fn deploy_dev(&self, executable: &str, bundle: &Path) -> Result<String> {
        let target = self.target(executable)?;
        let staging = LocalStaging::new()?;
        let (path, digest) = self.artifact(&target, bundle, &staging.0)?;
        let mut required = BuildIdentity::local();
        required.target = target.clone();
        let upload = format!(
            ".codex-usage-monit-upload-{}{}",
            nonce()?,
            if target.contains("windows") {
                ".exe"
            } else {
                ".bin"
            }
        );
        let result = (|| {
            let ssh = self.environment.resolve_program()?;
            let scp = ssh.with_file_name(if cfg!(windows) { "scp.exe" } else { "scp" });
            let mut command = Command::new(scp);
            command
                .arg("-q")
                .args(&SSH_OPTIONS[1..])
                .arg("--")
                .arg(&path)
                .arg(format!("{}:{upload}", self.host));
            let output = self.output(&mut command, Duration::from_secs(180), MAX_INFO)?;
            successful(&output, "agent_upload_failed")?;
            if !target.contains("windows") {
                successful(
                    &self.ssh(&format!("chmod 700 ./{upload}"))?,
                    "agent_upload_failed",
                )?;
            }
            let candidate = if target.contains("windows") {
                format!(".\\{upload}")
            } else {
                format!("./{upload}")
            };
            self.install_candidate(&candidate, &required, &digest)
        })();
        // Remove only this operation's unpredictable staging file. A failed
        // cleanup must not hide the primary error; no recursive deletion.
        let cleanup = if target.contains("windows") {
            powershell(&format!(
                "Set-Variable -Name ErrorActionPreference -Value Stop; [IO.File]::Delete('./{upload}')"
            ))
        } else {
            format!("rm -f ./{upload}")
        };
        if self
            .ssh(&cleanup)
            .and_then(|output| successful(&output, "agent_upload_cleanup_failed"))
            .is_err()
        {
            eprintln!(
                "warning: agent_upload_cleanup_failed: staging file {upload} may remain in the remote SSH working directory"
            );
        }
        result
    }

    fn install_candidate(
        &self,
        candidate: &str,
        required: &BuildIdentity,
        digest: &str,
    ) -> Result<String> {
        let output = self.ssh(&crate::remote_transport::remote_executable_command(
            candidate,
            &["remote-agent", "install", "--sha256", digest],
        )?)?;
        successful(&output, "agent_install_failed")?;
        let installed = String::from_utf8(output.stdout)
            .context("agent_install_invalid: installation path is not UTF-8")?
            .trim()
            .to_owned();
        crate::remotes_config::validate_agent_executable(&installed).map_err(anyhow::Error::msg)?;
        ensure!(
            installed.starts_with('/')
                || installed.starts_with(r"\\")
                || (installed.as_bytes().get(1) == Some(&b':')
                    && matches!(installed.as_bytes().get(2), Some(b'/' | b'\\'))),
            "agent_install_invalid: updater must return an absolute executable path"
        );
        let actual = self
            .inspect(&installed, true)?
            .context("agent_verification_failed: installed agent has no bootstrap metadata")?;
        verify_match(&actual, required, digest)?;
        Ok(installed)
    }

    fn artifact(
        &self,
        target: &str,
        directory: &Path,
        staging: &Path,
    ) -> Result<(PathBuf, String)> {
        let mut expected = BuildIdentity::local();
        expected.target = target.to_owned();
        let bytes = crate::release::read_bundle_binary(directory, &expected)?;
        let digest = checksum(&bytes);
        let path = staging.join("verified-agent.bin");
        LAYOUT.write_atomically(&path, &bytes)?;
        Ok((path, digest))
    }
}

fn release_script(required: &BuildIdentity, stage: &str) -> Result<String> {
    preparation_script(
        &serde_json::to_value(required)?,
        stage,
        required.target.contains("windows"),
    )
}

fn powershell(script: &str) -> String {
    // Only fixed templates and generated ASCII nonce paths reach this helper.
    // Dollar/backtick expansion by an outer PowerShell shell would change code.
    assert!(!script.contains(['$', '`', '"', '\r', '\n']));
    format!("powershell.exe -NoProfile -NonInteractive -Command \"{script}\"")
}
fn windows_bootstrap_receiver(stage: &str, script: &str) -> Result<String> {
    const MAX_SCRIPT: usize = 64 * 1024;
    ensure!(
        script.len() <= MAX_SCRIPT,
        "agent_bootstrap_input_too_large"
    );
    ensure!(
        stage
            .strip_prefix(".codex-usage-monit-bootstrap-")
            .is_some_and(
                |suffix| suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit())
            ),
        "agent_bootstrap_stage_invalid"
    );
    let receiver = include_str!("remote_agent_manager/bootstrap_receiver.ps1")
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join(" ")
        .replace("__STAGE__", stage)
        .replace("__LIMIT__", &(MAX_SCRIPT + 1).to_string())
        .replace("__SHA256__", &checksum(script.as_bytes()));
    Ok(powershell(&receiver))
}
fn windows_bootstrap_file(stage: &str) -> String {
    format!("powershell.exe -NoProfile -NonInteractive -File .\\{stage}\\bootstrap.ps1")
}
fn windows_stage_cleanup(stage: &str, files: &[&str]) -> String {
    let deletes = files
        .iter()
        .map(|file| format!("[IO.File]::Delete('./{stage}/{file}'); "))
        .collect::<String>();
    powershell(&format!(
        "Set-Variable -Name ErrorActionPreference -Value Stop; if ([IO.Directory]::Exists('./{stage}')) {{ if (([IO.File]::GetAttributes('./{stage}') -band [IO.FileAttributes]::ReparsePoint) -ne 0) {{ throw 'agent_stage_cleanup_reparse_point' }}; {deletes}[IO.Directory]::Delete([IO.Path]::GetFullPath('./{stage}'),[bool]0) }}"
    ))
}
fn target_from_uname(text: &str) -> Result<String> {
    match text.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["Darwin", "arm64" | "aarch64"] => Ok("aarch64-apple-darwin".into()),
        ["Darwin", "x86_64"] => Ok("x86_64-apple-darwin".into()),
        ["Linux", "aarch64" | "arm64"] => Ok("aarch64-unknown-linux-musl".into()),
        ["Linux", "x86_64"] => Ok("x86_64-unknown-linux-musl".into()),
        [system, "x86_64"]
            if system.starts_with("MINGW")
                || system.starts_with("MSYS")
                || system.starts_with("CYGWIN") =>
        {
            Ok("x86_64-pc-windows-msvc".into())
        }
        _ => bail!("agent_target_unsupported: unsupported uname OS/architecture"),
    }
}
fn validate_manifest(manifest: &AgentManifest, target: &str) -> Result<()> {
    manifest.agent.validate()?;
    ensure!(
        manifest.matches_artifact(target),
        "agent_manifest_invalid: invalid artifact metadata"
    );
    let mut required = BuildIdentity::local();
    required.target = target.into();
    ensure!(
        manifest.agent.same_build(&required),
        "agent_artifact_mismatch: artifact {} does not match required {}. Build/package the same source; old protocol compatibility is intentionally unavailable",
        manifest.agent.summary(),
        required.summary()
    );
    Ok(())
}
#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    #[cfg(windows)]
    use crate::release::preparation::windows_script_bytes;
    use crate::release::{TARGETS, artifact_name};
    use crate::time::UtcTimestamp;
    use crate::update::acquire::read_local_bundle;

    fn output(code: u32, stdout: &[u8], stderr: &[u8]) -> Output {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        Output {
            status: std::process::ExitStatus::from_raw({
                #[cfg(windows)]
                {
                    code
                }
                #[cfg(unix)]
                {
                    (code as i32) << 8
                }
            }),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    fn fixture_remote_command(command: &Command) -> String {
        let remote = command
            .get_args()
            .last()
            .expect("SSH fixture must have a remote command")
            .to_str()
            .unwrap();
        assert!(!remote.contains("-EncodedCommand"));
        assert!(!remote.to_ascii_lowercase().contains("scriptblock"));
        remote.into()
    }

    fn fixture_calls_agent(remote: &str, arguments: &[&str]) -> bool {
        remote.contains(&arguments.join(" "))
            || remote.contains(
                &arguments
                    .iter()
                    .map(|argument| format!("'{argument}'"))
                    .collect::<Vec<_>>()
                    .join(" "),
            )
    }

    fn release_fixture_identity() -> BuildIdentity {
        let mut info = BuildIdentity::local();
        // These fixtures model an eligible remote release, independently of
        // the test runner. Native Windows ARM64 builds are not release assets.
        info.target = if cfg!(windows) {
            "x86_64-pc-windows-msvc".into()
        } else {
            info.target.replace("-linux-gnu", "-linux-musl")
        };
        assert!(TARGETS.contains(&info.target.as_str()));
        info
    }

    fn manifest(bytes: &[u8]) -> AgentManifest {
        let info = release_fixture_identity();
        AgentManifest {
            schema_version: 1,
            file: artifact_name(&info.target),
            agent: info,
            size: bytes.len() as u64,
            sha256: checksum(bytes),
        }
    }

    fn managed_executable(info: &BuildIdentity, digest: &str) -> String {
        format!(
            "{}/versions/{}-{}/codex-usage-monit{}",
            if info.target.contains("windows") {
                "C:/managed"
            } else {
                "/tmp/managed"
            },
            info.version,
            digest,
            if info.target.contains("windows") {
                ".exe"
            } else {
                ""
            }
        )
    }

    fn manifest_name(_: &str) -> String {
        "release-manifest.json".into()
    }

    fn bundle_payload(data: &AgentManifest, binary: &[u8]) -> Vec<u8> {
        if data.agent.target.contains("windows") {
            return binary.to_vec();
        }
        use std::io::Write;
        let padded_size = binary.len().div_ceil(512) * 512;
        let mut tar = vec![0; 512 + padded_size + 1024];
        tar[..17].copy_from_slice(b"codex-usage-monit");
        tar[124..136].copy_from_slice(format!("{:011o}\0", binary.len()).as_bytes());
        tar[156] = b'0';
        tar[148..156].fill(b' ');
        let sum: u64 = tar[..512].iter().map(|b| u64::from(*b)).sum();
        tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar[512..512 + binary.len()].copy_from_slice(binary);
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        gzip.finish().unwrap()
    }

    fn write_bundle(directory: &Path, binary: &[u8]) -> AgentManifest {
        let data = manifest(binary);
        let payload = bundle_payload(&data, binary);
        let mut metadata = release_manifest(&data);
        metadata["artifacts"][0]["size"] = serde_json::json!(payload.len());
        metadata["artifacts"][0]["sha256"] = serde_json::json!(checksum(&payload));
        fs::write(directory.join(&data.file), payload).unwrap();
        fs::write(
            directory.join("release-manifest.json"),
            serde_json::to_vec(&metadata).unwrap(),
        )
        .unwrap();
        data
    }

    fn release_manifest(data: &AgentManifest) -> serde_json::Value {
        serde_json::json!({"schemaVersion":1,"product":data.agent.product,"version":data.agent.version,
            "buildId":data.agent.build_id,"protocolVersion":data.agent.protocol_version,
            "artifacts":[{"target":data.agent.target,"file":data.file,"size":data.size,"sha256":data.sha256,
                "binarySize":data.size,"binarySha256":data.sha256}]})
    }

    #[test]
    fn recorder_upgrade_requires_matching_build_and_history_readiness() {
        let environment = SshCommandEnvironment::default();
        for case in [
            "ready",
            "disabled",
            "not_installed",
            "wrong_build",
            "no_heartbeat",
            "wrong_enabled",
            "command_failed",
        ] {
            let mut report = crate::service::ServiceUpgradeReport {
                outcome: "ready".into(),
                build_id: BuildIdentity::local().build_id,
                enabled: true,
                pid: Some(123),
                last_history_heartbeat: Some(UtcTimestamp::now()),
                diagnostic: None,
            };
            match case {
                "disabled" | "not_installed" => {
                    report.outcome = case.into();
                    report.enabled = false;
                    report.pid = None;
                    report.last_history_heartbeat = None;
                }
                "wrong_build" => report.build_id = "0".repeat(64),
                "no_heartbeat" => report.last_history_heartbeat = None,
                "wrong_enabled" => report.enabled = false,
                _ => {}
            }
            let report = crate::update::UpdateReport {
                schema_version: 1,
                outcome: "complete".into(),
                build_id: BuildIdentity::local().build_id,
                version: BuildIdentity::local().version,
                executable: PathBuf::from("managed-agent"),
                scope: crate::update::UpdateScope::Sync,
                recorder: report,
                cli: crate::update::CliUpdateReport {
                    outcome: "not_requested".into(),
                    executable: None,
                    resolved_executable: None,
                    shadowed: false,
                    diagnostic: None,
                },
                diagnostic: None,
            };
            let runner = |command: &Command| {
                let arguments = command
                    .get_args()
                    .map(|v| v.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    arguments.contains("managed-agent update apply --scope sync --format json")
                );
                assert!(arguments.contains("StrictHostKeyChecking=yes"));
                Ok(output(
                    if case == "command_failed" { 1 } else { 0 },
                    &serde_json::to_vec(&report).unwrap(),
                    b"service upgrade diagnostic",
                ))
            };
            let mut connection = AgentConnection::new("local-test", &environment).unwrap();
            connection.runner = Some(&runner);
            assert_eq!(
                connection
                    .update_node(
                        "managed-agent",
                        crate::update::UpdateScope::Sync,
                        false,
                        false
                    )
                    .is_ok(),
                matches!(case, "ready" | "disabled" | "not_installed"),
                "{case}"
            );
        }
    }

    fn update_report(
        scope: crate::update::UpdateScope,
        installed: &str,
    ) -> crate::update::UpdateReport {
        let local = BuildIdentity::local();
        crate::update::UpdateReport {
            schema_version: 1,
            outcome: "complete".into(),
            build_id: local.build_id.clone(),
            version: local.version,
            executable: installed.into(),
            scope,
            recorder: crate::service::ServiceUpgradeReport {
                outcome: "ready".into(),
                build_id: local.build_id,
                enabled: true,
                pid: Some(123),
                last_history_heartbeat: Some(UtcTimestamp::now()),
                diagnostic: None,
            },
            cli: crate::update::CliUpdateReport {
                outcome: if scope == crate::update::UpdateScope::Node {
                    "updated"
                } else {
                    "not_requested"
                }
                .into(),
                executable: (scope == crate::update::UpdateScope::Node)
                    .then(|| PathBuf::from("/home/user/.local/bin/codex-usage-monit")),
                resolved_executable: None,
                shadowed: false,
                diagnostic: None,
            },
            diagnostic: None,
        }
    }

    #[test]
    fn node_update_forwards_the_selected_scope_and_only_explicit_adoption() {
        let environment = SshCommandEnvironment::default();
        for scope in [
            crate::update::UpdateScope::Sync,
            crate::update::UpdateScope::Node,
        ] {
            for (adopt, allow_dev_build) in
                [(false, false), (true, false), (false, true), (true, true)]
            {
                let installed = "/home/user/Application Support/codex-usage-monit/versions/agent";
                let report = update_report(scope, installed);
                let runner = |command: &Command| {
                    let arguments = command
                        .get_args()
                        .map(|v| v.to_string_lossy())
                        .collect::<Vec<_>>();
                    assert!(
                        arguments
                            .iter()
                            .any(|v| v.as_ref() == "StrictHostKeyChecking=yes")
                    );
                    let invocation = arguments.last().unwrap();
                    assert!(
                        invocation.starts_with(&format!("'{installed}' update apply --scope "))
                    );
                    assert!(
                        invocation.contains(if scope == crate::update::UpdateScope::Node {
                            "--scope node --format json"
                        } else {
                            "--scope sync --format json"
                        })
                    );
                    assert_eq!(invocation.contains(" --adopt"), adopt);
                    assert_eq!(invocation.contains(" --allow-dev-build"), allow_dev_build);
                    assert!(!invocation.contains("--install-dir"));
                    Ok(output(0, &serde_json::to_vec(&report).unwrap(), b""))
                };
                let mut connection = AgentConnection::new("node-test", &environment).unwrap();
                connection.runner = Some(&runner);
                let actual = connection
                    .update_node(installed, scope, adopt, allow_dev_build)
                    .unwrap();
                assert_eq!(actual.scope, scope);
                assert_eq!(actual.outcome, "complete");
            }
        }
    }

    #[test]
    fn node_update_rejects_wrong_identity_readiness_and_false_completion() {
        let environment = SshCommandEnvironment::default();
        for case in [
            "schema",
            "version",
            "build",
            "path",
            "scope",
            "unknown_outcome",
            "exit_status",
            "recorder_build",
            "recorder_pid",
            "recorder_heartbeat",
            "cli_pending",
            "cli_failed",
            "cli_not_requested",
        ] {
            let mut report = update_report(crate::update::UpdateScope::Node, "managed-agent");
            let mut code = 0;
            match case {
                "schema" => report.schema_version = 2,
                "version" => report.version = "0.0.1".into(),
                "build" => report.build_id = "0".repeat(64),
                "path" => report.executable = "another-agent".into(),
                "scope" => report.scope = crate::update::UpdateScope::Sync,
                "unknown_outcome" => report.outcome = "pending".into(),
                "exit_status" => code = 2,
                "recorder_build" => report.recorder.build_id = "0".repeat(64),
                "recorder_pid" => report.recorder.pid = None,
                "recorder_heartbeat" => report.recorder.last_history_heartbeat = None,
                "cli_pending" => report.cli.outcome = "pending".into(),
                "cli_failed" => report.cli.outcome = "failed".into(),
                "cli_not_requested" => report.cli.outcome = "not_requested".into(),
                _ => unreachable!(),
            }
            let runner = |_: &Command| Ok(output(code, &serde_json::to_vec(&report).unwrap(), b""));
            let mut connection = AgentConnection::new("node-test", &environment).unwrap();
            connection.runner = Some(&runner);
            assert!(
                connection
                    .update_node(
                        "managed-agent",
                        crate::update::UpdateScope::Node,
                        false,
                        false
                    )
                    .is_err(),
                "{case}"
            );
        }
    }

    #[test]
    fn node_update_preserves_partial_or_failed_reports_without_claiming_completion() {
        let environment = SshCommandEnvironment::default();
        for (outcome, code) in [("partial", 2), ("failed", 1)] {
            let mut report = update_report(crate::update::UpdateScope::Node, "managed-agent");
            report.outcome = outcome.into();
            report.cli.outcome = if outcome == "partial" {
                "failed"
            } else {
                "pending"
            }
            .into();
            report.diagnostic = Some("Retry this candidate to continue".into());
            if outcome == "failed" {
                report.recorder.outcome = "failed".into();
                report.recorder.enabled = false;
                report.recorder.pid = None;
                report.recorder.last_history_heartbeat = None;
            }
            let runner = |_: &Command| Ok(output(code, &serde_json::to_vec(&report).unwrap(), b""));
            let mut connection = AgentConnection::new("node-test", &environment).unwrap();
            connection.runner = Some(&runner);
            let actual = connection
                .update_node(
                    "managed-agent",
                    crate::update::UpdateScope::Node,
                    false,
                    false,
                )
                .unwrap();
            assert_eq!(actual.outcome, outcome);
            assert_ne!(actual.outcome, "complete");
            assert!(actual.diagnostic.is_some());
        }
    }

    #[test]
    fn windows_node_update_normalizes_only_a_valid_partial_failure_report() {
        let environment = SshCommandEnvironment::default();
        let windows_path = r"C:\Users\O'Brien 用户\App Data\agent.exe";
        for (case, installed, outcome, code, expected) in [
            ("windows partial", windows_path, "partial", 1, true),
            ("windows complete", windows_path, "complete", 0, true),
            ("windows failed", windows_path, "failed", 1, true),
            ("partial success", windows_path, "partial", 0, false),
            ("false complete", windows_path, "complete", 1, false),
            ("failed status mismatch", windows_path, "failed", 2, false),
            ("wrong partial identity", windows_path, "partial", 1, false),
            ("wrong partial cli", windows_path, "partial", 1, false),
            (
                "missing partial heartbeat",
                windows_path,
                "partial",
                1,
                false,
            ),
            ("posix failure", "/home/user/agent", "partial", 1, false),
            (
                "bare launcher failure",
                "private-agent-launcher",
                "partial",
                1,
                false,
            ),
        ] {
            let mut report = update_report(crate::update::UpdateScope::Node, installed);
            report.outcome = outcome.into();
            if outcome == "partial" {
                report.cli.outcome = "failed".into();
            }
            if case == "wrong partial identity" {
                report.build_id = "0".repeat(64);
            } else if case == "wrong partial cli" {
                report.cli.outcome = "pending".into();
            } else if case == "missing partial heartbeat" {
                report.recorder.last_history_heartbeat = None;
            }
            let runner = |command: &Command| {
                let invocation = command.get_args().last().unwrap().to_str().unwrap();
                if installed == windows_path {
                    assert!(invocation.contains("-Command \"& "));
                    assert!(!invocation.contains("EncodedCommand"));
                }
                Ok(output(code, &serde_json::to_vec(&report).unwrap(), b""))
            };
            let mut connection = AgentConnection::new("node-test", &environment).unwrap();
            connection.runner = Some(&runner);
            let actual =
                connection.update_node(installed, crate::update::UpdateScope::Node, false, false);
            assert_eq!(actual.is_ok(), expected, "{case}");
            if expected {
                assert_eq!(actual.unwrap().outcome, outcome, "{case}");
            }
        }
    }

    #[test]
    fn successful_exit_cannot_hide_a_partial_update() {
        let environment = SshCommandEnvironment::default();
        let mut report = update_report(crate::update::UpdateScope::Node, "managed-agent");
        report.outcome = "partial".into();
        report.cli.outcome = "failed".into();
        let runner = |_: &Command| Ok(output(0, &serde_json::to_vec(&report).unwrap(), b""));
        let mut connection = AgentConnection::new("node-test", &environment).unwrap();
        connection.runner = Some(&runner);
        assert!(
            connection
                .update_node(
                    "managed-agent",
                    crate::update::UpdateScope::Node,
                    false,
                    false
                )
                .is_err()
        );
    }

    #[test]
    fn candidate_install_rejects_nonabsolute_or_multiline_result_before_inspection() {
        let environment = SshCommandEnvironment::default();
        let required = BuildIdentity::local();
        for path in [
            b"relative-agent".as_slice(),
            b"../agent",
            b"",
            b"/tmp/agent\nnoise",
            b"/tmp/invalid-\xff",
        ] {
            let calls = RefCell::new(0);
            let runner = |_: &Command| {
                *calls.borrow_mut() += 1;
                Ok(output(0, path, b""))
            };
            let mut connection = AgentConnection::new("node-test", &environment).unwrap();
            connection.runner = Some(&runner);
            assert!(
                connection
                    .install_candidate("./candidate", &required, &checksum(b"bytes"))
                    .is_err()
            );
            assert_eq!(
                *calls.borrow(),
                1,
                "invalid result caused a second remote execution"
            );
        }
    }

    #[test]
    fn candidate_install_accepts_native_windows_canonical_path() {
        let environment = SshCommandEnvironment::default();
        let mut required = release_fixture_identity();
        required.target = "x86_64-pc-windows-msvc".into();
        let digest = checksum(b"bytes");
        let installed = r"\\?\C:\Users\Name 用户\AppData\Local\codex-usage-monit\versions\selected\codex-usage-monit.exe";
        let mut actual = required.clone();
        actual.executable_sha256 = Some(digest.clone());
        let calls = RefCell::new(0);
        let runner = |_: &Command| {
            *calls.borrow_mut() += 1;
            Ok(if *calls.borrow() == 1 {
                output(0, installed.as_bytes(), b"")
            } else {
                output(0, &serde_json::to_vec(&actual).unwrap(), b"")
            })
        };
        let mut connection = AgentConnection::new("node-test", &environment).unwrap();
        connection.runner = Some(&runner);
        assert_eq!(
            connection
                .install_candidate("./candidate", &required, &digest)
                .unwrap(),
            installed
        );
        assert_eq!(*calls.borrow(), 2);
    }

    #[test]
    fn windows_arm64_identity_is_not_an_eligible_release_fixture() {
        let mut data = manifest(b"agent");
        data.agent.target = "aarch64-pc-windows-msvc".into();
        data.file = artifact_name(&data.agent.target);
        assert!(!TARGETS.contains(&data.agent.target.as_str()));
        assert!(
            data.agent
                .validate()
                .unwrap_err()
                .to_string()
                .contains("agent_target_unsupported")
        );
        assert!(
            validate_manifest(&data, &data.agent.target)
                .unwrap_err()
                .to_string()
                .contains("agent_target_unsupported")
        );
    }

    #[test]
    fn platform_probe_recognizes_git_for_windows_uname_without_treating_it_as_linux() {
        for system in [
            "MINGW64_NT-10.0-26200",
            "MSYS_NT-10.0-26200",
            "CYGWIN_NT-10.0",
        ] {
            assert_eq!(
                target_from_uname(&format!("{system} x86_64")).unwrap(),
                "x86_64-pc-windows-msvc"
            );
        }
        assert!(target_from_uname("unknown x86_64").is_err());
    }

    #[test]
    fn artifacts_must_match_source_build_target_version_protocol_and_checksum() {
        let mut data = manifest(b"agent");
        validate_manifest(&data, &data.agent.target).unwrap();
        data.agent.build_id = "f".repeat(64);
        assert!(
            validate_manifest(&data, &data.agent.target)
                .unwrap_err()
                .to_string()
                .contains("agent_artifact_mismatch")
        );
        for change in ["target", "version", "protocol", "path"] {
            let mut data = manifest(b"agent");
            let required_target = data.agent.target.clone();
            match change {
                "target" => {
                    data.agent.target = if required_target == "x86_64-pc-windows-msvc" {
                        "aarch64-apple-darwin"
                    } else {
                        "x86_64-pc-windows-msvc"
                    }
                    .into()
                }
                "version" => data.agent.version = "0.0.1".into(),
                "protocol" => data.agent.protocol_version -= 1,
                _ => data.file = "../other.exe".into(),
            }
            assert!(
                validate_manifest(&data, &required_target).is_err(),
                "{change}"
            );
        }
        let mut installed = BuildIdentity::local();
        installed.executable_sha256 = Some(checksum(b"changed"));
        assert!(verify_match(&installed, &BuildIdentity::local(), &checksum(b"agent")).is_err());
    }

    #[test]
    fn deployment_checks_every_stage_before_returning_a_verified_path() {
        let directory = tempfile::tempdir().unwrap();
        let data = write_bundle(directory.path(), b"test binary");
        let environment = SshCommandEnvironment::default();
        for failure in ["none", "upload", "install", "checksum", "identity"] {
            let calls = RefCell::new(Vec::new());
            let runner = |command: &Command| {
                let args = command
                    .get_args()
                    .map(|arg| arg.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(args.contains("StrictHostKeyChecking=yes"));
                assert!(args.contains("BatchMode=yes"));
                if command.get_program().to_string_lossy().contains("scp") {
                    let arguments = command.get_args().collect::<Vec<_>>();
                    let source = arguments[arguments.len() - 2];
                    assert_eq!(fs::read(source).unwrap(), b"test binary");
                    return Ok(output(
                        if failure == "upload" { 1 } else { 0 },
                        b"",
                        b"transfer",
                    ));
                }
                let remote = fixture_remote_command(command);
                calls.borrow_mut().push(remote.clone());
                if args.contains("old-agent remote-agent info") {
                    // A legacy agent can still identify the platform through
                    // the separate bootstrap OS probe, never through v4 data.
                    return Ok(output(64, b"", b"unrecognized subcommand 'info'"));
                }
                if args.contains("uname -s -m") {
                    return Ok(match data.agent.target.as_str() {
                        "x86_64-pc-windows-msvc" => output(1, b"", b"not recognized"),
                        "aarch64-apple-darwin" => output(0, b"Darwin arm64", b""),
                        "x86_64-apple-darwin" => output(0, b"Darwin x86_64", b""),
                        "aarch64-unknown-linux-musl" => output(0, b"Linux aarch64", b""),
                        "x86_64-unknown-linux-musl" => output(0, b"Linux x86_64", b""),
                        other => panic!("unsupported deployment fixture target: {other}"),
                    });
                }
                if fixture_calls_agent(&remote, &["remote-agent", "install"]) {
                    return Ok(output(
                        if failure == "install" { 1 } else { 0 },
                        managed_executable(&data.agent, &data.sha256).as_bytes(),
                        b"install failure",
                    ));
                }
                if fixture_calls_agent(&remote, &["remote-agent", "info", "--sha256"]) {
                    let mut info = data.agent.clone();
                    info.executable_sha256 = Some(if failure == "checksum" {
                        "0".repeat(64)
                    } else {
                        data.sha256.clone()
                    });
                    if failure == "identity" {
                        info.build_id = "0".repeat(64);
                    }
                    return Ok(output(0, &serde_json::to_vec(&info).unwrap(), b""));
                }
                if remote.contains("RuntimeInformation]::OSArchitecture") {
                    assert_eq!(data.agent.target, "x86_64-pc-windows-msvc");
                    return Ok(output(0, b"X64", b""));
                }
                assert!(
                    remote.starts_with("chmod 700 ")
                        || remote.contains("rm -f ")
                        || remote.contains("[IO.File]::Delete("),
                    "unexpected deployment fixture command: {remote}"
                );
                Ok(output(0, b"", b""))
            };
            let mut connection = AgentConnection::new("test-host", &environment).unwrap();
            connection.runner = Some(&runner);
            let result = connection.deploy_dev("old-agent", directory.path());
            if failure == "none" {
                assert_eq!(
                    result.unwrap(),
                    managed_executable(&data.agent, &data.sha256)
                );
            } else {
                assert!(result.is_err(), "{failure}");
            }
            let calls = calls.borrow();
            assert!(
                calls
                    .iter()
                    .any(|call| fixture_calls_agent(call, &["remote-agent", "info"]))
            );
            if failure == "upload" {
                assert!(
                    !calls
                        .iter()
                        .any(|call| fixture_calls_agent(call, &["remote-agent", "install"]))
                );
            }
            assert!(
                calls.last().unwrap().contains("[IO.File]::Delete(")
                    || calls.last().unwrap().contains("rm -f")
            );
        }
    }

    #[test]
    fn deployment_failure_uses_only_the_final_stage_specific_code_after_ssh_warnings() {
        use crate::remote_helper_result::RemoteHelperFailure;

        let prepare = "agent_release_prepare_failed";
        let update = "agent_node_update_failed";
        for (stage, stderr, expected) in [
            (
                prepare,
                "Warning: SSH banner\nagent_release_unavailable: 404\n",
                "agent_release_unavailable",
            ),
            (
                update,
                "Warning: SSH banner\r\nerror: update_external_install: managed by package manager\r\n \r\n",
                "update_external_install",
            ),
            (
                prepare,
                "error: update_external_install: wrong stage",
                prepare,
            ),
            (
                prepare,
                "agent_release_invalid: banner\nunknown failure",
                prepare,
            ),
            (
                prepare,
                "Warning: agent_release_invalid: text only",
                prepare,
            ),
            (prepare, "agent_release_unknown: unsupported", prepare),
        ] {
            let error = successful(&output(1, b"", stderr.as_bytes()), stage).unwrap_err();
            assert_eq!(
                RemoteHelperFailure::from_error(&error).kind(),
                expected,
                "{stderr:?}"
            );
            assert!(
                error
                    .to_string()
                    .ends_with(&safe_diagnostic(stderr.as_bytes()))
            );
        }
    }

    #[test]
    fn official_release_deployment_uses_ssh_only_and_never_falls_back_to_upload() {
        for target in ["aarch64-apple-darwin", "x86_64-pc-windows-msvc"] {
            for failure in [
                "none",
                "receive",
                "banner",
                "missing",
                "download",
                "mismatch",
                "verification",
                "cleanup",
            ] {
                let mut data = manifest(b"official binary");
                data.agent.target = target.into();
                data.file = artifact_name(target);
                let calls = RefCell::new(Vec::new());
                let runner = |command: &Command| {
                    assert!(!command.get_program().to_string_lossy().contains("scp"));
                    assert!(!command.get_program().to_string_lossy().contains("curl"));
                    let args = command
                        .get_args()
                        .map(|arg| arg.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(" ");
                    assert!(args.contains("StrictHostKeyChecking=yes"));
                    let remote = fixture_remote_command(command);
                    calls.borrow_mut().push(remote.clone());
                    if args.ends_with("old-agent remote-agent info") {
                        return Ok(output(0, &serde_json::to_vec(&data.agent).unwrap(), b""));
                    }
                    if remote.contains("agent_bootstrap_stage_exists") {
                        return Ok(output(
                            if failure == "receive" { 1 } else { 0 },
                            if failure == "banner" {
                                b"shell banner"
                            } else {
                                b""
                            },
                            b"receive fixture",
                        ));
                    }
                    if remote == "python3 -"
                        || remote.contains("-File .\\.codex-usage-monit-bootstrap-")
                    {
                        if matches!(failure, "missing" | "download") {
                            return Ok(output(
                                1,
                                b"",
                                if failure == "missing" {
                                    b"agent_release_unavailable: 404"
                                } else {
                                    b"agent_release_download_failed: offline"
                                },
                            ));
                        }
                        let mut returned: AgentManifest =
                            serde_json::from_slice(&serde_json::to_vec(&data).unwrap()).unwrap();
                        if failure == "mismatch" {
                            returned.agent.build_id = "0".repeat(64);
                        }
                        return Ok(output(0, &serde_json::to_vec(&returned).unwrap(), b""));
                    }
                    if fixture_calls_agent(&remote, &["remote-agent", "install"]) {
                        return Ok(output(
                            0,
                            managed_executable(&data.agent, &data.sha256).as_bytes(),
                            b"",
                        ));
                    }
                    if fixture_calls_agent(&remote, &["remote-agent", "info", "--sha256"]) {
                        let mut info = data.agent.clone();
                        info.executable_sha256 = Some(if failure == "verification" {
                            "0".repeat(64)
                        } else {
                            data.sha256.clone()
                        });
                        return Ok(output(0, &serde_json::to_vec(&info).unwrap(), b""));
                    }
                    assert!(
                        remote.contains("rm -f ") || remote.contains("[IO.File]::Delete("),
                        "unexpected release fixture command: {remote}"
                    );
                    Ok(output(
                        if failure == "cleanup" { 1 } else { 0 },
                        b"",
                        b"cleanup fixture",
                    ))
                };
                let environment = SshCommandEnvironment::default();
                let mut connection = AgentConnection::new("test-host", &environment).unwrap();
                connection.runner = Some(&runner);
                let result = connection.deploy("old-agent");
                assert_eq!(
                    result.is_ok(),
                    matches!(failure, "none" | "cleanup")
                        || (!target.contains("windows") && matches!(failure, "receive" | "banner")),
                    "{target}: {failure}: {result:?}"
                );
                let installed = calls
                    .borrow()
                    .iter()
                    .any(|call| fixture_calls_agent(call, &["remote-agent", "install"]));
                assert_eq!(
                    installed,
                    matches!(failure, "none" | "verification" | "cleanup")
                        || (!target.contains("windows") && matches!(failure, "receive" | "banner"))
                );
                if target.contains("windows") && failure == "receive" {
                    assert!(
                        !calls
                            .borrow()
                            .iter()
                            .any(|call| call.contains("bootstrap.ps1")
                                && call.contains("[IO.File]::Delete(")
                                && !call.contains("agent_bootstrap_stage_exists"))
                    );
                }
                if matches!(failure, "missing" | "download") {
                    let kind = crate::remote_helper_result::RemoteHelperFailure::from_error(
                        result.as_ref().unwrap_err(),
                    )
                    .kind();
                    assert_eq!(
                        kind,
                        if failure == "missing" {
                            "agent_release_unavailable"
                        } else {
                            "agent_release_download_failed"
                        }
                    );
                }
                if let Ok(installed) = result {
                    assert_eq!(installed, managed_executable(&data.agent, &data.sha256));
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn official_unix_bootstrap_prepares_the_shared_archive_over_stdin() {
        for corrupt in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let body = b"downloaded bytes, never executed during preparation";
            let data = write_bundle(directory.path(), body);
            fs::rename(
                directory.path().join("release-manifest.json"),
                directory.path().join("fixture.json"),
            )
            .unwrap();
            fs::rename(
                directory.path().join(&data.file),
                directory.path().join("fixture.tar.gz"),
            )
            .unwrap();
            if corrupt {
                fs::write(directory.path().join("fixture.tar.gz"), b"corrupt").unwrap();
            }
            let stage = format!(".codex-usage-monit-release-{}", "1".repeat(32));
            let script = release_script(&data.agent, &stage).unwrap().replace(
                "\nimport base64, sys\ntry:",
                "\nimport shutil\ndef receive_release_asset(url, destination, maximum):\n    fixture = 'fixture.json' if url.endswith('.json') else 'fixture.tar.gz'\n    shutil.copyfile(fixture, destination)\nimport base64, sys\ntry:",
            );
            let input = directory.path().join("input");
            fs::write(&input, script).unwrap();
            let mut command = Command::new("python3");
            command.arg("-").current_dir(directory.path());
            let output = crate::bounded_process::output_cancellable_with_stdin(
                &mut command,
                Duration::from_secs(30),
                MAX_INFO,
                Stdio::from(fs::File::open(input).unwrap()),
                || false,
            )
            .unwrap();
            assert_eq!(
                output.status.success(),
                !corrupt,
                "{}",
                safe_diagnostic(&output.stderr)
            );
            if corrupt {
                assert!(safe_diagnostic(&output.stderr).contains("agent_checksum_mismatch"));
                assert!(!directory.path().join(&stage).exists());
            } else {
                let actual: AgentManifest = serde_json::from_slice(&output.stdout).unwrap();
                validate_manifest(&actual, &data.agent.target).unwrap();
                assert_eq!(actual.sha256, data.sha256);
                assert_eq!(
                    fs::read(directory.path().join(stage).join("agent")).unwrap(),
                    body
                );
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_bootstrap_receiver_and_file_entry_are_literal_and_fail_closed() {
        use std::os::windows::process::CommandExt;
        fn run(outer: &str, remote: &str, cwd: &Path, input: Option<&Path>) -> Output {
            assert!(!remote.contains("-EncodedCommand"));
            assert!(!remote.to_ascii_lowercase().contains("scriptblock"));
            let mut command = Command::new(outer);
            if outer == "cmd.exe" {
                command.args(["/d", "/c"]).raw_arg(remote);
            } else {
                command
                    .args(["-NoProfile", "-NonInteractive", "-Command"])
                    .arg(remote);
            }
            command.current_dir(cwd);
            crate::bounded_process::output_cancellable_with_stdin(
                &mut command,
                Duration::from_secs(30),
                MAX_INFO,
                input.map_or_else(Stdio::null, |path| {
                    Stdio::from(fs::File::open(path).unwrap())
                }),
                || false,
            )
            .unwrap()
        }
        for outer in ["cmd.exe", "powershell.exe", "pwsh.exe"] {
            for inner in ["powershell.exe", "pwsh.exe"] {
                for case in [
                    "ready", "syntax", "exit", "tampered", "existing", "oversize",
                ] {
                    let directory = tempfile::tempdir().unwrap();
                    let cwd = directory.path().join("private 空格'&");
                    fs::create_dir(&cwd).unwrap();
                    let stage = format!(".codex-usage-monit-bootstrap-{}", "3".repeat(32));
                    let script = match case {
                        "syntax" => "function Broken(\n",
                        "exit" => "[Console]::Error.Write('controlled failure'); exit 1\n",
                        _ => {
                            "[IO.File]::WriteAllText('unicode.txt','中文',[Text.UTF8Encoding]::new()); [Console]::Write('file-ready'); exit 0\n"
                        }
                    };
                    let input = cwd.join("input");
                    fs::write(
                        &input,
                        match case {
                            "tampered" => b"throw 'must not execute'".to_vec(),
                            "oversize" => vec![b' '; 64 * 1024 + 1],
                            _ => script.as_bytes().to_vec(),
                        },
                    )
                    .unwrap();
                    if case == "existing" {
                        fs::create_dir(cwd.join(&stage)).unwrap();
                        fs::write(cwd.join(&stage).join("bootstrap.ps1"), b"sentinel").unwrap();
                    }
                    let remote = windows_bootstrap_receiver(&stage, script)
                        .unwrap()
                        .replacen("powershell.exe", inner, 1);
                    let received = run(outer, &remote, &cwd, Some(&input));
                    assert!(
                        received.stdout.is_empty(),
                        "{outer}/{inner}/{case}: unexpected receiver stdout"
                    );
                    let expected_receive = matches!(case, "ready" | "syntax" | "exit");
                    assert_eq!(
                        received.status.success(),
                        expected_receive,
                        "{outer}/{inner}/{case}: {}",
                        safe_diagnostic(&received.stderr)
                    );
                    if !expected_receive {
                        if case == "existing" {
                            assert!(
                                safe_diagnostic(&received.stderr)
                                    .contains("agent_bootstrap_stage_exists")
                            );
                            assert_eq!(
                                fs::read(cwd.join(&stage).join("bootstrap.ps1")).unwrap(),
                                b"sentinel"
                            );
                        } else {
                            assert!(
                                !cwd.join(&stage).exists(),
                                "failed receiver left its own stage"
                            );
                            assert!(safe_diagnostic(&received.stderr).contains(
                                if case == "oversize" {
                                    "agent_bootstrap_input_too_large"
                                } else {
                                    "agent_bootstrap_checksum_mismatch"
                                }
                            ));
                        }
                        continue;
                    }
                    assert_eq!(
                        fs::read(cwd.join(&stage).join("bootstrap.ps1")).unwrap(),
                        windows_script_bytes(script)
                    );
                    let remote =
                        windows_bootstrap_file(&stage).replacen("powershell.exe", inner, 1);
                    let executed = run(outer, &remote, &cwd, None);
                    assert_eq!(
                        executed.status.success(),
                        case == "ready",
                        "{outer}/{inner}/{case}: {}",
                        safe_diagnostic(&executed.stderr)
                    );
                    if case == "ready" {
                        assert_eq!(executed.stdout, b"file-ready");
                        assert_eq!(
                            fs::read(cwd.join("unicode.txt")).unwrap(),
                            "中文".as_bytes()
                        );
                    } else {
                        assert!(executed.stdout.is_empty());
                        assert!(!executed.stderr.is_empty());
                    }
                    let cleanup = run(
                        outer,
                        &windows_stage_cleanup(&stage, &["bootstrap.ps1"]).replacen(
                            "powershell.exe",
                            inner,
                            1,
                        ),
                        &cwd,
                        None,
                    );
                    assert!(
                        cleanup.status.success(),
                        "{}",
                        safe_diagnostic(&cleanup.stderr)
                    );
                    assert!(!cwd.join(&stage).exists());
                }
            }
        }
        assert!(windows_bootstrap_receiver("../escape", "exit 0").is_err());
        assert!(
            windows_bootstrap_receiver(
                &format!(".codex-usage-monit-bootstrap-{}", "f".repeat(32)),
                &"x".repeat(64 * 1024 + 1)
            )
            .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn official_bootstrap_runs_from_private_file_in_both_windows_shells() {
        // Exercise the receiver and actual file entrypoint. The downloaded
        // fixture is deliberately not executable.
        for shell in ["powershell.exe", "pwsh.exe"] {
            for corrupt in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let data = manifest(b"downloaded bytes, never executed during preparation");
                fs::write(
                    directory.path().join("fixture.json"),
                    serde_json::to_vec(&release_manifest(&data)).unwrap(),
                )
                .unwrap();
                fs::write(
                    directory.path().join("fixture.bin"),
                    if corrupt {
                        b"corrupt".as_slice()
                    } else {
                        b"downloaded bytes, never executed during preparation".as_slice()
                    },
                )
                .unwrap();
                let stage = format!(".codex-usage-monit-release-{}", "1".repeat(32));
                let script = release_script(&data.agent, &stage).unwrap().replace(
                    "\ntry { $e=",
                    "\nfunction Receive-ReleaseAsset { param($Url,$Destination,$Maximum); $fixture=if ($Url.EndsWith('.json')) {'fixture.json'} else {'fixture.bin'}; [IO.File]::Copy((Join-Path (Get-Location).Path $fixture),$Destination) }\ntry { $e=",
                );
                let input = directory.path().join("input");
                fs::write(&input, &script).unwrap();
                let bootstrap_stage = format!(".codex-usage-monit-bootstrap-{}", "2".repeat(32));
                let receiver = windows_bootstrap_receiver(&bootstrap_stage, &script).unwrap();
                let mut command = Command::new(shell);
                command
                    .args(["-NoProfile", "-NonInteractive", "-Command"])
                    .arg(
                        receiver
                            .split_once("-Command \"")
                            .unwrap()
                            .1
                            .strip_suffix('"')
                            .unwrap(),
                    )
                    .current_dir(directory.path());
                let received = crate::bounded_process::output_cancellable_with_stdin(
                    &mut command,
                    Duration::from_secs(30),
                    MAX_INFO,
                    Stdio::from(fs::File::open(input).unwrap()),
                    || false,
                )
                .unwrap();
                assert!(
                    received.status.success(),
                    "{shell}: {}",
                    safe_diagnostic(&received.stderr)
                );
                assert!(received.stdout.is_empty());
                assert_eq!(
                    fs::read(
                        directory
                            .path()
                            .join(&bootstrap_stage)
                            .join("bootstrap.ps1")
                    )
                    .unwrap(),
                    windows_script_bytes(&script)
                );
                let mut command = Command::new(shell);
                command
                    .args(["-NoProfile", "-NonInteractive", "-File"])
                    .arg(
                        directory
                            .path()
                            .join(&bootstrap_stage)
                            .join("bootstrap.ps1"),
                    )
                    .current_dir(directory.path());
                let output =
                    crate::bounded_process::output(&mut command, Duration::from_secs(30), MAX_INFO)
                        .unwrap();
                assert_eq!(
                    output.status.success(),
                    !corrupt,
                    "{shell}: {}",
                    safe_diagnostic(&output.stderr)
                );
                if corrupt {
                    assert!(safe_diagnostic(&output.stderr).contains("agent_checksum_mismatch"));
                    assert!(!directory.path().join(&stage).exists());
                } else {
                    let actual: AgentManifest = serde_json::from_slice(&output.stdout).unwrap();
                    validate_manifest(&actual, &data.agent.target).unwrap();
                    assert_eq!(actual.sha256, data.sha256);
                    assert_eq!(
                        fs::read(directory.path().join(stage).join("agent.exe")).unwrap(),
                        b"downloaded bytes, never executed during preparation"
                    );
                }
            }
        }
    }

    #[test]
    fn malformed_metadata_and_authentication_failures_never_trigger_deployment_fallback() {
        let environment = SshCommandEnvironment::default();
        for (code, stdout, stderr) in [
            (255, "", "Permission denied (publickey)"),
            (0, "shell greeting", ""),
            (1, "", "Permission denied"),
        ] {
            let calls = RefCell::new(0);
            let runner = |_: &Command| {
                *calls.borrow_mut() += 1;
                Ok(output(code, stdout.as_bytes(), stderr.as_bytes()))
            };
            let mut connection = AgentConnection::new("test-host", &environment).unwrap();
            connection.runner = Some(&runner);
            assert!(connection.target("agent").is_err());
            assert_eq!(*calls.borrow(), 1);
        }
        for host in ["-option", "dev;whoami", "dev:other", "dev/path"] {
            assert!(AgentConnection::new(host, &environment).is_err());
        }
    }

    #[test]
    fn local_bundle_can_upgrade_beyond_the_running_build_while_remote_bundle_stays_exact() {
        let directory = tempfile::tempdir().unwrap();
        let data = write_bundle(directory.path(), b"new application build");
        let path = directory.path().join("release-manifest.json");
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        metadata["version"] = serde_json::json!("999.0.0");
        metadata["buildId"] = serde_json::json!("0".repeat(64));
        metadata["protocolVersion"] = serde_json::json!(data.agent.protocol_version + 1);
        fs::write(&path, serde_json::to_vec(&metadata).unwrap()).unwrap();
        let (identity, binary) = read_local_bundle(directory.path(), &data.agent.target).unwrap();
        assert_eq!(identity.version, "999.0.0");
        assert_eq!(identity.build_id, "0".repeat(64));
        assert_eq!(identity.protocol_version, data.agent.protocol_version + 1);
        assert_eq!(binary, b"new application build");
        assert!(crate::release::read_bundle_binary(directory.path(), &data.agent).is_err());
        let different_target = if data.agent.target.contains("windows") {
            "aarch64-apple-darwin"
        } else {
            "x86_64-pc-windows-msvc"
        };
        assert!(read_local_bundle(directory.path(), different_target).is_err());
    }

    #[test]
    fn corrupt_or_wrong_build_bundles_never_upload() {
        let directory = tempfile::tempdir().unwrap();
        let mut data = manifest(b"agent");
        fs::write(directory.path().join(&data.file), b"wrong").unwrap();
        let environment = SshCommandEnvironment::default();
        let connection = AgentConnection::new("test-host", &environment).unwrap();
        for wrong_build in [false, true] {
            if wrong_build {
                data.agent.build_id = "0".repeat(64);
            }
            fs::write(
                directory.path().join(manifest_name(&data.agent.target)),
                serde_json::to_vec(&release_manifest(&data)).unwrap(),
            )
            .unwrap();
            let staging = LocalStaging::new().unwrap();
            let error = connection
                .artifact(&data.agent.target, directory.path(), &staging.0)
                .unwrap_err();
            assert!(error.to_string().contains(if wrong_build {
                "agent_artifact_mismatch"
            } else {
                "agent_checksum_mismatch"
            }));
        }
    }
}
