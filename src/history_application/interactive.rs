//! Interactive history session, including startup, staging and source-scoped query reuse.
pub(crate) mod refresh;
pub(crate) mod schedule;

use super::{
    HistoryProjectionRevision, acquire_runtime_profile_lease, history_projection_revision,
    normalize_history_warnings, query_runtime_history, runtime_history_write_permitted,
    stage_runtime_collection,
};
use crate::config::CollectConfig;
use crate::domain::TaskRecord;
use crate::history::{HistoryData, HistoryObservation, ObservationBuffer};
use crate::history_ownership::{HistoryOwnershipState, OwnershipManifestStatus};
use crate::history_profile_lease::HistoryProfileLeaseGuard;
use crate::history_query::{
    HistoryQueryContext, HistorySourceSelection, HistorySourceSelectionStatus,
    HistorySourceUnavailableReason,
};
use crate::history_runtime::HistoryRuntime;
use crate::remote_overview::RemoteOverviewHistory;
use crate::service::{
    TryRecorderInstanceLock, default_status_file, incompatible_recorder_for_cutover,
    try_acquire_recorder_instance_lock,
};
use crate::session_evidence::LocalSessionDigestEvidence;
use crate::source_history::{
    LocalObservationWriteReport, SourceHistoryStore, SourceKind, SourceMetadata,
    SourceRemoteLiveSnapshot,
};
use crate::source_identity::NodeId;
use crate::summary_report::history_view_since;
use crate::time::UtcTimestamp;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

pub(crate) const HISTORY_FLUSH_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const TUI_HISTORY_PROFILE_BUSY_WARNING: &str =
    "history persistence is read-only because another redaction profile is active";
pub(crate) enum TuiHistoryBackend {
    Runtime(Box<HistoryRuntime>),
    MemoryFallback(Box<ObservationBuffer>),
}

pub(crate) enum TuiHistoryRuntimePreparation {
    Ready(Vec<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeferredTuiHistoryPreparation {
    AlreadyPrepared,
    Ready,
}

#[derive(Debug, Default)]
pub(crate) struct TuiRemoteOverviewCache {
    pub(crate) revision: Option<HistoryProjectionRevision>,
    pub(crate) history: RemoteOverviewHistory,
    pub(crate) loaded_at: Option<Instant>,
    pub(crate) initialized: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct TuiHistoryProjectionCache {
    pub(crate) selection: HistorySourceSelection,
    since: UtcTimestamp,
    pub(crate) revision: HistoryProjectionRevision,
    pub(crate) projection: TuiHistoryProjection,
    pub(crate) loaded_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TuiHistoryCacheEffect {
    Preserve,
    RebaseRevision(u64),
    Invalidate,
}

/// History state used by the interactive UI.
///
/// The canonical store always uses SQLite. If binding fails, a read-only
/// memory view retains this process's current observation so the UI can render.
pub(crate) struct TuiHistoryStore {
    pub(crate) backend: TuiHistoryBackend,
    pub(crate) profile_lease: Option<HistoryProfileLeaseGuard>,
    runtime_preparation_pending: bool,
    pub(crate) setup_warnings: Vec<String>,
    pub(crate) projection_cache: Option<TuiHistoryProjectionCache>,
    // Only populated inside a single startup/background refresh. It is dropped
    // after Overview consumes the same request, never reused by a later refresh.
    pub(crate) query_context: Option<HistoryQueryContext>,
    #[cfg(test)]
    pub(crate) projection_cache_delivery_clones: usize,
    #[cfg(test)]
    deferred_runtime_preparation_hook: Option<Box<dyn FnOnce() + Send>>,
    #[cfg(test)]
    pub(crate) initial_history_load_hook: Option<Box<dyn FnOnce() + Send>>,
    pub(crate) remote_overview_cache: TuiRemoteOverviewCache,
}

#[derive(Clone, Debug)]
pub(crate) struct TuiHistoryProjection {
    pub(crate) history: HistoryData,
    pub(crate) selection: HistorySourceSelection,
    pub(crate) status: Option<HistorySourceSelectionStatus>,
    pub(crate) query_error: Option<String>,
}

impl TuiHistoryStore {
    pub(crate) fn with_query_request<R>(
        &mut self,
        now: UtcTimestamp,
        query: impl FnOnce(&mut Self) -> R,
    ) -> R {
        self.query_context = Some(HistoryQueryContext::new(history_view_since(now)));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| query(self)));
        self.query_context = None;
        match result {
            Ok(result) => result,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    pub(crate) fn runtime(
        runtime: HistoryRuntime,
        profile_lease: Option<HistoryProfileLeaseGuard>,
        setup_warnings: Vec<String>,
    ) -> Self {
        Self {
            backend: TuiHistoryBackend::Runtime(Box::new(runtime)),
            profile_lease,
            runtime_preparation_pending: false,
            setup_warnings,
            projection_cache: None,
            query_context: None,
            #[cfg(test)]
            projection_cache_delivery_clones: 0,
            #[cfg(test)]
            deferred_runtime_preparation_hook: None,
            #[cfg(test)]
            initial_history_load_hook: None,
            remote_overview_cache: TuiRemoteOverviewCache::default(),
        }
    }

    pub(crate) fn deferred_runtime(
        runtime: HistoryRuntime,
        profile_lease: HistoryProfileLeaseGuard,
    ) -> Self {
        let mut store = Self::runtime(runtime, Some(profile_lease), Vec::new());
        store.runtime_preparation_pending = true;
        store
    }

    pub(crate) fn memory_fallback(store: ObservationBuffer, setup_warnings: Vec<String>) -> Self {
        Self {
            backend: TuiHistoryBackend::MemoryFallback(Box::new(store)),
            profile_lease: None,
            runtime_preparation_pending: false,
            setup_warnings,
            projection_cache: None,
            query_context: None,
            #[cfg(test)]
            projection_cache_delivery_clones: 0,
            #[cfg(test)]
            deferred_runtime_preparation_hook: None,
            #[cfg(test)]
            initial_history_load_hook: None,
            remote_overview_cache: TuiRemoteOverviewCache::default(),
        }
    }

    pub(crate) fn prepare_deferred_runtime(
        &mut self,
        _codex_home: &Path,
        _redact_content: bool,
        now: UtcTimestamp,
    ) -> DeferredTuiHistoryPreparation {
        if !self.runtime_preparation_pending {
            return DeferredTuiHistoryPreparation::AlreadyPrepared;
        }

        #[cfg(test)]
        if let Some(hook) = self.deferred_runtime_preparation_hook.take() {
            hook();
        }

        let preparation = match (&mut self.backend, self.profile_lease.as_ref()) {
            (TuiHistoryBackend::Runtime(runtime), Some(profile_lease)) => {
                prepare_tui_history_runtime(runtime, profile_lease, now)
            }
            _ => {
                self.runtime_preparation_pending = false;
                return DeferredTuiHistoryPreparation::AlreadyPrepared;
            }
        };
        self.runtime_preparation_pending = false;
        match preparation {
            TuiHistoryRuntimePreparation::Ready(warnings) => {
                self.setup_warnings.extend(warnings);
                DeferredTuiHistoryPreparation::Ready
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_deferred_runtime_preparation_hook(
        &mut self,
        hook: impl FnOnce() + Send + 'static,
    ) {
        self.deferred_runtime_preparation_hook = Some(Box::new(hook));
    }

    pub(crate) fn history_root(&self) -> Option<&Path> {
        match &self.backend {
            TuiHistoryBackend::Runtime(runtime) => Some(runtime.history_root()),
            TuiHistoryBackend::MemoryFallback(_) => None,
        }
    }

    pub(crate) fn namespace(&self) -> &str {
        match &self.backend {
            TuiHistoryBackend::Runtime(runtime) => runtime.namespace(),
            TuiHistoryBackend::MemoryFallback(store) => store.namespace(),
        }
    }

    pub(crate) fn local_source_id(&self) -> Option<NodeId> {
        match &self.backend {
            TuiHistoryBackend::Runtime(runtime) => {
                Some(runtime.source_identity().node_id().clone())
            }
            TuiHistoryBackend::MemoryFallback(_) => None,
        }
    }

    pub(crate) fn source_history_store(&self) -> Option<SourceHistoryStore> {
        match &self.backend {
            TuiHistoryBackend::Runtime(runtime) => Some(runtime.source_history().clone()),
            TuiHistoryBackend::MemoryFallback(_) => None,
        }
    }

    pub(crate) fn load_remote_live_states(&self) -> Result<Vec<SourceRemoteLiveSnapshot>, String> {
        match &self.backend {
            TuiHistoryBackend::Runtime(runtime) => runtime
                .source_history()
                .load_included_remote_live_states(runtime.redaction_profile())
                .map_err(|error| format!("remote live state is unavailable: {error}")),
            TuiHistoryBackend::MemoryFallback(_) => Ok(Vec::new()),
        }
    }

    pub(crate) fn load_remote_overview_history(
        &mut self,
        unified_seed: Option<&HistoryData>,
        now: UtcTimestamp,
    ) -> Result<RemoteOverviewHistory, String> {
        let TuiHistoryBackend::Runtime(runtime) = &mut self.backend else {
            return Ok(RemoteOverviewHistory::default());
        };
        runtime
            .validate_active_sqlite_receipt()
            .map_err(|error| format!("remote Overview history storage is unavailable: {error}"))?;
        let store = runtime.source_history().clone();
        let mut metadata = store
            .list_source_metadata()
            .map_err(|error| format!("remote Overview source list is unavailable: {error}"))?
            .into_iter()
            .filter(|source| source.included_remote_for(runtime.redaction_profile()))
            .collect::<Vec<_>>();
        metadata.sort_by(|left, right| left.source_id().as_str().cmp(right.source_id().as_str()));
        // Preserve the existing visible revision-error boundary. Additional
        // local/mapping stamps below only control cache reuse.
        for source in &metadata {
            store
                .active_remote_history_ref(source.source_id(), source.aggregate_redaction_profile())
                .map_err(|error| format!("remote Overview revision is unavailable: {error}"))?;
        }
        let remote_sources = metadata.iter().map(|source| {
            (
                source.source_id().clone(),
                source.display_label().to_owned(),
            )
        });
        if let Some(history) = unified_seed {
            // The selected All query already supplied this projection. Preserve
            // source-list and active-ref errors above, but do not probe additional
            // revisions merely to cache a supplied result. A later unseeded call
            // rebuilds the optional cache with the usual consistency checks.
            self.remote_overview_cache = TuiRemoteOverviewCache::default();
            return Ok(RemoteOverviewHistory::from_unified(
                history,
                remote_sources,
                now,
            ));
        }
        let revision = history_projection_revision(runtime, &HistorySourceSelection::AllIncluded)
            .ok()
            .flatten();
        if self.remote_overview_cache.initialized
            && revision.is_some()
            && self.remote_overview_cache.revision == revision
            && self
                .remote_overview_cache
                .loaded_at
                .is_some_and(|loaded| loaded.elapsed() < HISTORY_FLUSH_INTERVAL)
        {
            return Ok(self.remote_overview_cache.history.clone());
        }
        let snapshot = query_runtime_history(
            runtime,
            &HistorySourceSelection::AllIncluded,
            history_view_since(now),
            self.query_context.as_mut(),
        )
        .map_err(|error| format!("remote Overview history query failed: {error}"))?;
        let after = history_projection_revision(runtime, &HistorySourceSelection::AllIncluded)
            .ok()
            .flatten();
        self.remote_overview_cache.revision = (revision == after).then_some(after).flatten();
        self.remote_overview_cache.history =
            RemoteOverviewHistory::from_unified(&snapshot.history, remote_sources, now);
        self.remote_overview_cache.loaded_at = Some(Instant::now());
        self.remote_overview_cache.initialized = !snapshot.history.warnings.iter().any(|warning| {
            warning.starts_with(crate::history_query::ACCOUNT_QUOTA_UNAVAILABLE_WARNING)
        });
        Ok(self.remote_overview_cache.history.clone())
    }

    fn remote_history_sources(&mut self) -> Vec<SourceMetadata> {
        let TuiHistoryBackend::Runtime(runtime) = &self.backend else {
            return Vec::new();
        };
        match runtime.source_history().list_source_metadata() {
            Ok(metadata) => metadata
                .into_iter()
                .filter(|source| source.kind() == SourceKind::Ssh)
                .collect(),
            Err(error) => {
                self.setup_warnings
                    .push(format!("history source list is unavailable: {error}"));
                Vec::new()
            }
        }
    }

    pub(crate) fn ui_source_state(&mut self) -> TuiHistorySourceState {
        TuiHistorySourceState {
            local_source_id: self.local_source_id(),
            remote_sources: self.remote_history_sources(),
            source_history_store: self.source_history_store(),
        }
    }

    fn merge_setup_warnings(&self, history: &mut HistoryData) {
        history.warnings.extend(self.setup_warnings.iter().cloned());
    }

    pub(crate) fn write_permitted(&self) -> bool {
        !self.runtime_preparation_pending
            && matches!((&self.backend, self.profile_lease.as_ref()), (TuiHistoryBackend::Runtime(runtime), Some(lease))
                if lease.state_root() == runtime.state_root()
                    && lease.profile_id() == runtime.profile_id()
                    && lease.redaction_profile() == runtime.redaction_profile()
                    && lease.validate().is_ok()
                    && runtime_history_write_permitted(runtime).unwrap_or(false))
    }

    /// Revalidates the process-lifetime profile selection immediately before
    /// every runtime write. A replaced lock/marker must fail closed even when
    /// the TUI acquired a valid lease at startup.
    fn validate_runtime_write_authority(&mut self) -> io::Result<bool> {
        if self.runtime_preparation_pending {
            return Ok(false);
        }
        if !matches!(&self.backend, TuiHistoryBackend::Runtime(_)) {
            return Ok(false);
        }
        let Some(profile_lease) = self.profile_lease.as_ref() else {
            return Ok(false);
        };
        let validation = match &self.backend {
            TuiHistoryBackend::Runtime(runtime)
                if profile_lease.state_root() != runtime.state_root()
                    || profile_lease.profile_id() != runtime.profile_id()
                    || profile_lease.redaction_profile() != runtime.redaction_profile() =>
            {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "history profile lease does not match the TUI runtime",
                ))
            }
            _ => profile_lease.validate(),
        };
        if let Err(error) = validation {
            self.profile_lease = None;
            self.setup_warnings.push(format!(
                "history persistence became read-only because its profile lease could not be revalidated: {error}"
            ));
            return Err(error);
        }
        if let TuiHistoryBackend::Runtime(runtime) = &mut self.backend {
            runtime.validate_active_sqlite_receipt()?;
            return runtime_history_write_permitted(runtime);
        }
        Ok(true)
    }

    #[cfg(test)]
    pub(crate) fn stage(&mut self, observation: &HistoryObservation) {
        match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => runtime.stage(observation),
            TuiHistoryBackend::MemoryFallback(store) => store.stage(observation),
        }
    }

    pub(crate) fn stage_collection(
        &mut self,
        observation: &HistoryObservation,
        tasks: &[TaskRecord],
        evidence: &LocalSessionDigestEvidence,
    ) {
        match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => {
                if let Some(warning) =
                    stage_runtime_collection(runtime, observation, tasks, evidence, false)
                {
                    self.setup_warnings.push(warning);
                }
            }
            TuiHistoryBackend::MemoryFallback(store) => store.stage(observation),
        }
    }

    #[cfg(test)]
    pub(crate) fn stage_full_observation(&mut self, observation: &HistoryObservation) {
        match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => runtime.stage_full_observation(observation),
            TuiHistoryBackend::MemoryFallback(store) => {
                store.stage(observation);
            }
        }
    }

    pub(crate) fn stage_full_collection(
        &mut self,
        observation: &HistoryObservation,
        tasks: &[TaskRecord],
        evidence: &LocalSessionDigestEvidence,
    ) {
        match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => {
                if let Some(warning) =
                    stage_runtime_collection(runtime, observation, tasks, evidence, true)
                {
                    self.setup_warnings.push(warning);
                }
            }
            TuiHistoryBackend::MemoryFallback(store) => {
                store.stage(observation);
            }
        }
    }

    pub(crate) fn flush_staged(&mut self) -> io::Result<Option<LocalObservationWriteReport>> {
        if !self.validate_runtime_write_authority()? {
            return Ok(None);
        }
        match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => runtime.flush_staged(),
            TuiHistoryBackend::MemoryFallback(_) => Err(memory_fallback_write_error()),
        }
    }

    pub(crate) fn flush_staged_if_due(
        &mut self,
        interval: Duration,
    ) -> io::Result<Option<LocalObservationWriteReport>> {
        if !self.validate_runtime_write_authority()? {
            return Ok(None);
        }
        match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => runtime.flush_staged_if_due(interval),
            // The fallback retains staged observations only in memory.
            TuiHistoryBackend::MemoryFallback(_) => Ok(None),
        }
    }

    pub(crate) fn flush_staged_reconcile(
        &mut self,
        from: UtcTimestamp,
        to: UtcTimestamp,
    ) -> io::Result<Option<LocalObservationWriteReport>> {
        if !self.validate_runtime_write_authority()? {
            return Ok(None);
        }
        match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => runtime.flush_staged_reconcile(from, to),
            TuiHistoryBackend::MemoryFallback(_) => Err(memory_fallback_write_error()),
        }
    }

    #[cfg(test)]
    pub(crate) fn load_since_with_staged(&mut self, since: UtcTimestamp) -> HistoryData {
        self.load_since_with_staged_selected(&HistorySourceSelection::AllIncluded, since)
            .history
    }

    pub(crate) fn projection_revision(
        &self,
        selection: &HistorySourceSelection,
    ) -> io::Result<Option<HistoryProjectionRevision>> {
        match &self.backend {
            TuiHistoryBackend::Runtime(runtime) => history_projection_revision(runtime, selection),
            TuiHistoryBackend::MemoryFallback(_) => Ok(None),
        }
    }

    /// Validates (and, for a proven no-op write, rebases) the cache without
    /// cloning its potentially large projection. The two-second maintenance
    /// poll uses this probe when it only needs to decide whether to reload.
    pub(crate) fn projection_cache_valid(
        &mut self,
        selection: &HistorySourceSelection,
        since: UtcTimestamp,
        effect: TuiHistoryCacheEffect,
    ) -> bool {
        if effect == TuiHistoryCacheEffect::Invalidate {
            self.invalidate_projection_cache();
            return false;
        }
        let Some(revision) = self.projection_revision(selection).ok().flatten() else {
            return false;
        };
        let Some(cache) = self.projection_cache.as_mut() else {
            return false;
        };
        if cache.selection != *selection
            || cache.since != since
            || cache.loaded_at.elapsed() >= HISTORY_FLUSH_INTERVAL
        {
            return false;
        }
        if let TuiHistoryCacheEffect::RebaseRevision(committed) = effect {
            // The report proves only this commit was a no-op. A recorder may
            // have published a change before our flush or before this probe.
            if cache.revision.local_observation_revision.checked_add(1) != Some(committed)
                || revision.local_observation_revision != committed
                || !cache
                    .revision
                    .same_query_inputs_except_local_revision(&revision)
            {
                return false;
            }
            cache.revision.local_observation_revision = committed;
            return true;
        }
        cache.revision == revision
    }

    pub(crate) fn clone_cached_projection(&mut self) -> Option<TuiHistoryProjection> {
        let cache = self.projection_cache.as_ref()?;
        #[cfg(test)]
        {
            self.projection_cache_delivery_clones =
                self.projection_cache_delivery_clones.saturating_add(1);
        }
        let mut projection = cache.projection.clone();
        if !self.write_permitted() {
            projection.history.read_only = true;
        }
        self.merge_setup_warnings(&mut projection.history);
        normalize_history_warnings(&mut projection.history);
        Some(projection)
    }

    pub(crate) fn cached_projection(
        &mut self,
        selection: &HistorySourceSelection,
        since: UtcTimestamp,
        effect: TuiHistoryCacheEffect,
    ) -> Option<TuiHistoryProjection> {
        self.projection_cache_valid(selection, since, effect)
            .then(|| self.clone_cached_projection())
            .flatten()
    }

    pub(crate) fn cache_projection_if_revision_consistent(
        &mut self,
        selection: &HistorySourceSelection,
        since: UtcTimestamp,
        projection: &TuiHistoryProjection,
        revision_before: Option<HistoryProjectionRevision>,
        revision_after: Option<HistoryProjectionRevision>,
    ) -> bool {
        let Some(revision) =
            revision_before.filter(|before| Some(before) == revision_after.as_ref())
        else {
            self.invalidate_projection_cache();
            return false;
        };
        self.projection_cache = Some(TuiHistoryProjectionCache {
            selection: selection.clone(),
            since,
            revision,
            projection: projection.clone(),
            loaded_at: Instant::now(),
        });
        true
    }

    pub(crate) fn invalidate_projection_cache(&mut self) {
        self.projection_cache = None;
    }

    /// Performs an ownership-consistent disk query for the exact requested
    /// projection. This deliberately bypasses the TUI's 30-second reload gate;
    /// source switches must filter before aggregation and must never reuse an
    /// all-source cache entry.
    pub(crate) fn load_since_with_staged_selected(
        &mut self,
        selection: &HistorySourceSelection,
        since: UtcTimestamp,
    ) -> TuiHistoryProjection {
        let runtime_backend = matches!(&self.backend, TuiHistoryBackend::Runtime(_));
        let revision_before = runtime_backend
            .then(|| self.projection_revision(selection).ok().flatten())
            .flatten();
        let (mut history, status, query_error, cacheable) = match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => {
                match query_runtime_history(runtime, selection, since, self.query_context.as_mut())
                {
                    Ok(snapshot) => {
                        let complete = !snapshot.history.warnings.iter().any(|warning| {
                            warning.starts_with(
                                crate::history_query::ACCOUNT_QUOTA_UNAVAILABLE_WARNING,
                            )
                        });
                        (
                            snapshot.history,
                            Some(snapshot.source_selection_status),
                            None,
                            complete,
                        )
                    }
                    Err(error) => {
                        let mut history = HistoryData::default();
                        // Only an all-source failure may expose the in-memory
                        // staged local slice. Exact source failures remain
                        // empty rather than silently falling back to All.
                        if matches!(selection, HistorySourceSelection::AllIncluded) {
                            runtime
                                .staging_history()
                                .overlay_staged_since(&mut history, since);
                        }
                        history
                            .warnings
                            .push(format!("history query failed: {error}"));
                        (history, None, Some(error.to_string()), false)
                    }
                }
            }
            TuiHistoryBackend::MemoryFallback(store) => match selection {
                HistorySourceSelection::AllIncluded => (
                    store.load_since_with_staged(since),
                    Some(HistorySourceSelectionStatus::Applied),
                    None,
                    false,
                ),
                HistorySourceSelection::Local(_) | HistorySourceSelection::Remote(_) => {
                    // Quota is account-global, so preserve it (plus memory
                    // diagnostics/read-only state) while failing closed for
                    // source-scoped local usage.
                    let mut history = store.load_since_with_staged(since);
                    history.half_hour_buckets.clear();
                    history.weekly_local_points.clear();
                    history.summary_backfill_attempted_at = None;
                    history.summary_backfill_attempt_complete = None;
                    history.warnings.push(
                        "source selection is unavailable while using a read-only memory view"
                            .to_owned(),
                    );
                    (
                        history,
                        Some(HistorySourceSelectionStatus::Unavailable(
                            HistorySourceUnavailableReason::UnavailableInMemoryView,
                        )),
                        None,
                        false,
                    )
                }
            },
        };
        if !self.write_permitted() {
            history.read_only = true;
        }
        self.merge_setup_warnings(&mut history);
        normalize_history_warnings(&mut history);
        let projection = TuiHistoryProjection {
            history,
            selection: selection.clone(),
            status,
            query_error,
        };
        if cacheable && projection.query_error.is_none() {
            let revision_after = self.projection_revision(selection).ok().flatten();
            self.cache_projection_if_revision_consistent(
                selection,
                since,
                &projection,
                revision_before,
                revision_after,
            );
        } else if runtime_backend {
            self.invalidate_projection_cache();
        }
        projection
    }

    pub(crate) fn reload_since_if_stale_with_staged_selected(
        &mut self,
        selection: &HistorySourceSelection,
        since: UtcTimestamp,
    ) -> Option<TuiHistoryProjection> {
        if matches!(&self.backend, TuiHistoryBackend::Runtime(_))
            && self.projection_cache_valid(selection, since, TuiHistoryCacheEffect::Preserve)
        {
            return None;
        }
        Some(self.load_since_with_staged_selected(selection, since))
    }

    pub(crate) fn mark_summary_backfill_attempt(
        &mut self,
        completed_at: UtcTimestamp,
        complete: bool,
    ) -> io::Result<crate::history::SummaryBackfillAttempt> {
        if !self.validate_runtime_write_authority()? {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                TUI_HISTORY_PROFILE_BUSY_WARNING,
            ));
        }
        let result = match &mut self.backend {
            TuiHistoryBackend::Runtime(runtime) => {
                runtime.mark_summary_backfill_attempt(completed_at, complete)
            }
            TuiHistoryBackend::MemoryFallback(_) => Err(memory_fallback_write_error()),
        };
        if result.is_ok() {
            self.invalidate_projection_cache();
        }
        result
    }
}

fn memory_fallback_write_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "history persistence is disabled while the source-aware runtime is unavailable",
    )
}

pub(crate) fn compact_node_id(node_id: &NodeId) -> &str {
    let value = node_id.as_str();
    value
        .strip_prefix("node-")
        .unwrap_or(value)
        .get(..8)
        .unwrap_or(value)
}
pub(crate) struct TuiHistorySourceState {
    pub(crate) local_source_id: Option<NodeId>,
    pub(crate) remote_sources: Vec<SourceMetadata>,
    pub(crate) source_history_store: Option<SourceHistoryStore>,
}

pub(crate) fn prepare_tui_history_store(config: &CollectConfig) -> TuiHistoryStore {
    tui_history_store_from_binding(
        config,
        HistoryRuntime::discover(&config.codex_home, config.redact_content),
    )
}

pub(crate) fn tui_history_store_from_binding(
    config: &CollectConfig,
    runtime: io::Result<HistoryRuntime>,
) -> TuiHistoryStore {
    match runtime {
        Ok(runtime) => match acquire_runtime_profile_lease(&runtime) {
            Ok(profile_lease) => TuiHistoryStore::deferred_runtime(runtime, profile_lease),
            Err(error) => TuiHistoryStore::runtime(
                runtime,
                None,
                vec![format!(
                    "history persistence is read-only because the requested profile cannot be selected: {error}"
                )],
            ),
        },
        Err(error) => TuiHistoryStore::memory_fallback(
            ObservationBuffer::new(None, &config.codex_home, config.redact_content),
            vec![format!(
                "source-aware history runtime unavailable; showing only this process's collected history in a read-only memory view; no history will be persisted until the source-aware state is repaired: {error}"
            )],
        ),
    }
}

pub(crate) fn prepare_tui_history_runtime(
    runtime: &mut HistoryRuntime,
    profile_lease: &HistoryProfileLeaseGuard,
    now: UtcTimestamp,
) -> TuiHistoryRuntimePreparation {
    let mut warnings = Vec::new();
    if profile_lease.state_root() != runtime.state_root()
        || profile_lease.profile_id() != runtime.profile_id()
        || profile_lease.redaction_profile() != runtime.redaction_profile()
    {
        warnings.push(
            "source-aware history profile lease does not match the TUI runtime; history persistence is read-only"
                .to_owned(),
        );
        return TuiHistoryRuntimePreparation::Ready(warnings);
    }
    if let Err(error) = profile_lease.validate() {
        warnings.push(format!(
            "source-aware history profile lease could not be verified; history persistence is read-only: {error}"
        ));
        return TuiHistoryRuntimePreparation::Ready(warnings);
    }
    match runtime.ownership().load_manifest() {
        Ok(OwnershipManifestStatus::Initialized(manifest))
            if manifest.state() == HistoryOwnershipState::V2Active
                && manifest.is_sqlite_backend() =>
        {
            if let Err(error) = runtime.validate_active_sqlite_receipt() {
                warnings.push(format!(
                    "active history storage could not be verified: {error}"
                ));
            }
            return TuiHistoryRuntimePreparation::Ready(warnings);
        }
        Ok(_) => {}
        Err(error) => {
            warnings.push(format!(
                "source-aware history ownership could not be verified; history persistence is read-only: {error}"
            ));
            return TuiHistoryRuntimePreparation::Ready(warnings);
        }
    }

    let history_root = runtime.history_root();
    // The recorder singleton is only a cutover fence. The process-lifetime
    // profile lease remains held after this short guard is dropped, while
    // ordinary V2 writes use their own short writer lease.
    let cutover_guard = match try_acquire_recorder_instance_lock(history_root) {
        Ok(TryRecorderInstanceLock::Acquired(guard)) => guard,
        Ok(TryRecorderInstanceLock::Busy) => {
            if matches!(
                runtime.ownership().load_manifest(),
                Ok(OwnershipManifestStatus::Initialized(manifest))
                    if manifest.state() == HistoryOwnershipState::V2Active && manifest.is_sqlite_backend()
            ) {
                if let Err(error) = runtime.validate_active_sqlite_receipt() {
                    warnings.push(format!(
                        "active history storage could not be verified: {error}"
                    ));
                }
                return TuiHistoryRuntimePreparation::Ready(warnings);
            }
            warnings.push(
                "SQLite history initialization is deferred while the recorder is active; only current in-memory observations are available until initialization completes"
                    .to_owned(),
            );
            return TuiHistoryRuntimePreparation::Ready(warnings);
        }
        Err(error) => {
            warnings.push(format!(
                "SQLite history initialization lock could not be verified; history persistence is read-only: {error}"
            ));
            return TuiHistoryRuntimePreparation::Ready(warnings);
        }
    };

    // The lifetime lock proves that a cooperating recorder cannot start or
    // continue during this check. Re-read legacy status only after acquiring
    // it because pre-v0.4 recorders do not participate in the lock protocol.
    let status_path = default_status_file(runtime.history_root());
    match incompatible_recorder_for_cutover(&status_path, runtime.namespace(), now) {
        Ok(Some(status)) => {
            if let Err(error) = runtime.ensure_ownership_initialized() {
                warnings.push(format!("history ownership initialization failed: {error}"));
            }
            warnings.push(format!(
                "SQLite history initialization deferred while legacy recorder pid {} may still be active",
                status.pid
            ));
        }
        Ok(None) => {
            if let Err(error) = super::activate_history_with_recorder(runtime, &cutover_guard) {
                warnings.push(format!("SQLite history initialization failed: {error}"));
            }
        }
        Err(error) => {
            if let Err(initialization_error) = runtime.ensure_ownership_initialized() {
                warnings.push(format!(
                    "history ownership initialization failed: {initialization_error}"
                ));
            }
            warnings.push(format!(
                "SQLite history initialization deferred because recorder status could not be verified at {}: {error}",
                status_path.display()
            ));
        }
    }
    if let Err(error) = profile_lease.validate() {
        warnings.push(format!(
            "source-aware history profile lease changed during cutover: {error}"
        ));
        return TuiHistoryRuntimePreparation::Ready(warnings);
    }
    TuiHistoryRuntimePreparation::Ready(warnings)
}
