//! Release preparation shared by local acquisition and SSH deployment.
use std::fs;
use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::{BuildIdentity, MAX_BINARY, artifact_name, is_hash};
use crate::private_state_store::PrivateStoreLayout;

pub(crate) const MAX_INFO: usize = 64 * 1024;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const LAYOUT: PrivateStoreLayout = PrivateStoreLayout {
    store_name: "managed remote agents",
    data_file_name: "agent",
    data_path_name: "agent executable",
    data_subject: "agent executable",
    lock_file_name: "install.lock",
    lock_subject: "agent install lock",
    temporary_subject: "agent staging file",
    maximum_file_bytes: MAX_BINARY,
};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AgentManifest {
    pub(crate) schema_version: u32,
    pub(crate) agent: BuildIdentity,
    pub(crate) file: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

impl AgentManifest {
    pub(crate) fn matches_artifact(&self, target: &str) -> bool {
        self.schema_version == 1
            && self.file == artifact_name(target)
            && (1..=MAX_BINARY).contains(&self.size)
            && is_hash(&self.sha256)
    }
}

pub(crate) fn preparation_script(
    required: &serde_json::Value,
    stage: &str,
    windows: bool,
) -> Result<String> {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(required)?);
    if windows {
        Ok(format!(
            "{}\ntry {{ $e=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{encoded}')) | ConvertFrom-Json; Invoke-ReleasePreparation $e '{stage}' | ConvertTo-Json -Depth 8 -Compress; exit 0 }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}\n",
            include_str!("../remote_agent_manager/release_bootstrap.ps1")
        ))
    } else {
        Ok(format!(
            "{}\nimport base64, sys\ntry:\n    print(json.dumps(prepare_release(json.loads(base64.b64decode('{encoded}')), '{stage}')))\nexcept Exception as error:\n    print(str(error), file=sys.stderr)\n    sys.exit(1)\n",
            include_str!("../remote_agent_manager/release_bootstrap.py")
        ))
    }
}

pub(crate) fn safe_diagnostic(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| !c.is_control())
        .take(1200)
        .collect()
}

// SSH can prepend warnings. Extract the final error prefix before flattening
// and truncating the display text. The caller checks the stage's allowed codes.
fn final_error_code(stderr: &[u8]) -> Option<&str> {
    let line = stderr
        .rsplit(|byte| *byte == b'\n')
        .map(<[u8]>::trim_ascii)
        .find(|line| !line.is_empty())?;
    let line = line.strip_prefix(b"error: ").unwrap_or(line);
    let code = &line[..line.iter().position(|byte| *byte == b':')?];
    if code.is_empty()
        || code.len() > 64
        || !code.iter().all(|b| b.is_ascii_lowercase() || *b == b'_')
    {
        return None;
    }
    std::str::from_utf8(code).ok()
}

#[derive(Debug)]
pub(crate) struct CommandFailure {
    pub(crate) stage: &'static str,
    pub(crate) nested_code: Option<String>,
    diagnostic: String,
    exit_code: Option<i32>,
}

impl std::fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: SSH/command exit {:?}: {}",
            self.stage, self.exit_code, self.diagnostic
        )
    }
}

impl std::error::Error for CommandFailure {}

pub(crate) fn successful(output: &Output, stage: &'static str) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    Err(CommandFailure {
        stage,
        exit_code: output.status.code(),
        nested_code: final_error_code(&output.stderr).map(str::to_owned),
        diagnostic: safe_diagnostic(&output.stderr),
    }
    .into())
}
pub(crate) fn windows_script_bytes(script: &str) -> Vec<u8> {
    // PowerShell 5.1 requires a BOM to recognize non-ASCII UTF-8 source.
    let mut bytes = vec![0xef, 0xbb, 0xbf];
    bytes.extend_from_slice(script.as_bytes());
    bytes
}
pub(crate) fn verify_match(
    actual: &BuildIdentity,
    required: &BuildIdentity,
    digest: &str,
) -> Result<()> {
    ensure!(
        actual.same_build(required) && actual.executable_sha256.as_deref() == Some(digest),
        "agent_verification_failed: installed agent identity or checksum differs; configuration was not changed"
    );
    Ok(())
}
pub(crate) fn nonce() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("agent_random_failed: {error}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
pub(crate) struct LocalStaging(pub(crate) PathBuf);
impl LocalStaging {
    pub(crate) fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!("monit-agent-{}", nonce()?));
        LAYOUT.create_directory_beneath(&root, &root)?;
        Ok(Self(root))
    }
}
impl Drop for LocalStaging {
    fn drop(&mut self) {
        // This fresh private directory contains only fixed-name download and
        // staging files. Do not recursively traverse a changed directory tree.
        if let Ok(entries) = fs::read_dir(&self.0) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".codex-usage-monit-release-")
                {
                    for name in [
                        "agent",
                        "agent.exe",
                        "manifest.json",
                        "payload.tar.gz",
                        "unpacked.tar",
                    ] {
                        let _ = fs::remove_file(entry.path().join(name));
                    }
                    let _ = fs::remove_dir(entry.path());
                    continue;
                }
                let _ = fs::remove_file(entry.path());
            }
        }
        let _ = fs::remove_dir(&self.0);
    }
}
