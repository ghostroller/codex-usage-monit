use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::thread;
use std::time::Instant;

use anyhow::{Result, anyhow};

use crate::api_cost::pricing_metadata;
use crate::app_server::{app_server_failure_kind, fetch_account_snapshot_as_of};
use crate::attribution::{analyze_windows, project_five_hour_analysis};
use crate::config::CollectConfig;
use crate::domain::{
    AccountSnapshot, LimitBucket, LimitWindow, Provenance, RateLimitResetCredit,
    RateLimitResetCreditsSnapshot, RateObservation, RolloutDataset, Snapshot, SourceStatus,
    WindowAnalysis,
};
use crate::history::HistoryObservation;
use crate::perf::{RefreshMetrics, RefreshStageMetrics};
use crate::rollout::{RolloutCache, RolloutCacheMetrics, RolloutCacheRefresh, scan_rollouts};
use crate::session_evidence::{
    LocalSessionDigestEvidence, materialize_local_session_digest_evidence,
};
use crate::time::{Duration, UtcTimestamp};
use crate::trace::{TraceFields, TraceOutcome};

const RESET_CREDIT_DETAILS_CACHE_TTL_MINUTES: i64 = 5;
const ACCOUNT_WINDOW_CHANGED_WARNING: &str =
    "account window changed; local usage projection is pending refresh";
const ACCOUNT_REFRESH_TOKEN_SHARE_FALLBACK: &str = "account_refresh_token_share_fallback";

#[derive(Clone, Debug)]
pub struct CollectionResult {
    pub snapshot: Snapshot,
    pub account: AccountSnapshot,
    pub history_observation: HistoryObservation,
    /// Short-lived, content-free sidecar consumed by local v2 persistence.
    /// App state deliberately drops it after the corresponding history write.
    pub local_session_digests: LocalSessionDigestEvidence,
}

struct LocalCollection {
    dataset: RolloutDataset,
    source: Option<SourceStatus>,
    error: Option<String>,
    unchanged: bool,
    local_coverage_starts_at: Option<UtcTimestamp>,
    rollout_refresh: Option<RolloutCacheRefresh>,
    rollout_metrics: Option<RolloutCacheMetrics>,
}

struct AccountCollection {
    result: Result<AccountSnapshot>,
    elapsed_us: u64,
}

/// Incremental collection only reuses account state and always has a cache.
/// Limits-only collection cannot discover or parse local rollout files.
enum SnapshotCollectionPolicy<'cache> {
    Full {
        refresh_account: bool,
        rollout_cache: Option<&'cache mut RolloutCache>,
    },
    IfChanged {
        rollout_cache: &'cache mut RolloutCache,
    },
    CoalescedIfChanged {
        rollout_cache: &'cache mut RolloutCache,
    },
    LimitsOnly {
        refresh_account: bool,
    },
}

impl SnapshotCollectionPolicy<'_> {
    fn refresh_account(&self) -> bool {
        match self {
            Self::Full {
                refresh_account, ..
            }
            | Self::LimitsOnly { refresh_account } => *refresh_account,
            Self::IfChanged { .. } | Self::CoalescedIfChanged { .. } => false,
        }
    }

    fn scans_local(&self) -> bool {
        !matches!(self, Self::LimitsOnly { .. })
    }

    fn sources_run_in_parallel(&self, offline: bool) -> bool {
        self.scans_local() && self.refresh_account() && !offline
    }

    fn rollout_cache_mut(&mut self) -> Option<&mut RolloutCache> {
        match self {
            Self::Full { rollout_cache, .. } => rollout_cache.as_deref_mut(),
            Self::IfChanged { rollout_cache } | Self::CoalescedIfChanged { rollout_cache } => {
                Some(rollout_cache)
            }
            Self::LimitsOnly { .. } => None,
        }
    }
}

fn next_account_evidence_boundary(
    account: Option<&AccountSnapshot>,
    now: UtcTimestamp,
) -> Option<UtcTimestamp> {
    let account = account?;
    account
        .limits
        .iter()
        .map(|bucket| bucket.as_of)
        .chain(
            account
                .rate_limit_reset_credits
                .iter()
                .map(|reset_credits| reset_credits.as_of),
        )
        .filter(|timestamp| *timestamp > now)
        .min()
}

fn rollout_dataset_complete(dataset: &RolloutDataset) -> bool {
    dataset.stats.truncated_files == 0
        && dataset.stats.unreadable_files == 0
        && dataset.stats.skipped_lines == 0
        && dataset.stats.ambiguous_token_resets == 0
}

fn run_sources_in_parallel<Local, Account, LocalFn, AccountFn>(
    local: LocalFn,
    account: AccountFn,
) -> (Local, thread::Result<Account>)
where
    LocalFn: FnOnce() -> Local,
    AccountFn: FnOnce() -> Account + Send,
    Account: Send,
{
    thread::scope(|scope| {
        let account = scope.spawn(account);
        let local = local();
        (local, account.join())
    })
}

fn collect_local_source(
    config: &CollectConfig,
    now: UtcTimestamp,
    policy: &mut SnapshotCollectionPolicy<'_>,
    next_external_boundary: Option<UtcTimestamp>,
) -> LocalCollection {
    let span = config.startup_trace.span("snapshot.local_scan");
    let scan_result = match policy {
        SnapshotCollectionPolicy::Full {
            rollout_cache: Some(cache),
            ..
        } => Some(
            cache
                .scan_with_external_boundary(config, now, next_external_boundary)
                .map(Some),
        ),
        SnapshotCollectionPolicy::Full {
            rollout_cache: None,
            ..
        } => Some(scan_rollouts(config, now).map(Some)),
        SnapshotCollectionPolicy::IfChanged { rollout_cache } => {
            Some(rollout_cache.scan_if_changed_with_external_boundary(
                config,
                now,
                next_external_boundary,
            ))
        }
        SnapshotCollectionPolicy::CoalescedIfChanged { rollout_cache } => Some(
            rollout_cache.scan_if_changed_coalesced_with_external_boundary(
                config,
                now,
                next_external_boundary,
            ),
        ),
        SnapshotCollectionPolicy::LimitsOnly { .. } => None,
    };
    let collection = if let Some(scan_result) = scan_result {
        let (local_coverage_starts_at, rollout_refresh, rollout_metrics) =
            match policy.rollout_cache_mut() {
                Some(cache) => {
                    let local_coverage_starts_at = match &scan_result {
                        Ok(Some(dataset)) => {
                            cache.update_local_coverage(now, rollout_dataset_complete(dataset))
                        }
                        Ok(None) => None,
                        Err(_) => cache.update_local_coverage(now, false),
                    };
                    (
                        local_coverage_starts_at,
                        Some(cache.last_refresh()),
                        Some(cache.metrics()),
                    )
                }
                None => {
                    // Stateless one-shot scans cannot establish continuity across
                    // observations, so they provide call evidence but no zero-use
                    // coverage interval.
                    (None, None, None)
                }
            };
        match scan_result {
            Ok(Some(dataset)) => {
                let truncated = dataset.stats.truncated_files;
                let unreadable = dataset.stats.unreadable_files;
                let skipped = dataset.stats.skipped_lines;
                let ambiguous_resets = dataset.stats.ambiguous_token_resets;
                let rollout_partial =
                    truncated > 0 || unreadable > 0 || skipped > 0 || ambiguous_resets > 0;
                LocalCollection {
                    source: Some(SourceStatus {
                        source: "rollout_jsonl".to_string(),
                        status: if rollout_partial {
                            "partial".to_string()
                        } else {
                            "ok".to_string()
                        },
                        as_of: now,
                        message: Some(if rollout_partial {
                            format!(
                                "{} files, {truncated} truncated, {unreadable} unreadable, {skipped} lines skipped, {ambiguous_resets} ambiguous token resets",
                                dataset.stats.scanned_files
                            )
                        } else {
                            format!("{} files", dataset.stats.scanned_files)
                        }),
                    }),
                    dataset,
                    error: None,
                    unchanged: false,
                    local_coverage_starts_at,
                    rollout_refresh,
                    rollout_metrics,
                }
            }
            Ok(None) => LocalCollection {
                dataset: RolloutDataset::default(),
                source: None,
                error: None,
                unchanged: true,
                local_coverage_starts_at: None,
                rollout_refresh,
                rollout_metrics,
            },
            Err(error) => LocalCollection {
                dataset: RolloutDataset::default(),
                source: Some(SourceStatus {
                    source: "rollout_jsonl".to_string(),
                    status: "error".to_string(),
                    as_of: now,
                    message: Some(error.to_string()),
                }),
                error: Some(format!("rollout scan failed: {error:#}")),
                unchanged: false,
                local_coverage_starts_at: None,
                rollout_refresh,
                rollout_metrics,
            },
        }
    } else {
        LocalCollection {
            dataset: RolloutDataset::default(),
            source: None,
            error: None,
            unchanged: false,
            local_coverage_starts_at: None,
            rollout_refresh: None,
            rollout_metrics: None,
        }
    };
    span.finish_with(|| {
        format!(
            "status={} files={} lines={} tasks={} turns={}",
            collection
                .source
                .as_ref()
                .map_or("skipped", |source| source.status.as_str()),
            collection.dataset.stats.scanned_files,
            collection.dataset.stats.parsed_lines,
            collection.dataset.tasks.len(),
            collection.dataset.turns.len()
        )
    });
    collection
}

fn fetch_account_source(config: &CollectConfig, as_of: UtcTimestamp) -> AccountCollection {
    let perf_started = config.perf_log.is_enabled().then(Instant::now);
    let span = config.startup_trace.span("snapshot.account_fetch");
    let result = fetch_account_snapshot_as_of(config, as_of);
    span.finish_with(|| match &result {
        Ok(account) => format!(
            "status={} refresh=true parallel=true buckets={} reset_credits={} usage={}",
            if account.errors.is_empty() && account.warnings.is_empty() {
                "ok"
            } else {
                "partial"
            },
            account.limits.len(),
            account.rate_limit_reset_credits.is_some(),
            account.usage.is_some()
        ),
        Err(_) => {
            "status=error refresh=true parallel=true buckets=0 reset_credits=false usage=false"
                .to_string()
        }
    });
    AccountCollection {
        result,
        elapsed_us: elapsed_us(perf_started),
    }
}

fn flatten_account_thread(result: thread::Result<AccountCollection>) -> AccountCollection {
    result.unwrap_or_else(|_| AccountCollection {
        result: Err(anyhow!("app-server collector thread panicked")),
        elapsed_us: 0,
    })
}

pub fn collect_snapshot(
    config: &CollectConfig,
    cached_account: Option<AccountSnapshot>,
    refresh_account: bool,
) -> CollectionResult {
    collect_snapshot_with_local(
        config,
        cached_account,
        SnapshotCollectionPolicy::Full {
            refresh_account,
            rollout_cache: None,
        },
    )
    .expect("a forced snapshot collection always returns a result")
}

pub fn collect_snapshot_cached(
    config: &CollectConfig,
    cached_account: Option<AccountSnapshot>,
    refresh_account: bool,
    rollout_cache: &mut RolloutCache,
) -> CollectionResult {
    collect_snapshot_with_local(
        config,
        cached_account,
        SnapshotCollectionPolicy::Full {
            refresh_account,
            rollout_cache: Some(rollout_cache),
        },
    )
    .expect("a forced cached snapshot collection always returns a result")
}

/// Performs the lightweight cached discovery pass and returns `None` when no
/// rollout, title, discovery, or task-freshness state requires a new snapshot.
pub fn collect_snapshot_cached_if_changed(
    config: &CollectConfig,
    cached_account: Option<AccountSnapshot>,
    rollout_cache: &mut RolloutCache,
) -> Option<CollectionResult> {
    collect_snapshot_with_local(
        config,
        cached_account,
        SnapshotCollectionPolicy::IfChanged { rollout_cache },
    )
}

/// Interactive counterpart which coalesces bursts of rollout changes before
/// rebuilding the full snapshot projection. The rollout cache still parses
/// and reduces every change, and emits the newest pending state within the
/// bounded materialization interval.
pub(crate) fn collect_snapshot_cached_if_changed_coalesced(
    config: &CollectConfig,
    cached_account: Option<AccountSnapshot>,
    rollout_cache: &mut RolloutCache,
) -> Option<CollectionResult> {
    collect_snapshot_with_local(
        config,
        cached_account,
        SnapshotCollectionPolicy::CoalescedIfChanged { rollout_cache },
    )
}

pub fn collect_limits_snapshot(
    config: &CollectConfig,
    cached_account: Option<AccountSnapshot>,
    refresh_account: bool,
) -> CollectionResult {
    collect_snapshot_with_local(
        config,
        cached_account,
        SnapshotCollectionPolicy::LimitsOnly { refresh_account },
    )
    .expect("a forced limits collection always returns a result")
}

/// Refreshes only network-backed account state while retaining the current
/// local rollout projection.
///
/// Interactive callers use this after their deferred local bootstrap and for
/// periodic account refreshes. In particular, this path must not discover or
/// parse rollout files: an account RPC that happens to become due at the same
/// time as a local refresh must not turn a cheap quota update into a second
/// full rollout scan.
pub(crate) fn collect_account_refresh_for_snapshot(
    config: &CollectConfig,
    cached_snapshot: Snapshot,
    cached_account: AccountSnapshot,
) -> CollectionResult {
    let previous_account = cached_account.clone();
    let mut refreshed = collect_limits_snapshot(config, Some(cached_account), true);

    // A limits-only collection intentionally has no local calls. Do not stage
    // the synthetic zero weekly point that the general snapshot constructor
    // emits for that case; only the fresh server quota samples belong in
    // history during an account-only refresh.
    refreshed.history_observation.half_hour_buckets.clear();
    refreshed.history_observation.weekly_local_points.clear();
    refreshed.local_session_digests = LocalSessionDigestEvidence::empty(refreshed.snapshot.as_of);

    refreshed.snapshot = merge_account_refresh_into_snapshot(
        cached_snapshot,
        &previous_account,
        &refreshed.snapshot,
    );
    refreshed
}

pub(crate) fn account_window_projection_pending(snapshot: &Snapshot) -> bool {
    snapshot
        .warnings
        .iter()
        .any(|warning| warning == ACCOUNT_WINDOW_CHANGED_WARNING)
        || snapshot
            .window_analyses
            .iter()
            .any(cached_window_uses_token_share_fallback)
}

fn cached_window_uses_token_share_fallback(analysis: &WindowAnalysis) -> bool {
    analysis
        .partial_reasons
        .iter()
        .any(|reason| reason == ACCOUNT_REFRESH_TOKEN_SHARE_FALLBACK)
        || analysis
            .api_long_context
            .as_deref()
            .is_some_and(cached_window_uses_token_share_fallback)
}

fn merge_account_refresh_into_snapshot(
    mut snapshot: Snapshot,
    previous_account: &AccountSnapshot,
    refreshed: &Snapshot,
) -> Snapshot {
    snapshot.as_of = refreshed.as_of;
    snapshot.api_pricing = refreshed.api_pricing.clone();
    snapshot.limits = refreshed.limits.clone();
    snapshot.rate_limit_reset_credits = refreshed.rate_limit_reset_credits.clone();
    snapshot.rate_limit_reset_credits_partial = refreshed.rate_limit_reset_credits_partial;
    snapshot.account_usage = refreshed.account_usage.clone();

    replace_source_status(&mut snapshot.sources, &refreshed.sources, "app_server");

    // CollectionResult historically flattens account diagnostics into the
    // snapshot. Remove diagnostics contributed by the previous account sample
    // before inserting the current ones, while preserving rollout diagnostics.
    snapshot.warnings.retain(|warning| {
        !previous_account.warnings.contains(warning)
            && !account_projection_warning(warning.as_str())
    });
    snapshot
        .errors
        .retain(|error| !previous_account.errors.contains(error));
    snapshot.warnings.extend(refreshed.warnings.iter().cloned());
    snapshot.errors.extend(refreshed.errors.iter().cloned());
    snapshot.warnings.sort();
    snapshot.warnings.dedup();
    snapshot.errors.sort();
    snapshot.errors.dedup();

    let account_window_changed = reproject_cached_windows(&mut snapshot);
    if account_window_changed {
        snapshot
            .warnings
            .push(ACCOUNT_WINDOW_CHANGED_WARNING.to_string());
        snapshot.warnings.sort();
        snapshot.warnings.dedup();
    }
    snapshot.partial = account_window_changed || snapshot_requires_partial_status(&snapshot);
    snapshot
}

fn account_projection_warning(warning: &str) -> bool {
    warning.contains("cached account quota bucket")
        || warning.starts_with("ignored cached reset-credit data")
        || warning.starts_with("rollout quota snapshots disagree")
        || warning == ACCOUNT_WINDOW_CHANGED_WARNING
}

fn replace_source_status(sources: &mut Vec<SourceStatus>, refreshed: &[SourceStatus], name: &str) {
    let replacement = refreshed
        .iter()
        .find(|source| source.source == name)
        .cloned();
    if let Some(index) = sources.iter().position(|source| source.source == name) {
        if let Some(replacement) = replacement {
            sources[index] = replacement;
        } else {
            sources.remove(index);
        }
    } else if let Some(replacement) = replacement {
        sources.push(replacement);
    }
}

fn reproject_cached_windows(snapshot: &mut Snapshot) -> bool {
    let mut account_window_changed = false;
    snapshot.window_analyses.retain_mut(|analysis| {
        let Some(previous_window) = analysis.attribution.window.as_ref() else {
            return true;
        };
        let replacement = snapshot.limits.iter().find_map(|bucket| {
            if !bucket
                .limit_id
                .trim()
                .eq_ignore_ascii_case(previous_window.limit_id.trim())
            {
                return None;
            }
            [bucket.primary.as_ref(), bucket.secondary.as_ref()]
                .into_iter()
                .flatten()
                .find(|window| window.window_duration_mins == Some(analysis.duration_mins))
                .map(|window| (bucket.provenance, window.clone()))
        });
        let Some((provenance, replacement)) = replacement else {
            mark_account_reprojection_pending(analysis);
            return true;
        };
        let Some(resets_at) = replacement.resets_at else {
            mark_account_reprojection_pending(analysis);
            return true;
        };
        let Some(starts_at) = Duration::try_minutes(analysis.duration_mins)
            .and_then(|duration| resets_at.checked_sub_signed(duration))
        else {
            mark_account_reprojection_pending(analysis);
            return true;
        };
        if starts_at != previous_window.starts_at || resets_at != previous_window.ends_at {
            // Aggregated calls cannot be clipped safely without the cached
            // rollout event set. Never attach the previous cycle's token/API
            // totals to a fresh server window; temporarily omit this analysis
            // and let the TUI schedule one forced in-memory materialization.
            account_window_changed = true;
            return false;
        }
        reproject_cached_window_usage(
            analysis,
            replacement.used_percent.clamp(0.0, 100.0),
            provenance,
        );
        true
    });

    let (models, attribution) = project_five_hour_analysis(
        &mut snapshot.tasks,
        &mut snapshot.turns,
        &snapshot.window_analyses,
    );
    snapshot.models = models;
    snapshot.attribution = attribution;
    snapshot.api_equivalent_cost = snapshot
        .window_analyses
        .iter()
        .find(|analysis| analysis.duration_mins == 300)
        .map(|analysis| analysis.api_equivalent_cost.clone());
    account_window_changed
}

fn reproject_cached_window_usage(
    analysis: &mut WindowAnalysis,
    refreshed_used_percent: f64,
    provenance: Provenance,
) {
    let previous_used_percent = analysis
        .attribution
        .window
        .as_ref()
        .map_or(0.0, |window| window.used_percent);
    let rescale = |estimated: f64, token_share: f64| {
        if previous_used_percent > f64::EPSILON {
            estimated / previous_used_percent * refreshed_used_percent
        } else if refreshed_used_percent <= f64::EPSILON {
            0.0
        } else {
            // The previous zero gauge erased the credit-rate-weighted share.
            // Token share is a transparent lower-quality fallback until the
            // next local materialization reconstructs the exact estimator.
            token_share * refreshed_used_percent / 100.0
        }
    };

    for thread in &mut analysis.threads {
        thread.usage.estimated_quota_percent = rescale(
            thread.usage.estimated_quota_percent,
            thread.usage.local_token_share_percent,
        );
    }
    for turn in &mut analysis.turns {
        turn.usage.estimated_quota_percent = rescale(
            turn.usage.estimated_quota_percent,
            turn.usage.local_token_share_percent,
        );
    }
    for model in &mut analysis.models {
        model.estimated_quota_percent = rescale(
            model.estimated_quota_percent,
            model.local_token_share_percent,
        );
    }
    if let Some(window) = analysis.attribution.window.as_mut() {
        window.used_percent = refreshed_used_percent;
    }
    analysis.attribution.proxy_projected_percent =
        if analysis.attribution.local_token_usage.is_zero() {
            0.0
        } else {
            refreshed_used_percent
        };
    analysis.attribution.unattributed_percent = refreshed_used_percent;
    // A later account sample only rescales the fallback; it cannot restore
    // the model-rate weights erased by the zero gauge. Keep the marker (and
    // the forced-local-refresh signal) until local materialization replaces
    // this analysis with a freshly weighted one.
    analysis.partial_reasons.retain(|reason| {
        reason != "quota_window_stale" && reason != "account_window_changed_pending_local_refresh"
    });
    if matches!(provenance, Provenance::Stale | Provenance::Unknown) {
        analysis
            .partial_reasons
            .push("quota_window_stale".to_string());
    }
    if previous_used_percent <= f64::EPSILON
        && refreshed_used_percent > f64::EPSILON
        && !analysis.attribution.local_token_usage.is_zero()
        && !analysis
            .partial_reasons
            .iter()
            .any(|reason| reason == ACCOUNT_REFRESH_TOKEN_SHARE_FALLBACK)
    {
        analysis
            .partial_reasons
            .push(ACCOUNT_REFRESH_TOKEN_SHARE_FALLBACK.to_string());
    }
    analysis.partial = !analysis.partial_reasons.is_empty();

    if let Some(long_context) = analysis.api_long_context.as_mut() {
        reproject_cached_window_usage(long_context, refreshed_used_percent, provenance);
    }
}

fn mark_account_reprojection_pending(analysis: &mut WindowAnalysis) {
    if !analysis
        .partial_reasons
        .iter()
        .any(|reason| reason == "account_window_changed_pending_local_refresh")
    {
        analysis
            .partial_reasons
            .push("account_window_changed_pending_local_refresh".to_string());
    }
    analysis.partial = true;
    if let Some(long_context) = analysis.api_long_context.as_mut() {
        mark_account_reprojection_pending(long_context);
    }
}

fn snapshot_requires_partial_status(snapshot: &Snapshot) -> bool {
    !snapshot.errors.is_empty()
        || snapshot.limits.is_empty()
        || snapshot
            .limits
            .iter()
            .any(|bucket| matches!(bucket.provenance, Provenance::Stale | Provenance::Unknown))
        || snapshot.stats.skipped_lines > 0
        || snapshot.stats.truncated_files > 0
        || snapshot.stats.unreadable_files > 0
        || snapshot.stats.ambiguous_token_resets > 0
        || snapshot
            .window_analyses
            .iter()
            .any(|analysis| analysis.partial)
        || snapshot
            .sources
            .iter()
            .any(|source| matches!(source.status.as_str(), "error" | "partial" | "stale"))
}

fn collect_snapshot_with_local(
    config: &CollectConfig,
    cached_account: Option<AccountSnapshot>,
    mut policy: SnapshotCollectionPolicy<'_>,
) -> Option<CollectionResult> {
    let refresh_account = policy.refresh_account();
    let scan_local = policy.scans_local();
    let total_started = config.startup_trace.is_active().then(Instant::now);
    let perf_started = config.perf_log.is_enabled().then(Instant::now);
    let now = UtcTimestamp::now();
    let next_external_boundary = next_account_evidence_boundary(cached_account.as_ref(), now);
    let mut sources = Vec::new();
    let mut warnings = Vec::new();
    let mut errors = Vec::new();

    let parallel_sources = policy.sources_run_in_parallel(config.offline);
    let (local, prefetched_account, parallel_account_us) = if parallel_sources {
        let (local, account) = run_sources_in_parallel(
            || collect_local_source(config, now, &mut policy, next_external_boundary),
            || fetch_account_source(config, now),
        );
        let account = flatten_account_thread(account);
        (local, Some(account.result), account.elapsed_us)
    } else {
        (
            collect_local_source(config, now, &mut policy, next_external_boundary),
            None,
            0,
        )
    };
    if local.unchanged {
        record_refresh_performance(
            config,
            perf_started,
            false,
            false,
            local.rollout_refresh,
            local.rollout_metrics,
            0,
            0,
            0,
            RefreshStageMetrics::default(),
        );
        return None;
    }
    let rollout_refresh = local.rollout_refresh;
    let rollout_metrics = local.rollout_metrics;
    let local_coverage_starts_at = local.local_coverage_starts_at;
    if let Some(source) = local.source {
        sources.push(source);
    }
    if let Some(error) = local.error {
        errors.push(error);
    }
    let mut dataset = local.dataset;
    warnings.append(&mut dataset.warnings);

    let account_perf_started =
        (!parallel_sources && config.perf_log.is_enabled()).then(Instant::now);
    let account_span =
        (!parallel_sources).then(|| config.startup_trace.span("snapshot.account_fetch"));
    let mut account = cached_account.unwrap_or_default();
    let previous_account_observations = account.rate_observations.clone();
    let account_status;
    if config.offline {
        account_status = "offline";
        sources.push(SourceStatus {
            source: "app_server".to_string(),
            status: "offline".to_string(),
            as_of: now,
            message: Some("disabled by --offline".to_string()),
        });
    } else if refresh_account {
        let refresh_result =
            prefetched_account.unwrap_or_else(|| fetch_account_snapshot_as_of(config, now));
        match refresh_result {
            Ok(mut fresh) => {
                account_status = if fresh.errors.is_empty() && fresh.warnings.is_empty() {
                    "ok"
                } else {
                    "partial"
                };
                merge_account_observations(&mut fresh, previous_account_observations, now);
                preserve_cached_account_data(&mut fresh, &account, now);
                account = fresh;
                sources.push(SourceStatus {
                    source: "app_server".to_string(),
                    status: if account.errors.is_empty() && account.warnings.is_empty() {
                        "ok".to_string()
                    } else {
                        "partial".to_string()
                    },
                    as_of: now,
                    message: None,
                });
            }
            Err(error) => {
                account_status = "error";
                let failure_kind = app_server_failure_kind(&error).label();
                let warning = format!("app-server refresh failed [{failure_kind}]: {error:#}");
                if !account.warnings.contains(&warning) {
                    account.warnings.push(warning);
                }
                mark_account_data_stale(&mut account, now);
                sources.push(SourceStatus {
                    source: "app_server".to_string(),
                    status: if account.limits.is_empty() {
                        "error".to_string()
                    } else {
                        "stale".to_string()
                    },
                    as_of: now,
                    message: Some(format!("[{failure_kind}] {error}")),
                });
            }
        }
    } else {
        account_status = "cached";
        let has_cached_account_data = !account.limits.is_empty()
            || account.rate_limit_reset_credits.is_some()
            || account.usage.is_some();
        sources.push(SourceStatus {
            source: "app_server".to_string(),
            status: if !has_cached_account_data {
                "stale".to_string()
            } else if account.errors.is_empty() && account.warnings.is_empty() {
                "cached".to_string()
            } else {
                "partial".to_string()
            },
            as_of: now,
            message: if !has_cached_account_data {
                Some("no cached account snapshot".to_string())
            } else {
                None
            },
        });
    }
    if let Some(account_span) = account_span {
        account_span.finish_with(|| {
            format!(
                "status={account_status} refresh={refresh_account} parallel=false buckets={} reset_credits={} usage={}",
                account.limits.len(),
                account.rate_limit_reset_credits.is_some(),
                account.usage.is_some()
            )
        });
    }
    let account_us = if parallel_sources {
        parallel_account_us
    } else {
        elapsed_us(account_perf_started)
    };

    let derive_perf_started = config.perf_log.is_enabled().then(Instant::now);
    let derive_span = config.startup_trace.span("snapshot.derive");
    warnings.extend(account.warnings.clone());
    errors.extend(account.errors.clone());

    // Account snapshots are cached across refreshes. If the wall clock moves
    // backwards, a perfectly valid cached sample can temporarily belong to a
    // future as-of. Keep it in `account` so it becomes usable again when the
    // clock catches up, but never let it describe the current snapshot.
    let future_account_limits = account
        .limits
        .iter()
        .filter(|bucket| bucket.as_of > now)
        .count();
    if future_account_limits > 0 {
        warnings.push(format!(
            "ignored {future_account_limits} cached account quota bucket(s) dated after the snapshot as-of; the cache was retained for clock recovery"
        ));
    }
    let current_account_limits = account
        .limits
        .iter()
        .filter(|bucket| bucket.as_of <= now)
        .cloned()
        .collect::<Vec<_>>();
    let future_reset_credits = account
        .rate_limit_reset_credits
        .as_ref()
        .is_some_and(|reset_credits| reset_credits.as_of > now);
    if future_reset_credits {
        warnings.push(
            "ignored cached reset-credit data dated after the snapshot as-of; the cache was retained for clock recovery"
                .to_string(),
        );
    }
    let current_reset_credits = account
        .rate_limit_reset_credits
        .as_ref()
        .filter(|reset_credits| reset_credits.as_of <= now)
        .cloned();

    if let Some(source) = sources
        .iter_mut()
        .find(|source| source.source == "app_server")
    {
        source.as_of = now;
        let has_current_account_data = !current_account_limits.is_empty()
            || current_reset_credits.is_some()
            || account.usage.is_some();
        let ignored_future_data = future_account_limits > 0 || future_reset_credits;
        adjust_account_source_for_as_of(
            source,
            account_status,
            has_current_account_data,
            ignored_future_data,
        );
    }
    let limits = if current_account_limits.is_empty() && scan_local {
        fallback_limits(&dataset, now)
    } else {
        current_account_limits
    };
    if quota_sources_disagree(&dataset.rate_observations, &limits, now) {
        warnings.push(
            "rollout quota snapshots disagree with the selected quota snapshot; estimates use the selected current codex gauge"
                .to_string(),
        );
    }

    let rollout_complete = rollout_dataset_complete(&dataset);
    let mut tasks = dataset.tasks;
    let mut turns = dataset.turns;
    let calls_count = dataset.calls.len();
    let analysis_perf_started = config.perf_log.is_enabled().then(Instant::now);
    let analysis_span = config.startup_trace.span("snapshot.window_analysis");
    let mut window_analyses = analyze_windows(&tasks, &turns, &dataset.calls, &[], &limits, now);
    let rollout_source_degraded = sources.iter().any(|source| {
        source.source == "rollout_jsonl"
            && matches!(source.status.as_str(), "error" | "partial" | "stale")
    });
    if !scan_local || !rollout_complete || rollout_source_degraded {
        let reason = if scan_local {
            "rollout_scan_incomplete"
        } else {
            "local_scan_disabled"
        };
        for analysis in &mut window_analyses {
            mark_analysis_partial(analysis, reason);
        }
    }
    if scan_local {
        mark_incomplete_window_coverage(
            &mut warnings,
            &mut window_analyses,
            now,
            config.lookback_days,
        );
    }
    let (models, attribution) =
        project_five_hour_analysis(&mut tasks, &mut turns, &window_analyses);
    let api_equivalent_cost = window_analyses
        .iter()
        .find(|analysis| analysis.duration_mins == 300)
        .map(|analysis| analysis.api_equivalent_cost.clone());
    analysis_span.finish_with(|| {
        format!(
            "windows={} models={} tasks={} turns={}",
            window_analyses.len(),
            models.len(),
            tasks.len(),
            turns.len()
        )
    });
    let window_analysis_us = elapsed_us(analysis_perf_started);

    let sort_perf_started = config.perf_log.is_enabled().then(Instant::now);
    let sort_span = config.startup_trace.span("snapshot.sort");
    tasks.sort_by_key(|task| Reverse(task.updated_at));
    turns.sort_by_key(|turn| Reverse(turn.started_at));
    sort_span.finish_with(|| format!("tasks={} turns={}", tasks.len(), turns.len()));
    let sort_us = elapsed_us(sort_perf_started);

    let mut partial = !errors.is_empty()
        || limits.is_empty()
        || future_account_limits > 0
        || future_reset_credits
        || limits
            .iter()
            .any(|bucket| matches!(bucket.provenance, Provenance::Stale | Provenance::Unknown))
        || dataset.stats.skipped_lines > 0
        || dataset.stats.truncated_files > 0
        || dataset.stats.unreadable_files > 0
        || dataset.stats.ambiguous_token_resets > 0
        || window_analyses.iter().any(|analysis| analysis.partial)
        || sources
            .iter()
            .any(|source| matches!(source.status.as_str(), "error" | "partial" | "stale"));

    let mut history_partial_reasons = Vec::new();
    if !scan_local {
        history_partial_reasons.push("local_scan_disabled".to_string());
    } else if !rollout_complete || rollout_source_degraded {
        history_partial_reasons.push("rollout_scan_incomplete".to_string());
    }
    for reason in window_analyses
        .iter()
        .flat_map(|analysis| analysis.partial_reasons.iter())
        .filter(|reason| reason.starts_with("rollout_") || reason.as_str() == "local_scan_disabled")
    {
        if !history_partial_reasons.contains(reason) {
            history_partial_reasons.push(reason.clone());
        }
    }
    // A successful filesystem walk proves only what this process observes from
    // now forward. It cannot turn absent or deleted historical rollouts into
    // confirmed zero usage for the full configured lookback.
    let local_coverage_starts_at = (!rollout_source_degraded)
        .then_some(local_coverage_starts_at)
        .flatten();
    let history_trace = config
        .trace_log
        .span_with("snapshot.history_observation", || {
            TraceFields::new()
                .usize("calls", dataset.calls.len())
                .usize("tasks", tasks.len())
                .usize("turns", turns.len())
                .usize("interactions", dataset.agent_interactions.len())
        });
    let history_observation =
        HistoryObservation::from_sources_with_tasks_turns_and_interactions_and_coverage(
            now,
            &dataset.calls,
            &tasks,
            &turns,
            &dataset.agent_interactions,
            &limits,
            &history_partial_reasons,
            local_coverage_starts_at,
        );
    history_trace.finish_with(TraceOutcome::Ok, || {
        TraceFields::new()
            .usize("buckets", history_observation.half_hour_buckets.len())
            .usize(
                "weeklyPoints",
                history_observation.weekly_local_points.len(),
            )
    });
    let session_digest_scan_complete = scan_local
        && rollout_complete
        && !rollout_source_degraded
        && dataset.stats.scanned_files == dataset.stats.discovered_files;
    let digest_trace = config.trace_log.span_with("snapshot.session_digests", || {
        TraceFields::new()
            .usize("calls", dataset.calls.len())
            .usize("buckets", history_observation.half_hour_buckets.len())
            .bool("scanComplete", session_digest_scan_complete)
    });
    let local_session_digests = match materialize_local_session_digest_evidence(
        &dataset.calls,
        &history_observation.half_hour_buckets,
        now,
        session_digest_scan_complete,
    ) {
        Ok(evidence) => {
            if !evidence.failed_sessions().is_empty() {
                partial = true;
                for failure in evidence.failed_sessions().iter().take(16) {
                    warnings.push(format!(
                        "local session digest evidence is incomplete: {failure}"
                    ));
                }
            }
            digest_trace.finish_with(
                if evidence.failed_sessions().is_empty() {
                    TraceOutcome::Ok
                } else {
                    TraceOutcome::Partial
                },
                || TraceFields::new().usize("digests", evidence.digest_count()),
            );
            evidence
        }
        Err(error) => {
            digest_trace.finish_with(TraceOutcome::Partial, || {
                TraceFields::new().label("reason", "materialization_failed")
            });
            partial = true;
            warnings.push(format!(
                "local session digest evidence is unavailable: {error}"
            ));
            LocalSessionDigestEvidence::empty(now)
        }
    };

    let result = CollectionResult {
        snapshot: Snapshot {
            schema_version: 2,
            api_pricing: pricing_metadata(),
            api_equivalent_cost,
            as_of: now,
            partial,
            codex_home: config.codex_home.clone(),
            sources,
            limits,
            rate_limit_reset_credits: current_reset_credits,
            rate_limit_reset_credits_partial: account.rate_limit_reset_credits_partial
                || future_reset_credits,
            account_usage: account.usage.clone(),
            tasks,
            turns,
            models,
            attribution,
            window_analyses,
            stats: dataset.stats,
            warnings,
            errors,
        },
        account,
        history_observation,
        local_session_digests,
    };
    if let Some(cache) = policy.rollout_cache_mut() {
        cache.set_external_boundary(
            now,
            next_account_evidence_boundary(Some(&result.account), now),
        );
    }
    derive_span.finish_with(|| {
        format!(
            "partial={} limits={} windows={} warnings={} errors={}",
            result.snapshot.partial,
            result.snapshot.limits.len(),
            result.snapshot.window_analyses.len(),
            result.snapshot.warnings.len(),
            result.snapshot.errors.len()
        )
    });
    let snapshot_derive_us = elapsed_us(derive_perf_started);
    record_refresh_performance(
        config,
        perf_started,
        true,
        refresh_account,
        rollout_refresh,
        rollout_metrics,
        result.snapshot.tasks.len(),
        result.snapshot.turns.len(),
        calls_count,
        RefreshStageMetrics {
            account_us,
            snapshot_derive_us,
            window_analysis_us,
            sort_us,
            ..RefreshStageMetrics::default()
        },
    );
    if let Some(total_started) = total_started {
        config
            .startup_trace
            .record_with("snapshot.total", total_started, || {
                format!(
                    "local={scan_local} refresh_account={refresh_account} parallel_sources={parallel_sources} tasks={} turns={}",
                    result.snapshot.tasks.len(),
                    result.snapshot.turns.len()
                )
            });
    }
    Some(result)
}

fn adjust_account_source_for_as_of(
    source: &mut SourceStatus,
    account_status: &str,
    has_current_account_data: bool,
    ignored_future_data: bool,
) {
    match account_status {
        "cached" if !has_current_account_data => {
            source.status = "stale".to_string();
            source.message = Some(
                "cached account data is dated after the snapshot as-of or unavailable".to_string(),
            );
        }
        "cached" if ignored_future_data => {
            source.status = "partial".to_string();
            source.message =
                Some("some cached account data is dated after the snapshot as-of".to_string());
        }
        "error" if !has_current_account_data => {
            source.status = "error".to_string();
        }
        "error" => {
            source.status = "stale".to_string();
        }
        "ok" | "partial" if !has_current_account_data => {
            source.status = "error".to_string();
            source.message = Some(
                "app-server refresh produced no account data usable at the snapshot as-of"
                    .to_string(),
            );
        }
        "ok" | "partial" if ignored_future_data => {
            source.status = "partial".to_string();
            source.message =
                Some("some account data is dated after the snapshot as-of".to_string());
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn record_refresh_performance(
    config: &CollectConfig,
    started: Option<Instant>,
    changed: bool,
    account_refreshed: bool,
    rollout_refresh: Option<RolloutCacheRefresh>,
    rollout_metrics: Option<RolloutCacheMetrics>,
    tasks: usize,
    turns: usize,
    calls: usize,
    mut stages: RefreshStageMetrics,
) {
    let Some(started) = started else {
        return;
    };
    let refresh = rollout_refresh.unwrap_or_default();
    let cache = rollout_metrics.unwrap_or_default();
    stages.discover_us = refresh.discover_us;
    stages.cache_load_us = refresh.cache_load_us;
    stages.parse_us = refresh.parse_us;
    stages.cache_save_us = refresh.cache_save_us;
    stages.reduce_us = refresh.reduce_us;
    stages.materialize_us = refresh.materialize_us;
    config.perf_log.record_refresh(RefreshMetrics {
        duration_us: elapsed_us(Some(started)),
        account_refreshed,
        changed,
        reduced_rebuilt: refresh.rebuilt,
        discovery_full_scan: refresh.discovery_full_scan,
        discovery_complete: refresh.discovery_complete,
        discovery_cache_hit: refresh.discovery_cache_hit,
        discovery_invalidated: refresh.discovery_invalidated,
        discovery_probed_files: saturating_u64(refresh.discovery_probed_files),
        discovery_probed_dirs: saturating_u64(refresh.discovery_probed_dirs),
        selected_files: saturating_u64(cache.selected_files),
        selected_bytes: cache.selected_bytes,
        parsed_lines: saturating_u64(cache.parsed_lines),
        cached_events: saturating_u64(cache.cached_events),
        foreign_baseline_events: saturating_u64(cache.foreign_baseline_events),
        reparsed_files: saturating_u64(refresh.reparsed_files),
        tail_parsed_files: saturating_u64(refresh.tail_parsed_files),
        tail_parsed_bytes: refresh.tail_parsed_bytes,
        tail_guard_validation_bytes: refresh.tail_guard_validation_bytes,
        full_parsed_files: saturating_u64(refresh.full_parsed_files),
        full_parsed_bytes: refresh.full_parsed_bytes,
        reused_files: saturating_u64(refresh.reused_files),
        disk_exact_reused_files: saturating_u64(refresh.disk_exact_reused_files),
        disk_tail_reused_files: saturating_u64(refresh.disk_tail_reused_files),
        disk_large_exact_reused_files: saturating_u64(refresh.disk_large_exact_reused_files),
        disk_large_tail_reused_files: saturating_u64(refresh.disk_large_tail_reused_files),
        persistent_hash_bytes: refresh.persistent_hash_bytes,
        persistent_large_guard_bytes: refresh.persistent_large_guard_bytes,
        incrementally_reduced_threads: saturating_u64(refresh.incrementally_reduced_threads),
        full_rebuild: refresh.full_rebuild,
        tasks: saturating_u64(tasks),
        turns: saturating_u64(turns),
        calls: saturating_u64(calls),
        stages,
    });
}

fn elapsed_us(started: Option<Instant>) -> u64 {
    started
        .map(|started| u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn saturating_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

fn mark_incomplete_window_coverage(
    warnings: &mut Vec<String>,
    analyses: &mut [WindowAnalysis],
    now: UtcTimestamp,
    lookback_days: i64,
) {
    let cutoff = Duration::try_days(lookback_days.max(0))
        .and_then(|lookback| now.checked_sub_signed(lookback))
        .unwrap_or(UtcTimestamp::MIN);
    let mut incomplete = Vec::new();
    for analysis in analyses {
        let Some(window) = analysis.attribution.window.as_ref() else {
            continue;
        };
        if window.starts_at < cutoff {
            incomplete.push(window.label.clone());
            mark_analysis_partial(analysis, "rollout_lookback_incomplete");
        }
    }
    if incomplete.is_empty() {
        return;
    }
    warnings.push(format!(
        "rollout --days {lookback_days} starts after the {} reset-cycle boundary; local window shares cover only scanned data",
        incomplete.join(", ")
    ));
}

fn mark_analysis_partial(analysis: &mut WindowAnalysis, reason: &str) {
    analysis.partial = true;
    if !analysis.partial_reasons.iter().any(|value| value == reason) {
        analysis.partial_reasons.push(reason.to_string());
    }
    if let Some(api_long_context) = analysis.api_long_context.as_deref_mut() {
        mark_analysis_partial(api_long_context, reason);
    }
}

fn preserve_cached_account_data(
    fresh: &mut AccountSnapshot,
    cached: &AccountSnapshot,
    now: UtcTimestamp,
) {
    let limits_refresh_failed = fresh.limits.is_empty() && !fresh.errors.is_empty();
    let reset_credits_refresh_failed =
        fresh.rate_limit_reset_credits.is_none() && fresh.rate_limit_reset_credits_partial;
    if fresh.limits.is_empty() && !cached.limits.is_empty() {
        fresh.limits = cached.limits.clone();
        mark_limits_stale(&mut fresh.limits);
    }
    if (limits_refresh_failed || reset_credits_refresh_failed)
        && fresh.rate_limit_reset_credits.is_none()
    {
        preserve_omitted_reset_credits(fresh, cached, now);
        fresh.rate_limit_reset_credits_partial = true;
    }
    if fresh.usage.is_none() {
        fresh.usage.clone_from(&cached.usage);
    }
}

fn preserve_omitted_reset_credits(
    fresh: &mut AccountSnapshot,
    cached: &AccountSnapshot,
    as_of: UtcTimestamp,
) {
    let Some(cached_reset_credits) = &cached.rate_limit_reset_credits else {
        return;
    };
    fresh.rate_limit_reset_credits = reset_credits_for_failed_refresh(cached_reset_credits, as_of);
    fresh.rate_limit_reset_credits_partial = true;
}

fn reset_credits_for_failed_refresh(
    cached: &RateLimitResetCreditsSnapshot,
    as_of: UtcTimestamp,
) -> Option<RateLimitResetCreditsSnapshot> {
    if cached.as_of > as_of {
        let mut preserved = cached.clone();
        preserved.provenance = Provenance::Stale;
        return Some(preserved);
    }
    let unexpired = unexpired_cached_reset_credit_details(cached, as_of)?;
    let mut preserved = cached.clone();
    preserved.credits = Some(unexpired);
    preserved.provenance = Provenance::Stale;
    Some(preserved)
}

fn unexpired_cached_reset_credit_details(
    cached: &RateLimitResetCreditsSnapshot,
    as_of: UtcTimestamp,
) -> Option<Vec<RateLimitResetCredit>> {
    if cached.available_count == 0 {
        return None;
    }
    let cache_age = as_of.signed_duration_since(cached.as_of);
    if cache_age < Duration::zero()
        || cache_age > Duration::minutes(RESET_CREDIT_DETAILS_CACHE_TTL_MINUTES)
    {
        return None;
    }
    let unexpired = cached
        .credits
        .as_ref()?
        .iter()
        .filter(|credit| {
            credit
                .expires_at
                .as_ref()
                .is_some_and(|expires_at| *expires_at > as_of)
        })
        .cloned()
        .collect::<Vec<_>>();
    (!unexpired.is_empty()).then_some(unexpired)
}

fn mark_limits_stale(limits: &mut [LimitBucket]) {
    for bucket in limits {
        bucket.provenance = Provenance::Stale;
    }
}

fn mark_account_data_stale(account: &mut AccountSnapshot, now: UtcTimestamp) {
    mark_limits_stale(&mut account.limits);
    let reset_credits = account
        .rate_limit_reset_credits
        .as_ref()
        .and_then(|cached| reset_credits_for_failed_refresh(cached, now));
    account.rate_limit_reset_credits = reset_credits;
    account.rate_limit_reset_credits_partial = true;
}

fn quota_sources_disagree(
    observations: &[RateObservation],
    limits: &[LimitBucket],
    now: UtcTimestamp,
) -> bool {
    limits
        .iter()
        .filter(|bucket| bucket.provenance == Provenance::ServerSnapshot)
        .any(|bucket| {
            let matching = observations
                .iter()
                .filter(|observation| observation.timestamp <= now)
                .filter(|observation| observation.limit_id == bucket.limit_id)
                .filter(|observation| observation.provenance != Provenance::ServerSnapshot);
            [
                (
                    bucket.primary.as_ref(),
                    matching
                        .clone()
                        .filter_map(|observation| observation.primary.as_ref())
                        .next_back(),
                ),
                (
                    bucket.secondary.as_ref(),
                    matching
                        .filter_map(|observation| observation.secondary.as_ref())
                        .next_back(),
                ),
            ]
            .into_iter()
            .any(|(server, local)| {
                server.zip(local).is_some_and(|(server, local)| {
                    same_quota_window(server, local)
                        && (server.used_percent - local.used_percent).abs() > 2.0
                })
            })
        })
}

fn same_quota_window(left: &LimitWindow, right: &LimitWindow) -> bool {
    left.window_duration_mins == right.window_duration_mins
        && left
            .resets_at
            .zip(right.resets_at)
            .is_some_and(|(left, right)| (left - right).num_seconds().abs() <= 120)
}

fn merge_account_observations(
    account: &mut AccountSnapshot,
    mut previous: Vec<RateObservation>,
    now: UtcTimestamp,
) {
    previous.extend(account.limits.iter().map(|bucket| RateObservation {
        timestamp: bucket.as_of,
        thread_id: "app-server".to_string(),
        turn_id: None,
        limit_id: bucket.limit_id.clone(),
        primary: bucket.primary.clone(),
        secondary: bucket.secondary.clone(),
        provenance: Provenance::ServerSnapshot,
    }));
    previous.retain(|observation| observation.timestamp >= now - Duration::days(8));
    previous.sort_by(|left, right| {
        left.timestamp
            .cmp(&right.timestamp)
            .then_with(|| left.limit_id.cmp(&right.limit_id))
    });
    previous.dedup_by(|left, right| {
        left.timestamp == right.timestamp && left.limit_id == right.limit_id
    });
    if previous.len() > 4_096 {
        previous.drain(..previous.len() - 4_096);
    }
    account.rate_observations = previous;
}

fn fallback_limits(dataset: &RolloutDataset, now: UtcTimestamp) -> Vec<LimitBucket> {
    let mut latest_by_bucket: BTreeMap<String, &RateObservation> = BTreeMap::new();
    for observation in dataset
        .rate_observations
        .iter()
        .filter(|observation| observation.timestamp <= now)
    {
        let key = observation.limit_id.trim().to_ascii_lowercase();
        let replace = latest_by_bucket
            .get(&key)
            .is_none_or(|current| observation.timestamp > current.timestamp);
        if replace {
            latest_by_bucket.insert(key, observation);
        }
    }

    latest_by_bucket
        .into_values()
        .map(|observation| LimitBucket {
            limit_id: observation.limit_id.clone(),
            limit_name: None,
            plan_type: None,
            primary: observation.primary.clone(),
            secondary: observation.secondary.clone(),
            credits: None,
            rate_limit_reached_type: None,
            provenance: Provenance::Stale,
            as_of: observation.timestamp,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{AccountTokenUsage, Confidence, TokenUsage, UsageCall};

    #[test]
    fn only_full_online_refresh_runs_sources_in_parallel() {
        let full_refresh = SnapshotCollectionPolicy::Full {
            refresh_account: true,
            rollout_cache: None,
        };
        assert!(full_refresh.sources_run_in_parallel(false));
        assert!(!full_refresh.sources_run_in_parallel(true));
        assert!(
            !SnapshotCollectionPolicy::LimitsOnly {
                refresh_account: true,
            }
            .sources_run_in_parallel(false)
        );
        assert!(
            !SnapshotCollectionPolicy::Full {
                refresh_account: false,
                rollout_cache: None,
            }
            .sources_run_in_parallel(false)
        );
        let mut cache = RolloutCache::new();
        assert!(
            !SnapshotCollectionPolicy::IfChanged {
                rollout_cache: &mut cache,
            }
            .sources_run_in_parallel(false)
        );
        assert!(
            !SnapshotCollectionPolicy::CoalescedIfChanged {
                rollout_cache: &mut cache,
            }
            .sources_run_in_parallel(false)
        );
    }

    #[test]
    fn collection_policies_preserve_scan_boundaries_and_pending_changes() {
        let temp = tempfile::tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        // Freeze the scan clock away from coverage and freshness boundaries.
        let now =
            UtcTimestamp::from_timestamp(UtcTimestamp::now().timestamp().div_euclid(60) * 60, 0)
                .unwrap();
        let path = sessions.join("rollout-policy.jsonl");
        let initial = format!(
            "{}\n",
            serde_json::json!({
                "timestamp": now.to_rfc3339(),
                "type": "session_meta",
                "payload": {"id": "policy-thread"}
            })
        );
        std::fs::write(&path, &initial).unwrap();
        let config = CollectConfig {
            codex_home: temp.path().to_owned(),
            offline: true,
            ..CollectConfig::default()
        };

        let limits = collect_local_source(
            &config,
            now,
            &mut SnapshotCollectionPolicy::LimitsOnly {
                refresh_account: false,
            },
            None,
        );
        assert!(limits.dataset.tasks.is_empty());
        assert!(limits.source.is_none());
        assert!(!limits.unchanged);
        let stateless = collect_local_source(
            &config,
            now,
            &mut SnapshotCollectionPolicy::Full {
                refresh_account: false,
                rollout_cache: None,
            },
            None,
        );
        assert_eq!(stateless.dataset.tasks.len(), 1);
        assert!(stateless.local_coverage_starts_at.is_none());

        let mut cache = RolloutCache::new();
        let cached = collect_local_source(
            &config,
            now,
            &mut SnapshotCollectionPolicy::Full {
                refresh_account: false,
                rollout_cache: Some(&mut cache),
            },
            None,
        );
        assert_eq!(cached.dataset.tasks.len(), 1);
        assert_eq!(cached.local_coverage_starts_at, Some(now));
        let next = now + Duration::seconds(1);
        let unchanged = collect_local_source(
            &config,
            next,
            &mut SnapshotCollectionPolicy::IfChanged {
                rollout_cache: &mut cache,
            },
            None,
        );
        assert!(unchanged.unchanged);

        std::fs::write(
            &path,
            format!(
                "{initial}{}\n",
                serde_json::json!({
                    "timestamp": next.to_rfc3339(),
                    "type": "event_msg",
                    "payload": {"type": "task_started", "turn_id": "pending-turn"}
                })
            ),
        )
        .unwrap();
        let coalesced = collect_local_source(
            &config,
            next,
            &mut SnapshotCollectionPolicy::CoalescedIfChanged {
                rollout_cache: &mut cache,
            },
            None,
        );
        assert!(coalesced.unchanged);
        let immediate = collect_local_source(
            &config,
            next,
            &mut SnapshotCollectionPolicy::IfChanged {
                rollout_cache: &mut cache,
            },
            None,
        );
        assert!(!immediate.unchanged);
        assert_eq!(immediate.dataset.turns.len(), 1);
        assert_eq!(immediate.dataset.turns[0].turn_id, "pending-turn");
        let forced = collect_local_source(
            &config,
            next,
            &mut SnapshotCollectionPolicy::Full {
                refresh_account: false,
                rollout_cache: Some(&mut cache),
            },
            None,
        );
        assert!(!forced.unchanged);
        assert_eq!(forced.dataset.turns.len(), 1);
    }

    #[test]
    fn empty_rollout_directory_only_establishes_prospective_zero_coverage() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        let config = CollectConfig {
            codex_home: temp.path().to_owned(),
            lookback_days: 30,
            offline: true,
            ..CollectConfig::default()
        };
        let mut cache = RolloutCache::new();

        let result = collect_snapshot_cached(&config, None, false, &mut cache);

        assert_eq!(result.history_observation.half_hour_buckets.len(), 1);
        let bucket = &result.history_observation.half_hour_buckets[0];
        assert_eq!(bucket.sampled_at, result.snapshot.as_of);
        assert!(bucket.token_usage.is_zero());
        assert!(
            bucket.starts_at >= result.snapshot.as_of - Duration::minutes(15),
            "an empty directory must not manufacture zero buckets for the configured lookback"
        );
    }

    #[test]
    fn account_only_refresh_preserves_local_projection_and_stages_no_local_zeroes() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        let config = CollectConfig {
            codex_home: temp.path().to_owned(),
            offline: true,
            ..CollectConfig::default()
        };
        let mut cache = RolloutCache::new();
        let mut local = collect_snapshot_cached(&config, None, false, &mut cache).snapshot;
        local.stats.parsed_lines = 42;
        local.warnings.push("local rollout warning".to_string());
        let now = UtcTimestamp::now();
        let account = AccountSnapshot {
            limits: vec![weekly_limit(
                now - Duration::seconds(1),
                now + Duration::days(2),
                "codex",
                25.0,
            )],
            ..AccountSnapshot::default()
        };

        let refreshed = collect_account_refresh_for_snapshot(&config, local, account);

        assert_eq!(refreshed.snapshot.stats.parsed_lines, 42);
        assert!(
            refreshed
                .snapshot
                .warnings
                .iter()
                .any(|warning| warning == "local rollout warning")
        );
        assert!(
            refreshed
                .snapshot
                .sources
                .iter()
                .any(|source| source.source == "rollout_jsonl")
        );
        assert_eq!(refreshed.snapshot.limits.len(), 1);
        assert!(!refreshed.history_observation.quota_points.is_empty());
        assert!(refreshed.history_observation.half_hour_buckets.is_empty());
        assert!(refreshed.history_observation.weekly_local_points.is_empty());
        assert_eq!(refreshed.local_session_digests.digest_count(), 0);
        assert!(!account_window_projection_pending(&refreshed.snapshot));
    }

    #[test]
    fn account_only_refresh_rescales_cached_window_without_losing_local_usage() {
        let now = UtcTimestamp::now();
        let reset = now + Duration::days(2);
        let old_limit = weekly_limit(now, reset, "codex", 20.0);
        let calls = vec![usage_call(
            now - Duration::minutes(1),
            "thread",
            "turn",
            "gpt-5.6-sol",
            100,
        )];
        let mut analyses = analyze_windows(&[], &[], &calls, &[], &[old_limit], now);
        let analysis = analyses
            .iter_mut()
            .find(|analysis| analysis.duration_mins == 10_080)
            .unwrap();
        assert_close(analysis.threads[0].usage.estimated_quota_percent, 20.0);

        reproject_cached_window_usage(analysis, 35.0, Provenance::ServerSnapshot);

        assert_eq!(analysis.threads[0].usage.token_usage.total_tokens, 100);
        assert_close(analysis.threads[0].usage.estimated_quota_percent, 35.0);
        assert_close(
            analysis.attribution.window.as_ref().unwrap().used_percent,
            35.0,
        );
        assert!(
            !analysis
                .partial_reasons
                .iter()
                .any(|reason| reason == "quota_window_stale")
        );
    }

    #[test]
    fn account_only_refresh_retains_zero_gauge_fallback_until_local_materialization() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        let config = CollectConfig {
            codex_home: temp.path().to_owned(),
            offline: true,
            ..CollectConfig::default()
        };
        let now = UtcTimestamp::now();
        let reset = now + Duration::hours(2);
        let mut calls = vec![
            usage_call(
                now - Duration::minutes(2),
                "a",
                "a-turn",
                "gpt-6.3-astra",
                300_000,
            ),
            usage_call(
                now - Duration::minutes(1),
                "b",
                "b-turn",
                "gpt-5.6-sol",
                300_000,
            ),
        ];
        // Equal token totals, different model rates and token breakdowns. Only
        // the first request crosses the Longx input threshold.
        calls[1].tokens.input_tokens = 0;
        calls[1].tokens.output_tokens = 300_000;
        let mut cache = RolloutCache::new();
        let empty = collect_snapshot_cached(&config, None, false, &mut cache).snapshot;

        for duration_mins in [300, 10_080] {
            let mut local = empty.clone();
            let mut limit = weekly_limit(now, reset, "codex", 0.0);
            limit.secondary.as_mut().unwrap().window_duration_mins = Some(duration_mins);
            local.limits = vec![limit.clone()];
            local.window_analyses = analyze_windows(&[], &[], &calls, &[], &local.limits, now);
            assert!(!account_window_projection_pending(&local));

            for used_percent in [10.0, 20.0] {
                limit.secondary.as_mut().unwrap().used_percent = used_percent;
                let account = AccountSnapshot {
                    limits: vec![limit.clone()],
                    ..AccountSnapshot::default()
                };
                local = collect_account_refresh_for_snapshot(&config, local, account).snapshot;
                let base = &local.window_analyses[0];
                for analysis in [base, base.api_long_context.as_deref().unwrap()] {
                    assert!(
                        analysis
                            .partial_reasons
                            .iter()
                            .any(|reason| reason == ACCOUNT_REFRESH_TOKEN_SHARE_FALLBACK)
                    );
                    assert!(analysis.partial);
                    assert_close(analysis.attribution.proxy_projected_percent, used_percent);
                    for usage in analysis
                        .threads
                        .iter()
                        .map(|thread| &thread.usage)
                        .chain(analysis.turns.iter().map(|turn| &turn.usage))
                    {
                        assert_eq!(usage.token_usage.total_tokens, 300_000);
                        assert_close(usage.estimated_quota_percent, used_percent / 2.0);
                    }
                    for model in &analysis.models {
                        assert_close(model.estimated_quota_percent, used_percent / 2.0);
                    }
                }
                assert!(account_window_projection_pending(&local));
            }
            assert!(local.partial);

            // The forced local pass uses the original calls even when they
            // have not changed, replacing the fallback and its pending flag.
            local.window_analyses = analyze_windows(&[], &[], &calls, &[], &local.limits, now);
            assert!(!account_window_projection_pending(&local));
            let base = &local.window_analyses[0];
            let long_context = base.api_long_context.as_deref().unwrap();
            assert!(
                long_context.threads[0].usage.estimated_quota_percent
                    > base.threads[0].usage.estimated_quota_percent
            );
            // Longx doubles Astra's input rate. Sol's output rate stays at 750 credits per 1M.
            for (analysis, astra_rate) in [(base, 200.0), (long_context, 400.0)] {
                assert!(!analysis.partial);
                assert!(analysis.threads[0].usage.estimated_quota_percent < 10.0);
                let a = analysis.threads[0].usage.estimated_quota_percent;
                let b = analysis.threads[1].usage.estimated_quota_percent;
                assert_close(a, 20.0 * astra_rate / (astra_rate + 750.0));
                assert_close(a + b, 20.0);
                for (turn, expected) in analysis.turns.iter().zip([a, b]) {
                    assert_close(turn.usage.estimated_quota_percent, expected);
                }
                for (model, expected) in [("gpt-6.3-astra", a), ("gpt-5.6-sol", b)] {
                    let model = analysis
                        .models
                        .iter()
                        .find(|usage| usage.model == model)
                        .unwrap();
                    assert_close(model.estimated_quota_percent, expected);
                }
            }
        }
    }

    #[test]
    fn account_only_refresh_never_attaches_old_usage_to_a_changed_window() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        let config = CollectConfig {
            codex_home: temp.path().to_owned(),
            offline: true,
            ..CollectConfig::default()
        };
        let now = UtcTimestamp::now();
        let old_reset = now + Duration::days(2);
        let old_limit = weekly_limit(now, old_reset, "codex", 20.0);
        let calls = vec![usage_call(
            now - Duration::minutes(1),
            "thread",
            "turn",
            "gpt-5.6-sol",
            100,
        )];
        let mut cache = RolloutCache::new();
        let mut local = collect_snapshot_cached(&config, None, false, &mut cache).snapshot;
        local.window_analyses = analyze_windows(&[], &[], &calls, &[], &[old_limit], now);
        assert_eq!(local.window_analyses.len(), 1);

        let account = AccountSnapshot {
            limits: vec![weekly_limit(
                now,
                old_reset + Duration::minutes(1),
                "codex",
                1.0,
            )],
            ..AccountSnapshot::default()
        };
        let refreshed = collect_account_refresh_for_snapshot(&config, local, account);

        assert!(account_window_projection_pending(&refreshed.snapshot));
        assert!(refreshed.snapshot.partial);
        assert!(refreshed.snapshot.window_analyses.is_empty());
        assert!(refreshed.snapshot.models.is_empty());
        assert!(refreshed.snapshot.api_equivalent_cost.is_none());
    }

    #[test]
    fn account_only_refresh_rejects_unrepresentable_cached_window_boundaries() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("sessions")).unwrap();
        let config = CollectConfig {
            codex_home: temp.path().to_owned(),
            offline: true,
            ..CollectConfig::default()
        };
        let now = UtcTimestamp::now();
        let reset = now + Duration::hours(2);
        let calls = vec![usage_call(
            now - Duration::minutes(1),
            "thread",
            "turn",
            "gpt-5.6-sol",
            100,
        )];
        let mut cache = RolloutCache::new();
        let empty = collect_snapshot_cached(&config, None, false, &mut cache).snapshot;

        for (duration_mins, invalid_reset) in [(300, UtcTimestamp::MIN), (i64::MAX, reset)] {
            let mut local = empty.clone();
            local.limits = vec![weekly_limit(now, reset, "codex", 20.0)];
            local.window_analyses = analyze_windows(&[], &[], &calls, &[], &local.limits, now);
            let previous_window = local.window_analyses[0].attribution.window.clone();
            local.window_analyses[0].duration_mins = duration_mins;
            local.limits[0].secondary = Some(LimitWindow::new(
                35.0,
                Some(duration_mins),
                Some(invalid_reset),
            ));

            assert!(!reproject_cached_windows(&mut local));

            let base = &local.window_analyses[0];
            for analysis in [base, base.api_long_context.as_deref().unwrap()] {
                assert!(analysis.partial);
                assert!(
                    analysis
                        .partial_reasons
                        .iter()
                        .any(|reason| { reason == "account_window_changed_pending_local_refresh" })
                );
                assert_eq!(analysis.attribution.window, previous_window);
                assert_close(analysis.threads[0].usage.estimated_quota_percent, 20.0);
            }
        }
    }

    #[test]
    fn source_collectors_overlap_with_a_bounded_handshake() {
        let (account_started_tx, account_started_rx) = std::sync::mpsc::channel();
        let (account_release_tx, account_release_rx) = std::sync::mpsc::channel();
        let timeout = std::time::Duration::from_secs(5);

        let (local_saw_account, account) = run_sources_in_parallel(
            move || {
                let saw_account = account_started_rx.recv_timeout(timeout).is_ok();
                account_release_tx.send(()).unwrap();
                saw_account
            },
            move || {
                account_started_tx.send(()).unwrap();
                account_release_rx.recv_timeout(timeout).is_ok()
            },
        );

        assert!(local_saw_account);
        assert!(account.unwrap());
    }

    #[test]
    fn account_collector_panic_becomes_a_refresh_error() {
        let account: thread::Result<AccountCollection> =
            Err(Box::new("simulated account collector panic") as Box<dyn std::any::Any + Send>);

        let account = flatten_account_thread(account);
        let error = account.result.unwrap_err();
        assert_eq!(error.to_string(), "app-server collector thread panicked");
        assert_eq!(account.elapsed_us, 0);
    }

    fn weekly_limit(
        now: UtcTimestamp,
        reset: UtcTimestamp,
        limit_id: &str,
        used_percent: f64,
    ) -> LimitBucket {
        LimitBucket {
            limit_id: limit_id.to_string(),
            limit_name: None,
            plan_type: None,
            primary: None,
            secondary: Some(LimitWindow::new(used_percent, Some(10_080), Some(reset))),
            credits: None,
            rate_limit_reached_type: None,
            provenance: Provenance::ServerSnapshot,
            as_of: now,
        }
    }

    fn usage_call(
        timestamp: UtcTimestamp,
        thread_id: &str,
        turn_id: &str,
        model: &str,
        total_tokens: u64,
    ) -> UsageCall {
        UsageCall {
            timestamp,
            thread_id: thread_id.to_string(),
            turn_id: Some(turn_id.to_string()),
            usage_event_id: None,
            usage_event_identity_exact: false,
            model: Some(model.to_string()),
            service_tier: None,
            tokens: TokenUsage {
                input_tokens: total_tokens,
                total_tokens,
                ..TokenUsage::default()
            },
            request_usage_exact: true,
        }
    }

    fn reset_credit(
        granted_at: UtcTimestamp,
        expires_at: Option<UtcTimestamp>,
    ) -> RateLimitResetCredit {
        RateLimitResetCredit {
            granted_at,
            expires_at,
            status: "available".to_string(),
            reset_type: "codexRateLimits".to_string(),
            title: Some("Reset Codex limits".to_string()),
            description: Some("One reset opportunity".to_string()),
        }
    }

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn failed_fresh_fields_preserve_cached_data_as_stale() {
        let now = UtcTimestamp::now();
        let cached_credit = reset_credit(now - Duration::hours(1), Some(now + Duration::days(30)));
        let cached = AccountSnapshot {
            limits: vec![LimitBucket {
                limit_id: "codex".to_string(),
                limit_name: None,
                plan_type: Some("pro".to_string()),
                primary: Some(LimitWindow::new(
                    40.0,
                    Some(300),
                    Some(now + Duration::hours(2)),
                )),
                secondary: None,
                credits: None,
                rate_limit_reached_type: None,
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }],
            usage: Some(AccountTokenUsage {
                lifetime_tokens: Some(42),
                ..AccountTokenUsage::default()
            }),
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 3,
                credits: Some(vec![cached_credit.clone()]),
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };
        let mut fresh = AccountSnapshot {
            errors: vec!["rate limit unavailable".to_string()],
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut fresh, &cached, now);

        assert_eq!(fresh.limits.len(), 1);
        assert_eq!(fresh.limits[0].provenance, Provenance::Stale);
        assert_eq!(
            fresh.rate_limit_reset_credits.as_ref().unwrap().provenance,
            Provenance::Stale
        );
        assert_eq!(
            fresh
                .rate_limit_reset_credits
                .as_ref()
                .unwrap()
                .credits
                .as_deref(),
            Some([cached_credit.clone()].as_slice())
        );
        assert!(fresh.rate_limit_reset_credits_partial);
        assert_eq!(fresh.usage.unwrap().lifetime_tokens, Some(42));

        let mut successful_without_reset_credits = AccountSnapshot {
            limits: cached.limits.clone(),
            ..AccountSnapshot::default()
        };
        preserve_cached_account_data(&mut successful_without_reset_credits, &cached, now);
        assert!(
            successful_without_reset_credits
                .rate_limit_reset_credits
                .is_none()
        );
        assert!(!successful_without_reset_credits.rate_limit_reset_credits_partial);

        let mut successful_with_unknown_details = AccountSnapshot {
            limits: cached.limits.clone(),
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 3,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: now + Duration::minutes(1),
            }),
            ..AccountSnapshot::default()
        };
        preserve_cached_account_data(&mut successful_with_unknown_details, &cached, now);
        let count_only = successful_with_unknown_details
            .rate_limit_reset_credits
            .as_ref()
            .unwrap();
        assert!(count_only.credits.is_none());
        assert_eq!(count_only.as_of, now + Duration::minutes(1));
        assert_eq!(count_only.provenance, Provenance::ServerSnapshot);
        assert!(!successful_with_unknown_details.rate_limit_reset_credits_partial);

        let mut successful_with_empty_details = AccountSnapshot {
            limits: cached.limits.clone(),
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 3,
                credits: Some(Vec::new()),
                provenance: Provenance::ServerSnapshot,
                as_of: now + Duration::minutes(2),
            }),
            ..AccountSnapshot::default()
        };
        preserve_cached_account_data(&mut successful_with_empty_details, &cached, now);
        assert_eq!(
            successful_with_empty_details
                .rate_limit_reset_credits
                .as_ref()
                .unwrap()
                .credits
                .as_deref(),
            Some([].as_slice())
        );
        assert!(!successful_with_empty_details.rate_limit_reset_credits_partial);

        let mut stale = cached;
        mark_account_data_stale(&mut stale, now);
        assert_eq!(
            stale.rate_limit_reset_credits.as_ref().unwrap().provenance,
            Provenance::Stale
        );
        assert_eq!(
            stale.rate_limit_reset_credits.unwrap().credits.as_deref(),
            Some([cached_credit].as_slice())
        );
    }

    #[test]
    fn fresh_count_only_reset_credits_do_not_reuse_cached_details() {
        let now = UtcTimestamp::now();
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![reset_credit(
                    now - Duration::days(3),
                    Some(now + Duration::days(2)),
                )]),
                provenance: Provenance::ServerSnapshot,
                as_of: now - Duration::minutes(1),
            }),
            ..AccountSnapshot::default()
        };
        let mut fresh = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut fresh, &cached, now);

        let reset_credits = fresh.rate_limit_reset_credits.unwrap();
        assert!(reset_credits.credits.is_none());
        assert_eq!(reset_credits.as_of, now);
        assert_eq!(reset_credits.provenance, Provenance::ServerSnapshot);
        assert!(!fresh.rate_limit_reset_credits_partial);
    }

    #[test]
    fn repeated_count_only_refreshes_keep_each_fresh_server_timestamp() {
        let now = UtcTimestamp::now();
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![reset_credit(
                    now - Duration::days(1),
                    Some(now + Duration::days(1)),
                )]),
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };
        let mut first_refresh = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: now + Duration::minutes(1),
            }),
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut first_refresh, &cached, now);

        assert_eq!(
            first_refresh
                .rate_limit_reset_credits
                .as_ref()
                .unwrap()
                .as_of,
            now + Duration::minutes(1)
        );
        assert!(
            first_refresh
                .rate_limit_reset_credits
                .as_ref()
                .unwrap()
                .credits
                .is_none()
        );
        let mut second_refresh = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: now + Duration::minutes(2),
            }),
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut second_refresh, &first_refresh, now);

        let reset_credits = second_refresh.rate_limit_reset_credits.unwrap();
        assert_eq!(reset_credits.as_of, now + Duration::minutes(2));
        assert!(reset_credits.credits.is_none());
        assert_eq!(reset_credits.provenance, Provenance::ServerSnapshot);
        assert!(!second_refresh.rate_limit_reset_credits_partial);
    }

    #[test]
    fn cached_reset_credit_details_expire_after_the_short_ttl() {
        let now = UtcTimestamp::now();
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![reset_credit(
                    now - Duration::days(1),
                    Some(now + Duration::days(1)),
                )]),
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };
        let after_ttl =
            now + Duration::minutes(RESET_CREDIT_DETAILS_CACHE_TTL_MINUTES) + Duration::seconds(1);
        let mut unknown_details = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: after_ttl,
            }),
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut unknown_details, &cached, now);

        let reset_credits = unknown_details.rate_limit_reset_credits.unwrap();
        assert_eq!(reset_credits.as_of, after_ttl);
        assert!(reset_credits.credits.is_none());
        assert_eq!(reset_credits.provenance, Provenance::ServerSnapshot);
        assert!(!unknown_details.rate_limit_reset_credits_partial);

        let mut omitted_snapshot = AccountSnapshot {
            limits: vec![weekly_limit(
                after_ttl,
                after_ttl + Duration::days(1),
                "codex",
                20.0,
            )],
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut omitted_snapshot, &cached, now);

        assert!(omitted_snapshot.rate_limit_reset_credits.is_none());
        assert!(!omitted_snapshot.rate_limit_reset_credits_partial);

        let mut failed_limits_refresh = AccountSnapshot {
            errors: vec!["rate limit unavailable".to_string()],
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut failed_limits_refresh, &cached, after_ttl);

        assert!(failed_limits_refresh.rate_limit_reset_credits.is_none());
        assert!(failed_limits_refresh.rate_limit_reset_credits_partial);
    }

    #[test]
    fn cached_reset_credit_details_are_not_preserved_when_fresh_count_changes_or_is_zero() {
        let now = UtcTimestamp::now();
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 2,
                credits: Some(vec![reset_credit(
                    now - Duration::days(1),
                    Some(now + Duration::days(1)),
                )]),
                provenance: Provenance::ServerSnapshot,
                as_of: now - Duration::minutes(1),
            }),
            ..AccountSnapshot::default()
        };

        for available_count in [0, 1] {
            let mut fresh = AccountSnapshot {
                rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                    available_count,
                    credits: None,
                    provenance: Provenance::ServerSnapshot,
                    as_of: now,
                }),
                ..AccountSnapshot::default()
            };

            preserve_cached_account_data(&mut fresh, &cached, now);

            assert!(fresh.rate_limit_reset_credits.unwrap().credits.is_none());
            assert!(!fresh.rate_limit_reset_credits_partial);
        }
    }

    #[test]
    fn expired_cached_reset_credit_details_are_not_preserved() {
        let now = UtcTimestamp::now();
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![reset_credit(now - Duration::days(2), Some(now))]),
                provenance: Provenance::ServerSnapshot,
                as_of: now - Duration::minutes(1),
            }),
            ..AccountSnapshot::default()
        };
        let mut fresh = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut fresh, &cached, now);

        assert!(fresh.rate_limit_reset_credits.unwrap().credits.is_none());
        assert!(!fresh.rate_limit_reset_credits_partial);
    }

    #[test]
    fn repeated_account_fetch_timeouts_drop_reset_details_past_the_ttl() {
        let now = UtcTimestamp::now();
        let cached_credit = reset_credit(now - Duration::days(1), Some(now + Duration::days(1)));
        let mut account = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![cached_credit.clone()]),
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };

        mark_account_data_stale(&mut account, now + Duration::minutes(1));

        let reset_credits = account.rate_limit_reset_credits.as_ref().unwrap();
        assert_eq!(reset_credits.as_of, now);
        assert_eq!(reset_credits.credits, Some(vec![cached_credit]));
        assert_eq!(reset_credits.provenance, Provenance::Stale);
        assert!(account.rate_limit_reset_credits_partial);

        mark_account_data_stale(
            &mut account,
            now + Duration::minutes(RESET_CREDIT_DETAILS_CACHE_TTL_MINUTES) + Duration::seconds(1),
        );

        assert!(account.rate_limit_reset_credits.is_none());
        assert!(account.rate_limit_reset_credits_partial);
    }

    #[test]
    fn future_reset_credits_survive_failed_refresh_for_clock_recovery() {
        let now = UtcTimestamp::now();
        let observed_at = now + Duration::hours(1);
        let cached_credit = reset_credit(observed_at, Some(observed_at + Duration::days(1)));
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![cached_credit.clone()]),
                provenance: Provenance::ServerSnapshot,
                as_of: observed_at,
            }),
            ..AccountSnapshot::default()
        };
        let mut failed_refresh = AccountSnapshot {
            errors: vec!["rate limit unavailable".to_string()],
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut failed_refresh, &cached, now);

        let preserved = failed_refresh.rate_limit_reset_credits.as_ref().unwrap();
        assert_eq!(preserved.as_of, observed_at);
        assert_eq!(
            preserved.credits.as_deref(),
            Some([cached_credit].as_slice())
        );
        assert_eq!(preserved.provenance, Provenance::Stale);
        assert!(failed_refresh.rate_limit_reset_credits_partial);

        let mut stale = cached;
        mark_account_data_stale(&mut stale, now);
        assert_eq!(
            stale.rate_limit_reset_credits.as_ref().unwrap().as_of,
            observed_at
        );
        assert_eq!(
            stale.rate_limit_reset_credits.as_ref().unwrap().provenance,
            Provenance::Stale
        );
    }

    #[test]
    fn failed_limits_refresh_does_not_preserve_expired_reset_details() {
        let now = UtcTimestamp::now();
        let cached = AccountSnapshot {
            limits: vec![weekly_limit(
                now - Duration::minutes(1),
                now + Duration::days(1),
                "codex",
                20.0,
            )],
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(vec![reset_credit(now - Duration::days(1), Some(now))]),
                provenance: Provenance::ServerSnapshot,
                as_of: now - Duration::minutes(1),
            }),
            ..AccountSnapshot::default()
        };
        let mut failed_refresh = AccountSnapshot {
            errors: vec!["rate limit unavailable".to_string()],
            ..AccountSnapshot::default()
        };

        preserve_cached_account_data(&mut failed_refresh, &cached, now);

        assert_eq!(failed_refresh.limits.len(), 1);
        assert_eq!(failed_refresh.limits[0].provenance, Provenance::Stale);
        assert!(failed_refresh.rate_limit_reset_credits.is_none());
        assert!(failed_refresh.rate_limit_reset_credits_partial);
    }

    #[test]
    fn cached_reset_credits_flow_into_the_final_snapshot() {
        let now = UtcTimestamp::now();
        let cached_credit = reset_credit(now - Duration::hours(1), None);
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 2,
                credits: Some(vec![cached_credit.clone()]),
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };
        let config = CollectConfig {
            offline: true,
            ..CollectConfig::default()
        };

        let result = collect_limits_snapshot(&config, Some(cached), false);

        let reset_credits = result.snapshot.rate_limit_reset_credits.unwrap();
        assert_eq!(reset_credits.available_count, 2);
        assert_eq!(reset_credits.as_of, now);
        assert_eq!(reset_credits.credits, Some(vec![cached_credit]));
    }

    #[test]
    fn cached_reset_credits_without_limits_are_still_a_cached_account_source() {
        let now = UtcTimestamp::now();
        let cached = AccountSnapshot {
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: now,
            }),
            ..AccountSnapshot::default()
        };

        let result = collect_limits_snapshot(&CollectConfig::default(), Some(cached), false);

        let source = result
            .snapshot
            .sources
            .iter()
            .find(|source| source.source == "app_server")
            .unwrap();
        assert_eq!(source.status, "cached");
        assert!(source.message.is_none());
        assert!(result.snapshot.rate_limit_reset_credits.is_some());
    }

    #[test]
    fn rollout_fallback_keeps_the_latest_observation_for_each_bucket() {
        let now = UtcTimestamp::now();
        let observation = |limit_id: &str, minutes_ago: i64, used_percent: f64| RateObservation {
            timestamp: now - Duration::minutes(minutes_ago),
            thread_id: "thread".to_string(),
            turn_id: None,
            limit_id: limit_id.to_string(),
            primary: Some(LimitWindow::new(
                used_percent,
                Some(300),
                Some(now + Duration::hours(2)),
            )),
            secondary: None,
            provenance: Provenance::LocalExact,
        };
        let dataset = RolloutDataset {
            rate_observations: vec![
                observation("codex", 10, 10.0),
                observation("codex_bengalfox", 5, 30.0),
                observation("CODEX", 1, 20.0),
            ],
            ..RolloutDataset::default()
        };

        let limits = fallback_limits(&dataset, now);

        assert_eq!(limits.len(), 2);
        let codex = limits
            .iter()
            .find(|bucket| bucket.limit_id.eq_ignore_ascii_case("codex"))
            .unwrap();
        let spark = limits
            .iter()
            .find(|bucket| bucket.limit_id == "codex_bengalfox")
            .unwrap();
        assert_eq!(codex.primary.as_ref().unwrap().used_percent, 20.0);
        assert_eq!(spark.primary.as_ref().unwrap().used_percent, 30.0);
        assert!(
            limits
                .iter()
                .all(|bucket| bucket.provenance == Provenance::Stale)
        );
    }

    #[test]
    fn rollout_fallback_ignores_observations_after_as_of() {
        let now = UtcTimestamp::now();
        let observation =
            |limit_id: &str, timestamp: UtcTimestamp, used_percent: f64| RateObservation {
                timestamp,
                thread_id: "thread".to_string(),
                turn_id: None,
                limit_id: limit_id.to_string(),
                primary: Some(LimitWindow::new(
                    used_percent,
                    Some(300),
                    Some(now + Duration::hours(2)),
                )),
                secondary: None,
                provenance: Provenance::LocalExact,
            };
        let dataset = RolloutDataset {
            rate_observations: vec![
                observation("codex", now - Duration::minutes(1), 20.0),
                observation("codex", now + Duration::hours(1), 90.0),
                observation("future-only", now + Duration::hours(1), 75.0),
            ],
            ..RolloutDataset::default()
        };

        let limits = fallback_limits(&dataset, now);

        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].limit_id, "codex");
        assert_eq!(limits[0].as_of, now - Duration::minutes(1));
        assert_eq!(limits[0].primary.as_ref().unwrap().used_percent, 20.0);
    }

    #[test]
    fn cached_account_limits_after_as_of_stay_cached_but_not_visible() {
        let observed_at = UtcTimestamp::now();
        let current = weekly_limit(
            observed_at - Duration::minutes(1),
            observed_at + Duration::days(2),
            "codex",
            20.0,
        );
        let future = weekly_limit(
            observed_at + Duration::days(1),
            observed_at + Duration::days(3),
            "future-only",
            90.0,
        );
        let cached = AccountSnapshot {
            limits: vec![current, future],
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: Some(Vec::new()),
                provenance: Provenance::ServerSnapshot,
                as_of: observed_at + Duration::days(1),
            }),
            ..AccountSnapshot::default()
        };
        let config = CollectConfig::default();

        let result = collect_limits_snapshot(&config, Some(cached), false);

        assert_eq!(result.snapshot.limits.len(), 1);
        assert_eq!(result.snapshot.limits[0].limit_id, "codex");
        assert!(
            result
                .snapshot
                .limits
                .iter()
                .all(|bucket| bucket.as_of <= result.snapshot.as_of)
        );
        assert_eq!(result.account.limits.len(), 2);
        assert!(result.snapshot.rate_limit_reset_credits.is_none());
        assert!(result.snapshot.rate_limit_reset_credits_partial);
        assert!(result.account.rate_limit_reset_credits.is_some());
        let source = result
            .snapshot
            .sources
            .iter()
            .find(|source| source.source == "app_server")
            .unwrap();
        assert_eq!(source.status, "partial");
        assert!(result.snapshot.warnings.iter().any(|warning| {
            warning.contains("cached account quota bucket")
                && warning.contains("retained for clock recovery")
        }));
        assert!(
            result
                .snapshot
                .warnings
                .iter()
                .any(|warning| warning.contains("cached reset-credit data"))
        );

        let future_only = AccountSnapshot {
            limits: result
                .account
                .limits
                .into_iter()
                .filter(|bucket| bucket.limit_id == "future-only")
                .collect(),
            rate_limit_reset_credits: result.account.rate_limit_reset_credits,
            ..AccountSnapshot::default()
        };
        let future_only = collect_limits_snapshot(&config, Some(future_only), false);
        assert!(future_only.snapshot.limits.is_empty());
        assert!(future_only.snapshot.rate_limit_reset_credits.is_none());
        let source = future_only
            .snapshot
            .sources
            .iter()
            .find(|source| source.source == "app_server")
            .unwrap();
        assert_eq!(source.status, "stale");
    }

    #[test]
    fn account_evidence_boundary_tracks_the_earliest_future_sample() {
        let now = UtcTimestamp::now();
        let reset_boundary = now + Duration::minutes(1);
        let limit_boundary = now + Duration::minutes(2);
        let account = AccountSnapshot {
            limits: vec![
                weekly_limit(now, now + Duration::days(1), "current", 20.0),
                weekly_limit(
                    limit_boundary,
                    limit_boundary + Duration::days(1),
                    "future",
                    40.0,
                ),
            ],
            rate_limit_reset_credits: Some(RateLimitResetCreditsSnapshot {
                available_count: 1,
                credits: None,
                provenance: Provenance::ServerSnapshot,
                as_of: reset_boundary,
            }),
            ..AccountSnapshot::default()
        };

        assert_eq!(
            next_account_evidence_boundary(Some(&account), now),
            Some(reset_boundary)
        );
        assert_eq!(
            next_account_evidence_boundary(Some(&account), reset_boundary),
            Some(limit_boundary)
        );
        assert_eq!(
            next_account_evidence_boundary(Some(&account), limit_boundary),
            None
        );
    }

    #[test]
    fn successful_refresh_with_only_future_data_is_reported_as_error() {
        for account_status in ["ok", "partial"] {
            let mut source = SourceStatus {
                source: "app_server".to_string(),
                status: account_status.to_string(),
                as_of: UtcTimestamp::now(),
                message: None,
            };

            adjust_account_source_for_as_of(&mut source, account_status, false, true);

            assert_eq!(source.status, "error");
            assert!(
                source
                    .message
                    .as_deref()
                    .is_some_and(|message| message.contains("no account data usable"))
            );
        }
    }

    #[test]
    fn quota_disagreement_ignores_future_observations_at_clock_rollback_boundary() {
        let now = UtcTimestamp::now();
        let reset = now + Duration::hours(2);
        let limits = vec![LimitBucket {
            limit_id: "codex".to_string(),
            limit_name: None,
            plan_type: None,
            primary: Some(LimitWindow::new(20.0, Some(300), Some(reset))),
            secondary: None,
            credits: None,
            rate_limit_reached_type: None,
            provenance: Provenance::ServerSnapshot,
            as_of: now,
        }];
        let observation = |timestamp: UtcTimestamp, used_percent: f64| RateObservation {
            timestamp,
            thread_id: "thread".to_string(),
            turn_id: None,
            limit_id: "codex".to_string(),
            primary: Some(LimitWindow::new(used_percent, Some(300), Some(reset))),
            secondary: None,
            provenance: Provenance::LocalExact,
        };

        assert!(!quota_sources_disagree(
            &[
                observation(now - Duration::seconds(1), 20.0),
                observation(now + Duration::seconds(1), 90.0),
            ],
            &limits,
            now,
        ));
        assert!(quota_sources_disagree(
            &[observation(now, 90.0)],
            &limits,
            now,
        ));
    }

    #[test]
    fn codex_gauge_estimate_is_immediate_and_survives_partial_markers() {
        let now = UtcTimestamp::now();
        let reset = now + Duration::days(2);
        let limits = vec![weekly_limit(now, reset, "codex", 40.0)];
        let calls = vec![
            usage_call(
                now - Duration::hours(2),
                "a",
                "a-turn",
                "gpt-6.3-astra",
                100,
            ),
            usage_call(now - Duration::hours(1), "b", "b-turn", "gpt-5.6-sol", 300),
        ];
        let mut analyses = analyze_windows(&[], &[], &calls, &[], &limits, now);

        assert_eq!(analyses.len(), 1);
        let analysis = &analyses[0];
        assert_close(analysis.attribution.proxy_projected_percent, 40.0);
        assert_eq!(
            analysis.attribution.method,
            "current_codex_gauge_credit_rate_weighted_proxy"
        );
        assert_eq!(analysis.attribution.confidence, Confidence::Low);
        let astra_weight = 100.0 * 200.0;
        let sol_weight = 300.0 * 125.0;
        let astra_quota = 40.0 * astra_weight / (astra_weight + sol_weight);
        let sol_quota = 40.0 * sol_weight / (astra_weight + sol_weight);
        assert_close(
            analysis.threads[0].usage.estimated_quota_percent,
            astra_quota,
        );
        assert_close(analysis.threads[1].usage.estimated_quota_percent, sol_quota);

        let mut stale_limits = limits;
        stale_limits[0].provenance = Provenance::Stale;
        analyses = analyze_windows(&[], &[], &calls, &[], &stale_limits, now);
        mark_analysis_partial(&mut analyses[0], "rollout_lookback_incomplete");

        let analysis = &analyses[0];
        assert!(analysis.partial);
        assert!(
            analysis
                .partial_reasons
                .contains(&"quota_window_stale".to_string())
        );
        assert!(
            analysis
                .partial_reasons
                .contains(&"rollout_lookback_incomplete".to_string())
        );
        assert_close(
            analysis.threads[0].usage.estimated_quota_percent,
            astra_quota,
        );
        assert_close(analysis.threads[1].usage.estimated_quota_percent, sol_quota);
        assert_eq!(analysis.attribution.confidence, Confidence::Low);
    }

    #[test]
    fn spark_calls_and_bengalfox_bucket_do_not_enter_codex_estimates() {
        let now = UtcTimestamp::now();
        let reset = now + Duration::days(2);
        let limits = vec![
            weekly_limit(now, reset, "codex", 34.0),
            weekly_limit(now, reset, "codex_bengalfox", 20.0),
        ];
        let calls = vec![
            usage_call(
                now - Duration::minutes(2),
                "regular",
                "regular-turn",
                "gpt-5.6-sol",
                300,
            ),
            usage_call(
                now - Duration::minutes(1),
                "spark",
                "spark-turn",
                "gpt-5.3-codex-spark",
                100,
            ),
        ];

        let analyses = analyze_windows(&[], &[], &calls, &[], &limits, now);

        assert_eq!(analyses.len(), 1);
        let analysis = &analyses[0];
        assert_eq!(
            analysis.attribution.window.as_ref().unwrap().limit_id,
            "codex"
        );
        assert_eq!(analysis.attribution.local_token_usage.total_tokens, 300);
        assert_eq!(analysis.threads.len(), 2);
        let regular = analysis
            .threads
            .iter()
            .find(|thread| thread.thread_id == "regular")
            .unwrap();
        assert_eq!(regular.usage.token_usage.total_tokens, 300);
        let spark = analysis
            .threads
            .iter()
            .find(|thread| thread.thread_id == "spark")
            .unwrap();
        assert_eq!(spark.usage.token_usage.total_tokens, 0);
        assert_eq!(spark.usage.estimated_quota_percent, 0.0);
        assert_eq!(spark.usage.quota_confidence, Confidence::Unknown);
        assert_eq!(spark.usage.api_equivalent_cost.observed_samples, 1);
        assert_eq!(spark.usage.api_equivalent_cost.priced_samples, 0);
        assert!(
            analysis
                .api_equivalent_cost
                .model_breakdown
                .iter()
                .any(|model| model.model == "gpt-5.3-codex-spark")
        );
        assert_eq!(analysis.models.len(), 1);
        assert_eq!(analysis.models[0].model, "gpt-5.6-sol");
        assert_close(analysis.models[0].estimated_quota_percent, 34.0);
    }
    #[test]
    fn short_rollout_lookback_marks_weekly_cycle_coverage_incomplete() {
        let now = UtcTimestamp::now();
        let limits = vec![LimitBucket {
            limit_id: "codex".to_string(),
            limit_name: None,
            plan_type: None,
            primary: None,
            secondary: Some(LimitWindow::new(
                20.0,
                Some(10_080),
                Some(now + Duration::days(2)),
            )),
            credits: None,
            rate_limit_reached_type: None,
            provenance: Provenance::ServerSnapshot,
            as_of: now,
        }];
        let analyses = analyze_windows(&[], &[], &[], &[], &limits, now);
        let mut short = analyses.clone();
        let mut warnings = Vec::new();

        mark_incomplete_window_coverage(&mut warnings, &mut short, now, 1);
        assert!(warnings[0].contains("week reset-cycle boundary"));
        assert!(short[0].partial);
        assert!(
            short[0]
                .partial_reasons
                .contains(&"rollout_lookback_incomplete".to_string())
        );

        let mut complete = analyses.clone();
        warnings.clear();
        mark_incomplete_window_coverage(&mut warnings, &mut complete, now, 7);
        mark_incomplete_window_coverage(&mut warnings, &mut complete, now, i64::MAX);
        assert!(!complete[0].partial);
        assert!(warnings.is_empty());
    }
}
