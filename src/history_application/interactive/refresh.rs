//! Schedule interactive staging, history projection and recorder health as one delivery.
use super::{HISTORY_FLUSH_INTERVAL, TuiHistoryProjection, TuiHistoryStore};
use crate::domain::TaskRecord;
use crate::event_log::{EventLog, LogLevel};
#[cfg(test)]
use crate::history::HistoryData;
use crate::history::HistoryObservation;
use crate::history_application::{
    apply_runtime_write_metrics, merge_runtime_history_write_result, normalize_history_warnings,
};
use crate::history_query::HistorySourceSelection;
use crate::perf::{HistoryMetrics, PerfLog};
use crate::service::{RecorderStatusFile, default_status_file, read_recorder_status};
use crate::session_evidence::LocalSessionDigestEvidence;
use crate::source_history::LocalObservationWriteReport;
use crate::summary_report::history_view_since;
use crate::time::UtcTimestamp;
use crate::trace::{TraceFields, TraceOutcome, process_trace_log};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Clone, Debug, Default)]
pub(crate) struct RecorderHealth {
    pub(crate) status: Option<RecorderStatusFile>,
    pub(crate) error: Option<String>,
}

pub(crate) struct RemoteOverlays {
    pub(crate) remote_live: Result<Vec<crate::source_history::SourceRemoteLiveSnapshot>, String>,
    pub(crate) remote_overview_history:
        Result<crate::remote_overview::RemoteOverviewHistory, String>,
}

impl TuiHistoryStore {
    fn collect_remote_overlays(
        &mut self,
        now: UtcTimestamp,
        projection: Option<&TuiHistoryProjection>,
    ) -> RemoteOverlays {
        let remote_live = self.load_remote_live_states();
        let unified_seed = projection
            .filter(|projection| {
                matches!(projection.selection, HistorySourceSelection::AllIncluded)
            })
            .map(|projection| &projection.history);
        let remote_overview_history = self.load_remote_overview_history(unified_seed, now);
        RemoteOverlays {
            remote_live,
            remote_overview_history,
        }
    }

    /// Stages an observed local collection and reads both overlays in the same query request.
    pub(crate) fn collect_observed_delivery(
        &mut self,
        result: &crate::snapshot::CollectionResult,
        observation: &HistoryObservation,
        perf: &PerfLog,
        selection: &HistorySourceSelection,
    ) -> (TuiHistoryProjection, RecorderHealth, RemoteOverlays) {
        let now = result.snapshot.as_of;
        self.with_query_request(now, |store| {
            let (projection, recorder) = stage_and_load_history_selected(
                store,
                observation,
                &result.snapshot.tasks,
                &result.local_session_digests,
                now,
                perf,
                false,
                selection,
            );
            let overlays = store.collect_remote_overlays(now, Some(&projection));
            (projection, recorder, overlays)
        })
    }

    pub(crate) fn collect_delivery(
        &mut self,
        result: Option<&crate::snapshot::CollectionResult>,
        config: &crate::config::CollectConfig,
        selection: &HistorySourceSelection,
    ) -> (
        Option<(TuiHistoryProjection, RecorderHealth)>,
        RemoteOverlays,
    ) {
        if let Some(result) = result {
            let observation =
                crate::history_application::report_history_observation(result, config.offline);
            let (projection, recorder, overlays) =
                self.collect_observed_delivery(result, &observation, &config.perf_log, selection);
            return (Some((projection, recorder)), overlays);
        }
        let now = UtcTimestamp::now();
        self.with_query_request(now, |store| {
            let history = flush_or_reload_history_if_due(store, now, &config.perf_log, selection);
            let overlays = store
                .collect_remote_overlays(now, history.as_ref().map(|(projection, _)| projection));
            (history, overlays)
        })
    }

    pub(crate) fn publish_backfill(
        &mut self,
        backfill: crate::history_application::SummaryBackfillObservation,
        perf: &PerfLog,
        selection: &HistorySourceSelection,
    ) -> (TuiHistoryProjection, RecorderHealth) {
        let (mut projection, recorder) = stage_full_and_load_history_selected(
            self,
            &backfill.observation,
            &backfill.tasks,
            &backfill.local_session_digests,
            backfill.observed_at,
            perf,
            selection,
        );
        let attempt = crate::history_application::summary_backfill_attempt(
            &projection.history,
            backfill.observed_at,
            backfill.scan_complete,
        );
        let marker = self.mark_summary_backfill_attempt(attempt.completed_at, attempt.complete);
        crate::history_application::apply_summary_backfill_marker(
            &mut projection.history,
            attempt,
            marker,
        );
        normalize_history_warnings(&mut projection.history);
        (projection, recorder)
    }
}

#[cfg(test)]
pub(crate) fn stage_and_load_history(
    store: &mut TuiHistoryStore,
    observation: &HistoryObservation,
    tasks: &[TaskRecord],
    evidence: &LocalSessionDigestEvidence,
    now: UtcTimestamp,
    perf_log: &PerfLog,
    force_flush: bool,
) -> (HistoryData, RecorderHealth) {
    let (projection, health) = stage_and_load_history_selected_with_mode(
        store,
        observation,
        tasks,
        evidence,
        now,
        perf_log,
        TuiHistoryStageMode::Incremental { force_flush },
        &HistorySourceSelection::AllIncluded,
    );
    (projection.history, health)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_and_load_history_selected(
    store: &mut TuiHistoryStore,
    observation: &HistoryObservation,
    tasks: &[TaskRecord],
    evidence: &LocalSessionDigestEvidence,
    now: UtcTimestamp,
    perf_log: &PerfLog,
    force_flush: bool,
    selection: &HistorySourceSelection,
) -> (TuiHistoryProjection, RecorderHealth) {
    stage_and_load_history_selected_with_mode(
        store,
        observation,
        tasks,
        evidence,
        now,
        perf_log,
        TuiHistoryStageMode::Incremental { force_flush },
        selection,
    )
}

pub(crate) fn stage_full_and_load_history_selected(
    store: &mut TuiHistoryStore,
    observation: &HistoryObservation,
    tasks: &[TaskRecord],
    evidence: &LocalSessionDigestEvidence,
    now: UtcTimestamp,
    perf_log: &PerfLog,
    selection: &HistorySourceSelection,
) -> (TuiHistoryProjection, RecorderHealth) {
    stage_and_load_history_selected_with_mode(
        store,
        observation,
        tasks,
        evidence,
        now,
        perf_log,
        TuiHistoryStageMode::Full,
        selection,
    )
}

#[derive(Clone, Copy)]
pub(crate) enum TuiHistoryStageMode {
    Incremental { force_flush: bool },
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TuiHistoryCacheEffect {
    Preserve,
    RebaseRevision,
    Invalidate,
}

pub(crate) fn tui_history_cache_effect(
    write_result: &io::Result<Option<LocalObservationWriteReport>>,
) -> TuiHistoryCacheEffect {
    match write_result {
        Ok(None) => TuiHistoryCacheEffect::Preserve,
        Err(_) => TuiHistoryCacheEffect::Invalidate,
        Ok(Some(report)) => {
            let shards_written = report
                .account
                .shards_written
                .saturating_add(report.buckets.shards_written)
                .saturating_add(report.weekly.shards_written)
                .saturating_add(report.session_digests.shards_written)
                .saturating_add(report.garbage_collection.shards_pruned);
            if shards_written == 0 && report.garbage_collection.warning.is_none() {
                TuiHistoryCacheEffect::RebaseRevision
            } else {
                TuiHistoryCacheEffect::Invalidate
            }
        }
    }
}

fn append_tui_history_write_trace_fields(
    fields: TraceFields,
    write_result: &io::Result<Option<LocalObservationWriteReport>>,
) -> TraceFields {
    match write_result {
        Ok(Some(report)) => fields
            .label("writeBackend", "v2")
            .usize("accountShardsWritten", report.account.shards_written)
            .usize("accountShardsSkipped", report.account.shards_skipped)
            .usize("accountRecordCount", report.account_records)
            .usize("bucketShardsWritten", report.buckets.shards_written)
            .usize("bucketShardsSkipped", report.buckets.shards_skipped)
            .usize("bucketRecordCount", report.bucket_records)
            .usize("bucketTombstoneCount", report.bucket_tombstones)
            .usize("weeklyShardsWritten", report.weekly.shards_written)
            .usize("weeklyShardsSkipped", report.weekly.shards_skipped)
            .usize("weeklyRecordCount", report.weekly_records)
            .usize("weeklyTombstoneCount", report.weekly_tombstones)
            .usize("digestShardsWritten", report.session_digests.shards_written)
            .usize("digestShardsSkipped", report.session_digests.shards_skipped)
            .usize("digestRecordCount", report.session_digest_records)
            .usize("digestTombstoneCount", report.session_digest_tombstones)
            .usize(
                "garbageCollectionShardsPruned",
                report.garbage_collection.shards_pruned,
            ),
        Ok(None) => fields.label("writeBackend", "none"),
        Err(_) => fields.label("writeBackend", "error"),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn stage_and_load_history_selected_with_mode(
    store: &mut TuiHistoryStore,
    observation: &HistoryObservation,
    tasks: &[TaskRecord],
    evidence: &LocalSessionDigestEvidence,
    now: UtcTimestamp,
    perf_log: &PerfLog,
    mode: TuiHistoryStageMode,
    selection: &HistorySourceSelection,
) -> (TuiHistoryProjection, RecorderHealth) {
    let trace = process_trace_log().span_with("history.stage_load", || {
        TraceFields::new()
            .label("mode", history_stage_mode_label(mode))
            .label("sourceScope", history_source_scope_label(selection))
            .usize("taskCount", tasks.len())
            .usize("bucketCount", observation.half_hour_buckets.len())
            .usize("weeklyPointCount", observation.weekly_local_points.len())
    });
    let total_started = Instant::now();
    let stage_started = Instant::now();
    match mode {
        TuiHistoryStageMode::Incremental { .. } => {
            store.stage_collection(observation, tasks, evidence);
        }
        TuiHistoryStageMode::Full => {
            store.stage_full_collection(observation, tasks, evidence);
        }
    }
    let stage_elapsed = stage_started.elapsed();
    let record_started = Instant::now();
    let since = history_view_since(now);
    let write_result = match mode {
        TuiHistoryStageMode::Full => store.flush_staged_reconcile(since, now),
        TuiHistoryStageMode::Incremental { force_flush: true } => store.flush_staged(),
        TuiHistoryStageMode::Incremental { force_flush: false } => {
            store.flush_staged_if_due(HISTORY_FLUSH_INTERVAL)
        }
    };
    let write_failed = write_result.is_err();
    let record_elapsed = record_started.elapsed();
    let load_started = Instant::now();
    let cache_effect = tui_history_cache_effect(&write_result);
    if cache_effect == TuiHistoryCacheEffect::Invalidate {
        store.invalidate_projection_cache();
    }
    let cached = match cache_effect {
        TuiHistoryCacheEffect::Preserve => store.cached_projection(selection, since, false),
        TuiHistoryCacheEffect::RebaseRevision => store.cached_projection(selection, since, true),
        TuiHistoryCacheEffect::Invalidate => None,
    };
    let cache_hit = cached.is_some();
    let mut projection =
        cached.unwrap_or_else(|| store.load_since_with_staged_selected(selection, since));
    let load_elapsed = load_started.elapsed();
    let mut metrics =
        HistoryMetrics::with_durations(total_started.elapsed(), record_elapsed, Some(load_elapsed));
    metrics.stage_us = u64::try_from(stage_elapsed.as_micros()).unwrap_or(u64::MAX);
    metrics.record_performed = match &write_result {
        Ok(report) => report.is_some(),
        Err(_) => true,
    };
    apply_runtime_write_metrics(&mut metrics, &write_result);
    metrics.quota_points = u64::try_from(projection.history.quota_points.len()).unwrap_or(u64::MAX);
    metrics.local_buckets =
        u64::try_from(projection.history.half_hour_buckets.len()).unwrap_or(u64::MAX);
    metrics.weekly_local_points =
        u64::try_from(projection.history.weekly_local_points.len()).unwrap_or(u64::MAX);
    merge_runtime_history_write_result(
        &mut projection.history,
        &write_result,
        "history persistence",
    );
    normalize_history_warnings(&mut projection.history);
    let record_performed = metrics.record_performed;
    if record_performed {
        perf_log.record_history(metrics);
    } else {
        perf_log.record_history_runtime(total_started.elapsed());
    }
    let recorder_health = load_recorder_health(store);
    let outcome = if write_failed || projection.query_error.is_some() {
        TraceOutcome::Partial
    } else {
        TraceOutcome::Ok
    };
    trace.finish_with(outcome, || {
        append_tui_history_write_trace_fields(
            TraceFields::new()
                .u64(
                    "stageUs",
                    u64::try_from(stage_elapsed.as_micros()).unwrap_or(u64::MAX),
                )
                .u64(
                    "recordUs",
                    u64::try_from(record_elapsed.as_micros()).unwrap_or(u64::MAX),
                )
                .u64(
                    "loadUs",
                    u64::try_from(load_elapsed.as_micros()).unwrap_or(u64::MAX),
                )
                .bool("recordPerformed", record_performed)
                .bool("readOnly", projection.history.read_only)
                .bool("writeFailed", write_failed)
                .bool("queryFailed", projection.query_error.is_some())
                .bool("projectionCacheHit", cache_hit)
                .usize("quotaPointCount", projection.history.quota_points.len())
                .usize("bucketCount", projection.history.half_hour_buckets.len())
                .usize(
                    "weeklyPointCount",
                    projection.history.weekly_local_points.len(),
                ),
            &write_result,
        )
    });
    (projection, recorder_health)
}

fn history_stage_mode_label(mode: TuiHistoryStageMode) -> &'static str {
    match mode {
        TuiHistoryStageMode::Incremental { force_flush: true } => "incremental_force_flush",
        TuiHistoryStageMode::Incremental { force_flush: false } => "incremental",
        TuiHistoryStageMode::Full => "full",
    }
}

pub(crate) fn history_source_scope_label(selection: &HistorySourceSelection) -> &'static str {
    match selection {
        HistorySourceSelection::AllIncluded => "all",
        HistorySourceSelection::Local(_) => "local",
        HistorySourceSelection::Remote(_) => "remote",
    }
}

pub(crate) fn flush_or_reload_history_if_due(
    store: &mut TuiHistoryStore,
    now: UtcTimestamp,
    perf_log: &PerfLog,
    selection: &HistorySourceSelection,
) -> Option<(TuiHistoryProjection, RecorderHealth)> {
    let total_started = Instant::now();
    let record_started = Instant::now();
    let write_result = store.flush_staged_if_due(HISTORY_FLUSH_INTERVAL);
    let record_elapsed = record_started.elapsed();
    let record_performed = match &write_result {
        Ok(report) => report.is_some(),
        Err(_) => true,
    };
    let load_started = Instant::now();
    let since = history_view_since(now);
    let cache_effect = tui_history_cache_effect(&write_result);
    if cache_effect == TuiHistoryCacheEffect::Invalidate {
        store.invalidate_projection_cache();
    }
    let cache_valid = match cache_effect {
        TuiHistoryCacheEffect::Preserve => store.projection_cache_valid(selection, since, false),
        TuiHistoryCacheEffect::RebaseRevision => {
            store.projection_cache_valid(selection, since, true)
        }
        TuiHistoryCacheEffect::Invalidate => false,
    };
    if cache_valid && !record_performed {
        perf_log.record_history_runtime(total_started.elapsed());
        return None;
    }
    let cached = cache_valid
        .then(|| store.clone_cached_projection())
        .flatten();
    let reloaded =
        cached.or_else(|| store.reload_since_if_stale_with_staged_selected(selection, since));
    let (mut projection, load_elapsed) = match reloaded {
        Some(projection) => (projection, Some(load_started.elapsed())),
        None => {
            perf_log.record_history_runtime(total_started.elapsed());
            return None;
        }
    };
    let mut metrics =
        HistoryMetrics::with_durations(total_started.elapsed(), record_elapsed, load_elapsed);
    metrics.record_performed = record_performed;
    apply_runtime_write_metrics(&mut metrics, &write_result);
    metrics.quota_points = u64::try_from(projection.history.quota_points.len()).unwrap_or(u64::MAX);
    metrics.local_buckets =
        u64::try_from(projection.history.half_hour_buckets.len()).unwrap_or(u64::MAX);
    metrics.weekly_local_points =
        u64::try_from(projection.history.weekly_local_points.len()).unwrap_or(u64::MAX);
    merge_runtime_history_write_result(
        &mut projection.history,
        &write_result,
        "history persistence",
    );
    normalize_history_warnings(&mut projection.history);
    metrics.warnings = metrics
        .warnings
        .max(u64::try_from(projection.history.warnings.len()).unwrap_or(u64::MAX));
    metrics.read_only |= projection.history.read_only;
    perf_log.record_history(metrics);
    let recorder_health = load_recorder_health(store);
    Some((projection, recorder_health))
}

pub(crate) fn flush_staged_history_on_exit(
    history_store: &Arc<Mutex<TuiHistoryStore>>,
    perf_log: &PerfLog,
    event_log: &EventLog,
) {
    let total_started = Instant::now();
    let mut store = match history_store.try_lock() {
        Ok(store) => store,
        Err(std::sync::TryLockError::Poisoned(_)) => {
            // A panic may have interrupted a multi-field staging update. The
            // durable state remains the source of truth; do not flush this copy.
            event_log.record(
                LogLevel::Error,
                "history.flush_on_exit",
                "history state was interrupted; uncommitted history was not flushed",
            );
            return;
        }
        // Never turn a prompt terminal exit into a wait for an expensive
        // initial rollout/history worker. The worker owns the staged data and
        // the process is already exiting; a recorder or the next refresh can
        // persist a later observation.
        Err(std::sync::TryLockError::WouldBlock) => return,
    };
    let record_started = Instant::now();
    let write_result = store.flush_staged();
    if let Err(error) = &write_result {
        event_log.record(LogLevel::Warn, "history.flush_on_exit", &error.to_string());
    }
    if matches!(&write_result, Ok(None)) {
        return;
    }
    let mut metrics =
        HistoryMetrics::with_durations(total_started.elapsed(), record_started.elapsed(), None);
    metrics.record_performed = true;
    apply_runtime_write_metrics(&mut metrics, &write_result);
    perf_log.record_history(metrics);
}

fn load_recorder_health(store: &TuiHistoryStore) -> RecorderHealth {
    let Some(history_root) = store.history_root() else {
        return RecorderHealth {
            status: None,
            error: Some("recorder state directory is unavailable".to_string()),
        };
    };
    let path = default_status_file(history_root);
    match read_recorder_status(&path) {
        Ok(Some(status))
            if status
                .history_namespace
                .as_deref()
                .is_some_and(|namespace| namespace != store.namespace()) =>
        {
            RecorderHealth {
                status: None,
                error: Some(format!(
                    "recorder targets history namespace {}, expected {}",
                    status.history_namespace.as_deref().unwrap_or("unknown"),
                    store.namespace()
                )),
            }
        }
        Ok(status) => RecorderHealth {
            status,
            error: None,
        },
        Err(error) => RecorderHealth {
            status: None,
            error: Some(format!("{}: {error}", path.display())),
        },
    }
}
