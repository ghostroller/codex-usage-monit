//! Shared invariants for manual and automatic remote-sync attempts.
//!
//! A single attempt owns preflight, budget admission, exchange, fact follow-up,
//! and final publication. The caller owns startup leases and failure reporting.

use crate::config::CollectConfig;
use crate::remote_fact_sync::{RemoteFactSyncLimits, RemoteFactTransport};
use crate::remote_sync_health::{RemoteSyncErrorCategory, RemoteSyncHealthStore};
use crate::replica_fact_followup::{
    PreparedReplicaFactFollowup, ReplicaFactFollowupReport, estimated_fact_network_bytes,
    execute_prepared_replica_fact_followup, fact_limits_for_response_budget,
    prepare_replica_fact_followup,
};
use std::io;

use crate::history_profile_lease::HistoryProfileLeaseGuard;
use crate::history_runtime::HistoryRuntime;
use crate::remote_bandwidth_budget::{
    RemoteBandwidthAdmission, RemoteBandwidthBudgetPause, RemoteBandwidthBudgetStore,
    RemoteBandwidthReservation, RemoteBandwidthTransferKind,
};
use crate::remote_ingest_state::RemoteDeltaNextRequestPosition;
use crate::remote_source_metadata::finalize_remote_source_metadata;
use crate::remote_sync::{
    RemoteDeltaTransport, RemoteSyncError, RemoteSyncHostSnapshot, RemoteSyncLimits,
    RemoteSyncReport, SqliteRemoteDeltaLocalPhases, build_remote_delta_ingest_binding,
    preflight_remote_delta_position, sync_remote_delta_bounded,
};
use crate::remotes_config::RemotesConfigStore;
use crate::time::UtcTimestamp;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteSyncMode {
    Manual,
    ManualOverride,
    Automatic,
}

impl RemoteSyncMode {
    pub(crate) fn fact_transfer_kind(self) -> RemoteBandwidthTransferKind {
        match self {
            Self::Manual => RemoteBandwidthTransferKind::Manual,
            Self::ManualOverride => RemoteBandwidthTransferKind::ManualOverride,
            // A fact cursor may have expired and require a full snapshot.
            Self::Automatic => RemoteBandwidthTransferKind::AutomaticBulk,
        }
    }

    pub(crate) fn aggregate_transfer_kind(
        self,
        position: &RemoteDeltaNextRequestPosition,
    ) -> RemoteBandwidthTransferKind {
        if self == Self::Automatic
            && position.delta_cursor.is_some()
            && position.exact_range.is_none()
        {
            RemoteBandwidthTransferKind::AutomaticIncremental
        } else {
            self.fact_transfer_kind()
        }
    }

    fn stage_time(self, manual_started_at: UtcTimestamp) -> UtcTimestamp {
        match self {
            Self::Automatic => UtcTimestamp::now(),
            Self::Manual | Self::ManualOverride => manual_started_at,
        }
    }

    /// Automatic selection must still match when publishing the result.
    /// An explicit manual sync is valid even when automatic sync is disabled.
    pub(crate) fn with_selection<R>(
        self,
        store: &RemotesConfigStore,
        selected: &RemoteSyncHostSnapshot,
        operation: impl FnOnce() -> R,
    ) -> Result<R, RemoteSyncError> {
        if self != Self::Automatic {
            return Ok(operation());
        }
        store
            .with_current_host(selected.config_revision(), selected.host(), || {
                Ok(operation())
            })
            .map_err(|_| RemoteSyncError::ConfigurationChanged {
                host_id: selected.host().id().to_owned(),
            })
    }

    pub(crate) fn prepare_facts<R>(
        self,
        store: &RemotesConfigStore,
        selected: &RemoteSyncHostSnapshot,
        prepare: impl FnOnce() -> R,
    ) -> Result<R, RemoteSyncError> {
        // Planning may scan the inventory. Fence only after releasing its reads.
        let prepared = prepare();
        self.with_selection(store, selected, || prepared)
    }

    pub(crate) fn settle_facts(
        self,
        budget: &RemoteBandwidthBudgetStore,
        reservation: Option<&RemoteBandwidthReservation>,
        followup: &mut ReplicaFactFollowupReport,
        completed_at: UtcTimestamp,
        store: &RemotesConfigStore,
        selected: &RemoteSyncHostSnapshot,
    ) -> Result<(), RemoteSyncError> {
        // A concurrent disable/remove must never strand an unused reservation.
        settle_budgeted_facts(budget, reservation, followup, completed_at);
        self.with_selection(store, selected, || ())
    }
}

#[derive(Debug)]
pub(crate) enum RemoteAttemptError {
    Binding(RemoteSyncError),
    Preflight(RemoteSyncError),
    Admission(io::Error),
    Paused(Box<RemoteBandwidthBudgetPause>, UtcTimestamp),
    Sync(RemoteSyncError),
    Settlement(io::Error),
    Fence(RemoteSyncError),
    Finalize(RemoteSyncAttemptFinalizeError),
}

pub(crate) struct RemoteSyncAttempt<'a> {
    pub(crate) config: &'a CollectConfig,
    pub(crate) store: &'a RemotesConfigStore,
    pub(crate) selected: &'a RemoteSyncHostSnapshot,
    pub(crate) runtime: &'a HistoryRuntime,
    pub(crate) profile_lease: &'a HistoryProfileLeaseGuard,
    pub(crate) budget: &'a RemoteBandwidthBudgetStore,
    pub(crate) health: &'a RemoteSyncHealthStore,
    pub(crate) mode: RemoteSyncMode,
}

impl RemoteSyncAttempt<'_> {
    /// A containment failure must be published before fallible settlement or finalization.
    /// The callback lets the scheduler stop immediately even if the durable pause failed.
    pub(crate) fn run(
        self,
        transport: &mut impl RemoteDeltaTransport,
        fact_transport: &mut impl RemoteFactTransport,
        mut limits: RemoteSyncLimits,
        record_fact_health: bool,
        on_fact_containment: impl FnOnce(io::Result<()>),
    ) -> Result<(RemoteSyncReport, ReplicaFactFollowupReport), RemoteAttemptError> {
        let host = self.selected.host();
        let started_at = UtcTimestamp::now();
        let binding =
            build_remote_delta_ingest_binding(self.selected, self.runtime.profile_id().clone())
                .map_err(RemoteAttemptError::Binding)?;
        let mut local = SqliteRemoteDeltaLocalPhases::new_with_project_mapping_store(
            self.runtime.ownership(),
            self.runtime.source_history(),
            self.runtime.project_mapping_store().clone(),
        );
        let position = preflight_remote_delta_position(
            self.store,
            self.selected,
            &binding,
            &mut local,
            started_at,
        )
        .map_err(RemoteAttemptError::Preflight)?;
        let budget_now = self.mode.stage_time(started_at);
        let reservation = match self
            .budget
            .begin_sync_attempt(
                host.id(),
                Some(&binding.source().node_id),
                budget_now,
                self.mode.aggregate_transfer_kind(&position),
                limits.max_response_bytes,
                limits.max_pages.get(),
            )
            .map_err(RemoteAttemptError::Admission)?
        {
            RemoteBandwidthAdmission::Granted(reservation) => reservation,
            RemoteBandwidthAdmission::Paused(pause) => {
                return Err(RemoteAttemptError::Paused(Box::new(pause), budget_now));
            }
        };
        limits.max_response_bytes = reservation
            .granted_response_bytes()
            .map_err(RemoteAttemptError::Admission)?
            .min(limits.max_response_bytes);
        let report = sync_remote_delta_bounded(
            self.store,
            self.selected,
            self.runtime.profile_id().clone(),
            &mut local,
            transport,
            self.mode.stage_time(started_at),
            limits,
        )
        .map_err(|error| {
            if remote_sync_error_proves_transport_not_started(&error) {
                let _ = self.budget.cancel_attempt(
                    &reservation,
                    UtcTimestamp::now().max(reservation.started_at()),
                );
            }
            RemoteAttemptError::Sync(error)
        })?;
        settle_successful_remote_aggregate(
            self.budget,
            &reservation,
            &report,
            UtcTimestamp::now().max(reservation.started_at()),
            || self.mode.with_selection(self.store, self.selected, || ()),
        )?;
        let fact_started_at = UtcTimestamp::now();
        let prepared = self
            .mode
            .prepare_facts(self.store, self.selected, || {
                prepare_replica_fact_followup(
                    self.selected,
                    self.runtime,
                    self.health,
                    fact_started_at,
                )
            })
            .map_err(RemoteAttemptError::Fence)?;
        let (mut facts, reservation) =
            self.execute_budgeted_facts(prepared, fact_transport, fact_started_at);
        let completed_at = UtcTimestamp::now();
        let containment =
            facts.error_category() == Some(RemoteSyncErrorCategory::ProcessContainment);
        if containment {
            let write = if record_fact_health {
                self.health
                    .record_fact_sync_process_containment(
                        host.id(),
                        binding.source(),
                        completed_at,
                        host,
                    )
                    .map(|_| ())
            } else {
                Ok(())
            };
            on_fact_containment(write);
        }
        self.mode
            .settle_facts(
                self.budget,
                reservation.as_ref(),
                &mut facts,
                completed_at,
                self.store,
                self.selected,
            )
            .map_err(RemoteAttemptError::Fence)?;
        self.mode
            .with_selection(self.store, self.selected, || {
                if record_fact_health && !containment {
                    let _ = self.health.record_fact_sync_outcome(
                        host.id(),
                        binding.source(),
                        completed_at,
                        facts.error_category(),
                    );
                }
            })
            .map_err(RemoteAttemptError::Fence)?;
        finalize_remote_sync_attempt(self.profile_lease, self.store, self.selected, self.runtime)
            .map_err(RemoteAttemptError::Finalize)?;
        Ok((report, facts))
    }

    /// Runs the admitted follow-up after the caller has checked its host-selection policy.
    /// The local branch claims no network budget. A remote cursor can expire and
    /// require a complete snapshot, so the automatic caller always supplies its bulk policy.
    fn execute_budgeted_facts(
        &self,
        prepared: Result<PreparedReplicaFactFollowup, ReplicaFactFollowupReport>,
        transport: &mut impl RemoteFactTransport,
        started_at: UtcTimestamp,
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
            let admitted = match self.budget.begin_sync_attempt(
                self.selected.host().id(),
                self.selected.host().expected_source().map(|s| &s.node_id),
                started_at,
                self.mode.fact_transfer_kind(),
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
            self.store,
            self.selected,
            self.runtime,
            self.health,
            self.config,
            transport,
            started_at,
            response_budget,
        );
        (report, reservation)
    }
}

pub(crate) fn settle_successful_remote_aggregate(
    bandwidth_budget: &RemoteBandwidthBudgetStore,
    reservation: &RemoteBandwidthReservation,
    report: &RemoteSyncReport,
    completed_at: UtcTimestamp,
    after_settlement: impl FnOnce() -> Result<(), RemoteSyncError>,
) -> Result<(), RemoteAttemptError> {
    bandwidth_budget
        .complete_report(reservation, completed_at, report)
        .map_err(RemoteAttemptError::Settlement)?;
    after_settlement().map_err(RemoteAttemptError::Fence)
}

#[derive(Debug)]
pub(crate) enum RemoteSyncAttemptFinalizeError {
    Profile(io::Error),
    Metadata(io::Error),
}

/// Applies the common final fence only after aggregate and fact work has
/// settled. The profile lease is checked before publishing source metadata.
fn finalize_remote_sync_attempt(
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

fn settle_budgeted_facts(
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
