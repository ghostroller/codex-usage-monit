//! Source-aware history reads from one SQLite snapshot.
//!
//! This module is deliberately read-only. Ownership and project mappings are
//! checked around each query; an external change causes a bounded retry while
//! all stored quota, usage and replica evidence share one database snapshot.

mod aggregation;
mod reconciliation;

use std::collections::BTreeMap;
#[cfg(test)]
use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::str::FromStr;

#[cfg(test)]
use crate::domain::TokenUsage;
use crate::domain::{ApiCostAmount, PicoUsd};
#[cfg(test)]
use crate::history::ObservationBuffer;
use crate::history::{HistoryData, LocalHalfHourBucket, WeeklyLocalPoint};
#[cfg(test)]
use crate::history::{LocalProjectUsageGroup, LocalUsageGroup, QuotaPoint};
use crate::history_ownership::{
    HistoryOwnershipManifest, HistoryOwnershipState, HistoryOwnershipStore, OwnershipManifestStatus,
};
use crate::project_mapping::PROJECT_MAPPING_REGISTRATION_FAILED_WARNING;
use crate::project_mapping::{ProjectMappingProjection, ProjectMappingStore};
#[cfg(test)]
use crate::source_history::UsageEventFact;
use crate::source_history::{
    AccountHistoryData, ActiveFactSet, RedactionProfile, SessionUsageMetrics, SourceBucketChange,
    SourceHistoryReadBudget, SourceHistoryReader, SourceHistoryRemoteActiveRef, SourceHistoryStore,
    SourceKind, SourceMetadata, SourceSessionDigest, SourceSessionDigestChange,
};
use crate::source_identity::{NodeId, SourceIdentity};
#[cfg(test)]
use crate::source_model::ObservedProjectKey;
use crate::source_model::ThreadId;
use crate::time::{Duration, UtcTimestamp};
use crate::trace::{TraceFields, TraceOutcome, process_trace_log};

#[cfg(test)]
use aggregation::{
    WeeklyAggregationWork, WeeklySourceCursor, aggregate_source_buckets,
    aggregate_source_weekly_points, aggregate_source_weekly_points_with_work,
    assigned_canonical_reset, source_weekly_cumulative_at,
};
use aggregation::{
    aggregate_source_buckets_with_logical_threads, aggregate_source_weekly_points_for_resets,
    canonical_weekly_resets,
};
use reconciliation::{LogicalReplicaReport, resolve_logical_replicas};
#[cfg(test)]
use reconciliation::{
    ReplicaBucketIndexWork, ReplicaParticipant, add_fact_group, build_source_bucket_indices,
    digest_project_attribution_conflicts, replace_weekly_baselines_with_cycle_markers,
};

const WEEKLY_WINDOW_MINUTES: i64 = 7 * 24 * 60;
const RESET_DRIFT_SECONDS: i64 = 120;
const QUERY_EVIDENCE_LOOKBACK_DAYS: i64 = 7;
const MAX_STABLE_QUERY_ATTEMPTS: usize = 4;

pub const CROSS_SOURCE_DUPLICATE_WARNING: &str = "cross_source_duplicate_possible";
pub const REDACTED_QUERY_SKIPPED_PREVIEW_SOURCE_WARNING: &str =
    "redacted_query_skipped_preview_source";
pub const SOURCE_SELECTION_UNAVAILABLE_WARNING: &str = "source_selection_unavailable";
pub const SOURCE_SELECTION_EXCLUDED_WARNING: &str = "source_selection_excluded_from_aggregates";
pub const PROJECT_MAPPING_PARTIAL_WARNING: &str = "project_mapping_partial";
pub const PROJECT_MAPPING_UNAVAILABLE_WARNING: &str = "project_mapping_unavailable";
pub const REMOTE_MODEL_CATALOG_MISMATCH_WARNING: &str = "remote_model_catalog_fingerprint_mismatch";
/// Account quota failed; independently reconciled usage remains usable.
pub const ACCOUNT_QUOTA_UNAVAILABLE_WARNING: &str = "account_quota_history_unavailable";
/// Weekly projection failed; independently reconciled buckets and quota remain usable.
pub const WEEKLY_HISTORY_PROJECTION_UNAVAILABLE_WARNING: &str =
    "weekly_history_projection_unavailable";
pub(crate) const REMOTE_MODEL_CATALOG_UNCOVERED_TOKENS_PREFIX: &str =
    "remote_model_catalog_uncovered_tokens";
pub const DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING: &str = "duplicate_session_dedup_unavailable";
pub const DUPLICATE_SESSION_FACT_CONFLICT_WARNING: &str = "duplicate_session_fact_conflict";
pub const DUPLICATE_SESSION_PROJECT_CONFLICT_WARNING: &str = "replica_project_conflict";
const DUPLICATE_SESSION_MODEL_BREAKDOWN_PARTIAL: &str = "duplicate_session_model_breakdown_partial";
const DUPLICATE_SESSION_PROJECT_BREAKDOWN_LOWER_BOUND: &str =
    "duplicate_session_project_breakdown_lower_bound";
const DUPLICATE_SESSION_WEEKLY_REBUILT_FROM_BUCKETS: &str =
    "duplicate_session_weekly_rebuilt_from_buckets";

/// Physical source projection requested by one history reader.
///
/// `Local` carries the runtime's exact stable node identity. The selected
/// query API also receives the bound local identity and rejects a mismatched
/// value, so a stale or rotated local identity cannot accidentally select a
/// different source that merely has `SourceKind::Local` metadata.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum HistorySourceSelection {
    AllIncluded,
    Local(NodeId),
    Remote(NodeId),
}

/// User-facing source selector that can be resolved after the runtime binds
/// its stable local node identity.
///
/// This is intentionally distinct from [`HistorySourceSelection`]: the CLI
/// spelling `local` must not persist or guess a node ID before the exact
/// history runtime has been opened.
#[derive(Clone, Debug, Default, Hash, PartialEq, Eq)]
pub enum HistorySourceSelector {
    #[default]
    AllIncluded,
    Local,
    Remote(NodeId),
}

impl HistorySourceSelector {
    pub fn resolve(&self, local_source_id: &NodeId) -> HistorySourceSelection {
        match self {
            Self::AllIncluded => HistorySourceSelection::AllIncluded,
            Self::Local => HistorySourceSelection::Local(local_source_id.clone()),
            Self::Remote(source_id) => HistorySourceSelection::Remote(source_id.clone()),
        }
    }
}

impl fmt::Display for HistorySourceSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllIncluded => formatter.write_str("all"),
            Self::Local => formatter.write_str("local"),
            Self::Remote(source_id) => source_id.fmt(formatter),
        }
    }
}

impl FromStr for HistorySourceSelector {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "all" => Ok(Self::AllIncluded),
            "local" => Ok(Self::Local),
            _ => value
                .parse::<NodeId>()
                .map(Self::Remote)
                .map_err(|error| format!("source must be 'all', 'local', or a node ID: {error}")),
        }
    }
}

impl HistorySourceSelection {
    fn source_id(&self) -> Option<&NodeId> {
        match self {
            Self::AllIncluded => None,
            Self::Local(source_id) | Self::Remote(source_id) => Some(source_id),
        }
    }

    fn expected_kind(&self) -> Option<SourceKind> {
        match self {
            Self::AllIncluded => None,
            Self::Local(_) => Some(SourceKind::Local),
            Self::Remote(_) => Some(SourceKind::Ssh),
        }
    }
}

/// Why an exact source projection could not be applied safely.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum HistorySourceUnavailableReason {
    NotFound,
    RedactionIncompatible,
    KindMismatch,
    LocalIdentityMismatch,
    UnavailableInMemoryView,
}

impl HistorySourceUnavailableReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::RedactionIncompatible => "redaction_incompatible",
            Self::KindMismatch => "kind_mismatch",
            Self::LocalIdentityMismatch => "local_identity_mismatch",
            Self::UnavailableInMemoryView => "unavailable_in_memory_view",
        }
    }
}

/// Whether the requested source projection was applied to this snapshot.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum HistorySourceSelectionStatus {
    Applied,
    /// The exact source was read successfully, but it remains excluded from
    /// `AllIncluded` aggregation and logical-replica authority decisions.
    AppliedExcludedFromAggregates,
    Unavailable(HistorySourceUnavailableReason),
}

impl HistorySourceSelectionStatus {
    pub const fn is_applied(self) -> bool {
        matches!(self, Self::Applied | Self::AppliedExcludedFromAggregates)
    }
}

/// One ownership-consistent history projection.
#[derive(Clone, Debug, PartialEq)]
pub struct UnifiedHistorySnapshot {
    pub history: HistoryData,
    pub ownership_epoch: u64,
    pub source_selection: HistorySourceSelection,
    pub source_selection_status: HistorySourceSelectionStatus,
    /// V2 source identities read into this projection, in stable lexical
    /// order. An exact source remains here even when it is excluded from
    /// `AllIncluded`.
    pub included_sources: Vec<NodeId>,
    /// Included sources rejected before data access because a redacted query
    /// must never open their preview-enabled namespace.
    pub redaction_skipped_sources: Vec<NodeId>,
}

/// Loads source-aware history from the active SQLite namespace.
///
/// `source_history` must match the ownership root and profile.
pub fn load_unified_history_since(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
    since: UtcTimestamp,
) -> io::Result<UnifiedHistorySnapshot> {
    let mapping = LoadedProjectMappingProjection::default();
    load_unified_history_since_inner(
        ownership,
        source_history,
        &mapping,
        None,
        &HistorySourceSelection::AllIncluded,
        since,
    )
}

/// Runtime-facing variant that loads a detached mapping projection exactly
/// once for this query. A missing or unreadable mapping never causes an
/// identity guess: project rows stay source-scoped and carry an explicit
/// partial diagnostic.
pub fn load_unified_history_since_with_project_mapping_store(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
    project_mapping_store: &ProjectMappingStore,
    since: UtcTimestamp,
) -> io::Result<UnifiedHistorySnapshot> {
    query_with_context(
        ownership,
        source_history,
        || load_project_mapping_projection(project_mapping_store),
        None,
        None,
        &HistorySourceSelection::AllIncluded,
        &mut HistoryQueryContext::new(since),
    )?
    .into_snapshot()
}

/// Loads one ownership-consistent projection for a specific physical source.
///
/// `bound_local_source_id` must be the stable identity owned by the calling
/// runtime. It fences `Local` selections against stale or rotated identities.
/// An unavailable exact selection returns global quota data plus an explicit
/// status and warning, never an all-source or local-usage fallback.
pub fn load_unified_history_since_selected(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
    bound_local_source_id: &NodeId,
    selection: &HistorySourceSelection,
    since: UtcTimestamp,
) -> io::Result<UnifiedHistorySnapshot> {
    let mapping = LoadedProjectMappingProjection::default();
    load_unified_history_since_inner(
        ownership,
        source_history,
        &mapping,
        Some(bound_local_source_id),
        selection,
        since,
    )
}

pub fn load_unified_history_since_selected_with_project_mapping_store(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
    project_mapping_store: &ProjectMappingStore,
    bound_local_source_id: &NodeId,
    selection: &HistorySourceSelection,
    since: UtcTimestamp,
) -> io::Result<UnifiedHistorySnapshot> {
    query_with_context(
        ownership,
        source_history,
        || load_project_mapping_projection(project_mapping_store),
        None,
        Some(bound_local_source_id),
        selection,
        &mut HistoryQueryContext::new(since),
    )?
    .into_snapshot()
}

#[derive(Clone, Default, PartialEq, Eq)]
struct LoadedProjectMappingProjection {
    projection: ProjectMappingProjection,
    revision: u64,
    unavailable: bool,
}

fn load_project_mapping_projection(store: &ProjectMappingStore) -> LoadedProjectMappingProjection {
    match store.load() {
        Ok(mappings) => LoadedProjectMappingProjection {
            projection: mappings.projection(),
            revision: mappings.revision(),
            unavailable: false,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => LoadedProjectMappingProjection {
            projection: ProjectMappingProjection::default(),
            revision: 0,
            unavailable: false,
        },
        Err(_) => LoadedProjectMappingProjection {
            projection: ProjectMappingProjection::default(),
            revision: 0,
            unavailable: true,
        },
    }
}

/// Account-wide quota can fail independently of the selected usage and replica proof.
pub(crate) struct HistoryQueryResult {
    pub account_quota: io::Result<AccountHistoryData>,
    pub usage: io::Result<UnifiedHistorySnapshot>,
}

impl HistoryQueryResult {
    pub fn into_snapshot(self) -> io::Result<UnifiedHistorySnapshot> {
        match (self.account_quota, self.usage) {
            (Ok(_), usage) => usage,
            (Err(quota), Err(usage)) => {
                if SourceHistoryReadBudget::is_exhaustion(&quota) {
                    Err(quota)
                } else {
                    Err(usage)
                }
            }
            (Err(error), Ok(mut snapshot)) => {
                snapshot
                    .history
                    .warnings
                    .push(format!("{ACCOUNT_QUOTA_UNAVAILABLE_WARNING}: {error}"));
                snapshot.history.warnings.sort();
                Ok(snapshot)
            }
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct QueryInputs {
    state_root: std::path::PathBuf,
    ownership: HistoryOwnershipManifest,
    mapping: LoadedProjectMappingProjection,
    metadata: Vec<SourceMetadata>,
    local_revision: Option<(u64, u64)>,
    remote_revisions: Vec<Option<(Option<SourceHistoryRemoteActiveRef>, u64)>>,
    garbage_collection_revision: Option<u64>,
    revision_probes_valid: bool,
}

struct PreparedQuota {
    inputs: QueryInputs,
    account: io::Result<AccountHistoryData>,
}

/// One application request, with one fixed range and a single shared read allowance.
/// It must be dropped at the end of the request, never kept as a cross-refresh cache.
/// Every selection revalidates its ownership, policy, mapping and revision inputs.
/// Remote revisions remain per-source observations, not a distributed snapshot.
pub(crate) struct HistoryQueryContext {
    since: UtcTimestamp,
    budget: SourceHistoryReadBudget,
    quota: Option<PreparedQuota>,
    #[cfg(test)]
    pub(crate) quota_loads: usize,
}

impl HistoryQueryContext {
    pub fn new(since: UtcTimestamp) -> Self {
        Self {
            since,
            budget: SourceHistoryReadBudget::for_query(),
            quota: None,
            #[cfg(test)]
            quota_loads: 0,
        }
    }

    pub fn since(&self) -> UtcTimestamp {
        self.since
    }
}

fn query_inputs(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryReader<'_>,
    mapping: LoadedProjectMappingProjection,
    local_identity: Option<&SourceIdentity>,
) -> io::Result<QueryInputs> {
    let manifest = sqlite_active_manifest(ownership)?;
    let mut metadata = source_history.list_source_metadata()?;
    metadata.sort_by(|left, right| left.source_id().as_str().cmp(right.source_id().as_str()));
    let mut revision_probes_valid = true;
    let local_revision = local_identity
        .map(|identity| {
            // Account quota is shared, and metadata can select either local
            // privacy namespace. Both committed stamps use this SQL snapshot.
            Ok((
                source_history.load_local_observation_projection_revision(
                    identity,
                    RedactionProfile::Redacted,
                )?,
                source_history.load_local_observation_projection_revision(
                    identity,
                    RedactionProfile::PreviewEnabled,
                )?,
            ))
        })
        .transpose()
        .unwrap_or_else(|_: io::Error| {
            // A cache probe cannot introduce a global failure for exact remote
            // queries. Actual quota/usage reads retain their error boundaries.
            revision_probes_valid = false;
            None
        });
    let remote_revisions = metadata
        .iter()
        .filter(|source| {
            source.included_remote_for(ownership.redaction_profile())
                && !source.detached()
                && source.quota_matches_local_account()
        })
        .map(|source| {
            (|| {
                Ok((
                    source_history.active_remote_history_ref(
                        source.source_id(),
                        source.aggregate_redaction_profile(),
                    )?,
                    source_history.load_remote_history_projection_revision(
                        source.source_id(),
                        source.aggregate_redaction_profile(),
                    )?,
                ))
            })()
            .map(Some)
            .unwrap_or_else(|_: io::Error| {
                revision_probes_valid = false;
                None
            })
        })
        .collect();
    let garbage_collection_revision = source_history
        .load_history_gc_projection_revision()
        .map(Some)
        .unwrap_or_else(|_: io::Error| {
            revision_probes_valid = false;
            None
        });
    Ok(QueryInputs {
        state_root: ownership.state_root().to_owned(),
        ownership: manifest,
        mapping,
        metadata,
        local_revision,
        remote_revisions,
        garbage_collection_revision,
        revision_probes_valid,
    })
}

#[allow(clippy::too_many_arguments)]
fn query_with_context(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
    mapping: impl Fn() -> LoadedProjectMappingProjection,
    local_identity: Option<&SourceIdentity>,
    bound_local_source_id: Option<&NodeId>,
    selection: &HistorySourceSelection,
    context: &mut HistoryQueryContext,
) -> io::Result<HistoryQueryResult> {
    validate_store_bindings(ownership, source_history)?;
    for _ in 0..MAX_STABLE_QUERY_ATTEMPTS {
        // An initialization phase can legitimately have no database yet.
        // Gate it before opening storage; active database loss still fails closed.
        sqlite_active_manifest(ownership)?;
        // All source inputs, quota and replica reconciliation use one SQL read
        // snapshot. An external ownership/mapping change starts a fresh snapshot
        // on retry, while the request's budget remains shared across attempts.
        let result = source_history.read_snapshot(|reader| {
            query_with_context_attempt(
                ownership,
                reader,
                &mapping,
                local_identity,
                bound_local_source_id,
                selection,
                context,
            )
        })?;
        if let Some(result) = result {
            return Ok(result);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::WouldBlock,
        "history ownership or source policy changed repeatedly during the query",
    ))
}

#[allow(clippy::too_many_arguments)]
fn query_with_context_attempt(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryReader<'_>,
    mapping: &impl Fn() -> LoadedProjectMappingProjection,
    local_identity: Option<&SourceIdentity>,
    bound_local_source_id: Option<&NodeId>,
    selection: &HistorySourceSelection,
    context: &mut HistoryQueryContext,
) -> io::Result<Option<HistoryQueryResult>> {
    let since = context.since;
    let before = query_inputs(ownership, source_history, mapping(), local_identity)?;
    if !before.revision_probes_valid
        || context
            .quota
            .as_ref()
            .is_none_or(|quota| quota.inputs != before)
    {
        #[cfg(test)]
        {
            context.quota_loads += 1;
        }
        let evidence_since = since
            .checked_sub_signed(Duration::days(QUERY_EVIDENCE_LOOKBACK_DAYS))
            .unwrap_or(UtcTimestamp::MIN);
        let account = load_account_quota(
            source_history,
            &before.metadata,
            ownership.redaction_profile(),
            evidence_since,
            &mut context.budget,
        );
        context.quota = Some(PreparedQuota {
            inputs: before.clone(),
            account,
        });
    }
    let account = &context
        .quota
        .as_ref()
        .expect("quota initialized for this attempt")
        .account;
    let usage = load_v2_history_since(
        &V2HistoryQuery {
            query_redaction: ownership.redaction_profile(),
            backfill_epoch: before.ownership.epoch(),
            store: source_history,
            project_mapping: &before.mapping,
            bound_local_source_id,
            selection,
            since,
            metadata: &before.metadata,
            account: account.as_ref().ok(),
        },
        &mut context.budget,
    );
    // Metadata and revision probes cannot change within this attempt's SQL
    // snapshot. Ownership and mappings live outside SQL, so read both again
    // before delivery. The caller releases this snapshot before any retry.
    let after_mapping = mapping();
    let after_ownership = sqlite_active_manifest(ownership)?;
    if before.ownership != after_ownership
        || before.mapping != after_mapping
        || matches!(&usage, Ok(None))
    {
        context.quota = None;
        return Ok(None);
    }
    let account_quota = match account {
        Ok(account) => Ok(account.clone()),
        // Keep the original error (including OS code and typed cause) for
        // the compatibility adapter. Failed quota is never cached.
        Err(_) => context.quota.take().expect("failed quota exists").account,
    };
    Ok(Some(HistoryQueryResult {
        account_quota,
        usage: usage.map(|read| {
            let read = read.expect("unstable query retried above");
            UnifiedHistorySnapshot {
                history: read.history,
                ownership_epoch: before.ownership.epoch(),
                source_selection: selection.clone(),
                source_selection_status: read.source_selection_status,
                included_sources: read.included_sources,
                redaction_skipped_sources: read.redaction_skipped_sources,
            }
        }),
    }))
}

pub(crate) fn load_unified_history_with_context(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
    project_mapping_store: &ProjectMappingStore,
    identity: &SourceIdentity,
    selection: &HistorySourceSelection,
    context: &mut HistoryQueryContext,
) -> io::Result<HistoryQueryResult> {
    query_with_context(
        ownership,
        source_history,
        || load_project_mapping_projection(project_mapping_store),
        Some(identity),
        Some(identity.node_id()),
        selection,
        context,
    )
}

fn load_unified_history_since_inner(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
    project_mapping: &LoadedProjectMappingProjection,
    bound_local_source_id: Option<&NodeId>,
    selection: &HistorySourceSelection,
    since: UtcTimestamp,
) -> io::Result<UnifiedHistorySnapshot> {
    query_with_context(
        ownership,
        source_history,
        || project_mapping.clone(),
        None,
        bound_local_source_id,
        selection,
        &mut HistoryQueryContext::new(since),
    )?
    .into_snapshot()
}

fn source_selection_unavailable_warning(
    selection: &HistorySourceSelection,
    reason: HistorySourceUnavailableReason,
) -> String {
    let source_id = selection.source_id().map(NodeId::as_str).unwrap_or("all");
    format!(
        "{SOURCE_SELECTION_UNAVAILABLE_WARNING}:{}:{source_id}",
        reason.as_str()
    )
}

fn initialized_manifest(ownership: &HistoryOwnershipStore) -> io::Result<HistoryOwnershipManifest> {
    match ownership.load_manifest()? {
        OwnershipManifestStatus::Initialized(manifest) => Ok(manifest),
        OwnershipManifestStatus::Uninitialized => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "history ownership is uninitialized; initialize the runtime before querying",
        )),
    }
}

fn sqlite_active_manifest(
    ownership: &HistoryOwnershipStore,
) -> io::Result<HistoryOwnershipManifest> {
    let manifest = initialized_manifest(ownership)?;
    if manifest.state() != HistoryOwnershipState::V2Active || !manifest.is_sqlite_backend() {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "SQLite history initialization has not completed",
        ));
    }
    Ok(manifest)
}

fn validate_store_bindings(
    ownership: &HistoryOwnershipStore,
    source_history: &SourceHistoryStore,
) -> io::Result<()> {
    if source_history.state_root() != ownership.state_root()
        || source_history.profile_id() != ownership.profile_id()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source history query store does not match ownership",
        ));
    }
    Ok(())
}

struct V2HistoryRead {
    history: HistoryData,
    included_sources: Vec<NodeId>,
    redaction_skipped_sources: Vec<NodeId>,
    source_selection_status: HistorySourceSelectionStatus,
}

#[derive(Clone)]
struct SourceSlice {
    metadata: SourceMetadata,
    buckets: Vec<LocalHalfHourBucket>,
    weekly_local_points: Vec<WeeklyLocalPoint>,
}

#[derive(Clone)]
struct SourceReplicaEvidence {
    source_id: NodeId,
    redaction_profile: RedactionProfile,
    digests: Vec<SourceSessionDigest>,
    active_remote_ref: Option<SourceHistoryRemoteActiveRef>,
    active_facts: BTreeMap<ThreadId, ActiveFactSet>,
    model_catalog_compatible: bool,
}

fn mask_api_cost_projection(cost: &mut ApiCostAmount, observed_tokens: u64, observed_calls: u64) {
    cost.minimum_pico_usd = PicoUsd::default();
    cost.maximum_pico_usd = PicoUsd::default();
    cost.observed_samples = cost.observed_samples.max(observed_calls);
    cost.observed_tokens = cost.observed_tokens.max(observed_tokens);
    cost.priced_samples = 0;
    cost.priced_tokens = 0;
}

fn mask_session_model_catalog_projection(metrics: &SessionUsageMetrics) -> SessionUsageMetrics {
    let mut projected = metrics.clone();
    projected.estimated_cost_units = 0;
    projected.api_long_context_extra_cost_units = Some(0);
    mask_api_cost_projection(
        &mut projected.api_equivalent_cost,
        projected.token_usage.total_tokens,
        projected.call_count,
    );
    projected.estimator_revision = crate::history::current_history_estimator_revision();
    projected.api_pricing_catalog_revision =
        crate::api_cost::current_api_pricing_catalog_revision();
    if !projected
        .partial_reasons
        .iter()
        .any(|reason| reason == REMOTE_MODEL_CATALOG_MISMATCH_WARNING)
    {
        projected
            .partial_reasons
            .push(REMOTE_MODEL_CATALOG_MISMATCH_WARNING.to_string());
    }
    projected
}

fn mask_bucket_model_catalog_projection(bucket: &mut LocalHalfHourBucket) {
    bucket.estimated_cost_units = 0;
    bucket.api_long_context_extra_cost_units = Some(0);
    bucket.long_context_usage_unknown = true;
    bucket.estimator_revision = crate::history::current_history_estimator_revision();
    bucket.api_pricing_catalog_revision = crate::api_cost::current_api_pricing_catalog_revision();
    for group in &mut bucket.groups {
        group.estimated_cost_units = 0;
        group.api_long_context_extra_cost_units = Some(0);
        mask_api_cost_projection(
            &mut group.api_equivalent_cost,
            group.token_usage.total_tokens,
            group.call_count,
        );
        group.api_equivalent_cost_complete = false;
    }
    for group in &mut bucket.project_groups {
        group.estimated_cost_units = 0;
        group.api_long_context_extra_cost_units = Some(0);
        mask_api_cost_projection(
            &mut group.api_equivalent_cost,
            group.token_usage.total_tokens,
            group.call_count,
        );
    }
    if !bucket
        .partial_reasons
        .iter()
        .any(|reason| reason == REMOTE_MODEL_CATALOG_MISMATCH_WARNING)
    {
        bucket
            .partial_reasons
            .push(REMOTE_MODEL_CATALOG_MISMATCH_WARNING.to_string());
    }
}

fn annotate_model_catalog_uncovered_tokens(
    slices: &mut [SourceSlice],
    evidence: &[SourceReplicaEvidence],
) {
    for (slice, source) in slices.iter_mut().zip(evidence) {
        if source.model_catalog_compatible {
            continue;
        }
        for bucket in &mut slice.buckets {
            bucket.partial_reasons.push(format!(
                "{REMOTE_MODEL_CATALOG_UNCOVERED_TOKENS_PREFIX}:{}:{}",
                source.source_id.as_str(),
                bucket.token_usage.total_tokens
            ));
            bucket.partial_reasons.sort();
            bucket.partial_reasons.dedup();
        }
    }
}

fn load_account_quota(
    store: &SourceHistoryReader<'_>,
    metadata: &[SourceMetadata],
    query_redaction: RedactionProfile,
    evidence_since: UtcTimestamp,
    read_budget: &mut SourceHistoryReadBudget,
) -> io::Result<AccountHistoryData> {
    // Account quota is global and intentionally loaded once, independently
    // of how many local or SSH sources participate.
    let account_trace = process_trace_log().span("history.v2.account_load", TraceFields::new());
    let account_result = store.load_account_since_with_budget(evidence_since, read_budget);
    match &account_result {
        Ok(account) => account_trace.finish(
            TraceOutcome::Ok,
            TraceFields::new().usize("recordCount", account.quota_points.len()),
        ),
        Err(_) => account_trace.finish(TraceOutcome::Error, TraceFields::new()),
    }
    let mut account = account_result?;
    let quota_trace = process_trace_log().span(
        "history.v2.quota_merge",
        TraceFields::new().usize("localPointCount", account.quota_points.len()),
    );
    let mut remote_quota_points = Vec::new();
    let mut quota_source_count = 0;
    // Quota is an account-wide projection, independent of the token source
    // selector. Only explicit same-account, included, attached sources qualify.
    for source in metadata.iter().filter(|source| {
        source.included_remote_for(query_redaction)
            && source.quota_matches_local_account()
            && !source.detached()
    }) {
        let redaction = source.aggregate_redaction_profile();
        quota_source_count += 1;
        remote_quota_points.extend(store.load_remote_quota_since_with_budget(
            source.source_id(),
            redaction,
            evidence_since,
            read_budget,
        )?);
    }
    let remote_quota_count = remote_quota_points.len();
    if !remote_quota_points.is_empty() {
        account.quota_points.extend(remote_quota_points);
        account.quota_points = crate::quota_merge::merge_quota_points(account.quota_points);
    }
    quota_trace.finish(
        TraceOutcome::Ok,
        TraceFields::new()
            .usize("confirmedSourceCount", quota_source_count)
            .usize("remotePointCount", remote_quota_count)
            .usize("mergedPointCount", account.quota_points.len()),
    );
    Ok(account)
}

#[derive(Clone, Copy)]
struct V2HistoryQuery<'a> {
    query_redaction: RedactionProfile,
    backfill_epoch: u64,
    store: &'a SourceHistoryReader<'a>,
    project_mapping: &'a LoadedProjectMappingProjection,
    bound_local_source_id: Option<&'a NodeId>,
    selection: &'a HistorySourceSelection,
    since: UtcTimestamp,
    metadata: &'a [SourceMetadata],
    account: Option<&'a AccountHistoryData>,
}

/// Returns `None` when source policy changed during the read.
fn load_v2_history_since(
    query: &V2HistoryQuery<'_>,
    read_budget: &mut SourceHistoryReadBudget,
) -> io::Result<Option<V2HistoryRead>> {
    let trace = process_trace_log().span_with("history.v2.query", || {
        TraceFields::new().label(
            "sourceScope",
            match query.selection {
                HistorySourceSelection::AllIncluded => "all",
                HistorySourceSelection::Local(_) => "local",
                HistorySourceSelection::Remote(_) => "remote",
            },
        )
    });
    let result = load_v2_history_since_inner(query, read_budget);
    match &result {
        Ok(Some(read)) => trace.finish(
            TraceOutcome::Ok,
            TraceFields::new()
                .usize("sourceCount", read.included_sources.len())
                .usize("quotaPointCount", read.history.quota_points.len())
                .usize("bucketCount", read.history.half_hour_buckets.len())
                .usize("weeklyPointCount", read.history.weekly_local_points.len()),
        ),
        Ok(None) => trace.finish(
            TraceOutcome::Partial,
            TraceFields::new().label("reason", "revision_changed"),
        ),
        Err(_) => trace.finish(TraceOutcome::Error, TraceFields::new()),
    }
    result
}

fn load_v2_history_since_inner(
    query: &V2HistoryQuery<'_>,
    read_budget: &mut SourceHistoryReadBudget,
) -> io::Result<Option<V2HistoryRead>> {
    let V2HistoryQuery {
        query_redaction,
        backfill_epoch,
        store,
        project_mapping,
        bound_local_source_id,
        selection,
        since,
        ..
    } = *query;
    let evidence_since = since
        .checked_sub_signed(Duration::days(QUERY_EVIDENCE_LOOKBACK_DAYS))
        .unwrap_or(UtcTimestamp::MIN);
    let metadata_before = query.metadata;
    let account = query.account;
    let mut slices = Vec::new();
    let mut replica_evidence = Vec::new();
    let mut included_sources = Vec::new();
    let mut redaction_skipped_sources = Vec::new();
    let mut model_catalog_mismatch_sources = Vec::new();
    let mut source_selection_status = HistorySourceSelectionStatus::Applied;
    let detect_replicas = matches!(selection, HistorySourceSelection::AllIncluded);

    let selected_metadata = if let HistorySourceSelection::Local(source_id) = selection
        && bound_local_source_id != Some(source_id)
    {
        source_selection_status = HistorySourceSelectionStatus::Unavailable(
            HistorySourceUnavailableReason::LocalIdentityMismatch,
        );
        Vec::new()
    } else if let Some(source_id) = selection.source_id() {
        match metadata_before
            .iter()
            .find(|metadata| metadata.source_id() == source_id)
        {
            None => {
                source_selection_status = HistorySourceSelectionStatus::Unavailable(
                    HistorySourceUnavailableReason::NotFound,
                );
                Vec::new()
            }
            Some(metadata) if Some(metadata.kind()) != selection.expected_kind() => {
                source_selection_status = HistorySourceSelectionStatus::Unavailable(
                    HistorySourceUnavailableReason::KindMismatch,
                );
                Vec::new()
            }
            Some(metadata) if !query_redaction.can_read(metadata.aggregate_redaction_profile()) => {
                redaction_skipped_sources.push(metadata.source_id().clone());
                source_selection_status = HistorySourceSelectionStatus::Unavailable(
                    HistorySourceUnavailableReason::RedactionIncompatible,
                );
                Vec::new()
            }
            Some(metadata) if !metadata.include_in_aggregates() => {
                source_selection_status =
                    HistorySourceSelectionStatus::AppliedExcludedFromAggregates;
                vec![metadata]
            }
            Some(metadata) => vec![metadata],
        }
    } else {
        metadata_before
            .iter()
            .filter(|metadata| metadata.include_in_aggregates())
            .collect()
    };

    let local_source_count = selected_metadata
        .iter()
        .filter(|metadata| metadata.kind() == SourceKind::Local)
        .count();
    let remote_source_count = selected_metadata
        .iter()
        .filter(|metadata| metadata.kind() == SourceKind::Ssh)
        .count();
    let sources_trace = process_trace_log().span(
        "history.v2.source_families_load",
        TraceFields::new()
            .usize("localSourceCount", local_source_count)
            .usize("remoteSourceCount", remote_source_count),
    );
    let sources_result = (|| -> io::Result<Option<()>> {
        for metadata in selected_metadata {
            let source_redaction = metadata.aggregate_redaction_profile();
            if !query_redaction.can_read(source_redaction) {
                // Do not even open the preview namespace from a redacted query.
                redaction_skipped_sources.push(metadata.source_id().clone());
                continue;
            }

            let (mut buckets, weekly_local_points, digest_records, active_remote_ref) =
                match metadata.kind() {
                    SourceKind::Local => {
                        let snapshot = store.load_local_observation_snapshot_since_with_budget(
                            metadata.source_id(),
                            source_redaction,
                            evidence_since,
                            detect_replicas,
                            read_budget,
                        )?;
                        if snapshot.source != *metadata {
                            return Ok(None);
                        }
                        (
                            snapshot.buckets,
                            snapshot.weekly_local_points,
                            snapshot.session_digest_records,
                            None,
                        )
                    }
                    SourceKind::Ssh => {
                        // One combined snapshot call per remote source. It holds the
                        // remote active-generation lock across bucket and digest
                        // families, so a generation switch cannot splice them. The
                        // current exporter has no remote weekly wire family; weekly
                        // cumulative points are derived from these source buckets.
                        let snapshot = store.load_remote_history_snapshot_since_with_budget(
                            metadata.source_id(),
                            source_redaction,
                            evidence_since,
                            read_budget,
                        )?;
                        let buckets = snapshot
                            .bucket_records
                            .iter()
                            .filter_map(|record| match record.change() {
                                SourceBucketChange::Upsert(bucket) => Some((**bucket).clone()),
                                SourceBucketChange::Tombstone => None,
                            })
                            .collect();
                        (
                            buckets,
                            Vec::new(),
                            snapshot.session_digest_records,
                            snapshot.active_ref,
                        )
                    }
                };
            let model_catalog_compatible = active_remote_ref.as_ref().is_none_or(|active| {
                active
                    .binding()
                    .revisions()
                    .model_catalog_fingerprint
                    .as_str()
                    == crate::model_catalog::model_catalog_fingerprint()
            });
            if !model_catalog_compatible {
                for bucket in &mut buckets {
                    mask_bucket_model_catalog_projection(bucket);
                }
                model_catalog_mismatch_sources.push(metadata.source_id().clone());
            }
            let digests = digest_records
                .into_iter()
                .filter_map(|record| match record.change() {
                    SourceSessionDigestChange::Upsert(digest) => Some((**digest).clone()),
                    SourceSessionDigestChange::Tombstone => None,
                })
                .collect();
            included_sources.push(metadata.source_id().clone());
            slices.push(SourceSlice {
                metadata: metadata.clone(),
                buckets,
                weekly_local_points,
            });
            replica_evidence.push(SourceReplicaEvidence {
                source_id: metadata.source_id().clone(),
                redaction_profile: source_redaction,
                digests,
                active_remote_ref,
                active_facts: BTreeMap::new(),
                model_catalog_compatible,
            });
        }
        Ok(Some(()))
    })();
    let loaded_bucket_count = slices.iter().map(|slice| slice.buckets.len()).sum();
    let loaded_weekly_count = slices
        .iter()
        .map(|slice| slice.weekly_local_points.len())
        .sum();
    let loaded_digest_count = replica_evidence
        .iter()
        .map(|evidence| evidence.digests.len())
        .sum();
    match &sources_result {
        Ok(Some(())) => sources_trace.finish(
            TraceOutcome::Ok,
            TraceFields::new()
                .usize("bucketRecordCount", loaded_bucket_count)
                .usize("weeklyRecordCount", loaded_weekly_count)
                .usize("digestRecordCount", loaded_digest_count),
        ),
        Ok(None) => sources_trace.finish(TraceOutcome::Partial, TraceFields::new()),
        Err(_) => sources_trace.finish(TraceOutcome::Error, TraceFields::new()),
    }
    if sources_result?.is_none() {
        return Ok(None);
    }

    included_sources.sort_by(|left, right| left.as_str().cmp(right.as_str()));
    redaction_skipped_sources.sort_by(|left, right| left.as_str().cmp(right.as_str()));

    // Weekly schedules are a separate projection. A resource/allocation failure
    // here must not discard account quota or independently reconcilable buckets.
    let (weekly_cycle_resets, mut weekly_warning) = match account
        .map(|account| canonical_weekly_resets(&slices, &account.quota_points))
        .transpose()
    {
        Ok(resets) => (resets, None),
        Err(error) => (
            None,
            Some(format!(
                "{WEEKLY_HISTORY_PROJECTION_UNAVAILABLE_WARNING}: {error}"
            )),
        ),
    };
    let mut replica_report = LogicalReplicaReport::default();
    if matches!(selection, HistorySourceSelection::AllIncluded) {
        // Preserve the reset-cycle interpretation from the physical inputs.
        // Logical replica resolution clears cumulative baselines because they
        // cannot be decomposed per thread; canonicalizing first prevents each
        // rolling zero-usage estimate from becoming an anchored marker.
        let replica_trace = process_trace_log().span_with("history.v2.replica_resolve", || {
            TraceFields::new()
                .usize("sourceCount", slices.len())
                .usize("digestRecordCount", loaded_digest_count)
        });
        let replica_result = resolve_logical_replicas(
            store,
            &mut slices,
            &mut replica_evidence,
            &project_mapping.projection,
            weekly_cycle_resets.as_deref().unwrap_or_default(),
            read_budget,
        );
        match &replica_result {
            Ok(report) => replica_trace.finish(
                TraceOutcome::Ok,
                TraceFields::new()
                    .usize("logicalThreadCount", report.logical_threads.len())
                    .usize("warningCount", report.warnings.len()),
            ),
            Err(_) => replica_trace.finish(TraceOutcome::Error, TraceFields::new()),
        }
        // Replica failures still fail the query: returning physical buckets
        // without completing reconciliation could count the same usage twice.
        replica_report = replica_result?;
    }

    // Replica reconciliation can remove duplicated remote groups or rebuild
    // buckets from exact facts. Record the uncovered token count only after
    // that projection so Summary does not over- or under-subtract coverage.
    annotate_model_catalog_uncovered_tokens(&mut slices, &replica_evidence);

    let weekly_local_points = if let Some(resets) = weekly_cycle_resets {
        match aggregate_source_weekly_points_for_resets(&slices, &resets, since) {
            Ok(points) => points,
            Err(error) => {
                weekly_warning = Some(format!(
                    "{WEEKLY_HISTORY_PROJECTION_UNAVAILABLE_WARNING}: {error}"
                ));
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    // The durable Summary backfill marker describes reconstruction of this
    // machine's local rollout history. It is meaningful for the all-source or
    // exact-current-local projections, but must not make a remote-only view
    // appear locally backfilled.
    let marker = if source_selection_status.is_applied()
        && matches!(
            selection,
            HistorySourceSelection::AllIncluded | HistorySourceSelection::Local(_)
        ) {
        store.load_v2_summary_backfill_attempt(query_redaction, backfill_epoch)?
    } else {
        None
    };
    let aggregate_trace = process_trace_log().span_with("history.v2.bucket_aggregate", || {
        TraceFields::new()
            .usize("sourceCount", slices.len())
            .usize("inputBucketCount", loaded_bucket_count)
    });
    let bucket_projection = aggregate_source_buckets_with_logical_threads(
        &slices,
        &project_mapping.projection,
        &replica_report.logical_threads,
    );
    aggregate_trace.finish(
        TraceOutcome::Ok,
        TraceFields::new().usize("outputBucketCount", bucket_projection.buckets.len()),
    );
    let mut history = HistoryData {
        quota_points: account
            .into_iter()
            .flat_map(|account| &account.quota_points)
            .filter(|point| point.observed_at >= since)
            .cloned()
            .collect(),
        half_hour_buckets: bucket_projection
            .buckets
            .into_iter()
            .filter(|bucket| bucket.ends_at > since)
            .collect(),
        weekly_local_points: weekly_local_points.into(),
        ..HistoryData::default()
    };
    if let Some(marker) = marker {
        history.summary_backfill_attempted_at = Some(marker.completed_at);
        history.summary_backfill_attempt_complete = Some(marker.complete);
    }
    history.warnings.extend(replica_report.warnings);
    history.warnings.extend(weekly_warning);
    for source_id in &model_catalog_mismatch_sources {
        history.warnings.push(format!(
            "{REMOTE_MODEL_CATALOG_MISMATCH_WARNING}:{}",
            source_id.as_str()
        ));
    }
    if bucket_projection.unmapped_projects {
        history
            .warnings
            .push(PROJECT_MAPPING_PARTIAL_WARNING.to_string());
    }
    if project_mapping.unavailable && bucket_projection.project_observations {
        history
            .warnings
            .push(PROJECT_MAPPING_UNAVAILABLE_WARNING.to_string());
    }
    if history.half_hour_buckets.iter().any(|bucket| {
        bucket
            .partial_reasons
            .iter()
            .any(|reason| reason == PROJECT_MAPPING_REGISTRATION_FAILED_WARNING)
    }) {
        history
            .warnings
            .push(PROJECT_MAPPING_REGISTRATION_FAILED_WARNING.to_string());
    }
    for source_id in &redaction_skipped_sources {
        history.warnings.push(format!(
            "{REDACTED_QUERY_SKIPPED_PREVIEW_SOURCE_WARNING}:{}",
            source_id.as_str()
        ));
    }
    if let HistorySourceSelectionStatus::Unavailable(reason) = source_selection_status {
        history
            .warnings
            .push(source_selection_unavailable_warning(selection, reason));
    } else if source_selection_status == HistorySourceSelectionStatus::AppliedExcludedFromAggregates
        && let Some(source_id) = selection.source_id()
    {
        history.warnings.push(format!(
            "{SOURCE_SELECTION_EXCLUDED_WARNING}:{}",
            source_id.as_str()
        ));
    }
    history.warnings.sort();
    history.warnings.dedup();

    Ok(Some(V2HistoryRead {
        history,
        included_sources,
        redaction_skipped_sources,
        source_selection_status,
    }))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::num::{NonZeroU32, NonZeroU64};
    use std::path::Path;

    use jiff::tz::Offset;

    use super::*;
    use crate::api_cost::API_PRICING_CATALOG_REVISION;
    use crate::domain::{ApiCostAmount, PicoUsd, Provenance};
    use crate::history::{
        HISTORY_ESTIMATOR_REVISION, HISTORY_METRIC_REVISION, HISTORY_PROJECT_BREAKDOWN_REVISION,
        HistoryObservation,
    };
    use crate::project_mapping::{ProjectMappingStore, ProjectObservation, SourceObservedProject};
    use crate::remote_protocol::{ProtocolRevisions, SourceGeneration};
    use crate::source_history::{
        CompleteFactBatch, FactBatchId, FactBatchKind, FactCursor, SessionDigestFingerprint,
        SessionUsageMetrics, SourceBucketRecord, SourceHistoryRemoteBinding,
        SourceHistoryRemoteGenerationId, SourceSessionDigestRecord, SourceWeeklyRecord,
        UsageEventFactRecord, UsageEventId,
    };
    use crate::source_model::{SessionReplicaKey, ThreadId};
    use crate::summary::{SummarySample, SummaryWindow, summarize_samples};

    const SOURCE_A: &str = "node-0123456789abcdef0123456789abcdef";
    const SOURCE_B: &str = "node-fedcba9876543210fedcba9876543210";
    const SOURCE_C: &str = "node-11111111111111111111111111111111";

    fn query_observation(version: u32) -> HistoryObservation {
        // Keep the persisted quota key fixed: each publication replaces one
        // sample, so this snapshot test does not depend on sampling windows.
        let mut point = quota(at(2, 9, 0), at(8, 0, 0));
        point.used_percent = 20.0 * f64::from(version);
        point.remaining_percent = 100.0 - point.used_percent;
        HistoryObservation {
            observed_at: at(2, 10, 15) + Duration::minutes(i64::from(version)),
            quota_points: vec![point],
            half_hour_buckets: vec![bucket(at(2, 10, 0), 10 * u64::from(version), "local")],
            ..HistoryObservation::default()
        }
    }

    fn commit_query_observation(
        ownership: &HistoryOwnershipStore,
        store: &SourceHistoryStore,
        identity: &SourceIdentity,
        version: u32,
    ) {
        let lease = ownership.acquire_writer_lease().unwrap();
        let active = initialized_manifest(ownership).unwrap();
        let authority = ownership.authorize_v2_write(&lease, &active).unwrap();
        let report = store
            .writer(&authority)
            .unwrap()
            .record_local_observation(
                identity,
                "local",
                ownership.redaction_profile(),
                &query_observation(version),
                crate::source_history::LocalObservationMode::Incremental,
            )
            .unwrap();
        assert_eq!(report.revision, u64::from(version));
    }

    fn query_observation_fixture() -> (
        tempfile::TempDir,
        HistoryOwnershipStore,
        SourceHistoryStore,
        SourceIdentity,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let canonical_directory = fs::canonicalize(directory.path()).unwrap();
        let root = canonical_directory.join("state");
        let (ownership, store) = stores(
            &root,
            &canonical_directory.join("codex"),
            RedactionProfile::Redacted,
        );
        let identity =
            crate::source_identity::SourceIdentityStore::at_path(root.join("source-identity.json"))
                .load()
                .unwrap();
        commit_query_observation(&ownership, &store, &identity, 1);
        (directory, ownership, store, identity)
    }

    fn persisted_history_records(store: &SourceHistoryStore) -> Vec<(String, String, Vec<u8>)> {
        store
            .sqlite_database()
            .read(|connection| {
                let mut statement = connection
                    .prepare(
                        "SELECT namespace,record_key,payload FROM history_records \
                         UNION ALL SELECT 'state',state_key,payload FROM history_state \
                         ORDER BY 1,2",
                    )
                    .map_err(crate::source_history::database::sql_error)?;
                statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                    .map_err(crate::source_history::database::sql_error)?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(crate::source_history::database::sql_error)
            })
            .unwrap()
    }

    #[test]
    fn sqlite_weekly_projection_failure_preserves_quota_buckets_and_stored_history() {
        let (_directory, ownership, store, identity) = query_observation_fixture();
        let persisted = persisted_history_records(&store);
        let expected = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();

        // Zero fails canonicalization; one permits its single quota candidate
        // but cannot allocate a cycle plan. Neither is a storage/read failure.
        for limit in [0, 1] {
            for selection in [
                HistorySourceSelection::AllIncluded,
                HistorySourceSelection::Local(identity.node_id().clone()),
            ] {
                let (result, stats) = store.sqlite_database().measure_io(|| {
                    aggregation::with_weekly_projection_budget(limit, || {
                        load_unified_history_since_selected(
                            &ownership,
                            &store,
                            identity.node_id(),
                            &selection,
                            at(2, 0, 0),
                        )
                    })
                });
                let history = result.unwrap().history;
                assert_eq!(history.quota_points, expected.history.quota_points);
                assert_eq!(
                    history.half_hour_buckets,
                    expected.history.half_hour_buckets
                );
                assert!(history.weekly_local_points.is_empty());
                assert!(!history.weekly_projection_available());
                assert_eq!(
                    history
                        .warnings
                        .iter()
                        .filter(|warning| {
                            warning.starts_with(WEEKLY_HISTORY_PROJECTION_UNAVAILABLE_WARNING)
                        })
                        .count(),
                    1
                );
                assert!(
                    history
                        .warnings
                        .iter()
                        .all(|warning| !warning.starts_with("history query failed"))
                );
                assert_eq!(stats.write_connection_opens, 0);
                assert_eq!(persisted_history_records(&store), persisted);
            }
        }

        // The scoped budget and failure state cannot leak into a later query.
        let recovered = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        assert!(recovered.history.weekly_projection_available());
        assert_eq!(recovered.history, expected.history);
    }

    fn replicated_usage_with_quota()
    -> (tempfile::TempDir, HistoryOwnershipStore, SourceHistoryStore) {
        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex-home"),
            RedactionProfile::Redacted,
        );
        for (id, label, project) in [
            (SOURCE_A, "alpha", observed('a')),
            (SOURCE_B, "beta", observed('b')),
        ] {
            let metadata = source(id, label, SourceKind::Local, RedactionProfile::Redacted);
            install_local_replica(
                &store,
                &metadata,
                bucket(at(2, 10, 0), 10, project.as_str()),
                session_digest(metadata.source_id(), at(2, 0, 0), 'a', 10, 1, project),
                Vec::new(),
            );
        }
        store
            .record_account_points(&[quota(at(2, 9, 0), at(8, 0, 0))])
            .unwrap();
        (directory, ownership, store)
    }

    #[test]
    fn sqlite_weekly_projection_failure_still_deduplicates_replica_buckets() {
        let (_directory, ownership, store) = replicated_usage_with_quota();
        let persisted = persisted_history_records(&store);
        for limit in [0, 1] {
            let history = aggregation::with_weekly_projection_budget(limit, || {
                load_unified_history_since(&ownership, &store, at(2, 0, 0))
            })
            .unwrap()
            .history;
            assert!(!history.weekly_projection_available());
            assert_eq!(history.quota_points.len(), 1);
            assert_eq!(history.half_hour_buckets.len(), 1);
            let bucket = &history.half_hour_buckets[0];
            assert_eq!(bucket.token_usage.total_tokens, 10);
            assert_eq!(bucket.project_groups.len(), 1);
            assert_eq!(bucket.project_groups[0].thread_id, "logical-thread:thread");
            assert!(
                !history
                    .warnings
                    .iter()
                    .any(|warning| warning == DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING)
            );
            assert_eq!(persisted_history_records(&store), persisted);
        }
    }

    #[test]
    fn unreadable_quota_recovers_without_losing_exact_or_deduplicated_usage() {
        let (_directory, ownership, store) = replicated_usage_with_quota();
        let persisted = persisted_history_records(&store);
        // Corrupt only the account payload. Both physical replicas remain readable.
        let db = store.sqlite_database();
        let namespace = persisted
            .iter()
            .find(|(_, _, bytes)| {
                serde_json::from_slice::<crate::history::QuotaPoint>(bytes).is_ok()
            })
            .unwrap()
            .0
            .clone();
        db.write(|connection| {
            let count = connection
                .execute(
                    "UPDATE history_records SET payload=?1 WHERE namespace=?2",
                    rusqlite::params![b"invalid", namespace],
                )
                .map_err(crate::source_history::database::sql_error)?;
            assert_eq!(count, 1);
            Ok(())
        })
        .unwrap();
        let damaged = persisted_history_records(&store);
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        let local: NodeId = SOURCE_A.parse().unwrap();
        let exact = HistorySourceSelection::Local(local.clone());
        for selection in [&HistorySourceSelection::AllIncluded, &exact] {
            let read = query_with_context(
                &ownership,
                &store,
                LoadedProjectMappingProjection::default,
                None,
                Some(&local),
                selection,
                &mut context,
            )
            .unwrap()
            .into_snapshot()
            .unwrap();
            assert!(read.source_selection_status.is_applied());
            assert!(read.history.quota_points.is_empty());
            assert!(!read.history.weekly_projection_available());
            assert!(read.history.weekly_local_points.is_empty());
            assert_eq!(read.history.half_hour_buckets.len(), 1);
            assert_eq!(
                read.history.half_hour_buckets[0].token_usage.total_tokens,
                10
            );
            assert_eq!(read.history.half_hour_buckets[0].project_groups.len(), 1);
            assert_eq!(
                read.history
                    .warnings
                    .iter()
                    .filter(|w| w.starts_with(ACCOUNT_QUOTA_UNAVAILABLE_WARNING))
                    .count(),
                1
            );
        }
        assert_eq!(context.quota_loads, 2);
        assert_eq!(persisted_history_records(&store), damaged);
        let original_quota = persisted
            .iter()
            .find(|(ns, _, _)| *ns == namespace)
            .unwrap();
        db.write(|connection| {
            connection
                .execute(
                    "UPDATE history_records SET payload=?1 WHERE namespace=?2 AND record_key=?3",
                    rusqlite::params![original_quota.2, namespace, original_quota.1],
                )
                .map_err(crate::source_history::database::sql_error)?;
            Ok(())
        })
        .unwrap();
        let recovered = query_with_context(
            &ownership,
            &store,
            LoadedProjectMappingProjection::default,
            None,
            Some(&local),
            &exact,
            &mut context,
        )
        .unwrap()
        .into_snapshot()
        .unwrap()
        .history;
        assert_eq!(recovered.quota_points.len(), 1);
        assert!(recovered.weekly_projection_available());
    }

    #[test]
    fn sqlite_more_than_sixteen_weekly_cycles_preserve_existing_records() {
        let (_directory, ownership, store, _identity) = query_observation_fixture();
        let quota_points = (0_i64..20)
            .map(|index| quota(at(2, 9, 0), at(8, 0, 0) + Duration::minutes(index * 3)))
            .collect::<Vec<_>>();
        store.record_account_points(&quota_points).unwrap();
        let persisted = persisted_history_records(&store);
        let result = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        assert_eq!(result.history.quota_points.len(), 20);
        assert_eq!(
            result.history.half_hour_buckets[0].token_usage.total_tokens,
            10
        );
        assert!(result.history.weekly_projection_available());
        assert_eq!(
            result
                .history
                .weekly_local_points
                .iter()
                .map(|point| point.resets_at)
                .collect::<BTreeSet<_>>()
                .len(),
            20
        );
        assert_eq!(persisted_history_records(&store), persisted);
    }

    #[test]
    fn request_context_reads_sql_inputs_once_within_a_bounded_read_budget() {
        let (_directory, ownership, store, identity) = query_observation_fixture();
        let database = store.sqlite_database();
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        let (result, stats) = database.measure_io(|| {
            query_with_context(
                &ownership,
                &store,
                LoadedProjectMappingProjection::default,
                Some(&identity),
                Some(identity.node_id()),
                &HistorySourceSelection::Local(identity.node_id().clone()),
                &mut context,
            )
        });
        let snapshot = result.unwrap().into_snapshot().unwrap();
        assert_eq!(
            snapshot.history.quota_points,
            query_observation(1).quota_points
        );
        assert_eq!(
            snapshot.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            10
        );
        assert_eq!(context.quota_loads, 1);
        assert_eq!(stats.connection_opens, 1, "{stats:?}");
        assert_eq!(stats.write_connection_opens, 0, "{stats:?}");
        assert_eq!(stats.existence_checks, 0, "{stats:?}");
        assert_eq!(
            stats.calls, 1,
            "all query families use the outer read: {stats:?}"
        );
        assert_eq!(
            stats.rejected_reentries, 0,
            "no family reenters a hidden connection: {stats:?}"
        );
        assert!(!database.is_transaction_active());
    }

    #[test]
    fn request_context_keeps_sql_snapshot_and_retries_with_new_external_mapping() {
        use std::cell::Cell;

        for change_mapping in [false, true] {
            let (directory, ownership, store, identity) = query_observation_fixture();
            let mapping_store =
                ProjectMappingStore::new(directory.path().join("config/project-mappings.json"));
            let calls = Cell::new(0);
            let database = store.sqlite_database();
            let selection = HistorySourceSelection::Local(identity.node_id().clone());
            let mut context = HistoryQueryContext::new(at(2, 0, 0));
            let (result, stats) = database.measure_io(|| {
                query_with_context(
                    &ownership,
                    &store,
                    || {
                        let call = calls.get();
                        calls.set(call + 1);
                        if call == 1 {
                            // The first attempt has already read quota and usage.
                            // Commit on another thread so it cannot inherit this
                            // thread's SQL read scope; joining proves publication
                            // completed before the external after fence proceeds.
                            let writer_ownership = ownership.clone();
                            let writer_store = store.clone();
                            let writer_identity = identity.clone();
                            std::thread::spawn(move || {
                                commit_query_observation(
                                    &writer_ownership,
                                    &writer_store,
                                    &writer_identity,
                                    2,
                                );
                            })
                            .join()
                            .unwrap();
                            if change_mapping {
                                mapping_store
                                    .resolve_or_create_batch(
                                        0,
                                        vec![mapping_observation(
                                            identity.node_id().as_str(),
                                            observed('a'),
                                            "local",
                                        )],
                                    )
                                    .unwrap();
                            }
                        }
                        load_project_mapping_projection(&mapping_store)
                    },
                    Some(&identity),
                    Some(identity.node_id()),
                    &selection,
                    &mut context,
                )
            });
            let snapshot = result.unwrap().into_snapshot().unwrap();
            let expected_version = if change_mapping { 2 } else { 1 };
            assert_eq!(
                snapshot.history.quota_points,
                query_observation(expected_version).quota_points
            );
            assert_eq!(
                snapshot.history.half_hour_buckets[0]
                    .token_usage
                    .total_tokens,
                10 * u64::from(expected_version)
            );
            assert_eq!(context.quota_loads, expected_version as usize);
            assert_eq!(calls.get(), 2 * expected_version as usize);
            assert_eq!(
                stats.connection_opens, expected_version as usize,
                "{stats:?}"
            );
            assert_eq!(stats.write_connection_opens, 0, "{stats:?}");
            assert!(!database.is_transaction_active());

            // A subsequent request must observe the completed SQL publication
            // even when the first request correctly retained its old snapshot.
            let current = query_with_context(
                &ownership,
                &store,
                || load_project_mapping_projection(&mapping_store),
                Some(&identity),
                Some(identity.node_id()),
                &selection,
                &mut context,
            )
            .unwrap()
            .into_snapshot()
            .unwrap();
            assert_eq!(
                current.history.quota_points,
                query_observation(2).quota_points
            );
            assert_eq!(
                current.history.half_hour_buckets[0]
                    .token_usage
                    .total_tokens,
                20
            );
            assert_eq!(context.quota_loads, 2);
        }
    }

    #[test]
    fn request_context_reuses_quota_and_invalidates_source_policy() {
        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex"),
            RedactionProfile::Redacted,
        );
        let local = source(
            SOURCE_A,
            "local",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        store.save_source_metadata(&local).unwrap();
        store
            .record_account_points(&[quota(at(2, 9, 0), at(8, 0, 0))])
            .unwrap();
        activate_v2(&ownership);
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        for selection in [
            HistorySourceSelection::AllIncluded,
            HistorySourceSelection::Local(local.source_id().clone()),
        ] {
            let result = query_with_context(
                &ownership,
                &store,
                LoadedProjectMappingProjection::default,
                None,
                Some(local.source_id()),
                &selection,
                &mut context,
            )
            .unwrap();
            assert_eq!(result.account_quota.as_ref().unwrap().quota_points.len(), 1);
            assert_eq!(
                result.into_snapshot().unwrap().history.quota_points.len(),
                1
            );
        }
        assert_eq!(context.quota_loads, 1);
        store
            .update_source_metadata(local.source_id(), |source| {
                source.set_include_in_aggregates(false);
                Ok(())
            })
            .unwrap();
        let changed = query_with_context(
            &ownership,
            &store,
            LoadedProjectMappingProjection::default,
            None,
            Some(local.source_id()),
            &HistorySourceSelection::Local(local.source_id().clone()),
            &mut context,
        )
        .unwrap()
        .into_snapshot()
        .unwrap();
        assert_eq!(context.quota_loads, 2);
        assert_eq!(
            changed.source_selection_status,
            HistorySourceSelectionStatus::AppliedExcludedFromAggregates
        );
    }

    #[test]
    fn sqlite_independent_gc_invalidates_request_and_projection_cache() {
        use crate::history_runtime::HistoryRuntime;

        fn complete_gc_pass(
            writer: &crate::source_history::SourceHistoryWriter<'_, '_, '_>,
            observed_at: UtcTimestamp,
        ) -> usize {
            let mut shards_pruned = 0;
            for _ in 0..64 {
                let report = writer.garbage_collect(observed_at).unwrap();
                shards_pruned += report.shards_pruned;
                if !report.work_pending {
                    return shards_pruned;
                }
            }
            panic!("SQLite GC did not complete within 64 work units");
        }

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex");
        fs::create_dir(&codex_home).unwrap();
        let mut runtime = HistoryRuntime::new_with_project_mapping_store(
            root.join("history-v1"),
            &codex_home,
            false,
            ProjectMappingStore::new(directory.path().join("config/project-mappings.json")),
        )
        .unwrap();
        let active = runtime.ensure_v2_active().unwrap();
        let starts_at = at(2, 10, 0);
        let point = quota(starts_at, starts_at + Duration::days(7));
        runtime.stage(&HistoryObservation {
            observed_at: starts_at + Duration::minutes(15),
            quota_points: vec![point.clone()],
            half_hour_buckets: vec![bucket(starts_at, 10, "local")],
            ..HistoryObservation::default()
        });
        assert!(runtime.flush_staged().unwrap().is_some());
        let selection = HistorySourceSelection::Local(runtime.source_identity().node_id().clone());
        let before = crate::history_application::history_projection_revision(&runtime, &selection)
            .unwrap()
            .unwrap();
        let mut context = HistoryQueryContext::new(starts_at);
        let initial = runtime
            .query_history_selected(&HistorySourceSelection::AllIncluded, &mut context)
            .unwrap();
        assert_eq!(initial.history.quota_points, vec![point]);
        assert_eq!(initial.history.half_hour_buckets.len(), 1);
        assert_eq!(context.quota_loads, 1);

        // Advance the trusted retention clock with its required confirmations.
        // GC is independent of a new local observation or remote publication.
        {
            let lease = runtime.ownership().acquire_writer_lease().unwrap();
            let authority = runtime
                .ownership()
                .authorize_v2_write(&lease, &active)
                .unwrap();
            let writer = runtime.source_history().writer(&authority).unwrap();
            // Finish the pass started by flush_staged before advancing its clock.
            assert_eq!(
                complete_gc_pass(&writer, starts_at + Duration::minutes(15)),
                0
            );
            for elapsed_days in [40, 41] {
                assert_eq!(
                    complete_gc_pass(&writer, starts_at + Duration::days(elapsed_days)),
                    0
                );
                assert_eq!(
                    runtime
                        .source_history()
                        .load_history_gc_projection_revision()
                        .unwrap(),
                    before.garbage_collection_revision
                );
            }
            assert!(complete_gc_pass(&writer, starts_at + Duration::days(42)) > 0);
        }
        let after = crate::history_application::history_projection_revision(&runtime, &selection)
            .unwrap()
            .unwrap();
        assert_eq!(
            before.local_observation_revision,
            after.local_observation_revision
        );
        assert_eq!(
            before.other_local_observation_revision,
            after.other_local_observation_revision
        );
        assert_eq!(before.sources, after.sources);
        assert!(after.garbage_collection_revision > before.garbage_collection_revision);
        assert!(!before.same_query_inputs_except_local_revision(&after));
        let current = runtime
            .query_history_selected(&selection, &mut context)
            .unwrap();
        assert!(current.history.quota_points.is_empty());
        assert!(current.history.half_hour_buckets.is_empty());
        assert_eq!(context.quota_loads, 2);

        // A subsequent pass at the same cutoff removes nothing and is stable.
        {
            let lease = runtime.ownership().acquire_writer_lease().unwrap();
            let authority = runtime
                .ownership()
                .authorize_v2_write(&lease, &active)
                .unwrap();
            let writer = runtime.source_history().writer(&authority).unwrap();
            assert_eq!(complete_gc_pass(&writer, starts_at + Duration::days(42)), 0);
        }
        let unchanged =
            crate::history_application::history_projection_revision(&runtime, &selection)
                .unwrap()
                .unwrap();
        assert_eq!(after, unchanged);
        assert!(
            runtime
                .query_history_selected(&HistorySourceSelection::AllIncluded, &mut context)
                .unwrap()
                .history
                .quota_points
                .is_empty()
        );
        assert_eq!(context.quota_loads, 2);
    }

    #[test]
    fn sqlite_remote_incremental_publication_invalidates_request_and_projection_cache() {
        use crate::history_runtime::HistoryRuntime;
        use crate::remote_quota::{RemoteQuotaChange, RemoteQuotaDay, RemoteQuotaPoint};

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::PreviewEnabled);
        let active = activate_v2(&ownership);
        let mut remote = source(
            SOURCE_B,
            "remote",
            SourceKind::Ssh,
            RedactionProfile::PreviewEnabled,
        );
        remote.set_quota_matches_local_account(true);
        let starts_at = at(2, 10, 0);
        install_remote_bucket(&ownership, &store, &active, &remote, starts_at, 20);
        let initial_quota = quota(at(2, 9, 0), at(8, 0, 0));
        let mut next_quota = initial_quota.clone();
        next_quota.observed_at += Duration::seconds(1);
        next_quota.used_percent = 60.0;
        next_quota.remaining_percent = 40.0;
        let publish = |sequence, point: &QuotaPoint| {
            let lease = ownership.acquire_writer_lease().unwrap();
            let authority = ownership.authorize_v2_write(&lease, &active).unwrap();
            let expected = store
                .active_remote_history_ref(remote.source_id(), remote.aggregate_redaction_profile())
                .unwrap()
                .unwrap();
            store
                .writer(&authority)
                .unwrap()
                .apply_remote_history_active_page(
                    remote.source_id(),
                    remote.aggregate_redaction_profile(),
                    &expected,
                    expected.binding(),
                    &[],
                    &[],
                    starts_at, // The clock is deliberately unchanged across both publications.
                    &[RemoteQuotaChange {
                        sequence: NonZeroU64::new(sequence).unwrap(),
                        quota: RemoteQuotaDay {
                            day: point.observed_at.utc_date(),
                            points: vec![RemoteQuotaPoint::from_local(point).unwrap()],
                        },
                    }],
                )
                .unwrap();
        };
        publish(1, &initial_quota);
        let mut runtime = HistoryRuntime::new_with_project_mapping_store(
            root.join("history-v1"),
            &codex_home,
            false,
            ProjectMappingStore::new(directory.path().join("config/project-mappings.json")),
        )
        .unwrap();
        runtime.ensure_v2_active().unwrap();
        let selection = HistorySourceSelection::Remote(remote.source_id().clone());
        let projection_before =
            crate::history_application::history_projection_revision(&runtime, &selection)
                .unwrap()
                .unwrap();
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        let previous = runtime
            .query_history_selected(&HistorySourceSelection::AllIncluded, &mut context)
            .unwrap();
        assert_eq!(previous.history.quota_points, vec![initial_quota]);
        assert_eq!(context.quota_loads, 1);

        publish(2, &next_quota);
        let projection_after =
            crate::history_application::history_projection_revision(&runtime, &selection)
                .unwrap()
                .unwrap();
        assert_eq!(
            projection_before.sources[0].0,
            projection_after.sources[0].0
        );
        assert_eq!(
            projection_before.sources[0].1, projection_after.sources[0].1,
            "incremental SQL pages retain the active generation and binding"
        );
        assert_ne!(
            projection_before.sources[0].2, projection_after.sources[0].2,
            "publication revisions change even when the wall clock does not"
        );
        assert!(!projection_before.same_query_inputs_except_local_revision(&projection_after));
        let current = runtime
            .query_history_selected(&selection, &mut context)
            .unwrap();
        assert_eq!(current.history.quota_points, vec![next_quota]);
        assert_eq!(
            current.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            20
        );
        assert_eq!(context.quota_loads, 2);
    }

    #[test]
    fn sqlite_request_context_uses_committed_local_revision_across_selectors() {
        use std::sync::mpsc;
        use std::time::Duration as StdDuration;

        use crate::source_history::LocalObservationMode;
        use crate::source_identity::SourceIdentityStore;

        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex"),
            RedactionProfile::Redacted,
        );
        let identity =
            SourceIdentityStore::at_path(directory.path().join("identity").join("source.json"))
                .load_or_create()
                .unwrap();
        store.sqlite_database().write(|_| Ok(())).unwrap();
        activate_v2(&ownership);
        let starts_at = at(2, 10, 0);
        let first_quota = quota(at(2, 9, 0), at(8, 0, 0));
        let mut next_quota = first_quota.clone();
        next_quota.observed_at += Duration::minutes(1);
        next_quota.used_percent = 60.0;
        next_quota.remaining_percent = 40.0;
        let observation = |point, total| HistoryObservation {
            observed_at: starts_at + Duration::minutes(15),
            quota_points: vec![point],
            half_hour_buckets: vec![bucket(starts_at, total, "local")],
            ..HistoryObservation::default()
        };
        {
            let lease = ownership.acquire_writer_lease().unwrap();
            let active = initialized_manifest(&ownership).unwrap();
            let authority = ownership.authorize_v2_write(&lease, &active).unwrap();
            assert_eq!(
                store
                    .writer(&authority)
                    .unwrap()
                    .record_local_observation(
                        &identity,
                        "local",
                        RedactionProfile::Redacted,
                        &observation(first_quota.clone(), 10),
                        LocalObservationMode::Incremental,
                    )
                    .unwrap()
                    .revision,
                1
            );
        }
        let (reserved_tx, reserved_rx) = mpsc::channel();
        let (publish_tx, publish_rx) = mpsc::channel();
        let writer_store = store.clone();
        let writer_ownership = ownership.clone();
        let writer_identity = identity.clone();
        let next_observation = observation(next_quota.clone(), 20);
        let writer = std::thread::spawn(move || {
            let lease = writer_ownership.acquire_writer_lease().unwrap();
            let active = initialized_manifest(&writer_ownership).unwrap();
            let authority = writer_ownership
                .authorize_v2_write(&lease, &active)
                .unwrap();
            SourceHistoryStore::inspect_next_local_observation_reservation(move || {
                reserved_tx.send(()).unwrap();
                publish_rx.recv_timeout(StdDuration::from_secs(10)).unwrap();
            });
            writer_store
                .writer(&authority)
                .unwrap()
                .record_local_observation(
                    &writer_identity,
                    "local",
                    RedactionProfile::Redacted,
                    &next_observation,
                    LocalObservationMode::Incremental,
                )
                .unwrap()
                .revision
        });
        reserved_rx
            .recv_timeout(StdDuration::from_secs(10))
            .unwrap();
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        store
            .read_snapshot(|reader| {
                // Pin a snapshot after reservation 2 but before its data commit.
                // The writer then commits successfully while this snapshot retains
                // quota/data 1 and the independent high-water mark 2.
                assert_eq!(reader.list_source_metadata()?.len(), 1);
                publish_tx.send(()).unwrap();
                assert_eq!(writer.join().unwrap(), 2);
                assert_eq!(
                    store.sqlite_local_reserved_revision(
                        reader.connection,
                        &identity,
                        RedactionProfile::Redacted,
                    )?,
                    2
                );
                let previous = query_with_context_attempt(
                    &ownership,
                    reader,
                    &LoadedProjectMappingProjection::default,
                    Some(&identity),
                    Some(identity.node_id()),
                    &HistorySourceSelection::AllIncluded,
                    &mut context,
                )?
                .expect("stable ownership and mapping")
                .into_snapshot()?;
                assert_eq!(previous.history.quota_points, vec![first_quota]);
                assert_eq!(
                    previous.history.half_hour_buckets[0]
                        .token_usage
                        .total_tokens,
                    10
                );
                assert_eq!(context.quota_loads, 1);
                Ok(())
            })
            .unwrap();
        let current = query_with_context(
            &ownership,
            &store,
            LoadedProjectMappingProjection::default,
            Some(&identity),
            Some(identity.node_id()),
            &HistorySourceSelection::Local(identity.node_id().clone()),
            &mut context,
        )
        .unwrap()
        .into_snapshot()
        .unwrap();
        assert_eq!(current.history.quota_points, vec![next_quota]);
        assert_eq!(
            current.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            20
        );
        assert_eq!(
            context.quota_loads, 2,
            "the committed data change invalidates quota reuse"
        );
    }

    #[test]
    fn sqlite_other_privacy_commits_invalidate_local_query_and_projection_cache() {
        use crate::history_runtime::HistoryRuntime;

        let directory = tempfile::tempdir().unwrap();
        let history_root = directory.path().join("state/history-v1");
        let codex_home = directory.path().join("codex");
        fs::create_dir_all(&codex_home).unwrap();
        let starts_at = UtcTimestamp::now() - Duration::minutes(30);
        let bucket_seconds = crate::history::LOCAL_BUCKET_MINUTES * 60;
        let starts_at = UtcTimestamp::from_timestamp(
            starts_at.timestamp().div_euclid(bucket_seconds) * bucket_seconds,
            0,
        )
        .unwrap();
        let initial_quota = quota(starts_at, starts_at + Duration::days(7));
        let observation = |total, label| HistoryObservation {
            observed_at: starts_at + Duration::minutes(15),
            quota_points: vec![initial_quota.clone()],
            half_hour_buckets: vec![bucket(starts_at, total, label)],
            ..HistoryObservation::default()
        };
        let mut preview = HistoryRuntime::new(history_root.clone(), &codex_home, false).unwrap();
        preview.ensure_v2_active().unwrap();
        preview.stage(&observation(10, "preview-only"));
        assert!(preview.flush_staged().unwrap().is_some());
        assert!(preview.ensure_v2_active().unwrap().is_sqlite_backend());
        let local_id = preview.source_identity().node_id().clone();
        let profile = preview.profile_id().clone();
        assert_eq!(
            preview
                .load_unified_history_since(starts_at)
                .unwrap()
                .history
                .half_hour_buckets[0]
                .token_usage
                .total_tokens,
            10
        );

        // The two privacy namespaces share account quota and local policy.
        let mut redacted = HistoryRuntime::new(history_root.clone(), &codex_home, true).unwrap();
        assert_eq!(redacted.profile_id(), &profile);
        assert_eq!(redacted.source_identity().node_id(), &local_id);
        redacted.ensure_v2_active().unwrap();
        redacted.stage(&observation(20, "redacted-history"));
        assert!(redacted.flush_staged().unwrap().is_some());
        let active = redacted.ensure_v2_active().unwrap();
        assert!(active.is_sqlite_backend());
        assert_eq!(active.state(), HistoryOwnershipState::V2Active);
        assert_eq!(
            redacted
                .source_history()
                .load_source_metadata(&local_id)
                .unwrap()
                .aggregate_redaction_profile(),
            RedactionProfile::Redacted
        );
        // Exact and aggregate selectors expose the committed namespace both
        // immediately and after reopening, without another live observation.
        for reopen in [false, true] {
            if reopen {
                redacted = HistoryRuntime::new(history_root.clone(), &codex_home, true).unwrap();
                assert_eq!(redacted.ensure_v2_active().unwrap(), active);
            }
            for selection in [
                HistorySourceSelection::Local(local_id.clone()),
                HistorySourceSelection::AllIncluded,
            ] {
                let result = redacted
                    .load_unified_history_since_selected(&selection, starts_at)
                    .unwrap();
                assert_eq!(
                    result.source_selection_status,
                    HistorySourceSelectionStatus::Applied
                );
                assert_eq!(result.included_sources, vec![local_id.clone()]);
                assert!(result.redaction_skipped_sources.is_empty());
                assert_eq!(result.history.half_hour_buckets.len(), 1);
                assert_eq!(
                    result.history.half_hour_buckets[0].token_usage.total_tokens,
                    20
                );
            }
        }

        let selection = HistorySourceSelection::Local(local_id.clone());
        let projection_before =
            crate::history_application::history_projection_revision(&preview, &selection)
                .unwrap()
                .unwrap();
        let mut context = HistoryQueryContext::new(starts_at);
        let previous = preview
            .query_history_selected(&HistorySourceSelection::AllIncluded, &mut context)
            .unwrap();
        assert_eq!(previous.history.quota_points, vec![initial_quota.clone()]);
        assert_eq!(
            previous.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            20
        );
        assert_eq!(context.quota_loads, 1);

        // Metadata already selects Redacted. A later write changes only that
        // namespace and the profile-wide quota, while Preview's stamp stays
        // fixed. Both the request context and outer TUI cache must invalidate.
        let mut next_quota = initial_quota.clone();
        next_quota.observed_at += Duration::minutes(1);
        next_quota.used_percent = 60.0;
        next_quota.remaining_percent = 40.0;
        let mut next = observation(30, "redacted-history");
        next.observed_at += Duration::minutes(1);
        next.quota_points = vec![next_quota.clone()];
        redacted.stage(&next);
        assert!(redacted.flush_staged().unwrap().is_some());
        let projection_after =
            crate::history_application::history_projection_revision(&preview, &selection)
                .unwrap()
                .unwrap();
        assert_eq!(
            projection_before.local_observation_revision,
            projection_after.local_observation_revision
        );
        assert_ne!(
            projection_before.other_local_observation_revision,
            projection_after.other_local_observation_revision
        );
        assert_eq!(projection_before.sources, projection_after.sources);
        assert!(!projection_before.same_query_inputs_except_local_revision(&projection_after));
        let current = preview
            .query_history_selected(&selection, &mut context)
            .unwrap();
        assert_eq!(current.history.quota_points, vec![next_quota]);
        assert_eq!(
            current.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            30
        );
        assert_eq!(context.quota_loads, 2);
    }

    #[test]
    fn request_context_quota_failure_keeps_original_error_and_usage_failure_is_separate() {
        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex"),
            RedactionProfile::Redacted,
        );
        let local = source(
            SOURCE_A,
            "local",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        store.save_source_metadata(&local).unwrap();
        store
            .record_account_points(&[quota(at(2, 9, 0), at(8, 0, 0))])
            .unwrap();
        store
            .record_source_bucket_changes(
                local.source_id(),
                RedactionProfile::Redacted,
                &[
                    SourceBucketRecord::upsert(1, bucket(at(2, 9, 0), 10, observed('a').as_str()))
                        .unwrap(),
                ],
            )
            .unwrap();
        activate_v2(&ownership);
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        context.budget = SourceHistoryReadBudget::with_limits(0, 100, 100);
        let failed = query_with_context(
            &ownership,
            &store,
            LoadedProjectMappingProjection::default,
            None,
            Some(local.source_id()),
            &HistorySourceSelection::AllIncluded,
            &mut context,
        )
        .unwrap();
        assert!(SourceHistoryReadBudget::is_exhaustion(
            failed.account_quota.as_ref().unwrap_err()
        ));
        assert!(SourceHistoryReadBudget::is_exhaustion(
            failed.usage.as_ref().unwrap_err()
        ));
        assert!(SourceHistoryReadBudget::is_exhaustion(
            &failed.into_snapshot().unwrap_err()
        ));
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        context.budget = SourceHistoryReadBudget::with_limits(u64::MAX, 100, 0);
        let failed = query_with_context(
            &ownership,
            &store,
            LoadedProjectMappingProjection::default,
            None,
            Some(local.source_id()),
            &HistorySourceSelection::AllIncluded,
            &mut context,
        )
        .unwrap();
        assert!(failed.account_quota.is_ok());
        assert!(SourceHistoryReadBudget::is_exhaustion(
            failed.usage.as_ref().unwrap_err()
        ));
    }

    #[test]
    fn request_context_mapping_changes_retry_with_one_shared_budget() {
        use std::cell::Cell;
        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex"),
            RedactionProfile::Redacted,
        );
        let local = source(
            SOURCE_A,
            "local",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        store.save_source_metadata(&local).unwrap();
        activate_v2(&ownership);
        let calls = Cell::new(0);
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        // One source read is available for the whole request. The first attempt
        // becomes stale, so its retry must exhaust, rather than reset, that budget.
        context.budget = SourceHistoryReadBudget::with_limits(u64::MAX, 100, 1);
        let result = query_with_context(
            &ownership,
            &store,
            || {
                let call = calls.get();
                calls.set(call + 1);
                LoadedProjectMappingProjection {
                    unavailable: call > 0,
                    ..LoadedProjectMappingProjection::default()
                }
            },
            None,
            Some(local.source_id()),
            &HistorySourceSelection::AllIncluded,
            &mut context,
        )
        .unwrap();
        assert_eq!(context.quota_loads, 2);
        assert!(SourceHistoryReadBudget::is_exhaustion(
            result.usage.as_ref().unwrap_err()
        ));
        assert_eq!(calls.get(), 4, "only the changed attempt is retried");
    }

    #[test]
    fn request_context_repeated_input_changes_stop_after_four_attempts() {
        use std::cell::Cell;
        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex"),
            RedactionProfile::Redacted,
        );
        activate_v2(&ownership);
        let calls = Cell::new(0);
        let mut context = HistoryQueryContext::new(at(2, 0, 0));
        let error = query_with_context(
            &ownership,
            &store,
            || {
                let call = calls.get();
                calls.set(call + 1);
                LoadedProjectMappingProjection {
                    unavailable: call % 2 == 1,
                    ..LoadedProjectMappingProjection::default()
                }
            },
            None,
            None,
            &HistorySourceSelection::AllIncluded,
            &mut context,
        )
        .err()
        .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(context.quota_loads, MAX_STABLE_QUERY_ATTEMPTS);
        assert_eq!(calls.get(), 2 * MAX_STABLE_QUERY_ATTEMPTS);
    }

    fn observed(hex: char) -> ObservedProjectKey {
        format!("opk-hmac-sha256-v1-{}", hex.to_string().repeat(64))
            .parse()
            .unwrap()
    }

    fn mapping_observation(
        source: &str,
        key: ObservedProjectKey,
        label: &str,
    ) -> ProjectObservation {
        ProjectObservation::new(SourceObservedProject::new(source.parse().unwrap(), key))
            .with_display_label(Some(label.parse().unwrap()))
    }

    #[test]
    fn user_source_selector_resolves_keywords_and_exact_remote_node() {
        let local: NodeId = SOURCE_A.parse().unwrap();
        let remote: NodeId = SOURCE_B.parse().unwrap();

        assert_eq!(
            "all"
                .parse::<HistorySourceSelector>()
                .unwrap()
                .resolve(&local),
            HistorySourceSelection::AllIncluded
        );
        assert_eq!(
            "local"
                .parse::<HistorySourceSelector>()
                .unwrap()
                .resolve(&local),
            HistorySourceSelection::Local(local.clone())
        );
        let parsed = SOURCE_B.parse::<HistorySourceSelector>().unwrap();
        assert_eq!(parsed.to_string(), SOURCE_B);
        assert_eq!(
            parsed.resolve(&local),
            HistorySourceSelection::Remote(remote)
        );
        assert!("server.example".parse::<HistorySourceSelector>().is_err());
    }

    fn at(day: u32, hour: u32, minute: u32) -> UtcTimestamp {
        UtcTimestamp::from_utc(2026, 8, day, hour, minute, 0).unwrap()
    }

    fn source(
        id: &str,
        label: &str,
        kind: SourceKind,
        redaction: RedactionProfile,
    ) -> SourceMetadata {
        SourceMetadata::new_with_redaction_profile(id.parse().unwrap(), kind, label, redaction)
            .unwrap()
    }

    fn bucket(starts_at: UtcTimestamp, total: u64, project: &str) -> LocalHalfHourBucket {
        let token_usage = TokenUsage {
            input_tokens: total,
            total_tokens: total,
            ..TokenUsage::default()
        };
        LocalHalfHourBucket {
            starts_at,
            ends_at: starts_at + Duration::minutes(15),
            sampled_at: starts_at + Duration::minutes(15),
            token_usage,
            estimated_cost_units: u128::from(total),
            api_long_context_extra_cost_units: Some(u128::from(total / 2)),
            long_context_usage_unknown: false,
            estimator_revision: HISTORY_ESTIMATOR_REVISION,
            project_breakdown_revision: HISTORY_PROJECT_BREAKDOWN_REVISION,
            api_pricing_catalog_revision: API_PRICING_CATALOG_REVISION,
            call_count: 1,
            groups: vec![LocalUsageGroup {
                model: Some("gpt-test".to_string()),
                token_usage,
                estimated_cost_units: u128::from(total),
                api_long_context_extra_cost_units: Some(u128::from(total / 2)),
                call_count: 1,
                ..LocalUsageGroup::default()
            }],
            project_groups: vec![LocalProjectUsageGroup {
                thread_id: "thread".to_string(),
                turn_id: Some("turn".to_string()),
                session_thread_id: Some("thread".to_string()),
                session_turn_id: Some("turn".to_string()),
                project_id: Some(project.to_string()),
                project_label: Some(project.to_string()),
                token_usage,
                estimated_cost_units: u128::from(total),
                api_long_context_extra_cost_units: Some(u128::from(total / 2)),
                api_equivalent_cost: api_amount(total, 1),
                call_count: 1,
                ..LocalProjectUsageGroup::default()
            }],
            partial_reasons: Vec::new(),
        }
    }

    fn bucket_with_calls(
        starts_at: UtcTimestamp,
        total: u64,
        project: &str,
        call_count: u64,
    ) -> LocalHalfHourBucket {
        let mut value = bucket(starts_at, total, project);
        value.call_count = call_count;
        value.groups[0].call_count = call_count;
        value.project_groups[0].call_count = call_count;
        value.project_groups[0].api_equivalent_cost = api_amount(total, call_count);
        value
    }

    #[cfg_attr(windows, allow(dead_code))]
    fn incomplete_mixed_bucket(
        starts_at: UtcTimestamp,
        target_project: &str,
        unrelated_project: &str,
    ) -> LocalHalfHourBucket {
        let mut mixed = bucket_with_calls(starts_at, 120, target_project, 5);
        let target = &mut mixed.project_groups[0];
        target.token_usage = TokenUsage {
            input_tokens: 25,
            total_tokens: 25,
            ..TokenUsage::default()
        };
        target.estimated_cost_units = 25;
        target.api_long_context_extra_cost_units = Some(12);
        target.api_equivalent_cost = api_amount(25, 2);
        target.call_count = 2;

        let mut unrelated = bucket(starts_at, 90, unrelated_project)
            .project_groups
            .remove(0);
        unrelated.thread_id = "other-thread".to_owned();
        unrelated.turn_id = Some("other-turn".to_owned());
        unrelated.session_thread_id = Some("other-thread".to_owned());
        unrelated.session_turn_id = Some("other-turn".to_owned());
        mixed.project_groups.push(unrelated);

        let mut unbound = bucket(starts_at, 2, unrelated_project)
            .project_groups
            .remove(0);
        unbound.thread_id.clear();
        unbound.turn_id = None;
        unbound.session_thread_id = None;
        unbound.session_turn_id = None;
        mixed.project_groups.push(unbound);
        mixed
    }

    fn api_amount(total: u64, call_count: u64) -> ApiCostAmount {
        ApiCostAmount {
            minimum_pico_usd: PicoUsd::new(u128::from(total)),
            maximum_pico_usd: PicoUsd::new(u128::from(total)),
            observed_samples: call_count,
            priced_samples: call_count,
            observed_tokens: total,
            priced_tokens: total,
        }
    }

    fn session_metrics(total: u64, call_count: u64) -> SessionUsageMetrics {
        SessionUsageMetrics {
            token_usage: TokenUsage {
                input_tokens: total,
                total_tokens: total,
                ..TokenUsage::default()
            },
            estimated_cost_units: u128::from(total),
            api_long_context_extra_cost_units: Some(u128::from(total / 2)),
            api_equivalent_cost: api_amount(total, call_count),
            call_count,
            metric_revision: HISTORY_METRIC_REVISION,
            estimator_revision: HISTORY_ESTIMATOR_REVISION,
            project_breakdown_revision: HISTORY_PROJECT_BREAKDOWN_REVISION,
            api_pricing_catalog_revision: API_PRICING_CATALOG_REVISION,
            ..SessionUsageMetrics::default()
        }
    }

    fn session_digest(
        source_id: &NodeId,
        range_start: UtcTimestamp,
        fingerprint: char,
        total: u64,
        event_count: u64,
        project: ObservedProjectKey,
    ) -> SourceSessionDigest {
        let range_end = range_start + Duration::days(1);
        SourceSessionDigest::new(
            SessionReplicaKey::new(source_id.clone(), ThreadId::from_str("thread").unwrap()),
            range_start,
            range_end,
            range_end,
            SessionDigestFingerprint::from_str(&format!(
                "session-digest-sha256-v1-{}",
                fingerprint.to_string().repeat(64)
            ))
            .unwrap(),
            SessionDigestFingerprint::from_str(&format!(
                "session-digest-sha256-v1-{}",
                fingerprint.to_string().repeat(64)
            ))
            .unwrap(),
            event_count,
            true,
            true,
            vec![project],
            session_metrics(total, event_count),
        )
        .unwrap()
    }

    fn usage_fact(
        source_id: &NodeId,
        event_id: &str,
        occurred_at: UtcTimestamp,
        total: u64,
        project: ObservedProjectKey,
    ) -> UsageEventFactRecord {
        let replica =
            SessionReplicaKey::new(source_id.clone(), ThreadId::from_str("thread").unwrap());
        UsageEventFactRecord::upsert(
            1,
            UsageEventFact::new(
                replica,
                UsageEventId::from_str(event_id).unwrap(),
                occurred_at,
                project,
                Some("turn".to_string()),
                None,
                Some(ThreadId::from_str("thread").unwrap()),
                ThreadId::from_str("thread").unwrap(),
                Some("turn".to_string()),
                Some("gpt-test".to_string()),
                None,
                session_metrics(total, 1).token_usage,
                true,
                true,
                session_metrics(total, 1),
            )
            .unwrap(),
        )
        .unwrap()
    }

    fn install_local_replica(
        store: &SourceHistoryStore,
        metadata: &SourceMetadata,
        bucket: LocalHalfHourBucket,
        digest: SourceSessionDigest,
        facts: Vec<UsageEventFactRecord>,
    ) {
        install_local_replica_history(store, metadata, vec![bucket], vec![digest], facts);
    }

    fn install_local_replica_history(
        store: &SourceHistoryStore,
        metadata: &SourceMetadata,
        buckets: Vec<LocalHalfHourBucket>,
        mut digests: Vec<SourceSessionDigest>,
        facts: Vec<UsageEventFactRecord>,
    ) {
        store.save_source_metadata(metadata).unwrap();
        let bucket_records = buckets
            .into_iter()
            .map(|bucket| SourceBucketRecord::upsert(1, bucket).unwrap())
            .collect::<Vec<_>>();
        store
            .record_source_bucket_changes(
                metadata.source_id(),
                metadata.aggregate_redaction_profile(),
                &bucket_records,
            )
            .unwrap();
        bind_replica_digests_to_facts(&mut digests, &facts);
        let validated_digests = digests
            .iter()
            .map(crate::source_history::FactDigestBinding::from_digest)
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        let digest_records = digests
            .into_iter()
            .map(|digest| SourceSessionDigestRecord::upsert(1, digest).unwrap())
            .collect::<Vec<_>>();
        store
            .record_source_session_digest_changes(
                metadata.source_id(),
                metadata.aggregate_redaction_profile(),
                &digest_records,
            )
            .unwrap();
        if facts.is_empty() {
            return;
        }
        let batch = CompleteFactBatch {
            batch_id: FactBatchId::generate().unwrap(),
            kind: FactBatchKind::Snapshot,
            replica: SessionReplicaKey::new(
                metadata.source_id().clone(),
                ThreadId::from_str("thread").unwrap(),
            ),
            expected_active_version: None,
            remote_binding: None,
            validated_digests,
            activate_cursor: FactCursor::new(1, facts.len() as u64).unwrap(),
            completed_at: at(31, 23, 59),
            changes: facts,
        };
        store
            .stage_complete_fact_batch(
                metadata.source_id(),
                metadata.aggregate_redaction_profile(),
                &batch,
            )
            .unwrap();
        store
            .activate_staged_fact_batch(
                metadata.source_id(),
                metadata.aggregate_redaction_profile(),
                &batch.batch_id,
            )
            .unwrap();
    }

    fn bind_replica_digests_to_facts(
        digests: &mut [SourceSessionDigest],
        facts: &[UsageEventFactRecord],
    ) {
        if !facts.is_empty() {
            for digest in digests {
                let range_facts = facts
                    .iter()
                    .filter_map(|record| match record.change() {
                        crate::source_history::UsageEventFactChange::Upsert(fact)
                            if fact.occurred_at() >= digest.range_start()
                                && fact.occurred_at() < digest.range_end() =>
                        {
                            Some(fact.as_ref())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let (fingerprint, project_fingerprint) =
                    crate::session_evidence::canonical_fact_fingerprints_for_test(
                        digest.replica(),
                        digest.range_start(),
                        digest.range_end(),
                        &range_facts,
                    )
                    .unwrap();
                *digest = SourceSessionDigest::new(
                    digest.replica().clone(),
                    digest.range_start(),
                    digest.range_end(),
                    digest.covered_through(),
                    fingerprint,
                    project_fingerprint,
                    digest.event_count(),
                    digest.exact_event_identity(),
                    digest.coverage_complete(),
                    digest.observed_project_keys().to_vec(),
                    digest.metrics().clone(),
                )
                .unwrap();
            }
        }
    }

    fn install_remote_replica_history(
        ownership: &HistoryOwnershipStore,
        store: &SourceHistoryStore,
        metadata: &SourceMetadata,
        buckets: Vec<LocalHalfHourBucket>,
        mut digests: Vec<SourceSessionDigest>,
        facts: Vec<UsageEventFactRecord>,
    ) {
        bind_replica_digests_to_facts(&mut digests, &facts);
        digests.sort_by_key(SourceSessionDigest::range_start);
        let lease = ownership.acquire_writer_lease().unwrap();
        let manifest = initialized_manifest(ownership).unwrap();
        let authority = ownership.authorize_v2_write(&lease, &manifest).unwrap();
        let writer = store.writer(&authority).unwrap();
        writer.save_source_metadata(metadata).unwrap();
        let generation: SourceHistoryRemoteGenerationId =
            "ingest-gen-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .parse()
                .unwrap();
        let binding = SourceHistoryRemoteBinding::new(
            SourceGeneration {
                node_id: metadata.source_id().clone(),
                generation: NonZeroU64::new(1).unwrap(),
            },
            crate::remote_agent::current_revisions(),
        )
        .unwrap();
        writer
            .ensure_remote_history_generation(
                metadata.source_id(),
                RedactionProfile::Redacted,
                &generation,
                &binding,
            )
            .unwrap();
        let validated_digests = digests
            .iter()
            .map(crate::source_history::FactDigestBinding::from_digest)
            .collect::<io::Result<Vec<_>>>()
            .unwrap();
        let buckets = buckets
            .into_iter()
            .map(|bucket| SourceBucketRecord::upsert(1, bucket).unwrap())
            .collect::<Vec<_>>();
        let digests = digests
            .into_iter()
            .map(|digest| SourceSessionDigestRecord::upsert(1, digest).unwrap())
            .collect::<Vec<_>>();
        writer
            .apply_remote_history_generation_page(
                metadata.source_id(),
                RedactionProfile::Redacted,
                &generation,
                &binding,
                &buckets,
                &digests,
                &[],
            )
            .unwrap();
        writer
            .activate_remote_history_generation(
                metadata.source_id(),
                RedactionProfile::Redacted,
                None,
                &generation,
                &binding,
                at(4, 0, 0),
            )
            .unwrap();
        if !facts.is_empty() {
            let batch = CompleteFactBatch {
                batch_id: FactBatchId::generate().unwrap(),
                kind: FactBatchKind::Snapshot,
                replica: SessionReplicaKey::new(
                    metadata.source_id().clone(),
                    "thread".parse().unwrap(),
                ),
                expected_active_version: None,
                remote_binding: Some(binding),
                validated_digests,
                activate_cursor: FactCursor::new(1, facts.len() as u64).unwrap(),
                completed_at: at(4, 0, 0),
                changes: facts,
            };
            writer
                .stage_and_activate_complete_fact_batch(
                    metadata.source_id(),
                    RedactionProfile::Redacted,
                    &batch,
                )
                .unwrap();
        }
    }

    fn weekly(observed_at: UtcTimestamp, resets_at: UtcTimestamp, total: u64) -> WeeklyLocalPoint {
        WeeklyLocalPoint {
            observed_at,
            resets_at,
            token_usage: TokenUsage {
                input_tokens: total,
                total_tokens: total,
                ..TokenUsage::default()
            },
            estimated_cost_units: u128::from(total),
            api_long_context_extra_cost_units: Some(u128::from(total / 2)),
            long_context_usage_unknown: false,
            estimator_revision: HISTORY_ESTIMATOR_REVISION,
            call_count: 1,
            partial_reasons: Vec::new(),
        }
    }

    fn quota(observed_at: UtcTimestamp, resets_at: UtcTimestamp) -> QuotaPoint {
        QuotaPoint {
            observed_at,
            limit_id: "codex".to_string(),
            duration_mins: WEEKLY_WINDOW_MINUTES,
            resets_at,
            used_percent: 25.0,
            remaining_percent: 75.0,
            provenance: Provenance::ServerSnapshot,
        }
    }

    fn prepare_state_root(root: &Path) {
        fs::create_dir_all(root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn stores(
        root: &Path,
        codex_home: &Path,
        redaction: RedactionProfile,
    ) -> (HistoryOwnershipStore, SourceHistoryStore) {
        let (ownership, _) = uninitialized_stores(root, codex_home, redaction);
        let (_, source_history) =
            crate::sqlite_history_initialization::initialize_for_test(&ownership).unwrap();
        (ownership, source_history)
    }

    fn uninitialized_stores(
        root: &Path,
        codex_home: &Path,
        redaction: RedactionProfile,
    ) -> (HistoryOwnershipStore, SourceHistoryStore) {
        prepare_state_root(root);
        fs::create_dir_all(codex_home).unwrap();
        let redact = redaction == RedactionProfile::Redacted;
        let staging = ObservationBuffer::new(None, codex_home, redact);
        let profile_text = if redact {
            staging.namespace().strip_suffix("-redacted").unwrap()
        } else {
            staging.namespace()
        };
        let profile = profile_text
            .parse::<crate::source_history::HistoryProfileId>()
            .unwrap();
        let ownership = HistoryOwnershipStore::new(root.to_path_buf(), profile.clone(), redaction);
        let source_history = SourceHistoryStore::new(root.to_path_buf(), profile);
        (ownership, source_history)
    }

    fn corrupt_bucket_namespace(
        store: &SourceHistoryStore,
        source_id: &NodeId,
        redaction: RedactionProfile,
    ) {
        let database = store.sqlite_database();
        let namespace = database
            .namespace(&store.source_buckets_directory(source_id, redaction))
            .unwrap();
        database.write(|connection| {
            connection.execute(
                "INSERT INTO history_records(namespace,record_key,sort_time,payload) VALUES (?1,'corrupt',?2,?3)",
                rusqlite::params![namespace, at(2, 10, 0).timestamp_millis(), b"not-json".as_slice()],
            ).map_err(crate::source_history::database::sql_error)?;
            Ok(())
        }).unwrap();
    }

    fn activate_v2(ownership: &HistoryOwnershipStore) -> HistoryOwnershipManifest {
        crate::sqlite_history_initialization::initialize_for_test(ownership)
            .unwrap()
            .0
    }

    fn install_remote_bucket(
        ownership: &HistoryOwnershipStore,
        store: &SourceHistoryStore,
        active: &HistoryOwnershipManifest,
        metadata: &SourceMetadata,
        starts_at: UtcTimestamp,
        total: u64,
    ) {
        install_remote_bucket_with_catalog(
            ownership,
            store,
            active,
            metadata,
            starts_at,
            total,
            crate::model_catalog::model_catalog_fingerprint()
                .parse()
                .unwrap(),
        );
    }

    fn install_remote_bucket_with_catalog(
        ownership: &HistoryOwnershipStore,
        store: &SourceHistoryStore,
        active: &HistoryOwnershipManifest,
        metadata: &SourceMetadata,
        starts_at: UtcTimestamp,
        total: u64,
        model_catalog_fingerprint: crate::remote_protocol::ModelCatalogFingerprint,
    ) {
        let lease = ownership.acquire_writer_lease().unwrap();
        let authority = ownership.authorize_v2_write(&lease, active).unwrap();
        let writer = store.writer(&authority).unwrap();
        writer.save_source_metadata(metadata).unwrap();
        let generation: SourceHistoryRemoteGenerationId =
            "ingest-gen-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .parse()
                .unwrap();
        let one = NonZeroU32::new(1).unwrap();
        let binding = SourceHistoryRemoteBinding::new(
            SourceGeneration {
                node_id: metadata.source_id().clone(),
                generation: NonZeroU64::new(1).unwrap(),
            },
            ProtocolRevisions {
                history_format: one,
                metric: one,
                estimator: one,
                project_breakdown: one,
                api_pricing_catalog: one,
                model_catalog_fingerprint,
            },
        )
        .unwrap();
        let mut physical_bucket = bucket(starts_at, total, metadata.display_label());
        physical_bucket.project_groups[0].thread_id =
            format!("thread-{}", metadata.source_id().as_str());
        physical_bucket.project_groups[0].session_thread_id =
            Some(physical_bucket.project_groups[0].thread_id.clone());
        writer
            .ensure_remote_history_generation(
                metadata.source_id(),
                metadata.aggregate_redaction_profile(),
                &generation,
                &binding,
            )
            .unwrap();
        writer
            .apply_remote_history_generation_page(
                metadata.source_id(),
                metadata.aggregate_redaction_profile(),
                &generation,
                &binding,
                &[SourceBucketRecord::upsert(1, physical_bucket).unwrap()],
                &[],
                &[],
            )
            .unwrap();
        writer
            .activate_remote_history_generation(
                metadata.source_id(),
                metadata.aggregate_redaction_profile(),
                None,
                &generation,
                &binding,
                starts_at + Duration::minutes(20),
            )
            .unwrap();
    }

    #[test]
    fn additive_bucket_projection_scopes_project_session_and_model_data() {
        let starts_at = at(2, 10, 0);
        let mut open = bucket(starts_at, 20, "same-project");
        open.sampled_at = starts_at + Duration::minutes(7);
        open.api_long_context_extra_cost_units = None;
        let slices = vec![
            SourceSlice {
                metadata: source(
                    SOURCE_A,
                    "alpha",
                    SourceKind::Local,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![bucket(starts_at, 10, "same-project")],
                weekly_local_points: Vec::new(),
            },
            SourceSlice {
                metadata: source(
                    SOURCE_B,
                    "beta",
                    SourceKind::Ssh,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![open],
                weekly_local_points: Vec::new(),
            },
        ];

        let result =
            aggregate_source_buckets(&slices, &ProjectMappingProjection::default()).buckets;
        assert_eq!(result.len(), 1);
        let aggregate = &result[0];
        assert_eq!(aggregate.token_usage.total_tokens, 30);
        assert_eq!(aggregate.groups.len(), 1);
        assert_eq!(aggregate.groups[0].token_usage.total_tokens, 30);
        assert_eq!(aggregate.sampled_at, starts_at + Duration::minutes(7));
        assert_eq!(aggregate.api_long_context_extra_cost_units, None);
        assert_eq!(aggregate.project_groups.len(), 2);
        assert_eq!(
            aggregate.project_groups[0].project_id.as_deref(),
            Some(format!("same-project@{SOURCE_A}").as_str())
        );
        assert_eq!(
            aggregate.project_groups[1].project_id.as_deref(),
            Some(format!("same-project@{SOURCE_B}").as_str())
        );
        assert_ne!(
            aggregate.project_groups[0].thread_id,
            aggregate.project_groups[1].thread_id
        );
        assert_eq!(
            aggregate.project_groups[0].project_label.as_deref(),
            Some("same-project @ alpha")
        );
    }

    #[test]
    fn explicit_logical_mapping_merges_summary_projects_without_rewriting_history() {
        let directory = tempfile::tempdir().unwrap();
        let mapping_store =
            ProjectMappingStore::new(directory.path().join("config/project-mappings.json"));
        let key_a = observed('a');
        let key_b = observed('b');
        let discovered = mapping_store
            .resolve_or_create_batch(
                0,
                vec![
                    mapping_observation(SOURCE_A, key_a.clone(), "alpha remote"),
                    mapping_observation(SOURCE_B, key_b.clone(), "beta remote"),
                ],
            )
            .unwrap();
        let instance_ids = discovered.instance_ids().to_vec();
        let source_buckets = vec![
            SourceSlice {
                metadata: source(
                    SOURCE_A,
                    "host-a",
                    SourceKind::Local,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![bucket(at(2, 10, 0), 10, key_a.as_str())],
                weekly_local_points: Vec::new(),
            },
            SourceSlice {
                metadata: source(
                    SOURCE_B,
                    "host-b",
                    SourceKind::Ssh,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![bucket(at(2, 10, 0), 20, key_b.as_str())],
                weekly_local_points: Vec::new(),
            },
        ];

        let before = aggregate_source_buckets(&source_buckets, &discovered.mappings().projection());
        assert_eq!(before.buckets[0].token_usage.total_tokens, 30);
        assert_ne!(
            before.buckets[0].project_groups[0].project_id,
            before.buckets[0].project_groups[1].project_id
        );
        assert!(!before.unmapped_projects);

        let merged = mapping_store
            .merge_instances(
                discovered.mappings().revision(),
                None,
                Some("unified project".parse().unwrap()),
                &instance_ids,
            )
            .unwrap();
        // The exact same immutable source buckets project differently after a
        // mapping-only CAS; no history record is rewritten.
        let after = aggregate_source_buckets(&source_buckets, &merged.mappings().projection());
        assert_eq!(after.buckets[0].token_usage.total_tokens, 30);
        assert_eq!(after.buckets[0].project_groups.len(), 2);
        assert_eq!(
            after.buckets[0].project_groups[0].project_id,
            after.buckets[0].project_groups[1].project_id
        );
        assert!(
            after.buckets[0]
                .project_groups
                .iter()
                .all(|group| group.project_label.as_deref() == Some("unified project"))
        );
        let summary_samples = after.buckets[0]
            .project_groups
            .iter()
            .map(|group| SummarySample {
                timestamp: after.buckets[0].starts_at,
                thread_id: group.thread_id.clone(),
                parent_thread_id: group.parent_thread_id.clone(),
                turn_id: group.turn_id.clone(),
                session_thread_id: group.session_thread_id.clone(),
                session_turn_id: group.session_turn_id.clone(),
                message_preview: group.message_preview.clone(),
                turn_started_at: group.turn_started_at,
                project_key: group.project_id.clone(),
                project_label: group.project_label.clone(),
                cwd: None,
                title: group.title.clone(),
                source: group.source.clone(),
                token_usage: group.token_usage,
                estimated_cost_units: group.estimated_cost_units,
                api_long_context_extra_cost_units: group
                    .api_long_context_extra_cost_units
                    .unwrap_or_default(),
                api_equivalent_cost: group.api_equivalent_cost,
                call_count: group.call_count,
            })
            .collect::<Vec<_>>();
        let summary = summarize_samples(
            &summary_samples,
            SummaryWindow::new(at(2, 9, 0), at(2, 11, 0)).unwrap(),
            Offset::UTC,
        );
        assert_eq!(summary.projects.len(), 1);
        assert_eq!(summary.projects[0].totals.token_usage.total_tokens, 30);
    }

    #[test]
    fn logical_mapping_resolves_replica_project_attribution_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let mapping_store =
            ProjectMappingStore::new(directory.path().join("config/project-mappings.json"));
        let source_a: NodeId = SOURCE_A.parse().unwrap();
        let source_b: NodeId = SOURCE_B.parse().unwrap();
        let project_a = observed('a');
        let project_b = observed('b');
        let digest_a = session_digest(&source_a, at(2, 0, 0), 'a', 10, 1, project_a.clone());
        let digest_b = session_digest(&source_b, at(2, 0, 0), 'a', 10, 1, project_b.clone());
        let evidence = vec![
            SourceReplicaEvidence {
                source_id: source_a,
                redaction_profile: RedactionProfile::Redacted,
                digests: vec![digest_a.clone()],
                active_remote_ref: None,
                active_facts: BTreeMap::new(),
                model_catalog_compatible: true,
            },
            SourceReplicaEvidence {
                source_id: source_b,
                redaction_profile: RedactionProfile::Redacted,
                digests: vec![digest_b.clone()],
                active_remote_ref: None,
                active_facts: BTreeMap::new(),
                model_catalog_compatible: true,
            },
        ];
        let participants = vec![
            ReplicaParticipant {
                source_index: 0,
                digest: digest_a,
                exact_fact_coverage: false,
            },
            ReplicaParticipant {
                source_index: 1,
                digest: digest_b,
                exact_fact_coverage: false,
            },
        ];
        assert!(digest_project_attribution_conflicts(
            &participants,
            &evidence,
            &ProjectMappingProjection::default(),
        ));

        let discovered = mapping_store
            .resolve_or_create_batch(
                0,
                vec![
                    mapping_observation(SOURCE_A, project_a, "alpha"),
                    mapping_observation(SOURCE_B, project_b, "beta"),
                ],
            )
            .unwrap();
        assert!(digest_project_attribution_conflicts(
            &participants,
            &evidence,
            &discovered.mappings().projection(),
        ));
        let merged = mapping_store
            .merge_instances(
                discovered.mappings().revision(),
                None,
                Some("logical".parse().unwrap()),
                discovered.instance_ids(),
            )
            .unwrap();
        assert!(!digest_project_attribution_conflicts(
            &participants,
            &evidence,
            &merged.mappings().projection(),
        ));
    }

    #[test]
    fn unmapped_observations_never_merge_and_are_reported_partial() {
        let starts_at = at(2, 10, 0);
        let sources = vec![
            SourceSlice {
                metadata: source(
                    SOURCE_A,
                    "host-a",
                    SourceKind::Local,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![bucket(starts_at, 10, observed('c').as_str())],
                weekly_local_points: Vec::new(),
            },
            SourceSlice {
                metadata: source(
                    SOURCE_B,
                    "host-b",
                    SourceKind::Ssh,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![bucket(starts_at, 20, observed('c').as_str())],
                weekly_local_points: Vec::new(),
            },
        ];
        let projection = aggregate_source_buckets(&sources, &ProjectMappingProjection::default());
        assert!(projection.project_observations);
        assert!(projection.unmapped_projects);
        assert_ne!(
            projection.buckets[0].project_groups[0].project_id,
            projection.buckets[0].project_groups[1].project_id
        );
        assert_eq!(projection.buckets[0].token_usage.total_tokens, 30);
    }

    #[test]
    fn sqlite_identical_exact_replica_is_counted_once_and_source_only_stays_physical() {
        identical_exact_replica_is_counted_once_and_source_only_stays_physical_backend();
    }

    fn identical_exact_replica_is_counted_once_and_source_only_stays_physical_backend() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let starts_at = at(2, 10, 0);
        let range_start = at(2, 0, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(source_a.source_id(), range_start, 'a', 10, 1, project_a),
            Vec::new(),
        );
        install_local_replica(
            &store,
            &source_b,
            bucket(starts_at, 10, project_b.as_str()),
            session_digest(source_b.source_id(), range_start, 'a', 10, 1, project_b),
            Vec::new(),
        );
        activate_v2(&ownership);

        let all = load_unified_history_since(&ownership, &store, range_start).unwrap();
        assert_eq!(
            all.history.half_hour_buckets[0].token_usage.total_tokens,
            10
        );
        assert_eq!(all.history.half_hour_buckets[0].project_groups.len(), 1);
        assert_eq!(
            all.history.half_hour_buckets[0].project_groups[0].thread_id,
            "logical-thread:thread"
        );
        assert_eq!(
            all.history.half_hour_buckets[0].project_groups[0]
                .source
                .as_deref(),
            Some("alpha")
        );
        assert!(
            !all.history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
        let (restarted_ownership, restarted_store) =
            stores(&root, &codex_home, RedactionProfile::Redacted);
        let after_restart =
            load_unified_history_since(&restarted_ownership, &restarted_store, range_start)
                .unwrap();
        assert_eq!(
            after_restart.history.half_hour_buckets,
            all.history.half_hour_buckets
        );
        assert_eq!(after_restart.history.warnings, all.history.warnings);

        let source_b_only = load_unified_history_since_selected(
            &ownership,
            &store,
            source_b.source_id(),
            &HistorySourceSelection::Local(source_b.source_id().clone()),
            range_start,
        )
        .unwrap();
        assert_eq!(
            source_b_only.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            10
        );
        assert!(
            source_b_only.history.half_hour_buckets[0].project_groups[0]
                .thread_id
                .ends_with(SOURCE_B)
        );
    }

    #[test]
    fn replica_unique_later_day_with_complete_remote_facts_remains_visible() {
        assert_replica_unique_days_visible(true, false, true);
    }

    #[test]
    fn replica_unique_later_day_without_facts_or_complete_digests_remains_visible() {
        for partial in [false, true] {
            assert_replica_unique_days_visible(false, partial, true);
        }
    }

    #[test]
    fn replica_disjoint_days_keep_usage_and_share_one_logical_thread() {
        assert_replica_unique_days_visible(false, false, false);
    }

    #[test]
    fn replica_overlapping_day_without_evidence_still_uses_one_authority() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let local = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let remote = source(
            SOURCE_B,
            "beta",
            SourceKind::Ssh,
            RedactionProfile::Redacted,
        );
        install_local_replica_history(
            &store,
            &local,
            vec![bucket(at(2, 10, 0), 10, observed('a').as_str())],
            Vec::new(),
            Vec::new(),
        );
        install_remote_replica_history(
            &ownership,
            &store,
            &remote,
            vec![bucket(at(2, 11, 0), 20, observed('b').as_str())],
            Vec::new(),
            Vec::new(),
        );
        let result = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        assert_eq!(
            result
                .history
                .half_hour_buckets
                .iter()
                .map(|b| b.token_usage.total_tokens)
                .sum::<u64>(),
            10
        );
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
    }

    #[test]
    fn replica_opaque_later_day_without_digest_keeps_one_lower_bound() {
        assert_replica_opaque_day_visible(true, false, false);
    }

    #[test]
    fn replica_opaque_later_day_with_remote_fact_authority_keeps_other_threads() {
        assert_replica_opaque_day_visible(true, true, true);
    }

    #[test]
    fn replica_fully_attributed_other_thread_day_keeps_unique_usage() {
        assert_replica_opaque_day_visible(false, true, false);
    }

    #[test]
    fn replica_digest_only_source_with_two_opaque_days_keeps_one_lower_bound() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let local = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let remote = source(
            SOURCE_B,
            "beta",
            SourceKind::Ssh,
            RedactionProfile::Redacted,
        );
        let mut local_later = bucket(at(3, 10, 0), 20, observed('a').as_str());
        local_later.project_groups.clear();
        install_local_replica_history(
            &store,
            &local,
            vec![
                bucket(at(2, 10, 0), 10, observed('a').as_str()),
                local_later,
            ],
            vec![session_digest(
                local.source_id(),
                at(2, 0, 0),
                'a',
                10,
                1,
                observed('a'),
            )],
            Vec::new(),
        );
        let mut remote_first = bucket(at(2, 10, 0), 10, observed('b').as_str());
        let mut remote_later = bucket(at(3, 10, 0), 20, observed('b').as_str());
        remote_first.project_groups.clear();
        remote_later.project_groups.clear();
        install_remote_replica_history(
            &ownership,
            &store,
            &remote,
            vec![remote_first, remote_later],
            vec![session_digest(
                remote.source_id(),
                at(2, 0, 0),
                'a',
                10,
                1,
                observed('b'),
            )],
            Vec::new(),
        );
        let result = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        let totals = result
            .history
            .half_hour_buckets
            .iter()
            .map(|b| (b.starts_at, b.token_usage.total_tokens))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(totals.get(&at(2, 10, 0)), Some(&10));
        assert_eq!(totals.get(&at(3, 10, 0)), Some(&20));
    }

    fn assert_replica_opaque_day_visible(opaque: bool, other_thread: bool, with_facts: bool) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let local = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let remote = source(
            SOURCE_B,
            "beta",
            SourceKind::Ssh,
            RedactionProfile::Redacted,
        );
        let project_a = observed('a');
        let project_b = observed('b');
        let other_total = if other_thread { 90 } else { 0 };
        let mut local_later = bucket_with_calls(
            at(3, 10, 0),
            other_total + if opaque { 20 } else { 0 },
            project_a.as_str(),
            u64::from(other_thread) + u64::from(opaque),
        );
        local_later.project_groups.clear();
        if other_thread {
            let mut group = bucket(at(3, 10, 0), 90, project_a.as_str())
                .project_groups
                .remove(0);
            group.thread_id = "other-thread".into();
            group.session_thread_id = Some("other-thread".into());
            local_later.project_groups.push(group);
        }
        install_local_replica_history(
            &store,
            &local,
            vec![bucket(at(2, 10, 0), 10, project_a.as_str()), local_later],
            vec![session_digest(
                local.source_id(),
                at(2, 0, 0),
                'a',
                10,
                1,
                project_a.clone(),
            )],
            if with_facts {
                vec![usage_fact(
                    local.source_id(),
                    "shared-day-two",
                    at(2, 10, 1),
                    10,
                    project_a,
                )]
            } else {
                Vec::new()
            },
        );
        let mut remote_digests = vec![session_digest(
            remote.source_id(),
            at(2, 0, 0),
            'a',
            10,
            1,
            project_b.clone(),
        )];
        let remote_facts = if with_facts {
            remote_digests.push(session_digest(
                remote.source_id(),
                at(3, 0, 0),
                'b',
                20,
                1,
                project_b.clone(),
            ));
            vec![
                usage_fact(
                    remote.source_id(),
                    "shared-day-two",
                    at(2, 10, 1),
                    10,
                    project_b.clone(),
                ),
                usage_fact(
                    remote.source_id(),
                    "unique-day-three",
                    at(3, 10, 1),
                    20,
                    project_b.clone(),
                ),
            ]
        } else {
            Vec::new()
        };
        install_remote_replica_history(
            &ownership,
            &store,
            &remote,
            vec![
                bucket(at(2, 10, 0), 10, project_b.as_str()),
                bucket(at(3, 10, 0), 20, project_b.as_str()),
            ],
            remote_digests,
            remote_facts,
        );
        let result = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        let later = result
            .history
            .half_hour_buckets
            .iter()
            .find(|b| b.starts_at == at(3, 10, 0))
            .unwrap();
        assert_eq!(later.token_usage.total_tokens, other_total + 20);
        if other_thread {
            assert_eq!(
                later
                    .project_groups
                    .iter()
                    .filter(|g| g.thread_id.starts_with("other-thread"))
                    .map(|g| g.token_usage.total_tokens)
                    .sum::<u64>(),
                90
            );
        }
        if opaque {
            assert!(
                result
                    .history
                    .warnings
                    .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
            );
        }
        let physical = load_unified_history_since_selected(
            &ownership,
            &store,
            local.source_id(),
            &HistorySourceSelection::Remote(remote.source_id().clone()),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            physical
                .history
                .half_hour_buckets
                .iter()
                .map(|b| b.token_usage.total_tokens)
                .sum::<u64>(),
            30
        );
    }

    fn assert_replica_unique_days_visible(with_facts: bool, partial: bool, shared_day: bool) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let local = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let remote = source(
            SOURCE_B,
            "beta",
            SourceKind::Ssh,
            RedactionProfile::Redacted,
        );
        let project_a = observed('a');
        let project_b = observed('b');
        let make_digest = |source_id: &NodeId, day, fingerprint, total, project| {
            let digest = session_digest(source_id, at(day, 0, 0), fingerprint, total, 1, project);
            if !partial {
                return digest;
            }
            SourceSessionDigest::new(
                digest.replica().clone(),
                digest.range_start(),
                digest.range_end(),
                at(day, 12, 0),
                digest.fingerprint().clone(),
                digest.project_breakdown_fingerprint().clone(),
                digest.event_count(),
                digest.exact_event_identity(),
                false,
                digest.observed_project_keys().to_vec(),
                digest.metrics().clone(),
            )
            .unwrap()
        };
        install_local_replica_history(
            &store,
            &local,
            vec![bucket(at(2, 10, 0), 10, project_a.as_str())],
            vec![make_digest(
                local.source_id(),
                2,
                'a',
                10,
                project_a.clone(),
            )],
            if with_facts {
                vec![usage_fact(
                    local.source_id(),
                    "shared-day-two",
                    at(2, 10, 1),
                    10,
                    project_a,
                )]
            } else {
                Vec::new()
            },
        );
        let mut remote_buckets = vec![bucket(at(3, 10, 0), 20, project_b.as_str())];
        let mut remote_digests = vec![make_digest(
            remote.source_id(),
            3,
            'b',
            20,
            project_b.clone(),
        )];
        let mut remote_facts = if with_facts {
            vec![usage_fact(
                remote.source_id(),
                "unique-day-three",
                at(3, 10, 1),
                20,
                project_b.clone(),
            )]
        } else {
            Vec::new()
        };
        if shared_day {
            remote_buckets.push(bucket(at(2, 10, 0), 10, project_b.as_str()));
            remote_digests.push(make_digest(
                remote.source_id(),
                2,
                'a',
                10,
                project_b.clone(),
            ));
            if with_facts {
                remote_facts.push(usage_fact(
                    remote.source_id(),
                    "shared-day-two",
                    at(2, 10, 1),
                    10,
                    project_b,
                ));
            }
        }
        install_remote_replica_history(
            &ownership,
            &store,
            &remote,
            remote_buckets,
            remote_digests,
            remote_facts,
        );
        let physical = load_unified_history_since_selected(
            &ownership,
            &store,
            local.source_id(),
            &HistorySourceSelection::Remote(remote.source_id().clone()),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            physical
                .history
                .half_hour_buckets
                .iter()
                .map(|b| b.token_usage.total_tokens)
                .sum::<u64>(),
            if shared_day { 30 } else { 20 }
        );
        let result = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        let totals = result
            .history
            .half_hour_buckets
            .iter()
            .map(|bucket| (bucket.starts_at, bucket.token_usage.total_tokens))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(totals.get(&at(2, 10, 0)), Some(&10));
        assert_eq!(totals.get(&at(3, 10, 0)), Some(&20));
        assert!(
            result
                .history
                .half_hour_buckets
                .iter()
                .flat_map(|b| &b.project_groups)
                .all(|group| group.thread_id == "logical-thread:thread")
        );
    }

    #[test]
    fn replica_replacement_preserves_unrelated_bucket_usage_and_unknown_residual() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let range_start = at(2, 0, 0);
        let candidate_at = at(2, 10, 0);
        let unrelated_at = at(2, 11, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        install_local_replica(
            &store,
            &source_a,
            bucket(candidate_at, 10, project_a.as_str()),
            session_digest(source_a.source_id(), range_start, 'a', 10, 1, project_a),
            Vec::new(),
        );

        let mut candidate_with_residual = bucket(candidate_at, 100, project_b.as_str());
        candidate_with_residual.project_groups[0].token_usage = TokenUsage {
            input_tokens: 10,
            total_tokens: 10,
            ..TokenUsage::default()
        };
        candidate_with_residual.project_groups[0].estimated_cost_units = 10;
        candidate_with_residual.project_groups[0].api_long_context_extra_cost_units = Some(5);
        candidate_with_residual.project_groups[0].api_equivalent_cost = api_amount(10, 1);
        let mut unrelated = bucket(unrelated_at, 50, project_b.as_str());
        unrelated.project_groups.clear();
        let unrelated_models = unrelated.groups.clone();
        install_local_replica_history(
            &store,
            &source_b,
            vec![candidate_with_residual, unrelated],
            vec![session_digest(
                source_b.source_id(),
                range_start,
                'a',
                10,
                1,
                project_b,
            )],
            Vec::new(),
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let buckets = result
            .history
            .half_hour_buckets
            .iter()
            .map(|bucket| (bucket.starts_at, bucket))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(buckets[&candidate_at].token_usage.total_tokens, 100);
        assert_eq!(buckets[&candidate_at].estimated_cost_units, 100);
        assert_eq!(
            buckets[&candidate_at].api_long_context_extra_cost_units,
            Some(50)
        );
        assert_eq!(buckets[&unrelated_at].token_usage.total_tokens, 50);
        assert_eq!(buckets[&unrelated_at].groups, unrelated_models);
    }

    #[test]
    fn incomplete_replica_breakdown_drops_non_authority_bucket_to_lower_bound() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let range_start = at(2, 0, 0);
        let starts_at = at(2, 10, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(source_a.source_id(), range_start, 'a', 10, 1, project_a),
            Vec::new(),
        );
        let mut incomplete = bucket(starts_at, 10, project_b.as_str());
        incomplete.project_groups[0].token_usage = TokenUsage {
            input_tokens: 5,
            total_tokens: 5,
            ..TokenUsage::default()
        };
        incomplete.project_groups[0].estimated_cost_units = 5;
        incomplete.project_groups[0].api_long_context_extra_cost_units = Some(2);
        incomplete.project_groups[0].api_equivalent_cost = api_amount(5, 1);
        install_local_replica(
            &store,
            &source_b,
            incomplete,
            session_digest(source_b.source_id(), range_start, 'a', 10, 1, project_b),
            Vec::new(),
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 10);
        assert_eq!(bucket.project_groups.len(), 1);
        assert_eq!(bucket.project_groups[0].token_usage.total_tokens, 10);
        assert!(
            bucket
                .partial_reasons
                .contains(&DUPLICATE_SESSION_PROJECT_BREAKDOWN_LOWER_BOUND.to_string())
        );
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
    }

    #[test]
    fn incomplete_no_fact_replica_preserves_only_explicit_unrelated_groups() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let range_start = at(2, 0, 0);
        let starts_at = at(2, 10, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        let unrelated_project = observed('c');
        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(source_a.source_id(), range_start, 'a', 10, 1, project_a),
            Vec::new(),
        );
        install_local_replica(
            &store,
            &source_b,
            incomplete_mixed_bucket(starts_at, project_b.as_str(), unrelated_project.as_str()),
            session_digest(source_b.source_id(), range_start, 'b', 30, 2, project_b),
            Vec::new(),
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 100);
        assert_eq!(bucket.estimated_cost_units, 100);
        assert_eq!(bucket.api_long_context_extra_cost_units, Some(50));
        assert_eq!(bucket.call_count, 2);
        assert!(bucket.project_groups.iter().any(|group| {
            group.thread_id.starts_with("other-thread@") && group.token_usage.total_tokens == 90
        }));
        assert!(
            bucket
                .project_groups
                .iter()
                .all(|group| !group.thread_id.is_empty())
        );
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
    }

    #[test]
    fn missing_replica_digests_use_one_deterministic_bucket_authority() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let range_start = at(2, 0, 0);
        let starts_at = at(2, 10, 0);
        install_local_replica_history(
            &store,
            &source_a,
            vec![bucket(starts_at, 10, observed('a').as_str())],
            Vec::new(),
            Vec::new(),
        );
        install_local_replica_history(
            &store,
            &source_b,
            vec![bucket(starts_at, 10, observed('b').as_str())],
            Vec::new(),
            Vec::new(),
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 10);
        assert_eq!(bucket.project_groups.len(), 1);
        assert_eq!(bucket.project_groups[0].thread_id, "logical-thread:thread");
        assert_eq!(bucket.project_groups[0].source.as_deref(), Some("alpha"));
        assert!(
            bucket
                .partial_reasons
                .contains(&DUPLICATE_SESSION_PROJECT_BREAKDOWN_LOWER_BOUND.to_string())
        );
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
    }

    #[test]
    fn missing_replica_digests_preserve_only_explicit_unrelated_groups() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let range_start = at(2, 0, 0);
        let starts_at = at(2, 10, 0);
        install_local_replica_history(
            &store,
            &source_a,
            vec![bucket(starts_at, 10, observed('a').as_str())],
            Vec::new(),
            Vec::new(),
        );
        install_local_replica_history(
            &store,
            &source_b,
            vec![incomplete_mixed_bucket(
                starts_at,
                observed('b').as_str(),
                observed('c').as_str(),
            )],
            Vec::new(),
            Vec::new(),
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 100);
        assert_eq!(bucket.estimated_cost_units, 100);
        assert_eq!(bucket.api_long_context_extra_cost_units, Some(50));
        assert_eq!(bucket.call_count, 2);
        assert!(bucket.project_groups.iter().any(|group| {
            group.thread_id.starts_with("other-thread@") && group.token_usage.total_tokens == 90
        }));
        assert!(
            bucket
                .project_groups
                .iter()
                .all(|group| !group.thread_id.is_empty())
        );
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
    }

    #[test]
    fn divergent_replica_without_complete_facts_uses_one_authority() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let starts_at = at(2, 10, 0);
        let range_start = at(2, 0, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(source_a.source_id(), range_start, 'a', 10, 1, project_a),
            Vec::new(),
        );
        install_local_replica(
            &store,
            &source_b,
            bucket_with_calls(starts_at, 30, project_b.as_str(), 2),
            session_digest(source_b.source_id(), range_start, 'b', 30, 2, project_b),
            Vec::new(),
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 10);
        assert_eq!(bucket.project_groups.len(), 1);
        assert_eq!(bucket.project_groups[0].token_usage.total_tokens, 10);
        assert_eq!(bucket.project_groups[0].thread_id, "logical-thread:thread");
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
    }

    #[test]
    fn exact_fact_coverage_dominates_the_source_id_authority_tiebreak() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let starts_at = at(2, 10, 0);
        let range_start = at(2, 0, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(source_a.source_id(), range_start, 'a', 10, 1, project_a),
            Vec::new(),
        );
        install_local_replica(
            &store,
            &source_b,
            bucket_with_calls(starts_at, 30, project_b.as_str(), 2),
            session_digest(
                source_b.source_id(),
                range_start,
                'b',
                30,
                2,
                project_b.clone(),
            ),
            vec![
                usage_fact(
                    source_b.source_id(),
                    "event-shared",
                    starts_at + Duration::minutes(1),
                    10,
                    project_b.clone(),
                ),
                usage_fact(
                    source_b.source_id(),
                    "event-unique",
                    starts_at + Duration::minutes(2),
                    20,
                    project_b,
                ),
            ],
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 30);
        assert_eq!(bucket.project_groups.len(), 1);
        assert_eq!(bucket.project_groups[0].token_usage.total_tokens, 30);
        assert_eq!(bucket.project_groups[0].source.as_deref(), Some("beta"));
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
    }

    #[test]
    fn aggregate_filter_is_applied_before_replica_authority_selection() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let mut excluded = source(
            SOURCE_A,
            "excluded",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        excluded.set_include_in_aggregates(false);
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_c = source(
            SOURCE_C,
            "gamma",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let starts_at = at(2, 10, 0);
        let range_start = at(2, 0, 0);
        for (metadata, total, project) in [
            (&excluded, 10, observed('a')),
            (&source_b, 20, observed('b')),
            (&source_c, 20, observed('c')),
        ] {
            install_local_replica(
                &store,
                metadata,
                bucket(starts_at, total, project.as_str()),
                session_digest(metadata.source_id(), range_start, 'a', total, 1, project),
                Vec::new(),
            );
        }
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        assert_eq!(
            result.included_sources,
            vec![source_c.source_id().clone(), source_b.source_id().clone()]
        );
        assert_eq!(
            result.history.half_hour_buckets[0].token_usage.total_tokens,
            20
        );
        assert_eq!(
            result.history.half_hour_buckets[0].project_groups[0]
                .source
                .as_deref(),
            Some("gamma")
        );
    }

    #[test]
    fn sqlite_divergent_exact_facts_form_one_event_union_and_preserve_sources() {
        divergent_exact_facts_form_one_event_union_and_preserve_sources_backend();
    }

    fn divergent_exact_facts_form_one_event_union_and_preserve_sources_backend() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let starts_at = at(2, 10, 0);
        let range_start = at(2, 0, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(
                source_a.source_id(),
                range_start,
                'a',
                10,
                1,
                project_a.clone(),
            ),
            vec![usage_fact(
                source_a.source_id(),
                "event-shared",
                starts_at + Duration::minutes(1),
                10,
                project_a,
            )],
        );
        install_local_replica(
            &store,
            &source_b,
            bucket_with_calls(starts_at, 30, project_b.as_str(), 2),
            session_digest(
                source_b.source_id(),
                range_start,
                'b',
                30,
                2,
                project_b.clone(),
            ),
            vec![
                usage_fact(
                    source_b.source_id(),
                    "event-shared",
                    starts_at + Duration::minutes(1),
                    10,
                    project_b.clone(),
                ),
                usage_fact(
                    source_b.source_id(),
                    "event-unique",
                    starts_at + Duration::minutes(2),
                    20,
                    project_b,
                ),
            ],
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 30);
        assert_eq!(bucket.estimated_cost_units, 30);
        assert_eq!(bucket.api_long_context_extra_cost_units, Some(15));
        assert_eq!(bucket.call_count, 2);
        assert_eq!(
            bucket
                .project_groups
                .iter()
                .map(|group| group.token_usage.total_tokens)
                .sum::<u64>(),
            30
        );
        assert_eq!(
            bucket
                .project_groups
                .iter()
                .map(|group| group.api_equivalent_cost.minimum_pico_usd.value())
                .sum::<u128>(),
            30
        );
        assert!(bucket.groups.is_empty());
        assert!(
            bucket
                .partial_reasons
                .contains(&DUPLICATE_SESSION_MODEL_BREAKDOWN_PARTIAL.to_string())
        );
        assert!(
            bucket
                .project_groups
                .iter()
                .all(|group| group.thread_id == "logical-thread:thread")
        );
        assert_eq!(
            bucket
                .project_groups
                .iter()
                .filter_map(|group| group.source.as_deref())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["alpha", "beta"])
        );
        assert!(
            !result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_DEDUP_UNAVAILABLE_WARNING.to_string())
        );
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_PROJECT_CONFLICT_WARNING.to_string())
        );
    }

    #[test]
    fn replica_fact_bucket_index_preserves_first_duplicate_and_scales_with_fact_count() {
        let starts_at = at(1, 0, 0);
        let metadata = source(
            SOURCE_A,
            "local",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let mut duplicate_source = SourceSlice {
            metadata: metadata.clone(),
            buckets: vec![
                bucket(starts_at, 10, "first"),
                bucket(starts_at, 20, "second"),
            ],
            weekly_local_points: Vec::new(),
        };
        let untouched_second = duplicate_source.buckets[1].clone();
        let mut work = ReplicaBucketIndexWork::default();
        let mut indices =
            build_source_bucket_indices(std::slice::from_ref(&duplicate_source), &mut work)
                .unwrap();
        let record = usage_fact(
            metadata.source_id(),
            "event-first-match",
            starts_at,
            7,
            observed('a'),
        );
        let crate::source_history::UsageEventFactChange::Upsert(fact) = record.change() else {
            unreachable!();
        };
        let mut touched = BTreeMap::new();
        add_fact_group(
            0,
            &mut duplicate_source,
            &mut indices[0],
            fact,
            fact.metrics(),
            &mut touched,
            &mut work,
        )
        .unwrap();
        assert_eq!(duplicate_source.buckets[1], untouched_second);
        assert_eq!(work.indexed_buckets, 2);
        assert_eq!(work.fact_lookups, 1);

        let bucket_count = 10_000_usize;
        let mut large_source = SourceSlice {
            metadata,
            buckets: (0..bucket_count)
                .map(|offset| {
                    bucket(
                        starts_at
                            + Duration::minutes(i64::try_from(offset.saturating_mul(15)).unwrap()),
                        10,
                        "large",
                    )
                })
                .collect(),
            weekly_local_points: Vec::new(),
        };
        let mut large_work = ReplicaBucketIndexWork::default();
        let mut large_indices =
            build_source_bucket_indices(std::slice::from_ref(&large_source), &mut large_work)
                .unwrap();
        let mut large_touched = BTreeMap::new();
        for offset in 0..bucket_count {
            let occurred_at =
                starts_at + Duration::minutes(i64::try_from(offset.saturating_mul(15)).unwrap());
            let record = usage_fact(
                large_source.metadata.source_id(),
                &format!("event-indexed-{offset}"),
                occurred_at,
                1,
                observed('a'),
            );
            let crate::source_history::UsageEventFactChange::Upsert(fact) = record.change() else {
                unreachable!();
            };
            add_fact_group(
                0,
                &mut large_source,
                &mut large_indices[0],
                fact,
                fact.metrics(),
                &mut large_touched,
                &mut large_work,
            )
            .unwrap();
        }
        assert_eq!(large_work.indexed_buckets, bucket_count);
        assert_eq!(large_work.fact_lookups, bucket_count);
        assert_eq!(large_source.buckets.len(), bucket_count);
    }

    #[test]
    fn exact_fact_union_preserves_unrelated_groups_from_an_incomplete_bucket() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let starts_at = at(2, 10, 0);
        let range_start = at(2, 0, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        let unrelated_project = observed('c');

        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(
                source_a.source_id(),
                range_start,
                'a',
                10,
                1,
                project_a.clone(),
            ),
            vec![usage_fact(
                source_a.source_id(),
                "event-shared",
                starts_at + Duration::minutes(1),
                10,
                project_a,
            )],
        );

        let mut mixed_bucket = bucket_with_calls(starts_at, 120, project_b.as_str(), 4);
        {
            let target = &mut mixed_bucket.project_groups[0];
            target.token_usage = TokenUsage {
                input_tokens: 25,
                total_tokens: 25,
                ..TokenUsage::default()
            };
            target.estimated_cost_units = 25;
            target.api_long_context_extra_cost_units = Some(12);
            target.api_equivalent_cost = api_amount(25, 2);
            target.call_count = 2;
        }
        let mut unrelated = bucket(starts_at, 90, unrelated_project.as_str())
            .project_groups
            .remove(0);
        unrelated.thread_id = "other-thread".to_owned();
        unrelated.turn_id = Some("other-turn".to_owned());
        unrelated.session_thread_id = Some("other-thread".to_owned());
        unrelated.session_turn_id = Some("other-turn".to_owned());
        mixed_bucket.project_groups.push(unrelated);
        install_local_replica(
            &store,
            &source_b,
            mixed_bucket,
            session_digest(
                source_b.source_id(),
                range_start,
                'b',
                30,
                2,
                project_b.clone(),
            ),
            vec![
                usage_fact(
                    source_b.source_id(),
                    "event-shared",
                    starts_at + Duration::minutes(1),
                    10,
                    project_b.clone(),
                ),
                usage_fact(
                    source_b.source_id(),
                    "event-unique",
                    starts_at + Duration::minutes(2),
                    20,
                    project_b,
                ),
            ],
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 120);
        assert_eq!(bucket.estimated_cost_units, 120);
        assert_eq!(bucket.api_long_context_extra_cost_units, Some(60));
        assert_eq!(bucket.call_count, 3);
        assert!(bucket.project_groups.iter().any(|group| {
            group.thread_id.starts_with("other-thread@") && group.token_usage.total_tokens == 90
        }));
        assert_eq!(
            bucket
                .project_groups
                .iter()
                .filter(|group| group.thread_id == "logical-thread:thread")
                .map(|group| group.token_usage.total_tokens)
                .sum::<u64>(),
            30
        );
        assert!(
            bucket
                .partial_reasons
                .contains(&DUPLICATE_SESSION_PROJECT_BREAKDOWN_LOWER_BOUND.to_string())
        );
    }

    #[test]
    fn exact_fact_union_preserves_unrelated_groups_from_a_missing_digest_source() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_c = source(
            SOURCE_C,
            "gamma",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let starts_at = at(2, 10, 0);
        let range_start = at(2, 0, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        let project_c = observed('c');
        let unrelated_project = observed('d');

        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(
                source_a.source_id(),
                range_start,
                'a',
                10,
                1,
                project_a.clone(),
            ),
            vec![usage_fact(
                source_a.source_id(),
                "event-shared",
                starts_at + Duration::minutes(1),
                10,
                project_a,
            )],
        );
        install_local_replica(
            &store,
            &source_b,
            bucket_with_calls(starts_at, 30, project_b.as_str(), 2),
            session_digest(
                source_b.source_id(),
                range_start,
                'b',
                30,
                2,
                project_b.clone(),
            ),
            vec![
                usage_fact(
                    source_b.source_id(),
                    "event-shared",
                    starts_at + Duration::minutes(1),
                    10,
                    project_b.clone(),
                ),
                usage_fact(
                    source_b.source_id(),
                    "event-unique",
                    starts_at + Duration::minutes(2),
                    20,
                    project_b,
                ),
            ],
        );
        install_local_replica_history(
            &store,
            &source_c,
            vec![incomplete_mixed_bucket(
                starts_at,
                project_c.as_str(),
                unrelated_project.as_str(),
            )],
            Vec::new(),
            Vec::new(),
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 120);
        assert_eq!(bucket.estimated_cost_units, 120);
        assert_eq!(bucket.api_long_context_extra_cost_units, Some(60));
        assert_eq!(bucket.call_count, 3);
        assert!(bucket.project_groups.iter().any(|group| {
            group.thread_id.starts_with("other-thread@") && group.token_usage.total_tokens == 90
        }));
        assert_eq!(
            bucket
                .project_groups
                .iter()
                .filter(|group| group.thread_id == "logical-thread:thread")
                .map(|group| group.token_usage.total_tokens)
                .sum::<u64>(),
            30
        );
        assert!(
            bucket
                .project_groups
                .iter()
                .all(|group| !group.thread_id.is_empty())
        );
        assert!(
            bucket
                .partial_reasons
                .contains(&DUPLICATE_SESSION_PROJECT_BREAKDOWN_LOWER_BOUND.to_string())
        );
    }

    #[test]
    fn multi_day_replica_facts_are_injected_only_into_their_utc_day() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let day_two = at(2, 0, 0);
        let day_three = at(3, 0, 0);
        let bucket_two = at(2, 23, 45);
        let bucket_three = at(3, 0, 0);
        let project_a = observed('a');
        let project_b = observed('b');

        install_local_replica_history(
            &store,
            &source_a,
            vec![
                bucket(bucket_two, 10, project_a.as_str()),
                bucket(bucket_three, 8, project_a.as_str()),
            ],
            vec![
                session_digest(source_a.source_id(), day_two, 'a', 10, 1, project_a.clone()),
                session_digest(
                    source_a.source_id(),
                    day_three,
                    'c',
                    8,
                    1,
                    project_a.clone(),
                ),
            ],
            vec![
                usage_fact(
                    source_a.source_id(),
                    "event-day-two-shared",
                    bucket_two + Duration::minutes(1),
                    10,
                    project_a.clone(),
                ),
                usage_fact(
                    source_a.source_id(),
                    "event-day-three-shared",
                    bucket_three + Duration::minutes(1),
                    8,
                    project_a,
                ),
            ],
        );
        install_local_replica_history(
            &store,
            &source_b,
            vec![
                bucket_with_calls(bucket_two, 30, project_b.as_str(), 2),
                bucket_with_calls(bucket_three, 12, project_b.as_str(), 2),
            ],
            vec![
                session_digest(source_b.source_id(), day_two, 'b', 30, 2, project_b.clone()),
                session_digest(
                    source_b.source_id(),
                    day_three,
                    'd',
                    12,
                    2,
                    project_b.clone(),
                ),
            ],
            vec![
                usage_fact(
                    source_b.source_id(),
                    "event-day-two-shared",
                    bucket_two + Duration::minutes(1),
                    10,
                    project_b.clone(),
                ),
                usage_fact(
                    source_b.source_id(),
                    "event-day-two-unique",
                    bucket_two + Duration::minutes(2),
                    20,
                    project_b.clone(),
                ),
                usage_fact(
                    source_b.source_id(),
                    "event-day-three-shared",
                    bucket_three + Duration::minutes(1),
                    8,
                    project_b.clone(),
                ),
                usage_fact(
                    source_b.source_id(),
                    "event-day-three-unique",
                    bucket_three + Duration::minutes(2),
                    4,
                    project_b,
                ),
            ],
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, day_two).unwrap();
        let totals = result
            .history
            .half_hour_buckets
            .iter()
            .map(|bucket| (bucket.starts_at, bucket.token_usage.total_tokens))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(totals.get(&bucket_two), Some(&30));
        assert_eq!(totals.get(&bucket_three), Some(&12));
        assert_eq!(totals.len(), 2);
    }

    #[test]
    fn sqlite_conflicting_event_id_uses_deterministic_authority_and_warns() {
        conflicting_event_id_uses_deterministic_authority_and_warns_backend();
    }

    fn conflicting_event_id_uses_deterministic_authority_and_warns_backend() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let source_a = source(
            SOURCE_A,
            "alpha",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let source_b = source(
            SOURCE_B,
            "beta",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let range_start = at(2, 0, 0);
        let starts_at = at(2, 10, 0);
        let project_a = observed('a');
        let project_b = observed('b');
        install_local_replica(
            &store,
            &source_a,
            bucket(starts_at, 10, project_a.as_str()),
            session_digest(
                source_a.source_id(),
                range_start,
                'a',
                10,
                1,
                project_a.clone(),
            ),
            vec![usage_fact(
                source_a.source_id(),
                "event-conflict",
                starts_at + Duration::minutes(1),
                10,
                project_a,
            )],
        );
        install_local_replica(
            &store,
            &source_b,
            bucket(starts_at, 12, project_b.as_str()),
            session_digest(
                source_b.source_id(),
                range_start,
                'b',
                12,
                1,
                project_b.clone(),
            ),
            vec![usage_fact(
                source_b.source_id(),
                "event-conflict",
                starts_at + Duration::minutes(1),
                12,
                project_b,
            )],
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &store, range_start).unwrap();
        assert_eq!(
            result.history.half_hour_buckets[0].token_usage.total_tokens,
            10
        );
        assert!(
            result
                .history
                .warnings
                .contains(&DUPLICATE_SESSION_FACT_CONFLICT_WARNING.to_string())
        );
    }

    #[test]
    fn weekly_projection_combines_persisted_baseline_and_remote_bucket_delta() {
        let resets_at = at(8, 0, 0);
        let baseline_at = at(2, 0, 0);
        let next_bucket = at(2, 12, 0);
        let sources = vec![
            SourceSlice {
                metadata: source(
                    SOURCE_A,
                    "alpha",
                    SourceKind::Local,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![bucket(next_bucket, 10, "alpha")],
                weekly_local_points: vec![weekly(baseline_at, resets_at, 100)],
            },
            SourceSlice {
                metadata: source(
                    SOURCE_B,
                    "beta",
                    SourceKind::Ssh,
                    RedactionProfile::Redacted,
                ),
                buckets: vec![bucket(next_bucket, 20, "beta")],
                weekly_local_points: Vec::new(),
            },
        ];

        let result =
            aggregate_source_weekly_points(&sources, &[quota(at(1, 0, 0), resets_at)], at(1, 0, 0))
                .unwrap();
        assert_eq!(result.first().unwrap().token_usage.total_tokens, 100);
        let latest = result.last().unwrap();
        assert_eq!(latest.observed_at, next_bucket + Duration::minutes(15));
        assert_eq!(latest.token_usage.total_tokens, 130);
        assert_eq!(latest.estimated_cost_units, 130);
        assert!(
            latest
                .partial_reasons
                .contains(&"remote_weekly_from_buckets_lower_bound".to_string())
        );
    }

    #[test]
    fn weekly_projection_advances_each_bucket_once_per_cycle() {
        let resets_at = at(8, 0, 0);
        let cycle_starts_at = at(1, 0, 0);
        let mut buckets = Vec::new();
        for index in 0..96_i64 {
            buckets.push(bucket(
                cycle_starts_at + Duration::minutes(index * 15),
                1,
                "local",
            ));
        }
        let sources = vec![SourceSlice {
            metadata: source(
                SOURCE_A,
                "local",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets,
            weekly_local_points: vec![weekly(cycle_starts_at, resets_at, 10)],
        }];

        let (points, work) = aggregate_source_weekly_points_with_work(
            &sources,
            &[quota(cycle_starts_at, resets_at)],
            cycle_starts_at,
        )
        .unwrap();

        assert_eq!(work.reset_cycles, 1);
        assert_eq!(work.bucket_advances, 96);
        assert_eq!(work.weekly_advances, 1);
        assert_eq!(work.source_evaluations, work.timeline_points);
        assert_eq!(points.last().unwrap().token_usage.total_tokens, 106);
        // The former implementation rescanned all 96 buckets for every one
        // of the 97 timeline points. The cursor bound is linear in inputs plus
        // emitted points, rather than their product.
        assert!(work.bucket_advances < work.timeline_points * 2);
    }

    #[test]
    fn weekly_projection_partitions_large_multi_cycle_inputs_once() {
        let first_cycle_start = at(1, 0, 0);
        let mut quota_points = Vec::new();
        let mut weekly_points = Vec::new();
        let mut buckets = Vec::new();
        for cycle in 0_i64..4 {
            let cycle_start = first_cycle_start + Duration::days(cycle * 7);
            let resets_at = cycle_start + Duration::days(7);
            quota_points.push(quota(cycle_start, resets_at));
            weekly_points.push(weekly(cycle_start, resets_at, 10));
            for bucket_index in 0_i64..96 {
                buckets.push(bucket(
                    cycle_start + Duration::minutes(bucket_index * 15),
                    1,
                    "local",
                ));
            }
        }
        let expected_weekly_evaluations = weekly_points.len();
        let expected_bucket_evaluations = buckets.len();
        let source = SourceSlice {
            metadata: source(
                SOURCE_A,
                "local",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets,
            weekly_local_points: weekly_points,
        };

        let (_, work) =
            aggregate_source_weekly_points_with_work(&[source], &quota_points, first_cycle_start)
                .unwrap();
        assert_eq!(work.reset_cycles, 4);
        assert_eq!(
            work.weekly_partition_evaluations,
            expected_weekly_evaluations
        );
        assert_eq!(
            work.bucket_partition_evaluations,
            expected_bucket_evaluations
        );
        assert_eq!(work.weekly_advances, expected_weekly_evaluations);
        assert_eq!(work.bucket_advances, expected_bucket_evaluations);
    }

    #[test]
    fn weekly_projection_cursor_matches_reference_rescan_semantics() {
        let cycle_starts_at = at(1, 0, 0);
        let resets_at = at(8, 0, 0);
        let mut buckets = Vec::new();
        for index in 0..12_i64 {
            buckets.push(bucket(
                cycle_starts_at + Duration::minutes(index * 15),
                u64::try_from(index + 1).unwrap(),
                "local",
            ));
        }
        let source = SourceSlice {
            metadata: source(
                SOURCE_A,
                "local",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets,
            weekly_local_points: vec![
                weekly(cycle_starts_at + Duration::minutes(37), resets_at, 100),
                weekly(cycle_starts_at + Duration::minutes(92), resets_at, 200),
            ],
        };
        let mut timeline = source
            .buckets
            .iter()
            .map(|bucket| bucket.ends_at)
            .chain(
                source
                    .weekly_local_points
                    .iter()
                    .map(|point| point.observed_at),
            )
            .collect::<BTreeSet<_>>();
        let mut cursor = WeeklySourceCursor::new(&source, cycle_starts_at, resets_at);
        let mut work = WeeklyAggregationWork::default();
        for observed_at in std::mem::take(&mut timeline) {
            assert_eq!(
                cursor.advance_to(observed_at, &mut work),
                source_weekly_cumulative_at(&source, cycle_starts_at, resets_at, observed_at),
                "cursor diverged at {observed_at}"
            );
        }
    }

    #[test]
    fn rolling_zero_usage_reset_estimates_collapse_to_the_latest_candidate() {
        let first_observed = at(1, 0, 0);
        let mut quota_points = Vec::new();
        for index in 0..36_i64 {
            let observed_at = first_observed + Duration::minutes(index * 5);
            let mut point = quota(observed_at, observed_at + Duration::days(7));
            point.used_percent = 0.0;
            point.remaining_percent = 100.0;
            quota_points.push(point);
        }

        let resets = canonical_weekly_resets(&[], &quota_points).unwrap();
        assert_eq!(resets.len(), 1);
        assert_eq!(
            resets[0],
            quota_points
                .last()
                .expect("latest rolling estimate")
                .resets_at
        );
    }

    #[test]
    fn weekly_reset_clustering_handles_large_duplicate_input_and_more_than_sixteen_cycles() {
        let observed_at = at(1, 0, 0);
        let first_reset = observed_at + Duration::days(7);
        let dense = (0_i64..100_000)
            .map(|offset| quota(observed_at, first_reset + Duration::seconds(offset % 120)))
            .collect::<Vec<_>>();
        assert_eq!(
            canonical_weekly_resets(&[], &dense).unwrap(),
            vec![first_reset]
        );

        let many_cycles = (0..17)
            .map(|offset| {
                quota(
                    observed_at,
                    first_reset
                        + Duration::seconds(
                            i64::try_from(offset * (RESET_DRIFT_SECONDS as usize + 1)).unwrap(),
                        ),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            canonical_weekly_resets(&[], &many_cycles).unwrap().len(),
            17
        );
    }

    #[test]
    fn logical_replica_markers_keep_rolling_zero_resets_canonical() {
        let first_observed = at(1, 0, 0);
        let mut rolling_points = Vec::new();
        for index in 0..3_i64 {
            let observed_at = first_observed + Duration::minutes(index * 30);
            let mut point = weekly(observed_at, observed_at + Duration::days(7), 0);
            point.call_count = 0;
            rolling_points.push(point);
        }
        let mut sources = vec![SourceSlice {
            metadata: source(
                SOURCE_A,
                "local",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets: Vec::new(),
            weekly_local_points: rolling_points,
        }];
        let account_observed = first_observed + Duration::minutes(90);
        let mut account_point = quota(account_observed, account_observed + Duration::days(7));
        account_point.used_percent = 0.0;
        account_point.remaining_percent = 100.0;
        let account_quota = vec![account_point];

        let canonical = canonical_weekly_resets(&sources, &account_quota).unwrap();
        assert_eq!(canonical, vec![account_observed + Duration::days(7)]);

        // Logical replica handling discards physical weekly baselines. It must
        // rebuild only the already-canonical cycles, not turn every rolling
        // zero estimate into a durable-looking anchored cycle marker.
        replace_weekly_baselines_with_cycle_markers(&mut sources, &canonical);
        assert_eq!(sources[0].weekly_local_points.len(), 1);
        assert_eq!(
            canonical_weekly_resets(&sources, &account_quota).unwrap(),
            canonical
        );
        let (_, work) =
            aggregate_source_weekly_points_with_work(&sources, &account_quota, first_observed)
                .unwrap();
        assert_eq!(work.reset_cycles, 1);
    }

    #[test]
    fn anchored_reset_is_retained_alongside_the_latest_idle_cycle() {
        let anchored_reset = at(8, 0, 0);
        let mut anchored = quota(at(2, 0, 0), anchored_reset);
        anchored.used_percent = 1.0;
        anchored.remaining_percent = 99.0;
        let idle_observed = at(9, 0, 0);
        let mut idle = quota(idle_observed, idle_observed + Duration::days(7));
        idle.used_percent = 0.0;
        idle.remaining_percent = 100.0;

        let resets = canonical_weekly_resets(&[], &[anchored, idle.clone()]).unwrap();
        assert_eq!(resets, vec![anchored_reset, idle.resets_at]);
    }

    #[test]
    fn local_weekly_without_a_baseline_is_partial_when_cycle_coverage_has_a_gap() {
        let cycle_starts_at = at(1, 0, 0);
        let resets_at = at(8, 0, 0);
        let starts_at = at(2, 12, 0);
        let source = SourceSlice {
            metadata: source(
                SOURCE_A,
                "local",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets: vec![bucket(starts_at, 10, "local")],
            weekly_local_points: Vec::new(),
        };

        let aggregate = source_weekly_cumulative_at(
            &source,
            cycle_starts_at,
            resets_at,
            starts_at + Duration::minutes(15),
        )
        .unwrap();

        assert!(
            aggregate
                .partial_reasons
                .contains("local_weekly_from_buckets_lower_bound")
        );
    }

    #[test]
    fn local_weekly_without_a_baseline_can_prove_contiguous_closed_bucket_coverage() {
        let cycle_starts_at = at(1, 0, 0);
        let resets_at = at(8, 0, 0);
        let source = SourceSlice {
            metadata: source(
                SOURCE_A,
                "local",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets: vec![bucket(cycle_starts_at, 10, "local")],
            weekly_local_points: Vec::new(),
        };

        let aggregate = source_weekly_cumulative_at(
            &source,
            cycle_starts_at,
            resets_at,
            cycle_starts_at + Duration::minutes(15),
        )
        .unwrap();

        assert!(
            !aggregate
                .partial_reasons
                .contains("local_weekly_from_buckets_lower_bound")
        );
    }

    #[test]
    fn sqlite_aggregates_sources_and_account() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) =
            stores(&root, &codex_home, RedactionProfile::PreviewEnabled);
        let starts_at = at(2, 10, 0);

        for (id, label, total, redaction) in [
            (SOURCE_A, "alpha", 10, RedactionProfile::Redacted),
            (SOURCE_B, "beta", 20, RedactionProfile::PreviewEnabled),
        ] {
            let metadata = source(id, label, SourceKind::Local, redaction);
            let mut physical_bucket = bucket(starts_at, total, label);
            physical_bucket.project_groups[0].thread_id = format!("thread-{label}");
            physical_bucket.project_groups[0].session_thread_id =
                Some(physical_bucket.project_groups[0].thread_id.clone());
            source_history.save_source_metadata(&metadata).unwrap();
            source_history
                .record_source_bucket_changes(
                    metadata.source_id(),
                    redaction,
                    &[SourceBucketRecord::upsert(1, physical_bucket).unwrap()],
                )
                .unwrap();
        }
        let resets_at = at(8, 0, 0);
        source_history
            .record_account_points(&[quota(at(2, 9, 0), resets_at)])
            .unwrap();
        let active = activate_v2(&ownership);
        let lease = ownership.acquire_writer_lease().unwrap();
        let authority = ownership.authorize_v2_write(&lease, &active).unwrap();
        source_history
            .writer(&authority)
            .unwrap()
            .mark_v2_summary_backfill_attempt(at(2, 9, 30), true)
            .unwrap();

        let result = load_unified_history_since(&ownership, &source_history, at(2, 0, 0)).unwrap();
        assert_eq!(result.ownership_epoch, active.epoch());
        assert_eq!(result.included_sources.len(), 2);
        assert_eq!(result.history.quota_points.len(), 1);
        assert_eq!(
            result.history.summary_backfill_attempted_at,
            Some(at(2, 9, 30))
        );
        assert_eq!(result.history.summary_backfill_attempt_complete, Some(true));
        assert_eq!(result.history.half_hour_buckets.len(), 1);
        assert_eq!(
            result.history.half_hour_buckets[0].token_usage.total_tokens,
            30
        );
        assert!(
            !result
                .history
                .warnings
                .contains(&CROSS_SOURCE_DUPLICATE_WARNING.to_string())
        );
        assert!(
            result
                .history
                .warnings
                .contains(&PROJECT_MAPPING_PARTIAL_WARNING.to_string())
        );
        assert!(
            result
                .history
                .half_hour_buckets
                .iter()
                .all(|bucket| bucket.token_usage.total_tokens != 1_000)
        );
    }

    #[test]
    fn v2_source_selection_filters_before_aggregation_and_keeps_global_quota() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) =
            stores(&root, &codex_home, RedactionProfile::PreviewEnabled);
        let starts_at = at(2, 10, 0);
        let local = source(
            SOURCE_A,
            "local",
            SourceKind::Local,
            RedactionProfile::PreviewEnabled,
        );
        let remote = source(
            SOURCE_B,
            "remote",
            SourceKind::Ssh,
            RedactionProfile::PreviewEnabled,
        );
        source_history.save_source_metadata(&local).unwrap();
        let mut local_bucket = bucket(starts_at, 10, "local");
        local_bucket.project_groups[0].thread_id = "thread-local".to_string();
        local_bucket.project_groups[0].session_thread_id = Some("thread-local".to_string());
        source_history
            .record_source_bucket_changes(
                local.source_id(),
                RedactionProfile::PreviewEnabled,
                &[SourceBucketRecord::upsert(1, local_bucket).unwrap()],
            )
            .unwrap();
        let reset = at(8, 0, 0);
        source_history
            .record_account_points(&[quota(at(2, 9, 0), reset)])
            .unwrap();
        let active = activate_v2(&ownership);
        install_remote_bucket(&ownership, &source_history, &active, &remote, starts_at, 20);

        let local_id = local.source_id().clone();
        let remote_id = remote.source_id().clone();
        let all = load_unified_history_since(&ownership, &source_history, at(2, 0, 0)).unwrap();
        let local_only = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &local_id,
            &HistorySourceSelection::Local(local_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();
        let remote_only = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &local_id,
            &HistorySourceSelection::Remote(remote_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();

        assert_eq!(all.source_selection, HistorySourceSelection::AllIncluded);
        assert_eq!(
            all.source_selection_status,
            HistorySourceSelectionStatus::Applied
        );
        assert_eq!(
            local_only.source_selection_status,
            HistorySourceSelectionStatus::Applied
        );
        assert_eq!(
            remote_only.source_selection_status,
            HistorySourceSelectionStatus::Applied
        );
        assert_eq!(
            all.included_sources,
            vec![local_id.clone(), remote_id.clone()]
        );
        assert_eq!(local_only.included_sources, vec![local_id]);
        assert_eq!(remote_only.included_sources, vec![remote_id]);
        assert_eq!(
            all.history.half_hour_buckets[0].token_usage.total_tokens,
            30
        );
        assert_eq!(
            local_only.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            10
        );
        assert_eq!(
            remote_only.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            20
        );
        assert_eq!(all.history.quota_points, local_only.history.quota_points);
        assert_eq!(all.history.quota_points, remote_only.history.quota_points);
        assert_eq!(all.history.quota_points.len(), 1);
        assert!(
            !all.history
                .warnings
                .contains(&CROSS_SOURCE_DUPLICATE_WARNING.to_string())
        );
        assert!(
            !local_only
                .history
                .warnings
                .contains(&CROSS_SOURCE_DUPLICATE_WARNING.to_string())
        );
        assert!(
            !remote_only
                .history
                .warnings
                .contains(&CROSS_SOURCE_DUPLICATE_WARNING.to_string())
        );
    }

    #[test]
    fn remote_catalog_mismatch_keeps_tokens_and_masks_derived_costs() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) =
            stores(&root, &codex_home, RedactionProfile::PreviewEnabled);
        let starts_at = at(2, 10, 0);
        let remote = source(
            SOURCE_B,
            "remote",
            SourceKind::Ssh,
            RedactionProfile::PreviewEnabled,
        );
        let active = activate_v2(&ownership);
        let incompatible = crate::remote_protocol::test_model_catalog_fingerprint(u64::MAX);
        assert_ne!(
            incompatible.as_str(),
            crate::model_catalog::model_catalog_fingerprint()
        );
        install_remote_bucket_with_catalog(
            &ownership,
            &source_history,
            &active,
            &remote,
            starts_at,
            20,
            incompatible,
        );

        let remote_id = remote.source_id().clone();
        let result = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &SOURCE_A.parse().unwrap(),
            &HistorySourceSelection::Remote(remote_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();

        let bucket = &result.history.half_hour_buckets[0];
        assert_eq!(bucket.token_usage.total_tokens, 20);
        assert_eq!(bucket.call_count, 1);
        assert_eq!(bucket.estimated_cost_units, 0);
        assert_eq!(bucket.api_long_context_extra_cost_units, Some(0));
        assert!(bucket.long_context_usage_unknown);
        assert_eq!(bucket.project_groups[0].token_usage.total_tokens, 20);
        assert_eq!(bucket.project_groups[0].estimated_cost_units, 0);
        assert_eq!(
            bucket.project_groups[0]
                .api_equivalent_cost
                .minimum_pico_usd
                .value(),
            0
        );
        assert_eq!(
            bucket.project_groups[0].api_equivalent_cost.observed_tokens,
            20
        );
        assert_eq!(
            bucket.project_groups[0].api_equivalent_cost.priced_tokens,
            0
        );
        assert!(
            bucket
                .partial_reasons
                .contains(&REMOTE_MODEL_CATALOG_MISMATCH_WARNING.to_string())
        );
        assert!(bucket.partial_reasons.contains(&format!(
            "{REMOTE_MODEL_CATALOG_UNCOVERED_TOKENS_PREFIX}:{remote_id}:20"
        )));
        assert!(result.history.warnings.contains(&format!(
            "{REMOTE_MODEL_CATALOG_MISMATCH_WARNING}:{remote_id}"
        )));
    }

    #[test]
    fn v2_unavailable_exact_selection_returns_quota_without_usage_or_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) =
            stores(&root, &codex_home, RedactionProfile::PreviewEnabled);
        let starts_at = at(2, 10, 0);
        let local = source(
            SOURCE_A,
            "local",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        source_history.save_source_metadata(&local).unwrap();
        source_history
            .record_source_bucket_changes(
                local.source_id(),
                RedactionProfile::Redacted,
                &[SourceBucketRecord::upsert(1, bucket(starts_at, 10, "local")).unwrap()],
            )
            .unwrap();
        source_history
            .record_account_points(&[quota(at(2, 9, 0), at(8, 0, 0))])
            .unwrap();
        activate_v2(&ownership);

        let local_id = local.source_id().clone();
        let missing_id: NodeId = SOURCE_B.parse().unwrap();
        let missing = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &local_id,
            &HistorySourceSelection::Remote(missing_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            missing.source_selection_status,
            HistorySourceSelectionStatus::Unavailable(HistorySourceUnavailableReason::NotFound)
        );
        assert!(missing.included_sources.is_empty());
        assert!(missing.history.half_hour_buckets.is_empty());
        assert!(missing.history.weekly_local_points.is_empty());
        assert_eq!(missing.history.quota_points.len(), 1);
        assert!(missing.history.warnings.contains(&format!(
            "{SOURCE_SELECTION_UNAVAILABLE_WARNING}:not_found:{missing_id}"
        )));

        let kind_mismatch = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &local_id,
            &HistorySourceSelection::Remote(local_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            kind_mismatch.source_selection_status,
            HistorySourceSelectionStatus::Unavailable(HistorySourceUnavailableReason::KindMismatch)
        );
        assert!(kind_mismatch.history.half_hour_buckets.is_empty());
        assert_eq!(kind_mismatch.history.quota_points.len(), 1);

        let stale_local = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &local_id,
            &HistorySourceSelection::Local(missing_id),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            stale_local.source_selection_status,
            HistorySourceSelectionStatus::Unavailable(
                HistorySourceUnavailableReason::LocalIdentityMismatch
            )
        );
        assert!(stale_local.history.half_hour_buckets.is_empty());
        assert_eq!(stale_local.history.quota_points.len(), 1);
    }

    #[test]
    fn sqlite_failed_local_observation_rolls_back_quota_and_keeps_remote_history_readable() {
        use crate::source_history::{LocalObservationMode, inject_local_observation_failure_after};
        use crate::source_identity::SourceIdentity;

        let directory = tempfile::tempdir().unwrap();
        let (ownership, source_history) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex-home"),
            RedactionProfile::Redacted,
        );
        let active = activate_v2(&ownership);
        let starts_at = at(2, 10, 0);
        let remote = source(
            SOURCE_B,
            "remote",
            SourceKind::Ssh,
            RedactionProfile::Redacted,
        );
        install_remote_bucket(&ownership, &source_history, &active, &remote, starts_at, 30);
        let identity = SourceIdentity::from_test_parts(
            SOURCE_A.parse().unwrap(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        {
            let lease = ownership.acquire_writer_lease().unwrap();
            let authority = ownership.authorize_v2_write(&lease, &active).unwrap();
            let writer = source_history.writer(&authority).unwrap();
            inject_local_observation_failure_after("buckets");
            assert!(
                writer
                    .record_local_observation(
                        &identity,
                        "local",
                        RedactionProfile::Redacted,
                        &HistoryObservation {
                            observed_at: starts_at,
                            quota_points: vec![quota(starts_at, at(8, 0, 0))],
                            half_hour_buckets: vec![bucket(starts_at, 20, "local")],
                            ..HistoryObservation::default()
                        },
                        LocalObservationMode::Incremental,
                    )
                    .is_err()
            );
        }
        let all = load_unified_history_since(&ownership, &source_history, starts_at).unwrap();
        assert_eq!(all.included_sources, vec![remote.source_id().clone()]);
        assert_eq!(
            all.history.half_hour_buckets[0].token_usage.total_tokens,
            30
        );
        assert!(all.history.quota_points.is_empty());

        let selected = load_unified_history_since_selected(
            &ownership,
            &source_history,
            identity.node_id(),
            &HistorySourceSelection::Local(identity.node_id().clone()),
            starts_at,
        )
        .unwrap();
        assert_eq!(
            selected.source_selection_status,
            HistorySourceSelectionStatus::Unavailable(HistorySourceUnavailableReason::NotFound,)
        );
        assert!(selected.included_sources.is_empty());
        assert!(selected.history.half_hour_buckets.is_empty());
        assert!(selected.history.quota_points.is_empty());
    }

    #[test]
    fn v2_exact_selection_blocks_excluded_preview_before_offering_inspection() {
        let directory = tempfile::tempdir().unwrap();
        let (ownership, history) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex-home"),
            RedactionProfile::Redacted,
        );
        let mut remote = source(
            SOURCE_B,
            "retained-preview",
            SourceKind::Ssh,
            RedactionProfile::PreviewEnabled,
        );
        remote.set_include_in_aggregates(false);
        remote.set_detached(true);
        history.save_source_metadata(&remote).unwrap();
        let selection = HistorySourceSelection::Remote(remote.source_id().clone());
        let result = load_unified_history_since_selected(
            &ownership,
            &history,
            &SOURCE_A.parse().unwrap(),
            &selection,
            at(2, 0, 0),
        )
        .unwrap();
        assert!(result.included_sources.is_empty());
        assert_eq!(
            result.redaction_skipped_sources,
            vec![remote.source_id().clone()]
        );
        let reason = HistorySourceUnavailableReason::RedactionIncompatible;
        assert_eq!(
            result.source_selection_status,
            HistorySourceSelectionStatus::Unavailable(reason)
        );
        assert!(
            result
                .history
                .warnings
                .contains(&source_selection_unavailable_warning(&selection, reason))
        );
        assert!(
            !result
                .history
                .warnings
                .iter()
                .any(|warning| warning.starts_with(SOURCE_SELECTION_EXCLUDED_WARNING))
        );
    }

    #[test]
    fn v2_exact_selection_reads_excluded_source_but_keeps_it_out_of_all() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let preview_local = source(
            SOURCE_A,
            "preview-local",
            SourceKind::Local,
            RedactionProfile::PreviewEnabled,
        );
        let mut excluded_remote = source(
            SOURCE_B,
            "excluded-remote",
            SourceKind::Ssh,
            RedactionProfile::Redacted,
        );
        excluded_remote.set_include_in_aggregates(false);
        source_history.save_source_metadata(&preview_local).unwrap();
        source_history
            .save_source_metadata(&excluded_remote)
            .unwrap();
        source_history
            .record_account_points(&[quota(at(2, 9, 0), at(8, 0, 0))])
            .unwrap();

        // If selection policy were applied after source access this corrupt
        // preview record would fail the redacted query.
        corrupt_bucket_namespace(
            &source_history,
            preview_local.source_id(),
            RedactionProfile::PreviewEnabled,
        );
        let active = activate_v2(&ownership);
        let starts_at = at(2, 10, 0);
        install_remote_bucket(
            &ownership,
            &source_history,
            &active,
            &excluded_remote,
            starts_at,
            42,
        );

        let local_id = preview_local.source_id().clone();
        let redaction_blocked = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &local_id,
            &HistorySourceSelection::Local(local_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            redaction_blocked.source_selection_status,
            HistorySourceSelectionStatus::Unavailable(
                HistorySourceUnavailableReason::RedactionIncompatible
            )
        );
        assert_eq!(redaction_blocked.redaction_skipped_sources, vec![local_id]);
        assert!(redaction_blocked.history.half_hour_buckets.is_empty());
        assert_eq!(redaction_blocked.history.quota_points.len(), 1);

        let remote_id = excluded_remote.source_id().clone();
        let excluded = load_unified_history_since_selected(
            &ownership,
            &source_history,
            preview_local.source_id(),
            &HistorySourceSelection::Remote(remote_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            excluded.source_selection_status,
            HistorySourceSelectionStatus::AppliedExcludedFromAggregates
        );
        assert_eq!(excluded.included_sources, vec![remote_id.clone()]);
        assert_eq!(excluded.history.half_hour_buckets.len(), 1);
        assert_eq!(
            excluded.history.half_hour_buckets[0]
                .token_usage
                .total_tokens,
            42
        );
        assert_eq!(excluded.history.quota_points.len(), 1);
        assert!(
            excluded
                .history
                .warnings
                .contains(&format!("{SOURCE_SELECTION_EXCLUDED_WARNING}:{remote_id}"))
        );

        let all = load_unified_history_since_selected(
            &ownership,
            &source_history,
            preview_local.source_id(),
            &HistorySourceSelection::AllIncluded,
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            all.source_selection_status,
            HistorySourceSelectionStatus::Applied
        );
        assert!(all.included_sources.is_empty());
        assert!(all.history.half_hour_buckets.is_empty());
    }

    #[test]
    fn v2_exact_selection_does_not_open_an_unselected_corrupt_source() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) =
            stores(&root, &codex_home, RedactionProfile::PreviewEnabled);
        let starts_at = at(2, 10, 0);
        let selected = source(
            SOURCE_A,
            "selected",
            SourceKind::Local,
            RedactionProfile::PreviewEnabled,
        );
        let corrupt = source(
            SOURCE_B,
            "corrupt",
            SourceKind::Local,
            RedactionProfile::PreviewEnabled,
        );
        source_history.save_source_metadata(&selected).unwrap();
        source_history.save_source_metadata(&corrupt).unwrap();
        source_history
            .record_source_bucket_changes(
                selected.source_id(),
                RedactionProfile::PreviewEnabled,
                &[SourceBucketRecord::upsert(1, bucket(starts_at, 10, "selected")).unwrap()],
            )
            .unwrap();
        corrupt_bucket_namespace(
            &source_history,
            corrupt.source_id(),
            RedactionProfile::PreviewEnabled,
        );
        activate_v2(&ownership);

        let selected_id = selected.source_id().clone();
        let result = load_unified_history_since_selected(
            &ownership,
            &source_history,
            &selected_id,
            &HistorySourceSelection::Local(selected_id.clone()),
            at(2, 0, 0),
        )
        .unwrap();
        assert_eq!(
            result.source_selection_status,
            HistorySourceSelectionStatus::Applied
        );
        assert_eq!(result.included_sources, vec![selected_id]);
        assert_eq!(
            result.history.half_hour_buckets[0].token_usage.total_tokens,
            10
        );
    }

    #[test]
    fn redacted_query_skips_preview_source_before_loading_its_namespace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) = stores(&root, &codex_home, RedactionProfile::Redacted);
        let starts_at = at(2, 10, 0);
        let redacted = source(
            SOURCE_A,
            "safe",
            SourceKind::Local,
            RedactionProfile::Redacted,
        );
        let preview = source(
            SOURCE_B,
            "preview",
            SourceKind::Local,
            RedactionProfile::PreviewEnabled,
        );
        source_history.save_source_metadata(&redacted).unwrap();
        source_history.save_source_metadata(&preview).unwrap();
        source_history
            .record_source_bucket_changes(
                redacted.source_id(),
                RedactionProfile::Redacted,
                &[SourceBucketRecord::upsert(1, bucket(starts_at, 10, "safe")).unwrap()],
            )
            .unwrap();
        // A corrupt preview record would fail the query if the privacy gate
        // opened this namespace. It must remain untouched.
        corrupt_bucket_namespace(
            &source_history,
            preview.source_id(),
            RedactionProfile::PreviewEnabled,
        );
        activate_v2(&ownership);

        let result = load_unified_history_since(&ownership, &source_history, starts_at).unwrap();
        assert_eq!(result.included_sources, vec![SOURCE_A.parse().unwrap()]);
        assert_eq!(
            result.redaction_skipped_sources,
            vec![SOURCE_B.parse().unwrap()]
        );
        assert_eq!(result.history.half_hour_buckets.len(), 1);
        assert!(result.history.warnings.iter().any(|warning| warning
            == &format!("{REDACTED_QUERY_SKIPPED_PREVIEW_SOURCE_WARNING}:{SOURCE_B}")));
    }

    #[test]
    fn sqlite_initialization_phases_are_retryable_without_opening_a_database() {
        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = uninitialized_stores(
            &directory.path().join("state"),
            &directory.path().join("codex"),
            RedactionProfile::PreviewEnabled,
        );
        let database = store.sqlite_database();
        let lease = ownership.acquire_writer_lease().unwrap();
        ownership.initialize_v1_active(&lease).unwrap();
        let previous = initialized_manifest(&ownership).unwrap();
        let before = load_unified_history_since(&ownership, &store, at(1, 0, 0)).unwrap_err();
        assert_eq!(before.kind(), io::ErrorKind::WouldBlock);
        assert!(!database.path().exists());

        ownership
            .begin_sqlite_initialization(&lease, &previous)
            .unwrap();
        assert_eq!(
            initialized_manifest(&ownership).unwrap().state(),
            HistoryOwnershipState::Migrating
        );
        let pending = load_unified_history_since(&ownership, &store, at(1, 0, 0)).unwrap_err();
        assert_eq!(pending.kind(), io::ErrorKind::WouldBlock);
        assert!(!database.path().exists());
    }

    #[test]
    fn uninitialized_ownership_and_cross_bound_stores_fail_closed() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let other_root = directory.path().join("other-state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, source_history) =
            uninitialized_stores(&root, &codex_home, RedactionProfile::PreviewEnabled);

        let uninitialized =
            load_unified_history_since(&ownership, &source_history, at(1, 0, 0)).unwrap_err();
        assert_eq!(uninitialized.kind(), io::ErrorKind::NotFound);

        prepare_state_root(&other_root);
        let other_source = SourceHistoryStore::new(other_root, ownership.profile_id().clone());
        let mismatched =
            load_unified_history_since(&ownership, &other_source, at(1, 0, 0)).unwrap_err();
        assert_eq!(mismatched.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn weekly_reset_clustering_prefers_account_timestamp_within_drift() {
        let account_reset = at(8, 0, 0);
        let source_reset = account_reset + Duration::seconds(90);
        let source = SourceSlice {
            metadata: source(
                SOURCE_A,
                "alpha",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets: Vec::new(),
            weekly_local_points: vec![weekly(at(2, 0, 0), source_reset, 10)],
        };
        let resets =
            canonical_weekly_resets(&[source], &[quota(at(1, 0, 0), account_reset)]).unwrap();
        assert_eq!(resets, vec![account_reset]);
        assert_eq!(account_reset.naive_utc().minute(), 0);
    }

    #[test]
    fn ambiguous_weekly_reset_is_assigned_to_only_one_canonical_cycle() {
        let earlier_reset = at(8, 0, 0);
        let later_reset = earlier_reset + Duration::seconds(200);
        let reported_reset = earlier_reset + Duration::seconds(100);
        let observed_at = at(2, 0, 0);
        let source = SourceSlice {
            metadata: source(
                SOURCE_A,
                "alpha",
                SourceKind::Local,
                RedactionProfile::Redacted,
            ),
            buckets: Vec::new(),
            weekly_local_points: vec![weekly(observed_at, reported_reset, 10)],
        };
        let account = vec![
            quota(at(1, 0, 0), earlier_reset),
            quota(at(1, 0, 1), later_reset),
        ];

        let canonical = canonical_weekly_resets(std::slice::from_ref(&source), &account).unwrap();
        assert_eq!(canonical, vec![earlier_reset, later_reset]);
        assert_eq!(
            assigned_canonical_reset(reported_reset, &canonical),
            Some(earlier_reset),
            "an exact-distance tie must prefer the earlier reset"
        );
        assert_eq!(
            assigned_canonical_reset(
                earlier_reset + Duration::seconds(RESET_DRIFT_SECONDS + 1),
                &[earlier_reset],
            ),
            None
        );

        let (points, work) =
            aggregate_source_weekly_points_with_work(&[source], &account, observed_at).unwrap();
        assert_eq!(work.weekly_advances, 1);
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].resets_at, earlier_reset);
        assert_eq!(points[0].token_usage.total_tokens, 10);
    }

    #[test]
    fn source_weekly_tombstones_do_not_enter_live_projection_contract() {
        let observed_at = at(2, 0, 0);
        let resets_at = at(8, 0, 0);
        let upsert = SourceWeeklyRecord::upsert(1, weekly(observed_at, resets_at, 10)).unwrap();
        let tombstone = SourceWeeklyRecord::tombstone(observed_at, resets_at, 2).unwrap();
        assert!(matches!(
            upsert.change(),
            crate::source_history::SourceWeeklyChange::Upsert(_)
        ));
        assert!(matches!(
            tombstone.change(),
            crate::source_history::SourceWeeklyChange::Tombstone
        ));
    }
    #[test]
    fn quota_merge_requires_same_account_opt_in_and_remains_global_across_usage_filters() {
        use crate::remote_quota::{RemoteQuotaChange, RemoteQuotaDay, RemoteQuotaPoint};
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("state");
        let codex_home = directory.path().join("codex-home");
        let (ownership, store) = stores(&root, &codex_home, RedactionProfile::PreviewEnabled);
        let reset = at(8, 0, 0);
        let local_point = quota(at(2, 9, 0), reset);
        store
            .record_account_points(std::slice::from_ref(&local_point))
            .unwrap();
        let active = activate_v2(&ownership);
        let mut remote = source(
            SOURCE_B,
            "remote",
            SourceKind::Ssh,
            RedactionProfile::PreviewEnabled,
        );
        install_remote_bucket(&ownership, &store, &active, &remote, at(2, 10, 0), 20);
        let mut newer = quota(at(2, 9, 3), reset + Duration::seconds(30));
        newer.used_percent = 35.2;
        newer.remaining_percent = 64.8;
        let later = quota(at(2, 9, 10), reset);
        {
            let lease = ownership.acquire_writer_lease().unwrap();
            let authority = ownership.authorize_v2_write(&lease, &active).unwrap();
            let writer = store.writer(&authority).unwrap();
            let expected = store
                .active_remote_history_ref(remote.source_id(), remote.aggregate_redaction_profile())
                .unwrap()
                .unwrap();
            writer
                .apply_remote_history_active_page(
                    remote.source_id(),
                    remote.aggregate_redaction_profile(),
                    &expected,
                    expected.binding(),
                    &[],
                    &[],
                    at(2, 10, 30),
                    &[RemoteQuotaChange {
                        sequence: NonZeroU64::new(2).unwrap(),
                        quota: RemoteQuotaDay {
                            day: newer.observed_at.utc_date(),
                            points: vec![
                                RemoteQuotaPoint::from_local(&newer).unwrap(),
                                RemoteQuotaPoint::from_local(&later).unwrap(),
                            ],
                        },
                    }],
                )
                .unwrap();
        }
        let initial = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        assert_eq!(initial.history.quota_points, vec![local_point.clone()]);
        remote.set_quota_matches_local_account(true);
        store
            .update_source_metadata(remote.source_id(), |metadata| {
                *metadata = remote.clone();
                Ok(())
            })
            .unwrap();
        let local_id: NodeId = SOURCE_A.parse().unwrap();
        for selection in [
            HistorySourceSelection::AllIncluded,
            HistorySourceSelection::Local(local_id.clone()),
            HistorySourceSelection::Remote(remote.source_id().clone()),
        ] {
            let (result, stats) = store.sqlite_database().measure_io(|| {
                load_unified_history_since_selected(
                    &ownership,
                    &store,
                    &local_id,
                    &selection,
                    at(2, 0, 0),
                )
            });
            let read = result.unwrap();
            assert_eq!(
                stats.calls, 1,
                "{selection:?} must read quota, SSH history and revisions on a single snapshot: {stats:?}"
            );
            assert_eq!(stats.rejected_reentries, 0, "{selection:?}: {stats:?}");
            assert_eq!(read.history.quota_points.len(), 2);
            assert_eq!(read.history.quota_points[0].observed_at, newer.observed_at);
            assert_eq!(read.history.quota_points[0].remaining_percent, 64.8);
            assert_eq!(read.history.quota_points[0].resets_at, reset);
        }
        remote.set_include_in_aggregates(false);
        store
            .update_source_metadata(remote.source_id(), |metadata| {
                *metadata = remote.clone();
                Ok(())
            })
            .unwrap();
        let excluded = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        assert_eq!(excluded.history.quota_points, vec![local_point.clone()]);
        remote.set_include_in_aggregates(true);
        remote.set_quota_matches_local_account(false);
        store
            .update_source_metadata(remote.source_id(), |metadata| {
                *metadata = remote.clone();
                Ok(())
            })
            .unwrap();
        let separate = load_unified_history_since(&ownership, &store, at(2, 0, 0)).unwrap();
        assert_eq!(separate.history.quota_points, vec![local_point]);
        // Projection never modifies local account samples or their export input.
        assert_eq!(
            store
                .load_account_since(at(2, 0, 0))
                .unwrap()
                .quota_points
                .len(),
            1
        );
    }

    #[test]
    fn sqlite_active_query_fails_closed_when_database_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let (ownership, store) = stores(
            &directory.path().join("state"),
            &directory.path().join("codex"),
            RedactionProfile::Redacted,
        );
        activate_v2(&ownership);
        let database = store.sqlite_database();
        fs::remove_file(database.path()).unwrap();
        assert_eq!(
            load_unified_history_since(&ownership, &store, at(2, 0, 0))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert!(!store.sqlite_database().exists().unwrap());
    }
}
