//! Shared invariants for manual and automatic remote-sync attempts.
//!
//! Admission, health recording, and user-facing errors remain caller policy.
//! This module keeps the transport/ledger/fence order identical: exchange,
//! release only a provably pre-transport reservation on failure, settle a
//! successful response, then run the caller's selection fence.

use crate::config::CollectConfig;
use crate::remote_fact_sync::{RemoteFactSyncLimits, RemoteFactTransport};
use crate::remote_sync_health::RemoteSyncHealthStore;
use crate::replica_fact_followup::{
    PreparedReplicaFactFollowup, ReplicaFactFollowupReport, estimated_fact_network_bytes,
    execute_prepared_replica_fact_followup, fact_limits_for_response_budget,
};
use std::io;

use crate::history_profile_lease::HistoryProfileLeaseGuard;
use crate::history_runtime::HistoryRuntime;
use crate::remote_bandwidth_budget::{
    RemoteBandwidthAdmission, RemoteBandwidthBudgetStore, RemoteBandwidthReservation,
    RemoteBandwidthTransferKind,
};
use crate::remote_ingest_state::{RemoteDeltaIngestBinding, RemoteDeltaNextRequestPosition};
use crate::remote_source_metadata::finalize_remote_source_metadata;
use crate::remote_sync::{
    RemoteDeltaLocalPhases, RemoteDeltaTransport, RemoteSyncError, RemoteSyncHostSnapshot,
    RemoteSyncLimits, RemoteSyncReport, SqliteRemoteDeltaLocalPhases,
    build_remote_delta_ingest_binding, preflight_remote_delta_position, sync_remote_delta_bounded,
};
use crate::remotes_config::RemotesConfigStore;
use crate::time::UtcTimestamp;

/// Binds local recovery and bandwidth admission to one selected host/runtime.
/// Callers first establish their own profile/cutover/host leases and metadata.
/// Construction and preflight remain separate so manual sync can preserve its
/// distinct binding-error and preflight-error health recording policies.
pub(crate) struct PreparedRemoteAggregateLocal<'a> {
    config_store: &'a RemotesConfigStore,
    selected: &'a RemoteSyncHostSnapshot,
    runtime: &'a HistoryRuntime,
    binding: RemoteDeltaIngestBinding,
    local: SqliteRemoteDeltaLocalPhases<'a>,
}

impl<'a> PreparedRemoteAggregateLocal<'a> {
    pub(crate) fn new(
        config_store: &'a RemotesConfigStore,
        selected: &'a RemoteSyncHostSnapshot,
        runtime: &'a HistoryRuntime,
    ) -> Result<Self, RemoteSyncError> {
        let binding = build_remote_delta_ingest_binding(selected, runtime.profile_id().clone())?;
        let local =
            SqliteRemoteDeltaLocalPhases::new(runtime.ownership(), runtime.source_history());
        Ok(Self {
            config_store,
            selected,
            runtime,
            binding,
            local,
        })
    }

    /// Recovers the persisted cursor under the original exact selection fence.
    /// This runs before any network reservation; its position lets automatic
    /// sync choose its existing bulk/incremental admission policy.
    pub(crate) fn preflight(
        &mut self,
        observed_at: UtcTimestamp,
    ) -> Result<RemoteDeltaNextRequestPosition, RemoteSyncError> {
        preflight_remote_delta_position(
            self.config_store,
            self.selected,
            &self.binding,
            &mut self.local,
            observed_at,
        )
    }

    /// The caller chooses manual/override/automatic policy and handles pauses;
    /// host identity and the page/response reservation envelope stay paired.
    pub(crate) fn begin_budget_attempt(
        &self,
        budget: &RemoteBandwidthBudgetStore,
        attempted_at: UtcTimestamp,
        kind: RemoteBandwidthTransferKind,
        limits: RemoteSyncLimits,
    ) -> io::Result<RemoteBandwidthAdmission> {
        budget.begin_sync_attempt(
            self.selected.host().id(),
            Some(&self.binding.source().node_id),
            attempted_at,
            kind,
            limits.max_response_bytes,
            limits.max_pages.get(),
        )
    }

    pub(crate) fn admitted_attempt<'b, T>(
        &'b mut self,
        transport: &'b mut T,
        bandwidth_budget: &'b RemoteBandwidthBudgetStore,
        reservation: &'b RemoteBandwidthReservation,
    ) -> AdmittedRemoteAggregateAttempt<'b, SqliteRemoteDeltaLocalPhases<'a>, T> {
        AdmittedRemoteAggregateAttempt {
            config_store: self.config_store,
            selected: self.selected,
            runtime: self.runtime,
            local: &mut self.local,
            transport,
            bandwidth_budget,
            reservation,
        }
    }
}

#[derive(Debug)]
pub(crate) enum RemoteAggregateAttemptError {
    Sync(RemoteSyncError),
    Settlement(io::Error),
    Fence(RemoteSyncError),
}

/// Resources bound to one already-admitted aggregate synchronization attempt.
///
/// Keeping the reservation beside its transport and durable state dependencies
/// makes it difficult for manual and automatic callers to accidentally pair a
/// report with another host's bandwidth admission.
pub(crate) struct AdmittedRemoteAggregateAttempt<'a, L, T> {
    config_store: &'a RemotesConfigStore,
    selected: &'a RemoteSyncHostSnapshot,
    runtime: &'a HistoryRuntime,
    local: &'a mut L,
    transport: &'a mut T,
    bandwidth_budget: &'a RemoteBandwidthBudgetStore,
    reservation: &'a RemoteBandwidthReservation,
}

impl<'a, L, T> AdmittedRemoteAggregateAttempt<'a, L, T>
where
    L: RemoteDeltaLocalPhases,
    T: RemoteDeltaTransport,
{
    /// Runs transport and persistence, settles transferred bytes, then applies
    /// the caller-owned selection fence. Automatic sync uses that fence for
    /// exact host/config eligibility; an explicit manual selection has no
    /// additional automatic-eligibility check.
    pub(crate) fn execute(
        self,
        attempted_at: UtcTimestamp,
        limits: RemoteSyncLimits,
        completed_at: impl FnOnce() -> UtcTimestamp,
        after_settlement: impl FnOnce() -> Result<(), RemoteSyncError>,
    ) -> Result<RemoteSyncReport, RemoteAggregateAttemptError> {
        let report = match sync_remote_delta_bounded(
            self.config_store,
            self.selected,
            self.runtime.profile_id().clone(),
            self.local,
            self.transport,
            attempted_at,
            limits,
        ) {
            Ok(report) => report,
            Err(error) => {
                if remote_sync_error_proves_transport_not_started(&error) {
                    let _ = self.bandwidth_budget.cancel_attempt(
                        self.reservation,
                        UtcTimestamp::now().max(self.reservation.started_at()),
                    );
                }
                return Err(RemoteAggregateAttemptError::Sync(error));
            }
        };

        settle_successful_remote_aggregate(
            self.bandwidth_budget,
            self.reservation,
            &report,
            completed_at().max(self.reservation.started_at()),
            after_settlement,
        )?;
        Ok(report)
    }
}

pub(crate) fn settle_successful_remote_aggregate(
    bandwidth_budget: &RemoteBandwidthBudgetStore,
    reservation: &RemoteBandwidthReservation,
    report: &RemoteSyncReport,
    completed_at: UtcTimestamp,
    after_settlement: impl FnOnce() -> Result<(), RemoteSyncError>,
) -> Result<(), RemoteAggregateAttemptError> {
    bandwidth_budget
        .complete_report(reservation, completed_at, report)
        .map_err(RemoteAggregateAttemptError::Settlement)?;
    after_settlement().map_err(RemoteAggregateAttemptError::Fence)
}

#[derive(Debug)]
pub(crate) enum RemoteSyncAttemptFinalizeError {
    Profile(io::Error),
    Metadata(io::Error),
}

/// Applies the common final fence only after aggregate and fact work has
/// settled. The profile lease is checked before publishing source metadata.
pub(crate) fn finalize_remote_sync_attempt(
    profile_lease: &HistoryProfileLeaseGuard,
    config_store: &RemotesConfigStore,
    selected: &RemoteSyncHostSnapshot,
    runtime: &HistoryRuntime,
) -> Result<(), RemoteSyncAttemptFinalizeError> {
    profile_lease
        .validate()
        .map_err(RemoteSyncAttemptFinalizeError::Profile)?;
    finalize_remote_source_metadata(config_store, selected, runtime)
        .map_err(RemoteSyncAttemptFinalizeError::Metadata)?;
    Ok(())
}

pub(crate) fn remote_sync_error_proves_transport_not_started(error: &RemoteSyncError) -> bool {
    matches!(
        error,
        RemoteSyncError::HostNotPaired { .. }
            | RemoteSyncError::InvalidLimits(_)
            | RemoteSyncError::PreTransportConfigurationChanged { .. }
            | RemoteSyncError::PreTransportLocal(_)
    )
}

/// Runs the admitted follow-up after the caller has checked its host-selection policy.
/// The local branch claims no network budget. A remote cursor can expire and
/// require a complete snapshot, so the automatic caller always supplies its bulk policy.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute_budgeted_facts(
    prepared: Result<PreparedReplicaFactFollowup, ReplicaFactFollowupReport>,
    store: &RemotesConfigStore,
    selected: &RemoteSyncHostSnapshot,
    runtime: &HistoryRuntime,
    health: &RemoteSyncHealthStore,
    config: &CollectConfig,
    transport: &mut impl RemoteFactTransport,
    budget: &RemoteBandwidthBudgetStore,
    started_at: UtcTimestamp,
    transfer: RemoteBandwidthTransferKind,
) -> (
    ReplicaFactFollowupReport,
    Option<RemoteBandwidthReservation>,
) {
    let prepared = match prepared {
        Ok(plan) => plan,
        Err(report) => return (report, None),
    };
    let mut reservation = None;
    let mut response_budget = None;
    if prepared.requires_remote_transport() {
        let limits = RemoteFactSyncLimits::default();
        let admitted = match budget.begin_sync_attempt(
            selected.host().id(),
            selected.host().expected_source().map(|s| &s.node_id),
            started_at,
            transfer,
            limits.max_response_bytes,
            limits.max_exchanges_per_run(),
        ) {
            Ok(RemoteBandwidthAdmission::Granted(admitted)) => admitted,
            Ok(RemoteBandwidthAdmission::Paused(_)) => {
                return (ReplicaFactFollowupReport::resource_attention(), None);
            }
            Err(_) => return (ReplicaFactFollowupReport::local_state_attention(), None),
        };
        let Ok(bytes) = admitted.granted_response_bytes() else {
            return (
                ReplicaFactFollowupReport::local_state_attention(),
                Some(admitted),
            );
        };
        response_budget = fact_limits_for_response_budget(bytes);
        reservation = Some(admitted);
    }
    let report = execute_prepared_replica_fact_followup(
        prepared,
        store,
        selected,
        runtime,
        health,
        config,
        transport,
        started_at,
        response_budget,
    );
    (report, reservation)
}

pub(crate) fn settle_budgeted_facts(
    bandwidth_budget: &RemoteBandwidthBudgetStore,
    reservation: Option<&RemoteBandwidthReservation>,
    followup: &mut ReplicaFactFollowupReport,
    completed_at: UtcTimestamp,
) {
    if let Some(reservation) = reservation {
        let completed_at = completed_at.max(reservation.started_at());
        let settlement = if !followup.network_may_have_started() {
            Some(
                bandwidth_budget
                    .cancel_attempt(reservation, completed_at)
                    .map(|_| ()),
            )
        } else if followup.error_category().is_none() {
            Some(estimated_fact_network_bytes(followup).and_then(|actual| {
                bandwidth_budget
                    .complete_attempt(reservation, completed_at, actual)
                    .map(|_| ())
            }))
        } else {
            None
        };
        if settlement.is_some_and(|result| result.is_err()) {
            followup.mark_local_state_attention();
        }
    }
}

pub(crate) fn remote_ssh_environment(
    collect_config: &CollectConfig,
    inherit_remote_process_tree: bool,
    cancellation: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> crate::remote_transport::SshCommandEnvironment {
    let environment = if inherit_remote_process_tree {
        crate::remote_transport::SshCommandEnvironment::inheriting_parent_process_tree(
            collect_config.app_server_path.clone(),
        )
    } else {
        crate::remote_transport::SshCommandEnvironment::new(collect_config.app_server_path.clone())
    }
    .with_trace_log(collect_config.trace_log.clone());
    if let Some(cancellation) = cancellation {
        environment.with_cancellation(std::sync::Arc::clone(cancellation))
    } else {
        environment
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_release_contract_is_conservative_after_transport_boundary() {
        assert!(remote_sync_error_proves_transport_not_started(
            &RemoteSyncError::InvalidLimits("invalid limits")
        ));
        assert!(remote_sync_error_proves_transport_not_started(
            &RemoteSyncError::HostNotPaired {
                host_id: "dev".to_owned(),
            }
        ));
        assert!(remote_sync_error_proves_transport_not_started(
            &RemoteSyncError::PreTransportConfigurationChanged {
                host_id: "dev".to_owned(),
            }
        ));
        assert!(remote_sync_error_proves_transport_not_started(
            &RemoteSyncError::PreTransportLocal(io::Error::new(
                io::ErrorKind::WouldBlock,
                "history writer busy",
            ))
        ));
        assert!(!remote_sync_error_proves_transport_not_started(
            &RemoteSyncError::ConfigurationChanged {
                host_id: "dev".to_owned(),
            }
        ));
        assert!(!remote_sync_error_proves_transport_not_started(
            &RemoteSyncError::InvalidStartedAt
        ));
    }
}
