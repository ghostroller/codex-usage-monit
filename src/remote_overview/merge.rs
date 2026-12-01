//! Merge one delivery of live state and replica-resolved history onto a local snapshot.
use super::{RemoteOverviewHistory, project_remote_overview_history};
use crate::domain::{
    ApiCostAmount, Confidence, ModelUsage, Provenance, Snapshot, SourceStatus, TaskRecord,
    TaskStatus, TokenUsage, TurnRecord, TurnStatus, WindowAnalysis, terminal_safe_text,
};
use crate::remote_protocol::RemoteTokenUsage;
use crate::source_history::SourceRemoteLiveSnapshot;
use crate::time::{Duration, UtcTimestamp};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

const REMOTE_LIVE_STALE_AFTER: Duration = Duration::minutes(15);

#[derive(Default)]
pub(crate) struct RemoteOverviewInputs {
    live: Vec<SourceRemoteLiveSnapshot>,
    history: RemoteOverviewHistory,
    live_error: Option<String>,
    history_error: Option<String>,
}

impl RemoteOverviewInputs {
    pub(crate) fn live_states(&self) -> &[SourceRemoteLiveSnapshot] {
        &self.live
    }

    pub(crate) fn update(
        &mut self,
        displayed: &Snapshot,
        live: Option<Result<Vec<SourceRemoteLiveSnapshot>, String>>,
        history: Option<Result<RemoteOverviewHistory, String>>,
        now: UtcTimestamp,
    ) -> bool {
        let age_changed =
            live.is_some() && remote_live_quality_requires_remerge(displayed, &self.live, now);
        let live_changed = update_remote_input(live, &mut self.live, &mut self.live_error, "live");
        let history_changed = update_remote_input(
            history,
            &mut self.history,
            &mut self.history_error,
            "history",
        );
        age_changed || live_changed || history_changed
    }

    pub(crate) fn project(
        &self,
        snapshot: &mut Snapshot,
        now: UtcTimestamp,
    ) -> HashSet<(String, String)> {
        let edges = merge_remote_live_into_snapshot_at(snapshot, &self.live, &self.history, now);
        if self.live_error.is_some() || self.history_error.is_some() {
            snapshot.partial = true;
            snapshot
                .warnings
                .extend(self.live_error.iter().chain(&self.history_error).cloned());
            snapshot.warnings.sort();
            snapshot.warnings.dedup();
        }
        edges
    }
}

fn update_remote_input<T: PartialEq>(
    delivery: Option<Result<T, String>>,
    current: &mut T,
    error: &mut Option<String>,
    family: &str,
) -> bool {
    match delivery {
        None => false,
        Some(Ok(value)) => {
            let changed = error.take().is_some() || *current != value;
            *current = value;
            changed
        }
        Some(Err(message)) => {
            let message = terminal_safe_text(&format!("remote {family} load failed: {message}"));
            if error.as_ref() == Some(&message) {
                return false;
            }
            *error = Some(message);
            true
        }
    }
}

pub(crate) fn merge_remote_live_into_snapshot_at(
    snapshot: &mut Snapshot,
    states: &[SourceRemoteLiveSnapshot],
    history: &RemoteOverviewHistory,
    now: UtcTimestamp,
) -> HashSet<(String, String)> {
    // A manual/automatic remote sync can finish after the local rollout
    // snapshot was captured. Project through the merge time so a newly
    // persisted remote bucket is visible immediately instead of waiting for
    // the next local refresh solely to advance `snapshot.as_of`.
    let projection_as_of = snapshot.as_of.max(now);
    let projection =
        project_remote_overview_history(history, &snapshot.window_analyses, projection_as_of);
    let trusted_parent_edges = projection
        .tasks
        .iter()
        .filter_map(|task| {
            task.parent_thread_id
                .as_ref()
                .map(|parent| (task.thread_id.clone(), parent.clone()))
        })
        .collect::<HashSet<_>>();
    snapshot.tasks.retain(|task| {
        !task.thread_id.starts_with("remote:")
            && !task
                .source
                .as_deref()
                .is_some_and(|source| source.starts_with("remote:"))
    });
    snapshot
        .turns
        .retain(|turn| !turn.thread_id.starts_with("remote:"));
    let local_turn_count = snapshot.turns.len();
    snapshot
        .sources
        .retain(|source| !source.source.starts_with("remote:"));
    snapshot.warnings.retain(|warning| {
        !warning.starts_with("remote live ") && !warning.starts_with("remote history ")
    });
    snapshot
        .warnings
        .extend(projection.warnings.iter().cloned());

    for window in &projection.windows {
        if let Some(analysis) = snapshot
            .window_analyses
            .iter_mut()
            .find(|analysis| analysis.duration_mins == window.duration_mins)
        {
            apply_remote_window_projection(analysis, window);
        }
    }
    for task in projection.tasks.iter().cloned() {
        if let Some(existing) = snapshot
            .tasks
            .iter_mut()
            .find(|existing| existing.thread_id == task.thread_id)
        {
            // A logical replica can resolve to an already-rendered local task.
            // Keep the collector's exact status/source and use unified history
            // only for its window analysis.
            existing.turn_count = existing.turn_count.max(task.turn_count);
            if existing.parent_thread_id.is_none() {
                existing.parent_thread_id = task.parent_thread_id;
            }
        } else {
            snapshot.tasks.push(task);
        }
    }
    for turn in projection.turns.iter().cloned() {
        if !snapshot.turns.iter().any(|existing| {
            existing.thread_id == turn.thread_id && existing.turn_id == turn.turn_id
        }) {
            snapshot.turns.push(turn);
        }
    }

    let logical_threads = projection
        .windows
        .iter()
        .flat_map(|window| window.replaced_local_threads.iter().cloned())
        .chain(
            projection
                .tasks
                .iter()
                .filter(|task| task.source.as_deref() == Some("remote:replica"))
                .map(|task| task.thread_id.clone()),
        )
        .collect::<HashSet<_>>();

    for state in states {
        let node = state.source.source_id().as_str();
        let origin = terminal_safe_text(state.source.display_label());
        let source_name = format!("remote:{origin}");
        let (quality, stale) = remote_live_quality(state, now);
        let mut quality_parts = state.partial_reasons.clone();
        quality_parts.extend(state.warning_codes.iter().cloned());
        quality_parts.sort();
        quality_parts.dedup();
        let message = format!(
            "live revision {}; active + recent 24h cumulative task/turn tokens{}; bounded status overlay; Overview window usage comes from synced history",
            state.live_revision,
            if quality_parts.is_empty() {
                String::new()
            } else {
                format!("; {}", quality_parts.join(","))
            }
        );
        snapshot.sources.push(SourceStatus {
            source: source_name.clone(),
            status: quality.to_owned(),
            as_of: state.received_at,
            message: Some(message),
        });
        if quality != "ok" {
            snapshot.partial = true;
            snapshot.warnings.push(format!(
                "remote live {origin} is {quality} (received {})",
                state.received_at.to_rfc3339()
            ));
        }

        let project_labels = state
            .project_descriptors
            .iter()
            .map(|descriptor| {
                (
                    descriptor.observed_project_key.as_str(),
                    descriptor.display_label.as_str(),
                )
            })
            .collect::<HashMap<_, _>>();
        for task in &state.snapshot.tasks {
            let thread_id = if logical_threads.contains(task.thread_id.as_str())
                && snapshot
                    .tasks
                    .iter()
                    .any(|existing| existing.thread_id == task.thread_id.as_str())
            {
                task.thread_id.as_str().to_owned()
            } else {
                remote_live_thread_id(node, task.thread_id.as_str())
            };
            let parent_thread_id = task.parent_thread_id.as_ref().map(|parent| {
                if logical_threads.contains(parent.as_str())
                    && snapshot
                        .tasks
                        .iter()
                        .any(|existing| existing.thread_id == parent.as_str())
                {
                    parent.as_str().to_owned()
                } else {
                    remote_live_thread_id(node, parent.as_str())
                }
            });
            let title = task.title_preview.clone().unwrap_or_else(|| {
                format!(
                    "Remote task {}",
                    task.thread_id
                        .as_str()
                        .get(..8)
                        .unwrap_or(task.thread_id.as_str())
                )
            });
            let cwd = task
                .observed_project_key
                .as_ref()
                .and_then(|key| project_labels.get(key.as_str()))
                .map(PathBuf::from);
            let token_usage = local_token_usage(task.token_usage);
            let status = if stale
                && matches!(
                    task.status,
                    TaskStatus::Running
                        | TaskStatus::WaitingApproval
                        | TaskStatus::WaitingInput
                        | TaskStatus::Idle
                        | TaskStatus::Unknown
                ) {
                TaskStatus::Stale
            } else {
                task.status
            };
            let live_turn_count = usize::try_from(task.turn_count).unwrap_or(usize::MAX);
            if let Some(existing) = snapshot
                .tasks
                .iter_mut()
                .find(|existing| existing.thread_id == thread_id)
            {
                let is_local_logical = !existing
                    .source
                    .as_deref()
                    .is_some_and(|source| source.starts_with("remote:"));
                existing.turn_count = existing.turn_count.max(live_turn_count);
                if existing.parent_thread_id.is_none() {
                    existing.parent_thread_id = parent_thread_id;
                }
                if !is_local_logical {
                    existing.title = title;
                    if cwd.is_some() {
                        existing.cwd = cwd;
                    }
                    existing.source = Some(source_name.clone());
                    existing.created_at = existing.created_at.or(task.created_at);
                    existing.updated_at = existing.updated_at.max(Some(task.updated_at));
                    existing.status = status;
                    existing.status_provenance = if stale {
                        Provenance::Stale
                    } else {
                        Provenance::Inferred
                    };
                    existing.status_confidence = if stale {
                        Confidence::Low
                    } else {
                        Confidence::Medium
                    };
                    existing.token_usage = token_usage;
                }
            } else {
                snapshot.tasks.push(TaskRecord {
                    thread_id,
                    parent_thread_id,
                    archived: false,
                    title,
                    cwd,
                    source: Some(source_name.clone()),
                    created_at: task.created_at,
                    updated_at: Some(task.updated_at),
                    status,
                    status_provenance: if stale {
                        Provenance::Stale
                    } else {
                        Provenance::Inferred
                    },
                    status_confidence: if stale {
                        Confidence::Low
                    } else {
                        Confidence::Medium
                    },
                    token_usage,
                    turn_count: live_turn_count,
                    estimated_output_speed_with_subagents: None,
                    window_token_usage: TokenUsage::default(),
                    local_token_share_percent: 0.0,
                    estimated_quota_percent: 0.0,
                    quota_confidence: Confidence::Unknown,
                    api_equivalent_cost: None,
                });
            }
        }
        for turn in &state.snapshot.turns {
            let token_usage = local_token_usage(turn.token_usage);
            let status =
                if stale && matches!(turn.status, TurnStatus::InProgress | TurnStatus::Unknown) {
                    TurnStatus::Stale
                } else {
                    turn.status
                };
            let duration_ms = match (turn.started_at, turn.completed_at) {
                (Some(started), Some(completed)) => {
                    u64::try_from(completed.signed_duration_since(started).num_milliseconds()).ok()
                }
                _ => None,
            };
            let thread_id = if logical_threads.contains(turn.thread_id.as_str())
                && snapshot
                    .tasks
                    .iter()
                    .any(|task| task.thread_id == turn.thread_id.as_str())
            {
                turn.thread_id.as_str().to_owned()
            } else {
                remote_live_thread_id(node, turn.thread_id.as_str())
            };
            if let Some(existing) = snapshot.turns.iter_mut().find(|existing| {
                existing.thread_id == thread_id && existing.turn_id == turn.turn_id
            }) {
                let local_logical = snapshot
                    .tasks
                    .iter()
                    .find(|task| task.thread_id == thread_id)
                    .and_then(|task| task.source.as_deref())
                    .is_none_or(|source| !source.starts_with("remote:"));
                if existing.model.is_none() {
                    existing.model = turn.model.clone();
                }
                if existing.reasoning_effort.is_none() {
                    existing.reasoning_effort = turn.reasoning_effort.clone();
                }
                if existing.service_tier.is_none() {
                    existing.service_tier = turn.service_tier.clone();
                }
                if existing.message_preview.is_none() {
                    existing.message_preview = turn.message_preview.clone();
                }
                if !local_logical {
                    existing.started_at = turn.started_at.or(existing.started_at);
                    existing.completed_at = turn.completed_at.or(existing.completed_at);
                    existing.duration_ms = duration_ms.or(existing.duration_ms);
                    existing.status = status;
                    existing.token_usage = token_usage;
                }
            } else {
                snapshot.turns.push(TurnRecord {
                    thread_id,
                    turn_id: turn.turn_id.clone(),
                    model: turn.model.clone(),
                    reasoning_effort: turn.reasoning_effort.clone(),
                    service_tier: turn.service_tier.clone(),
                    message_preview: turn.message_preview.clone(),
                    started_at: turn.started_at,
                    completed_at: turn.completed_at,
                    duration_ms,
                    estimated_output_speed: None,
                    estimated_output_speed_with_subagents: None,
                    status,
                    token_usage,
                    window_token_usage: TokenUsage::default(),
                    local_token_share_percent: 0.0,
                    estimated_quota_percent: 0.0,
                    quota_confidence: Confidence::Unknown,
                    api_equivalent_cost: None,
                });
            }
        }
    }
    ensure_remote_task_ancestor_closure(&mut snapshot.tasks, &trusted_parent_edges);
    apply_preferred_remote_window_usage(snapshot);
    // The collector already sorts the local slice by recency, but remote
    // projection/live rows are appended afterwards. Sort the complete merged
    // list so a recently updated remote task is not pinned below every local
    // task. This is stable on equal timestamps, preserving the deterministic
    // order established by each source.
    snapshot
        .tasks
        .sort_by_key(|task| std::cmp::Reverse(task.updated_at));
    snapshot.turns[local_turn_count..].sort_by(|left, right| {
        right
            .started_at
            .cmp(&left.started_at)
            .then_with(|| left.thread_id.cmp(&right.thread_id))
            .then_with(|| left.turn_id.cmp(&right.turn_id))
    });
    snapshot
        .sources
        .sort_by(|left, right| left.source.cmp(&right.source));
    snapshot.warnings.sort();
    snapshot.warnings.dedup();
    trusted_parent_edges
}

pub(crate) fn apply_remote_window_projection(
    analysis: &mut WindowAnalysis,
    remote: &crate::remote_overview::RemoteOverviewWindow,
) {
    apply_remote_window_projection_mode(analysis, remote, false);
}

fn apply_remote_window_projection_mode(
    analysis: &mut WindowAnalysis,
    remote: &crate::remote_overview::RemoteOverviewWindow,
    api_long_context: bool,
) {
    analysis.threads.retain(|usage| {
        !usage.thread_id.starts_with("remote:")
            && !remote.replaced_local_threads.contains(&usage.thread_id)
    });
    analysis.turns.retain(|usage| {
        !usage.thread_id.starts_with("remote:")
            && !remote.replaced_local_threads.contains(&usage.thread_id)
    });
    analysis.threads.extend(remote.threads.iter().cloned());
    analysis.turns.extend(remote.turns.iter().cloned());
    let task_tokens = analysis
        .threads
        .iter()
        .map(|usage| usage.usage.token_usage.total_tokens)
        .fold(0_u64, u64::saturating_add);
    let mut combined = TokenUsage::default();
    let mut merged_thread_api_cost = ApiCostAmount::default();
    for usage in &analysis.threads {
        combined.add_assign(usage.usage.token_usage);
        merged_thread_api_cost.add_assign(usage.usage.api_equivalent_cost);
    }
    let live_tail_residual = combined
        .delta_from(remote.model_token_usage)
        .filter(|residual| !residual.is_zero());
    let has_live_tail = live_tail_residual.is_some()
        || combined.total_tokens > remote.model_token_usage.total_tokens;
    let model_dominates_threads = remote.model_token_usage.delta_from(combined).is_some();
    let threads_dominate_model = combined.delta_from(remote.model_token_usage).is_some();
    let model_thread_inconsistent = !model_dominates_threads && !threads_dominate_model;
    let window_tokens = if model_dominates_threads {
        remote.model_token_usage
    } else if threads_dominate_model {
        combined
    } else if remote.model_token_usage.total_tokens >= combined.total_tokens {
        // Token sub-counters can cross when the unified model history and the
        // thread/project projection have different coverage. The all-source
        // model total is the stronger lower bound when its total is larger;
        // retain it and report the incompatible breakdown instead of silently
        // falling back to a smaller thread total.
        remote.model_token_usage
    } else {
        combined
    };
    let total_tokens = window_tokens.total_tokens;
    for usage in &mut analysis.threads {
        usage.usage.local_token_share_percent = if total_tokens == 0 {
            0.0
        } else {
            usage.usage.token_usage.total_tokens as f64 / total_tokens as f64 * 100.0
        };
    }
    for usage in &mut analysis.turns {
        usage.usage.local_token_share_percent = if total_tokens == 0 {
            0.0
        } else {
            usage.usage.token_usage.total_tokens as f64 / total_tokens as f64 * 100.0
        };
    }
    analysis.attribution.local_token_usage = window_tokens;
    if let Some(models) = remote.models.as_ref() {
        let mut model_reasons = BTreeSet::new();
        if model_thread_inconsistent {
            model_reasons.insert("remote_model_thread_totals_inconsistent".to_owned());
        } else if task_tokens < total_tokens {
            model_reasons.insert("remote_project_breakdown_partial".to_owned());
        }
        analysis.models = project_remote_window_models(
            models,
            window_tokens,
            remote.estimated_cost_units,
            remote.api_long_context_extra_cost_units,
            analysis
                .attribution
                .window
                .as_ref()
                .map_or(0.0, |window| window.used_percent),
            api_long_context,
            &mut model_reasons,
        );
        analysis.partial_reasons.extend(model_reasons);
    }
    // The all-source API total is independently useful even when an older or
    // partial history generation cannot provide a model breakdown. Do not
    // gate the authoritative total on `remote.models` being available.
    if let Some(api_equivalent_cost) = remote.api_equivalent_cost.as_ref() {
        analysis.api_equivalent_cost = api_equivalent_cost.clone();
        let remote_api_cost = analysis.api_equivalent_cost.amount;
        if let Some(residual) = merged_thread_api_cost.checked_delta_from(remote_api_cost) {
            if !residual.is_zero() {
                // The unified history can lag the live local rollout tail.
                // Thread rows are already source-deduplicated above, so a
                // monotonic aggregate is authoritative for the window total.
                // Its model attribution is intentionally left partial: the
                // historical model aggregate does not expose enough source
                // detail to assign this delta safely.
                analysis.api_equivalent_cost.amount = merged_thread_api_cost;
                analysis
                    .api_equivalent_cost
                    .partial_reasons
                    .push("remote_live_tail_model_api_breakdown_partial".to_owned());
            } else if has_live_tail {
                // The token view has moved past the persisted history, but the
                // thread records do not contain a complete billable cost delta
                // for that tail.
                analysis
                    .api_equivalent_cost
                    .partial_reasons
                    .push("remote_live_tail_api_cost_partial".to_owned());
            }
        } else if remote_api_cost
            .checked_delta_from(merged_thread_api_cost)
            .is_none()
        {
            // Neither view dominates component-wise. Preserve every known
            // lower bound without pretending the overlapping aggregates can
            // be added together.
            analysis.api_equivalent_cost.amount =
                remote_api_cost.componentwise_max(merged_thread_api_cost);
            analysis
                .api_equivalent_cost
                .partial_reasons
                .push("remote_thread_api_totals_inconsistent".to_owned());
        } else if has_live_tail {
            // Tokens can be newer than the persisted history even when no
            // complete API-cost delta is available for the live tail.
            analysis
                .api_equivalent_cost
                .partial_reasons
                .push("remote_live_tail_api_cost_partial".to_owned());
        }
        if model_thread_inconsistent {
            analysis
                .api_equivalent_cost
                .partial_reasons
                .push("remote_model_thread_totals_inconsistent".to_owned());
        }
        analysis.api_equivalent_cost.partial_reasons.sort();
        analysis.api_equivalent_cost.partial_reasons.dedup();
    }
    analysis.partial_reasons.extend(
        remote
            .partial_reasons
            .iter()
            .filter(|reason| api_long_context || reason.as_str() != "long_context_usage_unknown")
            .cloned(),
    );
    analysis.partial_reasons.sort();
    analysis.partial_reasons.dedup();
    analysis.partial |= !analysis.partial_reasons.is_empty();
    if let Some(long_context) = analysis.api_long_context.as_mut() {
        apply_remote_window_projection_mode(long_context, remote, true);
    }
}

pub(crate) fn project_remote_window_models(
    models: &[crate::remote_overview::RemoteOverviewModelUsage],
    expected_tokens: TokenUsage,
    total_estimated_cost_units: u128,
    total_long_context_extra_cost_units: Option<u128>,
    used_percent: f64,
    api_long_context: bool,
    partial_reasons: &mut BTreeSet<String>,
) -> Vec<ModelUsage> {
    let mut models = models.to_vec();
    let mut quota_projection_complete = true;

    let mut represented = TokenUsage::default();
    for model in &models {
        represented.add_assign(model.token_usage);
    }
    match expected_tokens.delta_from(represented) {
        Some(residual) if !residual.is_zero() => {
            quota_projection_complete = false;
            if let Some(unknown) = models.iter_mut().find(|model| model.model == "unknown") {
                unknown.token_usage.add_assign(residual);
                unknown.api_equivalent_cost.observed_tokens = unknown
                    .api_equivalent_cost
                    .observed_tokens
                    .saturating_add(residual.total_tokens);
                unknown.api_equivalent_cost_complete = false;
                unknown.api_equivalent_cost_incomplete_tokens = unknown
                    .api_equivalent_cost_incomplete_tokens
                    .saturating_add(residual.total_tokens);
            } else {
                models.push(crate::remote_overview::RemoteOverviewModelUsage {
                    model: "unknown".to_owned(),
                    token_usage: residual,
                    api_equivalent_cost: ApiCostAmount {
                        observed_tokens: residual.total_tokens,
                        ..ApiCostAmount::default()
                    },
                    api_equivalent_cost_incomplete_tokens: residual.total_tokens,
                    ..crate::remote_overview::RemoteOverviewModelUsage::default()
                });
            }
            partial_reasons.insert("remote_model_breakdown_partial".to_owned());
            partial_reasons.insert("remote_model_api_cost_partial".to_owned());
        }
        Some(_) => {}
        None => {
            quota_projection_complete = false;
            models.clear();
            models.push(crate::remote_overview::RemoteOverviewModelUsage {
                model: "unknown".to_owned(),
                token_usage: expected_tokens,
                estimated_cost_units: total_estimated_cost_units,
                api_long_context_extra_cost_units: total_long_context_extra_cost_units,
                api_equivalent_cost: ApiCostAmount {
                    observed_tokens: expected_tokens.total_tokens,
                    ..ApiCostAmount::default()
                },
                api_equivalent_cost_incomplete_tokens: expected_tokens.total_tokens,
                ..crate::remote_overview::RemoteOverviewModelUsage::default()
            });
            partial_reasons.insert("remote_model_breakdown_inconsistent".to_owned());
            partial_reasons.insert("remote_model_api_cost_partial".to_owned());
        }
    }

    let total_cost_units = if api_long_context {
        total_long_context_extra_cost_units
            .map(|extra| total_estimated_cost_units.saturating_add(extra))
    } else {
        Some(total_estimated_cost_units)
    };
    models
        .into_iter()
        .map(|model| {
            let model_cost_units = if api_long_context {
                model
                    .api_long_context_extra_cost_units
                    .map(|extra| model.estimated_cost_units.saturating_add(extra))
            } else {
                Some(model.estimated_cost_units)
            };
            let estimated_quota_percent = match (
                quota_projection_complete
                    .then_some(model_cost_units)
                    .flatten(),
                quota_projection_complete
                    .then_some(total_cost_units)
                    .flatten(),
            ) {
                (Some(model_units), Some(total_units)) if total_units > 0 => {
                    used_percent.clamp(0.0, 100.0) * model_units as f64 / total_units as f64
                }
                _ => {
                    if !model.token_usage.is_zero() {
                        partial_reasons.insert("remote_quota_estimate_partial".to_owned());
                    }
                    0.0
                }
            };
            let quota_confidence = if !quota_projection_complete
                || model.token_usage.is_zero()
                || total_cost_units == Some(0)
            {
                Confidence::Unknown
            } else if model_cost_units.is_some() && total_cost_units.is_some() {
                Confidence::Low
            } else {
                Confidence::Unknown
            };
            ModelUsage {
                model: model.model,
                token_usage: model.token_usage,
                local_token_share_percent: if expected_tokens.total_tokens == 0 {
                    0.0
                } else {
                    model.token_usage.total_tokens as f64 / expected_tokens.total_tokens as f64
                        * 100.0
                },
                estimated_quota_percent,
                quota_confidence,
                api_equivalent_cost: model.api_equivalent_cost,
            }
        })
        .collect()
}

fn ensure_remote_task_ancestor_closure(
    tasks: &mut Vec<TaskRecord>,
    trusted_parent_edges: &HashSet<(String, String)>,
) {
    let missing = tasks
        .iter()
        .filter(|task| {
            task.thread_id.starts_with("remote:")
                || task
                    .source
                    .as_deref()
                    .is_some_and(|source| source.starts_with("remote:"))
                || task.parent_thread_id.as_ref().is_some_and(|parent| {
                    trusted_parent_edges.contains(&(task.thread_id.clone(), parent.clone()))
                })
        })
        .filter_map(|task| task.parent_thread_id.as_ref())
        .filter(|parent| !tasks.iter().any(|task| &task.thread_id == *parent))
        .cloned()
        .collect::<BTreeSet<_>>();
    for thread_id in missing {
        tasks.push(TaskRecord {
            title: format!("Remote task {}", thread_id.get(..8).unwrap_or(&thread_id)),
            thread_id,
            parent_thread_id: None,
            archived: false,
            cwd: None,
            source: Some("remote:history".to_string()),
            created_at: None,
            updated_at: None,
            status: TaskStatus::Completed,
            status_provenance: Provenance::Inferred,
            status_confidence: Confidence::Low,
            token_usage: TokenUsage::default(),
            turn_count: 0,
            estimated_output_speed_with_subagents: None,
            window_token_usage: TokenUsage::default(),
            local_token_share_percent: 0.0,
            estimated_quota_percent: 0.0,
            quota_confidence: Confidence::Unknown,
            api_equivalent_cost: None,
        });
    }
}

fn apply_preferred_remote_window_usage(snapshot: &mut Snapshot) {
    let Some(analysis) = snapshot
        .window_analyses
        .iter()
        .find(|analysis| analysis.duration_mins == 300)
    else {
        return;
    };
    let task_usage = analysis
        .threads
        .iter()
        .map(|usage| (usage.thread_id.clone(), usage.usage))
        .collect::<HashMap<_, _>>();
    let turn_usage = analysis
        .turns
        .iter()
        .map(|usage| {
            (
                (usage.thread_id.clone(), usage.turn_id.clone()),
                usage.usage,
            )
        })
        .collect::<HashMap<_, _>>();
    for task in &mut snapshot.tasks {
        if let Some(usage) = task_usage.get(&task.thread_id).copied() {
            task.window_token_usage = usage.token_usage;
            task.local_token_share_percent = usage.local_token_share_percent;
            task.estimated_quota_percent = usage.estimated_quota_percent;
            task.quota_confidence = usage.quota_confidence;
            task.api_equivalent_cost = Some(usage.api_equivalent_cost);
        }
    }
    for turn in &mut snapshot.turns {
        if let Some(usage) = turn_usage
            .get(&(turn.thread_id.clone(), turn.turn_id.clone()))
            .copied()
        {
            turn.window_token_usage = usage.token_usage;
            turn.local_token_share_percent = usage.local_token_share_percent;
            turn.estimated_quota_percent = usage.estimated_quota_percent;
            turn.quota_confidence = usage.quota_confidence;
            turn.api_equivalent_cost = Some(usage.api_equivalent_cost);
        }
    }
}

fn remote_live_quality(
    state: &SourceRemoteLiveSnapshot,
    now: UtcTimestamp,
) -> (&'static str, bool) {
    let stale = now.signed_duration_since(state.received_at) > REMOTE_LIVE_STALE_AFTER;
    let partial = !state.range_complete
        || !state.partial_reasons.is_empty()
        || !state.warning_codes.is_empty();
    if stale {
        ("stale", true)
    } else if partial {
        ("partial", false)
    } else {
        ("ok", false)
    }
}

/// A refresh can return byte-for-byte identical durable live state while its
/// receive timestamp crosses the freshness boundary. Compare the derived
/// source quality so that transition redraws exactly once without making every
/// unchanged polling cycle rebuild the Overview snapshot.
pub(crate) fn remote_live_quality_requires_remerge(
    snapshot: &Snapshot,
    states: &[SourceRemoteLiveSnapshot],
    now: UtcTimestamp,
) -> bool {
    states.iter().any(|state| {
        let source_name = format!(
            "remote:{}",
            terminal_safe_text(state.source.display_label())
        );
        let (quality, _) = remote_live_quality(state, now);
        snapshot
            .sources
            .iter()
            .find(|source| source.source == source_name)
            .is_none_or(|source| source.status != quality)
    })
}

pub(crate) fn remote_live_thread_id(node_id: &str, thread_id: &str) -> String {
    format!("remote:{node_id}:{thread_id}")
}

fn local_token_usage(usage: RemoteTokenUsage) -> TokenUsage {
    TokenUsage {
        unclassified_tokens: usage.unclassified_tokens,
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        cache_write_input_tokens: usage.cache_write_input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_output_tokens: usage.reasoning_output_tokens,
        total_tokens: usage.total_tokens,
    }
}
