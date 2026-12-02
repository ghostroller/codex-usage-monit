//! One release identity and one artifact per platform, shared by installers and
//! remote deployment. Archive bytes and executable bytes have separate hashes.
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::remote_protocol::REMOTE_PROTOCOL_VERSION;

pub(crate) mod preparation;

pub(crate) const MAX_BINARY: u64 = 128 * 1024 * 1024;
const MAX_MANIFEST: u64 = 64 * 1024;
pub(crate) const TARGETS: &[&str] = &[
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BuildIdentity {
    pub schema_version: u32,
    pub product: String,
    pub version: String,
    pub build_id: String,
    pub target: String,
    pub protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_sha256: Option<String>,
}

/// Capabilities reported by the running binary are independent of the fields
/// that identify its published release manifest.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentInfoResponse {
    #[serde(flatten)]
    pub identity: BuildIdentity,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub installer_registration_id_supported: bool,
}

impl BuildIdentity {
    pub fn local() -> Self {
        Self {
            schema_version: 1,
            product: "codex-usage-monit".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            build_id: env!("MONIT_BUILD_ID").into(),
            target: env!("MONIT_BUILD_TARGET").into(),
            protocol_version: REMOTE_PROTOCOL_VERSION,
            executable_sha256: None,
        }
    }

    pub fn with_checksum(mut self) -> Result<Self> {
        self.executable_sha256 = Some(executable_checksum(&std::env::current_exe()?)?);
        Ok(self)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1 && self.product == "codex-usage-monit",
            "agent_info_invalid: unsupported bootstrap metadata"
        );
        ensure!(
            is_hash(&self.build_id) && valid_version(&self.version),
            "agent_info_invalid: invalid build identity"
        );
        ensure!(
            TARGETS.contains(&self.target.as_str())
                || matches!(
                    self.target.as_str(),
                    "x86_64-unknown-linux-gnu" | "aarch64-unknown-linux-gnu"
                ),
            "agent_target_unsupported: {}",
            self.target
        );
        Ok(())
    }

    pub fn check_protocol(&self) -> Result<()> {
        ensure!(
            self.protocol_version == REMOTE_PROTOCOL_VERSION,
            "agent_version_mismatch: remote {} protocol {} build {}; local {} requires protocol {} build {}. Use Settings [B] Update node or remote deploy HOST. Old data protocols are not supported.",
            self.version,
            self.protocol_version,
            self.build_id,
            env!("CARGO_PKG_VERSION"),
            REMOTE_PROTOCOL_VERSION,
            env!("MONIT_BUILD_ID")
        );
        Ok(())
    }

    /// Match the release and ABI even when only one peer requested an executable checksum.
    pub(crate) fn same_build(&self, other: &Self) -> bool {
        self.version == other.version
            && self.build_id == other.build_id
            && self.target == other.target
            && self.protocol_version == other.protocol_version
    }

    pub fn summary(&self) -> String {
        format!(
            "version={} protocol={} build={} target={}",
            self.version, self.protocol_version, self.build_id, self.target
        )
    }
}

pub(crate) fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 80
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
}

/// Package versions order releases; source build hashes never imply recency.
pub(crate) fn ensure_not_downgrade(
    target_version: &str,
    target_build: &str,
    current_version: &str,
    current_build: Option<&str>,
    allow_dev_build: bool,
) -> Result<()> {
    use std::cmp::Ordering;
    let ordering = compare_versions(target_version, current_version)?;
    ensure!(
        ordering != Ordering::Less,
        "update_downgrade_blocked: target {target_version} is older than installed {current_version}; update this center before changing the shared node"
    );
    ensure!(
        ordering != Ordering::Equal
            || current_build.is_none_or(|build| build == target_build)
            || allow_dev_build,
        "update_build_conflict: equal package versions have different source builds; only an explicit development bundle may replace a same-version build"
    );
    Ok(())
}

fn compare_versions(left: &str, right: &str) -> Result<std::cmp::Ordering> {
    let left = semver::Version::parse(left)
        .context("update_version_invalid: invalid target semantic package version")?;
    let right = semver::Version::parse(right)
        .context("update_version_invalid: invalid installed semantic package version")?;
    // Build metadata is validated, but source identity is checked separately.
    Ok(left.cmp_precedence(&right))
}

pub(crate) fn checksum(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Hash the opened executable with bounded memory, even if it grows while being read.
pub(crate) fn binary_checksum(file: fs::File) -> io::Result<String> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || !(1..=MAX_BINARY).contains(&metadata.len()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid executable type or size",
        ));
    }
    let mut hasher = Sha256::new();
    let size = io::copy(&mut file.take(MAX_BINARY + 1), &mut hasher)?;
    if !(1..=MAX_BINARY).contains(&size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid executable size",
        ));
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn executable_checksum(path: &Path) -> Result<String> {
    let file = fs::File::open(path)
        .with_context(|| format!("agent_artifact_missing: {}", path.display()))?;
    binary_checksum(file)
        .context("agent_artifact_invalid: binary must be a regular file under 128 MiB")
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReleaseManifest {
    pub schema_version: u32,
    pub product: String,
    pub version: String,
    pub build_id: String,
    pub protocol_version: u32,
    pub artifacts: Vec<ReleaseArtifact>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ReleaseArtifact {
    pub target: String,
    pub file: String,
    pub size: u64,
    pub sha256: String,
    pub binary_size: u64,
    pub binary_sha256: String,
}

pub(crate) fn artifact_name(target: &str) -> String {
    format!(
        "codex-usage-monit-{target}{}",
        if target.contains("windows") {
            ".exe"
        } else {
            ".tar.gz"
        }
    )
}

pub(crate) fn is_hash(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>> {
    ensure!(
        fs::symlink_metadata(path)?.file_type().is_file(),
        "release_invalid: expected a regular file"
    );
    let file = fs::File::open(path)?;
    ensure!(
        file.metadata()?.len() <= max,
        "release_invalid: file exceeds size limit"
    );
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= max,
        "release_invalid: file exceeds size limit"
    );
    Ok(bytes)
}

impl ReleaseManifest {
    pub fn read(path: &Path) -> Result<Self> {
        let manifest: Self = serde_json::from_slice(&read_bounded(path, MAX_MANIFEST)?)
            .context("release_manifest_invalid")?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1
                && self.product == "codex-usage-monit"
                && is_hash(&self.build_id)
                && self.protocol_version > 0
                && valid_version(&self.version),
            "release_manifest_invalid: unsupported identity"
        );
        ensure!(
            !self.artifacts.is_empty() && self.artifacts.len() <= TARGETS.len(),
            "release_manifest_invalid: invalid artifact count"
        );
        let mut seen = std::collections::HashSet::new();
        for a in &self.artifacts {
            ensure!(
                TARGETS.contains(&a.target.as_str())
                    && seen.insert(a.target.as_str())
                    && a.file == artifact_name(&a.target)
                    && a.size > 0
                    && a.size <= MAX_BINARY
                    && a.binary_size > 0
                    && a.binary_size <= MAX_BINARY
                    && is_hash(&a.sha256)
                    && is_hash(&a.binary_sha256),
                "release_manifest_invalid: invalid or duplicate artifact"
            );
            if a.target.contains("windows") {
                ensure!(
                    a.size == a.binary_size && a.sha256 == a.binary_sha256,
                    "release_manifest_invalid: executable hashes disagree"
                );
            }
        }
        Ok(())
    }

    pub fn artifact(&self, target: &str) -> Result<&ReleaseArtifact> {
        self.artifacts
            .iter()
            .find(|a| a.target == target)
            .context("release_artifact_missing: manifest does not contain this platform")
    }

    fn check_identity(&self, expected: &BuildIdentity) -> Result<&ReleaseArtifact> {
        ensure!(
            self.version == expected.version
                && self.build_id == expected.build_id
                && self.protocol_version == expected.protocol_version,
            "agent_artifact_mismatch: release does not match the center's exact version/build/protocol"
        );
        self.artifact(&expected.target)
    }

    pub fn verify_current(&self, target: &str, version: Option<&str>) -> Result<()> {
        let actual = BuildIdentity::local().with_checksum()?;
        let artifact = self.check_identity(&actual)?;
        ensure!(
            actual.target == target,
            "release_target_mismatch: candidate platform differs"
        );
        if let Some(version) = version.filter(|v| *v != "latest") {
            ensure!(
                self.version == version.trim_start_matches('v'),
                "release_version_mismatch: requested version differs"
            );
        }
        ensure!(
            actual.executable_sha256.as_deref() == Some(&artifact.binary_sha256)
                && fs::metadata(std::env::current_exe()?)?.len() == artifact.binary_size,
            "release_checksum_mismatch: candidate differs from release manifest"
        );
        Ok(())
    }
}

pub(crate) fn read_bundle_binary(directory: &Path, expected: &BuildIdentity) -> Result<Vec<u8>> {
    let manifest = ReleaseManifest::read(&directory.join("release-manifest.json"))?;
    manifest.check_identity(expected)?.read_binary(directory)
}

impl ReleaseArtifact {
    pub(crate) fn read_binary(&self, directory: &Path) -> Result<Vec<u8>> {
        let bytes = read_bounded(&directory.join(&self.file), MAX_BINARY)?;
        ensure!(
            bytes.len() as u64 == self.size && checksum(&bytes) == self.sha256,
            "agent_checksum_mismatch: release asset differs from manifest"
        );
        let binary = if self.target.contains("windows") {
            bytes
        } else {
            unpack_binary(&bytes, self.binary_size)?
        };
        ensure!(
            binary.len() as u64 == self.binary_size && checksum(&binary) == self.binary_sha256,
            "agent_checksum_mismatch: executable differs from manifest"
        );
        Ok(binary)
    }
}

/// The distribution archive has exactly one ordinary short-name member. A
/// narrow decoder avoids writing archive-controlled paths or following links.
fn unpack_binary(bytes: &[u8], expected_size: u64) -> Result<Vec<u8>> {
    let decoder = flate2::read::MultiGzDecoder::new(bytes);
    let mut tar = Vec::new();
    let limit = expected_size
        .checked_add(64 * 1024)
        .context("release_invalid: size overflow")?;
    decoder.take(limit + 1).read_to_end(&mut tar)?;
    ensure!(
        tar.len() as u64 <= limit && tar.len() >= 1536 && tar.len().is_multiple_of(512),
        "release_archive_invalid: malformed/oversize tar"
    );
    let header = &tar[..512];
    let nul = header[..100].iter().position(|b| *b == 0).unwrap_or(100);
    ensure!(
        &header[..nul] == b"codex-usage-monit"
            && header[nul..100].iter().all(|b| *b == 0)
            && matches!(header[156], 0 | b'0')
            && header[157..257].iter().all(|b| *b == 0)
            && header[345..500].iter().all(|b| *b == 0),
        "release_archive_invalid: expected one regular binary member"
    );
    let octal = |field: &[u8]| -> Result<u64> {
        let s = std::str::from_utf8(field)?.trim_matches(['\0', ' ']);
        ensure!(
            !s.is_empty() && s.bytes().all(|b| (b'0'..=b'7').contains(&b)),
            "release_archive_invalid: invalid numeric field"
        );
        Ok(u64::from_str_radix(s, 8)?)
    };
    let sum: u64 = header
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if (148..156).contains(&i) {
                32
            } else {
                u64::from(*b)
            }
        })
        .sum();
    ensure!(
        octal(&header[148..156])? == sum && octal(&header[124..136])? == expected_size,
        "release_archive_invalid: header checksum or size differs"
    );
    let end = 512_usize
        .checked_add(usize::try_from(expected_size)?)
        .context("release_archive_invalid: size overflow")?;
    let padded_end = end.div_ceil(512) * 512;
    if tar.len() < padded_end + 1024 || tar[end..].iter().any(|b| *b != 0) {
        bail!("release_archive_invalid: extra member, truncated archive or invalid padding");
    }
    Ok(tar[512..end].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn bootstrap_is_stable_json_and_rejects_protocol_drift_even_at_same_version() {
        let local = BuildIdentity::local();
        assert_eq!(local.target, env!("MONIT_BUILD_TARGET"));
        if local.target == "aarch64-pc-windows-msvc" {
            assert!(
                local
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("agent_target_unsupported")
            );
        } else {
            local.validate().unwrap();
        }
        let encoded = serde_json::to_vec(&local).unwrap();
        let mut remote: BuildIdentity = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(serde_json::to_vec(&remote).unwrap(), encoded);
        let legacy: AgentInfoResponse = serde_json::from_slice(&encoded).unwrap();
        assert!(!legacy.installer_registration_id_supported);
        let response = AgentInfoResponse {
            identity: local.clone(),
            installer_registration_id_supported: true,
        };
        let modern = serde_json::to_vec(&response).unwrap();
        assert!(
            serde_json::from_slice::<AgentInfoResponse>(&modern)
                .unwrap()
                .installer_registration_id_supported
        );
        assert_eq!(
            serde_json::from_slice::<BuildIdentity>(&modern).unwrap(),
            local
        );
        remote.protocol_version -= 1;
        let error = remote.check_protocol().unwrap_err().to_string();
        assert!(error.contains("agent_version_mismatch"));
        assert!(error.contains("Old data protocols are not supported"));
        remote.schema_version = 2;
        assert!(remote.validate().is_err());
    }

    #[test]
    fn executable_checksum_covers_multiple_buffers_and_rejects_invalid_sizes() {
        let file = tempfile::NamedTempFile::new().unwrap();
        assert!(binary_checksum(file.reopen().unwrap()).is_err());
        let mut bytes = vec![0xa5; 256 * 1024];
        bytes.push(0x07);
        fs::write(file.path(), &bytes).unwrap();
        assert_eq!(
            binary_checksum(file.reopen().unwrap()).unwrap(),
            checksum(&bytes)
        );
        file.as_file().set_len(MAX_BINARY + 1).unwrap();
        assert!(binary_checksum(file.reopen().unwrap()).is_err());
    }
    #[test]
    fn semantic_downgrade_is_never_enabled_by_development_override() {
        for (older, newer) in [
            ("0.5.0", "0.6.0"),
            ("1.0.0-rc.2", "1.0.0-rc.10"),
            ("1.0.0-rc.1", "1.0.0"),
            ("1.2.9", "1.2.10"),
        ] {
            let error = ensure_not_downgrade(older, "a", newer, Some("b"), true).unwrap_err();
            assert!(error.to_string().contains("update_downgrade_blocked"));
            ensure_not_downgrade(newer, "b", older, Some("a"), false).unwrap();
        }
        assert!(
            ensure_not_downgrade("0.6.0", "a", "0.6.0", Some("b"), false)
                .unwrap_err()
                .to_string()
                .contains("update_build_conflict")
        );
        ensure_not_downgrade("0.6.0", "a", "0.6.0", Some("b"), true).unwrap();
        ensure_not_downgrade("0.6.0+build", "a", "0.6.0", Some("a"), false).unwrap();
    }

    #[test]
    fn semantic_versions_reject_invalid_complete_input_on_either_side() {
        for invalid in [
            "",
            "1.0",
            "v1.0.0",
            "01.0.0",
            "1.00.0",
            "1.0.00",
            "1.0.0-01",
            "1.0.0-rc.01",
            "1.0.0-",
            "1.0.0+",
            "1.0.0+foo..bar",
            "1.0.0+bad_name",
            "1.0.0+meta+extra",
            "1.0.0+build\n",
            "18446744073709551616.0.0",
        ] {
            for (target, installed) in [(invalid, "1.0.0"), ("1.0.0", invalid)] {
                let error = ensure_not_downgrade(target, "same", installed, Some("same"), true)
                    .unwrap_err();
                assert!(
                    error.to_string().contains("update_version_invalid"),
                    "{invalid:?}: {error}"
                );
            }
        }
    }

    #[test]
    fn semantic_versions_preserve_precedence_without_narrow_prerelease_numbers() {
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.0.1",
            "1.1.0",
            "2.0.0",
            "18446744073709551615.0.0",
        ];
        for pair in ordered.windows(2) {
            assert_eq!(
                compare_versions(pair[0], pair[1]).unwrap(),
                std::cmp::Ordering::Less
            );
            assert_eq!(
                compare_versions(pair[1], pair[0]).unwrap(),
                std::cmp::Ordering::Greater
            );
        }
        let smaller = format!("1.0.0-{}", "9".repeat(100));
        let larger = format!("1.0.0-1{}", "0".repeat(100));
        assert_eq!(
            compare_versions(&smaller, &larger).unwrap(),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_versions(&larger, "1.0.0-alpha").unwrap(),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn semantic_metadata_does_not_bypass_source_build_identity() {
        let target = "1.0.0+001.new-build";
        let installed = "1.0.0+old-build";
        assert_eq!(
            compare_versions(target, installed).unwrap(),
            std::cmp::Ordering::Equal
        );
        ensure_not_downgrade(target, "same", installed, Some("same"), false).unwrap();
        let error = ensure_not_downgrade(target, "new", installed, Some("old"), false).unwrap_err();
        assert!(error.to_string().contains("update_build_conflict"));
        ensure_not_downgrade(target, "new", installed, Some("old"), true).unwrap();
    }

    fn archive(kind: u8, name: &[u8], tail: bool) -> Vec<u8> {
        let mut tar = vec![0; 2048];
        tar[..name.len()].copy_from_slice(name);
        tar[124..136].copy_from_slice(b"00000000003\0");
        tar[156] = kind;
        tar[148..156].fill(b' ');
        let sum: u64 = tar[..512].iter().map(|b| u64::from(*b)).sum();
        tar[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        tar[512..515].copy_from_slice(b"bin");
        if tail {
            tar[1024] = b'x';
        }
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gzip.write_all(&tar).unwrap();
        gzip.finish().unwrap()
    }

    #[test]
    fn release_archive_accepts_only_one_bounded_regular_binary() {
        assert_eq!(
            unpack_binary(&archive(b'0', b"codex-usage-monit", false), 3).unwrap(),
            b"bin"
        );
        for bytes in [
            archive(b'2', b"codex-usage-monit", false),
            archive(b'0', b"../codex-usage-monit", false),
            archive(b'0', b"codex-usage-monit", true),
        ] {
            assert!(unpack_binary(&bytes, 3).is_err());
        }
        assert!(unpack_binary(&archive(b'0', b"codex-usage-monit", false), 2).is_err());
    }

    #[test]
    fn release_manifest_rejects_duplicate_targets_and_untrusted_names() {
        let mut m = ReleaseManifest {
            schema_version: 1,
            product: "codex-usage-monit".into(),
            version: "0.6.0".into(),
            build_id: "1".repeat(64),
            protocol_version: 5,
            artifacts: vec![ReleaseArtifact {
                target: TARGETS[0].into(),
                file: artifact_name(TARGETS[0]),
                size: 10,
                sha256: "a".repeat(64),
                binary_size: 20,
                binary_sha256: "b".repeat(64),
            }],
        };
        m.validate().unwrap();
        m.artifacts[0].file = "../unexpected".into();
        assert!(m.validate().is_err());
        m.artifacts[0].file = artifact_name(TARGETS[0]);
        let duplicate =
            serde_json::from_value(serde_json::to_value(&m.artifacts[0]).unwrap()).unwrap();
        m.artifacts.push(duplicate);
        assert!(m.validate().is_err());
    }
}
