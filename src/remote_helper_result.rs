//! Internal failure envelope for the TUI's isolated remote-command child.
use crate::remote_sync::RemoteSyncError;
use crate::remote_sync_health::RemoteSyncErrorCategory;
use crate::remote_transport::RemoteTransportError;
use serde::{Deserialize, Deserializer, Serialize};
use std::io::{self, Write};

pub(crate) const HELPER_RESULT_ENV: &str = "CODEX_USAGE_MONIT_TUI_HELPER_RESULT";

// Older deployment operations attach these stable codes as anyhow contexts.
pub(crate) const DEPLOYMENT_CODES: &[&str] = &[
    "agent_version_mismatch",
    "update_entry_unmanaged",
    "update_external_install",
    "update_entry_conflict",
    "agent_node_update_failed",
    "agent_node_update_invalid",
    "service_start_timeout",
    "service_upgrade_conflict",
    "service_upgrade_unverifiable",
    "agent_recorder_upgrade_failed",
    "agent_recorder_upgrade_invalid",
    "agent_release_unavailable",
    "agent_release_mismatch",
    "agent_release_invalid",
    "agent_release_download_failed",
    "agent_artifact_missing",
    "agent_artifact_mismatch",
    "agent_checksum_mismatch",
    "agent_release_prepare_failed",
    "agent_verification_failed",
    "agent_readiness_failed",
    "agent_download_failed",
    "agent_upload_failed",
    "agent_install_failed",
    "agent_discovery_failed",
    "agent_info_invalid",
];

/// Only recognized codes can reach a trace. All human-readable context stays on stderr.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoteHelperFailure {
    #[serde(rename = "remoteHelperFailureV1")]
    kind: FailureKind,
}

#[derive(Debug, Serialize)]
struct FailureKind(&'static str);

impl<'de> Deserialize<'de> for FailureKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        DEPLOYMENT_CODES
            .iter()
            .chain(
                [
                    "configuration",
                    "policy",
                    "busy",
                    "resource_limit",
                    "local_state",
                    "protocol",
                    "process_containment",
                    "transport",
                    "remote",
                    "command_failed",
                    "ssh_timeout",
                    "agent_executable_missing",
                ]
                .iter(),
            )
            .copied()
            .find(|kind| *kind == value)
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("unknown remote helper failure"))
    }
}

impl RemoteHelperFailure {
    pub(crate) fn kind(&self) -> &'static str {
        self.kind.0
    }

    // A probe may have already printed a progress line before its final fence failed.
    pub(crate) fn write_frame(&self, mut writer: impl Write) -> io::Result<()> {
        writeln!(writer)?;
        serde_json::to_writer(&mut writer, self)?;
        writeln!(writer)
    }

    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        let kind = if let Some(failure) =
            error.downcast_ref::<crate::manual_remote_sync::ManualSyncFailure>()
        {
            sync_category(failure.category)
        } else if let Some(sync) = error.downcast_ref::<RemoteSyncError>() {
            match sync {
                RemoteSyncError::Transport(transport) => transport_kind(transport),
                _ => sync_category(RemoteSyncErrorCategory::from_sync_error(sync)),
            }
        } else if let Some(failure) =
            error.downcast_ref::<crate::release::preparation::CommandFailure>()
        {
            match (failure.stage, failure.nested_code.as_deref()) {
                ("agent_release_prepare_failed", Some(code))
                    if code.starts_with("agent_release_") || code == "agent_checksum_mismatch" =>
                {
                    recognized_deployment_code(code).unwrap_or(failure.stage)
                }
                ("agent_node_update_failed", Some(code))
                    if code.starts_with("update_") || code.starts_with("service_") =>
                {
                    recognized_deployment_code(code).unwrap_or(failure.stage)
                }
                _ => recognized_deployment_code(failure.stage).unwrap_or("command_failed"),
            }
        } else if let Some(transport) = error.downcast_ref::<RemoteTransportError>() {
            transport_kind(transport)
        } else {
            error
                .chain()
                .find_map(|cause| {
                    let context = cause.to_string();
                    let code = context
                        .split_once(':')
                        .map_or(context.as_str(), |(code, _)| code);
                    recognized_deployment_code(code)
                })
                .unwrap_or_else(
                    || match error.downcast_ref::<io::Error>().map(io::Error::kind) {
                        Some(io::ErrorKind::WouldBlock) => "busy",
                        Some(io::ErrorKind::PermissionDenied) => "policy",
                        _ => "command_failed",
                    },
                )
        };
        Self {
            kind: FailureKind(kind),
        }
    }
}

fn recognized_deployment_code(code: &str) -> Option<&'static str> {
    DEPLOYMENT_CODES
        .iter()
        .copied()
        .find(|candidate| *candidate == code)
}

fn sync_category(category: RemoteSyncErrorCategory) -> &'static str {
    match category {
        RemoteSyncErrorCategory::Configuration => "configuration",
        RemoteSyncErrorCategory::Policy => "policy",
        RemoteSyncErrorCategory::Busy => "busy",
        RemoteSyncErrorCategory::ResourceLimit => "resource_limit",
        RemoteSyncErrorCategory::LocalState => "local_state",
        RemoteSyncErrorCategory::Protocol => "protocol",
        RemoteSyncErrorCategory::Compatibility => "agent_version_mismatch",
        RemoteSyncErrorCategory::ProcessContainment => "process_containment",
        RemoteSyncErrorCategory::Transport => "transport",
        RemoteSyncErrorCategory::Remote => "remote",
    }
}

fn transport_kind(error: &RemoteTransportError) -> &'static str {
    if error.process_containment_uncertain() {
        return "process_containment";
    }
    if error.is_version_mismatch() {
        return "agent_version_mismatch";
    }
    match error {
        RemoteTransportError::Timeout { .. } => "ssh_timeout",
        RemoteTransportError::Remote(_) => "remote",
        error if error.agent_command_missing() => "agent_executable_missing",
        RemoteTransportError::Protocol(_) | RemoteTransportError::UnexpectedResponse => "protocol",
        _ => "transport",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_envelope_classifies_the_cause_without_copying_remote_text() {
        let error = anyhow::Error::new(RemoteTransportError::ExitFailure {
            code: Some(255),
            diagnostic: "agent_release_invalid: private SSH alias".into(),
        })
        .context("remote probe failed");
        let encoded = serde_json::to_string(&RemoteHelperFailure::from_error(&error)).unwrap();
        assert_eq!(encoded, r#"{"remoteHelperFailureV1":"transport"}"#);
        assert_eq!(
            serde_json::from_str::<RemoteHelperFailure>(&encoded)
                .unwrap()
                .kind(),
            "transport"
        );
        assert!(
            serde_json::from_str::<RemoteHelperFailure>(
                r#"{"remoteHelperFailureV1":"private SSH alias"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn probe_and_sync_agree_on_remote_identity_and_version_failures() {
        use crate::remote_protocol::{RemoteFailure, RemoteFailureKind};

        for (kind, expected) in [
            (RemoteFailureKind::IdentityMismatch, "remote"),
            (RemoteFailureKind::VersionMismatch, "agent_version_mismatch"),
        ] {
            let failure = RemoteFailure {
                kind,
                message: "private probe diagnostic".into(),
                retry_after_seconds: None,
            };
            let probe = anyhow::Error::new(RemoteTransportError::Remote(failure.clone()));
            let sync = anyhow::Error::new(RemoteSyncError::Remote(failure));
            assert_eq!(RemoteHelperFailure::from_error(&probe).kind(), expected);
            assert_eq!(RemoteHelperFailure::from_error(&sync).kind(), expected);
        }
    }

    #[test]
    fn ssh_exit_127_identifies_only_a_missing_agent() {
        for (diagnostic, expected) in [
            (
                "sh: codex-usage-monit: not found",
                "agent_executable_missing",
            ),
            ("sh: curl: not found", "transport"),
        ] {
            let error = anyhow::Error::new(RemoteTransportError::ExitFailure {
                code: Some(127),
                diagnostic: diagnostic.to_owned(),
            });
            assert_eq!(RemoteHelperFailure::from_error(&error).kind(), expected);
        }
    }
}
