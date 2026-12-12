//! Transactional center-side remote-delta ingestion.
//!
//! Validated pages stay in memory until one SQLite transaction commits their
//! records, live replacement, and cursor. Bootstrap pages remain invisible in
//! a staging generation until an atomic activation selects the complete stream.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::domain::{ApiCostAmount, PicoUsd};
use crate::file_lock::FileLock;
use crate::history::{
    HISTORY_METRIC_REVISION, LocalHalfHourBucket, LocalProjectUsageGroup, LocalUsageGroup,
};
use crate::remote_domain_mapping::{
    local_api_cost, local_session_usage_metrics_ref, local_token_usage,
};
use crate::remote_protocol::{
    DeltaCursor, DeltaPage, DeltaPayload, DeltaRequest, ExportRange, ProtocolRevisions,
    RemoteDeltaPayloadContext, RemoteDeltaResponse, RemoteExportRequest, RemoteExportRequestBody,
    RemoteExportResponseBody, RemotePagePayload, RemoteProjectDescriptor, RemoteSessionDigest,
    RemoteSessionDigestMutation, RemoteUsageBucket, RemoteUsageBucketMutation, SourceGeneration,
};
use crate::source_history::database;
use crate::source_history::{
    HistoryProfileId, RedactionProfile, RemoteHistoryGenerationGcOutcome,
    RemoteHistoryGenerationSweepReport, RemoteLiveScope, SessionDigestFingerprint,
    SourceBucketRecord, SourceHistoryRemoteActiveRef, SourceHistoryRemoteBinding,
    SourceHistoryRemoteGenerationId, SourceHistoryStore, SourceHistoryWriter, SourceSessionDigest,
    SourceSessionDigestRecord, validate_binding_does_not_roll_back,
};
use crate::source_identity::NodeId;
#[cfg(windows)]
use crate::source_identity::validate_windows_private_file;
use crate::source_model::{ObservedProjectKey, SessionReplicaKey};
use crate::time::{Duration, UtcTimestamp};

const INGEST_LAYOUT_DIRECTORY: &str = "remote-ingest-locks";
const INGEST_LOCK_FILE: &str = "ingest.lock";
const INGEST_STATE_FORMAT_VERSION: u32 = 4;
const INGEST_ANCHOR_FORMAT_VERSION: u32 = 1;
const INGEST_RETIREMENT_FORMAT_VERSION: u32 = 1;
const INGEST_GENERATION_PREFIX: &str = "ingest-gen-";
const INGEST_GENERATION_RANDOM_BYTES: usize = 16;
const BINDING_NAMESPACE_PREFIX: &str = "binding-sha256-";
const PREPARED_PAGE_PREFIX: &str = "page-sha256-";
const SHA256_HEX_LEN: usize = 64;
const MAX_WINDOW_MINUTES: u32 = 35 * 24 * 60;
const MAX_OVERLAP_MINUTES: u16 = 24 * 60;
const MAX_INGEST_STATE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_BINDING_NAMESPACES_PER_SOURCE: usize = 64;
const REMOTE_GENERATION_SWEEP_WORK_LIMIT: usize = 8;

/// Fixed center policy for a rolling remote-delta range.
///
/// Exact `from`/`to` timestamps move with each completed sync; their duration,
/// overlap behavior, and live-state policy do not.  Multi-page continuations
/// additionally remain bound to the exact first-page range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteDeltaRangePolicy {
    window_minutes: NonZeroU32,
    overlap_minutes: u16,
    include_live: bool,
}

impl RemoteDeltaRangePolicy {
    pub fn new(
        window_minutes: NonZeroU32,
        overlap_minutes: u16,
        include_live: bool,
    ) -> io::Result<Self> {
        let policy = Self {
            window_minutes,
            overlap_minutes,
            include_live,
        };
        policy.validate()?;
        Ok(policy)
    }

    pub fn window_minutes(&self) -> NonZeroU32 {
        self.window_minutes
    }

    pub fn overlap_minutes(&self) -> u16 {
        self.overlap_minutes
    }

    pub fn include_live(&self) -> bool {
        self.include_live
    }

    fn validate(&self) -> io::Result<()> {
        if self.window_minutes.get() > MAX_WINDOW_MINUTES {
            return Err(invalid_data(
                "remote ingest range policy exceeds the retained 35-day window",
            ));
        }
        if self.overlap_minutes > MAX_OVERLAP_MINUTES {
            return Err(invalid_data(
                "remote ingest range policy overlap exceeds 24 hours",
            ));
        }
        Ok(())
    }

    fn validate_request(&self, request: &DeltaRequest) -> io::Result<()> {
        let expected = Duration::minutes(i64::from(self.window_minutes.get()));
        if request.range.to.signed_duration_since(request.range.from) != expected
            || request.overlap_minutes != self.overlap_minutes
            || request.include_live != self.include_live
        {
            return Err(invalid_data(
                "remote delta request does not match its fixed ingest range policy",
            ));
        }
        Ok(())
    }
}

/// Exact durable namespace binding.  Changing any member requires a separate
/// state namespace/bootstrap and can never silently reuse the old cursor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteDeltaIngestBinding {
    #[serde(
        default = "legacy_quota_protocol_version",
        skip_serializing_if = "is_legacy_quota_protocol_version"
    )]
    protocol_version: u32,
    profile_id: HistoryProfileId,
    source: SourceGeneration,
    redaction_profile: RedactionProfile,
    revisions: ProtocolRevisions,
    range_policy: RemoteDeltaRangePolicy,
}

fn legacy_quota_protocol_version() -> u32 {
    4
}

fn is_legacy_quota_protocol_version(version: &u32) -> bool {
    *version == legacy_quota_protocol_version()
}

impl RemoteDeltaIngestBinding {
    pub fn new(
        profile_id: HistoryProfileId,
        source: SourceGeneration,
        redaction_profile: RedactionProfile,
        revisions: ProtocolRevisions,
        range_policy: RemoteDeltaRangePolicy,
    ) -> io::Result<Self> {
        let binding = Self {
            protocol_version: crate::remote_protocol::REMOTE_PROTOCOL_VERSION,
            profile_id,
            source,
            redaction_profile,
            revisions,
            range_policy,
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn profile_id(&self) -> &HistoryProfileId {
        &self.profile_id
    }

    pub fn source(&self) -> &SourceGeneration {
        &self.source
    }

    pub fn redaction_profile(&self) -> RedactionProfile {
        self.redaction_profile
    }

    pub fn revisions(&self) -> &ProtocolRevisions {
        &self.revisions
    }

    pub fn range_policy(&self) -> &RemoteDeltaRangePolicy {
        &self.range_policy
    }

    fn validate(&self) -> io::Result<()> {
        self.range_policy.validate()?;
        if self.revisions.metric.get() != HISTORY_METRIC_REVISION {
            return Err(invalid_data(
                "remote ingest metric revision cannot be represented by source history",
            ));
        }
        Ok(())
    }

    fn validate_exchange(
        &self,
        request: &RemoteExportRequest,
        response: &RemoteDeltaResponse,
    ) -> io::Result<()> {
        response
            .validate_for_request(request)
            .map_err(|error| invalid_data(format!("remote delta exchange is invalid: {error}")))?;
        if request.protocol_version != self.protocol_version
            || request.expected_source.as_ref() != Some(&self.source)
            || request.redaction_profile != self.redaction_profile
            || response.source != self.source
            || response.redaction_profile != self.redaction_profile
            || response.revisions != self.revisions
        {
            return Err(invalid_data(
                "remote delta exchange does not match its durable ingest binding",
            ));
        }
        let RemoteExportRequestBody::Delta(delta) = &request.request else {
            return Err(invalid_data("remote ingest accepts only delta requests"));
        };
        self.range_policy.validate_request(delta)
    }
}

/// Opaque center-owned generation for one materialized history snapshot.
#[derive(Clone, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RemoteHistoryGenerationId(String);

impl RemoteHistoryGenerationId {
    pub fn generate() -> io::Result<Self> {
        let mut random = [0_u8; INGEST_GENERATION_RANDOM_BYTES];
        getrandom::fill(&mut random).map_err(|error| {
            io::Error::other(format!(
                "could not generate remote history generation: {error}"
            ))
        })?;
        if random.iter().all(|byte| *byte == 0) {
            return Err(io::Error::other(
                "secure random provider returned an unusable history generation",
            ));
        }
        let mut value = String::with_capacity(INGEST_GENERATION_PREFIX.len() + random.len() * 2);
        value.push_str(INGEST_GENERATION_PREFIX);
        append_lower_hex(&mut value, &random);
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn validate(&self) -> io::Result<()> {
        validate_prefixed_hex(
            &self.0,
            INGEST_GENERATION_PREFIX,
            INGEST_GENERATION_RANDOM_BYTES * 2,
            "remote history generation",
        )
    }
}

impl fmt::Display for RemoteHistoryGenerationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Content identity for one validated page.
#[derive(Clone, Debug, Hash, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PreparedRemoteDeltaPageId(String);

impl PreparedRemoteDeltaPageId {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn validate(&self) -> io::Result<()> {
        validate_prefixed_hex(
            &self.0,
            PREPARED_PAGE_PREFIX,
            SHA256_HEX_LEN,
            "prepared remote delta page ID",
        )
    }
}

impl fmt::Display for PreparedRemoteDeltaPageId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The exact SQL generation that receives one validated page.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "targetKind", content = "target", rename_all = "snake_case")]
pub enum RemoteDeltaApplyTarget {
    Active {
        expected_generation: RemoteHistoryGenerationId,
    },
    Staging(RemoteHistoryGenerationId),
}

impl RemoteDeltaApplyTarget {
    pub fn resulting_generation(&self) -> &RemoteHistoryGenerationId {
        match self {
            Self::Active {
                expected_generation,
            } => expected_generation,
            Self::Staging(generation) => generation,
        }
    }

    fn validate(&self) -> io::Result<()> {
        self.resulting_generation().validate()
    }
}

/// Source-history mutations decoded from one already validated remote page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteDeltaHistoryRecords {
    pub bucket_records: Vec<SourceBucketRecord>,
    pub session_digest_records: Vec<SourceSessionDigestRecord>,
    pub quota_records: Vec<crate::remote_quota::RemoteQuotaChange>,
}

/// Validated in-memory page and its source-owned mutations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedRemoteDeltaPage {
    pub id: PreparedRemoteDeltaPageId,
    pub target: RemoteDeltaApplyTarget,
    pub records: RemoteDeltaHistoryRecords,
    pub next_cursor: DeltaCursor,
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBootstrapActivation {
    pub generation: RemoteHistoryGenerationId,
    pub cursor: DeltaCursor,
}

/// Best-effort cleanup performed only after the durable ingest transition has
/// committed. A deferred cleanup never makes the already-committed page or
/// activation ambiguous; a later orphan sweep may safely retry it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteGenerationCleanup {
    NotRequired,
    Completed(RemoteHistoryGenerationGcOutcome),
    Deferred {
        error_kind: io::ErrorKind,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDeltaCommitReport {
    pub cleanup: RemoteGenerationCleanup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBootstrapActivationReport {
    pub activation: RemoteBootstrapActivation,
    pub cleanup: RemoteGenerationCleanup,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDeltaIngestStatus {
    pub active_generation: Option<RemoteHistoryGenerationId>,
    pub active_cursor: Option<DeltaCursor>,
    pub bootstrap_generation: Option<RemoteHistoryGenerationId>,
    pub bootstrap_cursor: Option<DeltaCursor>,
    pub pending_page: Option<PreparedRemoteDeltaPageId>,
    pub activation_required: bool,
    pub deferred_cleanup_count: usize,
}

/// Durable position for constructing the next transport request.  A present
/// `exact_range` is a pagination fence: the caller must reuse it verbatim
/// instead of recomputing a rolling range after process restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDeltaNextRequestPosition {
    pub delta_cursor: Option<DeltaCursor>,
    pub exact_range: Option<ExportRange>,
    pub known_live_revision: Option<NonZeroU64>,
}

/// Center-side SQL namespace for one profile/source/privacy binding.
#[derive(Clone, Debug)]
pub struct RemoteDeltaIngestStateStore {
    history_store: SourceHistoryStore,
    binding: RemoteDeltaIngestBinding,
    binding_namespace: String,
}

/// A validated cursor bound to its original persistent namespace before publication.
struct PreparedIngestState {
    key: String,
    payload: Vec<u8>,
}

impl PreparedIngestState {
    fn publish(self, connection: &rusqlite::Connection) -> io::Result<()> {
        database::set_encoded_state(connection, &self.key, &self.payload)
    }
}

/// Result of one bounded center-ingest privacy retirement pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteIngestProfileRetirementStatus {
    NotRequired,
    Complete,
    Pending,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRemoteIngestProfileRetirement {
    format_version: u32,
    profile_id: HistoryProfileId,
    source_id: NodeId,
    retiring_profile: RedactionProfile,
    replacement_profile: RedactionProfile,
}

impl StoredRemoteIngestProfileRetirement {
    fn preview_to_redacted(profile_id: HistoryProfileId, source_id: NodeId) -> Self {
        Self {
            format_version: INGEST_RETIREMENT_FORMAT_VERSION,
            profile_id,
            source_id,
            retiring_profile: RedactionProfile::PreviewEnabled,
            replacement_profile: RedactionProfile::Redacted,
        }
    }

    fn validate(&self, profile_id: &HistoryProfileId, source_id: &NodeId) -> io::Result<()> {
        if self.format_version != INGEST_RETIREMENT_FORMAT_VERSION
            || &self.profile_id != profile_id
            || &self.source_id != source_id
            || self.retiring_profile != RedactionProfile::PreviewEnabled
            || self.replacement_profile != RedactionProfile::Redacted
        {
            return Err(invalid_data(
                "remote ingest retirement marker does not match its namespace",
            ));
        }
        Ok(())
    }
}

/// Durably queues retirement of every PreviewEnabled ingest binding for one
/// source. Its SQL marker lives outside the retired privacy namespace and
/// remains until explicit source purge, so repeated retirement is idempotent.
///
/// Callers must already hold the exact remotes-config fence. `writer` proves
/// the redacted v2 ownership epoch and serializes this transition with every
/// cooperative history/ingest writer.
pub(crate) fn queue_remote_preview_ingest_retirement(
    history_store: &SourceHistoryStore,
    source_id: &NodeId,
    writer: &SourceHistoryWriter<'_, '_, '_>,
) -> io::Result<RemoteIngestProfileRetirementStatus> {
    let db = history_store.sqlite_database();
    validate_ingest_retirement_writer(history_store, writer)?;
    db.write_nowait(|connection| {
        let prefix = sqlite_ingest_source_prefix(
            history_store.profile_id(),
            RedactionProfile::PreviewEnabled,
            source_id,
        );
        let key = sqlite_ingest_retirement_key(history_store.profile_id(), source_id);
        let existing: Option<StoredRemoteIngestProfileRetirement> =
            database::state(connection, &key)?;
        if let Some(existing) = &existing {
            existing.validate(history_store.profile_id(), source_id)?;
        }
        if existing.is_none()
            && database::states::<StoredRemoteDeltaIngestState>(connection, &prefix)?.is_empty()
        {
            return Ok(RemoteIngestProfileRetirementStatus::NotRequired);
        }
        database::set_state(
            connection,
            &key,
            &StoredRemoteIngestProfileRetirement::preview_to_redacted(
                history_store.profile_id().clone(),
                source_id.clone(),
            ),
        )?;
        writer.validate()?;
        Ok(RemoteIngestProfileRetirementStatus::Pending)
    })
}

/// Makes one bounded, crash-recoverable cleanup pass over a queued preview
/// ingest namespace. Its SQL write transaction checks source metadata under
/// the caller's exact config fence and this function's writer authority. A still-visible
/// PreviewEnabled source is never touched even if a marker was published
/// immediately before a process crash.
pub(crate) fn retry_remote_preview_ingest_retirement(
    history_store: &SourceHistoryStore,
    source_id: &NodeId,
    writer: &SourceHistoryWriter<'_, '_, '_>,
) -> io::Result<RemoteIngestProfileRetirementStatus> {
    let db = history_store.sqlite_database();
    validate_ingest_retirement_writer(history_store, writer)?;
    db.write_nowait(|connection| {
        let metadata = history_store.sqlite_source_metadata(connection, source_id, None)?;
        if metadata.kind() != crate::source_history::SourceKind::Ssh {
            return Err(invalid_data(
                "remote SQL ingest retirement requires an SSH source",
            ));
        }
        if metadata.aggregate_redaction_profile() != RedactionProfile::Redacted {
            return Ok(RemoteIngestProfileRetirementStatus::Pending);
        }
        let key = sqlite_ingest_retirement_key(history_store.profile_id(), source_id);
        let marker: Option<StoredRemoteIngestProfileRetirement> =
            database::state(connection, &key)?;
        if let Some(marker) = &marker {
            marker.validate(history_store.profile_id(), source_id)?;
        }
        let removed = sqlite_remove_ingest_namespace(
            connection,
            history_store.profile_id(),
            source_id,
            RedactionProfile::PreviewEnabled,
        )?;
        if marker.is_none() && !removed {
            return Ok(RemoteIngestProfileRetirementStatus::NotRequired);
        }
        database::set_state(
            connection,
            &key,
            &StoredRemoteIngestProfileRetirement::preview_to_redacted(
                history_store.profile_id().clone(),
                source_id.clone(),
            ),
        )?;
        writer.validate()?;
        Ok(RemoteIngestProfileRetirementStatus::Complete)
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RemoteIngestSourcePurgeReport {
    pub namespaces_removed: usize,
}

/// Removes only this SSH source's SQL cursor and ingest retirement state.
/// The caller holds the configuration fence and matching writer authority.
pub(crate) fn purge_remote_ingest_state_for_source(
    history_store: &SourceHistoryStore,
    source_id: &NodeId,
    writer: &SourceHistoryWriter<'_, '_, '_>,
) -> io::Result<RemoteIngestSourcePurgeReport> {
    let db = history_store.sqlite_database();
    writer.validate_store_binding(history_store)?;
    db.write_nowait(|connection| {
        let mut report = RemoteIngestSourcePurgeReport::default();
        for redaction in [RedactionProfile::Redacted, RedactionProfile::PreviewEnabled] {
            if sqlite_remove_ingest_namespace(
                connection,
                history_store.profile_id(),
                source_id,
                redaction,
            )? {
                report.namespaces_removed += 1;
            }
        }
        let key = sqlite_ingest_retirement_key(history_store.profile_id(), source_id);
        if let Some(marker) =
            database::state::<StoredRemoteIngestProfileRetirement>(connection, &key)?
        {
            marker.validate(history_store.profile_id(), source_id)?;
            database::delete_state(connection, &key)?;
            report.namespaces_removed += 1;
        }
        writer.validate()?;
        Ok(report)
    })
}

impl RemoteDeltaIngestStateStore {
    pub fn new(
        history_store: SourceHistoryStore,
        binding: RemoteDeltaIngestBinding,
    ) -> io::Result<Self> {
        if history_store.profile_id() != binding.profile_id() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "remote ingest binding profile does not match its history store",
            ));
        }
        binding.validate()?;
        let binding_namespace = binding_namespace_component(&binding)?;
        Ok(Self {
            history_store,
            binding,
            binding_namespace,
        })
    }

    pub fn binding(&self) -> &RemoteDeltaIngestBinding {
        &self.binding
    }

    pub fn namespace_directory(&self) -> PathBuf {
        self.source_namespace_directory()
            .join(&self.binding_namespace)
    }

    fn source_namespace_directory(&self) -> PathBuf {
        self.history_store
            .state_root()
            .join(INGEST_LAYOUT_DIRECTORY)
            .join(self.binding.profile_id.as_str())
            .join(self.binding.redaction_profile.directory_name())
            .join(self.binding.source.node_id.as_str())
    }

    fn lock_path(&self) -> PathBuf {
        self.source_namespace_directory().join(INGEST_LOCK_FILE)
    }

    /// Takes the source/profile ingest lock without waiting.
    pub fn try_begin(&self) -> io::Result<RemoteDeltaIngestSession<'_>> {
        self.history_store
            .prepare_private_directory(&self.source_namespace_directory())?;
        let lock_path = self.lock_path();
        let lock = try_lock_private_lock(&lock_path, open_private_lock(&lock_path)?)?;
        self.validate_namespace()?;
        let state = self.load_or_create_state()?;
        Ok(RemoteDeltaIngestSession {
            store: self,
            lock,
            state,
        })
    }

    fn sqlite_state_key(&self) -> String {
        sqlite_ingest_state_key(&self.binding, &self.binding_namespace)
    }

    fn sqlite_anchor_key(&self) -> String {
        sqlite_ingest_anchor_key(&self.binding, &self.binding_namespace)
    }

    fn sqlite_source_prefix(&self) -> String {
        sqlite_ingest_source_prefix(
            &self.binding.profile_id,
            self.binding.redaction_profile,
            &self.binding.source.node_id,
        )
    }

    fn validate_namespace(&self) -> io::Result<()> {
        self.binding.validate()?;
        self.history_store
            .validate_private_path(&self.source_namespace_directory())
    }

    fn load_or_create_state(&self) -> io::Result<StoredRemoteDeltaIngestState> {
        let db = self.history_store.sqlite_database();
        if db.exists()? {
            let ready = db.read(|connection| {
                let state: Option<StoredRemoteDeltaIngestState> =
                    database::state(connection, &self.sqlite_state_key())?;
                let anchor: Option<StoredRemoteDeltaIngestAnchor> =
                    database::state(connection, &self.sqlite_anchor_key())?;
                if let Some(anchor) = &anchor {
                    anchor.validate(&self.binding)?;
                }
                match (state, anchor) {
                    (Some(state), Some(_)) => {
                        state.validate(&self.binding)?;
                        Ok(Some(state))
                    }
                    (None, Some(_)) => Err(invalid_data(
                        "remote SQL ingest state is missing from an initialized namespace",
                    )),
                    _ => Ok(None),
                }
            })?;
            if let Some(state) = ready {
                return Ok(state);
            }
        }
        db.write(|connection| {
            let key = self.sqlite_state_key();
            let existing: Option<StoredRemoteDeltaIngestState> = database::state(connection, &key)?;
            let anchor: Option<StoredRemoteDeltaIngestAnchor> =
                database::state(connection, &self.sqlite_anchor_key())?;
            if let Some(anchor) = &anchor {
                anchor.validate(&self.binding)?;
            }
            if existing.is_none() && anchor.is_some() {
                return Err(invalid_data(
                    "remote SQL ingest state is missing from an initialized namespace",
                ));
            }
            let existing_count = database::states::<StoredRemoteDeltaIngestState>(
                connection,
                &self.sqlite_source_prefix(),
            )?
            .len();
            if existing.is_none() && existing_count >= MAX_BINDING_NAMESPACES_PER_SOURCE {
                return Err(invalid_data(
                    "remote SQL ingest binding namespace count exceeds its bound",
                ));
            }
            let initialize = existing.is_none();
            let state =
                existing.unwrap_or_else(|| StoredRemoteDeltaIngestState::new(self.binding.clone()));
            state.validate(&self.binding)?;
            if initialize {
                database::set_state(connection, &key, &state)?;
            }
            if anchor.is_none() {
                database::set_state(
                    connection,
                    &self.sqlite_anchor_key(),
                    &StoredRemoteDeltaIngestAnchor {
                        format_version: INGEST_ANCHOR_FORMAT_VERSION,
                        binding: self.binding.clone(),
                    },
                )?;
            }
            Ok(state)
        })
    }

    fn prepare_state(
        &self,
        state: &StoredRemoteDeltaIngestState,
    ) -> io::Result<PreparedIngestState> {
        state.validate(&self.binding)?;
        let encoded = serde_json::to_vec(state).map_err(|error| invalid_data(error.to_string()))?;
        if encoded.len() as u64 > MAX_INGEST_STATE_BYTES {
            return Err(invalid_data(
                "remote SQL ingest state exceeds its size bound",
            ));
        }
        Ok(PreparedIngestState {
            key: self.sqlite_state_key(),
            payload: encoded,
        })
    }

    /// A cursor can only update the selected generation. A bootstrap can
    /// continue against its expected manifest or finish an idempotent
    /// activation of its own generation. Once another generation is selected,
    /// older namespaces with neither path cannot publish again.
    fn reconcile_history_generations_on(
        &self,
        connection: &rusqlite::Connection,
    ) -> io::Result<BTreeSet<SourceHistoryRemoteGenerationId>> {
        let active = self.history_store.active_remote_history_ref_on(
            connection,
            &self.binding.source.node_id,
            self.binding.redaction_profile,
        )?;
        let states = database::states::<StoredRemoteDeltaIngestState>(
            connection,
            &self.sqlite_source_prefix(),
        )?;
        let anchor_prefix = sqlite_ingest_anchor_prefix(
            &self.binding.profile_id,
            self.binding.redaction_profile,
            &self.binding.source.node_id,
        );
        let anchors =
            database::states::<StoredRemoteDeltaIngestAnchor>(connection, &anchor_prefix)?;
        if states.len() > MAX_BINDING_NAMESPACES_PER_SOURCE
            || anchors.len() > MAX_BINDING_NAMESPACES_PER_SOURCE
        {
            return Err(invalid_data(
                "remote SQL ingest binding namespace count exceeds its bound",
            ));
        }
        let mut anchors = anchors.into_iter().collect::<BTreeMap<_, _>>();
        let mut protected = BTreeSet::new();
        let mut obsolete = Vec::new();
        let mut found_session = false;
        for (key, state) in states {
            state.validate(&state.binding)?;
            let namespace = binding_namespace_component(&state.binding)?;
            if key != sqlite_ingest_state_key(&state.binding, &namespace) {
                return Err(invalid_data(
                    "remote SQL ingest state key does not match its binding",
                ));
            }
            let anchor_key = sqlite_ingest_anchor_key(&state.binding, &namespace);
            let anchor = anchors.remove(&anchor_key).ok_or_else(|| {
                invalid_data("remote SQL ingest anchor is missing from an initialized namespace")
            })?;
            anchor.validate(&state.binding)?;

            let mut roots = BTreeSet::new();
            collect_state_history_generations(&state, &mut roots)?;
            let current = state.binding == self.binding;
            found_session |= current;
            // A missing manifest cannot prove supersession. Retain the locked
            // session too, including any page prepared only in memory.
            if !current
                && active
                    .as_ref()
                    .is_some_and(|manifest| !roots.contains(manifest.generation()))
            {
                obsolete.push((key, anchor_key));
            } else {
                protected.extend(roots);
            }
        }
        if !found_session || !anchors.is_empty() {
            return Err(invalid_data(
                "remote SQL ingest state is missing from an initialized namespace",
            ));
        }
        // Drop each cursor together with its immutable anchor. Its retired
        // queue is redundant because the bounded sweep also sees orphans.
        for (state_key, anchor_key) in obsolete {
            database::delete_state(connection, &state_key)?;
            database::delete_state(connection, &anchor_key)?;
        }
        Ok(protected)
    }

    fn remove_durable_retirement(
        &self,
        connection: &rusqlite::Connection,
        candidate: &RemoteHistoryGenerationId,
    ) -> io::Result<()> {
        // A prepared page is session-local. Only mutate the cursor that actually committed.
        let mut durable: StoredRemoteDeltaIngestState =
            database::state(connection, &self.sqlite_state_key())?
                .ok_or_else(|| invalid_data("remote ingest state disappeared before cleanup"))?;
        durable.validate(&self.binding)?;
        durable.retired_generations.retain(|item| item != candidate);
        self.prepare_state(&durable)?.publish(connection)
    }
}

/// Locked state-machine session.  Transport should not be run while holding
/// this lock; prepare/acknowledge are short local persistence sections.
pub struct RemoteDeltaIngestSession<'a> {
    store: &'a RemoteDeltaIngestStateStore,
    lock: FileLock,
    state: StoredRemoteDeltaIngestState,
}

impl fmt::Debug for RemoteDeltaIngestSession<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RemoteDeltaIngestSession")
            .field("binding", self.store.binding())
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl RemoteDeltaIngestSession<'_> {
    pub fn status(&self) -> RemoteDeltaIngestStatus {
        RemoteDeltaIngestStatus {
            active_generation: self
                .state
                .active
                .as_ref()
                .map(|active| active.generation.clone()),
            active_cursor: self.state.active.as_ref().map(|active| active.cursor),
            bootstrap_generation: self
                .state
                .bootstrap
                .as_ref()
                .map(|bootstrap| bootstrap.generation.clone()),
            bootstrap_cursor: self
                .state
                .bootstrap
                .as_ref()
                .and_then(|bootstrap| bootstrap.cursor),
            pending_page: self
                .state
                .pending
                .as_ref()
                .map(|pending| pending.id.clone()),
            activation_required: self
                .state
                .bootstrap
                .as_ref()
                .is_some_and(|bootstrap| bootstrap.ready_to_activate),
            deferred_cleanup_count: self.state.retired_generations.len(),
        }
    }

    /// Only run before sending a request. A different binding may have won
    /// first publication while this one was paused, leaving no prior active
    /// generation to trigger cleanup. Never rebase an in-flight response.
    pub(crate) fn discard_superseded_position(
        &mut self,
        writer: &SourceHistoryWriter<'_, '_, '_>,
    ) -> io::Result<()> {
        self.validate_history_writer(writer)?;
        if self.state.pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "cannot reset an ingest position with a pending page",
            ));
        }
        let store = &self.store.history_store;
        let binding = &self.store.binding;
        let source = &binding.source.node_id;
        let Some(active) = store.active_remote_history_ref(source, binding.redaction_profile)?
        else {
            if binding.redaction_profile == RedactionProfile::PreviewEnabled {
                self.finish_interrupted_preview_retirement(writer)?;
            }
            return Ok(());
        };
        validate_binding_does_not_roll_back(active.binding(), &source_history_binding(binding)?)?;
        let mut roots = BTreeSet::new();
        collect_state_history_generations(&self.state, &mut roots)?;
        if roots.is_empty() || roots.contains(active.generation()) {
            return Ok(());
        }
        // Reuse the immutable binding anchor. The normal bounded sweep below
        // reclaims any abandoned generations after the reset is durable.
        let next = StoredRemoteDeltaIngestState::new(binding.clone());
        let prepared = self.store.prepare_state(&next)?;
        store.sqlite_database().write(|connection| {
            if store
                .active_remote_history_ref_on(connection, source, binding.redaction_profile)?
                .as_ref()
                != Some(&active)
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "remote active history changed before ingest recovery",
                ));
            }
            prepared.publish(connection)?;
            self.validate_fence()?;
            writer.validate()
        })?;
        self.state = next;
        Ok(())
    }

    // Older redacted syncs could delete a hidden bootstrap before writing
    // the retirement marker. Conversely, the marker outlives retirement and
    // can coexist with a new bootstrap. Check the actual staged generation.
    fn finish_interrupted_preview_retirement(
        &mut self,
        writer: &SourceHistoryWriter<'_, '_, '_>,
    ) -> io::Result<()> {
        let store = &self.store.history_store;
        let binding = &self.store.binding;
        let source = &binding.source.node_id;
        let profile = store.profile_id();
        let next = StoredRemoteDeltaIngestState::new(binding.clone());
        let reset = store.sqlite_database().write(|connection| {
            let key = sqlite_ingest_retirement_key(profile, source);
            if let Some(marker) =
                database::state::<StoredRemoteIngestProfileRetirement>(connection, &key)?
            {
                marker.validate(profile, source)?;
            }
            if store
                .sqlite_source_metadata(connection, source, None)?
                .aggregate_redaction_profile()
                != RedactionProfile::Redacted
            {
                return Ok(false);
            }
            if let Some(bootstrap) = &self.state.bootstrap {
                if store.has_remote_history_generation_on(
                    connection,
                    source,
                    binding.redaction_profile,
                    &source_history_generation(&bootstrap.generation)?,
                    &source_history_binding(binding)?,
                )? {
                    return Ok(false);
                }
            } else if self.state.active.is_none() {
                return Ok(false);
            }
            // Only reset this binding. A different catalog may already have
            // started a valid bootstrap since the interrupted retirement.
            self.store.prepare_state(&next)?.publish(connection)?;
            self.validate_fence()?;
            writer.validate()?;
            Ok(true)
        })?;
        if reset {
            self.state = next;
        }
        Ok(())
    }

    /// Recover only before transport. A different catalog's interrupted
    /// bootstrap may have replaced the shared live journal while leaving this
    /// cursor valid for historical records. Only a fresh first page may
    /// replace that journal. A missing live snapshot can resume normally.
    pub(crate) fn preflight_position(
        &mut self,
        writer: &SourceHistoryWriter<'_, '_, '_>,
    ) -> io::Result<RemoteDeltaNextRequestPosition> {
        self.validate_history_writer(writer)?;
        let position = self.next_request_position()?;
        let binding = &self.store.binding;
        if binding.range_policy.include_live()
            && position.known_live_revision.is_none()
            && let Some(cursor) = position.delta_cursor
            && self
                .store
                .history_store
                .remote_ingest_live_journal(&binding.source.node_id, binding.redaction_profile)?
                .is_some_and(|journal| journal != cursor.generation)
        {
            self.create_fresh_bootstrap(writer)?;
            return self.next_request_position();
        }
        Ok(position)
    }

    /// Returns both the cursor and any exact multi-page range fence.  The
    /// range is durable so pagination can resume after a process restart even
    /// though the ordinary rolling range has advanced with wall-clock time.
    pub fn next_request_position(&self) -> io::Result<RemoteDeltaNextRequestPosition> {
        self.validate_fence()?;
        let journal_generation = match &self.state.bootstrap {
            Some(bootstrap) => bootstrap.cursor.map(|cursor| cursor.generation),
            None => self
                .state
                .active
                .as_ref()
                .map(|active| active.cursor.generation),
        };
        let known_live_revision = self.store.history_store.remote_live_revision_in_scope(
            &self.store.binding.source,
            &self.store.binding.revisions,
            self.store.binding.redaction_profile,
            journal_generation,
            RemoteLiveScope::Ingest,
        )?;
        if self.state.pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "commit or discard the prepared page before another request",
            ));
        }
        if let Some(bootstrap) = &self.state.bootstrap {
            if bootstrap.ready_to_activate {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "a completed bootstrap must be activated before another request",
                ));
            }
            return Ok(RemoteDeltaNextRequestPosition {
                delta_cursor: bootstrap.cursor,
                exact_range: bootstrap.cursor.and(bootstrap.exact_range.clone()),
                known_live_revision,
            });
        }
        Ok(match &self.state.active {
            Some(active) => RemoteDeltaNextRequestPosition {
                delta_cursor: Some(active.cursor),
                exact_range: active.continuation_range.clone(),
                known_live_revision,
            },
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "initial remote bootstrap must be initialized with a history writer before transport",
                ));
            }
        })
    }

    /// Starts a fresh bootstrap after cursor expiry while retaining the old
    /// active generation for readers. Repeated calls before the first page are
    /// idempotent.
    pub fn start_bootstrap(
        &mut self,
        writer: &SourceHistoryWriter<'_, '_, '_>,
    ) -> io::Result<RemoteHistoryGenerationId> {
        self.validate_fence()?;
        self.validate_history_writer(writer)?;
        if self.state.pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "cannot start bootstrap while a page prepared page is pending",
            ));
        }
        if let Some(bootstrap) = &self.state.bootstrap {
            return Ok(bootstrap.generation.clone());
        }
        self.create_fresh_bootstrap(writer)
    }

    /// Replaces an expired bootstrap continuation with a fresh cursorless
    /// staging generation. The caller must first validate a fully bound
    /// `CursorExpired` response; ordinary startup should use
    /// [`Self::start_bootstrap`] so an in-progress bootstrap is resumed.
    pub fn restart_bootstrap_after_cursor_expiry(
        &mut self,
        writer: &SourceHistoryWriter<'_, '_, '_>,
    ) -> io::Result<RemoteHistoryGenerationId> {
        self.validate_fence()?;
        self.validate_history_writer(writer)?;
        self.create_fresh_bootstrap(writer)
    }

    fn create_fresh_bootstrap(
        &mut self,
        writer: &SourceHistoryWriter<'_, '_, '_>,
    ) -> io::Result<RemoteHistoryGenerationId> {
        if self.state.pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "cannot start bootstrap while a page prepared page is pending",
            ));
        }
        let retired_staging = self
            .state
            .bootstrap
            .as_ref()
            .map(|bootstrap| bootstrap.generation.clone());
        let generation = RemoteHistoryGenerationId::generate()?;
        let history_generation = source_history_generation(&generation)?;
        let history_binding = source_history_binding(&self.store.binding)?;
        let store = &self.store.history_store;
        let next = store.sqlite_database().write(|connection| {
            let active_ref = store.active_remote_history_ref_on(
                connection,
                &self.store.binding.source.node_id,
                self.store.binding.redaction_profile,
            )?;
            let expected_active = active_ref
                .as_ref()
                .map(stored_active_ref_from_history)
                .transpose()?;
            if let Some(active) = &self.state.active {
                let expected_active = expected_active.as_ref().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "ingest active generation has no matching history manifest",
                    )
                })?;
                if expected_active.generation != active.generation
                    || expected_active.source != self.store.binding.source
                    || expected_active.revisions != self.store.binding.revisions
                {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "ingest active generation does not match the history manifest binding",
                    ));
                }
            }
            store.ensure_remote_history_generation_on(
                connection,
                &self.store.binding.source.node_id,
                self.store.binding.redaction_profile,
                &history_generation,
                &history_binding,
            )?;
            let mut next = self.state.clone();
            next.bootstrap = Some(StoredBootstrap {
                generation: generation.clone(),
                expected_active,
                exact_range: None,
                cursor: None,
                ready_to_activate: false,
            });
            if let Some(retired) = &retired_staging {
                queue_retired_generation(&mut next, retired);
            }
            self.store.prepare_state(&next)?.publish(connection)?;
            self.validate_fence()?;
            writer.validate()?;
            Ok(next)
        })?;
        self.state = next;
        if let Some(retired) = &retired_staging {
            let _ = cleanup_retired_generation_after_commit(self, writer, retired);
        }
        Ok(generation)
    }

    /// Validates a response and prepares its mutations in memory. No cursor or
    /// data changes until the caller commits the whole page transaction.
    pub fn prepare_page(
        &mut self,
        request: &RemoteExportRequest,
        response: &RemoteDeltaResponse,
        received_at: UtcTimestamp,
    ) -> io::Result<PreparedRemoteDeltaPage> {
        self.validate_fence()?;
        if self.state.pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "commit or discard the already prepared page first",
            ));
        }
        self.store.binding.validate_exchange(request, response)?;
        let delta_request = delta_request(request)?;
        let (page, payload) = delta_response_page(response)?;
        let records = history_records_from_payload(
            &self.store.binding.source.node_id,
            self.store.binding.redaction_profile,
            payload,
        )?;
        let target = self.prepare_target(delta_request)?;
        let id = pending_page_id_from_parts(&target, request, response, received_at)?;
        let pending = StoredPendingPage {
            id: id.clone(),
            target,
            request: request.clone(),
            response: response.clone(),
            received_at,
        };
        pending.validate(&self.store.binding)?;

        let mut next = self.state.clone();
        if let Some(bootstrap) = next.bootstrap.as_mut()
            && bootstrap.exact_range.is_none()
        {
            bootstrap.exact_range = Some(delta_request.range.clone());
        }
        next.pending = Some(pending.clone());
        next.validate(&self.store.binding)?;
        self.state = next;
        Ok(prepared_from_pending(&pending, records, page))
    }

    /// Returns this session's prepared page. A process restart discards uncommitted
    /// responses and requests them again from the unchanged durable cursor.
    pub fn pending_page(&self) -> io::Result<Option<PreparedRemoteDeltaPage>> {
        self.validate_fence()?;
        self.state
            .pending
            .as_ref()
            .map(|pending| {
                let (page, payload) = delta_response_page(&pending.response)?;
                let records = history_records_from_payload(
                    &self.store.binding.source.node_id,
                    self.store.binding.redaction_profile,
                    payload,
                )?;
                Ok(prepared_from_pending(pending, records, page))
            })
            .transpose()
    }

    /// Advances the cursor inside the page transaction after applying all records.
    /// Bootstrap pages advance only staging state; the final page transitions
    /// to `activation_required` while the old active generation remains intact.
    fn state_after_page(
        &self,
        id: &PreparedRemoteDeltaPageId,
    ) -> io::Result<StoredRemoteDeltaIngestState> {
        let pending = self
            .state
            .pending
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no pending delta page"))?;
        if &pending.id != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "prepared page ID does not match the prepared page",
            ));
        }
        let delta_request = delta_request(&pending.request)?;
        let (page, _) = delta_response_page(&pending.response)?;
        let mut next = self.state.clone();
        match &pending.target {
            RemoteDeltaApplyTarget::Active {
                expected_generation,
            } => {
                let active = next
                    .active
                    .as_mut()
                    .ok_or_else(|| invalid_data("prepared active page has no active generation"))?;
                if &active.generation != expected_generation {
                    return Err(invalid_data(
                        "prepared page targets the wrong active generation",
                    ));
                }
                active.cursor = page.next_delta_cursor;
                active.continuation_range = page.has_more.then(|| delta_request.range.clone());
            }
            RemoteDeltaApplyTarget::Staging(generation) => {
                let bootstrap = next.bootstrap.as_mut().ok_or_else(|| {
                    invalid_data("pending staging page has no bootstrap generation")
                })?;
                if &bootstrap.generation != generation {
                    return Err(invalid_data(
                        "pending page targets the wrong bootstrap generation",
                    ));
                }
                bootstrap.cursor = Some(page.next_delta_cursor);
                bootstrap.ready_to_activate = !page.has_more;
            }
        }
        next.pending = None;
        Ok(next)
    }

    pub fn bootstrap_activation_required(&self) -> io::Result<Option<RemoteBootstrapActivation>> {
        self.validate_fence()?;
        Ok(self.state.bootstrap.as_ref().and_then(|bootstrap| {
            if !bootstrap.ready_to_activate {
                return None;
            }
            bootstrap.cursor.map(|cursor| RemoteBootstrapActivation {
                generation: bootstrap.generation.clone(),
                cursor,
            })
        }))
    }

    fn state_after_bootstrap_activation(
        &self,
        activation: &RemoteBootstrapActivation,
    ) -> io::Result<StoredRemoteDeltaIngestState> {
        if self.state.pending.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "cannot activate bootstrap while a page prepared page is pending",
            ));
        }
        let bootstrap =
            self.state.bootstrap.as_ref().ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "no bootstrap to activate")
            })?;
        if !bootstrap.ready_to_activate
            || bootstrap.cursor != Some(activation.cursor)
            || bootstrap.generation != activation.generation
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bootstrap activation does not match durable staging state",
            ));
        }
        let mut next = self.state.clone();
        next.active = Some(StoredActiveGeneration {
            generation: activation.generation.clone(),
            cursor: activation.cursor,
            continuation_range: None,
        });
        if let Some(expected_active) = &bootstrap.expected_active {
            queue_retired_generation(&mut next, &expected_active.generation);
        }
        next.bootstrap = None;
        Ok(next)
    }

    fn prepare_target(&self, request: &DeltaRequest) -> io::Result<RemoteDeltaApplyTarget> {
        if let Some(bootstrap) = &self.state.bootstrap {
            if bootstrap.ready_to_activate {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "completed bootstrap must be activated before accepting another page",
                ));
            }
            if request.delta_cursor != bootstrap.cursor {
                return Err(invalid_data(
                    "remote bootstrap request does not continue its staged cursor",
                ));
            }
            if let Some(exact_range) = &bootstrap.exact_range
                && &request.range != exact_range
            {
                return Err(invalid_data(
                    "remote bootstrap continuation changed its exact export range",
                ));
            }
            return Ok(RemoteDeltaApplyTarget::Staging(
                bootstrap.generation.clone(),
            ));
        }
        if let Some(active) = &self.state.active {
            if request.delta_cursor != Some(active.cursor) {
                return Err(invalid_data(
                    "remote incremental request does not continue its active cursor",
                ));
            }
            if let Some(exact_range) = &active.continuation_range
                && &request.range != exact_range
            {
                return Err(invalid_data(
                    "remote incremental continuation changed its exact export range",
                ));
            }
            return Ok(RemoteDeltaApplyTarget::Active {
                expected_generation: active.generation.clone(),
            });
        }
        if request.delta_cursor.is_some() {
            return Err(invalid_data(
                "initial remote ingest must begin with a cursorless bootstrap",
            ));
        }
        Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "initial remote bootstrap must be initialized with a history writer before transport",
        ))
    }

    fn validate_history_writer(&self, writer: &SourceHistoryWriter<'_, '_, '_>) -> io::Result<()> {
        self.validate_fence()?;
        writer.validate_store_binding(&self.store.history_store)?;
        if writer.redaction_profile() != self.store.binding.redaction_profile {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "history writer redaction namespace does not match remote ingest binding",
            ));
        }
        Ok(())
    }

    fn validate_pending_page(&self, page: &PreparedRemoteDeltaPage) -> io::Result<()> {
        self.validate_fence()?;
        let expected = self.pending_page()?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "remote delta page is not backed by a prepared page",
            )
        })?;
        if &expected != page {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "remote delta page does not match the prepared page",
            ));
        }
        Ok(())
    }

    /// Keep cursor retirement, generation deletion and queue acknowledgement
    /// in one transaction under the source lock and matching writer lease.
    fn with_generation_cleanup<T>(
        &self,
        writer: &SourceHistoryWriter<'_, '_, '_>,
        operation: impl FnOnce(
            &rusqlite::Connection,
            &BTreeSet<SourceHistoryRemoteGenerationId>,
        ) -> io::Result<T>,
    ) -> io::Result<T> {
        self.validate_history_writer(writer)?;
        self.store
            .history_store
            .sqlite_database()
            .write(|connection| {
                let protected = self.store.reconcile_history_generations_on(connection)?;
                let result = operation(connection, &protected)?;
                self.validate_fence()?;
                writer.validate()?;
                Ok(result)
            })
    }

    fn validate_fence(&self) -> io::Result<()> {
        self.store.validate_namespace()?;
        validate_private_file(&self.store.lock_path(), &self.lock, "remote ingest lock")
    }
}

/// Applies a validated page to its exact SQL generation. Active and staging
/// pages both verify the selected generation before updating source-owned rows.
fn apply_remote_delta_records(
    session: &RemoteDeltaIngestSession<'_>,
    connection: &rusqlite::Connection,
    page: &PreparedRemoteDeltaPage,
    activated_at: UtcTimestamp,
) -> io::Result<()> {
    let store = &session.store.history_store;
    let source_id = &session.store.binding.source.node_id;
    let redaction_profile = session.store.binding.redaction_profile;
    let binding = source_history_binding(&session.store.binding)?;
    match &page.target {
        RemoteDeltaApplyTarget::Active {
            expected_generation,
        } => {
            let expected_active = SourceHistoryRemoteActiveRef::new(
                source_history_generation(expected_generation)?,
                binding.clone(),
            )?;
            store.apply_remote_history_active_page_on(
                connection,
                source_id,
                redaction_profile,
                &expected_active,
                &binding,
                &page.records.bucket_records,
                &page.records.session_digest_records,
                activated_at,
                &page.records.quota_records,
            )?;
        }
        RemoteDeltaApplyTarget::Staging(generation) => {
            // A bootstrap from a retired binding must not publish live state
            // after a different bootstrap has already become active.
            let expected = session
                .state
                .bootstrap
                .as_ref()
                .and_then(|bootstrap| bootstrap.expected_active.as_ref())
                .map(source_history_active_ref)
                .transpose()?;
            if store.active_remote_history_ref_on(connection, source_id, redaction_profile)?
                != expected
            {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "remote bootstrap active history changed before page apply",
                ));
            }
            // Live data is shared with readers before the later activation
            // transaction. Apply the same downgrade fence while still in the
            // page transaction, including for requests already in flight.
            if session.store.binding.range_policy.include_live()
                && let Some(active) = &expected
            {
                validate_binding_does_not_roll_back(active.binding(), &binding)?;
            }
            let generation = source_history_generation(generation)?;
            // The initial bootstrap transaction already created this generation.
            // Never recreate it for a late response after retirement: the
            // continuation would publish a suffix without its earlier pages.
            store.apply_remote_history_generation_page_on(
                connection,
                source_id,
                redaction_profile,
                &generation,
                &binding,
                &page.records.bucket_records,
                &page.records.session_digest_records,
                &page.records.quota_records,
            )?;
        }
    }
    Ok(())
}

fn apply_remote_live_state(
    session: &RemoteDeltaIngestSession<'_>,
    connection: &rusqlite::Connection,
) -> io::Result<()> {
    let pending = session
        .state
        .pending
        .as_ref()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no pending delta page"))?;
    let (delta_page, payload) = delta_response_page(&pending.response)?;
    let Some(live) = payload.live.as_ref() else {
        if session.store.binding.range_policy.include_live() {
            return Err(invalid_data(
                "remote live-enabled ingest page has no live state",
            ));
        }
        return Ok(());
    };
    let referenced = live
        .snapshot
        .iter()
        .flat_map(|snapshot| snapshot.tasks.iter())
        .filter_map(|task| task.observed_project_key.as_ref())
        .map(|key| key.as_str())
        .collect::<BTreeSet<_>>();
    let live_descriptors = payload
        .project_descriptors
        .iter()
        .filter(|descriptor| referenced.contains(descriptor.observed_project_key.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    let mut warning_codes = payload
        .warnings
        .iter()
        .map(|warning| warning.code.clone())
        .collect::<Vec<_>>();
    warning_codes.sort();
    warning_codes.dedup();
    let mut live_partial_reasons = payload
        .coverage
        .partial_reasons
        .iter()
        .filter(|reason| reason.as_str() != "historical_coverage_unproven")
        .cloned()
        .collect::<Vec<_>>();
    live_partial_reasons.sort();
    live_partial_reasons.dedup();
    let live_complete = live_partial_reasons.is_empty() && warning_codes.is_empty();
    session.store.history_store.record_remote_live_state_on(
        connection,
        &session.store.binding.source,
        &session.store.binding.revisions,
        session.store.binding.redaction_profile,
        RemoteLiveScope::Ingest,
        delta_page.generation,
        matches!(&pending.request.request, RemoteExportRequestBody::Delta(delta) if delta.delta_cursor.is_none()),
        live,
        &live_descriptors,
        pending.response.observed_at,
        pending.received_at,
        live_complete,
        &live_partial_reasons,
        &warning_codes,
    )
}

/// Commits one prepared page's records, live replacement, and cursor in one
/// transaction. The writer and ingest locks never span SSH transport I/O.
pub fn apply_and_commit_remote_delta_page(
    session: &mut RemoteDeltaIngestSession<'_>,
    writer: &SourceHistoryWriter<'_, '_, '_>,
    page: &PreparedRemoteDeltaPage,
    activated_at: UtcTimestamp,
) -> io::Result<RemoteDeltaCommitReport> {
    session.validate_history_writer(writer)?;
    session.validate_pending_page(page)?;
    let next = session.state_after_page(&page.id)?;
    let prepared = session.store.prepare_state(&next)?;
    session
        .store
        .history_store
        .sqlite_database()
        .write_nowait(|connection| {
            apply_remote_delta_records(session, connection, page, activated_at)?;
            apply_remote_live_state(session, connection)?;
            prepared.publish(connection)?;
            session.validate_fence()?;
            writer.validate()
        })?;
    session.state = next;
    Ok(RemoteDeltaCommitReport {
        cleanup: RemoteGenerationCleanup::NotRequired,
    })
}

/// Atomically selects a fully applied bootstrap and commits its ingest cursor.
/// On failure, both SQL changes and the session's state are rolled back.
pub fn activate_remote_delta_bootstrap(
    session: &mut RemoteDeltaIngestSession<'_>,
    writer: &SourceHistoryWriter<'_, '_, '_>,
    activated_at: UtcTimestamp,
) -> io::Result<Option<RemoteBootstrapActivationReport>> {
    session.validate_history_writer(writer)?;
    let Some(activation) = session.bootstrap_activation_required()? else {
        return Ok(None);
    };
    let generation = source_history_generation(&activation.generation)?;
    let candidate_binding = source_history_binding(&session.store.binding)?;
    let expected_active = session
        .state
        .bootstrap
        .as_ref()
        .and_then(|bootstrap| bootstrap.expected_active.as_ref())
        .map(source_history_active_ref)
        .transpose()?;
    let next = session.state_after_bootstrap_activation(&activation)?;
    let prepared = session.store.prepare_state(&next)?;
    let store = &session.store.history_store;
    store.sqlite_database().write_nowait(|connection| {
        store.activate_remote_history_generation_on(
            connection,
            &session.store.binding.source.node_id,
            session.store.binding.redaction_profile,
            expected_active.as_ref(),
            &generation,
            &candidate_binding,
            activated_at,
        )?;
        prepared.publish(connection)?;
        session.validate_fence()?;
        writer.validate()
    })?;
    session.state = next;
    let cleanup =
        expected_active
            .as_ref()
            .map_or(RemoteGenerationCleanup::NotRequired, |retired| {
                if retired.generation() == &generation {
                    RemoteGenerationCleanup::NotRequired
                } else {
                    let retired =
                        RemoteHistoryGenerationId(retired.generation().as_str().to_owned());
                    cleanup_retired_generation_after_commit(session, writer, &retired)
                }
            });
    Ok(Some(RemoteBootstrapActivationReport {
        activation,
        cleanup,
    }))
}

fn cleanup_retired_generation_after_commit(
    session: &mut RemoteDeltaIngestSession<'_>,
    writer: &SourceHistoryWriter<'_, '_, '_>,
    candidate: &RemoteHistoryGenerationId,
) -> RemoteGenerationCleanup {
    if !session
        .state
        .retired_generations
        .iter()
        .any(|generation| generation == candidate)
    {
        return RemoteGenerationCleanup::NotRequired;
    }
    let attempt: io::Result<_> = (|| {
        let store = &session.store.history_store;
        let generation = source_history_generation(candidate)?;
        let (outcome, retired) =
            session.with_generation_cleanup(writer, |connection, protected| {
                let outcome = store.garbage_collect_remote_history_generation_on(
                    connection,
                    &session.store.binding.source.node_id,
                    session.store.binding.redaction_profile,
                    &generation,
                    protected,
                )?;
                let retired = matches!(
                    outcome,
                    RemoteHistoryGenerationGcOutcome::Deleted
                        | RemoteHistoryGenerationGcOutcome::NotFound
                );
                if retired {
                    session
                        .store
                        .remove_durable_retirement(connection, candidate)?;
                }
                Ok((outcome, retired))
            })?;
        if retired {
            session
                .state
                .retired_generations
                .retain(|item| item != candidate);
        }
        Ok(outcome)
    })();
    match attempt {
        Ok(outcome) => RemoteGenerationCleanup::Completed(outcome),
        Err(error) => RemoteGenerationCleanup::Deferred {
            error_kind: error.kind(),
            message: error.to_string(),
        },
    }
}

/// Retries durable generation retirements left by a crash or a previous
/// fail-closed cleanup. Cleanup failures do not invalidate the already
/// committed ingest position and remain queued for a later local phase.
pub fn retry_deferred_remote_generation_cleanup(
    session: &mut RemoteDeltaIngestSession<'_>,
    writer: &SourceHistoryWriter<'_, '_, '_>,
) -> io::Result<Vec<RemoteGenerationCleanup>> {
    session.validate_history_writer(writer)?;
    let candidates = session.state.retired_generations.clone();
    Ok(candidates
        .iter()
        .take(REMOTE_GENERATION_SWEEP_WORK_LIMIT)
        .map(|candidate| cleanup_retired_generation_after_commit(session, writer, candidate))
        .collect())
}

/// Performs one bounded source-wide trace-and-sweep pass while this session
/// holds the source ingest lock. This recovers deterministic GC trash and
/// removes unreferenced generations left by a crash before ingest state was
/// published. Any incomplete binding scan fails closed before deletion.
pub fn sweep_unreferenced_remote_history_generations(
    session: &RemoteDeltaIngestSession<'_>,
    writer: &SourceHistoryWriter<'_, '_, '_>,
) -> io::Result<RemoteHistoryGenerationSweepReport> {
    session.with_generation_cleanup(writer, |connection, protected| {
        session
            .store
            .history_store
            .sweep_remote_history_generations_on(
                connection,
                &session.store.binding.source.node_id,
                session.store.binding.redaction_profile,
                protected,
                REMOTE_GENERATION_SWEEP_WORK_LIMIT,
            )
    })
}

/// Deletes one explicitly selected retired history generation only after a
/// complete, source-wide scan of every durable ingest binding.
///
/// The writer is supplied before this function acquires the source ingest
/// lock. SQL cleanup proceeds under both guards.
/// Any unknown namespace, unreadable anchor/state, or protected reference
/// fails closed before the history GC primitive is entered.
pub fn garbage_collect_retired_remote_history_generation(
    store: &RemoteDeltaIngestStateStore,
    writer: &SourceHistoryWriter<'_, '_, '_>,
    candidate: &RemoteHistoryGenerationId,
) -> io::Result<RemoteHistoryGenerationGcOutcome> {
    let session = store.try_begin()?;
    session.with_generation_cleanup(writer, |connection, protected| {
        store
            .history_store
            .garbage_collect_remote_history_generation_on(
                connection,
                &store.binding.source.node_id,
                store.binding.redaction_profile,
                &source_history_generation(candidate)?,
                protected,
            )
    })
}

fn source_history_generation(
    generation: &RemoteHistoryGenerationId,
) -> io::Result<SourceHistoryRemoteGenerationId> {
    generation
        .as_str()
        .parse()
        .map_err(|error| invalid_data(format!("remote history generation is invalid: {error}")))
}

fn source_history_binding(
    binding: &RemoteDeltaIngestBinding,
) -> io::Result<SourceHistoryRemoteBinding> {
    SourceHistoryRemoteBinding::new(binding.source.clone(), binding.revisions.clone())
}

fn stored_active_ref_from_history(
    active: &SourceHistoryRemoteActiveRef,
) -> io::Result<StoredRemoteHistoryActiveRef> {
    Ok(StoredRemoteHistoryActiveRef {
        generation: RemoteHistoryGenerationId(active.generation().as_str().to_owned()),
        source: active.binding().source().clone(),
        revisions: active.binding().revisions().clone(),
    })
}

fn source_history_active_ref(
    active: &StoredRemoteHistoryActiveRef,
) -> io::Result<SourceHistoryRemoteActiveRef> {
    active.validate()?;
    SourceHistoryRemoteActiveRef::new(
        source_history_generation(&active.generation)?,
        SourceHistoryRemoteBinding::new(active.source.clone(), active.revisions.clone())?,
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRemoteDeltaIngestAnchor {
    format_version: u32,
    binding: RemoteDeltaIngestBinding,
}

impl StoredRemoteDeltaIngestAnchor {
    fn validate(&self, expected: &RemoteDeltaIngestBinding) -> io::Result<()> {
        if self.format_version != INGEST_ANCHOR_FORMAT_VERSION || &self.binding != expected {
            return Err(invalid_data(
                "remote ingest anchor has an incompatible format or binding",
            ));
        }
        self.binding.validate()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRemoteDeltaIngestState {
    format_version: u32,
    binding: RemoteDeltaIngestBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active: Option<StoredActiveGeneration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bootstrap: Option<StoredBootstrap>,
    #[serde(skip)]
    pending: Option<StoredPendingPage>,
    /// Generations retired by already-committed transitions. They are not
    /// reader roots; the queue only makes best-effort GC retryable after a
    /// process exit or a fail-closed SQL binding scan.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    retired_generations: Vec<RemoteHistoryGenerationId>,
}

impl StoredRemoteDeltaIngestState {
    fn new(binding: RemoteDeltaIngestBinding) -> Self {
        Self {
            format_version: INGEST_STATE_FORMAT_VERSION,
            binding,
            active: None,
            bootstrap: None,
            pending: None,
            retired_generations: Vec::new(),
        }
    }

    fn validate(&self, expected: &RemoteDeltaIngestBinding) -> io::Result<()> {
        if self.format_version != INGEST_STATE_FORMAT_VERSION || &self.binding != expected {
            return Err(invalid_data(
                "remote ingest state has an incompatible format or binding",
            ));
        }
        self.binding.validate()?;
        if let Some(active) = &self.active {
            active.validate()?;
        }
        if let Some(bootstrap) = &self.bootstrap {
            bootstrap.validate()?;
            if let Some(expected_active) = &bootstrap.expected_active
                && expected_active.source.node_id != self.binding.source.node_id
            {
                return Err(invalid_data(
                    "remote bootstrap expected-active source belongs to another node",
                ));
            }
            if let Some(active) = &self.active {
                let expected_active = bootstrap.expected_active.as_ref().ok_or_else(|| {
                    invalid_data("remote replacement bootstrap lacks its expected active manifest")
                })?;
                if expected_active.generation != active.generation
                    || expected_active.source != self.binding.source
                    || expected_active.revisions != self.binding.revisions
                {
                    return Err(invalid_data(
                        "remote replacement bootstrap expected-active binding is stale",
                    ));
                }
            }
        }
        if let Some(pending) = &self.pending {
            pending.validate(expected)?;
            match &pending.target {
                RemoteDeltaApplyTarget::Active {
                    expected_generation,
                } => {
                    let active = self.active.as_ref().ok_or_else(|| {
                        invalid_data("pending active page has no active history generation")
                    })?;
                    if &active.generation != expected_generation || self.bootstrap.is_some() {
                        return Err(invalid_data(
                            "pending active page targets the wrong durable generation",
                        ));
                    }
                    validate_pending_continuation(
                        pending,
                        Some(active.cursor),
                        active.continuation_range.as_ref(),
                    )?;
                }
                RemoteDeltaApplyTarget::Staging(generation) => {
                    let bootstrap = self.bootstrap.as_ref().ok_or_else(|| {
                        invalid_data("pending staging page has no bootstrap generation")
                    })?;
                    if &bootstrap.generation != generation || bootstrap.ready_to_activate {
                        return Err(invalid_data(
                            "pending staging page targets the wrong durable generation",
                        ));
                    }
                    let exact_range = bootstrap.exact_range.as_ref().ok_or_else(|| {
                        invalid_data("pending staging page has no exact bootstrap range")
                    })?;
                    validate_pending_continuation(pending, bootstrap.cursor, Some(exact_range))?;
                }
            }
        }
        let mut retired = BTreeSet::new();
        let mut live = BTreeSet::new();
        collect_state_history_generations(self, &mut live)?;
        for generation in &self.retired_generations {
            generation.validate()?;
            let generation = source_history_generation(generation)?;
            if !retired.insert(generation.clone()) {
                return Err(invalid_data(
                    "remote ingest state contains a duplicate retired generation",
                ));
            }
            if live.contains(&generation) {
                return Err(invalid_data(
                    "remote ingest state retires a generation that is still live",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredActiveGeneration {
    generation: RemoteHistoryGenerationId,
    cursor: DeltaCursor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    continuation_range: Option<ExportRange>,
}

impl StoredActiveGeneration {
    fn validate(&self) -> io::Result<()> {
        self.generation.validate()?;
        if let Some(range) = &self.continuation_range {
            validate_export_range(range)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredBootstrap {
    generation: RemoteHistoryGenerationId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_active: Option<StoredRemoteHistoryActiveRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exact_range: Option<ExportRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cursor: Option<DeltaCursor>,
    ready_to_activate: bool,
}

impl StoredBootstrap {
    fn validate(&self) -> io::Result<()> {
        self.generation.validate()?;
        if let Some(expected_active) = &self.expected_active {
            expected_active.validate()?;
            if expected_active.generation == self.generation {
                return Err(invalid_data(
                    "remote bootstrap generation must differ from expected active generation",
                ));
            }
        }
        if let Some(range) = &self.exact_range {
            validate_export_range(range)?;
        }
        if self.cursor.is_some() && self.exact_range.is_none() {
            return Err(invalid_data(
                "remote bootstrap cursor lacks its exact range",
            ));
        }
        if self.ready_to_activate && (self.cursor.is_none() || self.exact_range.is_none()) {
            return Err(invalid_data(
                "ready remote bootstrap lacks its cursor or exact range",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRemoteHistoryActiveRef {
    generation: RemoteHistoryGenerationId,
    source: SourceGeneration,
    revisions: ProtocolRevisions,
}

impl StoredRemoteHistoryActiveRef {
    fn validate(&self) -> io::Result<()> {
        self.generation.validate()?;
        SourceHistoryRemoteBinding::new(self.source.clone(), self.revisions.clone()).map(|_| ())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredPendingPage {
    id: PreparedRemoteDeltaPageId,
    target: RemoteDeltaApplyTarget,
    request: RemoteExportRequest,
    response: RemoteDeltaResponse,
    /// Center-clock time captured immediately after the SSH response arrived.
    /// Replaying this prepared page must never replace it with the later recovery time,
    /// otherwise an old live snapshot can appear fresh again after a crash.
    received_at: UtcTimestamp,
}

impl StoredPendingPage {
    fn validate(&self, binding: &RemoteDeltaIngestBinding) -> io::Result<()> {
        self.id.validate()?;
        self.target.validate()?;
        binding.validate_exchange(&self.request, &self.response)?;
        if pending_page_id(self)? != self.id {
            return Err(invalid_data(
                "prepared remote delta page content hash does not match its prepared page",
            ));
        }
        let (page, payload) = delta_response_page(&self.response)?;
        payload
            .validate_remote_delta_payload(&RemoteDeltaPayloadContext {
                page,
                request: Some(delta_request(&self.request)?),
                source: &binding.source,
                redaction_profile: binding.redaction_profile,
                revisions: &binding.revisions,
                observed_at: self.response.observed_at,
            })
            .map_err(|error| invalid_data(format!("pending delta payload is invalid: {error}")))?;
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingPageHashInput<'a> {
    target: RemoteDeltaApplyTarget,
    request: &'a RemoteExportRequest,
    response: &'a RemoteDeltaResponse,
    received_at: UtcTimestamp,
}

fn pending_page_id(pending: &StoredPendingPage) -> io::Result<PreparedRemoteDeltaPageId> {
    pending_page_id_from_parts(
        &pending.target,
        &pending.request,
        &pending.response,
        pending.received_at,
    )
}

fn pending_page_id_from_parts(
    target: &RemoteDeltaApplyTarget,
    request: &RemoteExportRequest,
    response: &RemoteDeltaResponse,
    received_at: UtcTimestamp,
) -> io::Result<PreparedRemoteDeltaPageId> {
    let bytes = serde_json::to_vec(&PendingPageHashInput {
        target: target.clone(),
        request,
        response,
        received_at,
    })
    .map_err(|error| invalid_data(format!("could not encode pending page identity: {error}")))?;
    let digest = Sha256::digest(bytes);
    let mut value = String::with_capacity(PREPARED_PAGE_PREFIX.len() + SHA256_HEX_LEN);
    value.push_str(PREPARED_PAGE_PREFIX);
    append_lower_hex(&mut value, &digest);
    Ok(PreparedRemoteDeltaPageId(value))
}

fn collect_state_history_generations(
    state: &StoredRemoteDeltaIngestState,
    protected: &mut BTreeSet<SourceHistoryRemoteGenerationId>,
) -> io::Result<()> {
    let mut insert = |generation: &RemoteHistoryGenerationId| -> io::Result<()> {
        protected.insert(source_history_generation(generation)?);
        Ok(())
    };
    if let Some(active) = &state.active {
        insert(&active.generation)?;
    }
    if let Some(bootstrap) = &state.bootstrap {
        insert(&bootstrap.generation)?;
        if let Some(expected_active) = &bootstrap.expected_active {
            insert(&expected_active.generation)?;
        }
    }
    Ok(())
}

fn queue_retired_generation(
    state: &mut StoredRemoteDeltaIngestState,
    generation: &RemoteHistoryGenerationId,
) {
    if !state
        .retired_generations
        .iter()
        .any(|candidate| candidate == generation)
    {
        state.retired_generations.push(generation.clone());
    }
}

fn sqlite_ingest_retirement_key(profile: &HistoryProfileId, source: &NodeId) -> String {
    format!(
        "remote-ingest-retirement/{}/{}",
        profile.as_str(),
        source.as_str()
    )
}

fn sqlite_remove_ingest_namespace(
    connection: &rusqlite::Connection,
    profile: &HistoryProfileId,
    source: &NodeId,
    redaction: RedactionProfile,
) -> io::Result<bool> {
    let prefix = sqlite_ingest_source_prefix(profile, redaction, source);
    let states = database::states::<StoredRemoteDeltaIngestState>(connection, &prefix)?;
    if states.len() > MAX_BINDING_NAMESPACES_PER_SOURCE {
        return Err(invalid_data(
            "remote SQL ingest namespace count exceeds its bound",
        ));
    }
    let anchor_prefix = sqlite_ingest_anchor_prefix(profile, redaction, source);
    let anchors = database::states::<StoredRemoteDeltaIngestAnchor>(connection, &anchor_prefix)?;
    if anchors.len() > MAX_BINDING_NAMESPACES_PER_SOURCE {
        return Err(invalid_data(
            "remote SQL ingest anchor count exceeds its bound",
        ));
    }
    let removed = !states.is_empty() || !anchors.is_empty();
    for (key, state) in states {
        state.validate(&state.binding)?;
        let expected = sqlite_ingest_state_key(
            &state.binding,
            &binding_namespace_component(&state.binding)?,
        );
        if key != expected {
            return Err(invalid_data("remote SQL ingest state namespace mismatch"));
        }
        database::delete_state(connection, &key)?;
    }
    for (key, anchor) in anchors {
        anchor.validate(&anchor.binding)?;
        let expected = sqlite_ingest_anchor_key(
            &anchor.binding,
            &binding_namespace_component(&anchor.binding)?,
        );
        if key != expected {
            return Err(invalid_data("remote SQL ingest anchor namespace mismatch"));
        }
        database::delete_state(connection, &key)?;
    }
    Ok(removed)
}

fn sqlite_ingest_anchor_prefix(
    profile: &HistoryProfileId,
    redaction: RedactionProfile,
    source: &NodeId,
) -> String {
    format!(
        "remote-ingest-anchor/{}/{}/{}/",
        profile.as_str(),
        redaction.directory_name(),
        source.as_str()
    )
}

fn sqlite_ingest_anchor_key(binding: &RemoteDeltaIngestBinding, binding_namespace: &str) -> String {
    format!(
        "{}{binding_namespace}",
        sqlite_ingest_anchor_prefix(
            &binding.profile_id,
            binding.redaction_profile,
            &binding.source.node_id,
        )
    )
}

fn sqlite_ingest_state_key(binding: &RemoteDeltaIngestBinding, binding_namespace: &str) -> String {
    format!(
        "{}{binding_namespace}/state",
        sqlite_ingest_source_prefix(
            &binding.profile_id,
            binding.redaction_profile,
            &binding.source.node_id
        )
    )
}

fn sqlite_ingest_source_prefix(
    profile: &HistoryProfileId,
    redaction: RedactionProfile,
    source: &NodeId,
) -> String {
    format!(
        "remote-ingest/{}/{}/{}/",
        profile.as_str(),
        redaction.directory_name(),
        source.as_str()
    )
}

fn binding_namespace_component(binding: &RemoteDeltaIngestBinding) -> io::Result<String> {
    let bytes = serde_json::to_vec(binding).map_err(|error| {
        invalid_data(format!("could not encode remote ingest binding: {error}"))
    })?;
    let digest = Sha256::digest(bytes);
    let mut value = String::with_capacity(BINDING_NAMESPACE_PREFIX.len() + SHA256_HEX_LEN);
    value.push_str(BINDING_NAMESPACE_PREFIX);
    append_lower_hex(&mut value, &digest);
    Ok(value)
}

fn validate_ingest_retirement_writer(
    history_store: &SourceHistoryStore,
    writer: &SourceHistoryWriter<'_, '_, '_>,
) -> io::Result<()> {
    writer.validate_store_binding(history_store)?;
    if writer.redaction_profile() != RedactionProfile::Redacted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "remote preview ingest retirement requires redacted writer authority",
        ));
    }
    Ok(())
}

fn validate_pending_continuation(
    pending: &StoredPendingPage,
    expected_cursor: Option<DeltaCursor>,
    exact_range: Option<&ExportRange>,
) -> io::Result<()> {
    let request = delta_request(&pending.request)?;
    if request.delta_cursor != expected_cursor {
        return Err(invalid_data(
            "pending remote delta page does not continue its durable cursor",
        ));
    }
    if let Some(exact_range) = exact_range
        && &request.range != exact_range
    {
        return Err(invalid_data(
            "pending remote delta page changed its exact continuation range",
        ));
    }
    Ok(())
}

fn prepared_from_pending(
    pending: &StoredPendingPage,
    records: RemoteDeltaHistoryRecords,
    page: &DeltaPage,
) -> PreparedRemoteDeltaPage {
    PreparedRemoteDeltaPage {
        id: pending.id.clone(),
        target: pending.target.clone(),
        records,
        next_cursor: page.next_delta_cursor,
        has_more: page.has_more,
    }
}

fn delta_request(request: &RemoteExportRequest) -> io::Result<&DeltaRequest> {
    match &request.request {
        RemoteExportRequestBody::Delta(delta) => Ok(delta),
        _ => Err(invalid_data("remote ingest accepts only delta requests")),
    }
}

fn delta_response_page(response: &RemoteDeltaResponse) -> io::Result<(&DeltaPage, &DeltaPayload)> {
    match &response.result {
        RemoteExportResponseBody::Delta { page, payload } => Ok((page, payload)),
        RemoteExportResponseBody::Failure(_) => Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "remote failure cannot be persisted as a delta page",
        )),
        _ => Err(invalid_data("remote ingest accepts only delta responses")),
    }
}

fn history_records_from_payload(
    source_id: &crate::source_identity::NodeId,
    redaction_profile: RedactionProfile,
    payload: &DeltaPayload,
) -> io::Result<RemoteDeltaHistoryRecords> {
    let descriptors = descriptor_index(&payload.project_descriptors)?;
    let mut bucket_records = Vec::with_capacity(payload.bucket_changes.len());
    for change in &payload.bucket_changes {
        let record = match &change.mutation {
            RemoteUsageBucketMutation::Upsert(bucket) => SourceBucketRecord::upsert(
                change.revision.get(),
                local_bucket(bucket, redaction_profile, &descriptors)?,
            )?,
            RemoteUsageBucketMutation::Tombstone => {
                SourceBucketRecord::tombstone(change.starts_at, change.revision.get())?
            }
        };
        bucket_records.push(record);
    }

    let mut session_digest_records = Vec::with_capacity(payload.session_digest_changes.len());
    for change in &payload.session_digest_changes {
        let record = match &change.mutation {
            RemoteSessionDigestMutation::Upsert(digest) => {
                SourceSessionDigestRecord::upsert_with_retention_through(
                    change.revision.get(),
                    local_session_digest(source_id, digest)?,
                    change.retention_through,
                )?
            }
            RemoteSessionDigestMutation::Tombstone => {
                SourceSessionDigestRecord::tombstone_with_retention_through(
                    change.thread_id.clone(),
                    change.range_start,
                    change.range_end,
                    change.changed_at,
                    change.retention_through,
                    change.revision.get(),
                )?
            }
        };
        session_digest_records.push(record);
    }
    Ok(RemoteDeltaHistoryRecords {
        quota_records: payload.quota_changes.clone(),
        bucket_records,
        session_digest_records,
    })
}

fn descriptor_index(
    descriptors: &[RemoteProjectDescriptor],
) -> io::Result<BTreeMap<ObservedProjectKey, &RemoteProjectDescriptor>> {
    let mut result = BTreeMap::new();
    for descriptor in descriptors {
        if result
            .insert(descriptor.observed_project_key.clone(), descriptor)
            .is_some()
        {
            return Err(invalid_data(
                "remote delta page contains duplicate project descriptors",
            ));
        }
    }
    Ok(result)
}

fn local_bucket(
    bucket: &RemoteUsageBucket,
    redaction_profile: RedactionProfile,
    descriptors: &BTreeMap<ObservedProjectKey, &RemoteProjectDescriptor>,
) -> io::Result<LocalHalfHourBucket> {
    if bucket.metric_revision.get() != HISTORY_METRIC_REVISION {
        return Err(invalid_data(
            "remote bucket metric revision cannot be represented by source history",
        ));
    }
    let mut groups = Vec::with_capacity(bucket.model_groups.len());
    for group in &bucket.model_groups {
        let token_usage = local_token_usage(group.token_usage);
        let api_equivalent_cost = local_api_cost(group.api_equivalent_cost);
        let api_equivalent_cost_complete = api_equivalent_cost.observed_samples == group.call_count
            && api_equivalent_cost.observed_tokens == token_usage.total_tokens;
        groups.push(LocalUsageGroup {
            model: group.model.clone(),
            service_tier: group.service_tier.clone(),
            token_usage,
            estimated_cost_units: group.estimated_cost_units.value(),
            api_long_context_extra_cost_units: group
                .api_long_context_extra_cost_units
                .map(|value| value.value()),
            call_count: group.call_count,
            used_model_fallback: group.used_model_fallback,
            used_token_breakdown_fallback: group.used_token_breakdown_fallback,
            used_long_context_pricing: group.used_long_context_pricing,
            used_long_context_detection_fallback: group.used_long_context_detection_fallback,
            api_equivalent_cost,
            api_equivalent_cost_complete,
        });
    }

    let mut project_groups = Vec::with_capacity(bucket.project_groups.len());
    let mut retained_api_cost = ApiCostAmount::default();
    for group in &bucket.project_groups {
        let (project_id, project_label) = match &group.observed_project_key {
            Some(key) => {
                let descriptor = descriptors.get(key).ok_or_else(|| {
                    invalid_data(format!(
                        "remote bucket references missing project descriptor {}",
                        key.as_str()
                    ))
                })?;
                (
                    Some(key.as_str().to_owned()),
                    Some(descriptor.display_label.as_str().to_owned()),
                )
            }
            None => (None, None),
        };
        let api_equivalent_cost = local_api_cost(group.api_equivalent_cost);
        retained_api_cost = checked_add_api_cost(retained_api_cost, api_equivalent_cost)?;
        project_groups.push(LocalProjectUsageGroup {
            thread_id: group.emitting_thread_id.as_str().to_owned(),
            turn_id: group.emitting_turn_id.clone(),
            parent_thread_id: group
                .parent_thread_id
                .as_ref()
                .map(|thread| thread.as_str().to_owned()),
            session_thread_id: group
                .root_session_thread_id
                .as_ref()
                .map(|thread| thread.as_str().to_owned()),
            session_turn_id: group.root_session_turn_id.clone(),
            message_preview: group.message_preview.clone(),
            turn_started_at: None,
            project_id,
            project_label,
            title: group.title_preview.clone(),
            source: None,
            token_usage: local_token_usage(group.token_usage),
            estimated_cost_units: group.estimated_cost_units.value(),
            api_long_context_extra_cost_units: group
                .api_long_context_extra_cost_units
                .map(|value| value.value()),
            api_equivalent_cost,
            call_count: group.call_count,
        });
    }
    let aggregate_api_cost = local_api_cost(bucket.api_equivalent_cost);
    if retained_api_cost != aggregate_api_cost {
        return Err(invalid_data(
            "source history cannot losslessly retain remote bucket API cost outside project groups",
        ));
    }
    if redaction_profile == RedactionProfile::Redacted
        && project_groups
            .iter()
            .any(|group| group.title.is_some() || group.message_preview.is_some())
    {
        return Err(invalid_data(
            "redacted remote bucket contains preview content",
        ));
    }

    Ok(LocalHalfHourBucket {
        starts_at: bucket.starts_at,
        ends_at: bucket.ends_at,
        sampled_at: bucket.sampled_at,
        token_usage: local_token_usage(bucket.token_usage),
        estimated_cost_units: bucket.estimated_cost_units.value(),
        api_long_context_extra_cost_units: bucket
            .api_long_context_extra_cost_units
            .map(|value| value.value()),
        long_context_usage_unknown: bucket.long_context_usage_unknown,
        estimator_revision: bucket.estimator_revision.get(),
        project_breakdown_revision: bucket.project_breakdown_revision.get(),
        api_pricing_catalog_revision: bucket.api_pricing_catalog_revision.get(),
        call_count: bucket.call_count,
        groups,
        project_groups,
        partial_reasons: bucket.partial_reasons.clone(),
    })
}

fn local_session_digest(
    source_id: &crate::source_identity::NodeId,
    digest: &RemoteSessionDigest,
) -> io::Result<SourceSessionDigest> {
    SourceSessionDigest::new(
        SessionReplicaKey::new(source_id.clone(), digest.thread_id.clone()),
        digest.range_start,
        digest.range_end,
        digest.covered_through,
        SessionDigestFingerprint::from_str(digest.fingerprint.as_str()).map_err(|error| {
            invalid_data(format!(
                "remote session digest fingerprint is invalid: {error}"
            ))
        })?,
        SessionDigestFingerprint::from_str(digest.project_breakdown_fingerprint.as_str()).map_err(
            |error| {
                invalid_data(format!(
                    "remote session project fingerprint is invalid: {error}"
                ))
            },
        )?,
        digest.event_count,
        digest.exact_event_identity,
        digest.coverage_complete,
        digest.observed_project_keys.clone(),
        local_session_usage_metrics_ref(&digest.metrics),
    )
}

fn checked_add_api_cost(left: ApiCostAmount, right: ApiCostAmount) -> io::Result<ApiCostAmount> {
    Ok(ApiCostAmount {
        minimum_pico_usd: PicoUsd::new(
            left.minimum_pico_usd
                .value()
                .checked_add(right.minimum_pico_usd.value())
                .ok_or_else(|| invalid_data("remote API cost minimum overflows"))?,
        ),
        maximum_pico_usd: PicoUsd::new(
            left.maximum_pico_usd
                .value()
                .checked_add(right.maximum_pico_usd.value())
                .ok_or_else(|| invalid_data("remote API cost maximum overflows"))?,
        ),
        observed_samples: left
            .observed_samples
            .checked_add(right.observed_samples)
            .ok_or_else(|| invalid_data("remote API cost sample count overflows"))?,
        priced_samples: left
            .priced_samples
            .checked_add(right.priced_samples)
            .ok_or_else(|| invalid_data("remote API priced sample count overflows"))?,
        observed_tokens: left
            .observed_tokens
            .checked_add(right.observed_tokens)
            .ok_or_else(|| invalid_data("remote API observed token count overflows"))?,
        priced_tokens: left
            .priced_tokens
            .checked_add(right.priced_tokens)
            .ok_or_else(|| invalid_data("remote API priced token count overflows"))?,
    })
}

fn validate_export_range(range: &ExportRange) -> io::Result<()> {
    if range.from >= range.to || range.to.signed_duration_since(range.from) > Duration::days(35) {
        return Err(invalid_data("stored remote export range is invalid"));
    }
    Ok(())
}

fn append_lower_hex(output: &mut String, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
}

fn validate_prefixed_hex(value: &str, prefix: &str, hex_len: usize, label: &str) -> io::Result<()> {
    let Some(hex) = value.strip_prefix(prefix) else {
        return Err(invalid_data(format!("{label} has an invalid prefix")));
    };
    if hex.len() != hex_len
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid_data(format!("{label} is not canonical lower hex")));
    }
    Ok(())
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn open_private_lock(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        options.share_mode(remote_ingest_lock_share_mode());
    }
    configure_private_open(&mut options, false);
    let file = options.open(path)?;
    validate_private_file(path, &file, "remote ingest lock")?;
    Ok(file)
}

fn try_lock_private_lock(path: &Path, file: File) -> io::Result<FileLock> {
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "remote delta ingest is already running for this source",
            ));
        }
        Err(std::fs::TryLockError::Error(error)) => return Err(error),
    }
    let lock = FileLock::from_locked(file);

    // The pathname may have been displaced after open but before the OS lock
    // was acquired. Revalidate only after acquisition so a session can never
    // coordinate through an unlinked/replaced lock-file identity.
    validate_private_file(path, &lock, "remote ingest lock")?;
    Ok(lock)
}

#[cfg(any(test, windows))]
fn remote_ingest_lock_share_mode() -> u32 {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        FILE_SHARE_READ | FILE_SHARE_WRITE
    }
    #[cfg(not(windows))]
    {
        // Win32 constants retained in test builds so this policy has a
        // host-independent regression test.
        0x0000_0001 | 0x0000_0002
    }
}

fn validate_private_file(path: &Path, file: &File, label: &str) -> io::Result<()> {
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(invalid_data(format!("{label} is not a regular file")));
    }
    let linked = fs::symlink_metadata(path)?;
    if linked.file_type().is_symlink() || !linked.is_file() {
        return Err(invalid_data(format!("{label} path is not a regular file")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != linked.dev() || opened.ino() != linked.ino() {
            return Err(invalid_data(format!("{label} path changed while open")));
        }
        if opened.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{label} must not be accessible by group or other users"),
            ));
        }
    }
    #[cfg(windows)]
    validate_windows_private_file(path, file, label)?;
    Ok(())
}

fn configure_private_open(options: &mut OpenOptions, _directory: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroU64};

    use crate::time::UtcTimestamp;
    use tempfile::tempdir;

    use super::*;
    use crate::history_ownership::HistoryOwnershipStore;
    use crate::remote_protocol::{
        AcceptedRevisionRange, AcceptedRevisions, BinaryVersion, MAX_REMOTE_FRAME_ENCODED_BYTES,
        REMOTE_PROTOCOL_VERSION, RemoteApiCostAmount, RemoteDeltaCoverage, RemoteDeltaStats,
        RemoteDeltaWarning, RemoteExportResponse, RemoteLiveSnapshot, RemoteLiveState,
        RemoteSessionDigestChange, RemoteSessionDigestFingerprint, RemoteSessionUsageMetrics,
        RemoteTiming, RemoteTokenUsage, RemoteU128, RemoteUsageBucketChange,
    };
    use crate::remote_sync::{RemoteDeltaLocalPhases, SqliteRemoteDeltaLocalPhases};
    use crate::source_history::{
        SourceBucketChange, SourceHistoryWriter, SourceKind, SourceMetadata,
        SourceSessionDigestChange,
    };

    const PROFILE: &str = "0123456789abcdef";
    const OTHER_PROFILE: &str = "fedcba9876543210";
    const SOURCE: &str = "node-0123456789abcdef0123456789abcdef";

    fn at(day: u32, hour: u32, minute: u32) -> UtcTimestamp {
        UtcTimestamp::from_utc(2026, 8, day, hour, minute, 0).unwrap()
    }

    fn nonzero32(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn nonzero64(value: u64) -> NonZeroU64 {
        NonZeroU64::new(value).unwrap()
    }

    fn source(generation: u64) -> SourceGeneration {
        SourceGeneration {
            node_id: SOURCE.parse().unwrap(),
            generation: nonzero64(generation),
        }
    }

    fn revisions(estimator: u32) -> ProtocolRevisions {
        ProtocolRevisions {
            history_format: nonzero32(2),
            metric: nonzero32(HISTORY_METRIC_REVISION),
            estimator: nonzero32(estimator),
            project_breakdown: nonzero32(2),
            api_pricing_catalog: nonzero32(6),
            model_catalog_fingerprint: crate::remote_protocol::test_model_catalog_fingerprint(1),
        }
    }

    fn accepted(revisions: &ProtocolRevisions) -> AcceptedRevisions {
        fn exact(value: NonZeroU32) -> AcceptedRevisionRange {
            AcceptedRevisionRange {
                min: value,
                max: value,
            }
        }
        AcceptedRevisions {
            history_format: exact(revisions.history_format),
            metric: exact(revisions.metric),
            estimator: exact(revisions.estimator),
            project_breakdown: exact(revisions.project_breakdown),
            api_pricing_catalog: exact(revisions.api_pricing_catalog),
            model_catalog_fingerprint: revisions.model_catalog_fingerprint.clone(),
        }
    }

    fn binding_with(
        generation: u64,
        estimator: u32,
        window_minutes: u32,
    ) -> RemoteDeltaIngestBinding {
        RemoteDeltaIngestBinding::new(
            PROFILE.parse().unwrap(),
            source(generation),
            RedactionProfile::Redacted,
            revisions(estimator),
            RemoteDeltaRangePolicy::new(nonzero32(window_minutes), 60, false).unwrap(),
        )
        .unwrap()
    }

    fn live_binding_with(generation: u64, estimator: u32) -> RemoteDeltaIngestBinding {
        RemoteDeltaIngestBinding::new(
            PROFILE.parse().unwrap(),
            source(generation),
            RedactionProfile::Redacted,
            revisions(estimator),
            RemoteDeltaRangePolicy::new(nonzero32(60), 60, true).unwrap(),
        )
        .unwrap()
    }

    fn export_range(from: UtcTimestamp, minutes: i64) -> ExportRange {
        ExportRange {
            from,
            to: from + Duration::minutes(minutes),
        }
    }

    fn request(
        binding: &RemoteDeltaIngestBinding,
        cursor: Option<DeltaCursor>,
        range: ExportRange,
    ) -> RemoteExportRequest {
        RemoteExportRequest {
            protocol_version: REMOTE_PROTOCOL_VERSION,
            client_version: BinaryVersion::from_str("0.4.0-test").unwrap(),
            expected_source: Some(binding.source.clone()),
            redaction_profile: binding.redaction_profile,
            max_page_bytes: MAX_REMOTE_FRAME_ENCODED_BYTES as u32,
            accepted_revisions: accepted(&binding.revisions),
            request: RemoteExportRequestBody::Delta(DeltaRequest {
                delta_cursor: cursor,
                range,
                overlap_minutes: binding.range_policy.overlap_minutes,
                include_live: binding.range_policy.include_live,
                known_live_revision: None,
            }),
        }
    }

    fn payload_for(
        range: ExportRange,
        bucket_changes: Vec<RemoteUsageBucketChange>,
        session_digest_changes: Vec<RemoteSessionDigestChange>,
    ) -> DeltaPayload {
        let scanned = bucket_changes.len() + session_digest_changes.len();
        DeltaPayload {
            quota_changes: Vec::new(),
            coverage: RemoteDeltaCoverage {
                requested_range: range.clone(),
                covered_range: Some(range),
                range_complete: true,
                partial_reasons: Vec::new(),
            },
            project_descriptors: Vec::new(),
            stats: RemoteDeltaStats {
                journal_records_scanned: scanned as u64,
                bucket_changes_emitted: bucket_changes.len() as u64,
                session_digest_changes_emitted: session_digest_changes.len() as u64,
                ..RemoteDeltaStats::default()
            },
            bucket_changes,
            session_digest_changes,
            live: None,
            warnings: Vec::new(),
        }
    }

    fn response(
        binding: &RemoteDeltaIngestBinding,
        range: ExportRange,
        page: DeltaPage,
        payload: DeltaPayload,
    ) -> RemoteDeltaResponse {
        let received_at = at(30, 4, 0);
        RemoteExportResponse {
            protocol_version: REMOTE_PROTOCOL_VERSION,
            server_version: BinaryVersion::from_str("0.4.0-test").unwrap(),
            source: binding.source.clone(),
            redaction_profile: binding.redaction_profile,
            revisions: binding.revisions.clone(),
            observed_at: received_at + Duration::seconds(1),
            timing: RemoteTiming {
                remote_received_at: received_at,
                remote_sent_at: received_at + Duration::seconds(1),
            },
            result: RemoteExportResponseBody::Delta {
                page,
                payload: {
                    assert_eq!(payload.coverage.requested_range, range);
                    payload
                },
            },
        }
    }

    fn empty_page(generation: u64, sequence: u64) -> DeltaPage {
        DeltaPage {
            generation: nonzero64(generation),
            from_sequence: sequence,
            through_sequence: sequence,
            next_delta_cursor: DeltaCursor {
                generation: nonzero64(generation),
                sequence,
            },
            has_more: false,
        }
    }

    fn tombstone_page(
        generation: u64,
        sequence: u64,
        starts_at: UtcTimestamp,
    ) -> (DeltaPage, Vec<RemoteUsageBucketChange>) {
        (
            DeltaPage {
                generation: nonzero64(generation),
                from_sequence: sequence,
                through_sequence: sequence,
                next_delta_cursor: DeltaCursor {
                    generation: nonzero64(generation),
                    sequence,
                },
                has_more: false,
            },
            vec![RemoteUsageBucketChange {
                sequence: nonzero64(sequence),
                starts_at,
                revision: nonzero64(sequence),
                mutation: RemoteUsageBucketMutation::Tombstone,
            }],
        )
    }

    fn bucket_change(
        binding: &RemoteDeltaIngestBinding,
        sequence: u64,
        starts_at: UtcTimestamp,
        total_tokens: u64,
    ) -> RemoteUsageBucketChange {
        RemoteUsageBucketChange {
            sequence: nonzero64(sequence),
            starts_at,
            revision: nonzero64(sequence),
            mutation: RemoteUsageBucketMutation::Upsert(Box::new(RemoteUsageBucket {
                starts_at,
                ends_at: starts_at + Duration::minutes(15),
                sampled_at: starts_at + Duration::minutes(15),
                token_usage: RemoteTokenUsage {
                    input_tokens: total_tokens,
                    total_tokens,
                    ..RemoteTokenUsage::default()
                },
                estimated_cost_units: RemoteU128::new(u128::from(total_tokens)),
                api_long_context_extra_cost_units: Some(RemoteU128::new(0)),
                long_context_usage_unknown: false,
                api_equivalent_cost: RemoteApiCostAmount::default(),
                call_count: 1,
                metric_revision: binding.revisions.metric,
                estimator_revision: binding.revisions.estimator,
                project_breakdown_revision: binding.revisions.project_breakdown,
                api_pricing_catalog_revision: binding.revisions.api_pricing_catalog,
                model_groups: Vec::new(),
                project_groups: Vec::new(),
                partial_reasons: Vec::new(),
            })),
        }
    }

    fn one_change_page(generation: u64, sequence: u64, has_more: bool) -> DeltaPage {
        DeltaPage {
            generation: nonzero64(generation),
            from_sequence: sequence,
            through_sequence: sequence,
            next_delta_cursor: DeltaCursor {
                generation: nonzero64(generation),
                sequence,
            },
            has_more,
        }
    }

    fn with_history_writer<T>(
        root: &Path,
        profile: &str,
        redaction_profile: RedactionProfile,
        action: impl FnOnce(&SourceHistoryStore, &SourceHistoryWriter<'_, '_, '_>) -> T,
    ) -> T {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let ownership = HistoryOwnershipStore::new(
            root.to_path_buf(),
            profile.parse().unwrap(),
            redaction_profile,
        );
        let (manifest, history) =
            crate::sqlite_history_initialization::initialize_for_test(&ownership).unwrap();
        let lease = ownership.acquire_writer_lease().unwrap();
        let authority = ownership.authorize_v2_write(&lease, &manifest).unwrap();
        let writer = history.writer(&authority).unwrap();
        action(&history, &writer)
    }

    fn with_sqlite_history_writer<T>(
        root: &Path,
        redaction_profile: RedactionProfile,
        action: impl FnOnce(&SourceHistoryStore, &SourceHistoryWriter<'_, '_, '_>) -> T,
    ) -> T {
        with_history_writer(root, PROFILE, redaction_profile, action)
    }

    fn loaded_bucket_totals(
        history: &SourceHistoryStore,
        binding: &RemoteDeltaIngestBinding,
    ) -> Vec<u64> {
        history
            .load_source_records_since(
                &binding.source.node_id,
                binding.redaction_profile,
                at(29, 0, 0),
            )
            .unwrap()
            .records
            .into_iter()
            .filter_map(|record| match record.change() {
                SourceBucketChange::Upsert(bucket) => Some(bucket.token_usage.total_tokens),
                SourceBucketChange::Tombstone => None,
            })
            .collect()
    }

    fn store(root: &Path, binding: RemoteDeltaIngestBinding) -> RemoteDeltaIngestStateStore {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        RemoteDeltaIngestStateStore::new(
            SourceHistoryStore::new(root.to_path_buf(), PROFILE.parse().unwrap()),
            binding,
        )
        .unwrap()
    }

    fn live_sync_stores(root: &Path) -> (HistoryOwnershipStore, SourceHistoryStore) {
        let ownership = HistoryOwnershipStore::new(
            root.join("history"),
            PROFILE.parse().unwrap(),
            RedactionProfile::Redacted,
        );
        let (_, history) =
            crate::sqlite_history_initialization::initialize_for_test(&ownership).unwrap();
        history
            .save_source_metadata(
                &SourceMetadata::new(source(1).node_id, SourceKind::Ssh, "remote").unwrap(),
            )
            .unwrap();
        (ownership, history)
    }

    fn commit_live_page(
        phases: &mut SqliteRemoteDeltaLocalPhases<'_>,
        binding: &RemoteDeltaIngestBinding,
        position: &RemoteDeltaNextRequestPosition,
        journal: u64,
    ) -> io::Result<RemoteDeltaNextRequestPosition> {
        commit_live_delta(phases, binding, position, empty_page(journal, 0))
    }

    fn commit_live_delta(
        phases: &mut SqliteRemoteDeltaLocalPhases<'_>,
        binding: &RemoteDeltaIngestBinding,
        position: &RemoteDeltaNextRequestPosition,
        page: DeltaPage,
    ) -> io::Result<RemoteDeltaNextRequestPosition> {
        let range = export_range(at(30, 3, 0), 60);
        let mut req = request(binding, position.delta_cursor, range.clone());
        let RemoteExportRequestBody::Delta(delta) = &mut req.request else {
            unreachable!()
        };
        delta.known_live_revision = position.known_live_revision;
        let changes = if page.has_more {
            vec![bucket_change(binding, 1, range.from, 100)]
        } else {
            vec![]
        };
        let mut payload = payload_for(range.clone(), changes, vec![]);
        payload.live = Some(RemoteLiveState {
            live_revision: nonzero64(1),
            snapshot: position
                .known_live_revision
                .is_none()
                .then_some(RemoteLiveSnapshot {
                    captured_at: at(30, 3, 59),
                    tasks: vec![],
                    turns: vec![],
                }),
        });
        let res = response(binding, range, page, payload);
        let prepared = phases.prepare_page(binding, &req, &res, res.observed_at)?;
        phases.commit_page(binding, &req, &res, prepared, at(30, 4, 2))
    }

    #[test]
    fn interrupted_catalog_switch_recovers_displaced_live_journal_before_transport() {
        let root = tempdir().unwrap();
        let (ownership, history) = live_sync_stores(root.path());
        let mut phases = SqliteRemoteDeltaLocalPhases::new(&ownership, &history);
        let a = live_binding_with(1, 10);
        let mut b = a.clone();
        b.revisions.model_catalog_fingerprint =
            crate::remote_protocol::test_model_catalog_fingerprint(2);
        let first = phases.recover_and_position(&a, at(30, 4, 1)).unwrap();
        let active = commit_live_page(&mut phases, &a, &first, 11).unwrap();
        let start = phases.recover_and_position(&b, at(30, 4, 1)).unwrap();
        let partial =
            commit_live_delta(&mut phases, &b, &start, one_change_page(22, 1, true)).unwrap();
        assert_eq!(
            phases.recover_and_position(&b, at(30, 4, 3)).unwrap(),
            partial
        );
        let restored = phases.recover_and_position(&a, at(30, 4, 3)).unwrap();
        assert_eq!(restored, first);
        assert_eq!(
            commit_live_page(&mut phases, &a, &restored, 11).unwrap(),
            active
        );
        assert_eq!(
            commit_live_page(&mut phases, &a, &active, 11).unwrap(),
            active
        );
    }

    #[test]
    fn interrupted_preview_retirement_recovers_without_resetting_new_pages() {
        let root = tempdir().unwrap();
        let profile = RedactionProfile::PreviewEnabled;
        let ownership = HistoryOwnershipStore::new(
            root.path().join("history"),
            PROFILE.parse().unwrap(),
            profile,
        );
        let (_, history) =
            crate::sqlite_history_initialization::initialize_for_test(&ownership).unwrap();
        let mut binding = live_binding_with(1, 10);
        binding.redaction_profile = profile;
        let source = &binding.source.node_id;
        history
            .save_source_metadata(
                &SourceMetadata::new_with_redaction_profile(
                    source.clone(),
                    SourceKind::Ssh,
                    "remote",
                    profile,
                )
                .unwrap(),
            )
            .unwrap();
        let mut phases = SqliteRemoteDeltaLocalPhases::new(&ownership, &history);
        let first = phases.recover_and_position(&binding, at(30, 4, 1)).unwrap();
        commit_live_page(&mut phases, &binding, &first, 11).unwrap();
        // Stop between retiring the visible history and deleting its cursors.
        with_sqlite_history_writer(
            &root.path().join("history"),
            RedactionProfile::Redacted,
            |history, writer| {
                queue_remote_preview_ingest_retirement(history, source, writer).unwrap();
                writer
                    .publish_remote_source_redaction_profile(source, RedactionProfile::Redacted)
                    .unwrap();
            },
        );
        let restarted = phases.recover_and_position(&binding, at(30, 4, 3)).unwrap();
        assert_eq!(restarted, first);
        let partial = commit_live_delta(
            &mut phases,
            &binding,
            &restarted,
            one_change_page(22, 1, true),
        )
        .unwrap();
        assert_eq!(
            phases.recover_and_position(&binding, at(30, 4, 4)).unwrap(),
            partial
        );
        assert!(history.load_remote_live_state(source).unwrap().is_none());
    }

    #[test]
    fn hidden_preview_retirement_without_marker_restarts_only_the_deleted_generation() {
        let root = tempdir().unwrap();
        let (_, history) = live_sync_stores(root.path());
        let profile = RedactionProfile::PreviewEnabled;
        let ownership = HistoryOwnershipStore::new(
            root.path().join("history"),
            PROFILE.parse().unwrap(),
            profile,
        );
        let mut binding = live_binding_with(1, 10);
        binding.redaction_profile = profile;
        let source = &binding.source.node_id;
        let mut phases = SqliteRemoteDeltaLocalPhases::new(&ownership, &history);
        let first = phases.recover_and_position(&binding, at(30, 4, 1)).unwrap();
        let partial =
            commit_live_delta(&mut phases, &binding, &first, one_change_page(22, 1, true)).unwrap();
        assert!(partial.delta_cursor.is_some());
        assert_eq!(
            phases.recover_and_position(&binding, at(30, 4, 3)).unwrap(),
            partial
        );

        // Simulate older preparation stopping between removing the hidden
        // preview history and recording its first ingest retirement marker.
        with_sqlite_history_writer(
            &root.path().join("history"),
            RedactionProfile::Redacted,
            |_, writer| {
                writer
                    .retry_remote_source_redaction_retirement(source)
                    .unwrap();
            },
        );
        // Even a request matching the surviving cursor and missing live
        // baseline cannot recreate the generation from just its final page.
        let stale = RemoteDeltaNextRequestPosition {
            known_live_revision: None,
            ..partial
        };
        let late = commit_live_delta(&mut phases, &binding, &stale, empty_page(22, 1)).unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::NotFound);

        // Another catalog can start before the original binding returns.
        // Keep its valid pages while resetting the orphaned position.
        let mut other = binding.clone();
        other.revisions.model_catalog_fingerprint =
            crate::remote_protocol::test_model_catalog_fingerprint(2);
        let start = phases.recover_and_position(&other, at(30, 4, 4)).unwrap();
        let page =
            commit_live_delta(&mut phases, &other, &start, one_change_page(22, 1, true)).unwrap();
        let restarted = phases.recover_and_position(&binding, at(30, 4, 5)).unwrap();
        assert_eq!(restarted, first);
        assert_eq!(
            phases.recover_and_position(&other, at(30, 4, 6)).unwrap(),
            page
        );
        commit_live_delta(&mut phases, &other, &page, empty_page(22, 1)).unwrap();
        with_sqlite_history_writer(&root.path().join("history"), profile, |_, writer| {
            writer
                .publish_remote_source_redaction_profile(source, profile)
                .unwrap();
        });
        assert_eq!(loaded_bucket_totals(&history, &other), vec![100]);
    }

    #[test]
    fn reentering_abandoned_bootstrap_recovers_only_before_transport() {
        let root = tempdir().unwrap();
        let (ownership, history) = live_sync_stores(root.path());
        let mut phases = SqliteRemoteDeltaLocalPhases::new(&ownership, &history);
        let a = live_binding_with(1, 10);
        let mut b = a.clone();
        b.revisions.model_catalog_fingerprint =
            crate::remote_protocol::test_model_catalog_fingerprint(2);
        let pending = phases.recover_and_position(&a, at(30, 4, 1)).unwrap();
        let first = phases.recover_and_position(&b, at(30, 4, 1)).unwrap();
        let active = commit_live_page(&mut phases, &b, &first, 22).unwrap();

        // A response from before B's first activation cannot replace B.
        let late = commit_live_page(&mut phases, &a, &pending, 11).unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(
            history
                .load_remote_live_state(&a.source.node_id)
                .unwrap()
                .unwrap()
                .journal_generation,
            Some(nonzero64(22))
        );

        // Recover A immediately, before B has another chance to sweep.
        let restarted = phases.recover_and_position(&a, at(30, 4, 3)).unwrap();
        assert_eq!(restarted.delta_cursor, None);
        let resumed = commit_live_page(&mut phases, &a, &restarted, 11).unwrap();
        assert_ne!(resumed.delta_cursor, active.delta_cursor);
        assert_eq!(
            commit_live_page(&mut phases, &a, &resumed, 11).unwrap(),
            resumed
        );
    }

    #[test]
    fn rejected_catalog_rollback_preserves_live_snapshot_and_incremental_sync() {
        let root = tempdir().unwrap();
        let (ownership, history) = live_sync_stores(root.path());
        let mut phases = SqliteRemoteDeltaLocalPhases::new(&ownership, &history);
        let a = live_binding_with(1, 10);
        let mut b = live_binding_with(1, 11);
        b.revisions.api_pricing_catalog = nonzero32(7);
        b.revisions.model_catalog_fingerprint =
            crate::remote_protocol::test_model_catalog_fingerprint(2);
        let first = phases.recover_and_position(&a, at(30, 4, 1)).unwrap();
        commit_live_page(&mut phases, &a, &first, 11).unwrap();
        let upgrade = phases.recover_and_position(&b, at(30, 4, 1)).unwrap();
        let current = commit_live_page(&mut phases, &b, &upgrade, 22).unwrap();
        let before = history
            .load_remote_live_state(&a.source.node_id)
            .unwrap()
            .unwrap();
        assert_eq!(before.journal_generation, Some(nonzero64(22)));
        let rollback = phases.recover_and_position(&a, at(30, 4, 1)).unwrap_err();
        assert!(rollback.to_string().contains("roll back"));

        // A cursorless candidate already prepared by an older binary still
        // needs the same protection inside the page transaction.
        {
            let lease = ownership.acquire_writer_lease().unwrap();
            let crate::history_ownership::OwnershipManifestStatus::Initialized(manifest) =
                ownership.load_manifest().unwrap()
            else {
                unreachable!()
            };
            let authority = ownership.authorize_v2_write(&lease, &manifest).unwrap();
            let writer = history.writer(&authority).unwrap();
            let ingest = RemoteDeltaIngestStateStore::new(history.clone(), a.clone()).unwrap();
            let mut session = ingest.try_begin().unwrap();
            session.start_bootstrap(&writer).unwrap();
        }
        let rejected = commit_live_page(&mut phases, &a, &first, 11).unwrap_err();
        assert!(rejected.to_string().contains("roll back"));
        assert_eq!(
            history.load_remote_live_state(&a.source.node_id).unwrap(),
            Some(before)
        );
        assert_eq!(
            phases.recover_and_position(&b, at(30, 4, 3)).unwrap(),
            current
        );
        assert_eq!(
            commit_live_page(&mut phases, &b, &current, 22).unwrap(),
            current
        );
    }

    fn stage_catalog_bootstrap<'a>(
        ingest: &'a RemoteDeltaIngestStateStore,
        writer: &SourceHistoryWriter<'_, '_, '_>,
        tokens: u64,
    ) -> RemoteDeltaIngestSession<'a> {
        let mut session = ingest.try_begin().unwrap();
        session.start_bootstrap(writer).unwrap();
        let binding = ingest.binding();
        let range = export_range(at(30, 3, 0), 60);
        let request = request(binding, None, range.clone());
        let payload = payload_for(
            range.clone(),
            vec![bucket_change(binding, 1, range.from, tokens)],
            Vec::new(),
        );
        let response = response(binding, range, one_change_page(1, 1, false), payload);
        let page = session
            .prepare_page(&request, &response, response.observed_at)
            .unwrap();
        apply_and_commit_remote_delta_page(&mut session, writer, &page, at(30, 4, 1)).unwrap();
        session
    }

    #[test]
    fn catalog_upgrade_keeps_resumable_bootstrap_then_reclaims_replaced_binding() {
        let root = tempdir().unwrap();
        with_sqlite_history_writer(
            root.path(),
            RedactionProfile::Redacted,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(source(1).node_id, SourceKind::Ssh, "remote").unwrap(),
                    )
                    .unwrap();
                let mut previous = binding_with(1, 10, 60);
                previous.revisions.api_pricing_catalog = nonzero32(7);
                let previous = store(root.path(), previous);
                let mut current = binding_with(1, 11, 60);
                current.revisions.api_pricing_catalog = nonzero32(8);
                current.revisions.model_catalog_fingerprint =
                    crate::remote_protocol::test_model_catalog_fingerprint(2);
                let current = store(root.path(), current);
                let mut first = stage_catalog_bootstrap(&previous, writer, 10);
                let old = activate_remote_delta_bootstrap(&mut first, writer, at(30, 4, 2))
                    .unwrap()
                    .unwrap()
                    .activation;
                drop(first);
                let staged = stage_catalog_bootstrap(&current, writer, 20);
                let ready = staged.bootstrap_activation_required().unwrap().unwrap();
                drop(staged);

                assert_eq!(
                    garbage_collect_retired_remote_history_generation(
                        &previous,
                        writer,
                        &ready.generation
                    )
                    .unwrap(),
                    RemoteHistoryGenerationGcOutcome::SkippedProtected
                );
                assert_eq!(loaded_bucket_totals(history, previous.binding()), vec![10]);
                let mut resumed = current.try_begin().unwrap();
                let report = activate_remote_delta_bootstrap(&mut resumed, writer, at(30, 4, 3))
                    .unwrap()
                    .unwrap();
                assert_eq!(report.activation, ready);
                assert_eq!(
                    report.cleanup,
                    RemoteGenerationCleanup::Completed(RemoteHistoryGenerationGcOutcome::Deleted)
                );
                assert_eq!(resumed.status().deferred_cleanup_count, 0);
                drop(resumed);
                assert_eq!(loaded_bucket_totals(history, current.binding()), vec![20]);
                assert_eq!(
                    garbage_collect_retired_remote_history_generation(
                        &current,
                        writer,
                        &old.generation
                    )
                    .unwrap(),
                    RemoteHistoryGenerationGcOutcome::NotFound
                );
                // Reopening the previous binding must never resurrect the old cursor.
                assert_eq!(previous.try_begin().unwrap().status().active_cursor, None);
            },
        );
    }

    #[test]
    fn sweep_recovers_superseded_binding_and_rolls_back_incomplete_cleanup() {
        let root = tempdir().unwrap();
        with_sqlite_history_writer(
            root.path(),
            RedactionProfile::Redacted,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(source(1).node_id, SourceKind::Ssh, "remote").unwrap(),
                    )
                    .unwrap();
                let previous = store(root.path(), binding_with(1, 1, 60));
                let current = store(root.path(), binding_with(1, 2, 60));
                let mut first = stage_catalog_bootstrap(&previous, writer, 10);
                activate_remote_delta_bootstrap(&mut first, writer, at(30, 4, 2))
                    .unwrap()
                    .unwrap();
                first.start_bootstrap(writer).unwrap();
                drop(first);

                // Model a committed upgrade that left both the old cursor and its
                // replacement bootstrap behind. Another binding now owns the manifest.
                let mut second = stage_catalog_bootstrap(&current, writer, 20);
                let db = history.sqlite_database();
                let old_key = previous.sqlite_state_key();
                let old_anchor = previous.sqlite_anchor_key();
                let anchor = db
                    .write(|connection| {
                        let anchor = database::state::<StoredRemoteDeltaIngestAnchor>(
                            connection,
                            &old_anchor,
                        )?
                        .unwrap();
                        database::delete_state(connection, &old_anchor)?;
                        Ok(anchor)
                    })
                    .unwrap();
                let report = activate_remote_delta_bootstrap(&mut second, writer, at(30, 4, 3))
                    .unwrap()
                    .unwrap();
                assert!(matches!(
                    report.cleanup,
                    RemoteGenerationCleanup::Deferred {
                        error_kind: io::ErrorKind::InvalidData,
                        ..
                    }
                ));
                drop(second);
                let mut recovered = current.try_begin().unwrap();
                assert_eq!(recovered.status().deferred_cleanup_count, 1);
                db.write(|connection| database::set_state(connection, &old_anchor, &anchor))
                    .unwrap();

                let error = recovered
                    .with_generation_cleanup(writer, |connection, _| {
                        assert!(
                            database::state::<StoredRemoteDeltaIngestState>(connection, &old_key)?
                                .is_none()
                        );
                        assert!(
                            database::state::<StoredRemoteDeltaIngestAnchor>(
                                connection,
                                &old_anchor
                            )?
                            .is_none()
                        );
                        Err::<(), _>(io::Error::other("simulated interrupted cleanup"))
                    })
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::Other);
                db.read(|connection| {
                    assert!(
                        database::state::<StoredRemoteDeltaIngestState>(connection, &old_key)?
                            .is_some()
                    );
                    assert!(
                        database::state::<StoredRemoteDeltaIngestAnchor>(connection, &old_anchor)?
                            .is_some()
                    );
                    Ok(())
                })
                .unwrap();
                assert_eq!(
                    sweep_unreferenced_remote_history_generations(&recovered, writer).unwrap(),
                    RemoteHistoryGenerationSweepReport {
                        deleted: 2,
                        skipped: 1,
                        remaining: 0
                    }
                );
                assert_eq!(
                    retry_deferred_remote_generation_cleanup(&mut recovered, writer).unwrap(),
                    vec![RemoteGenerationCleanup::Completed(
                        RemoteHistoryGenerationGcOutcome::NotFound
                    )]
                );
                assert_eq!(recovered.status().deferred_cleanup_count, 0);
                assert_eq!(
                    recovered.status().active_cursor,
                    Some(report.activation.cursor)
                );
                assert_eq!(loaded_bucket_totals(history, current.binding()), vec![20]);
            },
        );
    }

    #[test]
    fn sqlite_remote_page_rolls_back_history_live_and_cursor_then_replays_high_u64() {
        let root = tempdir().unwrap();
        let binding = live_binding_with(u64::MAX, 1);
        with_sqlite_history_writer(root.path(), binding.redaction_profile, |history, writer| {
            writer
                .save_source_metadata(
                    &SourceMetadata::new(binding.source.node_id.clone(), SourceKind::Ssh, "remote")
                        .unwrap(),
                )
                .unwrap();
            let ingest =
                RemoteDeltaIngestStateStore::new(history.clone(), binding.clone()).unwrap();
            let mut session = ingest.try_begin().unwrap();
            session.start_bootstrap(writer).unwrap();
            let range = export_range(at(30, 3, 0), 60);
            let req = request(&binding, None, range.clone());
            let mut payload = payload_for(
                range.clone(),
                vec![bucket_change(&binding, 1, at(30, 3, 0), u64::MAX)],
                Vec::new(),
            );
            payload.live = Some(RemoteLiveState {
                live_revision: nonzero64(u64::MAX),
                snapshot: Some(RemoteLiveSnapshot {
                    captured_at: at(30, 3, 59),
                    tasks: Vec::new(),
                    turns: Vec::new(),
                }),
            });
            let response = response(
                &binding,
                range,
                one_change_page(u64::MAX, 1, false),
                payload,
            );
            let page = session
                .prepare_page(&req, &response, response.observed_at)
                .unwrap();
            let previous = session.state.clone();
            let database = history.sqlite_database();
            let live_key = database
                .namespace(
                    &history
                        .source_directory(&binding.source.node_id)
                        .join(binding.redaction_profile.directory_name())
                        .join("remote-live.json"),
                )
                .unwrap();
            database
                .write(|connection| database::set_state(connection, &live_key, &false))
                .unwrap();
            let error =
                apply_and_commit_remote_delta_page(&mut session, writer, &page, at(30, 4, 1))
                    .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert!(
                error.to_string().contains("StoredRemoteLiveSnapshot"),
                "{error}"
            );
            database
                .write(|connection| {
                    assert_eq!(database::state::<bool>(connection, &live_key)?, Some(false));
                    database::delete_state(connection, &live_key)
                })
                .unwrap();
            assert_eq!(session.state, previous);
            assert_eq!(session.pending_page().unwrap(), Some(page.clone()));
            assert!(session.bootstrap_activation_required().unwrap().is_none());
            assert!(
                history
                    .load_remote_live_state(&binding.source.node_id)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                database
                    .read(|connection| connection
                        .query_row("SELECT count(*) FROM history_records", [], |row| row
                            .get::<_, i64>(0))
                        .map_err(io::Error::other))
                    .unwrap(),
                0
            );
            let (page_result, io) = database.measure_io(|| {
                apply_and_commit_remote_delta_page(&mut session, writer, &page, at(30, 4, 1))
            });
            page_result.unwrap();
            assert_eq!((io.connection_opens, io.write_connection_opens), (0, 1));
            let (activation, io) = database
                .measure_io(|| activate_remote_delta_bootstrap(&mut session, writer, at(30, 4, 1)));
            activation.unwrap().unwrap();
            assert_eq!((io.connection_opens, io.write_connection_opens), (0, 1));
            assert_eq!(loaded_bucket_totals(history, &binding), vec![u64::MAX]);
            assert_eq!(
                session
                    .next_request_position()
                    .unwrap()
                    .delta_cursor
                    .unwrap()
                    .generation
                    .get(),
                u64::MAX
            );
            assert_eq!(
                history
                    .load_remote_live_state(&binding.source.node_id)
                    .unwrap()
                    .unwrap()
                    .live_revision
                    .get(),
                u64::MAX
            );
            assert!(!ingest.namespace_directory().exists());
            assert!(
                !history
                    .source_remote_history_directory(
                        &binding.source.node_id,
                        binding.redaction_profile
                    )
                    .exists()
            );
        });
    }

    #[test]
    fn sqlite_incremental_generations_reuse_the_same_record_stream() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        with_sqlite_history_writer(root.path(), binding.redaction_profile, |history, writer| {
            writer
                .save_source_metadata(
                    &SourceMetadata::new(binding.source.node_id.clone(), SourceKind::Ssh, "remote")
                        .unwrap(),
                )
                .unwrap();
            let ingest =
                RemoteDeltaIngestStateStore::new(history.clone(), binding.clone()).unwrap();
            let mut session = ingest.try_begin().unwrap();
            session.start_bootstrap(writer).unwrap();
            let range = export_range(at(30, 3, 0), 60);
            let initial = response(
                &binding,
                range.clone(),
                one_change_page(9, 1, false),
                payload_for(
                    range.clone(),
                    vec![bucket_change(&binding, 1, at(30, 3, 0), 31)],
                    Vec::new(),
                ),
            );
            let page = session
                .prepare_page(
                    &request(&binding, None, range.clone()),
                    &initial,
                    initial.observed_at,
                )
                .unwrap();
            apply_and_commit_remote_delta_page(&mut session, writer, &page, at(30, 4, 1)).unwrap();
            activate_remote_delta_bootstrap(&mut session, writer, at(30, 4, 1)).unwrap();
            let before = history
                .active_remote_history_ref(&binding.source.node_id, binding.redaction_profile)
                .unwrap()
                .unwrap();
            let database = history.sqlite_database();
            let stream = database
                .read(|connection| {
                    connection
                        .query_row("SELECT namespace FROM history_records LIMIT 1", [], |row| {
                            row.get::<_, String>(0)
                        })
                        .map_err(io::Error::other)
                })
                .unwrap();
            for sequence in 2..=4 {
                let cursor = session.next_request_position().unwrap().delta_cursor;
                let response = response(
                    &binding,
                    range.clone(),
                    one_change_page(9, sequence, false),
                    payload_for(
                        range.clone(),
                        vec![bucket_change(
                            &binding,
                            sequence,
                            at(30, 3, 0),
                            sequence * 31,
                        )],
                        Vec::new(),
                    ),
                );
                let page = session
                    .prepare_page(
                        &request(&binding, cursor, range.clone()),
                        &response,
                        response.observed_at,
                    )
                    .unwrap();
                let (result, io) = database.measure_io(|| {
                    apply_and_commit_remote_delta_page(
                        &mut session,
                        writer,
                        &page,
                        at(30, 4, sequence as u32),
                    )
                });
                result.unwrap();
                assert_eq!((io.connection_opens, io.write_connection_opens), (0, 1));
                assert_eq!(loaded_bucket_totals(history, &binding), vec![sequence * 31]);
                assert_eq!(
                    database
                        .read(|connection| connection
                            .query_row("SELECT namespace FROM history_records LIMIT 1", [], |row| {
                                row.get::<_, String>(0)
                            })
                            .map_err(io::Error::other))
                        .unwrap(),
                    stream
                );
                assert_eq!(
                    database
                        .read(|connection| connection
                            .query_row("SELECT count(*) FROM history_records", [], |row| row
                                .get::<_, i64>(0))
                            .map_err(io::Error::other))
                        .unwrap(),
                    1
                );
            }
            let after = history
                .active_remote_history_ref(&binding.source.node_id, binding.redaction_profile)
                .unwrap()
                .unwrap();
            assert_eq!(before.generation(), after.generation());
            assert_eq!(before.binding(), after.binding());
        });
    }

    #[test]
    fn complete_binding_has_a_stable_isolated_namespace() {
        let root = tempdir().unwrap();
        let base = binding_with(1, 1, 60);
        let same = store(root.path(), base.clone());
        let generation_changed = store(root.path(), binding_with(2, 1, 60));
        let revision_changed = store(root.path(), binding_with(1, 2, 60));
        let policy_changed = store(root.path(), binding_with(1, 1, 120));

        assert_eq!(
            same.namespace_directory(),
            store(root.path(), base).namespace_directory()
        );
        let paths = [
            same.namespace_directory(),
            generation_changed.namespace_directory(),
            revision_changed.namespace_directory(),
            policy_changed.namespace_directory(),
        ];
        for (index, path) in paths.iter().enumerate() {
            assert!(
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(BINDING_NAMESPACE_PREFIX)
            );
            assert!(paths[..index].iter().all(|other| other != path));
        }

        // Bindings have separate durable state, while one source-wide lock
        // still fences delayed work from another generation/revision.
        let held = same.try_begin().unwrap();
        assert_eq!(
            generation_changed.try_begin().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);

        // Each binding can initialize independently instead of colliding with
        // another binding's immutable anchor.
        generation_changed.try_begin().unwrap();
        revision_changed.try_begin().unwrap();
        policy_changed.try_begin().unwrap();
    }

    #[test]
    fn source_purge_removes_the_selected_ingest_namespace_idempotently() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        let source_namespace = ingest.source_namespace_directory();

        with_history_writer(
            root.path(),
            PROFILE,
            RedactionProfile::Redacted,
            |history, writer| {
                drop(ingest.try_begin().unwrap());
                assert!(source_namespace.is_dir());
                let first = purge_remote_ingest_state_for_source(
                    history,
                    &binding.source().node_id,
                    writer,
                )
                .unwrap();
                assert_eq!(first.namespaces_removed, 1);
                assert!(source_namespace.is_dir());
                history
                    .sqlite_database()
                    .read(|connection| {
                        assert!(
                            database::state::<StoredRemoteDeltaIngestState>(
                                connection,
                                &ingest.sqlite_state_key()
                            )?
                            .is_none()
                        );
                        assert!(
                            database::state::<StoredRemoteDeltaIngestAnchor>(
                                connection,
                                &ingest.sqlite_anchor_key()
                            )?
                            .is_none()
                        );
                        Ok(())
                    })
                    .unwrap();
                let replay = purge_remote_ingest_state_for_source(
                    history,
                    &binding.source().node_id,
                    writer,
                )
                .unwrap();
                assert_eq!(replay.namespaces_removed, 0);
            },
        );
    }

    #[test]
    fn bootstrap_is_initialized_before_transport_without_retaining_local_locks() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |_history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let mut initialization = ingest.try_begin().unwrap();
                assert_eq!(
                    initialization.next_request_position().unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                initialization.start_bootstrap(writer).unwrap();
                let legacy_key = format!(
                    "remote-ingest/{}/{}/{}/{}/state",
                    binding.profile_id.as_str(),
                    binding.redaction_profile.directory_name(),
                    binding.source.node_id.as_str(),
                    ingest.binding_namespace
                );
                let stored: Vec<u8> = ingest
                    .history_store
                    .sqlite_database()
                    .read(|connection| {
                        connection
                            .query_row(
                                "SELECT payload FROM history_state WHERE state_key=?1",
                                [&legacy_key],
                                |row| row.get(0),
                            )
                            .map_err(database::sql_error)
                    })
                    .unwrap();
                assert_eq!(stored, serde_json::to_vec(&initialization.state).unwrap());
                assert_eq!(
                    initialization.next_request_position().unwrap(),
                    RemoteDeltaNextRequestPosition {
                        delta_cursor: None,
                        exact_range: None,
                        known_live_revision: None,
                    }
                );
                drop(initialization);
            },
        );

        // This is the transport phase: both the ownership writer lease and
        // the ingest lock from initialization have been released. Acquiring
        // them again in the canonical order proves neither leaked into SSH.
        let ownership = HistoryOwnershipStore::new(
            root.path().to_path_buf(),
            PROFILE.parse().unwrap(),
            binding.redaction_profile,
        );
        let _lease = ownership.acquire_writer_lease().unwrap();
        let concurrent = ingest.try_begin().unwrap();
        assert_eq!(
            concurrent.next_request_position().unwrap(),
            RemoteDeltaNextRequestPosition {
                delta_cursor: None,
                exact_range: None,
                known_live_revision: None,
            }
        );
    }

    #[test]
    fn live_baseline_drives_requests_and_historical_uncertainty_does_not_poison_live_quality() {
        let root = tempdir().unwrap();
        let binding = live_binding_with(1, 1);
        let ingest = store(root.path(), binding.clone());
        let range = export_range(at(30, 3, 0), 60);
        let captured_at = at(30, 3, 59);
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let mut initialized = ingest.try_begin().unwrap();
                initialized.start_bootstrap(writer).unwrap();
                drop(initialized);

                let initial_request = request(&binding, None, range.clone());
                let mut initial_payload = payload_for(range.clone(), Vec::new(), Vec::new());
                initial_payload.coverage.range_complete = false;
                initial_payload.coverage.partial_reasons =
                    vec!["historical_coverage_unproven".to_owned()];
                initial_payload.live = Some(RemoteLiveState {
                    live_revision: nonzero64(1),
                    snapshot: Some(RemoteLiveSnapshot {
                        captured_at,
                        tasks: Vec::new(),
                        turns: Vec::new(),
                    }),
                });
                let initial_response =
                    response(&binding, range.clone(), empty_page(9, 0), initial_payload);
                let mut initial = ingest.try_begin().unwrap();
                let page = initial
                    .prepare_page(
                        &initial_request,
                        &initial_response,
                        initial_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut initial, writer, &page, at(30, 4, 2))
                    .unwrap();
                activate_remote_delta_bootstrap(&mut initial, writer, at(30, 4, 2))
                    .unwrap()
                    .unwrap();
                let position = initial.next_request_position().unwrap();
                assert_eq!(position.known_live_revision, Some(nonzero64(1)));
                drop(initial);

                let stored = history
                    .load_remote_live_state(&binding.source.node_id)
                    .unwrap()
                    .unwrap();
                assert!(stored.range_complete);
                assert!(stored.partial_reasons.is_empty());
                assert!(stored.warning_codes.is_empty());

                let mut unchanged_request = request(&binding, position.delta_cursor, range.clone());
                let RemoteExportRequestBody::Delta(delta) = &mut unchanged_request.request else {
                    unreachable!();
                };
                delta.known_live_revision = Some(nonzero64(1));
                let mut unchanged_payload = payload_for(range.clone(), Vec::new(), Vec::new());
                unchanged_payload.coverage.range_complete = false;
                unchanged_payload.coverage.partial_reasons =
                    vec!["historical_coverage_unproven".to_owned()];
                unchanged_payload.live = Some(RemoteLiveState {
                    live_revision: nonzero64(1),
                    snapshot: None,
                });
                let unchanged_response =
                    response(&binding, range.clone(), empty_page(9, 0), unchanged_payload);
                let mut unchanged = ingest.try_begin().unwrap();
                let page = unchanged
                    .prepare_page(
                        &unchanged_request,
                        &unchanged_response,
                        unchanged_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut unchanged, writer, &page, at(30, 4, 3))
                    .unwrap();
                drop(unchanged);

                let database = history.sqlite_database();
                let live_key = database
                    .namespace(
                        &history
                            .source_directory(&binding.source.node_id)
                            .join(binding.redaction_profile.directory_name())
                            .join("remote-live.json"),
                    )
                    .unwrap();
                database
                    .write(|connection| database::delete_state(connection, &live_key))
                    .unwrap();
                let missing = ingest.try_begin().unwrap();
                let missing_position = missing.next_request_position().unwrap();
                assert_eq!(missing_position.delta_cursor, position.delta_cursor);
                assert_eq!(missing_position.known_live_revision, None);
                drop(missing);

                let restored_request =
                    request(&binding, missing_position.delta_cursor, range.clone());
                let mut restored_payload = payload_for(range.clone(), Vec::new(), Vec::new());
                restored_payload.coverage.range_complete = false;
                restored_payload.coverage.partial_reasons = vec![
                    "historical_coverage_unproven".to_owned(),
                    "live_snapshot_truncated".to_owned(),
                ];
                restored_payload.warnings = vec![RemoteDeltaWarning {
                    code: "live_snapshot_truncated".to_owned(),
                    occurrences: nonzero64(2),
                }];
                restored_payload.live = Some(RemoteLiveState {
                    live_revision: nonzero64(1),
                    snapshot: Some(RemoteLiveSnapshot {
                        captured_at,
                        tasks: Vec::new(),
                        turns: Vec::new(),
                    }),
                });
                let restored_response =
                    response(&binding, range, empty_page(9, 0), restored_payload);
                let mut restored = ingest.try_begin().unwrap();
                let page = restored
                    .prepare_page(
                        &restored_request,
                        &restored_response,
                        restored_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut restored, writer, &page, at(30, 4, 4))
                    .unwrap();
                assert_eq!(
                    restored
                        .next_request_position()
                        .unwrap()
                        .known_live_revision,
                    Some(nonzero64(1))
                );
                let stored = history
                    .load_remote_live_state(&binding.source.node_id)
                    .unwrap()
                    .unwrap();
                assert!(!stored.range_complete);
                assert_eq!(stored.partial_reasons, vec!["live_snapshot_truncated"]);
                assert_eq!(stored.warning_codes, vec!["live_snapshot_truncated"]);
            },
        );
    }

    #[test]
    fn multipage_bootstrap_is_invisible_and_activation_rolls_back_atomically() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let range = export_range(at(30, 1, 0), 60);

                let mut initialized = ingest.try_begin().unwrap();
                initialized.start_bootstrap(writer).unwrap();
                drop(initialized);

                let first_request = request(&binding, None, range.clone());
                let first_response = response(
                    &binding,
                    range.clone(),
                    one_change_page(9, 1, true),
                    payload_for(
                        range.clone(),
                        vec![bucket_change(&binding, 1, at(30, 1, 0), 10)],
                        Vec::new(),
                    ),
                );
                let mut first = ingest.try_begin().unwrap();
                let first_page = first
                    .prepare_page(&first_request, &first_response, first_response.observed_at)
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut first, writer, &first_page, at(30, 4, 1))
                    .unwrap();
                drop(first);
                assert_eq!(loaded_bucket_totals(history, &binding), Vec::<u64>::new());

                let second_request = request(
                    &binding,
                    Some(DeltaCursor {
                        generation: nonzero64(9),
                        sequence: 1,
                    }),
                    range.clone(),
                );
                let second_response = response(
                    &binding,
                    range.clone(),
                    one_change_page(9, 2, false),
                    payload_for(
                        range.clone(),
                        vec![bucket_change(&binding, 2, at(30, 1, 15), 20)],
                        Vec::new(),
                    ),
                );
                let mut second = ingest.try_begin().unwrap();
                let second_page = second
                    .prepare_page(
                        &second_request,
                        &second_response,
                        second_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut second, writer, &second_page, at(30, 4, 2))
                    .unwrap();
                let first_activation =
                    activate_remote_delta_bootstrap(&mut second, writer, at(30, 4, 2))
                        .unwrap()
                        .unwrap();
                assert_eq!(
                    first_activation.cleanup,
                    RemoteGenerationCleanup::NotRequired
                );
                let first_active_generation = first_activation.activation.generation.clone();
                let first_active_directory = history.source_remote_history_generation_directory(
                    &binding.source.node_id,
                    binding.redaction_profile,
                    &source_history_generation(&first_active_generation).unwrap(),
                );
                drop(second);
                assert_eq!(loaded_bucket_totals(history, &binding), vec![10, 20]);

                let mut replacement = ingest.try_begin().unwrap();
                assert_eq!(
                    replacement.status().active_generation,
                    Some(first_active_generation)
                );
                let replacement_generation = replacement.start_bootstrap(writer).unwrap();
                drop(replacement);

                let replacement_first_request = request(&binding, None, range.clone());
                let replacement_first_response = response(
                    &binding,
                    range.clone(),
                    one_change_page(10, 1, true),
                    payload_for(
                        range.clone(),
                        vec![bucket_change(&binding, 1, at(30, 1, 0), 30)],
                        Vec::new(),
                    ),
                );
                let mut replacement_first = ingest.try_begin().unwrap();
                let replacement_first_page = replacement_first
                    .prepare_page(
                        &replacement_first_request,
                        &replacement_first_response,
                        replacement_first_response.observed_at,
                    )
                    .unwrap();
                assert_eq!(
                    replacement_first_page.target,
                    RemoteDeltaApplyTarget::Staging(replacement_generation.clone())
                );
                apply_and_commit_remote_delta_page(
                    &mut replacement_first,
                    writer,
                    &replacement_first_page,
                    at(30, 4, 3),
                )
                .unwrap();
                drop(replacement_first);
                assert_eq!(loaded_bucket_totals(history, &binding), vec![10, 20]);

                let replacement_second_request = request(
                    &binding,
                    Some(DeltaCursor {
                        generation: nonzero64(10),
                        sequence: 1,
                    }),
                    range.clone(),
                );
                let replacement_second_response = response(
                    &binding,
                    range.clone(),
                    one_change_page(10, 2, false),
                    payload_for(
                        range,
                        vec![bucket_change(&binding, 2, at(30, 1, 15), 40)],
                        Vec::new(),
                    ),
                );
                let mut replacement_second = ingest.try_begin().unwrap();
                let replacement_second_page = replacement_second
                    .prepare_page(
                        &replacement_second_request,
                        &replacement_second_response,
                        replacement_second_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(
                    &mut replacement_second,
                    writer,
                    &replacement_second_page,
                    at(30, 4, 4),
                )
                .unwrap();

                let ready = replacement_second
                    .bootstrap_activation_required()
                    .unwrap()
                    .unwrap();
                let db = history.sqlite_database();
                let revision_key = db
                    .namespace(
                        &history
                            .source_directory(&binding.source.node_id)
                            .join(binding.redaction_profile.directory_name())
                            .join("remote-publication-revision.json"),
                    )
                    .unwrap();
                let revision = db
                    .write(|connection| {
                        let revision = database::state::<u64>(connection, &revision_key)?.unwrap();
                        database::set_state(connection, &revision_key, &u64::MAX)?;
                        Ok(revision)
                    })
                    .unwrap();
                let error =
                    activate_remote_delta_bootstrap(&mut replacement_second, writer, at(30, 4, 4))
                        .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("remote publication revision overflow")
                );
                assert_eq!(loaded_bucket_totals(history, &binding), vec![10, 20]);
                assert!(replacement_second.status().activation_required);
                // A malformed, unrelated generation is encountered only by the post-activation sweep.
                let extra =
                    source_history_generation(&RemoteHistoryGenerationId::generate().unwrap())
                        .unwrap();
                let extra_key = db
                    .namespace(
                        &history
                            .source_remote_history_generation_directory(
                                &binding.source.node_id,
                                binding.redaction_profile,
                                &extra,
                            )
                            .join("generation.json"),
                    )
                    .unwrap();
                db.write(|connection| {
                    database::set_state(connection, &revision_key, &revision)?;
                    database::set_state(connection, &extra_key, &false)
                })
                .unwrap();
                drop(replacement_second);

                let mut recovered = ingest.try_begin().unwrap();
                assert!(recovered.status().activation_required);
                let (replayed, io) = db.measure_io(|| {
                    activate_remote_delta_bootstrap(&mut recovered, writer, at(30, 4, 4))
                });
                let replayed = replayed.unwrap().unwrap();
                assert_eq!(replayed.activation, ready);
                assert!(matches!(
                    replayed.cleanup,
                    RemoteGenerationCleanup::Deferred {
                        error_kind: io::ErrorKind::InvalidData,
                        ..
                    }
                ));
                assert_eq!(
                    io.write_connection_opens, 2,
                    "activation must commit before retired-generation cleanup starts"
                );
                drop(recovered);
                let mut recovered = ingest.try_begin().unwrap();
                assert_eq!(recovered.status().deferred_cleanup_count, 1);
                assert_eq!(recovered.status().active_cursor, Some(ready.cursor));
                assert_eq!(loaded_bucket_totals(history, &binding), vec![30, 40]);
                db.write(|connection| database::delete_state(connection, &extra_key))
                    .unwrap();
                let range = export_range(at(30, 1, 0), 60);
                let next_request = request(&binding, Some(ready.cursor), range.clone());
                let next_response = response(
                    &binding,
                    range.clone(),
                    empty_page(10, 2),
                    payload_for(range, Vec::new(), Vec::new()),
                );
                let pending = recovered
                    .prepare_page(&next_request, &next_response, next_response.observed_at)
                    .unwrap();
                assert_eq!(
                    retry_deferred_remote_generation_cleanup(&mut recovered, writer).unwrap(),
                    vec![RemoteGenerationCleanup::Completed(
                        RemoteHistoryGenerationGcOutcome::Deleted
                    )]
                );
                assert_eq!(recovered.pending_page().unwrap(), Some(pending));
                drop(recovered);
                let recovered = ingest.try_begin().unwrap();
                assert!(recovered.pending_page().unwrap().is_none());
                assert_eq!(recovered.status().deferred_cleanup_count, 0);
                let old_key = db
                    .namespace(&first_active_directory.join("generation.json"))
                    .unwrap();
                assert!(
                    db.read(|connection| database::state::<serde_json::Value>(
                        connection, &old_key
                    ))
                    .unwrap()
                    .is_none()
                );
                assert_eq!(recovered.status().active_generation, Some(ready.generation));
                assert_eq!(recovered.status().active_cursor, Some(ready.cursor));
                assert!(!recovered.status().activation_required);
                assert_eq!(loaded_bucket_totals(history, &binding), vec![30, 40]);
            },
        );
    }

    #[test]
    fn bootstrap_cas_rejects_stale_manifest_and_old_binding_rollback() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let range = export_range(at(30, 1, 0), 60);

                let mut initial = ingest.try_begin().unwrap();
                initial.start_bootstrap(writer).unwrap();
                let initial_request = request(&binding, None, range.clone());
                let initial_response = response(
                    &binding,
                    range.clone(),
                    empty_page(9, 0),
                    payload_for(range.clone(), Vec::new(), Vec::new()),
                );
                let initial_page = initial
                    .prepare_page(
                        &initial_request,
                        &initial_response,
                        initial_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(
                    &mut initial,
                    writer,
                    &initial_page,
                    at(30, 4, 0),
                )
                .unwrap();
                activate_remote_delta_bootstrap(&mut initial, writer, at(30, 4, 1))
                    .unwrap()
                    .unwrap();
                drop(initial);

                let expected_a = history
                    .active_remote_history_ref(&binding.source.node_id, binding.redaction_profile)
                    .unwrap()
                    .unwrap();
                let mut stale = ingest.try_begin().unwrap();
                stale.start_bootstrap(writer).unwrap();
                let stale_request = request(&binding, None, range.clone());
                let stale_response = response(
                    &binding,
                    range.clone(),
                    empty_page(10, 0),
                    payload_for(range.clone(), Vec::new(), Vec::new()),
                );
                let stale_page = stale
                    .prepare_page(&stale_request, &stale_response, stale_response.observed_at)
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut stale, writer, &stale_page, at(30, 4, 2))
                    .unwrap();
                drop(stale);

                let competing_generation = RemoteHistoryGenerationId::generate().unwrap();
                let competing_history_generation =
                    source_history_generation(&competing_generation).unwrap();
                let current_binding = source_history_binding(&binding).unwrap();
                writer
                    .ensure_remote_history_generation(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        &competing_history_generation,
                        &current_binding,
                    )
                    .unwrap();
                writer
                    .activate_remote_history_generation(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        Some(&expected_a),
                        &competing_history_generation,
                        &current_binding,
                        at(30, 4, 3),
                    )
                    .unwrap();

                let mut stale = ingest.try_begin().unwrap();
                let error =
                    activate_remote_delta_bootstrap(&mut stale, writer, at(30, 4, 4)).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
                assert!(stale.status().activation_required);
                drop(stale);

                let newer_binding = binding_with(2, 1, 60);
                let newer_history_binding = source_history_binding(&newer_binding).unwrap();
                let current = history
                    .active_remote_history_ref(&binding.source.node_id, binding.redaction_profile)
                    .unwrap()
                    .unwrap();
                let newer_generation = RemoteHistoryGenerationId::generate().unwrap();
                let newer_history_generation =
                    source_history_generation(&newer_generation).unwrap();
                writer
                    .ensure_remote_history_generation(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        &newer_history_generation,
                        &newer_history_binding,
                    )
                    .unwrap();
                writer
                    .activate_remote_history_generation(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        Some(&current),
                        &newer_history_generation,
                        &newer_history_binding,
                        at(30, 4, 5),
                    )
                    .unwrap();

                // A separate old-binding namespace snapshots the newer active
                // ref correctly, but its candidate still cannot roll back the
                // source generation during CAS activation.
                let old_policy_binding = binding_with(1, 1, 120);
                let old_ingest = store(root.path(), old_policy_binding.clone());
                let old_range = export_range(at(30, 1, 0), 120);
                let mut old = old_ingest.try_begin().unwrap();
                old.start_bootstrap(writer).unwrap();
                let old_request = request(&old_policy_binding, None, old_range.clone());
                let old_response = response(
                    &old_policy_binding,
                    old_range.clone(),
                    empty_page(11, 0),
                    payload_for(old_range, Vec::new(), Vec::new()),
                );
                let old_page = old
                    .prepare_page(&old_request, &old_response, old_response.observed_at)
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut old, writer, &old_page, at(30, 4, 6))
                    .unwrap();
                let rollback =
                    activate_remote_delta_bootstrap(&mut old, writer, at(30, 4, 7)).unwrap_err();
                assert_eq!(rollback.kind(), io::ErrorKind::InvalidData);
                assert!(rollback.to_string().contains("roll back"));
                assert!(old.status().activation_required);
                assert_eq!(
                    history
                        .active_remote_history_ref(
                            &binding.source.node_id,
                            binding.redaction_profile,
                        )
                        .unwrap()
                        .unwrap()
                        .binding()
                        .source(),
                    newer_history_binding.source()
                );
            },
        );
    }

    #[test]
    fn bridge_rejects_tampered_pages_and_cross_namespace_writers() {
        let root = tempdir().unwrap();
        let other_root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        let range = export_range(at(30, 1, 0), 60);
        let request = request(&binding, None, range.clone());
        let response = response(
            &binding,
            range.clone(),
            one_change_page(9, 1, false),
            payload_for(
                range,
                vec![bucket_change(&binding, 1, at(30, 1, 0), 10)],
                Vec::new(),
            ),
        );
        let page = with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |_history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let mut session = ingest.try_begin().unwrap();
                session.start_bootstrap(writer).unwrap();
                let page = session
                    .prepare_page(&request, &response, response.observed_at)
                    .unwrap();
                let mut tampered = page.clone();
                tampered.target =
                    RemoteDeltaApplyTarget::Staging(RemoteHistoryGenerationId::generate().unwrap());
                let error = apply_and_commit_remote_delta_page(
                    &mut session,
                    writer,
                    &tampered,
                    at(30, 4, 0),
                )
                .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
                assert!(error.to_string().contains("prepared page"));
                page
            },
        );

        with_history_writer(
            other_root.path(),
            PROFILE,
            binding.redaction_profile,
            |_history, writer| {
                let mut session = ingest.try_begin().unwrap();
                let error =
                    apply_and_commit_remote_delta_page(&mut session, writer, &page, at(30, 4, 0))
                        .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert!(error.to_string().contains("state root and profile"));
            },
        );
        with_history_writer(
            root.path(),
            OTHER_PROFILE,
            binding.redaction_profile,
            |_history, writer| {
                let mut session = ingest.try_begin().unwrap();
                let error =
                    apply_and_commit_remote_delta_page(&mut session, writer, &page, at(30, 4, 0))
                        .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
                assert!(error.to_string().contains("state root and profile"));
            },
        );

        assert_eq!(page.next_cursor.sequence, 1);
    }

    #[test]
    fn repeated_active_pages_keep_one_generation() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        let range = export_range(at(30, 1, 0), 60);

        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();

                let mut initial = ingest.try_begin().unwrap();
                initial.start_bootstrap(writer).unwrap();
                let initial_request = request(&binding, None, range.clone());
                let initial_response = response(
                    &binding,
                    range.clone(),
                    empty_page(9, 0),
                    payload_for(range.clone(), Vec::new(), Vec::new()),
                );
                let initial_page = initial
                    .prepare_page(
                        &initial_request,
                        &initial_response,
                        initial_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(
                    &mut initial,
                    writer,
                    &initial_page,
                    at(30, 4, 0),
                )
                .unwrap();
                activate_remote_delta_bootstrap(&mut initial, writer, at(30, 4, 0))
                    .unwrap()
                    .unwrap();
                drop(initial);

                for sequence in 1..=40_u64 {
                    let request = request(
                        &binding,
                        Some(DeltaCursor {
                            generation: nonzero64(9),
                            sequence: sequence - 1,
                        }),
                        range.clone(),
                    );
                    let response = response(
                        &binding,
                        range.clone(),
                        one_change_page(9, sequence, false),
                        payload_for(
                            range.clone(),
                            vec![bucket_change(&binding, sequence, at(30, 1, 0), sequence)],
                            Vec::new(),
                        ),
                    );
                    let mut session = ingest.try_begin().unwrap();
                    let page = session
                        .prepare_page(&request, &response, response.observed_at)
                        .unwrap();
                    let report = apply_and_commit_remote_delta_page(
                        &mut session,
                        writer,
                        &page,
                        at(30, 4, 1),
                    )
                    .unwrap();
                    assert_eq!(report.cleanup, RemoteGenerationCleanup::NotRequired);
                    assert_eq!(session.status().deferred_cleanup_count, 0);
                }

                let active = history
                    .active_remote_history_ref(&binding.source.node_id, binding.redaction_profile)
                    .unwrap()
                    .unwrap();
                assert_eq!(loaded_bucket_totals(history, &binding), vec![40]);
                let db = history.sqlite_database();
                let generation_namespace = db
                    .namespace(&history.source_remote_history_generation_directory(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        active.generation(),
                    ))
                    .unwrap();
                db.read(|connection| {
                    let metadata =
                        database::states::<serde_json::Value>(connection, &generation_namespace)?;
                    assert_eq!(
                        metadata
                            .iter()
                            .filter(|(key, _)| key.ends_with("/generation.json"))
                            .count(),
                        1
                    );
                    Ok(())
                })
                .unwrap();
            },
        );
    }

    #[test]
    fn has_more_continuation_restores_its_exact_range_after_reopen() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        let range = export_range(at(30, 1, 0), 60);
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let mut initial = ingest.try_begin().unwrap();
                initial.start_bootstrap(writer).unwrap();
                assert_eq!(
                    initial.next_request_position().unwrap(),
                    RemoteDeltaNextRequestPosition {
                        delta_cursor: None,
                        exact_range: None,
                        known_live_revision: None,
                    }
                );
                drop(initial);

                let first_request = request(&binding, None, range.clone());
                let (mut first_page, changes) = tombstone_page(9, 1, at(29, 0, 0));
                first_page.has_more = true;
                let first_response = response(
                    &binding,
                    range.clone(),
                    first_page,
                    payload_for(range.clone(), changes, Vec::new()),
                );
                let mut first = ingest.try_begin().unwrap();
                let prepared = first
                    .prepare_page(&first_request, &first_response, first_response.observed_at)
                    .unwrap();
                assert_eq!(
                    first.next_request_position().unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                apply_and_commit_remote_delta_page(&mut first, writer, &prepared, at(30, 4, 1))
                    .unwrap();
                drop(first);

                let mut resumed = ingest.try_begin().unwrap();
                let position = resumed.next_request_position().unwrap();
                assert_eq!(
                    position,
                    RemoteDeltaNextRequestPosition {
                        delta_cursor: Some(DeltaCursor {
                            generation: nonzero64(9),
                            sequence: 1,
                        }),
                        exact_range: Some(range.clone()),
                        known_live_revision: None,
                    }
                );
                let moved_range = export_range(at(30, 2, 0), 60);
                let moved_request = request(&binding, position.delta_cursor, moved_range.clone());
                let moved_response = response(
                    &binding,
                    moved_range.clone(),
                    empty_page(9, 1),
                    payload_for(moved_range, Vec::new(), Vec::new()),
                );
                let error = resumed
                    .prepare_page(&moved_request, &moved_response, moved_response.observed_at)
                    .unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(error.to_string().contains("exact export range"));

                let final_request = request(&binding, position.delta_cursor, range.clone());
                let final_response = response(
                    &binding,
                    range.clone(),
                    empty_page(9, 1),
                    payload_for(range.clone(), Vec::new(), Vec::new()),
                );
                let final_page = resumed
                    .prepare_page(&final_request, &final_response, final_response.observed_at)
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut resumed, writer, &final_page, at(30, 4, 2))
                    .unwrap();
                assert!(resumed.bootstrap_activation_required().unwrap().is_some());
                let expired_generation = resumed.status().bootstrap_generation.unwrap();
                let expired_directory = history.source_remote_history_generation_directory(
                    &binding.source.node_id,
                    binding.redaction_profile,
                    &source_history_generation(&expired_generation).unwrap(),
                );
                let db = history.sqlite_database();
                let generation_key = db
                    .namespace(&expired_directory.join("generation.json"))
                    .unwrap();
                assert!(
                    db.read(|connection| database::state::<serde_json::Value>(
                        connection,
                        &generation_key
                    ))
                    .unwrap()
                    .is_some()
                );
                let replacement = resumed
                    .restart_bootstrap_after_cursor_expiry(writer)
                    .unwrap();
                assert_ne!(replacement, expired_generation);
                assert!(
                    db.read(|connection| database::state::<serde_json::Value>(
                        connection,
                        &generation_key
                    ))
                    .unwrap()
                    .is_none()
                );
                assert_eq!(resumed.status().deferred_cleanup_count, 0);
                assert_eq!(
                    resumed.next_request_position().unwrap(),
                    RemoteDeltaNextRequestPosition {
                        delta_cursor: None,
                        exact_range: None,
                        known_live_revision: None,
                    }
                );
                assert!(resumed.bootstrap_activation_required().unwrap().is_none());
            },
        );
    }

    #[test]
    fn uncommitted_prepared_page_is_discarded_after_restart() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let ingest = store(root.path(), binding.clone());
                let mut session = ingest.try_begin().unwrap();
                let generation = session.start_bootstrap(writer).unwrap();
                let range = export_range(at(30, 1, 0), 60);
                let req = request(&binding, None, range.clone());
                let rsp = response(
                    &binding,
                    range.clone(),
                    one_change_page(9, 1, false),
                    payload_for(
                        range,
                        vec![bucket_change(&binding, 1, at(30, 1, 0), 10)],
                        Vec::new(),
                    ),
                );
                session.prepare_page(&req, &rsp, rsp.observed_at).unwrap();
                drop(session);
                let recovered = ingest.try_begin().unwrap();
                assert!(recovered.pending_page().unwrap().is_none());
                assert_eq!(recovered.status().bootstrap_generation, Some(generation));
                assert_eq!(
                    recovered.next_request_position().unwrap().delta_cursor,
                    None
                );
                assert!(!recovered.status().activation_required);
                assert!(loaded_bucket_totals(history, &binding).is_empty());
            },
        );
    }

    #[test]
    fn remote_digest_retention_horizon_is_preserved() {
        let source = source(1);
        let range_start = at(1, 0, 0);
        let range_end = at(1, 1, 0);
        let retention_through = at(30, 0, 0);
        let digest = RemoteSessionDigest {
            thread_id: "thread-retention".parse().unwrap(),
            range_start,
            range_end,
            covered_through: range_end,
            fingerprint: RemoteSessionDigestFingerprint::from_str(&format!(
                "session-digest-sha256-v1-{}",
                "a".repeat(64)
            ))
            .unwrap(),
            project_breakdown_fingerprint: RemoteSessionDigestFingerprint::from_str(&format!(
                "session-digest-sha256-v1-{}",
                "b".repeat(64)
            ))
            .unwrap(),
            event_count: 0,
            exact_event_identity: true,
            coverage_complete: true,
            observed_project_keys: Vec::new(),
            metrics: RemoteSessionUsageMetrics {
                token_usage: RemoteTokenUsage::default(),
                estimated_cost_units: RemoteU128::new(0),
                api_long_context_extra_cost_units: Some(RemoteU128::new(0)),
                api_equivalent_cost: RemoteApiCostAmount::default(),
                call_count: 0,
                metric_revision: nonzero32(HISTORY_METRIC_REVISION),
                estimator_revision: nonzero32(1),
                project_breakdown_revision: nonzero32(2),
                api_pricing_catalog_revision: nonzero32(6),
                partial_reasons: Vec::new(),
            },
        };
        let upsert = RemoteSessionDigestChange {
            sequence: nonzero64(1),
            thread_id: digest.thread_id.clone(),
            range_start,
            range_end,
            changed_at: range_end,
            retention_through,
            revision: nonzero64(7),
            mutation: RemoteSessionDigestMutation::Upsert(Box::new(digest)),
        };
        let tombstone = RemoteSessionDigestChange {
            sequence: nonzero64(2),
            thread_id: "thread-tombstone".parse().unwrap(),
            range_start,
            range_end,
            changed_at: range_end,
            retention_through,
            revision: nonzero64(8),
            mutation: RemoteSessionDigestMutation::Tombstone,
        };
        let records = history_records_from_payload(
            &source.node_id,
            RedactionProfile::Redacted,
            &payload_for(
                export_range(at(30, 1, 0), 60),
                Vec::new(),
                vec![upsert, tombstone],
            ),
        )
        .unwrap()
        .session_digest_records;

        assert_eq!(records.len(), 2);
        assert_eq!(records[0].retention_through(), retention_through);
        assert_eq!(records[1].retention_through(), retention_through);
        assert!(matches!(
            records[0].change(),
            SourceSessionDigestChange::Upsert(_)
        ));
        assert!(matches!(
            records[1].change(),
            SourceSessionDigestChange::Tombstone
        ));
    }

    #[test]
    fn durable_state_rejects_a_pending_page_detached_from_its_cursor() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        let range = export_range(at(30, 1, 0), 60);
        let request = request(&binding, None, range.clone());
        let response = response(
            &binding,
            range.clone(),
            empty_page(9, 0),
            payload_for(range, Vec::new(), Vec::new()),
        );
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |_history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let mut session = ingest.try_begin().unwrap();
                session.start_bootstrap(writer).unwrap();
                session
                    .prepare_page(&request, &response, response.observed_at)
                    .unwrap();

                let mut corrupted = session.state.clone();
                let pending = corrupted.pending.as_mut().unwrap();
                let RemoteExportRequestBody::Delta(delta) = &mut pending.request.request else {
                    unreachable!();
                };
                delta.delta_cursor = Some(DeltaCursor {
                    generation: nonzero64(9),
                    sequence: 99,
                });
                let RemoteExportResponseBody::Delta { page, .. } = &mut pending.response.result
                else {
                    unreachable!();
                };
                page.from_sequence = 99;
                page.through_sequence = 99;
                page.next_delta_cursor.sequence = 99;
                pending.id = pending_page_id(pending).unwrap();
                let error = corrupted.validate(&binding).unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData);
                assert!(error.to_string().contains("durable cursor"));
            },
        );
    }

    #[test]
    fn windows_ingest_lock_share_mode_excludes_delete() {
        const FILE_SHARE_READ_FOR_TEST: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE_FOR_TEST: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE_FOR_TEST: u32 = 0x0000_0004;

        let mode = remote_ingest_lock_share_mode();
        assert_eq!(
            mode & (FILE_SHARE_READ_FOR_TEST | FILE_SHARE_WRITE_FOR_TEST),
            FILE_SHARE_READ_FOR_TEST | FILE_SHARE_WRITE_FOR_TEST
        );
        assert_eq!(mode & FILE_SHARE_DELETE_FOR_TEST, 0);
    }

    #[test]
    fn bounded_sweep_removes_orphans_but_keeps_other_binding_roots() {
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let ingest = store(root.path(), binding.clone());
        let other_ingest = store(root.path(), binding_with(1, 1, 120));

        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();

                let protected = {
                    let mut other = other_ingest.try_begin().unwrap();
                    other.start_bootstrap(writer).unwrap()
                };
                let orphan = RemoteHistoryGenerationId::generate().unwrap();
                writer
                    .ensure_remote_history_generation(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        &source_history_generation(&orphan).unwrap(),
                        &source_history_binding(&binding).unwrap(),
                    )
                    .unwrap();

                let session = ingest.try_begin().unwrap();
                assert_eq!(
                    sweep_unreferenced_remote_history_generations(&session, writer).unwrap(),
                    RemoteHistoryGenerationSweepReport {
                        deleted: 1,
                        skipped: 1,
                        remaining: 0,
                    }
                );
                assert!(
                    !history
                        .source_remote_history_generation_directory(
                            &binding.source.node_id,
                            binding.redaction_profile,
                            &source_history_generation(&orphan).unwrap(),
                        )
                        .exists()
                );
                let db = history.sqlite_database();
                let namespace = db
                    .namespace(
                        &history
                            .source_remote_history_generation_directory(
                                &binding.source.node_id,
                                binding.redaction_profile,
                                &source_history_generation(&protected).unwrap(),
                            )
                            .join("generation.json"),
                    )
                    .unwrap();
                db.read(|connection| {
                    assert!(
                        database::state::<serde_json::Value>(connection, &namespace)?.is_some()
                    );
                    Ok(())
                })
                .unwrap();
            },
        );
    }

    #[test]
    fn binding_namespace_cap_allows_recovery_but_rejects_new_bindings() {
        let root = tempdir().unwrap();
        let ingest = store(root.path(), binding_with(1, 1, 60));
        drop(ingest.try_begin().unwrap());
        let db = ingest.history_store.sqlite_database();
        db.write(|connection| {
            for window in 61..(60 + MAX_BINDING_NAMESPACES_PER_SOURCE as u32) {
                let binding = binding_with(1, 1, window);
                let key = format!(
                    "{}{}/state",
                    ingest.sqlite_source_prefix(),
                    binding_namespace_component(&binding)?
                );
                database::set_state(
                    connection,
                    &key,
                    &StoredRemoteDeltaIngestState::new(binding),
                )?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db.read(|connection| {
                Ok(database::states::<StoredRemoteDeltaIngestState>(
                    connection,
                    &ingest.sqlite_source_prefix(),
                )?
                .len())
            })
            .unwrap(),
            MAX_BINDING_NAMESPACES_PER_SOURCE,
        );
        drop(ingest.try_begin().unwrap());
        // The filled window range is 60..124; choose a genuinely new binding.
        let additional = store(
            root.path(),
            binding_with(1, 1, 60 + MAX_BINDING_NAMESPACES_PER_SOURCE as u32),
        );
        let error = additional.try_begin().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("namespace count"));
    }

    #[cfg(windows)]
    #[test]
    fn open_windows_ingest_lock_prevents_path_replacement() {
        let root = tempdir().unwrap();
        let ingest = store(root.path(), binding_with(1, 1, 60));
        ingest
            .history_store
            .prepare_private_directory(&ingest.source_namespace_directory())
            .unwrap();
        let lock_path = ingest.lock_path();
        let displaced_path = ingest
            .source_namespace_directory()
            .join("displaced-ingest.lock");
        let opened = open_private_lock(&lock_path).unwrap();

        assert!(fs::rename(&lock_path, &displaced_path).is_err());
        validate_private_file(&lock_path, &opened, "remote ingest lock").unwrap();

        drop(opened);
        fs::rename(lock_path, displaced_path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ingest_lock_rejects_a_path_replaced_before_post_lock_validation() {
        let root = tempdir().unwrap();
        let ingest = store(root.path(), binding_with(1, 1, 60));
        ingest
            .history_store
            .prepare_private_directory(&ingest.source_namespace_directory())
            .unwrap();
        let lock_path = ingest.lock_path();
        let displaced = open_private_lock(&lock_path).unwrap();
        let inherited = displaced.try_clone().unwrap();
        let displaced_path = ingest
            .source_namespace_directory()
            .join("displaced-ingest.lock");

        fs::rename(&lock_path, &displaced_path).unwrap();
        drop(open_private_lock(&lock_path).unwrap());

        let error = try_lock_private_lock(&lock_path, displaced).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("changed while open"));

        let released = open_private_lock(&displaced_path).unwrap();
        let acquired = released.try_lock();
        drop(inherited);
        acquired.expect("post-lock validation must release the inherited lock on error");
        drop(FileLock::from_locked(released));
        fs::remove_file(displaced_path).unwrap();
        ingest.try_begin().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn ingest_coordination_lock_is_private_and_data_files_are_absent() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempdir().unwrap();
        let ingest = store(root.path(), binding_with(1, 1, 60));
        drop(ingest.try_begin().unwrap());
        assert_eq!(
            fs::metadata(ingest.source_namespace_directory())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(ingest.lock_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!ingest.namespace_directory().exists());
    }

    #[test]
    fn sqlite_quota_pages_incremental_replay_and_generation_gc_keep_active_stream() {
        quota_sync_bootstrap_and_tombstones();
    }

    fn quota_sync_bootstrap_and_tombstones() {
        use crate::domain::Provenance;
        use crate::history::QuotaPoint;
        use crate::remote_quota::{RemoteQuotaChange, RemoteQuotaDay, RemoteQuotaPoint};
        let root = tempdir().unwrap();
        let binding = binding_with(1, 1, 60);
        let history = SourceHistoryStore::new(root.path().to_owned(), PROFILE.parse().unwrap());
        let ingest = RemoteDeltaIngestStateStore::new(history, binding.clone()).unwrap();
        let range = export_range(at(30, 3, 0), 60);
        let make_change = |sequence, observed_at: UtcTimestamp, remaining| RemoteQuotaChange {
            sequence: nonzero64(sequence),
            quota: RemoteQuotaDay {
                day: observed_at.utc_date(),
                points: vec![
                    RemoteQuotaPoint::from_local(&QuotaPoint {
                        observed_at,
                        limit_id: "codex".into(),
                        duration_mins: 300,
                        resets_at: at(30, 4, 30),
                        used_percent: 100.0 - remaining,
                        remaining_percent: remaining,
                        provenance: Provenance::ServerSnapshot,
                    })
                    .unwrap(),
                ],
            },
        };
        let make_response = |change: RemoteQuotaChange, more| {
            let (mut page, _) = tombstone_page(9, change.sequence.get(), at(30, 3, 0));
            page.has_more = more;
            let mut payload = payload_for(range.clone(), Vec::new(), Vec::new());
            payload.quota_changes = vec![change];
            payload.stats.journal_records_scanned = 1;
            payload.stats.quota_changes_emitted = 1;
            response(&binding, range.clone(), page, payload)
        };
        with_history_writer(
            root.path(),
            PROFILE,
            binding.redaction_profile,
            |history, writer| {
                writer
                    .save_source_metadata(
                        &SourceMetadata::new(
                            binding.source.node_id.clone(),
                            SourceKind::Ssh,
                            "remote",
                        )
                        .unwrap(),
                    )
                    .unwrap();
                let read = || {
                    history
                        .load_remote_quota_since_with_budget(
                            &binding.source.node_id,
                            binding.redaction_profile,
                            at(29, 0, 0),
                            &mut crate::source_history::SourceHistoryReadBudget::for_query(),
                        )
                        .unwrap()
                };
                let mut session = ingest.try_begin().unwrap();
                session.start_bootstrap(writer).unwrap();
                for (sequence, observed, more) in
                    [(1, at(29, 23, 50), true), (2, at(30, 3, 55), false)]
                {
                    let cursor = (sequence > 1).then_some(DeltaCursor {
                        generation: nonzero64(9),
                        sequence: sequence - 1,
                    });
                    let request = request(&binding, cursor, range.clone());
                    let response = make_response(make_change(sequence, observed, 95.0), more);
                    let page = session
                        .prepare_page(&request, &response, response.observed_at)
                        .unwrap();
                    apply_and_commit_remote_delta_page(&mut session, writer, &page, at(30, 4, 2))
                        .unwrap();
                    assert!(read().is_empty()); // Staging quota is invisible until all pages commit.
                }
                activate_remote_delta_bootstrap(&mut session, writer, at(30, 4, 2))
                    .unwrap()
                    .unwrap();
                assert_eq!(read().len(), 2);
                assert!(
                    history
                        .load_account_since(at(29, 0, 0))
                        .unwrap()
                        .quota_points
                        .is_empty()
                );
                let incremental_request = request(
                    &binding,
                    Some(DeltaCursor {
                        generation: nonzero64(9),
                        sequence: 2,
                    }),
                    range.clone(),
                );
                let incremental_response =
                    make_response(make_change(3, at(30, 3, 56), 94.8), false);
                let prepared = session
                    .prepare_page(
                        &incremental_request,
                        &incremental_response,
                        incremental_response.observed_at,
                    )
                    .unwrap();
                drop(session); // Uncommitted preparation cannot change SQL data or cursor.
                assert_eq!(read()[1].remaining_percent, 95.0);
                let mut recovered = ingest.try_begin().unwrap();
                assert!(recovered.pending_page().unwrap().is_none());
                assert_eq!(recovered.status().active_cursor.unwrap().sequence, 2);
                let prepared_again = recovered
                    .prepare_page(
                        &incremental_request,
                        &incremental_response,
                        incremental_response.observed_at,
                    )
                    .unwrap();
                assert_eq!(prepared.id, prepared_again.id);
                let commit = apply_and_commit_remote_delta_page(
                    &mut recovered,
                    writer,
                    &prepared_again,
                    at(30, 4, 4),
                )
                .unwrap();
                assert_eq!(commit.cleanup, RemoteGenerationCleanup::NotRequired);
                assert_eq!(read()[1].remaining_percent, 94.8);
                assert_eq!(read().len(), 2);
                let deletion = RemoteQuotaChange {
                    sequence: nonzero64(4),
                    quota: RemoteQuotaDay {
                        day: at(29, 0, 0).utc_date(),
                        points: Vec::new(),
                    },
                };
                let deletion_response = make_response(deletion, false);
                let deletion_request = request(
                    &binding,
                    Some(DeltaCursor {
                        generation: nonzero64(9),
                        sequence: 3,
                    }),
                    range.clone(),
                );
                let page = recovered
                    .prepare_page(
                        &deletion_request,
                        &deletion_response,
                        deletion_response.observed_at,
                    )
                    .unwrap();
                apply_and_commit_remote_delta_page(&mut recovered, writer, &page, at(30, 4, 5))
                    .unwrap();
                assert_eq!(read().len(), 1);
                assert!(loaded_bucket_totals(history, &binding).is_empty());
                let orphan: SourceHistoryRemoteGenerationId =
                    "ingest-gen-ffffffffffffffffffffffffffffffff"
                        .parse()
                        .unwrap();
                let history_binding = source_history_binding(&binding).unwrap();
                writer
                    .ensure_remote_history_generation(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        &orphan,
                        &history_binding,
                    )
                    .unwrap();
                writer
                    .apply_remote_history_generation_page(
                        &binding.source.node_id,
                        binding.redaction_profile,
                        &orphan,
                        &history_binding,
                        &[],
                        &[],
                        &[make_change(1, at(30, 3, 50), 80.0)],
                    )
                    .unwrap();
                let db = history.sqlite_database();
                let quota_namespace = db
                    .namespace(
                        &history
                            .source_remote_history_generation_directory(
                                &binding.source.node_id,
                                binding.redaction_profile,
                                &orphan,
                            )
                            .join("quota.json"),
                    )
                    .unwrap();
                assert!(
                    db.read(|connection| database::state::<serde_json::Value>(
                        connection,
                        &quota_namespace
                    ))
                    .unwrap()
                    .is_some()
                );
                let swept =
                    sweep_unreferenced_remote_history_generations(&recovered, writer).unwrap();
                assert_eq!(swept.deleted, 1);
                assert!(swept.skipped >= 1);
                db.read(|connection| {
                    assert!(
                        database::state::<serde_json::Value>(connection, &quota_namespace)?
                            .is_none()
                    );
                    assert!(
                        database::records::<serde_json::Value>(
                            connection,
                            &quota_namespace,
                            i64::MIN,
                            &mut crate::source_history::SourceHistoryReadBudget::for_query()
                        )?
                        .is_empty()
                    );
                    Ok(())
                })
                .unwrap();
                assert_eq!(read().len(), 1);
            },
        );
    }
    #[test]
    fn quota_protocol_upgrade_preserves_legacy_binding_encoding_and_separates_new_cursors() {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct LegacyBinding<'a> {
            profile_id: &'a HistoryProfileId,
            source: &'a SourceGeneration,
            redaction_profile: RedactionProfile,
            revisions: &'a ProtocolRevisions,
            range_policy: &'a RemoteDeltaRangePolicy,
        }
        let current = binding_with(1, 1, 60);
        let old = LegacyBinding {
            profile_id: &current.profile_id,
            source: &current.source,
            redaction_profile: current.redaction_profile,
            revisions: &current.revisions,
            range_policy: &current.range_policy,
        };
        let bytes = serde_json::to_vec(&old).unwrap();
        let legacy: RemoteDeltaIngestBinding = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(legacy.protocol_version, 4);
        assert_eq!(serde_json::to_vec(&legacy).unwrap(), bytes);
        assert_ne!(serde_json::to_vec(&current).unwrap(), bytes);
        assert_eq!(current.protocol_version, REMOTE_PROTOCOL_VERSION);
    }
}
