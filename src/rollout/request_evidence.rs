//! Reconcile source-owned request records with their legacy counter mirrors.
use std::collections::{HashMap, HashSet};

use crate::domain::TokenUsage;
use crate::time::UtcTimestamp;

use super::{
    NATIVE_USAGE_EVENT_ID_PREFIX, ParsedEvent, ParsedEvents, RequestUsageEvent, RolloutDataset,
    ThreadBuilder, TokenCountEvent, push_replay_warning,
};

#[derive(Default)]
struct TurnRequests<'a> {
    requests: HashMap<&'a str, TokenUsage>,
    sum: TokenUsage,
    covered_through: Option<usize>,
    inconsistent: bool,
}

pub(super) fn covered_request_prefixes(
    events: &ParsedEvents,
    as_of: Option<UtcTimestamp>,
) -> HashMap<&str, usize> {
    let mut turns = HashMap::<&str, TurnRequests<'_>>::new();
    for (index, event) in events.iter().enumerate() {
        let ParsedEvent::RequestUsage(request) = event else {
            continue;
        };
        if as_of.is_some_and(|cutoff| request.timestamp > cutoff) {
            continue;
        }
        let state = turns.entry(&request.turn_id).or_default();
        match state.requests.insert(&request.response_id, request.usage) {
            Some(previous) if previous != request.usage => state.inconsistent = true,
            Some(_) => {}
            None => state.sum.add_assign(request.usage),
        }
        if let Some(total) = request.turn_usage {
            if total == state.sum {
                state.covered_through = Some(index);
            } else {
                // A native suffix does not prove coverage of an earlier
                // legacy-only prefix or an inherited cumulative gap.
                state.inconsistent = true;
            }
        }
    }
    turns
        .into_iter()
        .filter_map(|(turn, state)| {
            state
                .covered_through
                .filter(|_| !state.inconsistent)
                .map(|end| (turn, end))
        })
        .collect()
}

pub(super) fn counter_mirrors_request(
    request: Option<&RequestUsageEvent>,
    counter_turn: Option<&str>,
    counter: &TokenCountEvent,
) -> bool {
    request.is_some_and(|request| {
        counter_turn == Some(request.turn_id.as_str())
            && counter.last_usage == Some(request.usage)
            && counter.total_usage.is_some_and(|total| {
                total.has_valid_breakdown() && total.total_tokens >= request.usage.total_tokens
            })
    })
}

pub(super) fn deduplicate_native_calls(
    dataset: &mut RolloutDataset,
    threads: &HashMap<String, ThreadBuilder>,
) {
    // Deduplication runs after all selected files have been replayed, including
    // overlapping copies. It also runs on every as-of materialization.
    let mut identities = HashMap::<String, (TokenUsage, Option<String>)>::new();
    let mut conflicts = HashSet::new();
    for call in &dataset.calls {
        let Some(id) = call
            .usage_event_id
            .as_ref()
            .filter(|id| id.starts_with(NATIVE_USAGE_EVENT_ID_PREFIX))
        else {
            continue;
        };
        let value = (call.tokens, call.turn_id.clone());
        if identities
            .insert(id.clone(), value.clone())
            .is_some_and(|previous| previous != value)
        {
            conflicts.insert(id.clone());
        }
    }
    for id in &conflicts {
        push_replay_warning(
            dataset,
            format!("conflicting native request identity {id}; excluded its ambiguous usage"),
        );
        dataset.stats.ambiguous_token_resets += 1;
    }
    let mut seen = HashSet::new();
    dataset.calls.retain(|call| {
        let Some(id) = call
            .usage_event_id
            .as_ref()
            .filter(|id| id.starts_with(NATIVE_USAGE_EVENT_ID_PREFIX))
        else {
            return true;
        };
        !conflicts.contains(id) && seen.insert(id.clone())
    });
    for call in &mut dataset.calls {
        if call
            .usage_event_id
            .as_ref()
            .is_some_and(|id| id.starts_with(NATIVE_USAGE_EVENT_ID_PREFIX))
            && let Some(turn) = threads
                .get(&call.thread_id)
                .and_then(|thread| call.turn_id.as_ref().and_then(|id| thread.turns.get(id)))
        {
            if call.model.is_none() {
                call.model = turn.model.clone();
            }
            if call.service_tier.is_none() {
                call.service_tier = turn.service_tier.clone();
            }
        }
    }
}
