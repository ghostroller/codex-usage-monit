//! Manual synchronization policy and application-level orchestration.
use crate::config::CollectConfig;
use crate::history_application::{
    acquire_runtime_profile_lease, runtime_requires_sqlite_initialization,
};
use crate::history_runtime::HistoryRuntime;
use crate::remote_bandwidth_budget::{
    RemoteBandwidthAdmission, RemoteBandwidthBudgetPause, RemoteBandwidthBudgetStore,
    RemoteBandwidthTransferKind,
};
use crate::remote_fact_sync::RemoteFactTransport;
use crate::remote_source_metadata::prepare_remote_source_metadata;
use crate::remote_sync::{
    RemoteSyncHostSnapshot, RemoteSyncLimits, RemoteSyncReport, TryRemoteHostSyncLease,
    try_acquire_remote_host_sync_lease,
};
use crate::remote_sync_attempt::{
    PreparedRemoteAggregateLocal, RemoteAggregateAttemptError, RemoteSyncAttemptFinalizeError,
    finalize_remote_sync_attempt,
};
use crate::remote_sync_health::{RemoteSyncErrorCategory, RemoteSyncHealthStore};
use crate::remotes_config::RemotesConfigStore;
use crate::remotes_config::ensure_expected_remote_config_revision;
use crate::replica_fact_followup::{ReplicaFactFollowupReport, prepare_replica_fact_followup};
use crate::service::{
    TryRecorderInstanceLock, default_status_file, incompatible_recorder_for_cutover,
    try_acquire_recorder_instance_lock,
};
use crate::time::UtcTimestamp;
use anyhow::{Result, bail};
use std::io;
use std::path::PathBuf;

#[allow(clippy::too_many_arguments)]
pub(crate) fn sync(
    collect_config: &CollectConfig,
    store: &RemotesConfigStore,
    host_id: &str,
    state_root: PathBuf,
    transport: &mut impl crate::remote_sync::RemoteDeltaTransport,
    fact_transport: &mut impl RemoteFactTransport,
    ignore_budget: bool,
    expected_revision: Option<u64>,
    health_warning: impl Fn(),
) -> Result<ManualSyncReport> {
    let config = store.load_or_create()?;
    ensure_expected_remote_config_revision(&config, expected_revision, "host sync")?;
    let host = config
        .host(host_id)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("remote host {host_id:?} is not configured"))?;
    let selected =
        RemoteSyncHostSnapshot::capture_manual(&config, &host).map_err(anyhow::Error::new)?;
    if host.redact_content() != collect_config.redact_content {
        let preserve_redaction = if host.redact_content() {
            "To keep remote previews redacted, run this command and the center's TUI/recorder/reports with --redact-content. Alternatively, explicitly permit remote previews: "
        } else {
            "To match the center's redacted profile, disable remote previews: "
        };
        bail!(
            "remote sync for {host_id:?} cannot safely activate a history namespace with redact-content={} while the local collector uses redact-content={}; {preserve_redaction}run `codex-usage-monit remote edit {host_id} --redact-content {}` to make the policies match, then retry; no local history was changed and no SSH connection was opened",
            host.redact_content(),
            collect_config.redact_content,
            collect_config.redact_content,
        );
    }
    let history_root = state_root.join("history-v1");
    let mut runtime = HistoryRuntime::new(
        history_root,
        &collect_config.codex_home,
        collect_config.redact_content,
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "remote sync for {host_id:?} could not bind its local history runtime: {error}; no SSH connection was opened"
        )
    })?;
    // Hold the exact profile/redaction selection across the network exchange.
    // A recorder using the same selection may coexist and all actual writes
    // remain serialized by the short v2 writer lease. An opposite redaction
    // selection is rejected before SSH so shared source metadata cannot race.
    let history_profile_lease = acquire_runtime_profile_lease(&runtime).map_err(|error| {
        anyhow::anyhow!(
            "remote sync for {host_id:?} could not select its local history profile: {error}; no SSH connection was opened"
        )
    })?;
    ensure_remote_sync_runtime_v2(host_id, &mut runtime)?;
    let _host_sync_lease = match try_acquire_remote_host_sync_lease(runtime.state_root(), host_id)
        .map_err(|error| {
            anyhow::anyhow!(
                "remote sync for {host_id:?} could not acquire its host attempt lease: {error}; no SSH connection was opened"
            )
        })?
    {
        TryRemoteHostSyncLease::Acquired(lease) => lease,
        TryRemoteHostSyncLease::Busy => {
            bail!(
                "remote sync for {host_id:?} is already running in another process; retry after that attempt finishes; no SSH connection was opened"
            );
        }
    };
    prepare_remote_source_metadata(store, &selected, &runtime).map_err(anyhow::Error::new)?;
    history_profile_lease.validate().map_err(|error| {
        anyhow::anyhow!(
            "remote sync for {host_id:?} lost its history profile authority before SSH: {error}; no SSH connection was opened"
        )
    })?;

    let health_store = RemoteSyncHealthStore::new(runtime.state_root().to_path_buf());
    let bandwidth_budget = RemoteBandwidthBudgetStore::new(runtime.state_root().to_path_buf());
    let health_ready = prepare_manual_remote_sync_health(&health_store, store, &health_warning);
    let attempted_at = UtcTimestamp::now();
    let source = host.expected_source().cloned();
    let transfer_kind = if ignore_budget {
        RemoteBandwidthTransferKind::ManualOverride
    } else {
        RemoteBandwidthTransferKind::Manual
    };
    let mut limits = RemoteSyncLimits::default();
    let mut prepared = PreparedRemoteAggregateLocal::new(store, &selected, &runtime)
        .map_err(anyhow::Error::new)?;
    if let Err(error) = prepared.preflight(attempted_at) {
        let health_write = if health_ready {
            health_store
                .record_sync_error_for_config(
                    host.id(),
                    source.as_ref(),
                    UtcTimestamp::now(),
                    &error,
                    None,
                    selected.host(),
                )
                .map(|_| ())
        } else {
            Ok(())
        };
        finish_manual_remote_sync_health(
            &health_store,
            store,
            health_write.map(|_| ()),
            &health_warning,
        );
        return Err(anyhow::Error::new(error));
    }
    let reservation = match prepared.begin_budget_attempt(
        &bandwidth_budget,
        attempted_at,
        transfer_kind,
        limits,
    )? {
        RemoteBandwidthAdmission::Granted(reservation) => reservation,
        RemoteBandwidthAdmission::Paused(pause) => {
            let completed_at = UtcTimestamp::now();
            let health_write = if health_ready {
                health_store
                    .record_pause(
                        host.id(),
                        source.as_ref(),
                        completed_at,
                        pause.level(),
                        pause.resume_at(),
                    )
                    .map(|_| ())
            } else {
                Ok(())
            };
            finish_manual_remote_sync_health(
                &health_store,
                store,
                health_write.map(|_| ()),
                &health_warning,
            );
            return Err(manual_remote_bandwidth_pause_error(
                host.id(),
                &pause,
                ignore_budget,
            ));
        }
    };
    limits.max_response_bytes = reservation
        .granted_response_bytes()?
        .min(limits.max_response_bytes);
    let sync_result = prepared
        .admitted_attempt(transport, &bandwidth_budget, &reservation)
        .execute(attempted_at, limits, UtcTimestamp::now, || Ok(()));
    let report = match sync_result {
        Ok(report) => report,
        Err(RemoteAggregateAttemptError::Sync(error)) => {
            let health_write = if health_ready {
                health_store
                    .record_sync_error_for_config(
                        host.id(),
                        source.as_ref(),
                        UtcTimestamp::now(),
                        &error,
                        None,
                        selected.host(),
                    )
                    .map(|_| ())
            } else {
                Ok(())
            };
            finish_manual_remote_sync_health(
                &health_store,
                store,
                health_write.map(|_| ()),
                &health_warning,
            );
            return Err(anyhow::Error::new(error));
        }
        Err(RemoteAggregateAttemptError::Settlement(error)) => {
            let health_write = if health_ready {
                health_store
                    .record_failure(
                        host.id(),
                        source.as_ref(),
                        UtcTimestamp::now(),
                        RemoteSyncErrorCategory::LocalState,
                        None,
                    )
                    .map(|_| ())
            } else {
                Ok(())
            };
            finish_manual_remote_sync_health(
                &health_store,
                store,
                health_write.map(|_| ()),
                &health_warning,
            );
            return Err(anyhow::anyhow!(
                "remote sync for {host_id:?} received and committed data but could not persist its bandwidth charge: {error}"
            ));
        }
        Err(RemoteAggregateAttemptError::Fence(error)) => {
            return Err(anyhow::Error::new(error));
        }
    };

    // Replica facts are a best-effort refinement after the aggregate page is
    // committed and charged. They receive a second admission so they cannot
    // consume bytes that the rolling host budget did not explicitly grant.
    let fact_started_at = UtcTimestamp::now();
    let prepared =
        prepare_replica_fact_followup(&selected, &runtime, &health_store, fact_started_at);
    let (mut fact_followup, fact_reservation) = crate::remote_sync_attempt::execute_budgeted_facts(
        prepared,
        store,
        &selected,
        &runtime,
        &health_store,
        collect_config,
        fact_transport,
        &bandwidth_budget,
        fact_started_at,
        transfer_kind,
    );
    let fact_completed_at = UtcTimestamp::now();
    let fact_process_containment =
        fact_followup.error_category() == Some(RemoteSyncErrorCategory::ProcessContainment);
    if fact_process_containment
        && health_ready
        && let Some(expected_source) = source.as_ref()
        && health_store
            .record_fact_sync_process_containment(
                host.id(),
                expected_source,
                fact_completed_at,
                selected.host(),
            )
            .is_err()
    {
        health_warning();
    }
    crate::remote_sync_attempt::settle_budgeted_facts(
        &bandwidth_budget,
        fact_reservation.as_ref(),
        &mut fact_followup,
        fact_completed_at,
    );
    if !fact_process_containment
        && health_ready
        && let Some(expected_source) = source.as_ref()
    {
        let _ = health_store.record_fact_sync_outcome(
            host.id(),
            expected_source,
            fact_completed_at,
            fact_followup.error_category(),
        );
    }
    if let Err(error) =
        finalize_remote_sync_attempt(&history_profile_lease, store, &selected, &runtime)
    {
        let health_write = if health_ready {
            health_store
                .record_failure(
                    host.id(),
                    source.as_ref(),
                    UtcTimestamp::now(),
                    RemoteSyncErrorCategory::LocalState,
                    None,
                )
                .map(|_| ())
        } else {
            Ok(())
        };
        finish_manual_remote_sync_health(
            &health_store,
            store,
            health_write.map(|_| ()),
            &health_warning,
        );
        return match error {
            RemoteSyncAttemptFinalizeError::Profile(error) => Err(anyhow::anyhow!(
                "remote sync for {host_id:?} could not revalidate its history profile after SSH: {error}"
            )),
            RemoteSyncAttemptFinalizeError::Metadata(error) => Err(anyhow::Error::new(error)),
        };
    }
    let completed_at = UtcTimestamp::now();
    let health_write = if health_ready {
        if fact_process_containment {
            source.as_ref().map_or_else(
                || {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "manual fact containment pause requires an exact source pin",
                    ))
                },
                |expected_source| {
                    health_store.record_success_with_process_containment(
                        host.id(),
                        expected_source,
                        completed_at,
                        &report,
                        selected.host(),
                    )
                },
            )
        } else {
            health_store.record_success(host.id(), source.as_ref(), completed_at, &report, None)
        }
        .map(|_| ())
    } else {
        Ok(())
    };
    finish_manual_remote_sync_health(
        &health_store,
        store,
        health_write.map(|_| ()),
        &health_warning,
    );
    if fact_process_containment {
        return Err(anyhow::anyhow!(
            "remote sync for {host_id:?} committed its aggregate page, but a session-fact SSH helper could not be fully reclaimed; automatic synchronization for this host is paused until its host configuration changes or an explicit test/sync succeeds"
        ));
    }
    Ok(ManualSyncReport {
        host,
        aggregate: report,
        facts: fact_followup,
    })
}

fn manual_remote_bandwidth_pause_error(
    host_id: &str,
    pause: &RemoteBandwidthBudgetPause,
    ignore_budget: bool,
) -> anyhow::Error {
    let resume = pause
        .resume_at()
        .map_or_else(|| "unknown".to_owned(), |resume_at| resume_at.to_rfc3339());
    let override_hint = if ignore_budget {
        "the explicit override cannot bypass clock or ledger-integrity safety checks"
    } else {
        "retry later or explicitly run `remote sync <id> --ignore-budget` once"
    };
    anyhow::anyhow!(
        "remote sync for {host_id:?} paused before SSH by the rolling 24-hour bandwidth budget ({:?}/{:?}, {} used, {} limit, resumes {}); {override_hint}",
        pause.level(),
        pause.reason(),
        pause.usage().rolling_bytes(),
        pause.limit_bytes(),
        resume,
    )
}

fn prepare_manual_remote_sync_health(
    health_store: &RemoteSyncHealthStore,
    config_store: &RemotesConfigStore,
    health_warning: &impl Fn(),
) -> bool {
    let reconciled = config_store.load().and_then(|current| {
        health_store
            .reconcile_configured_hosts(&current)
            .map(|_| ())
    });
    if reconciled.is_err() {
        health_warning();
        return false;
    }
    true
}

fn finish_manual_remote_sync_health(
    health_store: &RemoteSyncHealthStore,
    config_store: &RemotesConfigStore,
    record_result: io::Result<()>,
    health_warning: &impl Fn(),
) {
    let reconcile_result = config_store.load().and_then(|current| {
        health_store
            .reconcile_configured_hosts(&current)
            .map(|_| ())
    });
    if record_result.is_err() || reconcile_result.is_err() {
        health_warning();
    }
}

pub(crate) fn ensure_remote_sync_runtime_v2(
    host_id: &str,
    runtime: &mut HistoryRuntime,
) -> Result<()> {
    if !runtime_requires_sqlite_initialization(runtime).map_err(|error| {
        anyhow::anyhow!(
            "remote sync for {host_id:?} could not inspect local history ownership: {error}; no SSH connection was opened"
        )
    })? {
        runtime.validate_active_sqlite_receipt().map_err(|error| {
            anyhow::anyhow!("remote sync for {host_id:?} could not verify active history storage: {error}; no SSH connection was opened")
        })?;
        return Ok(());
    }

    // Only initialization requires the singleton recorder slot. Normal v2 manual
    // sync may coexist with a same-profile recorder because each local commit
    // is independently fenced by the ownership writer lease.
    let history_root = runtime.history_root();
    let cutover_guard =
        match try_acquire_recorder_instance_lock(history_root).map_err(|error| {
            anyhow::anyhow!(
                "remote sync for {host_id:?} could not verify the local cutover lock: {error}; no SSH connection was opened"
            )
        })? {
            TryRecorderInstanceLock::Acquired(guard) => guard,
            TryRecorderInstanceLock::Busy => {
                bail!(
                    "remote sync for {host_id:?} cannot initialize SQLite history while a recorder owns this state; stop it, then retry; no SSH connection was opened"
                );
            }
        };

    // Pre-v0.4 recorders do not participate in either new lock protocol.
    reject_incompatible_recorder_before_cutover(host_id, runtime)?;
    crate::history_application::activate_history_with_recorder(runtime, &cutover_guard).map_err(|error| {
        anyhow::anyhow!(
            "remote sync for {host_id:?} could not initialize local SQLite history: {error}; repair the local history state and retry; no SSH connection was opened"
        )
    })?;
    Ok(())
}

fn reject_incompatible_recorder_before_cutover(
    host_id: &str,
    runtime: &HistoryRuntime,
) -> Result<()> {
    let history_root = runtime.history_root();
    let status_path = default_status_file(history_root);
    let incompatible = incompatible_recorder_for_cutover(
        &status_path,
        runtime.namespace(),
        UtcTimestamp::now(),
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "remote sync for {host_id:?} could not verify recorder compatibility from {}: {error}; inspect or repair the recorder status before retrying; no SSH connection was opened",
            status_path.display()
        )
    })?;
    if let Some(status) = incompatible {
        let last_activity = status
            .last_history_heartbeat
            .unwrap_or(status.last_attempt_at);
        bail!(
            "remote sync for {host_id:?} cannot initialize SQLite history while a recent legacy recorder may still be writing namespace {:?} (pid {}, last activity {}); run `codex-usage-monit service uninstall` to stop it, reinstall or update this application, then run `codex-usage-monit service install` to restart it with the current version before retrying; no SSH connection was opened",
            runtime.namespace(),
            status.pid,
            last_activity.to_rfc3339()
        );
    }
    Ok(())
}

pub(crate) struct ManualSyncReport {
    pub host: crate::remotes_config::RemoteHostConfig,
    pub aggregate: RemoteSyncReport,
    pub facts: ReplicaFactFollowupReport,
}
