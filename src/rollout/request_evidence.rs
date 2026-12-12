//! Reconcile source-owned request records with their legacy counter mirrors.
use std::collections::{HashMap, HashSet};

use crate::domain::TokenUsage;
use crate::time::UtcTimestamp;

use super::request_timing::SAME_FLUSH_MS;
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

/// A native request can account for one subsequent usage counter. Quota-only
/// notifications do not provide any token evidence and must not consume it.
#[derive(Default)]
pub(super) struct PendingMirror<'a> {
    request: Option<&'a RequestUsageEvent>,
    finished_at: Option<UtcTimestamp>,
}

impl<'a> PendingMirror<'a> {
    /// Called after replay so a refreshed outer context can be distinguished
    /// from a context that actually took over the active turn.
    pub(super) fn observe(&mut self, event: &'a ParsedEvent, thread: &ThreadBuilder) {
        if matches!(event, ParsedEvent::TokenCount(_)) {
            return;
        }
        self.finished_at = None;
        match event {
            ParsedEvent::RequestUsage(request) => self.request = Some(request),
            ParsedEvent::TaskStarted { .. }
            | ParsedEvent::SessionMeta { .. }
            | ParsedEvent::ForeignCounterBaseline { .. } => self.request = None,
            ParsedEvent::TaskComplete {
                timestamp, turn_id, ..
            }
            | ParsedEvent::TurnAborted {
                timestamp, turn_id, ..
            } if self
                .request
                .is_some_and(|request| request.turn_id == *turn_id) =>
            {
                self.finished_at = Some(*timestamp);
            }
            ParsedEvent::TurnContext { .. }
            | ParsedEvent::TaskComplete { .. }
            | ParsedEvent::TurnAborted { .. }
                if self.request.is_some_and(|request| {
                    thread.counter_turn_id(None) != Some(request.turn_id.as_str())
                }) =>
            {
                self.request = None;
            }
            _ => {}
        }
    }

    pub(super) fn take_owner(
        &mut self,
        thread: &ThreadBuilder,
        counter: &TokenCountEvent,
    ) -> Option<&'a str> {
        if counter.total_usage.is_none() && counter.last_usage.is_none() {
            return None;
        }
        let request = self.request.take()?;
        let total = counter.total_usage?;
        if counter.last_usage != Some(request.usage)
            || !total.has_valid_breakdown()
            || total.total_tokens < request.usage.total_tokens
        {
            return None;
        }
        let owner = request.turn_id.as_str();
        if let Some(explicit) = counter.turn_id.as_deref() {
            return (explicit == owner).then_some(owner);
        }
        if thread.counter_turn_id(None) == Some(owner) {
            return Some(owner);
        }

        // Ending a nested turn resumes its caller before the final mirror
        // can arrive. Without an explicit owner, only an adjacent same-flush
        // counter with the exact increment can safely follow the finished turn.
        let finished = self.finished_at?;
        let delay = counter
            .timestamp
            .signed_duration_since(finished)
            .num_milliseconds();
        let delta = total.delta_from(thread.previous_cumulative.unwrap_or_default());
        (counter.has_explicit_timestamp
            && request.has_explicit_timestamp
            && request.timestamp <= finished
            && (0..=SAME_FLUSH_MS).contains(&delay)
            && delta == Some(request.usage))
        .then_some(owner)
    }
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
