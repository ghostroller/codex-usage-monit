use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::*;
use crate::history::{
    HistoryObservation, half_hour_bucket_payload_eq, redacted_history_observation,
    weekly_local_point_payload_eq,
};
use crate::source_identity::SourceIdentity;
use crate::time::UtcTimestamp;

#[path = "sqlite_local.rs"]
mod sqlite_local;

const STATE_FILE: &str = "local-observation-state.json";
const COMMITTED_STATE_FILE: &str = "local-observation-committed.json";
const STATE_LOCK: &str = "local-observation.lock";
const MARKER_FILE: &str = "summary-backfill-attempt.json";
const STATE_VERSION: u32 = 1;
const MAX_STATE_BYTES: u64 = 16 * 1024;
const WEEKLY_LIVE_TAIL_LOOKBACK_MINUTES: i64 = 30;

#[cfg(test)]
thread_local! {
    static FAIL_AFTER_LOCAL_OBSERVATION_STAGE: std::cell::Cell<Option<&'static str>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
pub(crate) fn inject_local_observation_failure_after(stage: &'static str) {
    FAIL_AFTER_LOCAL_OBSERVATION_STAGE.with(|fail_after| fail_after.set(Some(stage)));
}

#[cfg(test)]
fn fail_after_local_observation_stage(stage: &'static str) -> io::Result<()> {
    FAIL_AFTER_LOCAL_OBSERVATION_STAGE.with(|fail_after| {
        if fail_after.get() == Some(stage) {
            fail_after.set(None);
            Err(io::Error::other(format!("injected failure after {stage}")))
        } else {
            Ok(())
        }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalObservationMode {
    Incremental,
    Reconcile {
        from: UtcTimestamp,
        to: UtcTimestamp,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalObservationWriteReport {
    pub revision: u64,
    pub account: SourceHistoryWriteReport,
    pub buckets: SourceHistoryWriteReport,
    pub weekly: SourceHistoryWriteReport,
    pub session_digests: SourceHistoryWriteReport,
    /// Number of validated records presented to each family writer. Shard
    /// reports below distinguish durable writes from semantic no-ops; these
    /// counts make recorder traces useful without exposing any payload.
    pub account_records: usize,
    pub bucket_records: usize,
    pub weekly_records: usize,
    pub session_digest_records: usize,
    pub bucket_tombstones: usize,
    pub weekly_tombstones: usize,
    pub session_digest_tombstones: usize,
    pub garbage_collection: LocalObservationGarbageCollectionReport,
}

impl LocalObservationWriteReport {}

/// One revision-consistent read of every local observation family used by a
/// history query. Readers use one SQL transaction and may observe the
/// previous complete batch while a new batch is being prepared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalObservationSnapshot {
    pub source: SourceMetadata,
    pub redaction_profile: RedactionProfile,
    pub buckets: Vec<LocalHalfHourBucket>,
    pub weekly_local_points: Vec<WeeklyLocalPoint>,
    pub session_digest_records: Vec<SourceSessionDigestRecord>,
}

/// Bounded, content-free outcome of the retention pass associated with a
/// successful local observation write.
///
/// `attempted == false` means the persistent schedule was not due (or the
/// in-process fast gate skipped checking it). A failed pass carries one
/// bounded warning while leaving the successful observation report intact.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalObservationGarbageCollectionReport {
    pub attempted: bool,
    pub duration_us: u64,
    pub shards_pruned: usize,
    pub pruning_deferred: bool,
    pub trusted_at: Option<UtcTimestamp>,
    pub warning: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct V2SummaryBackfillAttempt {
    pub completed_at: UtcTimestamp,
    pub complete: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LocalRevisionState {
    format_version: u32,
    profile_id: HistoryProfileId,
    source_id: NodeId,
    source_generation: u64,
    redaction_profile: RedactionProfile,
    last_reserved_revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BackfillMarker {
    format_version: u32,
    profile_id: HistoryProfileId,
    redaction_profile: RedactionProfile,
    ownership_epoch: u64,
    completed_at: UtcTimestamp,
    complete: bool,
}

impl SourceHistoryWriter<'_, '_, '_> {
    pub fn record_local_observation(
        &self,
        identity: &SourceIdentity,
        display_label: &str,
        redaction_profile: RedactionProfile,
        observation: &HistoryObservation,
        mode: LocalObservationMode,
    ) -> io::Result<LocalObservationWriteReport> {
        self.record_local_observation_with_session_digests(
            identity,
            display_label,
            redaction_profile,
            observation,
            mode,
            &[],
            false,
        )
    }

    /// Persists one aggregate observation and its already-materialized local
    /// session digests under the same ownership fence and revision. The digest
    /// sidecar contains no rollout content or paths.
    #[allow(clippy::too_many_arguments)]
    pub fn record_local_observation_with_session_digests(
        &self,
        identity: &SourceIdentity,
        display_label: &str,
        redaction_profile: RedactionProfile,
        observation: &HistoryObservation,
        mode: LocalObservationMode,
        session_digests: &[SourceSessionDigest],
        session_digest_scan_complete: bool,
    ) -> io::Result<LocalObservationWriteReport> {
        self.validate_redaction(redaction_profile)?;
        validate_reconcile_window(mode)?;
        // Redaction belongs at the lowest local-observation write boundary so
        // direct runtime callers cannot bypass the staging store's sanitizer.
        let redacted = (redaction_profile == RedactionProfile::Redacted)
            .then(|| redacted_history_observation(observation));
        let observation = redacted.as_ref().unwrap_or(observation);

        self.fenced(|store| {
            sqlite_local::record_observation(
                self,
                store,
                identity,
                display_label,
                redaction_profile,
                observation,
                mode,
                session_digests,
                session_digest_scan_complete,
            )
        })
    }

    /// Durably reserves every local-observation revision through `floor`.
    ///
    /// Initialization retains this small continuity floor so rebuilt
    /// observations never reuse an earlier source revision.
    /// The state is monotonic and atomically published; a crash may leave a
    /// harmless gap but can never make a revision reusable.
    pub fn ensure_local_observation_revision_floor(
        &self,
        identity: &SourceIdentity,
        redaction_profile: RedactionProfile,
        floor: u64,
    ) -> io::Result<u64> {
        self.validate_redaction(redaction_profile)?;
        if floor == 0 {
            return Err(invalid_data(
                "local observation revision floor must be greater than zero",
            ));
        }
        self.fenced(|store| {
            sqlite_local::raise_revision_floor(self, store, identity, redaction_profile, floor)
        })
    }

    pub fn mark_v2_summary_backfill_attempt(
        &self,
        completed_at: UtcTimestamp,
        complete: bool,
    ) -> io::Result<V2SummaryBackfillAttempt> {
        self.fenced(|store| sqlite_local::mark_backfill(self, store, completed_at, complete))
    }
}

impl SourceHistoryStore {
    /// Loads the reserved revision high-water. Failed publication may leave
    /// a harmless gap; SQLite query caches use the committed stamp below.
    pub fn load_local_observation_revision(
        &self,
        identity: &SourceIdentity,
        redaction_profile: RedactionProfile,
    ) -> io::Result<u64> {
        sqlite_local::load_revision(self, identity, redaction_profile)
    }

    /// Loads a stamp committed atomically with the visible observation.
    /// SQLite reads share the caller's snapshot without waiting for a source
    /// writer, so a reserved but unpublished revision cannot mask new data.
    #[cfg(test)]
    pub(crate) fn load_local_observation_projection_revision(
        &self,
        identity: &SourceIdentity,
        redaction_profile: RedactionProfile,
    ) -> io::Result<u64> {
        self.sqlite_database()
            .read_if_exists(|connection| {
                self.sqlite_local_projection_revision(connection, identity, redaction_profile)
            })
            .map(Option::unwrap_or_default)
    }

    #[cfg(test)]
    pub(crate) fn inspect_next_local_observation_reservation(inspector: impl FnOnce() + 'static) {
        sqlite_local::inspect_next_reservation(inspector);
    }

    /// Loads all local source families in one SQLite snapshot. `include_session_digests=false` avoids reading digest
    /// shards when replica detection is disabled while preserving the same
    /// bucket/weekly consistency boundary.
    pub fn load_local_observation_snapshot_since(
        &self,
        source_id: &NodeId,
        redaction_profile: RedactionProfile,
        since: UtcTimestamp,
        include_session_digests: bool,
    ) -> io::Result<LocalObservationSnapshot> {
        let mut budget = SourceHistoryReadBudget::for_query();
        self.load_local_observation_snapshot_since_with_budget(
            source_id,
            redaction_profile,
            since,
            include_session_digests,
            &mut budget,
        )
    }

    pub(crate) fn load_local_observation_snapshot_since_with_budget(
        &self,
        source_id: &NodeId,
        redaction_profile: RedactionProfile,
        since: UtcTimestamp,
        include_session_digests: bool,
        budget: &mut SourceHistoryReadBudget,
    ) -> io::Result<LocalObservationSnapshot> {
        self.sqlite_database().read(|connection| {
            self.sqlite_local_snapshot(
                connection,
                source_id,
                redaction_profile,
                since,
                include_session_digests,
                budget,
            )
        })
    }

    pub(crate) fn sqlite_local_snapshot(
        &self,
        connection: &rusqlite::Connection,
        source_id: &NodeId,
        redaction_profile: RedactionProfile,
        since: UtcTimestamp,
        include_session_digests: bool,
        budget: &mut SourceHistoryReadBudget,
    ) -> io::Result<LocalObservationSnapshot> {
        budget.charge_source()?;
        let source = self.sqlite_source_metadata(connection, source_id, None)?;
        if source.kind() != SourceKind::Local {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "local observation snapshot requires a local source",
            ));
        }

        let bucket_records = self.sqlite_bucket_records(
            connection,
            redaction_profile,
            since,
            &self.source_buckets_directory(source_id, redaction_profile),
            budget,
        )?;
        let weekly_records =
            self.sqlite_weekly_records(connection, source_id, redaction_profile, since, budget)?;
        let session_digest_records = if include_session_digests {
            self.sqlite_digest_records(
                connection,
                source_id,
                since,
                &self.source_digests_directory(source_id, redaction_profile),
                budget,
            )?
        } else {
            Vec::new()
        };

        let mut buckets = bucket_records
            .into_iter()
            .filter_map(|record| match record.change {
                SourceBucketChange::Upsert(bucket) => Some(*bucket),
                SourceBucketChange::Tombstone => None,
            })
            .collect::<Vec<_>>();
        let mut weekly_local_points = weekly_records
            .into_iter()
            .filter_map(|record| match record.change {
                SourceWeeklyChange::Upsert(point) => Some(*point),
                SourceWeeklyChange::Tombstone => None,
            })
            .collect::<Vec<_>>();
        buckets.sort_by_key(|bucket| bucket.starts_at);
        weekly_local_points.sort_by_key(|point| (point.observed_at, point.resets_at));

        Ok(LocalObservationSnapshot {
            source,
            redaction_profile,
            buckets,
            weekly_local_points,
            session_digest_records,
        })
    }

    /// Loads the v2 Summary backfill marker without acquiring write
    /// authority. The caller supplies the ownership epoch selected before the
    /// query and must revalidate that manifest after the complete history
    /// read; the marker payload itself is strictly bound to that epoch.
    pub fn load_v2_summary_backfill_attempt(
        &self,
        redaction_profile: RedactionProfile,
        ownership_epoch: u64,
    ) -> io::Result<Option<V2SummaryBackfillAttempt>> {
        if ownership_epoch <= 1 {
            return Err(invalid_data(
                "v2 summary backfill marker requires a cutover ownership epoch",
            ));
        }

        self.sqlite_database()
            .read_if_exists(|connection| {
                self.sqlite_backfill_attempt(connection, redaction_profile, ownership_epoch)
            })
            .map(Option::flatten)
    }
}

fn validate_reconcile_window(mode: LocalObservationMode) -> io::Result<()> {
    if let LocalObservationMode::Reconcile { from, to } = mode
        && from >= to
    {
        return Err(invalid_data(
            "local observation reconcile window must be non-empty",
        ));
    }
    Ok(())
}

fn prepare_local_metadata(
    store: &SourceHistoryStore,
    connection: &rusqlite::Connection,
    identity: &SourceIdentity,
    display_label: &str,
    target_redaction_profile: RedactionProfile,
) -> io::Result<()> {
    match store.sqlite_source_metadata(connection, identity.node_id(), None) {
        Ok(existing) => {
            if existing.kind() != SourceKind::Local || existing.display_label() != display_label {
                return Err(invalid_data(
                    "local observation source metadata does not match identity, kind, and label",
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => store.sqlite_save_source_metadata(
            connection,
            &SourceMetadata::new_with_redaction_profile(
                identity.node_id().clone(),
                SourceKind::Local,
                display_label,
                target_redaction_profile,
            )?,
        ),
        Err(error) => Err(error),
    }
}

fn publish_local_metadata(
    store: &SourceHistoryStore,
    connection: &rusqlite::Connection,
    identity: &SourceIdentity,
    display_label: &str,
    target_redaction_profile: RedactionProfile,
) -> io::Result<()> {
    store
        .sqlite_update_source_metadata(connection, identity.node_id(), |metadata| {
            if metadata.kind() != SourceKind::Local || metadata.display_label() != display_label {
                return Err(invalid_data(
                    "local observation source metadata changed during persistence",
                ));
            }
            metadata.set_aggregate_redaction_profile(target_redaction_profile);
            Ok(())
        })
        .map(|_| ())
}

fn local_state_directory(
    store: &SourceHistoryStore,
    source_id: &NodeId,
    redaction_profile: RedactionProfile,
) -> PathBuf {
    store
        .source_directory(source_id)
        .join(redaction_profile.directory_name())
}

#[allow(clippy::too_many_arguments)]
fn build_records(
    store: &SourceHistoryStore,
    connection: &rusqlite::Connection,
    identity: &SourceIdentity,
    redaction_profile: RedactionProfile,
    observation: &HistoryObservation,
    mode: LocalObservationMode,
    revision: u64,
    source_exists: bool,
) -> io::Result<(
    Vec<SourceBucketRecord>,
    Vec<SourceWeeklyRecord>,
    usize,
    usize,
)> {
    // A complete collection observation carries the whole lookback window.
    // Reissuing every unchanged payload with the newly reserved revision
    // rewrites every historical day on every recorder tick. Read the relevant
    // live records once and only publish actual semantic changes. `sampledAt`
    // is intentionally ignored by the bucket payload comparison: advancing
    // the collection wall clock adds no evidence to an already closed bucket.
    let load_since = observation
        .half_hour_buckets
        .iter()
        .map(|bucket| bucket.starts_at)
        .chain(
            observation
                .weekly_local_points
                .iter()
                // Include the preceding checkpoint even when a stateless
                // observation has no buckets. Without this bounded lookback,
                // each rolling zero-usage reset estimate becomes a new live
                // tail record merely because its timestamp moved one minute.
                .map(|point| {
                    point.observed_at
                        - crate::time::Duration::minutes(WEEKLY_LIVE_TAIL_LOOKBACK_MINUTES)
                }),
        )
        .chain(match mode {
            LocalObservationMode::Reconcile { from, .. } => Some(from),
            LocalObservationMode::Incremental => None,
        })
        .min();
    let (bucket_records, weekly_records) = if let Some(since) = load_since.filter(|_| source_exists)
    {
        let mut budget = SourceHistoryReadBudget::for_query();
        budget.charge_source()?;
        let source = identity.node_id();
        let directory = store.source_buckets_directory(source, redaction_profile);
        (
            store.sqlite_bucket_records(
                connection,
                redaction_profile,
                since,
                &directory,
                &mut budget,
            )?,
            store.sqlite_weekly_records(
                connection,
                source,
                redaction_profile,
                since,
                &mut budget,
            )?,
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let existing_buckets = bucket_records
        .iter()
        .map(|record| (record.starts_at(), record))
        .collect::<BTreeMap<_, _>>();
    let mut buckets = Vec::new();
    for bucket in &observation.half_hour_buckets {
        // Validate every incoming fact before deciding whether it is a
        // semantic no-op. Otherwise an invalid lookback sample that happens
        // to match persisted payload fields could bypass the store boundary's
        // validation entirely.
        let record = SourceBucketRecord::upsert(revision, bucket.clone())?;
        let unchanged = existing_buckets
            .get(&bucket.starts_at)
            .and_then(|record| match record.change() {
                SourceBucketChange::Upsert(existing) => Some(existing.as_ref()),
                SourceBucketChange::Tombstone => None,
            })
            .is_some_and(|existing| bucket_record_is_unchanged(existing, bucket));
        if !unchanged {
            buckets.push(record);
        }
    }

    // Non-boundary weekly samples are live-tail checkpoints. When their
    // cumulative payload is unchanged, persisting a new wall-clock key every
    // minute creates an unbounded sequence which later multiplies Summary
    // aggregation work. Preserve exact 30-minute samples, but suppress an
    // equivalent non-boundary checkpoint for the same reset cycle.
    let mut known_weekly = weekly_records
        .iter()
        .filter_map(|record| match record.change() {
            SourceWeeklyChange::Upsert(point) => Some((**point).clone()),
            SourceWeeklyChange::Tombstone => None,
        })
        .collect::<Vec<_>>();
    known_weekly.sort_by_key(|point| point.observed_at);
    let mut weekly = Vec::new();
    for point in &observation.weekly_local_points {
        // As with buckets, equivalence is an optimization after validation,
        // never an alternate acceptance path for malformed observations.
        let record = SourceWeeklyRecord::upsert(revision, point.clone())?;
        let same_key = known_weekly.iter().find(|existing| {
            existing.observed_at == point.observed_at && existing.resets_at == point.resets_at
        });
        if same_key.is_some_and(|existing| weekly_local_point_payload_eq(existing, point)) {
            continue;
        }
        let redundant_live_tail = matches!(mode, LocalObservationMode::Incremental)
            && !is_exact_weekly_boundary(point.observed_at)
            && known_weekly
                .iter()
                .rev()
                .find(|existing| existing.observed_at < point.observed_at)
                .is_some_and(|existing| weekly_live_tail_payload_eq(existing, point));
        if redundant_live_tail {
            continue;
        }
        weekly.push(record);
        if let Some(existing) = known_weekly.iter_mut().find(|existing| {
            existing.observed_at == point.observed_at && existing.resets_at == point.resets_at
        }) {
            *existing = point.clone();
        } else {
            known_weekly.push(point.clone());
            known_weekly.sort_by_key(|point| point.observed_at);
        }
    }
    let mut bucket_tombstones = 0;
    let mut weekly_tombstones = 0;
    if let LocalObservationMode::Reconcile { from, to } = mode {
        let incoming_buckets = observation
            .half_hour_buckets
            .iter()
            .map(|bucket| bucket.starts_at)
            .collect::<BTreeSet<_>>();
        for record in bucket_records.iter() {
            // Bucket reconciliation is keyed by `starts_at`: only keys in the
            // declared half-open window are authoritative, even though the
            // shared read may include an earlier live-tail lookback.
            if record.starts_at() >= from
                && record.starts_at() < to
                && matches!(record.change(), SourceBucketChange::Upsert(_))
                && !incoming_buckets.contains(&record.starts_at())
            {
                buckets.push(SourceBucketRecord::tombstone(record.starts_at(), revision)?);
                bucket_tombstones += 1;
            }
        }
        let incoming_weekly = observation
            .weekly_local_points
            .iter()
            .map(|point| (point.observed_at, point.resets_at))
            .collect::<BTreeSet<_>>();
        for record in weekly_records.iter() {
            let key = (record.observed_at(), record.resets_at());
            if record.observed_at() >= from
                && record.observed_at() < to
                && matches!(record.change(), SourceWeeklyChange::Upsert(_))
                && !incoming_weekly.contains(&key)
            {
                weekly.push(SourceWeeklyRecord::tombstone(key.0, key.1, revision)?);
                weekly_tombstones += 1;
            }
        }
    }
    Ok((buckets, weekly, bucket_tombstones, weekly_tombstones))
}

fn bucket_record_is_unchanged(
    existing: &LocalHalfHourBucket,
    incoming: &LocalHalfHourBucket,
) -> bool {
    if !half_hour_bucket_payload_eq(existing, incoming) {
        return false;
    }
    // A closed sample already carries the strongest timestamp for its bucket;
    // do not let a later lookback observation downgrade or rewrite it. While a
    // bucket is still open, however, a newer `sampled_at` is observable
    // freshness evidence (and the eventual exact end closes the bucket), so
    // only an older/equal open sample is a semantic no-op.
    existing.sampled_at >= existing.ends_at || incoming.sampled_at <= existing.sampled_at
}

fn weekly_live_tail_payload_eq(existing: &WeeklyLocalPoint, incoming: &WeeklyLocalPoint) -> bool {
    if weekly_local_point_payload_eq(existing, incoming) {
        return true;
    }
    // A completely unused server cycle has no stable anchor: the advertised
    // reset moves with every observation. Treat only those two zero-evidence
    // points as equivalent across reset timestamps. Once any usage appears,
    // the exact reset remains part of the persisted identity.
    weekly_point_has_no_usage(existing)
        && weekly_point_has_no_usage(incoming)
        && existing.token_usage == incoming.token_usage
        && existing.estimated_cost_units == incoming.estimated_cost_units
        && existing.api_long_context_extra_cost_units == incoming.api_long_context_extra_cost_units
        && existing.long_context_usage_unknown == incoming.long_context_usage_unknown
        && existing.estimator_revision == incoming.estimator_revision
        && existing.call_count == incoming.call_count
        && existing.partial_reasons == incoming.partial_reasons
}

fn weekly_point_has_no_usage(point: &WeeklyLocalPoint) -> bool {
    point.token_usage.is_zero() && point.estimated_cost_units == 0 && point.call_count == 0
}

fn is_exact_weekly_boundary(timestamp: UtcTimestamp) -> bool {
    const WEEKLY_SAMPLE_SECONDS: i64 = 30 * 60;
    timestamp.timestamp().rem_euclid(WEEKLY_SAMPLE_SECONDS) == 0
        && timestamp.timestamp_subsec_nanos() == 0
}

#[allow(clippy::too_many_arguments)]
fn build_session_digest_records(
    store: &SourceHistoryStore,
    connection: &rusqlite::Connection,
    identity: &SourceIdentity,
    redaction_profile: RedactionProfile,
    observation: &HistoryObservation,
    mode: LocalObservationMode,
    revision: u64,
    incoming: &[SourceSessionDigest],
    scan_complete: bool,
    source_exists: bool,
) -> io::Result<(Vec<SourceSessionDigestRecord>, usize)> {
    let reconcile = match mode {
        LocalObservationMode::Reconcile { from, to } if scan_complete => Some((from, to)),
        LocalObservationMode::Incremental | LocalObservationMode::Reconcile { .. } => None,
    };
    let load_since = incoming
        .iter()
        .map(SourceSessionDigest::range_start)
        .chain(reconcile.map(|(from, _)| from))
        .min();
    let existing = match load_since.filter(|_| source_exists) {
        Some(since) => {
            let mut budget = SourceHistoryReadBudget::for_query();
            budget.charge_source()?;
            let source = identity.node_id();
            let directory = store.source_digests_directory(source, redaction_profile);
            store.sqlite_digest_records(connection, source, since, &directory, &mut budget)?
        }
        None => Vec::new(),
    };
    let existing = existing
        .into_iter()
        .map(|record| ((record.thread_id().clone(), record.range_start()), record))
        .collect::<BTreeMap<_, _>>();

    let mut incoming_by_key = BTreeMap::new();
    for digest in incoming {
        if digest.replica().source_id() != identity.node_id() {
            return Err(invalid_data(
                "local session digest belongs to a different source",
            ));
        }
        let key = (digest.replica().thread_id().clone(), digest.range_start());
        if incoming_by_key.insert(key, digest).is_some() {
            return Err(invalid_data(
                "local session digest evidence contains a duplicate key",
            ));
        }
    }

    let authoritative = reconcile.is_some();
    let mut records = Vec::with_capacity(incoming_by_key.len());
    for (key, digest) in &incoming_by_key {
        let existing_digest = existing.get(key).and_then(|record| match record.change() {
            SourceSessionDigestChange::Upsert(digest) => Some(digest.as_ref()),
            SourceSessionDigestChange::Tombstone => None,
        });
        if existing_digest == Some(*digest) {
            continue;
        }
        if !authoritative
            && existing_digest.is_some_and(|existing| !digest_is_non_decreasing(existing, digest))
        {
            continue;
        }
        records.push(SourceSessionDigestRecord::upsert(
            revision,
            (*digest).clone(),
        )?);
    }

    let mut tombstones = 0_usize;
    if let Some((from, to)) = reconcile {
        for (key, existing_record) in &existing {
            if incoming_by_key.contains_key(key)
                || existing_record.range_start() >= to
                || existing_record.range_end() <= from
                || !matches!(
                    existing_record.change(),
                    SourceSessionDigestChange::Upsert(_)
                )
            {
                continue;
            }
            records.push(SourceSessionDigestRecord::tombstone_with_retention_through(
                existing_record.thread_id().clone(),
                existing_record.range_start(),
                existing_record.range_end(),
                observation.observed_at.max(existing_record.range_start()),
                existing_record
                    .retention_through()
                    .max(observation.observed_at),
                revision,
            )?);
            tombstones = tombstones.saturating_add(1);
        }
    }
    Ok((records, tombstones))
}

fn digest_is_non_decreasing(
    existing: &SourceSessionDigest,
    incoming: &SourceSessionDigest,
) -> bool {
    if existing.range_end() != incoming.range_end()
        || incoming.covered_through() < existing.covered_through()
        || incoming.event_count() < existing.event_count()
        || (existing.coverage_complete() && !incoming.coverage_complete())
        || (existing.exact_event_identity() && !incoming.exact_event_identity())
        || !existing
            .observed_project_keys()
            .iter()
            .all(|key| incoming.observed_project_keys().contains(key))
    {
        return false;
    }
    if incoming.fingerprint() != existing.fingerprint()
        && incoming.event_count() <= existing.event_count()
    {
        return false;
    }
    metrics_are_non_decreasing(existing.metrics(), incoming.metrics())
}

fn metrics_are_non_decreasing(
    existing: &SessionUsageMetrics,
    incoming: &SessionUsageMetrics,
) -> bool {
    let old = existing.token_usage;
    let new = incoming.token_usage;
    let old_api = existing.api_equivalent_cost;
    let new_api = incoming.api_equivalent_cost;
    new.input_tokens >= old.input_tokens
        && new.cached_input_tokens >= old.cached_input_tokens
        && new.cache_write_input_tokens >= old.cache_write_input_tokens
        && new.output_tokens >= old.output_tokens
        && new.reasoning_output_tokens >= old.reasoning_output_tokens
        && new.total_tokens >= old.total_tokens
        && incoming.estimated_cost_units >= existing.estimated_cost_units
        && optional_u128_is_non_decreasing(
            existing.api_long_context_extra_cost_units,
            incoming.api_long_context_extra_cost_units,
        )
        && incoming.call_count >= existing.call_count
        && new_api.minimum_pico_usd >= old_api.minimum_pico_usd
        && new_api.maximum_pico_usd >= old_api.maximum_pico_usd
        && new_api.observed_samples >= old_api.observed_samples
        && new_api.priced_samples >= old_api.priced_samples
        && new_api.observed_tokens >= old_api.observed_tokens
        && new_api.priced_tokens >= old_api.priced_tokens
}

fn optional_u128_is_non_decreasing(existing: Option<u128>, incoming: Option<u128>) -> bool {
    match (existing, incoming) {
        (Some(existing), Some(incoming)) => incoming >= existing,
        (Some(_), None) => false,
        (None, _) => true,
    }
}

fn validate_marker(
    store: &SourceHistoryStore,
    redaction_profile: RedactionProfile,
    epoch: u64,
    marker: &BackfillMarker,
) -> io::Result<()> {
    if marker.format_version != STATE_VERSION
        || marker.profile_id != *store.profile_id()
        || marker.redaction_profile != redaction_profile
        || marker.ownership_epoch != epoch
    {
        return Err(invalid_data(
            "summary backfill marker authority binding mismatch",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration as StdDuration;

    use crate::time::Duration;
    use tempfile::tempdir;

    use super::*;
    use crate::api_cost::API_PRICING_CATALOG_REVISION;
    use crate::domain::TokenUsage;
    use crate::history::{
        HISTORY_ESTIMATOR_REVISION, HISTORY_PROJECT_BREAKDOWN_REVISION, LocalHalfHourBucket,
        LocalProjectUsageGroup, WeeklyLocalPoint,
    };
    use crate::history_ownership::HistoryOwnershipStore;
    use crate::source_model::SessionReplicaKey;

    const PROFILE: &str = "0123456789abcdef";
    const SOURCE: &str = "node-0123456789abcdef0123456789abcdef";
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn at(day: u32, hour: u32, minute: u32) -> UtcTimestamp {
        UtcTimestamp::from_utc(2026, 8, day, hour, minute, 0).unwrap()
    }

    fn bucket(starts_at: UtcTimestamp, total: u64) -> LocalHalfHourBucket {
        LocalHalfHourBucket {
            starts_at,
            ends_at: starts_at + Duration::minutes(15),
            sampled_at: starts_at + Duration::minutes(15),
            token_usage: TokenUsage {
                input_tokens: total,
                total_tokens: total,
                ..TokenUsage::default()
            },
            estimated_cost_units: u128::from(total),
            api_long_context_extra_cost_units: Some(0),
            long_context_usage_unknown: false,
            estimator_revision: HISTORY_ESTIMATOR_REVISION,
            project_breakdown_revision: HISTORY_PROJECT_BREAKDOWN_REVISION,
            api_pricing_catalog_revision: API_PRICING_CATALOG_REVISION,
            call_count: 1,
            groups: Vec::new(),
            project_groups: Vec::new(),
            partial_reasons: Vec::new(),
        }
    }

    fn weekly(observed_at: UtcTimestamp, total: u64) -> WeeklyLocalPoint {
        WeeklyLocalPoint {
            observed_at,
            resets_at: observed_at + Duration::days(7),
            token_usage: TokenUsage {
                total_tokens: total,
                ..TokenUsage::default()
            },
            estimated_cost_units: u128::from(total),
            api_long_context_extra_cost_units: Some(0),
            long_context_usage_unknown: false,
            estimator_revision: HISTORY_ESTIMATOR_REVISION,
            call_count: 1,
            partial_reasons: Vec::new(),
        }
    }

    fn with_writer(
        test: impl FnOnce(&SourceIdentity, &SourceHistoryStore, &SourceHistoryWriter<'_, '_, '_>),
    ) {
        let directory = tempdir().unwrap();
        let root = directory.path().join("state");
        let profile: HistoryProfileId = PROFILE.parse().unwrap();
        let ownership = HistoryOwnershipStore::new(root, profile, RedactionProfile::Redacted);
        let (active, history) =
            crate::sqlite_history_initialization::initialize_for_test(&ownership).unwrap();
        let lease = ownership.acquire_writer_lease().unwrap();
        let authority = ownership.authorize_v2_write(&lease, &active).unwrap();
        let writer = history.writer(&authority).unwrap();
        let identity = SourceIdentity::from_test_parts(SOURCE.parse().unwrap(), SECRET);
        test(&identity, &history, &writer);
    }

    #[test]
    fn unchanged_lookback_does_not_rewrite_historical_shards() {
        with_writer(|identity, history, writer| {
            let old_start = at(29, 23, 45);
            let recent_start = at(30, 12, 0);
            let reset = at(30, 12, 0) + Duration::days(7);
            let mut live_weekly = weekly(at(30, 12, 1), 30);
            live_weekly.resets_at = reset;
            let first_observation = HistoryObservation {
                observed_at: at(30, 12, 1),
                half_hour_buckets: vec![bucket(old_start, 10), bucket(recent_start, 20)],
                weekly_local_points: vec![live_weekly.clone()],
                ..HistoryObservation::default()
            };
            let first = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &first_observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(first.buckets.shards_written, 2);
            assert_eq!(first.weekly.shards_written, 1);

            let old_record = history
                .load_source_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    old_start,
                )
                .unwrap()
                .records[0]
                .clone();

            let unchanged_old = bucket(old_start, 10);
            let mut unchanged_recent = bucket(recent_start, 20);
            unchanged_recent.sampled_at = at(30, 12, 2);
            let mut next_live_weekly = live_weekly.clone();
            next_live_weekly.observed_at = at(30, 12, 2);
            let second = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: at(30, 12, 2),
                        half_hour_buckets: vec![unchanged_old.clone(), unchanged_recent],
                        weekly_local_points: vec![next_live_weekly.clone()],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(second.revision, first.revision + 1);
            assert_eq!(second.buckets.shards_written, 0);
            assert_eq!(second.weekly.shards_written, 0);
            assert_eq!(
                history
                    .load_source_records_since(
                        identity.node_id(),
                        RedactionProfile::Redacted,
                        old_start
                    )
                    .unwrap()
                    .records[0],
                old_record
            );

            let third = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: at(30, 12, 3),
                        half_hour_buckets: vec![unchanged_old, bucket(recent_start, 21)],
                        weekly_local_points: vec![next_live_weekly],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(third.buckets.shards_written, 1);
            assert_eq!(third.weekly.shards_written, 0);
            assert_eq!(
                history
                    .load_source_records_since(
                        identity.node_id(),
                        RedactionProfile::Redacted,
                        old_start
                    )
                    .unwrap()
                    .records[0],
                old_record
            );

            let stored = history
                .load_source_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    old_start,
                )
                .unwrap();
            assert_eq!(stored.records.len(), 2);
            assert_eq!(stored.weekly_records.len(), 1);
        });
    }

    #[test]
    fn open_bucket_closure_is_persisted_even_when_payload_is_unchanged() {
        with_writer(|identity, history, writer| {
            let starts_at = at(30, 12, 0);
            let mut open = bucket(starts_at, 20);
            open.sampled_at = starts_at + Duration::minutes(5);
            let first = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: open.sampled_at,
                        half_hour_buckets: vec![open],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(first.buckets.shards_written, 1);

            let mut later_open = bucket(starts_at, 20);
            later_open.sampled_at = starts_at + Duration::minutes(12);
            let later = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: later_open.sampled_at,
                        half_hour_buckets: vec![later_open],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(later.buckets.shards_written, 1);

            let closed = bucket(starts_at, 20);
            let second = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: closed.sampled_at,
                        half_hour_buckets: vec![closed.clone()],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(second.buckets.shards_written, 1);

            let stored = history
                .load_source_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    starts_at,
                )
                .unwrap();
            assert_eq!(stored.records.len(), 1);
            let SourceBucketChange::Upsert(stored) = stored.records[0].change() else {
                panic!("expected live bucket");
            };
            assert_eq!(stored.sampled_at, closed.ends_at);
        });
    }

    #[test]
    fn stateless_zero_usage_live_tail_does_not_grow_every_minute() {
        with_writer(|identity, history, writer| {
            let first_at = at(30, 12, 1);
            let mut first = weekly(first_at, 0);
            first.call_count = 0;
            let first_report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: first_at,
                        weekly_local_points: vec![first],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(first_report.weekly.shards_written, 1);

            let second_at = at(30, 12, 2);
            let mut second = weekly(second_at, 0);
            second.call_count = 0;
            let second_report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: second_at,
                        weekly_local_points: vec![second],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(second_report.weekly.shards_written, 0);

            let boundary_at = at(30, 12, 30);
            let mut boundary = weekly(boundary_at, 0);
            boundary.call_count = 0;
            let boundary_report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: boundary_at,
                        weekly_local_points: vec![boundary],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(boundary_report.weekly.shards_written, 1);

            let stored = history
                .load_source_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    first_at - Duration::minutes(1),
                )
                .unwrap();
            assert_eq!(stored.weekly_records.len(), 2);
        });
    }

    #[test]
    fn reconcile_replaces_an_equivalent_live_tail_instead_of_removing_both() {
        with_writer(|identity, history, writer| {
            let first_at = at(30, 12, 1);
            let first = weekly(first_at, 30);
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: first_at,
                        weekly_local_points: vec![first.clone()],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();

            let second_at = at(30, 12, 2);
            let mut second = first;
            second.observed_at = second_at;
            let report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: second_at,
                        weekly_local_points: vec![second.clone()],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Reconcile {
                        from: at(30, 12, 0),
                        to: at(30, 12, 3),
                    },
                )
                .unwrap();
            assert_eq!(report.weekly.shards_written, 1);
            assert_eq!(report.weekly_tombstones, 1);

            let stored = history
                .load_source_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    at(30, 12, 0),
                )
                .unwrap();
            assert_eq!(stored.weekly_records.len(), 2);
            assert!(stored.weekly_records.iter().any(|record| {
                record.observed_at() == first_at
                    && matches!(record.change(), SourceWeeklyChange::Tombstone)
            }));
            assert!(stored.weekly_records.iter().any(|record| {
                record.observed_at() == second_at
                    && matches!(record.change(), SourceWeeklyChange::Upsert(_))
            }));
            let projected = history
                .load_source_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    at(30, 12, 0),
                )
                .unwrap();
            assert_eq!(projected.weekly_local_points, vec![second]);
        });
    }

    fn session_digest(
        identity: &SourceIdentity,
        thread_id: &str,
        range_start: UtcTimestamp,
        fingerprint_hex: char,
        total_tokens: u64,
    ) -> SourceSessionDigest {
        let range_end = range_start + Duration::days(1);
        SourceSessionDigest::new(
            SessionReplicaKey::new(identity.node_id().clone(), thread_id.parse().unwrap()),
            range_start,
            range_end,
            range_end,
            format!(
                "session-digest-sha256-v1-{}",
                fingerprint_hex.to_string().repeat(64)
            )
            .parse()
            .unwrap(),
            format!(
                "session-digest-sha256-v1-{}",
                fingerprint_hex.to_string().repeat(64)
            )
            .parse()
            .unwrap(),
            1,
            true,
            true,
            Vec::new(),
            SessionUsageMetrics {
                token_usage: TokenUsage {
                    input_tokens: total_tokens,
                    total_tokens,
                    ..TokenUsage::default()
                },
                estimated_cost_units: u128::from(total_tokens),
                api_long_context_extra_cost_units: Some(0),
                call_count: 1,
                metric_revision: HISTORY_METRIC_REVISION,
                estimator_revision: HISTORY_ESTIMATOR_REVISION,
                project_breakdown_revision: HISTORY_PROJECT_BREAKDOWN_REVISION,
                api_pricing_catalog_revision: API_PRICING_CATALOG_REVISION,
                ..SessionUsageMetrics::default()
            },
        )
        .unwrap()
    }

    #[test]
    fn sqlite_observation_without_prepared_digests_avoids_empty_family_reads() {
        with_writer(|identity, history, writer| {
            let starts_at = at(30, 12, 0);
            let observation = HistoryObservation {
                observed_at: at(30, 12, 15),
                half_hour_buckets: vec![bucket(starts_at, 10)],
                ..HistoryObservation::default()
            };
            let database = history.sqlite_database();
            let (result, io) = database.measure_io(|| {
                writer.record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
            });
            let report = result.unwrap();
            assert_eq!(report.revision, 1);
            assert_eq!(report.session_digest_records, 0);
            assert_eq!(report.session_digest_tombstones, 0);
            assert_eq!(
                history
                    .load_source_metadata(identity.node_id())
                    .unwrap()
                    .kind(),
                SourceKind::Local,
            );
            let records = history
                .load_source_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    starts_at,
                )
                .unwrap();
            assert_eq!(records.records.len(), 1);
            assert_eq!(records.records[0].revision(), report.revision);
            assert_eq!(
                history
                    .load_local_observation_projection_revision(
                        identity,
                        RedactionProfile::Redacted
                    )
                    .unwrap(),
                report.revision,
            );
            assert_eq!(
                io.write_connection_opens, 2,
                "reservation must remain a separate commit"
            );
            assert_eq!(
                io.connection_opens, 1,
                "record preparation stays outside the data writer"
            );
            assert_eq!(io.calls, 1, "all families share the preparation snapshot");
            assert_eq!(io.existence_checks, 0);
            assert_eq!(
                io.rejected_reentries, 0,
                "families use explicit SQL connections"
            );
        });
    }

    #[test]
    fn sqlite_empty_incoming_digests_still_publish_prepared_reconcile_tombstones() {
        with_writer(|identity, history, writer| {
            let range_start = at(29, 0, 0);
            let observation = HistoryObservation {
                observed_at: at(30, 12, 0),
                ..HistoryObservation::default()
            };
            writer
                .record_local_observation_with_session_digests(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                    &[session_digest(identity, "thread-a", range_start, 'a', 10)],
                    true,
                )
                .unwrap();
            let report = writer
                .record_local_observation_with_session_digests(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Reconcile {
                        from: range_start,
                        to: observation.observed_at,
                    },
                    &[],
                    true,
                )
                .unwrap();
            assert_eq!(report.revision, 2);
            assert_eq!(report.session_digest_records, 1);
            assert_eq!(report.session_digest_tombstones, 1);
            let records = history
                .load_source_session_digest_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    range_start,
                )
                .unwrap()
                .records;
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].revision(), report.revision);
            assert!(matches!(
                records[0].change(),
                SourceSessionDigestChange::Tombstone
            ));
        });
    }

    #[test]
    fn reserved_revision_survives_a_crash_as_a_gap_and_is_never_reused() {
        with_writer(|identity, history, writer| {
            let observation = HistoryObservation {
                observed_at: at(30, 12, 15),
                half_hour_buckets: vec![bucket(at(30, 12, 0), 10)],
                ..HistoryObservation::default()
            };
            inject_local_observation_failure_after("revision");
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap_err();
            assert_eq!(
                history
                    .load_local_observation_revision(identity, RedactionProfile::Redacted)
                    .unwrap(),
                1
            );
            assert_eq!(
                history
                    .load_local_observation_projection_revision(
                        identity,
                        RedactionProfile::Redacted
                    )
                    .unwrap(),
                0
            );
            let report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(report.revision, 2);
            let records = history
                .load_source_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    at(30, 0, 0),
                )
                .unwrap();
            assert_eq!(records.records[0].revision(), 2);
        });
    }

    #[test]
    fn durable_revision_floor_is_monotonic_and_next_write_is_strictly_newer() {
        with_writer(|identity, _history, writer| {
            assert_eq!(
                writer
                    .ensure_local_observation_revision_floor(
                        identity,
                        RedactionProfile::Redacted,
                        5,
                    )
                    .unwrap(),
                5
            );
            assert_eq!(
                writer
                    .ensure_local_observation_revision_floor(
                        identity,
                        RedactionProfile::Redacted,
                        3,
                    )
                    .unwrap(),
                5
            );
            let report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: at(30, 12, 15),
                        half_hour_buckets: vec![bucket(at(30, 12, 0), 10)],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(report.revision, 6);
        });
    }

    #[test]
    fn partial_digest_writes_never_lower_or_delete_and_complete_reconcile_tombstones() {
        with_writer(|identity, history, writer| {
            let range_start = at(29, 0, 0);
            let observed_at = at(30, 12, 0);
            let observation = HistoryObservation {
                observed_at,
                ..HistoryObservation::default()
            };
            let strong = session_digest(identity, "thread-a", range_start, 'a', 100);
            let stale = session_digest(identity, "thread-b", range_start, 'b', 200);
            let first = writer
                .record_local_observation_with_session_digests(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                    &[strong.clone(), stale],
                    true,
                )
                .unwrap();
            assert_eq!(first.revision, 1);
            assert_eq!(first.session_digest_tombstones, 0);

            let weaker = session_digest(identity, "thread-a", range_start, 'c', 50);
            writer
                .record_local_observation_with_session_digests(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                    &[weaker],
                    false,
                )
                .unwrap();
            let after_weaker = history
                .load_source_session_digest_records_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    range_start,
                )
                .unwrap();
            let retained = after_weaker
                .records
                .iter()
                .find(|record| record.thread_id().as_str() == "thread-a")
                .unwrap();
            assert_eq!(retained.revision(), 1);
            let SourceSessionDigestChange::Upsert(retained) = retained.change() else {
                panic!("the stronger digest must remain active")
            };
            assert_eq!(retained.metrics().token_usage.total_tokens, 100);

            let incomplete = writer
                .record_local_observation_with_session_digests(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Reconcile {
                        from: range_start,
                        to: observed_at,
                    },
                    std::slice::from_ref(&strong),
                    false,
                )
                .unwrap();
            assert_eq!(incomplete.session_digest_tombstones, 0);
            assert!(
                history
                    .load_source_session_digest_records_since(
                        identity.node_id(),
                        RedactionProfile::Redacted,
                        range_start,
                    )
                    .unwrap()
                    .records
                    .iter()
                    .any(|record| {
                        record.thread_id().as_str() == "thread-b"
                            && matches!(record.change(), SourceSessionDigestChange::Upsert(_))
                    })
            );

            let complete = writer
                .record_local_observation_with_session_digests(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Reconcile {
                        from: range_start,
                        to: observed_at,
                    },
                    &[strong],
                    true,
                )
                .unwrap();
            assert_eq!(complete.session_digest_tombstones, 1);
            assert!(
                history
                    .load_source_session_digest_records_since(
                        identity.node_id(),
                        RedactionProfile::Redacted,
                        range_start,
                    )
                    .unwrap()
                    .records
                    .iter()
                    .any(|record| {
                        record.thread_id().as_str() == "thread-b"
                            && matches!(record.change(), SourceSessionDigestChange::Tombstone)
                    })
            );
        });
    }

    #[test]
    fn metadata_registration_is_idempotent_and_conflicts_fail_closed() {
        with_writer(|identity, history, writer| {
            let observation = HistoryObservation::default();
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(
                history
                    .load_source_metadata(identity.node_id())
                    .unwrap()
                    .kind(),
                SourceKind::Local
            );
            let error = writer
                .record_local_observation(
                    identity,
                    "different",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        });
    }

    #[test]
    fn redacted_direct_local_write_scrubs_persisted_content() {
        with_writer(|identity, history, writer| {
            let mut private_bucket = bucket(at(30, 11, 0), 10);
            private_bucket.project_groups.push(LocalProjectUsageGroup {
                thread_id: "thread-private".to_owned(),
                title: Some("private customer title".to_owned()),
                message_preview: Some("rotate the private credential".to_owned()),
                ..LocalProjectUsageGroup::default()
            });
            let observation = HistoryObservation {
                observed_at: at(30, 11, 15),
                half_hour_buckets: vec![private_bucket],
                ..HistoryObservation::default()
            };
            inject_local_observation_failure_after("account");
            assert!(
                writer
                    .record_local_observation(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &observation,
                        LocalObservationMode::Incremental,
                    )
                    .is_err()
            );
            assert_eq!(
                history
                    .load_source_metadata(identity.node_id())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap();

            // Sanitizing the persisted clone must not mutate the collector's
            // in-memory observation.
            assert_eq!(
                observation.half_hour_buckets[0].project_groups[0]
                    .title
                    .as_deref(),
                Some("private customer title")
            );
            let loaded = history
                .load_source_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    at(30, 10, 0),
                )
                .unwrap();
            let group = &loaded.buckets[0].project_groups[0];
            assert_eq!(group.title.as_deref(), Some("[redacted]"));
            assert_eq!(group.message_preview.as_deref(), Some("[redacted]"));
        });
    }

    #[test]
    fn aggregate_redaction_switch_preserves_all_other_source_policy() {
        with_writer(|identity, history, writer| {
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation::default(),
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            let before = history.load_source_metadata(identity.node_id()).unwrap();
            assert_eq!(
                before.aggregate_redaction_profile(),
                RedactionProfile::Redacted
            );
            let switched = writer
                .update_source_metadata(identity.node_id(), |metadata| {
                    metadata.set_aggregate_redaction_profile(RedactionProfile::PreviewEnabled);
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                switched.aggregate_redaction_profile(),
                RedactionProfile::PreviewEnabled
            );
            assert_eq!(switched.kind(), before.kind());
            assert_eq!(
                switched.include_in_aggregates(),
                before.include_in_aggregates()
            );
            assert_eq!(switched.detached(), before.detached());

            let restored = writer
                .update_source_metadata(identity.node_id(), |metadata| {
                    metadata.set_aggregate_redaction_profile(RedactionProfile::Redacted);
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                restored.aggregate_redaction_profile(),
                RedactionProfile::Redacted
            );
            assert_eq!(restored.kind(), before.kind());
            assert_eq!(
                restored.include_in_aggregates(),
                before.include_in_aggregates()
            );
            assert_eq!(restored.detached(), before.detached());
        });
    }

    #[test]
    fn failed_profile_switch_keeps_the_previous_aggregate_profile_visible() {
        with_writer(|identity, history, writer| {
            history
                .save_source_metadata(
                    &SourceMetadata::new_with_redaction_profile(
                        identity.node_id().clone(),
                        SourceKind::Local,
                        "local",
                        RedactionProfile::PreviewEnabled,
                    )
                    .unwrap(),
                )
                .unwrap();

            let observation = HistoryObservation {
                observed_at: at(30, 12, 15),
                half_hour_buckets: vec![bucket(at(30, 12, 0), 10)],
                ..HistoryObservation::default()
            };
            inject_local_observation_failure_after("buckets");
            assert!(
                writer
                    .record_local_observation(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &observation,
                        LocalObservationMode::Incremental,
                    )
                    .is_err()
            );
            assert_eq!(
                history
                    .load_source_metadata(identity.node_id())
                    .unwrap()
                    .aggregate_redaction_profile(),
                RedactionProfile::PreviewEnabled
            );

            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            assert_eq!(
                history
                    .load_source_metadata(identity.node_id())
                    .unwrap()
                    .aggregate_redaction_profile(),
                RedactionProfile::Redacted
            );
        });
    }

    #[test]
    fn reconcile_tombstones_missing_records_but_incremental_never_deletes() {
        with_writer(|identity, history, writer| {
            let first = at(30, 10, 0);
            let second = at(30, 10, 15);
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: second + Duration::minutes(15),
                        half_hour_buckets: vec![bucket(first, 10), bucket(second, 20)],
                        weekly_local_points: vec![weekly(first, 30), weekly(second, 40)],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: second + Duration::minutes(15),
                        half_hour_buckets: vec![bucket(first, 11)],
                        weekly_local_points: vec![weekly(first, 31)],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            let before = history
                .load_source_since(identity.node_id(), RedactionProfile::Redacted, first)
                .unwrap();
            assert_eq!(before.buckets.len(), 2);
            assert_eq!(before.weekly_local_points.len(), 2);

            let report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: second + Duration::minutes(15),
                        half_hour_buckets: vec![bucket(first, 11)],
                        weekly_local_points: vec![weekly(first, 31)],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Reconcile {
                        from: first,
                        to: second + Duration::minutes(15),
                    },
                )
                .unwrap();
            assert_eq!(report.bucket_tombstones, 1);
            assert_eq!(report.weekly_tombstones, 1);
            let after = history
                .load_source_since(identity.node_id(), RedactionProfile::Redacted, first)
                .unwrap();
            assert_eq!(after.buckets.len(), 1);
            assert_eq!(after.weekly_local_points.len(), 1);
        });
    }

    #[test]
    fn reconcile_tombstones_only_keys_inside_declared_window() {
        with_writer(|identity, history, writer| {
            let before = at(30, 9, 45);
            let from = at(30, 10, 0);
            let to = at(30, 10, 15);
            let retained_weekly_at = at(30, 10, 1);
            let missing_weekly_at = at(30, 10, 5);
            let before_weekly_at = at(30, 9, 50);
            let retained_weekly = weekly(retained_weekly_at, 30);
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: to,
                        half_hour_buckets: vec![bucket(before, 10), bucket(from, 20)],
                        weekly_local_points: vec![
                            weekly(before_weekly_at, 10),
                            retained_weekly.clone(),
                            weekly(missing_weekly_at, 40),
                        ],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();

            // The retained weekly point makes the shared read start 30 minutes
            // before `from`. Records found there are comparison context only;
            // the reconcile authority is still strictly keyed by [from, to).
            let report = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: to,
                        weekly_local_points: vec![retained_weekly],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Reconcile { from, to },
                )
                .unwrap();
            assert_eq!(report.bucket_tombstones, 1);
            assert_eq!(report.weekly_tombstones, 1);

            let projected = history
                .load_source_since(identity.node_id(), RedactionProfile::Redacted, before)
                .unwrap();
            assert_eq!(
                projected
                    .buckets
                    .iter()
                    .map(|bucket| bucket.starts_at)
                    .collect::<Vec<_>>(),
                vec![before]
            );
            assert_eq!(
                projected
                    .weekly_local_points
                    .iter()
                    .map(|point| point.observed_at)
                    .collect::<Vec<_>>(),
                vec![before_weekly_at, retained_weekly_at]
            );
        });
    }

    #[test]
    fn invalid_equivalent_bucket_is_rejected_before_no_op_filtering() {
        with_writer(|identity, _history, writer| {
            let starts_at = at(30, 10, 0);
            let persisted = bucket(starts_at, 10);
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: persisted.sampled_at,
                        half_hour_buckets: vec![persisted.clone()],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();

            let mut invalid = persisted;
            invalid.sampled_at = invalid.ends_at + Duration::minutes(1);
            let error = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: invalid.sampled_at,
                        half_hour_buckets: vec![invalid],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        });
    }

    #[test]
    fn invalid_zero_weekly_tail_is_rejected_before_equivalence_filtering() {
        with_writer(|identity, _history, writer| {
            let first_at = at(30, 10, 1);
            let mut first = weekly(first_at, 0);
            first.call_count = 0;
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: first_at,
                        weekly_local_points: vec![first],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap();

            let second_at = at(30, 10, 2);
            let mut invalid = weekly(second_at, 0);
            invalid.call_count = 0;
            invalid.resets_at = invalid.observed_at;
            let error = writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: second_at,
                        weekly_local_points: vec![invalid],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                )
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        });
    }

    #[test]
    fn summary_backfill_marker_is_monotonic_and_complete_is_terminal() {
        with_writer(|_identity, history, writer| {
            assert_eq!(
                history
                    .load_v2_summary_backfill_attempt(
                        RedactionProfile::Redacted,
                        writer.authority.expected_manifest().epoch()
                    )
                    .unwrap(),
                None
            );
            let first = writer
                .mark_v2_summary_backfill_attempt(at(30, 12, 0), false)
                .unwrap();
            assert!(!first.complete);
            let complete = writer
                .mark_v2_summary_backfill_attempt(at(30, 12, 0), true)
                .unwrap();
            assert!(complete.complete);
            assert_eq!(
                history
                    .load_v2_summary_backfill_attempt(
                        RedactionProfile::Redacted,
                        writer.authority.expected_manifest().epoch(),
                    )
                    .unwrap(),
                Some(complete)
            );
            assert!(
                history
                    .load_v2_summary_backfill_attempt(
                        RedactionProfile::Redacted,
                        writer.authority.expected_manifest().epoch() + 1,
                    )
                    .is_err()
            );
            let later_partial = writer
                .mark_v2_summary_backfill_attempt(at(30, 13, 0), false)
                .unwrap();
            assert_eq!(later_partial, complete);
        });
    }

    #[test]
    fn sqlite_interruption_rolls_back_all_families_but_preserves_reserved_revision() {
        for stage in [
            "revision",
            "account",
            "buckets",
            "weekly",
            "session_digests",
            "metadata",
        ] {
            with_writer(|identity, history, writer| {
                let starts_at = at(30, 12, 0);
                let write = |total| {
                    writer.record_local_observation_with_session_digests(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &HistoryObservation {
                            observed_at: starts_at + Duration::minutes(15),
                            quota_points: vec![QuotaPoint {
                                observed_at: starts_at,
                                limit_id: "codex".to_string(),
                                duration_mins: 10_080,
                                resets_at: starts_at + Duration::days(7),
                                used_percent: total as f64,
                                remaining_percent: 100.0 - total as f64,
                                provenance: crate::domain::Provenance::ServerSnapshot,
                            }],
                            half_hour_buckets: vec![bucket(starts_at, total)],
                            weekly_local_points: vec![weekly(starts_at, total)],
                        },
                        LocalObservationMode::Incremental,
                        &[session_digest(
                            identity,
                            "thread-one",
                            starts_at,
                            'a',
                            total,
                        )],
                        true,
                    )
                };
                assert_eq!(write(10).unwrap().revision, 1);
                // A failed switch must roll back metadata as well as records.
                writer
                    .update_source_metadata(identity.node_id(), |metadata| {
                        metadata.set_aggregate_redaction_profile(RedactionProfile::PreviewEnabled);
                        Ok(())
                    })
                    .unwrap();
                inject_local_observation_failure_after(stage);
                assert_eq!(
                    write(20).unwrap_err().to_string(),
                    format!("injected failure after {stage}")
                );

                let reopened = SourceHistoryStore::new(
                    history.state_root().to_owned(),
                    history.profile_id().clone(),
                );
                assert_eq!(
                    reopened
                        .load_local_observation_revision(identity, RedactionProfile::Redacted)
                        .unwrap(),
                    2
                );
                assert_eq!(
                    reopened
                        .load_local_observation_projection_revision(
                            identity,
                            RedactionProfile::Redacted
                        )
                        .unwrap(),
                    1,
                    "a reserved revision must not publish a failed batch"
                );
                assert_eq!(
                    reopened
                        .load_source_metadata(identity.node_id())
                        .unwrap()
                        .aggregate_redaction_profile(),
                    RedactionProfile::PreviewEnabled
                );
                let snapshot = reopened
                    .load_local_observation_snapshot_since(
                        identity.node_id(),
                        RedactionProfile::Redacted,
                        starts_at,
                        true,
                    )
                    .unwrap();
                assert_eq!(snapshot.buckets[0].token_usage.total_tokens, 10);
                assert_eq!(snapshot.weekly_local_points[0].token_usage.total_tokens, 10);
                assert_eq!(snapshot.session_digest_records[0].revision(), 1);
                assert_eq!(
                    reopened.load_account_since(starts_at).unwrap().quota_points[0].used_percent,
                    10.0
                );
                let revision_directory =
                    local_state_directory(history, identity.node_id(), RedactionProfile::Redacted);
                assert!(!revision_directory.join(STATE_FILE).exists());

                let (retry, io) = history.sqlite_database().measure_io(|| write(20));
                assert_eq!(io.calls, 1, "all families share the preparation snapshot");
                assert_eq!(io.connection_opens, 1);
                assert_eq!(io.write_connection_opens, 2, "reservation and publication");
                assert_eq!(io.existence_checks, 0);
                assert_eq!(
                    io.rejected_reentries, 0,
                    "families use explicit SQL connections"
                );
                let retry = retry.unwrap();
                assert_eq!(retry.revision, 3);
                assert_eq!(
                    reopened
                        .load_local_observation_projection_revision(
                            identity,
                            RedactionProfile::Redacted
                        )
                        .unwrap(),
                    3
                );
                let snapshot = reopened
                    .load_local_observation_snapshot_since(
                        identity.node_id(),
                        RedactionProfile::Redacted,
                        starts_at,
                        true,
                    )
                    .unwrap();
                assert_eq!(snapshot.buckets[0].token_usage.total_tokens, 20);
                assert_eq!(snapshot.weekly_local_points[0].token_usage.total_tokens, 20);
                assert_eq!(snapshot.session_digest_records[0].revision(), 3);
                assert_eq!(
                    reopened.load_account_since(starts_at).unwrap().quota_points[0].used_percent,
                    20.0
                );
            });
        }
    }

    #[test]
    fn sqlite_failed_first_batch_does_not_register_source_and_unsigned_revision_is_exact() {
        with_writer(|identity, history, writer| {
            assert_eq!(
                history
                    .load_local_observation_revision(identity, RedactionProfile::Redacted)
                    .unwrap(),
                0
            );
            let floor = i64::MAX as u64 + 7;
            assert_eq!(
                writer
                    .ensure_local_observation_revision_floor(
                        identity,
                        RedactionProfile::Redacted,
                        floor
                    )
                    .unwrap(),
                floor
            );
            assert_eq!(
                history
                    .load_local_observation_projection_revision(
                        identity,
                        RedactionProfile::Redacted
                    )
                    .unwrap(),
                0
            );
            inject_local_observation_failure_after("metadata");
            assert!(
                writer
                    .record_local_observation(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &HistoryObservation::default(),
                        LocalObservationMode::Incremental
                    )
                    .is_err()
            );
            assert_eq!(
                history
                    .load_source_metadata(identity.node_id())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
            let reopened = SourceHistoryStore::new(
                history.state_root().to_owned(),
                history.profile_id().clone(),
            );
            assert_eq!(
                reopened
                    .load_local_observation_revision(identity, RedactionProfile::Redacted)
                    .unwrap(),
                floor + 1
            );
            assert_eq!(
                reopened
                    .load_local_observation_projection_revision(
                        identity,
                        RedactionProfile::Redacted
                    )
                    .unwrap(),
                0
            );
            assert_eq!(
                writer
                    .record_local_observation(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &HistoryObservation::default(),
                        LocalObservationMode::Incremental
                    )
                    .unwrap()
                    .revision,
                floor + 2
            );
            writer
                .ensure_local_observation_revision_floor(
                    identity,
                    RedactionProfile::Redacted,
                    u64::MAX,
                )
                .unwrap();
            assert_eq!(
                reopened
                    .load_local_observation_projection_revision(
                        identity,
                        RedactionProfile::Redacted
                    )
                    .unwrap(),
                floor + 2
            );
            assert_eq!(
                writer
                    .record_local_observation(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &HistoryObservation::default(),
                        LocalObservationMode::Incremental
                    )
                    .unwrap_err()
                    .to_string(),
                "local observation revision exhausted"
            );
            assert_eq!(
                reopened
                    .load_local_observation_revision(identity, RedactionProfile::Redacted)
                    .unwrap(),
                u64::MAX
            );
        });
    }

    #[test]
    fn sqlite_observation_rejects_nested_transaction_before_reserving_revision() {
        with_writer(|identity, history, writer| {
            let database = history.sqlite_database();
            database
                .write(|_| {
                    assert_eq!(
                        writer
                            .record_local_observation(
                                identity,
                                "local",
                                RedactionProfile::Redacted,
                                &HistoryObservation::default(),
                                LocalObservationMode::Incremental
                            )
                            .unwrap_err()
                            .kind(),
                        io::ErrorKind::InvalidInput
                    );
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                history
                    .load_local_observation_revision(identity, RedactionProfile::Redacted)
                    .unwrap(),
                0
            );
            assert_eq!(
                history
                    .load_source_metadata(identity.node_id())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
        });
    }

    #[test]
    fn sqlite_combined_snapshot_sees_previous_batch_while_next_batch_is_uncommitted() {
        with_writer(|identity, history, writer| {
            let starts_at = at(30, 12, 0);
            writer
                .record_local_observation_with_session_digests(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &HistoryObservation {
                        observed_at: starts_at + Duration::minutes(15),
                        half_hour_buckets: vec![bucket(starts_at, 10)],
                        weekly_local_points: vec![weekly(starts_at, 10)],
                        ..HistoryObservation::default()
                    },
                    LocalObservationMode::Incremental,
                    &[session_digest(identity, "thread-one", starts_at, 'a', 10)],
                    true,
                )
                .unwrap();
            let next_digest = SourceSessionDigestRecord::upsert(
                2,
                session_digest(identity, "thread-one", starts_at, 'b', 20),
            )
            .unwrap();
            let writing_store = history.clone();
            let source = identity.node_id().clone();
            let (prepared_tx, prepared_rx) = mpsc::channel();
            let (commit_tx, commit_rx) = mpsc::channel();
            let next_batch = thread::spawn(move || {
                writing_store
                    .sqlite_database()
                    .write(|connection| {
                        writing_store.sqlite_record_source_buckets(
                            connection,
                            &source,
                            RedactionProfile::Redacted,
                            &[SourceBucketRecord::upsert(2, bucket(starts_at, 20)).unwrap()],
                        )?;
                        writing_store.sqlite_record_weekly_changes(
                            connection,
                            &source,
                            RedactionProfile::Redacted,
                            &[SourceWeeklyRecord::upsert(2, weekly(starts_at, 20)).unwrap()],
                        )?;
                        writing_store.sqlite_record_source_digests(
                            connection,
                            &source,
                            RedactionProfile::Redacted,
                            &[next_digest],
                        )?;
                        prepared_tx.send(()).unwrap();
                        commit_rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
                        Ok(())
                    })
                    .unwrap();
            });
            prepared_rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
            let previous = history
                .load_local_observation_snapshot_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    starts_at,
                    true,
                )
                .unwrap();
            assert_eq!(previous.buckets[0].token_usage.total_tokens, 10);
            assert_eq!(previous.weekly_local_points[0].token_usage.total_tokens, 10);
            assert_eq!(previous.session_digest_records[0].revision(), 1);
            commit_tx.send(()).unwrap();
            next_batch.join().unwrap();
            let current = history
                .load_local_observation_snapshot_since(
                    identity.node_id(),
                    RedactionProfile::Redacted,
                    starts_at,
                    true,
                )
                .unwrap();
            assert_eq!(current.buckets[0].token_usage.total_tokens, 20);
            assert_eq!(current.weekly_local_points[0].token_usage.total_tokens, 20);
            assert_eq!(current.session_digest_records[0].revision(), 2);
        });
    }

    #[test]
    fn sqlite_committed_stamp_and_data_remain_consistent_in_a_reserved_revision_snapshot() {
        fn read(
            reader: &SourceHistoryReader<'_>,
            identity: &SourceIdentity,
            since: UtcTimestamp,
        ) -> io::Result<(u64, u64, f64)> {
            let mut budget = SourceHistoryReadBudget::for_query();
            let profile = RedactionProfile::Redacted;
            let stamp = reader.load_local_observation_projection_revision(identity, profile)?;
            let data = reader.load_local_observation_snapshot_since_with_budget(
                identity.node_id(),
                profile,
                since,
                false,
                &mut budget,
            )?;
            let quota = reader.load_account_since_with_budget(since, &mut budget)?;
            Ok((
                stamp,
                data.buckets[0].token_usage.total_tokens,
                quota.quota_points[0].used_percent,
            ))
        }
        with_writer(|identity, history, writer| {
            let starts_at = at(30, 12, 0);
            let observation = |total| HistoryObservation {
                observed_at: starts_at + Duration::minutes(15),
                quota_points: vec![QuotaPoint {
                    observed_at: starts_at,
                    limit_id: "codex".to_owned(),
                    duration_mins: 10_080,
                    resets_at: starts_at + Duration::days(7),
                    used_percent: total as f64,
                    remaining_percent: 100.0 - total as f64,
                    provenance: crate::domain::Provenance::ServerSnapshot,
                }],
                half_hour_buckets: vec![bucket(starts_at, total)],
                ..HistoryObservation::default()
            };
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation(10),
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            let reader_store = history.clone();
            let reader_identity = identity.clone();
            let (reader_tx, reader_rx) = mpsc::channel();
            SourceHistoryStore::inspect_next_local_observation_reservation(move || {
                let (snapshot_tx, snapshot_rx) = mpsc::channel();
                let (committed_tx, committed_rx) = mpsc::channel();
                let reader = thread::spawn(move || {
                    reader_store
                        .read_snapshot(|reader| {
                            // Establish the SQLite snapshot after r2 was reserved,
                            // before its data publication. Keep it open through
                            // the writer's commit, as a history query can do.
                            reader_store.sqlite_source_metadata(
                                reader.connection,
                                reader_identity.node_id(),
                                None,
                            )?;
                            snapshot_tx.send(()).unwrap();
                            committed_rx
                                .recv_timeout(StdDuration::from_secs(5))
                                .unwrap();
                            read(reader, &reader_identity, starts_at)
                        })
                        .unwrap()
                });
                snapshot_rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
                reader_tx.send((reader, committed_tx)).unwrap();
            });
            assert_eq!(
                writer
                    .record_local_observation(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &observation(20),
                        LocalObservationMode::Incremental,
                    )
                    .unwrap()
                    .revision,
                2
            );
            let (reader, committed_tx) = reader_rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
            committed_tx.send(()).unwrap();
            assert_eq!(reader.join().unwrap(), (1, 10, 10.0));
            let current = history
                .read_snapshot(|reader| read(reader, identity, starts_at))
                .unwrap();
            assert_eq!(current, (2, 20, 20.0));
        });
    }

    #[test]
    fn sqlite_invalid_committed_stamp_rejects_queries_and_reservation_without_advancing_floor() {
        with_writer(|identity, history, writer| {
            let starts_at = at(30, 12, 0);
            let observation = HistoryObservation {
                observed_at: starts_at + Duration::minutes(15),
                half_hour_buckets: vec![bucket(starts_at, 10)],
                ..HistoryObservation::default()
            };
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            let database = history.sqlite_database();
            let key = database
                .namespace(
                    &local_state_directory(history, identity.node_id(), RedactionProfile::Redacted)
                        .join(COMMITTED_STATE_FILE),
                )
                .unwrap();
            for (generation, revision) in
                [(identity.generation(), 2), (identity.generation() + 1, 1)]
            {
                database
                    .write(|connection| {
                        database::set_state(
                            connection,
                            &key,
                            &LocalRevisionState {
                                format_version: STATE_VERSION,
                                profile_id: history.profile_id().clone(),
                                source_id: identity.node_id().clone(),
                                source_generation: generation,
                                redaction_profile: RedactionProfile::Redacted,
                                last_reserved_revision: revision,
                            },
                        )
                    })
                    .unwrap();
                assert_eq!(
                    history
                        .load_local_observation_projection_revision(
                            identity,
                            RedactionProfile::Redacted
                        )
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(
                    writer
                        .record_local_observation(
                            identity,
                            "local",
                            RedactionProfile::Redacted,
                            &observation,
                            LocalObservationMode::Incremental
                        )
                        .unwrap_err()
                        .kind(),
                    io::ErrorKind::InvalidData
                );
                assert_eq!(
                    history
                        .load_local_observation_revision(identity, RedactionProfile::Redacted)
                        .unwrap(),
                    1
                );
                assert_eq!(
                    history
                        .load_local_observation_snapshot_since(
                            identity.node_id(),
                            RedactionProfile::Redacted,
                            starts_at,
                            false
                        )
                        .unwrap()
                        .buckets[0]
                        .token_usage
                        .total_tokens,
                    10
                );
            }
        });
    }

    #[test]
    fn sqlite_revision_high_water_waits_for_the_reserved_batch_to_finish() {
        with_writer(|identity, history, writer| {
            let starts_at = at(30, 12, 0);
            let observation = |total| HistoryObservation {
                observed_at: starts_at + Duration::minutes(15),
                half_hour_buckets: vec![bucket(starts_at, total)],
                ..HistoryObservation::default()
            };
            writer
                .record_local_observation(
                    identity,
                    "local",
                    RedactionProfile::Redacted,
                    &observation(10),
                    LocalObservationMode::Incremental,
                )
                .unwrap();
            let reader_store = history.clone();
            let reader_identity = identity.clone();
            let (reader_tx, reader_rx) = mpsc::channel();
            sqlite_local::inspect_next_reservation(move || {
                // The writer is paused after r2 is durable while its data
                // still has r1. A combined SQL snapshot may read that batch.
                assert_eq!(
                    reader_store
                        .load_local_observation_snapshot_since(
                            reader_identity.node_id(),
                            RedactionProfile::Redacted,
                            starts_at,
                            false
                        )
                        .unwrap()
                        .buckets[0]
                        .token_usage
                        .total_tokens,
                    10
                );
                let (ready_tx, ready_rx) = mpsc::channel();
                let (stamp_tx, stamp_rx) = mpsc::channel();
                let reader = thread::spawn(move || {
                    sqlite_local::observe_next_revision_read(ready_tx);
                    let stamp = reader_store
                        .load_local_observation_revision(
                            &reader_identity,
                            RedactionProfile::Redacted,
                        )
                        .unwrap();
                    stamp_tx.send(stamp).unwrap();
                    let snapshot = reader_store
                        .load_local_observation_snapshot_since(
                            reader_identity.node_id(),
                            RedactionProfile::Redacted,
                            starts_at,
                            false,
                        )
                        .unwrap();
                    (stamp, snapshot.buckets[0].token_usage.total_tokens)
                });
                ready_rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
                assert!(
                    matches!(
                        stamp_rx.recv_timeout(StdDuration::from_millis(250)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ),
                    "the reserved high-water reader remains coordinated with its writer"
                );
                // Keep the receiver alive until the writer has committed.
                reader_tx.send((reader, stamp_rx)).unwrap();
            });
            assert_eq!(
                writer
                    .record_local_observation(
                        identity,
                        "local",
                        RedactionProfile::Redacted,
                        &observation(20),
                        LocalObservationMode::Incremental
                    )
                    .unwrap()
                    .revision,
                2
            );
            let (reader, stamp_rx) = reader_rx.recv_timeout(StdDuration::from_secs(5)).unwrap();
            assert_eq!(stamp_rx.recv_timeout(StdDuration::from_secs(5)).unwrap(), 2);
            assert_eq!(reader.join().unwrap(), (2, 20));
        });
    }
}
