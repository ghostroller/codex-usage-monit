use std::collections::BTreeSet;
use std::io;
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use super::{
    HistoryProfileId, RedactionProfile, SourceHistoryReader, SourceHistoryStore,
    SourceHistoryWriter, SourceKind, SourceMetadata, encode_pretty_bounded, invalid_data,
};
use crate::remote_protocol::{
    ProtocolRevisions, RemoteLiveSnapshot, RemoteLiveState, RemoteProjectDescriptor,
    SourceGeneration,
};
use crate::source_identity::NodeId;
use crate::time::UtcTimestamp;

const REMOTE_LIVE_FORMAT_VERSION: u32 = 2;
const REMOTE_LIVE_FILE: &str = "remote-live.json";
const REMOTE_LIVE_MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_QUALITY_REASONS: usize = 128;
const MAX_QUALITY_REASON_BYTES: usize = 128;

/// During a profile switch the ingest writer owns the target namespace,
/// while readers and direct publishers still follow the old source metadata
/// until the new history generation is activated and its policy is published.
#[derive(Clone, Copy)]
pub(crate) enum RemoteLiveScope {
    Published,
    Ingest,
}

impl RemoteLiveScope {
    fn permits(self, metadata: &SourceMetadata, profile: RedactionProfile) -> bool {
        metadata.kind() == SourceKind::Ssh
            && (matches!(self, Self::Ingest) || metadata.aggregate_redaction_profile() == profile)
    }
}

/// One center-owned, source-bound live replacement suitable for cross-process
/// readers. The SSH source metadata is returned alongside the wire snapshot so
/// presentation can preserve a stable origin label without persisting remote
/// paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceRemoteLiveSnapshot {
    pub source: SourceMetadata,
    pub source_generation: SourceGeneration,
    pub revisions: ProtocolRevisions,
    pub redaction_profile: RedactionProfile,
    pub journal_generation: Option<NonZeroU64>,
    pub live_revision: NonZeroU64,
    pub snapshot: RemoteLiveSnapshot,
    pub project_descriptors: Vec<RemoteProjectDescriptor>,
    pub remote_observed_at: UtcTimestamp,
    pub received_at: UtcTimestamp,
    pub range_complete: bool,
    pub partial_reasons: Vec<String>,
    pub warning_codes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredRemoteLiveSnapshot {
    format_version: u32,
    profile_id: HistoryProfileId,
    source_generation: SourceGeneration,
    revisions: ProtocolRevisions,
    redaction_profile: RedactionProfile,
    /// Binding of the cached live revision to the export journal.
    /// Current SQL publications always require this binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    journal_generation: Option<NonZeroU64>,
    live_revision: NonZeroU64,
    snapshot: RemoteLiveSnapshot,
    project_descriptors: Vec<RemoteProjectDescriptor>,
    remote_observed_at: UtcTimestamp,
    received_at: UtcTimestamp,
    range_complete: bool,
    partial_reasons: Vec<String>,
    warning_codes: Vec<String>,
}

impl StoredRemoteLiveSnapshot {
    fn validate(
        &self,
        profile_id: &HistoryProfileId,
        source_id: &NodeId,
        redaction_profile: RedactionProfile,
    ) -> io::Result<()> {
        if self.format_version != REMOTE_LIVE_FORMAT_VERSION
            || self.journal_generation.is_none()
            || &self.profile_id != profile_id
            || &self.source_generation.node_id != source_id
            || self.redaction_profile != redaction_profile
        {
            return Err(invalid_data(
                "remote live state does not match its source/profile namespace",
            ));
        }
        if self.snapshot.captured_at > self.remote_observed_at {
            return Err(invalid_data("remote live state timestamps are invalid"));
        }
        self.snapshot
            .validate_for_storage(redaction_profile)
            .map_err(|error| invalid_data(format!("remote live snapshot is invalid: {error}")))?;
        validate_descriptors(&self.snapshot, &self.project_descriptors)?;
        validate_quality_reasons(&self.partial_reasons, "partial reason")?;
        validate_quality_reasons(&self.warning_codes, "warning code")?;
        if self.range_complete
            && (!self.partial_reasons.is_empty() || !self.warning_codes.is_empty())
        {
            return Err(invalid_data(
                "complete remote live coverage cannot contain partial reasons",
            ));
        }
        Ok(())
    }

    fn into_public(self, source: SourceMetadata) -> SourceRemoteLiveSnapshot {
        SourceRemoteLiveSnapshot {
            source,
            source_generation: self.source_generation,
            revisions: self.revisions,
            redaction_profile: self.redaction_profile,
            journal_generation: self.journal_generation,
            live_revision: self.live_revision,
            snapshot: self.snapshot,
            project_descriptors: self.project_descriptors,
            remote_observed_at: self.remote_observed_at,
            received_at: self.received_at,
            range_complete: self.range_complete,
            partial_reasons: self.partial_reasons,
            warning_codes: self.warning_codes,
        }
    }
}

impl SourceHistoryWriter<'_, '_, '_> {
    /// Publishes a validated page's live state before its ingest cursor is
    /// acknowledged. Replaying the same WAL page is idempotent; a revision-only
    /// page without the exact cached baseline fails closed.
    #[allow(clippy::too_many_arguments)]
    pub fn record_remote_live_state(
        &self,
        source_generation: &SourceGeneration,
        revisions: &ProtocolRevisions,
        redaction_profile: RedactionProfile,
        journal_generation: NonZeroU64,
        allow_journal_replacement: bool,
        live: &RemoteLiveState,
        project_descriptors: &[RemoteProjectDescriptor],
        remote_observed_at: UtcTimestamp,
        received_at: UtcTimestamp,
        range_complete: bool,
        partial_reasons: &[String],
        warning_codes: &[String],
    ) -> io::Result<()> {
        self.validate_redaction(redaction_profile)?;
        self.transaction_fenced(|store, connection| {
            store.record_remote_live_state_on(
                connection,
                source_generation,
                revisions,
                redaction_profile,
                RemoteLiveScope::Published,
                journal_generation,
                allow_journal_replacement,
                live,
                project_descriptors,
                remote_observed_at,
                received_at,
                range_complete,
                partial_reasons,
                warning_codes,
            )
        })
    }
}

impl SourceHistoryStore {
    pub fn remote_live_revision_for_binding(
        &self,
        source_generation: &SourceGeneration,
        revisions: &ProtocolRevisions,
        redaction_profile: RedactionProfile,
        journal_generation: Option<NonZeroU64>,
    ) -> io::Result<Option<NonZeroU64>> {
        self.remote_live_revision_in_scope(
            source_generation,
            revisions,
            redaction_profile,
            journal_generation,
            RemoteLiveScope::Published,
        )
    }

    pub(crate) fn remote_live_revision_in_scope(
        &self,
        source_generation: &SourceGeneration,
        revisions: &ProtocolRevisions,
        redaction_profile: RedactionProfile,
        journal_generation: Option<NonZeroU64>,
        scope: RemoteLiveScope,
    ) -> io::Result<Option<NonZeroU64>> {
        self.read_snapshot(|reader| {
            let metadata =
                self.sqlite_source_metadata(reader.connection, &source_generation.node_id, None)?;
            if !scope.permits(&metadata, redaction_profile) || journal_generation.is_none() {
                return Ok(None);
            }
            Ok(self
                .stored_remote_live_on(
                    reader.connection,
                    &source_generation.node_id,
                    redaction_profile,
                )?
                .filter(|state| {
                    state.source_generation == *source_generation
                        && state.revisions == *revisions
                        && state.journal_generation == journal_generation
                })
                .map(|state| state.live_revision))
        })
    }

    pub(crate) fn remote_ingest_live_journal(
        &self,
        source: &NodeId,
        profile: RedactionProfile,
    ) -> io::Result<Option<NonZeroU64>> {
        self.read_snapshot(|reader| {
            let metadata = self.sqlite_source_metadata(reader.connection, source, None)?;
            if !RemoteLiveScope::Ingest.permits(&metadata, profile) {
                return Ok(None);
            }
            Ok(self
                .stored_remote_live_on(reader.connection, source, profile)?
                .and_then(|live| live.journal_generation))
        })
    }

    pub fn load_remote_live_state(
        &self,
        source_id: &NodeId,
    ) -> io::Result<Option<SourceRemoteLiveSnapshot>> {
        self.read_snapshot(|reader| {
            let metadata = self.sqlite_source_metadata(reader.connection, source_id, None)?;
            self.remote_live_state_on(reader.connection, metadata)
        })
    }

    fn remote_live_state_on(
        &self,
        connection: &rusqlite::Connection,
        metadata: SourceMetadata,
    ) -> io::Result<Option<SourceRemoteLiveSnapshot>> {
        if metadata.kind() != SourceKind::Ssh {
            return Ok(None);
        }
        let stored = self.stored_remote_live_on(
            connection,
            metadata.source_id(),
            metadata.aggregate_redaction_profile(),
        )?;
        Ok(stored.map(|state| state.into_public(metadata)))
    }

    fn stored_remote_live_on(
        &self,
        connection: &rusqlite::Connection,
        source_id: &NodeId,
        profile: RedactionProfile,
    ) -> io::Result<Option<StoredRemoteLiveSnapshot>> {
        let path = self.remote_live_path(source_id, profile);
        let key = self.sqlite_database().namespace(&path)?;
        let Some(stored): Option<StoredRemoteLiveSnapshot> =
            super::database::state(connection, &key)?
        else {
            return Ok(None);
        };
        stored.validate(&self.profile_id, source_id, profile)?;
        Ok(Some(stored))
    }

    /// Only open namespaces permitted by the caller's current privacy policy.
    pub fn load_included_remote_live_states(
        &self,
        query: RedactionProfile,
    ) -> io::Result<Vec<SourceRemoteLiveSnapshot>> {
        self.sqlite_database()
            .read_if_exists(|connection| {
                let reader = SourceHistoryReader {
                    store: self,
                    connection,
                };
                let mut states = Vec::new();
                for metadata in reader.list_source_metadata()? {
                    if metadata.included_remote_for(query)
                        && let Some(state) = self.remote_live_state_on(connection, metadata)?
                    {
                        states.push(state);
                    }
                }
                Ok(states)
            })
            .map(Option::unwrap_or_default)
    }

    pub(super) fn remote_live_path(
        &self,
        source_id: &NodeId,
        profile: RedactionProfile,
    ) -> std::path::PathBuf {
        self.source_directory(source_id)
            .join(profile.directory_name())
            .join(REMOTE_LIVE_FILE)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_remote_live_state_on(
        &self,
        connection: &rusqlite::Connection,
        source_generation: &SourceGeneration,
        revisions: &ProtocolRevisions,
        redaction_profile: RedactionProfile,
        scope: RemoteLiveScope,
        journal_generation: NonZeroU64,
        allow_journal_replacement: bool,
        live: &RemoteLiveState,
        project_descriptors: &[RemoteProjectDescriptor],
        remote_observed_at: UtcTimestamp,
        received_at: UtcTimestamp,
        range_complete: bool,
        partial_reasons: &[String],
        warning_codes: &[String],
    ) -> io::Result<()> {
        let source_id = &source_generation.node_id;
        let merge =
            |existing: Option<StoredRemoteLiveSnapshot>| -> io::Result<StoredRemoteLiveSnapshot> {
                if let Some(existing) = existing.as_ref() {
                    existing.validate(&self.profile_id, source_id, redaction_profile)?;
                    if existing.journal_generation.is_some()
                        && existing.journal_generation != Some(journal_generation)
                        && !allow_journal_replacement
                    {
                        return Err(invalid_data(
                            "remote live journal changed outside a cursorless bootstrap",
                        ));
                    }
                    if (existing.source_generation != *source_generation
                        || existing.revisions != *revisions
                        || existing.journal_generation != Some(journal_generation))
                        && live.snapshot.is_none()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "revision-only remote live publication has no matching binding",
                        ));
                    }
                }

                let existing = existing.as_ref().filter(|existing| {
                    existing.source_generation == *source_generation
                        && existing.revisions == *revisions
                        && existing.journal_generation == Some(journal_generation)
                });
                let (snapshot, descriptors) = match (&live.snapshot, existing) {
                    (Some(snapshot), Some(existing))
                        if live.live_revision == existing.live_revision =>
                    {
                        if snapshot != &existing.snapshot
                            || project_descriptors != existing.project_descriptors.as_slice()
                        {
                            return Err(invalid_data(
                                "remote live revision was reused with different content",
                            ));
                        }
                        (snapshot.clone(), project_descriptors.to_vec())
                    }
                    (Some(snapshot), existing) => {
                        if existing
                            .is_some_and(|existing| live.live_revision < existing.live_revision)
                        {
                            return Err(invalid_data("remote live revision regressed"));
                        }
                        (snapshot.clone(), project_descriptors.to_vec())
                    }
                    (None, Some(existing)) if live.live_revision == existing.live_revision => {
                        if !project_descriptors.is_empty() {
                            return Err(invalid_data(
                                "revision-only remote live page contains descriptors",
                            ));
                        }
                        (
                            existing.snapshot.clone(),
                            existing.project_descriptors.clone(),
                        )
                    }
                    (None, _) => {
                        return Err(invalid_data(
                            "revision-only remote live page has no exact cached baseline",
                        ));
                    }
                };
                let stored = StoredRemoteLiveSnapshot {
                    format_version: REMOTE_LIVE_FORMAT_VERSION,
                    profile_id: self.profile_id.clone(),
                    source_generation: source_generation.clone(),
                    revisions: revisions.clone(),
                    redaction_profile,
                    journal_generation: Some(journal_generation),
                    live_revision: live.live_revision,
                    snapshot,
                    project_descriptors: descriptors,
                    remote_observed_at,
                    received_at,
                    range_complete,
                    partial_reasons: partial_reasons.to_vec(),
                    warning_codes: warning_codes.to_vec(),
                };
                stored.validate(&self.profile_id, source_id, redaction_profile)?;
                Ok(stored)
            };
        let path = self.remote_live_path(source_id, redaction_profile);
        let database = self.sqlite_database();

        let metadata = self.sqlite_source_metadata(connection, source_id, None)?;
        if !scope.permits(&metadata, redaction_profile) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "remote live publication raced a source profile change",
            ));
        }
        let key = database.namespace(&path)?;
        let existing: Option<StoredRemoteLiveSnapshot> = super::database::state(connection, &key)?;
        let stored = merge(existing.clone())?;
        encode_pretty_bounded(&stored, REMOTE_LIVE_MAX_BYTES)?;
        if existing.as_ref() != Some(&stored) {
            super::database::set_state(connection, &key, &stored)?;
            self.advance_remote_history_projection_revision(
                connection,
                source_id,
                redaction_profile,
            )?;
        }
        Ok(())
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn record_remote_live_state_unfenced(
        &self,
        source_generation: &SourceGeneration,
        revisions: &ProtocolRevisions,
        redaction_profile: RedactionProfile,
        journal_generation: NonZeroU64,
        allow_journal_replacement: bool,
        live: &RemoteLiveState,
        project_descriptors: &[RemoteProjectDescriptor],
        remote_observed_at: UtcTimestamp,
        received_at: UtcTimestamp,
        range_complete: bool,
        partial_reasons: &[String],
        warning_codes: &[String],
    ) -> io::Result<()> {
        self.sqlite_database().write(|connection| {
            self.record_remote_live_state_on(
                connection,
                source_generation,
                revisions,
                redaction_profile,
                RemoteLiveScope::Published,
                journal_generation,
                allow_journal_replacement,
                live,
                project_descriptors,
                remote_observed_at,
                received_at,
                range_complete,
                partial_reasons,
                warning_codes,
            )
        })
    }
}

fn validate_descriptors(
    snapshot: &RemoteLiveSnapshot,
    descriptors: &[RemoteProjectDescriptor],
) -> io::Result<()> {
    let mut described = BTreeSet::new();
    for descriptor in descriptors {
        descriptor
            .validate_for_storage()
            .map_err(|error| invalid_data(format!("remote live descriptor is invalid: {error}")))?;
        if !described.insert(descriptor.observed_project_key.as_str()) {
            return Err(invalid_data("remote live descriptors contain duplicates"));
        }
    }
    let referenced = snapshot
        .tasks
        .iter()
        .filter_map(|task| task.observed_project_key.as_ref())
        .map(|key| key.as_str())
        .collect::<BTreeSet<_>>();
    if described != referenced {
        return Err(invalid_data(
            "remote live descriptors do not exactly match snapshot references",
        ));
    }
    Ok(())
}

fn validate_quality_reasons(reasons: &[String], subject: &str) -> io::Result<()> {
    if reasons.len() > MAX_QUALITY_REASONS {
        return Err(invalid_data(format!(
            "remote live {subject} count is too large"
        )));
    }
    let mut previous = None;
    for reason in reasons {
        if reason.is_empty()
            || reason.len() > MAX_QUALITY_REASON_BYTES
            || !reason
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
            || previous.is_some_and(|previous: &str| previous >= reason.as_str())
        {
            return Err(invalid_data(format!("remote live {subject} is invalid")));
        }
        previous = Some(reason);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_history::database;
    use crate::time::Duration;
    use tempfile::tempdir;

    fn at(hour: u32, minute: u32) -> UtcTimestamp {
        UtcTimestamp::from_utc(2026, 8, 30, hour, minute, 0).unwrap()
    }

    fn source() -> SourceGeneration {
        SourceGeneration {
            node_id: "node-0123456789abcdef0123456789abcdef".parse().unwrap(),
            generation: NonZeroU64::new(1).unwrap(),
        }
    }

    fn full_live(revision: u64, captured_at: UtcTimestamp) -> RemoteLiveState {
        RemoteLiveState {
            live_revision: NonZeroU64::new(revision).unwrap(),
            snapshot: Some(RemoteLiveSnapshot {
                captured_at,
                tasks: Vec::new(),
                turns: Vec::new(),
            }),
        }
    }

    fn fixture() -> (tempfile::TempDir, SourceHistoryStore, SourceGeneration) {
        let directory = tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let source = source();
        let store = SourceHistoryStore::new(
            directory.path().to_path_buf(),
            "0123456789abcdef".parse().unwrap(),
        );
        store
            .save_source_metadata(
                &SourceMetadata::new(source.node_id.clone(), SourceKind::Ssh, "dev-server")
                    .unwrap(),
            )
            .unwrap();
        (directory, store, source)
    }

    #[test]
    fn redacted_live_queries_skip_unreadable_previews_and_keep_redacted_sources() {
        let (_directory, store, source) = fixture();
        let revisions = crate::remote_agent::current_revisions();
        store
            .record_remote_live_state_unfenced(
                &source,
                &revisions,
                RedactionProfile::Redacted,
                NonZeroU64::new(1).unwrap(),
                true,
                &full_live(1, at(12, 0)),
                &[],
                at(12, 0),
                at(12, 1),
                true,
                &[],
                &[],
            )
            .unwrap();
        let mut preview = source.clone();
        preview.node_id = "node-22222222222222222222222222222222".parse().unwrap();
        store
            .save_source_metadata(
                &SourceMetadata::new_with_redaction_profile(
                    preview.node_id.clone(),
                    SourceKind::Ssh,
                    "preview",
                    RedactionProfile::PreviewEnabled,
                )
                .unwrap(),
            )
            .unwrap();
        // Malformed data makes a read-then-filter implementation fail.
        let database = store.sqlite_database();
        let path = store.remote_live_path(&preview.node_id, RedactionProfile::PreviewEnabled);
        let key = database.namespace(&path).unwrap();
        database
            .write(|connection| database::set_state(connection, &key, &"invalid"))
            .unwrap();
        assert!(
            store
                .load_included_remote_live_states(RedactionProfile::PreviewEnabled)
                .is_err()
        );
        let states = store
            .load_included_remote_live_states(RedactionProfile::Redacted)
            .unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].source_generation, source);
        assert_eq!(
            store
                .remote_live_revision_for_binding(
                    &preview,
                    &revisions,
                    RedactionProfile::Redacted,
                    NonZeroU64::new(1),
                )
                .unwrap(),
            None
        );
    }

    #[test]
    fn journal_replacement_requires_bootstrap_and_preserves_same_journal_monotonicity() {
        let (_directory, store, source) = fixture();
        let revisions = crate::remote_agent::current_revisions();
        let publish = |journal, revision, bootstrap, snapshot: bool| {
            let mut live = full_live(revision, at(12, 0));
            if !snapshot {
                live.snapshot = None;
            }
            store.record_remote_live_state_unfenced(
                &source,
                &revisions,
                RedactionProfile::Redacted,
                NonZeroU64::new(journal).unwrap(),
                bootstrap,
                &live,
                &[],
                at(12, 0),
                at(12, 1),
                true,
                &[],
                &[],
            )
        };
        publish(10, 2, true, true).unwrap();
        assert!(
            publish(10, 1, true, true)
                .unwrap_err()
                .to_string()
                .contains("regressed")
        );
        assert!(publish(11, 1, false, true).is_err());
        assert!(publish(11, 1, true, false).is_err());
        assert_eq!(
            store
                .remote_live_revision_for_binding(
                    &source,
                    &revisions,
                    RedactionProfile::Redacted,
                    NonZeroU64::new(11)
                )
                .unwrap(),
            None
        );
        publish(11, 1, true, true).unwrap();
        publish(11, 1, true, true).unwrap(); // WAL replay after publication.
        publish(11, 1, false, false).unwrap();
        assert!(publish(10, 3, false, true).is_err());
        assert_eq!(
            store
                .load_remote_live_state(&source.node_id)
                .unwrap()
                .unwrap()
                .journal_generation,
            NonZeroU64::new(11)
        );
    }

    #[test]
    fn full_live_state_is_durable_and_revision_only_requires_the_exact_local_baseline() {
        let (_directory, store, source) = fixture();
        let revisions = crate::remote_agent::current_revisions();
        let captured_at = at(12, 0);
        store
            .record_remote_live_state_unfenced(
                &source,
                &revisions,
                RedactionProfile::Redacted,
                NonZeroU64::new(10).unwrap(),
                false,
                &full_live(1, captured_at),
                &[],
                captured_at,
                captured_at + Duration::seconds(1),
                true,
                &[],
                &[],
            )
            .unwrap();

        let loaded = store
            .load_remote_live_state(&source.node_id)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.live_revision, NonZeroU64::new(1).unwrap());
        assert_eq!(loaded.snapshot.captured_at, captured_at);
        assert!(loaded.range_complete);
        assert_eq!(
            store
                .remote_live_revision_for_binding(
                    &source,
                    &revisions,
                    RedactionProfile::Redacted,
                    NonZeroU64::new(10)
                )
                .unwrap(),
            Some(NonZeroU64::new(1).unwrap())
        );

        let revision_only = RemoteLiveState {
            live_revision: NonZeroU64::new(1).unwrap(),
            snapshot: None,
        };
        store
            .record_remote_live_state_unfenced(
                &source,
                &revisions,
                RedactionProfile::Redacted,
                NonZeroU64::new(10).unwrap(),
                false,
                &revision_only,
                &[],
                captured_at + Duration::minutes(1),
                captured_at + Duration::minutes(1),
                true,
                &[],
                &[],
            )
            .unwrap();
        assert_eq!(
            store
                .load_remote_live_state(&source.node_id)
                .unwrap()
                .unwrap()
                .snapshot
                .captured_at,
            captured_at,
            "revision-only pages preserve the exact cached replacement"
        );

        let database = store.sqlite_database();
        database
            .write(|connection| {
                let key = database.namespace(
                    &store.remote_live_path(&source.node_id, RedactionProfile::Redacted),
                )?;
                super::super::database::delete_state(connection, &key)
            })
            .unwrap();
        assert_eq!(
            store
                .remote_live_revision_for_binding(
                    &source,
                    &revisions,
                    RedactionProfile::Redacted,
                    NonZeroU64::new(10)
                )
                .unwrap(),
            None
        );
        let error = store
            .record_remote_live_state_unfenced(
                &source,
                &revisions,
                RedactionProfile::Redacted,
                NonZeroU64::new(10).unwrap(),
                false,
                &revision_only,
                &[],
                captured_at + Duration::minutes(2),
                captured_at + Duration::minutes(2),
                true,
                &[],
                &[],
            )
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        store
            .record_remote_live_state_unfenced(
                &source,
                &revisions,
                RedactionProfile::Redacted,
                NonZeroU64::new(10).unwrap(),
                false,
                &full_live(1, captured_at),
                &[],
                captured_at + Duration::minutes(3),
                captured_at + Duration::minutes(3),
                true,
                &[],
                &[],
            )
            .unwrap();
        assert!(
            store
                .load_remote_live_state(&source.node_id)
                .unwrap()
                .is_some()
        );
    }
}
