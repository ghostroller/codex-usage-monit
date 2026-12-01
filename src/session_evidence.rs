//! Content-free session evidence shared by local collection and the remote exporter.
use crate::api_cost::{ApiCostAccumulator, current_api_pricing_catalog_revision};
use crate::attribution::{estimate_call_weight, is_spark_model};
use crate::domain::{TokenUsage, UsageCall};
use crate::history::{
    HISTORY_METRIC_REVISION, HISTORY_PROJECT_BREAKDOWN_REVISION, HistoryObservation,
    LocalHalfHourBucket, LocalProjectUsageGroup, current_history_estimator_revision,
};
use crate::source_history::{
    FactDigestBinding, SessionDigestFingerprint, SessionUsageMetrics, SourceSessionDigest,
    UsageEventFact, UsageEventId,
};
use crate::source_identity::SourceIdentity;
use crate::source_model::{ObservedProjectKey, SessionReplicaKey, ThreadId};
use crate::time::{UtcDay, UtcTimestamp};
use crate::trace::{TraceFields, TraceOutcome, process_trace_log};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::str::FromStr;
const SESSION_DIGEST_DOMAIN: &[u8] = b"codex-usage-monit/session-digest/v1\0";
const PROJECT_BREAKDOWN_DIGEST_DOMAIN: &[u8] = b"codex-usage-monit/session-project-breakdown/v1\0";
const SESSION_DIGEST_PREFIX: &str = "session-digest-sha256-v1-";
pub(crate) const FALLBACK_PROJECT_LABEL: &str = "project";
pub(crate) const INVALID_THREAD_REASON: &str = "invalid_thread_id";
pub(crate) const MISSING_EVENT_REASON: &str = "usage_event_identity_missing";
pub(crate) const FALLBACK_EVENT_REASON: &str = "usage_event_identity_fallback";
pub(crate) const CONFLICTING_EVENT_REASON: &str = "usage_event_identity_conflict";
pub(crate) const INCOMPLETE_SCAN_REASON: &str = "rollout_scan_incomplete";
pub(crate) const OPEN_RANGE_REASON: &str = "session_range_open";
const COVERAGE_GAP_REASON: &str = "session_range_coverage_gap";
const EVENT_OUTSIDE_COVERAGE_REASON: &str = "digest_event_outside_coverage";
const PROJECT_ATTRIBUTION_REASON: &str = "project_attribution_unavailable";
pub(crate) const MODEL_FALLBACK_REASON: &str = "unpriced_model_rate_fallback";
pub(crate) const TOKEN_BREAKDOWN_REASON: &str = "token_breakdown_missing";
pub(crate) const LONG_CONTEXT_UNKNOWN_REASON: &str = "long_context_usage_unknown";
pub(crate) const REQUEST_USAGE_INEXACT_REASON: &str = "request_usage_not_exact";
pub(crate) const SUBAGENT_ATTRIBUTION_REASON: &str = "subagent_turn_attribution_unavailable";
pub(crate) const MAX_EXPORTED_PARTIAL_REASONS: usize = 128;
const SESSION_DIGEST_RETENTION_DAYS: u64 = 35;
const MAX_LOCAL_SESSION_DIGESTS: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThreadDayDigest {
    pub thread_id: ThreadId,
    pub range_start: UtcTimestamp,
    pub range_end: UtcTimestamp,
    pub covered_through: UtcTimestamp,
    pub fingerprint: SessionDigestFingerprint,
    pub project_breakdown_fingerprint: SessionDigestFingerprint,
    pub event_count: u64,
    pub exact_event_identity: bool,
    pub coverage_complete: bool,
    pub observed_project_keys: Vec<ObservedProjectKey>,
    pub metrics: SessionUsageMetrics,
}

/// Bounded, content-free digest sidecar produced while rollout calls are still
/// available. Project keys are finalized only after the local source identity
/// has normalized the observation; no call list, path, title, or message is
/// retained in this value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalSessionDigestEvidence {
    observed_at: UtcTimestamp,
    scan_complete: bool,
    digests: Vec<ThreadDayDigest>,
    failed_sessions: Vec<String>,
}

impl LocalSessionDigestEvidence {
    pub fn empty(observed_at: UtcTimestamp) -> Self {
        Self {
            observed_at,
            scan_complete: false,
            digests: Vec::new(),
            failed_sessions: Vec::new(),
        }
    }

    pub fn observed_at(&self) -> UtcTimestamp {
        self.observed_at
    }

    pub fn scan_complete(&self) -> bool {
        self.scan_complete
    }

    #[cfg(test)]
    pub(crate) fn digests(&self) -> &[ThreadDayDigest] {
        &self.digests
    }

    pub fn digest_count(&self) -> usize {
        self.digests.len()
    }

    pub fn failed_sessions(&self) -> &[String] {
        &self.failed_sessions
    }
}

/// Collapses retained usage calls into one digest per physical thread/UTC day
/// before the full rollout dataset is dropped. The input buckets may still
/// contain legacy local project IDs; [`finalize_local_session_digests`] replaces
/// that one attribution component after source-scoped normalization.
pub fn materialize_local_session_digest_evidence(
    calls: &[UsageCall],
    buckets: &[LocalHalfHourBucket],
    observed_at: UtcTimestamp,
    scan_complete: bool,
) -> io::Result<LocalSessionDigestEvidence> {
    let batch = materialize_session_digest_batch(calls, buckets, observed_at, scan_complete)?;
    let digests = batch.digests;
    if digests.len() > MAX_LOCAL_SESSION_DIGESTS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local session digest evidence exceeds its bounded record count",
        ));
    }
    Ok(LocalSessionDigestEvidence {
        observed_at,
        // A missing failed digest must never be reconciled as a tombstone.
        scan_complete: scan_complete && batch.failed_sessions.is_empty(),
        digests,
        failed_sessions: batch.failed_sessions,
    })
}

/// Binds a content-free digest sidecar to this source and to the project keys
/// in the already-normalized observation.
pub fn finalize_local_session_digests(
    identity: &SourceIdentity,
    evidence: &LocalSessionDigestEvidence,
    normalized_observation: &HistoryObservation,
) -> io::Result<Vec<SourceSessionDigest>> {
    if evidence.observed_at != normalized_observation.observed_at {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local session digest evidence does not match its observation time",
        ));
    }
    let mut digests = evidence.digests.clone();
    replace_digest_project_attribution(&mut digests, &normalized_observation.half_hour_buckets)?;
    digests
        .into_iter()
        .map(|digest| local_source_session_digest(identity, digest))
        .collect()
}

pub(crate) fn bucket_start(timestamp: UtcTimestamp) -> Option<UtcTimestamp> {
    let seconds = timestamp.timestamp().div_euclid(15 * 60) * 15 * 60;
    UtcTimestamp::from_timestamp(seconds, 0)
}

pub(crate) fn normalized_partial_reasons(reasons: &[String]) -> BTreeSet<String> {
    let mut normalized = BTreeSet::new();
    for reason in reasons {
        if normalized.len() == MAX_EXPORTED_PARTIAL_REASONS {
            break;
        }
        if valid_machine_code(reason) {
            normalized.insert(reason.clone());
        } else {
            normalized.insert("invalid_source_partial_reason".to_owned());
        }
    }
    normalized
}

fn valid_machine_code(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 160
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-' | b'.' | b':')
        })
}

#[derive(Clone, Copy, Debug)]
struct DigestEvent<'call> {
    semantic_hash: [u8; 32],
    call: &'call UsageCall,
}

#[derive(Clone, Debug, Default)]
struct SessionDigestAccumulator<'call> {
    events: HashMap<Cow<'call, str>, DigestEvent<'call>>,
    observed_project_keys: BTreeSet<ObservedProjectKey>,
    partial_reasons: BTreeSet<String>,
    exact_event_identity: bool,
}

struct DigestCoverage {
    covered_through: UtcTimestamp,
    complete: bool,
    partial_reasons: BTreeSet<String>,
}

#[derive(Default)]
pub(crate) struct SessionDigestBatch {
    pub digests: Vec<ThreadDayDigest>,
    pub missing_event_identities: usize,
    pub invalid_threads: usize,
    pub failed_sessions: Vec<String>,
}

pub(crate) fn materialize_session_digest_batch(
    calls: &[UsageCall],
    buckets: &[LocalHalfHourBucket],
    observed_at: UtcTimestamp,
    scan_complete: bool,
) -> io::Result<SessionDigestBatch> {
    let trace = process_trace_log();
    let bucket_trace = trace.span_with("source_export.session_digest.bucket_index", || {
        TraceFields::new().usize("buckets", buckets.len())
    });
    let retention_start = observed_at
        .checked_sub_days(SESSION_DIGEST_RETENTION_DAYS)
        .unwrap_or(UtcTimestamp::MIN);
    let mut project_keys = BTreeMap::<(ThreadId, UtcDay), BTreeSet<ObservedProjectKey>>::new();
    let mut bucket_partial_reasons = BTreeMap::<(ThreadId, UtcDay), BTreeSet<String>>::new();
    let mut project_breakdown_groups =
        BTreeMap::<(ThreadId, UtcDay), Vec<(UtcTimestamp, &LocalProjectUsageGroup)>>::new();
    for bucket in buckets {
        let day = bucket.starts_at.utc_date();
        let reasons = normalized_partial_reasons(&bucket.partial_reasons);
        for group in bucket
            .project_groups
            .iter()
            .filter(|group| group.call_count > 0)
        {
            let Ok(thread_id) = ThreadId::from_str(&group.thread_id) else {
                continue;
            };
            let key = (thread_id.clone(), day);
            project_breakdown_groups
                .entry(key.clone())
                .or_default()
                .push((bucket.starts_at, group));
            if let Some(project_key) = group
                .project_id
                .as_deref()
                .and_then(|value| ObservedProjectKey::from_str(value).ok())
            {
                project_keys
                    .entry(key.clone())
                    .or_default()
                    .insert(project_key);
            }
            bucket_partial_reasons
                .entry(key)
                .or_default()
                .extend(reasons.iter().cloned());
        }
    }
    bucket_trace.finish_with(TraceOutcome::Ok, || {
        TraceFields::new()
            .usize("projectKeys", project_keys.len())
            .usize("projectGroups", project_breakdown_groups.len())
    });

    let call_trace = trace.span_with("source_export.session_digest.call_index", || {
        TraceFields::new().usize("calls", calls.len())
    });
    let mut accumulators = HashMap::<(&str, UtcDay), SessionDigestAccumulator<'_>>::new();
    let mut valid_thread_ids = HashMap::<&str, bool>::new();
    let mut missing_event_identities = 0_usize;
    let mut invalid_threads = 0_usize;
    for call in calls {
        if call.timestamp > observed_at || call.timestamp < retention_start {
            continue;
        }
        let valid_thread_id = *valid_thread_ids
            .entry(call.thread_id.as_str())
            .or_insert_with(|| ThreadId::from_str(&call.thread_id).is_ok());
        if !valid_thread_id {
            invalid_threads = invalid_threads.saturating_add(1);
            continue;
        }
        let key = (call.thread_id.as_str(), call.timestamp.utc_date());
        let accumulator = accumulators
            .entry(key)
            .or_insert_with(|| SessionDigestAccumulator {
                exact_event_identity: true,
                ..SessionDigestAccumulator::default()
            });
        let semantic_hash = digest_event_semantic_hash(call);
        let parsed_event_id = call
            .usage_event_id
            .as_deref()
            .and_then(|value| UsageEventId::from_str(value).ok());
        let (event_id, exact_identity) = if parsed_event_id.is_some() {
            if !call.usage_event_identity_exact {
                accumulator
                    .partial_reasons
                    .insert(FALLBACK_EVENT_REASON.to_owned());
            }
            (
                Cow::Borrowed(
                    call.usage_event_id
                        .as_deref()
                        .expect("a parsed usage event ID came from this call"),
                ),
                call.usage_event_identity_exact,
            )
        } else {
            missing_event_identities = missing_event_identities.saturating_add(1);
            accumulator
                .partial_reasons
                .insert(MISSING_EVENT_REASON.to_owned());
            accumulator
                .partial_reasons
                .insert(FALLBACK_EVENT_REASON.to_owned());
            (
                Cow::Owned(format!(
                    "usage-derived-sha256-v1-{}",
                    lower_hex(&semantic_hash)
                )),
                false,
            )
        };
        accumulator.exact_event_identity &= exact_identity;

        match accumulator.events.get_mut(&event_id) {
            Some(existing) if existing.semantic_hash == semantic_hash => {}
            Some(existing) => {
                accumulator.exact_event_identity = false;
                accumulator
                    .partial_reasons
                    .insert(CONFLICTING_EVENT_REASON.to_owned());
                // The same supposedly stable ID cannot represent two events.
                // Keep one deterministic lower semantic hash so input order
                // cannot alter either totals or the replica fingerprint.
                if semantic_hash < existing.semantic_hash {
                    *existing = DigestEvent {
                        semantic_hash,
                        call,
                    };
                }
            }
            None => {
                accumulator.events.insert(
                    event_id,
                    DigestEvent {
                        semantic_hash,
                        call,
                    },
                );
            }
        }
    }
    call_trace.finish_with(TraceOutcome::Ok, || {
        TraceFields::new()
            .usize("accumulators", accumulators.len())
            .usize("missingEventIdentities", missing_event_identities)
            .usize("invalidThreads", invalid_threads)
    });

    let materialize_trace = trace.span_with("source_export.session_digest.materialize", || {
        TraceFields::new().usize("accumulators", accumulators.len())
    });
    let revisions = SessionMetricRevisions::current();
    let mut digests = Vec::with_capacity(accumulators.len());
    let mut failed_sessions = Vec::new();
    let mut coverage_by_day = BTreeMap::<UtcDay, DigestCoverage>::new();
    for ((thread_id, day), mut accumulator) in accumulators {
        if let Some(error) = accumulator
            .events
            .values()
            .find_map(|event| validated_token_usage(event.call.tokens).err())
        {
            failed_sessions.push(format!("{thread_id}/{day}: {error}"));
            continue;
        }
        let thread_id = ThreadId::from_str(thread_id)
            .expect("session digest accumulators contain validated thread IDs");
        let range_start = day.start();
        let range_end = range_start.checked_add_days(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "session digest day overflows")
        })?;
        let coverage = coverage_by_day.entry(day).or_insert_with(|| {
            digest_coverage(range_start, range_end, buckets, observed_at, scan_complete)
        });
        accumulator
            .partial_reasons
            .extend(coverage.partial_reasons.iter().cloned());
        if accumulator
            .events
            .values()
            .any(|event| event.call.timestamp > coverage.covered_through)
        {
            accumulator
                .partial_reasons
                .insert(EVENT_OUTSIDE_COVERAGE_REASON.to_owned());
        }
        if let Some(reasons) = bucket_partial_reasons.get(&(thread_id.clone(), day)) {
            accumulator.partial_reasons.extend(reasons.iter().cloned());
        }
        if let Some(keys) = project_keys.remove(&(thread_id.clone(), day)) {
            accumulator.observed_project_keys.extend(keys);
        }
        if accumulator.observed_project_keys.is_empty() {
            accumulator
                .partial_reasons
                .insert(PROJECT_ATTRIBUTION_REASON.to_owned());
        }

        let metrics = match revisions.measure(
            accumulator.events.values().map(|event| event.call),
            accumulator.partial_reasons,
        ) {
            Ok(metrics) => metrics,
            Err(error) => {
                failed_sessions.push(format!("{thread_id}/{day}: {error}"));
                continue;
            }
        };
        let fingerprint =
            digest_fingerprint(&thread_id, range_start, range_end, &accumulator.events)?;
        let project_breakdown_fingerprint = project_breakdown_fingerprint_from_groups(
            &thread_id,
            range_start,
            range_end,
            project_breakdown_groups
                .remove(&(thread_id.clone(), day))
                .unwrap_or_default(),
        )?;
        digests.push(ThreadDayDigest {
            thread_id,
            range_start,
            range_end,
            covered_through: coverage.covered_through,
            fingerprint,
            project_breakdown_fingerprint,
            event_count: metrics.call_count,
            exact_event_identity: accumulator.exact_event_identity,
            coverage_complete: coverage.complete,
            observed_project_keys: accumulator.observed_project_keys.into_iter().collect(),
            metrics,
        });
    }
    digests.sort_by(|left, right| {
        (left.thread_id.as_str(), left.range_start)
            .cmp(&(right.thread_id.as_str(), right.range_start))
    });
    materialize_trace.finish_with(TraceOutcome::Ok, || {
        TraceFields::new()
            .usize("digests", digests.len())
            .usize("coverageDays", coverage_by_day.len())
    });
    failed_sessions.sort();
    Ok(SessionDigestBatch {
        digests,
        missing_event_identities,
        invalid_threads,
        failed_sessions,
    })
}

fn replace_digest_project_attribution(
    digests: &mut [ThreadDayDigest],
    buckets: &[LocalHalfHourBucket],
) -> io::Result<()> {
    let mut project_keys = BTreeMap::<(ThreadId, UtcDay), BTreeSet<ObservedProjectKey>>::new();
    for bucket in buckets {
        let day = bucket.starts_at.utc_date();
        for group in bucket
            .project_groups
            .iter()
            .filter(|group| group.call_count > 0)
        {
            let (Ok(thread_id), Some(project_key)) = (
                ThreadId::from_str(&group.thread_id),
                group
                    .project_id
                    .as_deref()
                    .and_then(|value| ObservedProjectKey::from_str(value).ok()),
            ) else {
                continue;
            };
            project_keys
                .entry((thread_id, day))
                .or_default()
                .insert(project_key);
        }
    }

    for digest in digests {
        digest.observed_project_keys = project_keys
            .remove(&(digest.thread_id.clone(), digest.range_start.utc_date()))
            .unwrap_or_default()
            .into_iter()
            .collect();
        digest.project_breakdown_fingerprint = project_breakdown_fingerprint(
            &digest.thread_id,
            digest.range_start,
            digest.range_end,
            buckets,
        )?;
        let mut reasons = digest
            .metrics
            .partial_reasons
            .iter()
            .filter(|reason| reason.as_str() != PROJECT_ATTRIBUTION_REASON)
            .cloned()
            .collect::<BTreeSet<_>>();
        if digest.observed_project_keys.is_empty() {
            reasons.insert(PROJECT_ATTRIBUTION_REASON.to_owned());
        }
        digest.metrics.partial_reasons = reasons
            .into_iter()
            .take(MAX_EXPORTED_PARTIAL_REASONS)
            .collect();
    }
    Ok(())
}

fn local_source_session_digest(
    identity: &SourceIdentity,
    digest: ThreadDayDigest,
) -> io::Result<SourceSessionDigest> {
    SourceSessionDigest::new(
        SessionReplicaKey::new(identity.node_id().clone(), digest.thread_id),
        digest.range_start,
        digest.range_end,
        digest.covered_through,
        digest.fingerprint,
        digest.project_breakdown_fingerprint,
        digest.event_count,
        digest.exact_event_identity,
        digest.coverage_complete,
        digest.observed_project_keys,
        digest.metrics,
    )
}

fn digest_coverage(
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    buckets: &[LocalHalfHourBucket],
    observed_at: UtcTimestamp,
    scan_complete: bool,
) -> DigestCoverage {
    let target = observed_at.max(range_start).min(range_end);
    let by_start = buckets
        .iter()
        .filter(|bucket| bucket.starts_at >= range_start && bucket.starts_at < target)
        .map(|bucket| (bucket.starts_at, bucket))
        .collect::<BTreeMap<_, _>>();
    let mut covered_through = range_start;
    let mut partial_reasons = BTreeSet::new();
    while covered_through < target {
        let Some(bucket) = by_start.get(&covered_through) else {
            partial_reasons.insert(COVERAGE_GAP_REASON.to_owned());
            break;
        };
        if bucket
            .partial_reasons
            .iter()
            .any(|reason| is_hard_coverage_reason(reason))
        {
            partial_reasons.extend(normalized_partial_reasons(&bucket.partial_reasons));
            partial_reasons.insert(COVERAGE_GAP_REASON.to_owned());
            break;
        }
        let interval_end = bucket.ends_at.min(target);
        if interval_end <= covered_through {
            partial_reasons.insert(COVERAGE_GAP_REASON.to_owned());
            break;
        }
        covered_through = if target < bucket.ends_at {
            bucket.sampled_at.max(bucket.starts_at).min(interval_end)
        } else {
            interval_end
        };
    }
    if !scan_complete {
        partial_reasons.insert(INCOMPLETE_SCAN_REASON.to_owned());
    }
    if observed_at < range_end {
        partial_reasons.insert(OPEN_RANGE_REASON.to_owned());
    }
    let complete = scan_complete
        && target == range_end
        && covered_through == range_end
        && partial_reasons.is_empty();
    DigestCoverage {
        covered_through,
        complete,
        partial_reasons,
    }
}

fn is_hard_coverage_reason(reason: &str) -> bool {
    matches!(
        reason,
        "rollout_local_coverage_unverified"
            | "coverage_starts_within_local_bucket"
            | "rollout_scan_incomplete"
            | "rollout_scan_truncated"
            | "rollout_unreadable"
            | "rollout_lines_skipped"
            | "ambiguous_token_reset"
    )
}

pub(crate) fn digest_event_semantic_hash(call: &UsageCall) -> [u8; 32] {
    digest_event_semantic_hash_fields(
        &call.thread_id,
        call.timestamp,
        call.turn_id.as_deref(),
        call.model.as_deref(),
        call.service_tier.as_deref(),
        call.tokens,
        call.request_usage_exact,
    )
}

pub(crate) fn digest_event_semantic_hash_fields(
    thread_id: &str,
    timestamp: UtcTimestamp,
    turn_id: Option<&str>,
    model: Option<&str>,
    service_tier: Option<&str>,
    tokens: TokenUsage,
    request_usage_exact: bool,
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(SESSION_DIGEST_DOMAIN);
    digest_field(&mut digest, thread_id.as_bytes());
    digest_field(&mut digest, timestamp.to_rfc3339().as_bytes());
    digest_optional_field(&mut digest, canonical_digest_optional_text(turn_id));
    digest_optional_field(&mut digest, canonical_digest_optional_text(model));
    digest_optional_field(&mut digest, canonical_digest_optional_text(service_tier));
    for value in [
        tokens.input_tokens,
        tokens.cached_input_tokens,
        tokens.cache_write_input_tokens,
        tokens.output_tokens,
        tokens.reasoning_output_tokens,
        tokens.unclassified(),
        tokens.total_tokens,
    ] {
        digest.update(value.to_be_bytes());
    }
    digest.update([u8::from(request_usage_exact)]);
    digest.finalize().into()
}

fn canonical_digest_optional_text(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn digest_fingerprint(
    thread_id: &ThreadId,
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    events: &HashMap<Cow<'_, str>, DigestEvent<'_>>,
) -> io::Result<SessionDigestFingerprint> {
    let mut events = events
        .iter()
        .map(|(event_id, event)| (event_id.as_ref(), event.semantic_hash))
        .collect::<Vec<_>>();
    events.sort_unstable_by_key(|(event_id, _)| *event_id);
    let fingerprint = digest_fingerprint_value(thread_id, range_start, range_end, events);
    SessionDigestFingerprint::from_str(&fingerprint)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn digest_fingerprint_value<'a>(
    thread_id: &ThreadId,
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    events: impl IntoIterator<Item = (&'a str, [u8; 32])>,
) -> String {
    let mut digest = Sha256::new();
    digest.update(SESSION_DIGEST_DOMAIN);
    digest_field(&mut digest, thread_id.as_str().as_bytes());
    digest_field(&mut digest, range_start.to_rfc3339().as_bytes());
    digest_field(&mut digest, range_end.to_rfc3339().as_bytes());
    for (event_id, semantic_hash) in events {
        digest_field(&mut digest, event_id.as_bytes());
        digest.update(semantic_hash);
    }
    format!("{SESSION_DIGEST_PREFIX}{}", lower_hex(&digest.finalize()))
}

pub(crate) fn project_breakdown_fingerprint(
    thread_id: &ThreadId,
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    buckets: &[LocalHalfHourBucket],
) -> io::Result<SessionDigestFingerprint> {
    let groups = buckets
        .iter()
        .filter(|bucket| bucket.starts_at >= range_start && bucket.starts_at < range_end)
        .flat_map(|bucket| {
            bucket
                .project_groups
                .iter()
                .filter(|group| group.call_count > 0 && group.thread_id == thread_id.as_str())
                .map(move |group| (bucket.starts_at, group))
        })
        .collect::<Vec<_>>();
    project_breakdown_fingerprint_from_groups(thread_id, range_start, range_end, groups)
}

fn project_breakdown_fingerprint_from_groups<'a>(
    thread_id: &ThreadId,
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    groups: impl IntoIterator<Item = (UtcTimestamp, &'a LocalProjectUsageGroup)>,
) -> io::Result<SessionDigestFingerprint> {
    let fingerprint =
        project_breakdown_fingerprint_value(thread_id, range_start, range_end, groups);
    SessionDigestFingerprint::from_str(&fingerprint)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn project_breakdown_fingerprint_value<'a>(
    thread_id: &ThreadId,
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    groups: impl IntoIterator<Item = (UtcTimestamp, &'a LocalProjectUsageGroup)>,
) -> String {
    let mut groups = groups.into_iter().collect::<Vec<_>>();
    groups.sort_by(|(left_at, left), (right_at, right)| {
        left_at
            .cmp(right_at)
            .then_with(|| left.project_id.cmp(&right.project_id))
            .then_with(|| left.turn_id.cmp(&right.turn_id))
            .then_with(|| left.parent_thread_id.cmp(&right.parent_thread_id))
            .then_with(|| left.session_thread_id.cmp(&right.session_thread_id))
            .then_with(|| left.session_turn_id.cmp(&right.session_turn_id))
            .then_with(|| {
                left.token_usage
                    .input_tokens
                    .cmp(&right.token_usage.input_tokens)
            })
            .then_with(|| {
                left.token_usage
                    .cached_input_tokens
                    .cmp(&right.token_usage.cached_input_tokens)
            })
            .then_with(|| {
                left.token_usage
                    .cache_write_input_tokens
                    .cmp(&right.token_usage.cache_write_input_tokens)
            })
            .then_with(|| {
                left.token_usage
                    .output_tokens
                    .cmp(&right.token_usage.output_tokens)
            })
            .then_with(|| {
                left.token_usage
                    .reasoning_output_tokens
                    .cmp(&right.token_usage.reasoning_output_tokens)
            })
            .then_with(|| {
                left.token_usage
                    .total_tokens
                    .cmp(&right.token_usage.total_tokens)
            })
            .then_with(|| left.call_count.cmp(&right.call_count))
            .then_with(|| left.estimated_cost_units.cmp(&right.estimated_cost_units))
            .then_with(|| {
                left.api_long_context_extra_cost_units
                    .cmp(&right.api_long_context_extra_cost_units)
            })
            .then_with(|| {
                left.api_equivalent_cost
                    .minimum_pico_usd
                    .cmp(&right.api_equivalent_cost.minimum_pico_usd)
            })
            .then_with(|| {
                left.api_equivalent_cost
                    .maximum_pico_usd
                    .cmp(&right.api_equivalent_cost.maximum_pico_usd)
            })
            .then_with(|| {
                left.api_equivalent_cost
                    .observed_samples
                    .cmp(&right.api_equivalent_cost.observed_samples)
            })
            .then_with(|| {
                left.api_equivalent_cost
                    .priced_samples
                    .cmp(&right.api_equivalent_cost.priced_samples)
            })
            .then_with(|| {
                left.api_equivalent_cost
                    .observed_tokens
                    .cmp(&right.api_equivalent_cost.observed_tokens)
            })
            .then_with(|| {
                left.api_equivalent_cost
                    .priced_tokens
                    .cmp(&right.api_equivalent_cost.priced_tokens)
            })
    });

    let mut digest = Sha256::new();
    digest.update(PROJECT_BREAKDOWN_DIGEST_DOMAIN);
    digest_field(&mut digest, thread_id.as_str().as_bytes());
    digest_field(&mut digest, range_start.to_rfc3339().as_bytes());
    digest_field(&mut digest, range_end.to_rfc3339().as_bytes());
    for (starts_at, group) in groups {
        digest_field(&mut digest, starts_at.to_rfc3339().as_bytes());
        digest_optional_field(&mut digest, group.project_id.as_deref());
        digest_optional_field(&mut digest, group.turn_id.as_deref());
        digest_optional_field(&mut digest, group.parent_thread_id.as_deref());
        digest_optional_field(&mut digest, group.session_thread_id.as_deref());
        digest_optional_field(&mut digest, group.session_turn_id.as_deref());
        for value in [
            group.token_usage.input_tokens,
            group.token_usage.cached_input_tokens,
            group.token_usage.cache_write_input_tokens,
            group.token_usage.output_tokens,
            group.token_usage.reasoning_output_tokens,
            group.token_usage.total_tokens,
            group.call_count,
            group.api_equivalent_cost.observed_samples,
            group.api_equivalent_cost.priced_samples,
            group.api_equivalent_cost.observed_tokens,
            group.api_equivalent_cost.priced_tokens,
        ] {
            digest.update(value.to_be_bytes());
        }
        digest.update(group.estimated_cost_units.to_be_bytes());
        match group.api_long_context_extra_cost_units {
            Some(value) => {
                digest.update([1]);
                digest.update(value.to_be_bytes());
            }
            None => digest.update([0]),
        }
        digest.update(
            group
                .api_equivalent_cost
                .minimum_pico_usd
                .value()
                .to_be_bytes(),
        );
        digest.update(
            group
                .api_equivalent_cost
                .maximum_pico_usd
                .value()
                .to_be_bytes(),
        );
    }
    format!("{SESSION_DIGEST_PREFIX}{}", lower_hex(&digest.finalize()))
}

/// Independently proves that every advertised digest binding is represented
/// by the canonical event and project-breakdown inputs in `facts`.
///
/// Aggregate counters and a sender-provided binding are not sufficient: a
/// forged event model/timestamp or project attribution can preserve totals
/// while changing either canonical digest. This verifier deliberately calls
/// the same hash builders used by source-side digest materialization.
pub(crate) fn validate_fact_digest_bindings_against_facts(
    replica: &SessionReplicaKey,
    facts: &[&UsageEventFact],
    bindings: &[FactDigestBinding],
    retained_since: Option<UtcTimestamp>,
) -> io::Result<()> {
    let mut facts = facts.to_vec();
    facts.sort_by(|left, right| {
        left.occurred_at()
            .cmp(&right.occurred_at())
            .then_with(|| left.event_id().as_str().cmp(right.event_id().as_str()))
    });

    for binding in bindings {
        if retained_since.is_some_and(|cutoff| cutoff > binding.range_start()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fact digest fingerprint binding starts before retained evidence",
            ));
        }
        let first = facts.partition_point(|fact| fact.occurred_at() < binding.range_start());
        let last = facts.partition_point(|fact| fact.occurred_at() < binding.range_end());
        let range_facts = &facts[first..last];
        if range_facts.len() != usize::try_from(binding.event_count()).unwrap_or(usize::MAX) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fact digest fingerprint event count does not match its active facts",
            ));
        }

        for fact in range_facts {
            let metrics = fact.metrics();
            if metrics.metric_revision != binding.metric_revision()
                || metrics.estimator_revision != binding.estimator_revision()
                || metrics.project_breakdown_revision != binding.project_breakdown_revision()
                || metrics.api_pricing_catalog_revision != binding.api_pricing_catalog_revision()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "fact digest fingerprint inputs do not match their binding",
                ));
            }
        }
        let (event_fingerprint, project_fingerprint) = canonical_fact_fingerprint_values(
            replica,
            binding.range_start(),
            binding.range_end(),
            range_facts,
        )?;
        if event_fingerprint != binding.fingerprint().as_str() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "active fact event fingerprint does not match its validated digest",
            ));
        }

        if project_fingerprint != binding.project_breakdown_fingerprint().as_str() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "active fact project-breakdown fingerprint does not match its validated digest",
            ));
        }
    }
    Ok(())
}

fn canonical_fact_fingerprint_values(
    replica: &SessionReplicaKey,
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    facts: &[&UsageEventFact],
) -> io::Result<(String, String)> {
    let mut events = BTreeMap::<String, [u8; 32]>::new();
    let mut project_groups = BTreeMap::<
        (UtcTimestamp, Option<String>, Option<String>, Option<String>),
        LocalProjectUsageGroup,
    >::new();
    for fact in facts {
        let metrics = fact.metrics();
        if fact.replica() != replica || !fact.exact_event_identity() || metrics.call_count != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fact digest fingerprint requires exact single-call inputs",
            ));
        }

        let digest_tokens = fact.digest_token_usage();
        // Apply the same token-shape validation used before values enter the
        // wire protocol. Accounting metrics cannot substitute for these
        // values because excluded models may intentionally be zero.
        let _ = validated_token_usage(digest_tokens)?;
        let semantic_hash = digest_event_semantic_hash_fields(
            replica.thread_id().as_str(),
            fact.occurred_at(),
            fact.emitting_turn_id(),
            fact.model(),
            fact.service_tier(),
            digest_tokens,
            fact.request_usage_exact(),
        );
        if events
            .insert(fact.event_id().as_str().to_owned(), semantic_hash)
            .is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fact digest fingerprint contains a duplicate event identity",
            ));
        }

        let starts_at = bucket_start(fact.occurred_at()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "fact project fingerprint timestamp cannot be bucketed",
            )
        })?;
        let project_session_thread_id = fact
            .project_session_thread_id()
            .map(|thread_id| thread_id.as_str().to_owned());
        let key = (
            starts_at,
            fact.emitting_turn_id().map(str::to_owned),
            project_session_thread_id.clone(),
            fact.root_session_turn_id().map(str::to_owned),
        );
        let project_id = fact.observed_project_key().as_str().to_owned();
        let parent_thread_id = fact
            .parent_thread_id()
            .map(|thread_id| thread_id.as_str().to_owned());
        let group = project_groups
            .entry(key)
            .or_insert_with(|| LocalProjectUsageGroup {
                thread_id: replica.thread_id().as_str().to_owned(),
                turn_id: fact.emitting_turn_id().map(str::to_owned),
                parent_thread_id: parent_thread_id.clone(),
                session_thread_id: project_session_thread_id.clone(),
                session_turn_id: fact.root_session_turn_id().map(str::to_owned),
                project_id: Some(project_id.clone()),
                ..LocalProjectUsageGroup::default()
            });
        if group.project_id.as_deref() != Some(project_id.as_str())
            || group.parent_thread_id != parent_thread_id
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fact project fingerprint attribution is ambiguous within one group",
            ));
        }
        let long_context = metrics.api_long_context_extra_cost_units.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "fact project fingerprint is missing long-context input",
            )
        })?;
        group.token_usage.add_assign(metrics.token_usage);
        group.estimated_cost_units = group
            .estimated_cost_units
            .saturating_add(metrics.estimated_cost_units);
        group.api_long_context_extra_cost_units = Some(
            group
                .api_long_context_extra_cost_units
                .unwrap_or_default()
                .saturating_add(long_context),
        );
        group
            .api_equivalent_cost
            .add_assign(metrics.api_equivalent_cost);
        group.call_count = group.call_count.saturating_add(metrics.call_count);
    }

    let event_fingerprint = digest_fingerprint_value(
        replica.thread_id(),
        range_start,
        range_end,
        events
            .iter()
            .map(|(event_id, semantic_hash)| (event_id.as_str(), *semantic_hash)),
    );
    let project_fingerprint = project_breakdown_fingerprint_value(
        replica.thread_id(),
        range_start,
        range_end,
        project_groups
            .iter()
            .map(|((starts_at, _, _, _), group)| (*starts_at, group)),
    );
    Ok((event_fingerprint, project_fingerprint))
}

#[cfg(test)]
pub(crate) fn canonical_fact_fingerprints_for_test(
    replica: &SessionReplicaKey,
    range_start: UtcTimestamp,
    range_end: UtcTimestamp,
    facts: &[&UsageEventFact],
) -> io::Result<(SessionDigestFingerprint, SessionDigestFingerprint)> {
    let (event, project) =
        canonical_fact_fingerprint_values(replica, range_start, range_end, facts)?;
    Ok((
        SessionDigestFingerprint::from_str(&event)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        SessionDigestFingerprint::from_str(&project)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
    ))
}

fn digest_optional_field(digest: &mut Sha256, value: Option<&str>) {
    match value {
        Some(value) => {
            digest.update([1]);
            digest_field(digest, value.as_bytes());
        }
        None => digest.update([0]),
    }
}

fn digest_field(digest: &mut Sha256, value: &[u8]) {
    digest.update(u64::try_from(value.len()).unwrap_or(u64::MAX).to_be_bytes());
    digest.update(value);
}

pub(crate) fn lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

pub(crate) fn validated_token_usage(usage: TokenUsage) -> io::Result<TokenUsage> {
    if usage.cached_input_tokens > usage.input_tokens
        || usage.cache_write_input_tokens > usage.input_tokens
        || usage.reasoning_output_tokens > usage.output_tokens
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "token detail exceeds its containing input or output total",
        ));
    }
    if !usage.has_valid_breakdown() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "token total does not match its input/output breakdown",
        ));
    }
    Ok(TokenUsage {
        unclassified_tokens: usage.unclassified(),
        ..usage
    })
}

#[derive(Clone, Copy)]
pub(crate) struct SessionMetricRevisions {
    estimator: u32,
    api_pricing_catalog: u32,
}
impl SessionMetricRevisions {
    pub(crate) fn current() -> Self {
        Self {
            estimator: current_history_estimator_revision(),
            api_pricing_catalog: current_api_pricing_catalog_revision(),
        }
    }
    fn measure<'a>(
        self,
        calls: impl ExactSizeIterator<Item = &'a UsageCall>,
        mut partial_reasons: BTreeSet<String>,
    ) -> io::Result<SessionUsageMetrics> {
        let event_count = u64::try_from(calls.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "too many session digest events")
        })?;
        let mut token_usage = TokenUsage::default();
        let mut estimated_cost_units = 0_u128;
        let mut api_long_context_extra_cost_units = 0_u128;
        let mut api_cost = ApiCostAccumulator::default();
        for call in calls {
            api_cost.add_call(call);
            if is_spark_model(call.model.as_deref()) {
                continue;
            }
            token_usage.add_assign(call.tokens);
            let weight = estimate_call_weight(call);
            estimated_cost_units = estimated_cost_units.saturating_add(weight.units);
            api_long_context_extra_cost_units = api_long_context_extra_cost_units
                .saturating_add(weight.api_long_context_extra_units);
            if weight.used_model_fallback {
                partial_reasons.insert(MODEL_FALLBACK_REASON.to_owned());
            }
            if weight.used_token_breakdown_fallback {
                partial_reasons.insert(TOKEN_BREAKDOWN_REASON.to_owned());
            }
            if weight.used_long_context_detection_fallback {
                partial_reasons.insert(LONG_CONTEXT_UNKNOWN_REASON.to_owned());
            }
        }
        partial_reasons.extend(api_cost.summary().partial_reasons);
        Ok(SessionUsageMetrics {
            token_usage: validated_token_usage(token_usage)?,
            estimated_cost_units,
            api_long_context_extra_cost_units: Some(api_long_context_extra_cost_units),
            api_equivalent_cost: api_cost.amount(),
            call_count: event_count,
            metric_revision: HISTORY_METRIC_REVISION,
            estimator_revision: self.estimator,
            project_breakdown_revision: HISTORY_PROJECT_BREAKDOWN_REVISION,
            api_pricing_catalog_revision: self.api_pricing_catalog,
            partial_reasons: partial_reasons
                .into_iter()
                .take(MAX_EXPORTED_PARTIAL_REASONS)
                .collect(),
        })
    }
}

pub(crate) struct ThreadEventFact {
    pub event_id: UsageEventId,
    pub occurred_at: UtcTimestamp,
    pub observed_project_key: ObservedProjectKey,
    pub emitting_thread_id: ThreadId,
    pub emitting_turn_id: Option<String>,
    pub parent_thread_id: Option<ThreadId>,
    pub project_session_thread_id: Option<ThreadId>,
    pub root_session_thread_id: ThreadId,
    pub root_session_turn_id: Option<String>,
    pub model: Option<String>,
    pub service_tier: Option<String>,
    pub digest_token_usage: TokenUsage,
    pub request_usage_exact: bool,
    pub exact_event_identity: bool,
    pub metrics: SessionUsageMetrics,
}

pub(crate) struct SessionFactAttribution<'a> {
    groups: BTreeMap<(UtcTimestamp, String, Option<String>), &'a LocalProjectUsageGroup>,
}
impl<'a> SessionFactAttribution<'a> {
    pub(crate) fn new(
        requested_thread: &ThreadId,
        normalized_observation: &'a HistoryObservation,
    ) -> io::Result<Self> {
        let mut groups =
            BTreeMap::<(UtcTimestamp, String, Option<String>), &LocalProjectUsageGroup>::new();
        for bucket in &normalized_observation.half_hour_buckets {
            for group in bucket.project_groups.iter().filter(|group| {
                group.call_count > 0 && group.thread_id == requested_thread.as_str()
            }) {
                let key = (
                    bucket.starts_at,
                    group.thread_id.clone(),
                    normalized_lookup_text(group.turn_id.as_deref()),
                );
                if groups.insert(key, group).is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "session fact attribution is ambiguous for an emitting turn",
                    ));
                }
            }
        }

        Ok(Self { groups })
    }
    pub(crate) fn fact(
        &self,
        requested_thread: &ThreadId,
        call: &UsageCall,
        collection_partial_reasons: &[String],
        revisions: SessionMetricRevisions,
    ) -> io::Result<(ThreadEventFact, [u8; 32], bool)> {
        let starts_at = bucket_start(call.timestamp).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "session fact timestamp cannot be assigned to a local bucket",
            )
        })?;
        let lookup_turn = normalized_lookup_text(call.turn_id.as_deref());
        let group = self
            .groups
            .get(&(starts_at, call.thread_id.clone(), lookup_turn.clone()))
            .copied()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "session fact has no unambiguous project/lineage attribution",
                )
            })?;
        let observed_project_key = group
            .project_id
            .as_deref()
            .and_then(|value| ObservedProjectKey::from_str(value).ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "session fact has no source-scoped observed project key",
                )
            })?;

        let semantic_hash = digest_event_semantic_hash(call);
        let parsed_event_id = call
            .usage_event_id
            .as_deref()
            .and_then(|value| UsageEventId::from_str(value).ok());
        let event_identity_missing = parsed_event_id.is_none();
        let (event_id, exact_event_identity) = match parsed_event_id {
            Some(event_id) => (event_id, call.usage_event_identity_exact),
            None => (
                UsageEventId::from_str(&format!(
                    "usage-derived-sha256-v1-{}",
                    lower_hex(&semantic_hash)
                ))
                .expect("derived event IDs satisfy the bounded opaque grammar"),
                false,
            ),
        };

        let emitting_turn_id = strict_optional_protocol_text(
            call.turn_id.as_deref(),
            256,
            "session fact emitting turn ID",
        )?;
        let parent_thread_id = strict_optional_thread_id(
            group.parent_thread_id.as_deref(),
            "session fact parent thread ID",
        )?;
        let project_session_thread_id = strict_optional_thread_id(
            group.session_thread_id.as_deref(),
            "session fact project session thread ID",
        )?;
        let root_session_thread_id = project_session_thread_id
            .clone()
            .unwrap_or_else(|| requested_thread.clone());
        let root_session_turn_id = strict_optional_protocol_text(
            group.session_turn_id.as_deref(),
            256,
            "session fact root turn ID",
        )?;
        let model =
            strict_optional_protocol_text(call.model.as_deref(), 256, "session fact model")?;
        let service_tier = strict_optional_protocol_text(
            call.service_tier.as_deref(),
            64,
            "session fact service tier",
        )?;

        let mut partial_reasons = normalized_partial_reasons(collection_partial_reasons);
        if !exact_event_identity {
            partial_reasons.insert(FALLBACK_EVENT_REASON.to_owned());
        }
        if event_identity_missing {
            partial_reasons.insert(MISSING_EVENT_REASON.to_owned());
        }
        if !call.request_usage_exact {
            partial_reasons.insert(REQUEST_USAGE_INEXACT_REASON.to_owned());
        }
        if group.session_turn_id.is_none()
            && parent_thread_id.is_some()
            && root_session_thread_id != *requested_thread
        {
            partial_reasons.insert(SUBAGENT_ATTRIBUTION_REASON.to_owned());
        }

        let fact = ThreadEventFact {
            event_id,
            occurred_at: call.timestamp,
            observed_project_key,
            emitting_thread_id: requested_thread.clone(),
            emitting_turn_id,
            parent_thread_id,
            project_session_thread_id,
            root_session_thread_id,
            root_session_turn_id,
            model,
            service_tier,
            digest_token_usage: validated_token_usage(call.tokens)?,
            request_usage_exact: call.request_usage_exact,
            exact_event_identity,
            metrics: revisions.measure(std::iter::once(call), partial_reasons)?,
        };

        Ok((fact, semantic_hash, event_identity_missing))
    }
}

fn strict_optional_thread_id(value: Option<&str>, subject: &str) -> io::Result<Option<ThreadId>> {
    value
        .map(|value| {
            ThreadId::from_str(value.trim()).map_err(|error| {
                io::Error::new(io::ErrorKind::InvalidData, format!("{subject}: {error}"))
            })
        })
        .transpose()
}

fn normalized_lookup_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn strict_optional_protocol_text(
    value: Option<&str>,
    maximum_bytes: usize,
    subject: &str,
) -> io::Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty()
        || value.len() > maximum_bytes
        || value.chars().any(|character| {
            character.is_control()
                || matches!(
                    character,
                    '\u{061c}'
                        | '\u{200e}'
                        | '\u{200f}'
                        | '\u{202a}'..='\u{202e}'
                        | '\u{2028}'
                        | '\u{2029}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{subject} is not bounded protocol text"),
        ));
    }
    Ok(Some(value.to_owned()))
}
