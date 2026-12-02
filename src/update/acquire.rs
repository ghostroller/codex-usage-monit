//! Acquire a local candidate, verify its identity, and run its update command.
use super::{ApplyOptions, UpdateReport, UpdateScope};
use crate::release::preparation::{
    AgentManifest, LAYOUT, LocalStaging, MAX_INFO, TIMEOUT, nonce, preparation_script,
    safe_diagnostic, successful, verify_match, windows_script_bytes,
};
use crate::release::{BuildIdentity, TARGETS, checksum, executable_checksum, valid_version};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

/// A local update follows the explicitly trusted bundle's identity. Remote
/// deployment separately requires a build matching its center.
pub(crate) fn read_local_bundle(bundle: &Path, target: &str) -> Result<(BuildIdentity, Vec<u8>)> {
    let manifest = crate::release::ReleaseManifest::read(&bundle.join("release-manifest.json"))?;
    let binary = manifest.artifact(target)?.read_binary(bundle)?;
    let expected = BuildIdentity {
        schema_version: manifest.schema_version,
        product: manifest.product,
        version: manifest.version,
        build_id: manifest.build_id,
        target: target.to_owned(),
        protocol_version: manifest.protocol_version,
        executable_sha256: None,
    };
    Ok((expected, binary))
}

/// Acquisition differs only in transport; activation always runs the verified
/// target binary's shared `update apply` command.
pub(crate) fn update_local(
    version: &str,
    bundle: Option<&Path>,
    options: &ApplyOptions,
) -> Result<UpdateReport> {
    let stage = LocalStaging::new()?;
    let target = BuildIdentity::local()
        .target
        .replace("-linux-gnu", "-linux-musl");
    ensure!(
        TARGETS.contains(&target.as_str()),
        "release_target_unsupported: {target}"
    );
    let windows = target.contains("windows");
    let (candidate, expected, digest) = if let Some(bundle) = bundle {
        eprintln!("warning: executing an explicitly trusted development bundle");
        let (expected, binary) = read_local_bundle(bundle, &target)?;
        let digest = checksum(&binary);
        let candidate = stage.0.join(if windows {
            "candidate.exe"
        } else {
            "candidate"
        });
        LAYOUT.write_atomically(&candidate, &binary)?;
        (candidate, expected, digest)
    } else {
        let version = version.strip_prefix('v').unwrap_or(version);
        ensure!(
            valid_version(version),
            "release_version_invalid: expected latest or a release version"
        );
        let name = format!(".codex-usage-monit-release-{}", nonce()?);
        let required = serde_json::json!({"target": target, "version": version});
        let input = stage.0.join(if windows {
            "bootstrap.ps1"
        } else {
            "bootstrap"
        });
        let script = preparation_script(&required, &name, windows)?;
        let bytes = if windows {
            windows_script_bytes(&script)
        } else {
            script.into_bytes()
        };
        LAYOUT.write_atomically(&input, &bytes)?;
        let mut command = if windows {
            let mut command = Command::new("powershell.exe");
            command
                .args(["-NoProfile", "-NonInteractive", "-File"])
                .arg(&input);
            command
        } else {
            let mut command = Command::new("python3");
            command.arg("-");
            command
        };
        command.current_dir(&stage.0);
        let output = crate::bounded_process::output_cancellable_with_stdin(
            &mut command,
            TIMEOUT,
            MAX_INFO,
            if windows {
                Stdio::null()
            } else {
                Stdio::from(fs::File::open(input)?)
            },
            || false,
        )
        .context("release_prepare_failed: local download bootstrap unavailable")?;
        successful(&output, "release_prepare_failed")?;
        let manifest: AgentManifest =
            serde_json::from_slice(&output.stdout).context("release_manifest_invalid")?;
        manifest.agent.validate()?;
        ensure!(
            manifest.agent.target == target
                && (version == "latest" || manifest.agent.version == version)
                && manifest.matches_artifact(&target),
            "release_manifest_invalid: downloaded identity differs"
        );
        (
            stage
                .0
                .join(name)
                .join(if windows { "agent.exe" } else { "agent" }),
            manifest.agent,
            manifest.sha256,
        )
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))?;
    }
    ensure!(
        executable_checksum(&candidate)? == digest,
        "release_checksum_mismatch: candidate changed"
    );
    let output = crate::bounded_process::output(
        Command::new(&candidate).args(["remote-agent", "info", "--sha256"]),
        Duration::from_secs(30),
        MAX_INFO,
    )?;
    successful(&output, "release_candidate_invalid")?;
    let actual: BuildIdentity = serde_json::from_slice(&output.stdout)?;
    verify_match(&actual, &expected, &digest)?;
    let mut command = Command::new(candidate);
    command.args([
        "update",
        "apply",
        "--scope",
        match options.scope {
            UpdateScope::Sync => "sync",
            UpdateScope::Node => "node",
        },
        "--format",
        "json",
    ]);
    if let Some(directory) = &options.install_dir {
        command.arg("--install-dir").arg(directory);
    }
    if options.adopt {
        command.arg("--adopt");
    }
    if options.allow_dev_build {
        command.arg("--allow-dev-build");
    }
    let output = crate::bounded_process::output(&mut command, Duration::from_secs(300), MAX_INFO)?;
    if !output.stderr.is_empty() {
        eprintln!("{}", safe_diagnostic(&output.stderr));
    }
    let report: UpdateReport = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("update_apply_failed: {}", safe_diagnostic(&output.stderr)))?;
    let installed = super::installation_root()?
        .join("versions")
        .join(format!("{}-{digest}", actual.version))
        .join(if windows {
            "codex-usage-monit.exe"
        } else {
            "codex-usage-monit"
        });
    super::validate_apply_report(
        &report,
        &actual,
        &installed,
        options.scope,
        output.status.code(),
    )?;
    Ok(report)
}
