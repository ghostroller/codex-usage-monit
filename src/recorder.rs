//! Foreground recorder polling, persistence and automatic synchronization.
use crate::automatic_remote_sync::{
    AutomaticRemoteInitializationPolicy, AutomaticRemoteSyncStopToken, AutomaticRemoteSyncWorker,
    AutomaticRemoteSyncWorkerStep, FilesystemAutomaticRemoteSyncExecutor,
    InterruptibleRemoteSyncSleeper,
};
use crate::config::CollectConfig;
use crate::domain::AccountSnapshot;
use crate::history_profile_lease::HistoryProfileLeaseGuard;
use crate::history_runtime::HistoryRuntime;
use crate::perf::HistoryMetrics;
use crate::project_mapping::ProjectMappingStore;
use crate::remote_bandwidth_budget::budget_pause_from_io_error;
use crate::remote_fact_sync::SshRemoteFactTransport;
use crate::remote_sync::{RemoteSyncError, SshRemoteDeltaTransport};
use crate::remote_sync_attempt::remote_ssh_environment;
use crate::remote_sync_health::{
    RemoteSyncAttemptResult, RemoteSyncErrorCategory, RemoteSyncHealthStore,
};
use crate::remote_sync_scheduler::{
    MonotonicRemoteSyncClock, RemoteSyncScheduler, RemoteSyncSchedulerTick,
};
use crate::remote_transport::ensure_current_process_remote_containment;
use crate::remotes_config::{RemotesConfig, RemotesConfigStore};
use crate::rollout::RolloutCache;
use crate::service::{RecorderStatusFile, write_recorder_status};
use crate::snapshot::{collect_snapshot_cached, collect_snapshot_cached_if_changed};
use crate::source_history::LocalObservationMode;
use crate::time::{Duration as SignedDuration, UtcTimestamp};
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct AutomaticRemoteSyncDiagnosticState {
    pub(crate) global: Option<String>,
    pub(crate) host_failures: BTreeMap<String, String>,
    pub(crate) health_persistence_failed: bool,
}

pub(crate) type AutomaticRemoteSyncDiagnostic = Arc<Mutex<AutomaticRemoteSyncDiagnosticState>>;

pub(crate) struct RecorderRemoteSyncWorkerGuard {
    pub(crate) stop: AutomaticRemoteSyncStopToken,
    pub(crate) worker: Option<thread::JoinHandle<()>>,
}

const RECORDER_REMOTE_WORKER_JOIN_GRACE: Duration = Duration::from_millis(500);
const RECORDER_REMOTE_WORKER_JOIN_POLL: Duration = Duration::from_millis(10);

impl Drop for RecorderRemoteSyncWorkerGuard {
    fn drop(&mut self) {
        self.stop.request_stop();
        let Some(worker) = self.worker.take() else {
            return;
        };
        // A self-join would deadlock. Production owns this guard on the
        // recorder thread, but keep Drop safe if ownership changes later.
        if worker.thread().id() != thread::current().id() {
            let deadline = Instant::now() + RECORDER_REMOTE_WORKER_JOIN_GRACE;
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(RECORDER_REMOTE_WORKER_JOIN_POLL);
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
            // A poisoned filesystem/config lock must not make recorder Drop
            // unbounded. Dropping an unfinished JoinHandle detaches it; the
            // shared stop flag still prevents a second host from starting.
            // In-flight transports receive the same flag and perform bounded
            // process-tree/pipe cleanup; any escaped helper is surfaced as a
            // cleanup diagnostic rather than making this Drop unbounded.
        }
    }
}

fn start_recorder_remote_sync_worker(
    state_root: PathBuf,
    collect_config: &CollectConfig,
    diagnostic: &AutomaticRemoteSyncDiagnostic,
    remotes_config_file: Option<PathBuf>,
    project_mapping_store: ProjectMappingStore,
    stop: AutomaticRemoteSyncStopToken,
) -> Option<RecorderRemoteSyncWorkerGuard> {
    if ensure_current_process_remote_containment().is_err() {
        set_automatic_remote_sync_diagnostic(
            diagnostic,
            Some("automatic remote sync unavailable: process containment failed".into()),
        );
        return None;
    }
    let state_root = match fs::canonicalize(state_root) {
        Ok(state_root) => state_root,
        Err(_) => {
            set_automatic_remote_sync_diagnostic(
                diagnostic,
                Some("automatic remote sync unavailable: state-root validation failed".into()),
            );
            return None;
        }
    };
    let codex_home = match fs::canonicalize(&collect_config.codex_home) {
        Ok(codex_home) => codex_home,
        Err(_) => {
            set_automatic_remote_sync_diagnostic(
                diagnostic,
                Some("automatic remote sync unavailable: Codex home validation failed".into()),
            );
            return None;
        }
    };
    let config_store = remotes_config_file
        .map(RemotesConfigStore::new)
        .unwrap_or_else(RemotesConfigStore::discover);
    let health_store = RemoteSyncHealthStore::new(state_root.clone());
    let mut remote_collect_config = collect_config.clone();
    remote_collect_config.codex_home = codex_home;
    let cancellation = stop.cancellation_flag();
    let environment = remote_ssh_environment(&remote_collect_config, false, Some(&cancellation));
    let executor = FilesystemAutomaticRemoteSyncExecutor::with_transports_and_project_mapping_store(
        state_root,
        remote_collect_config,
        config_store.clone(),
        AutomaticRemoteInitializationPolicy::RequireSqliteActive,
        SshRemoteDeltaTransport::new(environment.clone()),
        SshRemoteFactTransport::new(environment),
        project_mapping_store,
    );
    let worker_stop = stop.clone();
    let worker_diagnostic = Arc::clone(diagnostic);
    let worker_config_store = config_store.clone();
    let spawn_result = thread::Builder::new()
        .name("codex-remote-sync".to_string())
        .spawn(move || {
            let mut worker = AutomaticRemoteSyncWorker::new(
                RemoteSyncScheduler::new(MonotonicRemoteSyncClock::default()),
                executor,
                config_store,
                InterruptibleRemoteSyncSleeper,
                worker_stop,
            );
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                worker.run_with_observer(|step| {
                    observe_automatic_remote_sync_step_with_health(
                        &worker_diagnostic,
                        &health_store,
                        &worker_config_store,
                        step,
                    );
                });
            }));
            if outcome.is_err() {
                set_automatic_remote_sync_diagnostic(
                    &worker_diagnostic,
                    Some("automatic remote sync worker stopped unexpectedly".into()),
                );
            }
        });
    match spawn_result {
        Ok(worker) => Some(RecorderRemoteSyncWorkerGuard {
            stop,
            worker: Some(worker),
        }),
        Err(_) => {
            set_automatic_remote_sync_diagnostic(
                diagnostic,
                Some("automatic remote sync unavailable: worker thread could not start".into()),
            );
            None
        }
    }
}

pub(crate) fn observe_automatic_remote_sync_step_with_health(
    diagnostic: &AutomaticRemoteSyncDiagnostic,
    health_store: &RemoteSyncHealthStore,
    config_store: &RemotesConfigStore,
    step: &AutomaticRemoteSyncWorkerStep,
) {
    observe_automatic_remote_sync_step(diagnostic, step);
    let persisted = persist_automatic_remote_sync_health(health_store, config_store, step);
    match persisted {
        Ok(Some(config)) => {
            let refreshed = refresh_automatic_remote_sync_failures_from_health(
                diagnostic,
                health_store,
                &config,
            );
            diagnostic
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .health_persistence_failed = refreshed.is_err();
        }
        // A non-scheduler event does not touch the durable health state and
        // therefore must not clear a previous persistence failure.
        Ok(None) => {}
        Err(_) => {
            diagnostic
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .health_persistence_failed = true;
        }
    }
}

fn refresh_automatic_remote_sync_failures_from_health(
    diagnostic: &AutomaticRemoteSyncDiagnostic,
    health_store: &RemoteSyncHealthStore,
    config: &RemotesConfig,
) -> io::Result<()> {
    let eligible = config
        .automatic_hosts()
        .map(|host| (host.id(), host))
        .collect::<BTreeMap<_, _>>();
    let host_failures = health_store
        .list()?
        .into_iter()
        .filter_map(|health| {
            let configured_host = eligible.get(health.host_id())?;
            if health.source() != configured_host.expected_source() {
                return None;
            }
            // A fixed-size probe can fail process containment while the
            // aggregate remains budget-paused. This durable connection pause
            // needs attention even though bandwidth policy is not a failure.
            if health.process_containment_paused_for(configured_host) {
                return Some((
                    health.host_id().to_owned(),
                    remote_sync_health_error_category(RemoteSyncErrorCategory::ProcessContainment)
                        .to_owned(),
                ));
            }
            if health.budget_paused() {
                return None;
            }
            let aggregate_failure = (health.last_result()
                == Some(RemoteSyncAttemptResult::Failure))
            .then(|| health.error_category())
            .flatten()
            .map(|category| remote_sync_health_error_category(category).to_owned());
            let fact_attention = health.fact_sync_error_category().map(|category| {
                format!(
                    "session facts need attention: {}",
                    remote_sync_health_error_category(category)
                )
            });
            aggregate_failure
                .or(fact_attention)
                .map(|category| (health.host_id().to_owned(), category))
        })
        .collect();
    diagnostic
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .host_failures = host_failures;
    Ok(())
}

fn remote_sync_health_error_category(category: RemoteSyncErrorCategory) -> &'static str {
    match category {
        RemoteSyncErrorCategory::Configuration => "configuration changed",
        RemoteSyncErrorCategory::Policy => "policy",
        RemoteSyncErrorCategory::Busy => "local state busy",
        RemoteSyncErrorCategory::ResourceLimit => "request validation",
        RemoteSyncErrorCategory::LocalState => "local state",
        RemoteSyncErrorCategory::Protocol => "protocol",
        RemoteSyncErrorCategory::Compatibility => "agent version mismatch (Update node)",
        RemoteSyncErrorCategory::ProcessContainment => {
            "SSH process containment failed; automatic sync paused"
        }
        RemoteSyncErrorCategory::Transport => "transport",
        RemoteSyncErrorCategory::Remote => "remote exporter",
    }
}

fn persist_automatic_remote_sync_health(
    health_store: &RemoteSyncHealthStore,
    config_store: &RemotesConfigStore,
    step: &AutomaticRemoteSyncWorkerStep,
) -> io::Result<Option<RemotesConfig>> {
    let AutomaticRemoteSyncWorkerStep::Scheduled(tick) = step else {
        return Ok(None);
    };

    // Reconcile before accepting an asynchronous result. A scheduler event is
    // only authoritative for the exact full source pin that is still attached
    // to this host; a removed host or a generation rotation makes the event a
    // harmless late result.
    let before = config_store.load()?;
    health_store.reconcile_configured_hosts(&before)?;
    let record_result: io::Result<()> = if let RemoteSyncSchedulerTick::Attempted {
        host_id,
        config_revision,
        source,
        process_containment_uncertain,
        result,
        next_eligible_in,
        ..
    } = tick
        && before.config_revision() == *config_revision
        && before.auto_sync_enabled()
        && source.as_ref().is_some_and(|attempted_source| {
            before.host(host_id).is_some_and(|host| {
                host.sync_enabled() && host.expected_source() == Some(attempted_source)
            })
        }) {
        let attempted_at = UtcTimestamp::now();
        let next_eligible_at = SignedDuration::from_std(*next_eligible_in)
            .ok()
            .and_then(|delay| attempted_at.checked_add_signed(delay));
        let configured_host = before
            .host(host_id)
            .expect("the exact attempted automatic host remains configured");
        let result_write = match result {
            Ok(report) if *process_containment_uncertain => health_store
                .record_success_with_process_containment(
                    host_id,
                    source
                        .as_ref()
                        .expect("an automatic containment pause has an exact source pin"),
                    attempted_at,
                    report,
                    configured_host,
                )
                .map(|_| ()),
            Ok(report) => health_store
                .record_success(
                    host_id,
                    source.as_ref(),
                    attempted_at,
                    report,
                    next_eligible_at,
                )
                .map(|_| ()),
            Err(RemoteSyncError::Local(error)) if budget_pause_from_io_error(error).is_some() => {
                let pause = budget_pause_from_io_error(error)
                    .expect("the guarded automatic sync error contains a budget pause");
                if *process_containment_uncertain {
                    health_store
                        .record_pause_with_process_containment(
                            host_id,
                            source
                                .as_ref()
                                .expect("an automatic containment pause has an exact source pin"),
                            attempted_at,
                            pause.level(),
                            pause.resume_at(),
                            configured_host,
                        )
                        .map(|_| ())
                } else {
                    health_store
                        .record_pause(
                            host_id,
                            source.as_ref(),
                            attempted_at,
                            pause.level(),
                            pause.resume_at(),
                        )
                        .map(|_| ())
                }
            }
            Err(error) => health_store
                .record_sync_error_for_config(
                    host_id,
                    source.as_ref(),
                    attempted_at,
                    error,
                    next_eligible_at,
                    configured_host,
                )
                .map(|_| ()),
        };
        result_write?;
        Ok(())
    } else {
        Ok(())
    };

    // Load once more after the write so a config change racing the record wins
    // deterministically. This remains local-only and can never open SSH.
    let post_reconcile = config_store.load().and_then(|current| {
        health_store
            .reconcile_configured_hosts(&current)
            .map(|_| current)
    });
    record_result?;
    post_reconcile.map(Some)
}

pub(crate) fn observe_automatic_remote_sync_step(
    diagnostic: &AutomaticRemoteSyncDiagnostic,
    step: &AutomaticRemoteSyncWorkerStep,
) {
    let mut diagnostic = diagnostic
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match step {
        AutomaticRemoteSyncWorkerStep::Stopped => {
            diagnostic.global = None;
        }
        AutomaticRemoteSyncWorkerStep::Scheduled(RemoteSyncSchedulerTick::Disabled { .. })
        | AutomaticRemoteSyncWorkerStep::Scheduled(RemoteSyncSchedulerTick::NoEligibleHosts {
            ..
        }) => {
            diagnostic.global = None;
            diagnostic.host_failures.clear();
            diagnostic.health_persistence_failed = false;
        }
        AutomaticRemoteSyncWorkerStep::Scheduled(RemoteSyncSchedulerTick::Waiting { .. }) => {}
        AutomaticRemoteSyncWorkerStep::Scheduled(RemoteSyncSchedulerTick::Attempted {
            host_id,
            process_containment_uncertain: true,
            ..
        }) => {
            diagnostic.global = None;
            diagnostic.host_failures.insert(
                host_id.clone(),
                "SSH process containment failed; automatic sync paused".to_owned(),
            );
        }
        AutomaticRemoteSyncWorkerStep::Scheduled(RemoteSyncSchedulerTick::Attempted {
            host_id,
            result: Ok(_),
            ..
        }) => {
            diagnostic.global = None;
            diagnostic.host_failures.remove(host_id);
        }
        AutomaticRemoteSyncWorkerStep::Scheduled(RemoteSyncSchedulerTick::Attempted {
            host_id,
            result: Err(RemoteSyncError::Local(error)),
            ..
        }) if budget_pause_from_io_error(error).is_some() => {
            diagnostic.global = None;
            diagnostic.host_failures.remove(host_id);
        }
        AutomaticRemoteSyncWorkerStep::Scheduled(RemoteSyncSchedulerTick::Attempted {
            host_id,
            result: Err(error),
            ..
        }) => {
            diagnostic.global = None;
            diagnostic.host_failures.insert(
                host_id.clone(),
                automatic_remote_sync_error_category(error).to_owned(),
            );
        }
        AutomaticRemoteSyncWorkerStep::ConfigError { .. } => {
            diagnostic.global = Some("automatic remote sync configuration is unavailable".into());
        }
        AutomaticRemoteSyncWorkerStep::SchedulerError { error, .. } => {
            diagnostic.global = Some(format!(
                "automatic remote sync scheduler failed: {}",
                automatic_remote_sync_error_category(error)
            ));
        }
    }
}

fn automatic_remote_sync_error_category(error: &RemoteSyncError) -> &'static str {
    match error {
        RemoteSyncError::HostNotPaired { .. }
        | RemoteSyncError::HostNotEnabledForAutomaticSync { .. } => "host is not eligible",
        RemoteSyncError::StaleHostSelection { .. }
        | RemoteSyncError::PreTransportConfigurationChanged { .. }
        | RemoteSyncError::ConfigurationChanged { .. } => "configuration changed",
        RemoteSyncError::InvalidLimits(_) | RemoteSyncError::InvalidStartedAt => {
            "request validation"
        }
        RemoteSyncError::ResponseBudgetExceeded
        | RemoteSyncError::UnboundResponseEnvelope
        | RemoteSyncError::UnexpectedResponse => "response validation",
        RemoteSyncError::PreTransportLocal(_) | RemoteSyncError::Local(_) => "local state",
        RemoteSyncError::Protocol(_) => "protocol",
        RemoteSyncError::ProcessContainment => {
            "SSH process containment failed; automatic sync paused"
        }
        RemoteSyncError::Transport(error) if error.process_containment_uncertain() => {
            "SSH process containment failed; automatic sync paused"
        }
        RemoteSyncError::Transport(_) => "transport",
        RemoteSyncError::Remote(_) => "remote exporter",
    }
}

pub(crate) fn set_automatic_remote_sync_diagnostic(
    diagnostic: &AutomaticRemoteSyncDiagnostic,
    value: Option<String>,
) {
    diagnostic
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .global = value;
}

pub(crate) fn automatic_remote_sync_diagnostic(
    diagnostic: &AutomaticRemoteSyncDiagnostic,
) -> Option<String> {
    let diagnostic = diagnostic
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut messages = Vec::new();
    if let Some(global) = diagnostic.global.as_ref() {
        messages.push(global.clone());
    }
    messages.extend(diagnostic.host_failures.iter().map(|(host_id, category)| {
        format!(
            "automatic remote sync host {} failed: {}",
            crate::domain::terminal_safe_text(host_id),
            category
        )
    }));
    if diagnostic.health_persistence_failed {
        messages.push("automatic remote sync health persistence failed".to_owned());
    }
    (!messages.is_empty()).then(|| messages.join("; "))
}

pub(crate) fn combine_recorder_diagnostics(
    local: Option<&str>,
    remote: Option<&str>,
) -> Option<String> {
    match (local, remote) {
        (Some(local), Some(remote)) => Some(format!("{local}; {remote}")),
        (Some(local), None) => Some(local.to_string()),
        (None, Some(remote)) => Some(remote.to_string()),
        (None, None) => None,
    }
}

#[derive(Default)]
pub(crate) struct RecorderLocalState {
    pub(crate) cached_account: Option<AccountSnapshot>,
    pub(crate) account_issue: Option<String>,
    pub(crate) issue: Option<String>,
    pub(crate) history_pending: bool,
}

impl RecorderLocalState {
    /// Retry a failed history write at the next scheduled poll, even when the
    /// rollout cache has advanced and its unchanged fast path would skip work.
    /// Rematerialization uses the cached account unless its own refresh is due.
    pub(crate) fn poll(
        &mut self,
        config: &CollectConfig,
        history_runtime: &HistoryRuntime,
        rollout_cache: &mut RolloutCache,
        account_due: bool,
    ) -> bool {
        let result = if self.history_pending || account_due || self.cached_account.is_none() {
            Some(collect_snapshot_cached(
                config,
                self.cached_account.clone(),
                account_due,
                rollout_cache,
            ))
        } else {
            collect_snapshot_cached_if_changed(config, self.cached_account.clone(), rollout_cache)
        };

        if let Some(result) = result {
            self.cached_account = Some(result.account.clone());
            if account_due {
                self.account_issue = recorder_account_issue(&result.snapshot);
            }
            let collection_issue = result
                .snapshot
                .errors
                .first()
                .map(|error| format!("collection failed: {error}"))
                .or_else(|| self.account_issue.clone());
            let history_started = Instant::now();
            let history_result = history_runtime.record_local_collection_with_session_digests(
                &result.history_observation,
                &result.snapshot.tasks,
                &result.local_session_digests,
                LocalObservationMode::Incremental,
            );
            let history_elapsed = history_started.elapsed();
            let mut history_metrics =
                HistoryMetrics::with_durations(history_elapsed, history_elapsed, None);
            history_metrics.record_performed = true;
            history_metrics.quota_points =
                u64::try_from(result.history_observation.quota_points.len()).unwrap_or(u64::MAX);
            history_metrics.local_buckets =
                u64::try_from(result.history_observation.half_hour_buckets.len())
                    .unwrap_or(u64::MAX);
            history_metrics.weekly_local_points =
                u64::try_from(result.history_observation.weekly_local_points.len())
                    .unwrap_or(u64::MAX);
            if let Ok(report) = &history_result {
                history_metrics.shards_written = u64::try_from(
                    report
                        .account
                        .shards_written
                        .saturating_add(report.buckets.shards_written)
                        .saturating_add(report.weekly.shards_written)
                        .saturating_add(report.session_digests.shards_written),
                )
                .unwrap_or(u64::MAX);
                history_metrics.shards_skipped = u64::try_from(
                    report
                        .account
                        .shards_skipped
                        .saturating_add(report.buckets.shards_skipped)
                        .saturating_add(report.weekly.shards_skipped)
                        .saturating_add(report.session_digests.shards_skipped),
                )
                .unwrap_or(u64::MAX);
            } else {
                history_metrics.warnings = 1;
            }
            config.perf_log.record_history(history_metrics);
            match history_result {
                Ok(_) => {
                    self.issue = collection_issue;
                    self.history_pending = false;
                }
                Err(error) => {
                    self.issue = Some(format!("history persistence failed: {error}"));
                    self.history_pending = true;
                }
            }
            true
        } else {
            false
        }
    }

    pub(crate) fn update_status(
        &self,
        status: &mut RecorderStatusFile,
        attempt_at: UtcTimestamp,
        remote_issue: Option<&str>,
    ) {
        match combine_recorder_diagnostics(self.issue.as_deref(), remote_issue) {
            Some(issue) if self.history_pending => status.record_error(attempt_at, issue),
            Some(issue) => status.record_degraded(attempt_at, issue),
            None => status.record_success(attempt_at),
        }
    }
}

fn recorder_account_issue(snapshot: &crate::domain::Snapshot) -> Option<String> {
    snapshot
        .sources
        .iter()
        .find(|source| source.source == "app_server" && source.status != "ok")
        .map(|source| {
            source.message.as_ref().map_or_else(
                || format!("account collection is {}", source.status),
                |message| format!("account collection is {}: {message}", source.status),
            )
        })
}

fn advance_deadline(mut deadline: Instant, interval: Duration, now: Instant) -> Instant {
    while deadline <= now {
        deadline += interval;
    }
    deadline
}

pub(crate) struct Recorder<'a> {
    pub config: &'a CollectConfig,
    pub history_runtime: &'a HistoryRuntime,
    pub history_profile_lease: &'a HistoryProfileLeaseGuard,
    pub status_file: &'a Path,
    pub recorder_status: RecorderStatusFile,
    pub recorder_stop: AutomaticRemoteSyncStopToken,
    pub remotes_config_file: Option<PathBuf>,
    pub project_mapping_store: ProjectMappingStore,
    pub local_interval: Duration,
    pub account_interval: Duration,
}

impl Recorder<'_> {
    pub(crate) fn run(self) -> Result<()> {
        let Self {
            config,
            history_runtime,
            history_profile_lease,
            status_file,
            mut recorder_status,
            recorder_stop,
            remotes_config_file,
            project_mapping_store,
            local_interval,
            account_interval,
        } = self;
        let mut rollout_cache = RolloutCache::new();
        let mut next_local = Instant::now();
        let mut next_account = Instant::now();
        let remote_sync_diagnostic =
            Arc::new(Mutex::new(AutomaticRemoteSyncDiagnosticState::default()));
        let _remote_sync_worker = start_recorder_remote_sync_worker(
            history_runtime.state_root().to_path_buf(),
            config,
            &remote_sync_diagnostic,
            remotes_config_file,
            project_mapping_store,
            recorder_stop.clone(),
        );
        let mut local_state = RecorderLocalState::default();

        loop {
            if crate::service::recorder_stop_requested(status_file, &recorder_status)? {
                recorder_stop.request_stop();
            }
            if recorder_stop.is_stop_requested() {
                break;
            }
            let now = Instant::now();
            let local_due = now >= next_local;
            let account_due = !config.offline && now >= next_account;
            if local_due || account_due {
                if let Err(error) = history_profile_lease.validate() {
                    let failed_at = UtcTimestamp::now();
                    recorder_status.record_error(
                        failed_at,
                        format!("history profile lease validation failed: {error}"),
                    );
                    let _ = write_recorder_status(status_file, &recorder_status);
                    bail!("recorder history profile lease validation failed: {error}");
                }
                let history_attempted =
                    local_state.poll(config, history_runtime, &mut rollout_cache, account_due);
                let attempt_at = UtcTimestamp::now();
                if history_attempted && let Err(error) = history_profile_lease.validate() {
                    recorder_status.record_error(
                        UtcTimestamp::now(),
                        format!("history profile lease changed during persistence: {error}"),
                    );
                    let _ = write_recorder_status(status_file, &recorder_status);
                    bail!("recorder history profile lease changed during persistence: {error}");
                }
                let remote_issue = automatic_remote_sync_diagnostic(&remote_sync_diagnostic);
                local_state.update_status(
                    &mut recorder_status,
                    attempt_at,
                    remote_issue.as_deref(),
                );
                if let Err(error) = write_recorder_status(status_file, &recorder_status) {
                    let mut stderr = io::stderr().lock();
                    let _ = writeln!(stderr, "warning: recorder status write failed: {error}");
                }
                config.perf_log.maybe_sample();

                if local_due {
                    next_local = advance_deadline(next_local, local_interval, Instant::now());
                }
                if account_due || config.offline {
                    next_account = advance_deadline(next_account, account_interval, Instant::now());
                }
            }

            let wake_at = if config.offline {
                next_local
            } else {
                next_local.min(next_account)
            };
            if recorder_stop.wait_timeout(
                wake_at
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(1)),
            ) {
                break;
            }
        }

        Ok(())
    }
}
