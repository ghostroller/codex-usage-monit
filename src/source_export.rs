//! Source-local normalization performed before usage records enter a remote
//! delta journal.
//!
//! Legacy history identifies projects with a machine-local FNV digest. That
//! value is neither source-scoped nor suitable for the remote wire format.
//! This module replaces it with the private HMAC identity defined by
//! [`ObservedProjectKey`]. It intentionally refuses to guess when a rollout's
//! project path cannot be resolved.

#[cfg(test)]
pub(crate) use crate::session_evidence::canonical_fact_fingerprints_for_test;
use crate::session_evidence::{
    CONFLICTING_EVENT_REASON, FALLBACK_PROJECT_LABEL, INVALID_THREAD_REASON,
    MAX_EXPORTED_PARTIAL_REASONS, ThreadDayDigest, bucket_start, materialize_session_digest_batch,
    normalized_partial_reasons, validated_token_usage,
};
#[cfg(test)]
use crate::session_evidence::{
    INCOMPLETE_SCAN_REASON, OPEN_RANGE_REASON, digest_event_semantic_hash_fields,
};
pub use crate::session_evidence::{
    LocalSessionDigestEvidence, finalize_local_session_digests,
    materialize_local_session_digest_evidence,
};
#[cfg(test)]
use crate::session_evidence::{MISSING_EVENT_REASON, TOKEN_BREAKDOWN_REASON, lower_hex};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::str::FromStr;

use crate::api_cost::ApiCostAccumulator;
use crate::domain::{
    AgentInteraction, ApiCostAmount, TaskRecord, TokenUsage, TurnRecord, UsageCall,
};
use crate::git_repository::{GitProjectEvidence, GitProjectEvidenceResolver};
use crate::history::{
    HistoryObservation, LocalHalfHourBucket, LocalProjectUsageGroup, LocalUsageGroup,
};
use crate::remote_agent::current_revisions;
use crate::remote_protocol::{
    RemoteApiCostAmount, RemoteGitRepositoryEvidence, RemoteLiveSnapshot, RemoteLiveTask,
    RemoteLiveTurn, RemoteModelUsageGroup, RemoteProjectDescriptor, RemoteProjectUsageGroup,
    RemoteSessionDigest, RemoteSessionDigestFingerprint, RemoteSessionUsageMetrics,
    RemoteTokenUsage, RemoteU128, RemoteUsageBucket, RemoteUsageEventFact,
};
use crate::source_history::{
    RedactionProfile, SessionDigestFingerprint, SessionUsageMetrics, UsageEventId,
};
use crate::source_identity::SourceIdentity;
use crate::source_model::{ObservedProjectKey, ProjectDisplayLabel, ThreadId};
use crate::time::UtcTimestamp;

/// Result of replacing legacy project identities in one observation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceProjectNormalizationReport {
    /// Distinct source-scoped project keys referenced by the observation.
    pub observed_project_keys: BTreeSet<ObservedProjectKey>,
    /// Project-bearing groups that were assigned a source-scoped key.
    pub groups_rekeyed: usize,
    /// Groups whose old local project ID was deliberately removed because no
    /// unambiguous canonical path could be established.
    pub groups_unresolved: usize,
}

/// Fully normalized aggregate facts ready to be diffed into the durable
/// exporter journal. Sequence/revision assignment belongs to that journal and
/// is deliberately absent here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterializedSourceObservation {
    pub project_descriptors: Vec<RemoteProjectDescriptor>,
    pub buckets: Vec<RemoteUsageBucket>,
    pub session_digests: Vec<RemoteSessionDigest>,
    pub project_normalization: SourceProjectNormalizationReport,
    pub invalid_thread_groups: usize,
    pub missing_event_identities: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterializedLiveSnapshot {
    pub snapshot: RemoteLiveSnapshot,
    pub project_descriptors: Vec<RemoteProjectDescriptor>,
    pub dropped_tasks: usize,
    pub dropped_turns: usize,
}

/// Complete, content-free event inventory for one emitting thread. The
/// caller must publish it only after a complete fixed-domain rollout scan;
/// missing project attribution is an error because every persisted event fact
/// must remain queryable through its source-owned project key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MaterializedSessionFacts {
    pub facts: Vec<RemoteUsageEventFact>,
    pub missing_event_identities: usize,
    pub conflicting_event_identities: usize,
}

/// Clones one aggregate observation and applies the source-scoped project-key
/// normalization used by durable aggregate publication.
///
/// Fact exporters must derive both their digest proof and their per-event
/// facts from this same normalized clone. Rebuilding either side from the raw
/// observation can bind the digest to a legacy machine-local project ID while
/// the fact carries an `ObservedProjectKey`.
pub(crate) fn source_normalized_observation(
    identity: &SourceIdentity,
    tasks: &[TaskRecord],
    observation: &HistoryObservation,
) -> HistoryObservation {
    let mut normalized = observation.clone();
    normalize_observation_project_keys(identity, tasks, &mut normalized);
    normalized
}

/// Converts one local collection result into path-free, source-safe aggregate
/// protocol facts.
///
/// Account quota data is intentionally ignored: only the center is allowed to
/// collect server quota/reset state. Session digests use stable UTC-day ranges
/// so retention cannot silently change their key as a rolling window moves.
pub fn materialize_source_observation(
    identity: &SourceIdentity,
    redaction_profile: RedactionProfile,
    tasks: &[TaskRecord],
    calls: &[UsageCall],
    observation: HistoryObservation,
    scan_complete: bool,
) -> io::Result<MaterializedSourceObservation> {
    let mut git = GitProjectEvidenceResolver::default();
    git.begin_collection();
    materialize_source_observation_with_git_resolver(
        identity,
        redaction_profile,
        tasks,
        calls,
        observation,
        scan_complete,
        &mut git,
    )
}

pub(crate) fn materialize_source_observation_with_git_resolver(
    identity: &SourceIdentity,
    redaction_profile: RedactionProfile,
    tasks: &[TaskRecord],
    calls: &[UsageCall],
    mut observation: HistoryObservation,
    scan_complete: bool,
    git: &mut GitProjectEvidenceResolver,
) -> io::Result<MaterializedSourceObservation> {
    let normalization = normalize_observation_project_keys(identity, tasks, &mut observation);
    let api_by_bucket = api_costs_by_bucket(calls, observation.observed_at);
    let mut descriptors = BTreeMap::<ObservedProjectKey, ProjectDisplayLabel>::new();
    let mut buckets = Vec::with_capacity(observation.half_hour_buckets.len());
    let mut invalid_thread_groups = 0_usize;

    observation
        .half_hour_buckets
        .sort_by_key(|bucket| bucket.starts_at);
    for bucket in &observation.half_hour_buckets {
        buckets.push(materialize_bucket(
            bucket,
            redaction_profile,
            api_by_bucket.get(&bucket.starts_at),
            &mut descriptors,
            &mut invalid_thread_groups,
        )?);
    }

    let (session_digests, missing_event_identities, invalid_digest_threads) =
        materialize_session_digests(
            calls,
            &observation.half_hour_buckets,
            observation.observed_at,
            scan_complete,
        )?;
    invalid_thread_groups = invalid_thread_groups.saturating_add(invalid_digest_threads);
    let project_descriptors = project_descriptors_with_git_evidence_using(
        descriptors,
        resolved_descriptor_paths(tasks, &observation),
        git,
    );

    Ok(MaterializedSourceObservation {
        project_descriptors,
        buckets,
        session_digests,
        project_normalization: normalization,
        invalid_thread_groups,
        missing_event_identities,
    })
}

/// Materializes the exact additive calls belonging to `requested_thread`.
/// Lineage/project attribution is reused from the same history builder as the
/// aggregate exporter, then stripped down to opaque identifiers and metrics.
#[allow(clippy::too_many_arguments)]
pub fn materialize_session_facts(
    identity: &SourceIdentity,
    requested_thread: &ThreadId,
    retention_days: u16,
    observed_at: UtcTimestamp,
    tasks: &[TaskRecord],
    turns: &[TurnRecord],
    interactions: &[AgentInteraction],
    calls: &[UsageCall],
    collection_partial_reasons: &[String],
) -> io::Result<MaterializedSessionFacts> {
    let observation =
        HistoryObservation::from_sources_with_tasks_turns_and_interactions_and_coverage(
            observed_at,
            calls,
            tasks,
            turns,
            interactions,
            &[],
            collection_partial_reasons,
            None,
        );
    let observation = source_normalized_observation(identity, tasks, &observation);
    materialize_session_facts_from_normalized_observation(
        requested_thread,
        retention_days,
        observed_at,
        &observation,
        calls,
        collection_partial_reasons,
    )
}

/// Caller-defined envelope for building a complete fact inventory. The byte
/// measure is deliberately supplied by the consumer so construction can use
/// the exact frozen/wire representation without coupling source normalization
/// to a transport format.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SessionFactMaterializationLimits {
    pub maximum_records: usize,
    pub initial_serialized_bytes: usize,
    pub maximum_record_serialized_bytes: usize,
    pub maximum_serialized_bytes: usize,
}

impl SessionFactMaterializationLimits {
    fn unbounded() -> Self {
        Self {
            maximum_records: usize::MAX,
            initial_serialized_bytes: 0,
            maximum_record_serialized_bytes: usize::MAX,
            maximum_serialized_bytes: usize::MAX,
        }
    }

    fn validate(self) -> io::Result<()> {
        if self.maximum_records == 0
            || self.maximum_record_serialized_bytes == 0
            || self.maximum_serialized_bytes == 0
            || self.initial_serialized_bytes > self.maximum_serialized_bytes
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "session fact materialization limits are invalid",
            ));
        }
        Ok(())
    }
}

#[derive(Debug)]
struct SessionFactInventoryLimitExceeded;

impl std::fmt::Display for SessionFactInventoryLimitExceeded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("session fact inventory exceeds its complete-batch limit")
    }
}

impl std::error::Error for SessionFactInventoryLimitExceeded {}

pub(crate) fn is_session_fact_inventory_limit_error(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|source| source.is::<SessionFactInventoryLimitExceeded>())
}

fn session_fact_inventory_limit_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        SessionFactInventoryLimitExceeded,
    )
}

/// Materializes one physical thread from the exact source-normalized
/// observation used to validate its digest proof.
pub(crate) fn materialize_session_facts_from_normalized_observation(
    requested_thread: &ThreadId,
    retention_days: u16,
    observed_at: UtcTimestamp,
    normalized_observation: &HistoryObservation,
    calls: &[UsageCall],
    collection_partial_reasons: &[String],
) -> io::Result<MaterializedSessionFacts> {
    materialize_session_facts_from_normalized_observation_bounded(
        requested_thread,
        retention_days,
        observed_at,
        normalized_observation,
        calls,
        collection_partial_reasons,
        SessionFactMaterializationLimits::unbounded(),
        |_| Ok(0),
    )
}

/// Bounded variant used by complete local and remote fact snapshots. Unique
/// candidates are measured as they enter the map; conflicting identities
/// replace their previous measured size, so the running total always matches
/// the final deterministic winner set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn materialize_session_facts_from_normalized_observation_bounded<F>(
    requested_thread: &ThreadId,
    retention_days: u16,
    observed_at: UtcTimestamp,
    normalized_observation: &HistoryObservation,
    calls: &[UsageCall],
    collection_partial_reasons: &[String],
    limits: SessionFactMaterializationLimits,
    mut serialized_fact_bytes: F,
) -> io::Result<MaterializedSessionFacts>
where
    F: FnMut(&RemoteUsageEventFact) -> io::Result<usize>,
{
    limits.validate()?;
    if normalized_observation.observed_at != observed_at {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "normalized session-fact observation does not match its observation time",
        ));
    }
    let retention_start = observed_at
        .checked_sub_days(u64::from(retention_days))
        .unwrap_or(UtcTimestamp::MIN);

    let groups = crate::session_evidence::SessionFactAttribution::new(
        requested_thread,
        normalized_observation,
    )?;
    #[derive(Clone)]
    struct Candidate {
        semantic_hash: [u8; 32],
        fact: RemoteUsageEventFact,
        serialized_bytes: usize,
    }

    let revisions = crate::session_evidence::SessionMetricRevisions::current();
    let mut candidates = BTreeMap::<UsageEventId, Candidate>::new();
    let mut inventory_serialized_bytes = limits.initial_serialized_bytes;
    let mut missing_event_identities = 0_usize;
    let mut conflicting_event_identities = 0_usize;
    for call in calls.iter().filter(|call| {
        call.thread_id == requested_thread.as_str()
            && call.timestamp > retention_start
            && call.timestamp <= observed_at
    }) {
        let (fact, semantic_hash, identity_missing) = groups.fact(
            requested_thread,
            call,
            collection_partial_reasons,
            revisions,
        )?;
        let event_id = fact.event_id.clone();
        missing_event_identities =
            missing_event_identities.saturating_add(usize::from(identity_missing));
        let fact = remote_session_fact(fact)?;
        match candidates.get_mut(&event_id) {
            Some(existing) if existing.semantic_hash == semantic_hash => {}
            Some(existing) => {
                conflicting_event_identities = conflicting_event_identities.saturating_add(1);
                let mut winner = if semantic_hash < existing.semantic_hash {
                    Candidate {
                        semantic_hash,
                        fact,
                        serialized_bytes: 0,
                    }
                } else {
                    existing.clone()
                };
                winner.fact.exact_event_identity = false;
                let reasons = &mut winner.fact.metrics.partial_reasons;
                if !reasons
                    .iter()
                    .any(|reason| reason == CONFLICTING_EVENT_REASON)
                {
                    reasons.push(CONFLICTING_EVENT_REASON.to_owned());
                    reasons.sort_unstable();
                    reasons.truncate(MAX_EXPORTED_PARTIAL_REASONS);
                }
                winner.serialized_bytes = serialized_fact_bytes(&winner.fact)?;
                if winner.serialized_bytes > limits.maximum_record_serialized_bytes {
                    return Err(session_fact_inventory_limit_error());
                }
                inventory_serialized_bytes = inventory_serialized_bytes
                    .checked_sub(existing.serialized_bytes)
                    .and_then(|total| total.checked_add(winner.serialized_bytes))
                    .filter(|total| *total <= limits.maximum_serialized_bytes)
                    .ok_or_else(session_fact_inventory_limit_error)?;
                *existing = winner;
            }
            None => {
                if candidates.len() >= limits.maximum_records {
                    return Err(session_fact_inventory_limit_error());
                }
                let serialized_bytes = serialized_fact_bytes(&fact)?;
                if serialized_bytes > limits.maximum_record_serialized_bytes {
                    return Err(session_fact_inventory_limit_error());
                }
                inventory_serialized_bytes = inventory_serialized_bytes
                    .checked_add(serialized_bytes)
                    .filter(|total| *total <= limits.maximum_serialized_bytes)
                    .ok_or_else(session_fact_inventory_limit_error)?;
                candidates.insert(
                    event_id,
                    Candidate {
                        semantic_hash,
                        fact,
                        serialized_bytes,
                    },
                );
            }
        }
    }

    Ok(MaterializedSessionFacts {
        facts: candidates
            .into_values()
            .map(|candidate| candidate.fact)
            .collect(),
        missing_event_identities,
        conflicting_event_identities,
    })
}

/// Builds a path-free live replacement snapshot. Invalid row identities or
/// future/reversed timestamps are omitted and counted; malformed token totals
/// fail the whole snapshot so usage is never silently rewritten.
pub fn materialize_live_snapshot(
    identity: &SourceIdentity,
    redaction_profile: RedactionProfile,
    tasks: &[TaskRecord],
    turns: &[TurnRecord],
    captured_at: UtcTimestamp,
) -> io::Result<MaterializedLiveSnapshot> {
    let mut git = GitProjectEvidenceResolver::default();
    git.begin_collection();
    materialize_live_snapshot_with_git_resolver(
        identity,
        redaction_profile,
        tasks,
        turns,
        captured_at,
        &mut git,
    )
}

pub(crate) fn materialize_live_snapshot_with_git_resolver(
    identity: &SourceIdentity,
    redaction_profile: RedactionProfile,
    tasks: &[TaskRecord],
    turns: &[TurnRecord],
    captured_at: UtcTimestamp,
    git: &mut GitProjectEvidenceResolver,
) -> io::Result<MaterializedLiveSnapshot> {
    let mut descriptors = BTreeMap::<ObservedProjectKey, ProjectDisplayLabel>::new();
    let mut descriptor_paths = BTreeMap::<ObservedProjectKey, ResolvedProjectPath>::new();
    let mut live_tasks = BTreeMap::<ThreadId, RemoteLiveTask>::new();
    let mut dropped_tasks = 0_usize;
    for task in tasks {
        let Ok(thread_id) = ThreadId::from_str(&task.thread_id) else {
            dropped_tasks = dropped_tasks.saturating_add(1);
            continue;
        };
        let updated_at = task.updated_at.or(task.created_at).unwrap_or(captured_at);
        if updated_at > captured_at || task.created_at.is_some_and(|created| created > updated_at) {
            dropped_tasks = dropped_tasks.saturating_add(1);
            continue;
        }
        let resolved_project_path = task.cwd.as_ref().and_then(|path| {
            let ResolvedProjectPath::Path(path) = resolve_canonical_project_path(path) else {
                return None;
            };
            Some(path)
        });
        let observed_project_key = resolved_project_path
            .as_ref()
            .and_then(|path| ObservedProjectKey::from_canonical_path(identity, path).ok());
        if let Some(key) = observed_project_key.as_ref() {
            let path_label = task
                .cwd
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|label| label.to_string_lossy().into_owned());
            let label = sanitized_project_label(path_label.as_deref());
            descriptors
                .entry(key.clone())
                .and_modify(|existing| {
                    if label.as_str() < existing.as_str() {
                        *existing = label.clone();
                    }
                })
                .or_insert(label);
            if let Some(path) = resolved_project_path.as_ref() {
                merge_descriptor_path(&mut descriptor_paths, key, path.clone());
            }
        }
        let row = RemoteLiveTask {
            thread_id: thread_id.clone(),
            parent_thread_id: parse_optional_thread_id(task.parent_thread_id.as_deref()),
            observed_project_key,
            title_preview: (redaction_profile == RedactionProfile::PreviewEnabled)
                .then(|| sanitized_preview(Some(&task.title)))
                .flatten(),
            created_at: task.created_at,
            updated_at,
            status: task.status,
            token_usage: remote_token_usage(task.token_usage)?,
            turn_count: u32::try_from(task.turn_count).unwrap_or(u32::MAX),
        };
        if live_tasks.insert(thread_id, row).is_some() {
            dropped_tasks = dropped_tasks.saturating_add(1);
        }
    }

    let mut live_turns = BTreeMap::<(ThreadId, String), RemoteLiveTurn>::new();
    let mut dropped_turns = 0_usize;
    for turn in turns {
        let Ok(thread_id) = ThreadId::from_str(&turn.thread_id) else {
            dropped_turns = dropped_turns.saturating_add(1);
            continue;
        };
        if !live_tasks.contains_key(&thread_id) {
            dropped_turns = dropped_turns.saturating_add(1);
            continue;
        }
        let Some(turn_id) = sanitized_protocol_text_with_limit(Some(&turn.turn_id), 256) else {
            dropped_turns = dropped_turns.saturating_add(1);
            continue;
        };
        if turn.started_at.is_some_and(|started| started > captured_at)
            || turn
                .completed_at
                .is_some_and(|completed| completed > captured_at)
            || matches!((turn.started_at, turn.completed_at), (Some(started), Some(completed)) if completed < started)
        {
            dropped_turns = dropped_turns.saturating_add(1);
            continue;
        }
        let row = RemoteLiveTurn {
            thread_id: thread_id.clone(),
            turn_id: turn_id.clone(),
            model: sanitized_protocol_text_with_limit(turn.model.as_deref(), 256),
            reasoning_effort: sanitized_protocol_text_with_limit(
                turn.reasoning_effort.as_deref(),
                64,
            ),
            service_tier: sanitized_protocol_text_with_limit(turn.service_tier.as_deref(), 64),
            message_preview: (redaction_profile == RedactionProfile::PreviewEnabled)
                .then(|| sanitized_preview(turn.message_preview.as_deref()))
                .flatten(),
            started_at: turn.started_at,
            completed_at: turn.completed_at,
            status: turn.status,
            token_usage: remote_token_usage(turn.token_usage)?,
        };
        if live_turns.insert((thread_id, turn_id), row).is_some() {
            dropped_turns = dropped_turns.saturating_add(1);
        }
    }

    Ok(MaterializedLiveSnapshot {
        snapshot: RemoteLiveSnapshot {
            captured_at,
            tasks: live_tasks.into_values().collect(),
            turns: live_turns.into_values().collect(),
        },
        project_descriptors: project_descriptors_with_git_evidence_using(
            descriptors,
            descriptor_paths,
            git,
        ),
        dropped_tasks,
        dropped_turns,
    })
}

/// Replaces every legacy bucket project ID with a source-scoped opaque key.
///
/// A group's own task path wins. A descendant without a path may inherit the
/// nearest unambiguous parent path. Conflicting parent claims, cycles,
/// relative paths, missing paths, and failed canonicalization all resolve to
/// no project key. In particular, this function never leaves the old
/// enumerable `project-*` hash in a would-be remote record.
pub fn normalize_observation_project_keys(
    identity: &SourceIdentity,
    tasks: &[TaskRecord],
    observation: &mut HistoryObservation,
) -> SourceProjectNormalizationReport {
    let mut resolver = ProjectPathResolver::new(tasks, observation);
    let mut report = SourceProjectNormalizationReport::default();

    for bucket in &mut observation.half_hour_buckets {
        for group in &mut bucket.project_groups {
            let had_project_evidence = group.project_id.is_some() || group.project_label.is_some();
            // Never allow a legacy machine-local identity to survive an
            // attempted remote normalization.
            group.project_id = None;

            let Some(path) = resolver.resolve(&group.thread_id) else {
                if had_project_evidence {
                    report.groups_unresolved = report.groups_unresolved.saturating_add(1);
                }
                continue;
            };
            let Ok(project_key) = ObservedProjectKey::from_canonical_path(identity, &path) else {
                if had_project_evidence {
                    report.groups_unresolved = report.groups_unresolved.saturating_add(1);
                }
                continue;
            };
            group.project_id = Some(project_key.as_str().to_owned());
            report.observed_project_keys.insert(project_key);
            report.groups_rekeyed = report.groups_rekeyed.saturating_add(1);
        }
    }

    report
}

/// Rebuilds sanitized descriptors for a normalized local observation while
/// task cwd evidence is still available. Git probing is deliberately
/// best-effort: failure removes only the merge suggestion metadata and never
/// blocks usage registration.
pub(crate) fn local_project_descriptors_with_resolver(
    tasks: &[TaskRecord],
    observation: &HistoryObservation,
    git: &mut GitProjectEvidenceResolver,
) -> Vec<RemoteProjectDescriptor> {
    let mut descriptors = BTreeMap::<ObservedProjectKey, ProjectDisplayLabel>::new();
    for group in observation
        .half_hour_buckets
        .iter()
        .flat_map(|bucket| &bucket.project_groups)
    {
        let Some(key) = group
            .project_id
            .as_deref()
            .and_then(|value| ObservedProjectKey::from_str(value).ok())
        else {
            continue;
        };
        let label = sanitized_project_label(group.project_label.as_deref());
        descriptors
            .entry(key)
            .and_modify(|existing| {
                if label.as_str() < existing.as_str() {
                    *existing = label.clone();
                }
            })
            .or_insert(label);
    }
    project_descriptors_with_git_evidence_using(
        descriptors,
        resolved_descriptor_paths(tasks, observation),
        git,
    )
}

fn resolved_descriptor_paths(
    tasks: &[TaskRecord],
    observation: &HistoryObservation,
) -> BTreeMap<ObservedProjectKey, ResolvedProjectPath> {
    let mut resolver = ProjectPathResolver::new(tasks, observation);
    let mut paths = BTreeMap::new();
    for group in observation
        .half_hour_buckets
        .iter()
        .flat_map(|bucket| &bucket.project_groups)
    {
        let Some(key) = group
            .project_id
            .as_deref()
            .and_then(|value| ObservedProjectKey::from_str(value).ok())
        else {
            continue;
        };
        let resolved = resolver
            .resolve(&group.thread_id)
            .map_or(ResolvedProjectPath::Missing, ResolvedProjectPath::Path);
        match resolved {
            ResolvedProjectPath::Path(path) => merge_descriptor_path(&mut paths, &key, path),
            ResolvedProjectPath::Missing | ResolvedProjectPath::Ambiguous => {}
        }
    }
    paths
}

fn merge_descriptor_path(
    paths: &mut BTreeMap<ObservedProjectKey, ResolvedProjectPath>,
    key: &ObservedProjectKey,
    incoming: PathBuf,
) {
    use std::collections::btree_map::Entry;
    match paths.entry(key.clone()) {
        Entry::Vacant(entry) => {
            entry.insert(ResolvedProjectPath::Path(incoming));
        }
        Entry::Occupied(mut entry)
            if entry.get() != &ResolvedProjectPath::Path(incoming.clone()) =>
        {
            entry.insert(ResolvedProjectPath::Ambiguous);
        }
        Entry::Occupied(_) => {}
    }
}

fn project_descriptors_with_git_evidence_using(
    descriptors: BTreeMap<ObservedProjectKey, ProjectDisplayLabel>,
    descriptor_paths: BTreeMap<ObservedProjectKey, ResolvedProjectPath>,
    git: &mut GitProjectEvidenceResolver,
) -> Vec<RemoteProjectDescriptor> {
    descriptors
        .into_iter()
        .map(|(observed_project_key, display_label)| {
            let git_evidence = match descriptor_paths.get(&observed_project_key) {
                Some(ResolvedProjectPath::Path(path)) => git.inspect(path),
                Some(ResolvedProjectPath::Missing | ResolvedProjectPath::Ambiguous) | None => {
                    GitProjectEvidence::Unavailable
                }
            };
            let git_evidence = match git_evidence {
                GitProjectEvidence::Unavailable => RemoteGitRepositoryEvidence::Unavailable,
                GitProjectEvidence::ConfirmedNonRepository => {
                    RemoteGitRepositoryEvidence::ConfirmedNonRepository
                }
                GitProjectEvidence::Repository {
                    fingerprint,
                    repository_relative_workspace_root,
                } => RemoteGitRepositoryEvidence::Repository {
                    fingerprint,
                    repository_relative_workspace_root,
                },
            };
            RemoteProjectDescriptor {
                observed_project_key,
                display_label,
                git_evidence,
            }
        })
        .collect()
}

#[derive(Clone, Debug, Default)]
struct BucketApiCosts {
    total: ApiCostAccumulator,
    by_model: BTreeMap<(Option<String>, Option<String>), ApiCostAccumulator>,
}

fn api_costs_by_bucket(
    calls: &[UsageCall],
    observed_at: UtcTimestamp,
) -> BTreeMap<UtcTimestamp, BucketApiCosts> {
    let mut result = BTreeMap::<UtcTimestamp, BucketApiCosts>::new();
    for call in calls {
        if call.timestamp > observed_at {
            continue;
        }
        let Some(starts_at) = bucket_start(call.timestamp) else {
            continue;
        };
        let bucket = result.entry(starts_at).or_default();
        bucket.total.add_call(call);
        bucket
            .by_model
            .entry((call.model.clone(), call.service_tier.clone()))
            .or_default()
            .add_call(call);
    }
    result
}

fn materialize_bucket(
    bucket: &LocalHalfHourBucket,
    redaction_profile: RedactionProfile,
    api_costs: Option<&BucketApiCosts>,
    descriptors: &mut BTreeMap<ObservedProjectKey, ProjectDisplayLabel>,
    invalid_thread_groups: &mut usize,
) -> io::Result<RemoteUsageBucket> {
    let mut partial_reasons = normalized_partial_reasons(&bucket.partial_reasons);
    let mut model_groups = bucket
        .groups
        .iter()
        .map(|group| materialize_model_group(group, api_costs))
        .collect::<io::Result<Vec<_>>>()?;
    model_groups.sort_by(|left, right| {
        (left.model.as_deref(), left.service_tier.as_deref())
            .cmp(&(right.model.as_deref(), right.service_tier.as_deref()))
    });

    let mut project_groups = Vec::with_capacity(bucket.project_groups.len());
    for group in &bucket.project_groups {
        match materialize_project_group(group, redaction_profile, descriptors)? {
            Some(group) => project_groups.push(group),
            None => {
                *invalid_thread_groups = invalid_thread_groups.saturating_add(1);
                partial_reasons.insert(INVALID_THREAD_REASON.to_owned());
            }
        }
    }
    project_groups.sort_by(|left, right| {
        (
            left.observed_project_key
                .as_ref()
                .map(ObservedProjectKey::as_str),
            left.emitting_thread_id.as_str(),
            left.emitting_turn_id.as_deref(),
            left.parent_thread_id.as_ref().map(ThreadId::as_str),
            left.root_session_thread_id.as_ref().map(ThreadId::as_str),
            left.root_session_turn_id.as_deref(),
        )
            .cmp(&(
                right
                    .observed_project_key
                    .as_ref()
                    .map(ObservedProjectKey::as_str),
                right.emitting_thread_id.as_str(),
                right.emitting_turn_id.as_deref(),
                right.parent_thread_id.as_ref().map(ThreadId::as_str),
                right.root_session_thread_id.as_ref().map(ThreadId::as_str),
                right.root_session_turn_id.as_deref(),
            ))
    });

    let revisions = current_revisions();
    Ok(RemoteUsageBucket {
        starts_at: bucket.starts_at,
        ends_at: bucket.ends_at,
        sampled_at: bucket.sampled_at,
        token_usage: remote_token_usage(bucket.token_usage)?,
        estimated_cost_units: RemoteU128::new(bucket.estimated_cost_units),
        api_long_context_extra_cost_units: bucket
            .api_long_context_extra_cost_units
            .map(RemoteU128::new),
        long_context_usage_unknown: bucket.long_context_usage_unknown,
        api_equivalent_cost: remote_api_cost(
            api_costs.map_or_else(ApiCostAmount::default, |costs| costs.total.amount()),
        ),
        call_count: bucket.call_count,
        metric_revision: revisions.metric,
        estimator_revision: nonzero_revision(bucket.estimator_revision, "bucket estimator")?,
        project_breakdown_revision: nonzero_revision(
            bucket.project_breakdown_revision,
            "bucket project breakdown",
        )?,
        api_pricing_catalog_revision: nonzero_revision(
            bucket.api_pricing_catalog_revision,
            "bucket API pricing catalog",
        )?,
        model_groups,
        project_groups,
        partial_reasons: partial_reasons.into_iter().collect(),
    })
}

fn materialize_model_group(
    group: &LocalUsageGroup,
    api_costs: Option<&BucketApiCosts>,
) -> io::Result<RemoteModelUsageGroup> {
    let key = (group.model.clone(), group.service_tier.clone());
    let api_cost = api_costs
        .and_then(|costs| costs.by_model.get(&key))
        .map_or(group.api_equivalent_cost, ApiCostAccumulator::amount);
    Ok(RemoteModelUsageGroup {
        model: group.model.clone(),
        service_tier: group.service_tier.clone(),
        token_usage: remote_token_usage(group.token_usage)?,
        estimated_cost_units: RemoteU128::new(group.estimated_cost_units),
        api_long_context_extra_cost_units: group
            .api_long_context_extra_cost_units
            .map(RemoteU128::new),
        api_equivalent_cost: remote_api_cost(api_cost),
        call_count: group.call_count,
        used_model_fallback: group.used_model_fallback,
        used_token_breakdown_fallback: group.used_token_breakdown_fallback,
        used_long_context_pricing: group.used_long_context_pricing,
        used_long_context_detection_fallback: group.used_long_context_detection_fallback,
    })
}

fn materialize_project_group(
    group: &LocalProjectUsageGroup,
    redaction_profile: RedactionProfile,
    descriptors: &mut BTreeMap<ObservedProjectKey, ProjectDisplayLabel>,
) -> io::Result<Option<RemoteProjectUsageGroup>> {
    let Ok(emitting_thread_id) = ThreadId::from_str(&group.thread_id) else {
        return Ok(None);
    };
    let parent_thread_id = parse_optional_thread_id(group.parent_thread_id.as_deref());
    let root_session_thread_id = parse_optional_thread_id(group.session_thread_id.as_deref());
    let observed_project_key = group
        .project_id
        .as_deref()
        .and_then(|value| ObservedProjectKey::from_str(value).ok());
    if let Some(key) = observed_project_key.as_ref() {
        let label = sanitized_project_label(group.project_label.as_deref());
        descriptors
            .entry(key.clone())
            .and_modify(|existing| {
                if label.as_str() < existing.as_str() {
                    *existing = label.clone();
                }
            })
            .or_insert(label);
    }
    let (title_preview, message_preview) = if redaction_profile == RedactionProfile::Redacted {
        (None, None)
    } else {
        (
            sanitized_preview(group.title.as_deref()),
            sanitized_preview(group.message_preview.as_deref()),
        )
    };
    Ok(Some(RemoteProjectUsageGroup {
        observed_project_key,
        emitting_thread_id,
        emitting_turn_id: sanitized_protocol_text(group.turn_id.as_deref()),
        parent_thread_id,
        root_session_thread_id,
        root_session_turn_id: sanitized_protocol_text(group.session_turn_id.as_deref()),
        title_preview,
        message_preview,
        token_usage: remote_token_usage(group.token_usage)?,
        estimated_cost_units: RemoteU128::new(group.estimated_cost_units),
        api_long_context_extra_cost_units: group
            .api_long_context_extra_cost_units
            .map(RemoteU128::new),
        api_equivalent_cost: remote_api_cost(group.api_equivalent_cost),
        call_count: group.call_count,
    }))
}

fn parse_optional_thread_id(value: Option<&str>) -> Option<ThreadId> {
    value.and_then(|value| ThreadId::from_str(value).ok())
}

fn sanitized_project_label(value: Option<&str>) -> ProjectDisplayLabel {
    let sanitized = value
        .map(|value| {
            value
                .trim()
                .chars()
                .filter(|character| {
                    !character.is_control()
                        && !matches!(character, '\u{2028}' | '\u{2029}' | '/' | '\\')
                })
                .take(160)
                .collect::<String>()
        })
        .filter(|value| !value.is_empty() && !matches!(value.as_str(), "." | ".."))
        .unwrap_or_else(|| FALLBACK_PROJECT_LABEL.to_owned());
    ProjectDisplayLabel::from_str(&sanitized).unwrap_or_else(|_| {
        ProjectDisplayLabel::from_str(FALLBACK_PROJECT_LABEL)
            .expect("the built-in fallback project label is valid")
    })
}

fn sanitized_protocol_text(value: Option<&str>) -> Option<String> {
    sanitized_protocol_text_with_limit(value, 256)
}

fn sanitized_protocol_text_with_limit(value: Option<&str>, maximum_chars: usize) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .chars()
                .filter(|character| {
                    !character.is_control() && !matches!(character, '\u{2028}' | '\u{2029}')
                })
                .take(maximum_chars)
                .collect::<String>()
        })
        .filter(|value| !value.is_empty())
}

fn sanitized_preview(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .chars()
                .filter(|character| {
                    !character.is_control() && !matches!(character, '\u{2028}' | '\u{2029}')
                })
                .take(1_024)
                .collect::<String>()
        })
        .filter(|value| !value.is_empty())
}

fn nonzero_revision(value: u32, subject: &str) -> io::Result<NonZeroU32> {
    NonZeroU32::new(value).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{subject} revision must be nonzero"),
        )
    })
}

fn remote_token_usage(usage: TokenUsage) -> io::Result<RemoteTokenUsage> {
    let usage = validated_token_usage(usage)?;
    Ok(RemoteTokenUsage {
        unclassified_tokens: usage.unclassified(),
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        cache_write_input_tokens: usage.cache_write_input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_output_tokens: usage.reasoning_output_tokens,
        total_tokens: usage.total_tokens,
    })
}

fn remote_api_cost(cost: ApiCostAmount) -> RemoteApiCostAmount {
    RemoteApiCostAmount {
        minimum_pico_usd: RemoteU128::new(cost.minimum_pico_usd.value()),
        maximum_pico_usd: RemoteU128::new(cost.maximum_pico_usd.value()),
        observed_samples: cost.observed_samples,
        priced_samples: cost.priced_samples,
        observed_tokens: cost.observed_tokens,
        priced_tokens: cost.priced_tokens,
    }
}

fn remote_session_metrics(metrics: SessionUsageMetrics) -> io::Result<RemoteSessionUsageMetrics> {
    Ok(RemoteSessionUsageMetrics {
        token_usage: remote_token_usage(metrics.token_usage)?,
        estimated_cost_units: RemoteU128::new(metrics.estimated_cost_units),
        api_long_context_extra_cost_units: metrics
            .api_long_context_extra_cost_units
            .map(RemoteU128::new),
        api_equivalent_cost: remote_api_cost(metrics.api_equivalent_cost),
        call_count: metrics.call_count,
        metric_revision: nonzero_revision(metrics.metric_revision, "metric")?,
        estimator_revision: nonzero_revision(metrics.estimator_revision, "estimator")?,
        project_breakdown_revision: nonzero_revision(
            metrics.project_breakdown_revision,
            "project breakdown",
        )?,
        api_pricing_catalog_revision: nonzero_revision(
            metrics.api_pricing_catalog_revision,
            "pricing catalog",
        )?,
        partial_reasons: metrics.partial_reasons,
    })
}

fn remote_session_fact(
    fact: crate::session_evidence::ThreadEventFact,
) -> io::Result<RemoteUsageEventFact> {
    Ok(RemoteUsageEventFact {
        event_id: fact.event_id,
        occurred_at: fact.occurred_at,
        observed_project_key: fact.observed_project_key,
        emitting_thread_id: fact.emitting_thread_id,
        emitting_turn_id: fact.emitting_turn_id,
        parent_thread_id: fact.parent_thread_id,
        project_session_thread_id: fact.project_session_thread_id,
        root_session_thread_id: fact.root_session_thread_id,
        root_session_turn_id: fact.root_session_turn_id,
        model: fact.model,
        service_tier: fact.service_tier,
        digest_token_usage: remote_token_usage(fact.digest_token_usage)?,
        request_usage_exact: fact.request_usage_exact,
        exact_event_identity: fact.exact_event_identity,
        metrics: remote_session_metrics(fact.metrics)?,
    })
}

fn remote_session_digest(digest: ThreadDayDigest) -> io::Result<RemoteSessionDigest> {
    let fingerprint = |value: SessionDigestFingerprint| {
        RemoteSessionDigestFingerprint::from_str(value.as_str())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    };
    let metrics = digest.metrics;
    Ok(RemoteSessionDigest {
        thread_id: digest.thread_id,
        range_start: digest.range_start,
        range_end: digest.range_end,
        covered_through: digest.covered_through,
        fingerprint: fingerprint(digest.fingerprint)?,
        project_breakdown_fingerprint: fingerprint(digest.project_breakdown_fingerprint)?,
        event_count: digest.event_count,
        exact_event_identity: digest.exact_event_identity,
        coverage_complete: digest.coverage_complete,
        observed_project_keys: digest.observed_project_keys,
        metrics: remote_session_metrics(metrics)?,
    })
}

fn materialize_session_digests(
    calls: &[UsageCall],
    buckets: &[LocalHalfHourBucket],
    observed_at: UtcTimestamp,
    scan_complete: bool,
) -> io::Result<(Vec<RemoteSessionDigest>, usize, usize)> {
    let batch = materialize_session_digest_batch(calls, buckets, observed_at, scan_complete)?;
    if let Some(failure) = batch.failed_sessions.first() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, failure.clone()));
    }
    Ok((
        batch
            .digests
            .into_iter()
            .map(remote_session_digest)
            .collect::<io::Result<_>>()?,
        batch.missing_event_identities,
        batch.invalid_threads,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ResolvedProjectPath {
    Path(PathBuf),
    Missing,
    Ambiguous,
}

struct ProjectPathResolver {
    own_paths: HashMap<String, ResolvedProjectPath>,
    parents: HashMap<String, String>,
    ambiguous_parents: HashSet<String>,
    cache: HashMap<String, ResolvedProjectPath>,
}

impl ProjectPathResolver {
    fn new(tasks: &[TaskRecord], observation: &HistoryObservation) -> Self {
        let mut resolver = Self {
            own_paths: HashMap::new(),
            parents: HashMap::new(),
            ambiguous_parents: HashSet::new(),
            cache: HashMap::new(),
        };

        for task in tasks {
            let path = task
                .cwd
                .as_ref()
                .map(resolve_canonical_project_path)
                .unwrap_or(ResolvedProjectPath::Missing);
            merge_path_claim(&mut resolver.own_paths, &task.thread_id, path);
            if let Some(parent) = task.parent_thread_id.as_deref() {
                merge_parent_claim(
                    &mut resolver.parents,
                    &mut resolver.ambiguous_parents,
                    &task.thread_id,
                    parent,
                );
            }
        }

        for group in observation
            .half_hour_buckets
            .iter()
            .flat_map(|bucket| bucket.project_groups.iter())
        {
            if let Some(parent) = group.parent_thread_id.as_deref() {
                merge_parent_claim(
                    &mut resolver.parents,
                    &mut resolver.ambiguous_parents,
                    &group.thread_id,
                    parent,
                );
            }
        }
        resolver
    }

    fn resolve(&mut self, thread_id: &str) -> Option<PathBuf> {
        match self.resolve_inner(thread_id, &mut HashSet::new()) {
            ResolvedProjectPath::Path(path) => Some(path),
            ResolvedProjectPath::Missing | ResolvedProjectPath::Ambiguous => None,
        }
    }

    fn resolve_inner(
        &mut self,
        thread_id: &str,
        visiting: &mut HashSet<String>,
    ) -> ResolvedProjectPath {
        if let Some(cached) = self.cache.get(thread_id) {
            return cached.clone();
        }
        if self.ambiguous_parents.contains(thread_id) || !visiting.insert(thread_id.to_owned()) {
            return ResolvedProjectPath::Ambiguous;
        }

        let own = self
            .own_paths
            .get(thread_id)
            .cloned()
            .unwrap_or(ResolvedProjectPath::Missing);
        let resolved = match own {
            ResolvedProjectPath::Path(_) | ResolvedProjectPath::Ambiguous => own,
            ResolvedProjectPath::Missing => match self.parents.get(thread_id).cloned() {
                Some(parent) => self.resolve_inner(&parent, visiting),
                None => ResolvedProjectPath::Missing,
            },
        };
        visiting.remove(thread_id);
        self.cache.insert(thread_id.to_owned(), resolved.clone());
        resolved
    }
}

fn resolve_canonical_project_path(path: &PathBuf) -> ResolvedProjectPath {
    if !path.is_absolute() {
        return ResolvedProjectPath::Ambiguous;
    }
    match fs::canonicalize(path) {
        Ok(path) if path.is_absolute() => ResolvedProjectPath::Path(path),
        Ok(_) | Err(_) => ResolvedProjectPath::Ambiguous,
    }
}

fn merge_path_claim(
    paths: &mut HashMap<String, ResolvedProjectPath>,
    thread_id: &str,
    incoming: ResolvedProjectPath,
) {
    use std::collections::hash_map::Entry;
    match paths.entry(thread_id.to_owned()) {
        Entry::Vacant(entry) => {
            entry.insert(incoming);
        }
        Entry::Occupied(mut entry) if entry.get() != &incoming => {
            entry.insert(ResolvedProjectPath::Ambiguous);
        }
        Entry::Occupied(_) => {}
    }
}

fn merge_parent_claim(
    parents: &mut HashMap<String, String>,
    ambiguous: &mut HashSet<String>,
    child: &str,
    parent: &str,
) {
    if ambiguous.contains(child) {
        return;
    }
    match parents.get(child) {
        Some(existing) if existing != parent => {
            parents.remove(child);
            ambiguous.insert(child.to_owned());
        }
        Some(_) => {}
        None => {
            parents.insert(child.to_owned(), parent.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::time::{Duration, UtcTimestamp};
    use tempfile::tempdir;

    use super::*;
    use crate::api_cost::API_PRICING_CATALOG_REVISION;
    use crate::domain::{
        AgentInteractionKind, Confidence, Provenance, TaskStatus, TokenUsage, TurnStatus,
    };
    use crate::history::{
        HISTORY_ESTIMATOR_REVISION, HISTORY_PROJECT_BREAKDOWN_REVISION, LocalHalfHourBucket,
        LocalProjectUsageGroup,
    };
    use crate::source_identity::NodeId;

    fn identity(node: &str, secret: &str) -> SourceIdentity {
        SourceIdentity::from_test_parts(node.parse::<NodeId>().unwrap(), secret)
    }

    #[test]
    fn usage_digest_keeps_existing_hash_for_fractional_timestamp() {
        let timestamp = UtcTimestamp::parse_from_rfc3339("2026-08-30T01:02:03.12Z").unwrap();
        let tokens = TokenUsage {
            input_tokens: 12,
            cached_input_tokens: 3,
            cache_write_input_tokens: 2,
            output_tokens: 4,
            reasoning_output_tokens: 1,
            unclassified_tokens: 0,
            total_tokens: 16,
        };
        let hash = digest_event_semantic_hash_fields(
            "thread-a",
            timestamp,
            Some("turn-1"),
            Some("gpt-6.2-sol"),
            None,
            tokens,
            true,
        );

        assert_eq!(
            lower_hex(&hash),
            "eb8b20eddc7f5eacb973dddc8115ce22a11d94ffc813bac7b93ef1c16ab06227"
        );
    }

    fn task(thread_id: &str, parent: Option<&str>, cwd: Option<PathBuf>) -> TaskRecord {
        TaskRecord {
            thread_id: thread_id.to_owned(),
            parent_thread_id: parent.map(str::to_owned),
            archived: false,
            title: "task".to_owned(),
            cwd,
            source: Some("desktop".to_owned()),
            created_at: None,
            updated_at: None,
            status: TaskStatus::Completed,
            status_provenance: Provenance::LocalExact,
            status_confidence: Confidence::High,
            token_usage: TokenUsage::default(),
            turn_count: 0,
            estimated_output_speed_with_subagents: None,
            window_token_usage: TokenUsage::default(),
            local_token_share_percent: 0.0,
            estimated_quota_percent: 0.0,
            quota_confidence: Confidence::Unknown,
            api_equivalent_cost: None,
        }
    }

    fn observation(groups: Vec<LocalProjectUsageGroup>) -> HistoryObservation {
        let starts_at = UtcTimestamp::from_utc(2026, 8, 30, 12, 0, 0).unwrap();
        HistoryObservation {
            observed_at: starts_at + Duration::minutes(15),
            half_hour_buckets: vec![LocalHalfHourBucket {
                starts_at,
                ends_at: starts_at + Duration::minutes(15),
                sampled_at: starts_at + Duration::minutes(15),
                token_usage: TokenUsage::default(),
                estimated_cost_units: 0,
                api_long_context_extra_cost_units: Some(0),
                long_context_usage_unknown: false,
                estimator_revision: HISTORY_ESTIMATOR_REVISION,
                project_breakdown_revision: HISTORY_PROJECT_BREAKDOWN_REVISION,
                api_pricing_catalog_revision: API_PRICING_CATALOG_REVISION,
                call_count: 0,
                groups: Vec::new(),
                project_groups: groups,
                partial_reasons: Vec::new(),
            }],
            ..HistoryObservation::default()
        }
    }

    fn group(thread_id: &str, parent: Option<&str>) -> LocalProjectUsageGroup {
        LocalProjectUsageGroup {
            thread_id: thread_id.to_owned(),
            parent_thread_id: parent.map(str::to_owned),
            project_id: Some("project-legacy-enumerable".to_owned()),
            project_label: Some("project".to_owned()),
            ..LocalProjectUsageGroup::default()
        }
    }

    fn usage_call(
        timestamp: UtcTimestamp,
        event_id: Option<&str>,
        model: &str,
        total_tokens: u64,
    ) -> UsageCall {
        let output_tokens = total_tokens / 10;
        UsageCall {
            timestamp,
            thread_id: "root".to_owned(),
            turn_id: Some("turn-1".to_owned()),
            usage_event_id: event_id.map(str::to_owned),
            usage_event_identity_exact: event_id.is_some(),
            model: Some(model.to_owned()),
            service_tier: Some("standard".to_owned()),
            tokens: TokenUsage {
                unclassified_tokens: 0,
                input_tokens: total_tokens - output_tokens,
                cached_input_tokens: (total_tokens - output_tokens) / 4,
                cache_write_input_tokens: 0,
                output_tokens,
                reasoning_output_tokens: output_tokens / 2,
                total_tokens,
            },
            request_usage_exact: true,
        }
    }

    #[test]
    fn partial_token_evidence_preserves_known_detail_and_isolates_bad_sessions() {
        let at = UtcTimestamp::from_utc(2026, 9, 6, 12, 0, 0).unwrap();
        let good = usage_call(at, Some("known"), "gpt-5.6-luna", 100);
        let mut missing = usage_call(at, Some("missing"), "gpt-5.6-luna", 50);
        missing.tokens = TokenUsage {
            total_tokens: 50,
            ..Default::default()
        };
        missing.request_usage_exact = false;
        let evidence = materialize_local_session_digest_evidence(
            &[good.clone(), missing.clone()],
            &[],
            at + Duration::minutes(1),
            true,
        )
        .unwrap();
        assert!(evidence.scan_complete());
        let tokens = evidence.digests()[0].metrics.token_usage;
        assert_eq!(tokens.input_tokens, 90);
        assert_eq!(tokens.output_tokens, 10);
        assert_eq!(tokens.unclassified_tokens, 50);
        assert_eq!(tokens.total_tokens, 150);
        assert!(
            evidence.digests()[0]
                .metrics
                .partial_reasons
                .contains(&TOKEN_BREAKDOWN_REASON.to_owned())
        );

        let mut bad = good.clone();
        bad.thread_id = "broken".to_owned();
        bad.tokens.total_tokens = 101;
        let evidence = materialize_local_session_digest_evidence(
            &[good, missing, bad],
            &[],
            at + Duration::minutes(1),
            true,
        )
        .unwrap();
        assert_eq!(evidence.digest_count(), 1);
        assert_eq!(evidence.digests()[0].metrics.token_usage.total_tokens, 150);
        assert_eq!(evidence.failed_sessions().len(), 1);
        assert!(evidence.failed_sessions()[0].starts_with("broken/2026-09-06:"));
        assert!(
            !evidence.scan_complete(),
            "failed sessions cannot authorize deletion reconciliation"
        );
    }

    fn turn(thread_id: &str, message: &str, captured_at: UtcTimestamp) -> TurnRecord {
        TurnRecord {
            thread_id: thread_id.to_owned(),
            turn_id: "turn-1".to_owned(),
            model: Some("gpt-5.6-luna".to_owned()),
            reasoning_effort: Some("high".to_owned()),
            service_tier: Some("standard".to_owned()),
            message_preview: Some(message.to_owned()),
            started_at: Some(captured_at - Duration::minutes(2)),
            completed_at: Some(captured_at - Duration::minutes(1)),
            duration_ms: Some(60_000),
            estimated_output_speed: None,
            estimated_output_speed_with_subagents: None,
            status: TurnStatus::Completed,
            token_usage: TokenUsage::default(),
            window_token_usage: TokenUsage::default(),
            local_token_share_percent: 0.0,
            estimated_quota_percent: 0.0,
            quota_confidence: Confidence::Unknown,
            api_equivalent_cost: None,
        }
    }

    #[test]
    fn session_fact_request_is_physical_thread_scoped_but_preserves_root_turn_lineage() {
        let directory = tempdir().unwrap();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let observed_at = UtcTimestamp::from_utc(2026, 8, 30, 12, 0, 0).unwrap();
        let tasks = vec![
            task("root", None, Some(canonical)),
            task("child", Some("root"), None),
        ];
        let turns = vec![turn("root", "must never cross the wire", observed_at)];
        let interactions = vec![AgentInteraction {
            kind: AgentInteractionKind::SpawnStarted,
            parent_thread_id: "root".to_owned(),
            parent_turn_id: "turn-1".to_owned(),
            child_thread_id: "child".to_owned(),
            call_id: "spawn-child".to_owned(),
            requested_at: Some(observed_at - Duration::minutes(4)),
            occurred_at: Some(observed_at - Duration::minutes(3)),
            provenance: Provenance::LocalExact,
        }];
        let root_call = usage_call(
            observed_at - Duration::minutes(2),
            Some("native-root-event"),
            "gpt-5.6-luna",
            1_000,
        );
        let mut child_call = usage_call(
            observed_at - Duration::minutes(1),
            Some("native-child-event"),
            "gpt-5.6-luna",
            2_000,
        );
        child_call.thread_id = "child".to_owned();

        let materialized = materialize_session_facts(
            &identity("node-0123456789abcdef0123456789abcdef", &"99".repeat(32)),
            &ThreadId::from_str("child").unwrap(),
            35,
            observed_at,
            &tasks,
            &turns,
            &interactions,
            &[root_call, child_call],
            &[],
        )
        .unwrap();

        assert_eq!(materialized.facts.len(), 1);
        let fact = &materialized.facts[0];
        assert_eq!(fact.event_id.as_str(), "native-child-event");
        assert_eq!(fact.emitting_thread_id.as_str(), "child");
        assert_eq!(
            fact.parent_thread_id.as_ref().map(ThreadId::as_str),
            Some("root")
        );
        assert_eq!(fact.root_session_thread_id.as_str(), "root");
        assert_eq!(fact.root_session_turn_id.as_deref(), Some("turn-1"));
        assert_eq!(fact.emitting_turn_id.as_deref(), Some("turn-1"));
        assert_eq!(fact.metrics.token_usage.total_tokens, 2_000);
    }

    #[test]
    fn bounded_session_fact_materialization_stops_before_growing_past_limits() {
        let directory = tempdir().unwrap();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let observed_at = UtcTimestamp::from_utc(2026, 8, 30, 12, 0, 0).unwrap();
        let tasks = vec![task("root", None, Some(canonical))];
        let turns = vec![turn("root", "private prompt", observed_at)];
        let calls = vec![
            usage_call(
                observed_at - Duration::minutes(2),
                Some("native-event-1"),
                "gpt-5.6-luna",
                1_000,
            ),
            usage_call(
                observed_at - Duration::minutes(1),
                Some("native-event-2"),
                "gpt-5.6-luna",
                2_000,
            ),
        ];
        let observation =
            HistoryObservation::from_sources_with_tasks_turns_and_interactions_and_coverage(
                observed_at,
                &calls,
                &tasks,
                &turns,
                &[],
                &[],
                &[],
                None,
            );
        let identity = identity("node-0123456789abcdef0123456789abcdef", &"88".repeat(32));
        let observation = source_normalized_observation(&identity, &tasks, &observation);

        let mut measured = 0usize;
        let error = materialize_session_facts_from_normalized_observation_bounded(
            &ThreadId::from_str("root").unwrap(),
            35,
            observed_at,
            &observation,
            &calls,
            &[],
            SessionFactMaterializationLimits {
                maximum_records: 1,
                initial_serialized_bytes: 0,
                maximum_record_serialized_bytes: usize::MAX,
                maximum_serialized_bytes: usize::MAX,
            },
            |_| {
                measured += 1;
                Ok(1)
            },
        )
        .unwrap_err();
        assert!(is_session_fact_inventory_limit_error(&error));
        assert_eq!(measured, 1, "second unique fact must fail before measuring");

        let mut measured = 0usize;
        let error = materialize_session_facts_from_normalized_observation_bounded(
            &ThreadId::from_str("root").unwrap(),
            35,
            observed_at,
            &observation,
            &calls,
            &[],
            SessionFactMaterializationLimits {
                maximum_records: 2,
                initial_serialized_bytes: 4,
                maximum_record_serialized_bytes: 4,
                maximum_serialized_bytes: 8,
            },
            |_| {
                measured += 1;
                Ok(5)
            },
        )
        .unwrap_err();
        assert!(is_session_fact_inventory_limit_error(&error));
        assert_eq!(measured, 1, "oversized fact must stop at the first record");
    }

    #[test]
    fn local_digest_sidecar_collapses_root_and_subagent_without_content_or_paths() {
        let directory = tempdir().unwrap();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let observed_at = UtcTimestamp::from_utc(2026, 8, 30, 12, 0, 0).unwrap();
        let tasks = vec![
            task("root", None, Some(canonical)),
            task("child", Some("root"), None),
        ];
        let turns = vec![turn("root", "private root prompt", observed_at)];
        let interactions = vec![AgentInteraction {
            kind: AgentInteractionKind::SpawnStarted,
            parent_thread_id: "root".to_owned(),
            parent_turn_id: "turn-1".to_owned(),
            child_thread_id: "child".to_owned(),
            call_id: "spawn-child".to_owned(),
            requested_at: Some(observed_at - Duration::minutes(4)),
            occurred_at: Some(observed_at - Duration::minutes(3)),
            provenance: Provenance::LocalExact,
        }];
        let root_call = usage_call(
            observed_at - Duration::minutes(2),
            Some("native-root-event"),
            "gpt-5.6-luna",
            1_000,
        );
        let mut child_call = usage_call(
            observed_at - Duration::minutes(1),
            Some("native-child-event"),
            "gpt-5.6-luna",
            2_000,
        );
        child_call.thread_id = "child".to_owned();
        let calls = vec![root_call, child_call];
        let mut observation =
            HistoryObservation::from_sources_with_tasks_turns_and_interactions_and_coverage(
                observed_at,
                &calls,
                &tasks,
                &turns,
                &interactions,
                &[],
                &[],
                None,
            );
        let evidence = materialize_local_session_digest_evidence(
            &calls,
            &observation.half_hour_buckets,
            observed_at,
            true,
        )
        .unwrap();
        assert_eq!(evidence.digest_count(), 2);

        let identity = identity("node-0123456789abcdef0123456789abcdef", &"aa".repeat(32));
        normalize_observation_project_keys(&identity, &tasks, &mut observation);
        let digests = finalize_local_session_digests(&identity, &evidence, &observation).unwrap();
        assert_eq!(digests.len(), 2);
        assert_eq!(digests[0].replica().thread_id().as_str(), "child");
        assert_eq!(digests[1].replica().thread_id().as_str(), "root");
        assert_eq!(digests[0].metrics().token_usage.total_tokens, 2_000);
        assert_eq!(digests[1].metrics().token_usage.total_tokens, 1_000);
        assert_eq!(
            digests[0].observed_project_keys(),
            digests[1].observed_project_keys()
        );
        assert!(
            digests
                .iter()
                .all(|digest| !digest.observed_project_keys().is_empty())
        );
        let (wire, missing, invalid) =
            materialize_session_digests(&calls, &observation.half_hour_buckets, observed_at, true)
                .unwrap();
        assert_eq!((missing, invalid, wire.len()), (0, 0, digests.len()));
        for (wire, local) in wire.into_iter().zip(&digests) {
            assert_eq!(wire.thread_id, *local.replica().thread_id());
            assert_eq!(wire.fingerprint.as_str(), local.fingerprint().as_str());
            assert_eq!(
                wire.project_breakdown_fingerprint.as_str(),
                local.project_breakdown_fingerprint().as_str()
            );
            assert_eq!(wire.observed_project_keys, local.observed_project_keys());
            assert_eq!(
                crate::remote_domain_mapping::local_session_usage_metrics(wire.metrics),
                *local.metrics()
            );
        }
        let debug = format!("{evidence:?}");
        assert!(!debug.contains("private root prompt"));
        assert!(!debug.contains(directory.path().to_string_lossy().as_ref()));
    }

    fn observed_usage(
        observed_at: UtcTimestamp,
        calls: &[UsageCall],
        tasks: &[TaskRecord],
        coverage_starts_at: UtcTimestamp,
    ) -> HistoryObservation {
        HistoryObservation::from_sources_with_tasks_and_coverage(
            observed_at,
            calls,
            tasks,
            &[],
            &[],
            Some(coverage_starts_at),
        )
    }

    fn prepare_git_evidence_fixture(repository: &std::path::Path, workspace: &std::path::Path) {
        // Keep real Git discovery/configuration coverage in fixture setup.
        // Replay those exact bytes for materialization assertions so OS spawn
        // scheduling is not confused with a failure of redaction or caching.
        for (cwd, arguments, filename) in [
            (
                workspace,
                vec!["rev-parse", "--show-toplevel"],
                ".test-git-root",
            ),
            (
                repository,
                vec!["rev-parse", "--show-toplevel"],
                ".test-git-root",
            ),
            (
                repository,
                vec!["config", "--local", "--get", "remote.origin.url"],
                ".test-git-origin",
            ),
        ] {
            let output = std::process::Command::new("git")
                .args(arguments)
                .current_dir(cwd)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "real Git fixture preparation failed"
            );
            fs::write(cwd.join(filename), output.stdout).unwrap();
        }
    }

    fn recorded_git_resolver() -> GitProjectEvidenceResolver {
        fn runner(
            cwd: &std::path::Path,
            arguments: &[&str],
            _timeout: std::time::Duration,
        ) -> io::Result<Vec<u8>> {
            let filename = match arguments {
                ["rev-parse", "--show-toplevel"] => ".test-git-root",
                ["config", "--local", "--get", "remote.origin.url"] => ".test-git-origin",
                _ => panic!("unexpected Git operation in materialization fixture"),
            };
            fs::read(cwd.join(filename))
        }
        GitProjectEvidenceResolver::with_runner(runner)
    }

    #[test]
    fn rekeys_root_and_descendant_with_the_same_private_observed_key() {
        let directory = tempdir().unwrap();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let tasks = vec![
            task("root", None, Some(canonical.clone())),
            task("child", Some("root"), None),
        ];
        let mut observation = observation(vec![group("root", None), group("child", Some("root"))]);
        let identity = identity("node-0123456789abcdef0123456789abcdef", &"11".repeat(32));

        let report = normalize_observation_project_keys(&identity, &tasks, &mut observation);

        assert_eq!(report.groups_rekeyed, 2);
        assert_eq!(report.groups_unresolved, 0);
        assert_eq!(report.observed_project_keys.len(), 1);
        let root = observation.half_hour_buckets[0].project_groups[0]
            .project_id
            .as_deref()
            .unwrap();
        let child = observation.half_hour_buckets[0].project_groups[1]
            .project_id
            .as_deref()
            .unwrap();
        assert_eq!(root, child);
        assert!(root.starts_with("opk-hmac-sha256-v1-"));
        assert!(!root.contains("legacy"));
    }

    #[test]
    fn project_descriptors_export_only_fingerprinted_git_and_relative_workspace_evidence() {
        let directory = tempdir().unwrap();
        let repository = directory.path().join("repository");
        fs::create_dir(&repository).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&repository)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args([
                    "config",
                    "--local",
                    "remote.origin.url",
                    "https://user:private-token@GitHub.COM/OpenAI/codex.git?secret=value#private",
                ])
                .current_dir(&repository)
                .status()
                .unwrap()
                .success()
        );
        let workspace = repository.join("crates/core");
        fs::create_dir_all(&workspace).unwrap();
        let canonical_workspace = fs::canonicalize(&workspace).unwrap();
        let tasks = vec![task("root", None, Some(canonical_workspace.clone()))];
        let mut normalized_observation = observation(vec![group("root", None)]);
        let identity = identity("node-0123456789abcdef0123456789abcdef", &"12".repeat(32));
        normalize_observation_project_keys(&identity, &tasks, &mut normalized_observation);
        prepare_git_evidence_fixture(&repository, &workspace);
        let mut git = recorded_git_resolver();
        let descriptors =
            local_project_descriptors_with_resolver(&tasks, &normalized_observation, &mut git);
        assert_eq!(descriptors.len(), 1);
        let descriptor = &descriptors[0];
        assert!(descriptor.git_evidence.fingerprint().is_some());
        assert_eq!(
            descriptor.git_evidence.repository_relative_workspace_root(),
            Some("crates/core")
        );
        let encoded = serde_json::to_string(&descriptors).unwrap();
        assert!(!encoded.contains("GitHub"));
        assert!(!encoded.contains("private-token"));
        assert!(!encoded.contains("secret=value"));
        assert!(!encoded.contains(canonical_workspace.to_string_lossy().as_ref()));

        let canonical_repository = fs::canonicalize(&repository).unwrap();
        let root_tasks = vec![task("root", None, Some(canonical_repository))];
        let mut root_observation = observation(vec![group("root", None)]);
        normalize_observation_project_keys(&identity, &root_tasks, &mut root_observation);
        let root_descriptors =
            local_project_descriptors_with_resolver(&root_tasks, &root_observation, &mut git);
        assert_eq!(
            root_descriptors[0]
                .git_evidence
                .repository_relative_workspace_root(),
            Some(".")
        );
        assert_eq!(
            root_descriptors[0].git_evidence.fingerprint(),
            descriptor.git_evidence.fingerprint()
        );
    }

    #[test]
    fn live_and_aggregate_materialization_share_one_git_collection_cache() {
        let directory = tempdir().unwrap();
        let repository = directory.path().join("repository");
        fs::create_dir(&repository).unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&repository)
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("git")
                .args([
                    "config",
                    "--local",
                    "remote.origin.url",
                    "git@github.com:OpenAI/codex.git",
                ])
                .current_dir(&repository)
                .status()
                .unwrap()
                .success()
        );
        let canonical_repository = fs::canonicalize(&repository).unwrap();
        let tasks = vec![task("root", None, Some(canonical_repository))];
        let source_observation = observation(vec![group("root", None)]);
        let captured_at = source_observation.observed_at;
        let identity = identity("node-0123456789abcdef0123456789abcdef", &"13".repeat(32));
        prepare_git_evidence_fixture(&repository, &repository);
        let mut git = recorded_git_resolver();
        git.begin_collection();

        let live = materialize_live_snapshot_with_git_resolver(
            &identity,
            RedactionProfile::PreviewEnabled,
            &tasks,
            &[],
            captured_at,
            &mut git,
        )
        .unwrap();
        assert!(
            live.project_descriptors[0]
                .git_evidence
                .fingerprint()
                .is_some()
        );

        // If aggregate materialization created a second resolver or spawned
        // Git again, the repository would no longer be discoverable here.
        fs::rename(repository.join(".git"), repository.join(".git-hidden")).unwrap();
        fs::remove_file(repository.join(".test-git-root")).unwrap();
        fs::remove_file(repository.join(".test-git-origin")).unwrap();
        let aggregate = materialize_source_observation_with_git_resolver(
            &identity,
            RedactionProfile::PreviewEnabled,
            &tasks,
            &[],
            source_observation,
            true,
            &mut git,
        )
        .unwrap();
        assert_eq!(
            aggregate.project_descriptors[0].git_evidence.fingerprint(),
            live.project_descriptors[0].git_evidence.fingerprint()
        );
        assert_eq!(git.collection_stats().commands, 2);
        assert!(git.collection_stats().cache_hits > 0);
    }

    #[test]
    fn project_descriptors_keep_project_when_git_probe_times_out() {
        fn timed_out(
            _cwd: &std::path::Path,
            _arguments: &[&str],
            _timeout: std::time::Duration,
        ) -> io::Result<Vec<u8>> {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "controlled Git deadline",
            ))
        }
        let directory = tempdir().unwrap();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let tasks = vec![task("root", None, Some(canonical))];
        let mut source_observation = observation(vec![group("root", None)]);
        let identity = identity("node-0123456789abcdef0123456789abcdef", &"14".repeat(32));
        normalize_observation_project_keys(&identity, &tasks, &mut source_observation);
        let mut git = GitProjectEvidenceResolver::with_runner(timed_out);
        let descriptors =
            local_project_descriptors_with_resolver(&tasks, &source_observation, &mut git);
        assert_eq!(descriptors.len(), 1);
        assert_eq!(
            descriptors[0].git_evidence,
            crate::remote_protocol::RemoteGitRepositoryEvidence::Unavailable
        );
        assert_eq!(git.collection_stats().commands, 1);
    }

    #[test]
    fn source_secret_and_node_identity_both_scope_project_keys() {
        let directory = tempdir().unwrap();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let tasks = vec![task("root", None, Some(canonical))];
        let mut first = observation(vec![group("root", None)]);
        let mut second = first.clone();

        normalize_observation_project_keys(
            &identity("node-0123456789abcdef0123456789abcdef", &"11".repeat(32)),
            &tasks,
            &mut first,
        );
        normalize_observation_project_keys(
            &identity("node-fedcba9876543210fedcba9876543210", &"22".repeat(32)),
            &tasks,
            &mut second,
        );

        assert_ne!(
            first.half_hour_buckets[0].project_groups[0].project_id,
            second.half_hour_buckets[0].project_groups[0].project_id
        );
    }

    #[test]
    fn unresolved_or_ambiguous_lineage_never_exports_a_legacy_project_id() {
        let directory = tempdir().unwrap();
        let missing = directory.path().join("does-not-exist");
        let tasks = vec![
            task("missing", None, Some(missing)),
            task("cycle-a", Some("cycle-b"), None),
            task("cycle-b", Some("cycle-a"), None),
        ];
        let mut observation = observation(vec![
            group("missing", None),
            group("cycle-a", Some("cycle-b")),
            group("orphan", None),
        ]);

        let report = normalize_observation_project_keys(
            &identity("node-0123456789abcdef0123456789abcdef", &"33".repeat(32)),
            &tasks,
            &mut observation,
        );

        assert_eq!(report.groups_rekeyed, 0);
        assert_eq!(report.groups_unresolved, 3);
        assert!(report.observed_project_keys.is_empty());
        assert!(
            observation.half_hour_buckets[0]
                .project_groups
                .iter()
                .all(|group| group.project_id.is_none())
        );
    }

    #[test]
    fn conflicting_parent_claims_do_not_inherit_either_project() {
        let first = tempdir().unwrap();
        let second = tempdir().unwrap();
        let tasks = vec![
            task("first", None, Some(fs::canonicalize(first.path()).unwrap())),
            task(
                "second",
                None,
                Some(fs::canonicalize(second.path()).unwrap()),
            ),
            task("child", Some("first"), None),
        ];
        let mut child = group("child", Some("second"));
        child.project_label = Some("child".to_owned());
        let mut observation = observation(vec![child]);

        let report = normalize_observation_project_keys(
            &identity("node-0123456789abcdef0123456789abcdef", &"44".repeat(32)),
            &tasks,
            &mut observation,
        );

        assert_eq!(report.groups_unresolved, 1);
        assert!(
            observation.half_hour_buckets[0].project_groups[0]
                .project_id
                .is_none()
        );
    }

    #[test]
    fn copied_session_fingerprint_is_source_independent_but_project_keys_are_not() {
        let directory = tempdir().unwrap();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let tasks = vec![task("root", None, Some(canonical))];
        let day = UtcTimestamp::from_utc(2026, 8, 29, 0, 0, 0).unwrap();
        let calls = vec![
            usage_call(
                day + Duration::hours(1),
                Some("native-event-1"),
                "gpt-5.6-luna",
                1_000,
            ),
            usage_call(
                day + Duration::hours(2),
                Some("native-event-2"),
                "gpt-5.6-luna",
                2_000,
            ),
        ];
        let observed_at = day + Duration::hours(12);
        let observation = observed_usage(observed_at, &calls, &tasks, day);

        let first = materialize_source_observation(
            &identity("node-0123456789abcdef0123456789abcdef", &"55".repeat(32)),
            RedactionProfile::Redacted,
            &tasks,
            &calls,
            observation.clone(),
            true,
        )
        .unwrap();
        let second = materialize_source_observation(
            &identity("node-fedcba9876543210fedcba9876543210", &"66".repeat(32)),
            RedactionProfile::Redacted,
            &tasks,
            &calls.iter().cloned().rev().collect::<Vec<_>>(),
            observation,
            true,
        )
        .unwrap();

        assert_eq!(first.session_digests.len(), 1);
        assert_eq!(second.session_digests.len(), 1);
        assert_eq!(
            first.session_digests[0].fingerprint,
            second.session_digests[0].fingerprint
        );
        assert_eq!(
            first.session_digests[0].metrics,
            second.session_digests[0].metrics
        );
        assert_ne!(
            first.session_digests[0].observed_project_keys,
            second.session_digests[0].observed_project_keys
        );
    }

    #[test]
    fn duplicate_events_dedupe_and_conflicts_are_order_independent() {
        let day = UtcTimestamp::from_utc(2026, 8, 29, 0, 0, 0).unwrap();
        let base = usage_call(
            day + Duration::hours(1),
            Some("native-event-1"),
            "gpt-5.6-luna",
            1_000,
        );
        let buckets = observed_usage(
            day + Duration::hours(2),
            std::slice::from_ref(&base),
            &[],
            day,
        )
        .half_hour_buckets;
        let (deduped, _, _) = materialize_session_digests(
            &[base.clone(), base.clone()],
            &buckets,
            day + Duration::hours(2),
            true,
        )
        .unwrap();
        assert_eq!(deduped[0].event_count, 1);
        assert_eq!(deduped[0].metrics.call_count, 1);
        assert_eq!(deduped[0].metrics.token_usage.total_tokens, 1_000);

        let mut conflicting = base.clone();
        conflicting.tokens.input_tokens = 1_800;
        conflicting.tokens.cached_input_tokens = 450;
        conflicting.tokens.output_tokens = 200;
        conflicting.tokens.reasoning_output_tokens = 100;
        conflicting.tokens.total_tokens = 2_000;
        let forward = materialize_session_digests(
            &[base.clone(), conflicting.clone()],
            &buckets,
            day + Duration::hours(2),
            true,
        )
        .unwrap()
        .0;
        let reverse = materialize_session_digests(
            &[conflicting, base],
            &buckets,
            day + Duration::hours(2),
            true,
        )
        .unwrap()
        .0;
        assert_eq!(forward, reverse);
        assert_eq!(forward[0].event_count, 1);
        assert!(!forward[0].exact_event_identity);
        assert!(
            forward[0]
                .metrics
                .partial_reasons
                .iter()
                .any(|reason| reason == CONFLICTING_EVENT_REASON)
        );
    }

    #[test]
    fn digest_coverage_distinguishes_open_closed_and_incomplete_scans() {
        let directory = tempdir().unwrap();
        let tasks = vec![task(
            "root",
            None,
            Some(fs::canonicalize(directory.path()).unwrap()),
        )];
        let day = UtcTimestamp::from_utc(2026, 8, 29, 0, 0, 0).unwrap();
        let call = usage_call(
            day + Duration::hours(1),
            Some("native-event-1"),
            "gpt-5.6-luna",
            1_000,
        );
        let current_observed_at = day + Duration::hours(12) + Duration::minutes(5);
        let current_observation = observed_usage(
            current_observed_at,
            std::slice::from_ref(&call),
            &tasks,
            day,
        );
        let current = materialize_session_digests(
            std::slice::from_ref(&call),
            &current_observation.half_hour_buckets,
            current_observed_at,
            true,
        )
        .unwrap()
        .0;
        assert!(!current[0].coverage_complete);
        assert_eq!(current[0].covered_through, current_observed_at);
        assert!(
            current[0]
                .metrics
                .partial_reasons
                .iter()
                .any(|reason| reason == OPEN_RANGE_REASON)
        );

        let closed_observed_at = day + Duration::days(1) + Duration::hours(1);
        let closed_observation =
            observed_usage(closed_observed_at, std::slice::from_ref(&call), &tasks, day);
        let closed = materialize_session_digests(
            std::slice::from_ref(&call),
            &closed_observation.half_hour_buckets,
            closed_observed_at,
            true,
        )
        .unwrap()
        .0;
        assert!(closed[0].coverage_complete);
        assert_eq!(closed[0].covered_through, day + Duration::days(1));

        let incomplete = materialize_session_digests(
            &[call],
            &closed_observation.half_hour_buckets,
            closed_observed_at,
            false,
        )
        .unwrap()
        .0;
        assert!(!incomplete[0].coverage_complete);
        assert!(
            incomplete[0]
                .metrics
                .partial_reasons
                .iter()
                .any(|reason| reason == INCOMPLETE_SCAN_REASON)
        );
    }

    #[test]
    fn missing_event_identity_is_stable_and_explicitly_partial() {
        let day = UtcTimestamp::from_utc(2026, 8, 29, 0, 0, 0).unwrap();
        let call = usage_call(day + Duration::hours(1), None, "gpt-5.6-luna", 1_000);
        let observation = observed_usage(
            day + Duration::hours(2),
            std::slice::from_ref(&call),
            &[],
            day,
        );
        let first = materialize_session_digests(
            std::slice::from_ref(&call),
            &observation.half_hour_buckets,
            day + Duration::hours(2),
            true,
        )
        .unwrap();
        let second = materialize_session_digests(
            &[call],
            &observation.half_hour_buckets,
            day + Duration::hours(2),
            true,
        )
        .unwrap();

        assert_eq!(first.0[0].fingerprint, second.0[0].fingerprint);
        assert_eq!(first.1, 1);
        assert!(!first.0[0].exact_event_identity);
        assert!(
            first.0[0]
                .metrics
                .partial_reasons
                .iter()
                .any(|reason| reason == MISSING_EVENT_REASON)
        );
    }

    #[test]
    fn spark_api_population_remains_independent_from_codex_tokens() {
        let directory = tempdir().unwrap();
        let tasks = vec![task(
            "root",
            None,
            Some(fs::canonicalize(directory.path()).unwrap()),
        )];
        let day = UtcTimestamp::from_utc(2026, 8, 29, 0, 0, 0).unwrap();
        let call = usage_call(
            day + Duration::hours(1),
            Some("native-spark-event"),
            "gpt-5.3-codex-spark",
            1_000,
        );
        let observed_at = day + Duration::hours(2);
        let observation = observed_usage(observed_at, std::slice::from_ref(&call), &tasks, day);
        let materialized = materialize_source_observation(
            &identity("node-0123456789abcdef0123456789abcdef", &"77".repeat(32)),
            RedactionProfile::Redacted,
            &tasks,
            &[call],
            observation,
            true,
        )
        .unwrap();
        let call_bucket = materialized
            .buckets
            .iter()
            .find(|bucket| bucket.starts_at == day + Duration::hours(1))
            .unwrap();

        assert_eq!(call_bucket.token_usage.total_tokens, 0);
        assert_eq!(call_bucket.api_equivalent_cost.observed_tokens, 1_000);
        assert_eq!(call_bucket.call_count, 0);
        assert_eq!(
            materialized.session_digests[0]
                .metrics
                .token_usage
                .total_tokens,
            0
        );
        assert_eq!(
            materialized.session_digests[0]
                .metrics
                .api_equivalent_cost
                .observed_tokens,
            1_000
        );
    }

    #[test]
    fn live_snapshot_redacts_content_and_never_exports_absolute_paths() {
        let directory = tempdir().unwrap();
        let captured_at = UtcTimestamp::from_utc(2026, 8, 30, 12, 0, 0).unwrap();
        let mut root = task(
            "root",
            None,
            Some(fs::canonicalize(directory.path()).unwrap()),
        );
        root.title = "private prompt title".to_owned();
        root.created_at = Some(captured_at - Duration::hours(1));
        root.updated_at = Some(captured_at - Duration::minutes(1));
        let identity = identity("node-0123456789abcdef0123456789abcdef", &"88".repeat(32));
        let turn = turn("root", "private user message", captured_at);

        let redacted = materialize_live_snapshot(
            &identity,
            RedactionProfile::Redacted,
            std::slice::from_ref(&root),
            std::slice::from_ref(&turn),
            captured_at,
        )
        .unwrap();
        assert!(redacted.snapshot.tasks[0].title_preview.is_none());
        assert!(redacted.snapshot.turns[0].message_preview.is_none());
        assert!(
            redacted.snapshot.tasks[0]
                .observed_project_key
                .as_ref()
                .is_some_and(|key| key.as_str().starts_with("opk-hmac-sha256-v1-"))
        );
        let encoded =
            serde_json::to_string(&(&redacted.snapshot, &redacted.project_descriptors)).unwrap();
        assert!(!encoded.contains(&directory.path().to_string_lossy().into_owned()));
        assert!(!encoded.contains("private prompt"));
        assert!(!encoded.contains("private user"));

        let preview = materialize_live_snapshot(
            &identity,
            RedactionProfile::PreviewEnabled,
            &[root],
            &[turn],
            captured_at,
        )
        .unwrap();
        assert_eq!(
            preview.snapshot.tasks[0].title_preview.as_deref(),
            Some("private prompt title")
        );
        assert_eq!(
            preview.snapshot.turns[0].message_preview.as_deref(),
            Some("private user message")
        );
    }
}
