//! Reconcile source-owned request records with their legacy counter mirrors.
use std::collections::{HashMap, HashSet};

use crate::domain::TokenUsage;
use crate::time::UtcTimestamp;

use super::request_timing::{RequestTiming, SAME_FLUSH_MS};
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

enum Unmatched<'a> {
    Native(&'a RequestUsageEvent),
    Counter(&'a TokenCountEvent),
}

/// Keep one unmatched event per turn. Explicit counters can arrive out of
/// order across a nested turn boundary. Only the adjacent native request is
/// eligible for a counter with no owner.
#[derive(Default)]
pub(super) struct PendingMirror<'a> {
    by_turn: HashMap<&'a str, Unmatched<'a>>,
    // Counters are cumulative across the whole thread. An earlier native
    // request still contributes even after a later request replaces its slot.
    unreported_native: TokenUsage,
    implicit_owner: Option<&'a str>,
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
            ParsedEvent::RequestUsage(request) => {
                let owner = request.turn_id.as_str();
                if matches!(self.by_turn.get(owner), Some(Unmatched::Native(previous))
                    if previous.response_id == request.response_id)
                {
                    return;
                }
                // A counter within the proven native prefix can be logged
                // before its request. Pair it once, so a later equal-sized
                // legacy request cannot be mistaken for another copy.
                if matches!(self.by_turn.remove(owner), Some(Unmatched::Counter(counter))
                    if counter.last_usage == Some(request.usage))
                {
                    self.implicit_owner = None;
                } else {
                    self.unreported_native.add_assign(request.usage);
                    self.by_turn.insert(owner, Unmatched::Native(request));
                    self.implicit_owner = Some(owner);
                }
            }
            ParsedEvent::SessionMeta { .. } | ParsedEvent::ForeignCounterBaseline { .. } => {
                *self = Self::default();
            }
            ParsedEvent::TaskStarted { turn_id, .. } => {
                self.by_turn.remove(turn_id.as_str());
                self.implicit_owner = None;
            }
            ParsedEvent::TaskComplete {
                timestamp, turn_id, ..
            }
            | ParsedEvent::TurnAborted {
                timestamp, turn_id, ..
            } if self.implicit_owner == Some(turn_id.as_str()) => {
                self.finished_at = Some(*timestamp);
            }
            ParsedEvent::TurnContext { .. }
            | ParsedEvent::TaskComplete { .. }
            | ParsedEvent::TurnAborted { .. }
                if thread.counter_turn_id(None) != self.implicit_owner =>
            {
                self.implicit_owner = None;
            }
            _ => {}
        }
    }

    /// Return the owner if the entire counter is covered. When a counter
    /// spans two proven requests, advance just the native part of its baseline
    /// and leave the new legacy request to normal delta accounting.
    pub(super) fn reconcile_counter(
        &mut self,
        thread: &mut ThreadBuilder,
        counter: &'a TokenCountEvent,
        timing: &RequestTiming<'_>,
        prefixes: &HashMap<&'a str, usize>,
        index: usize,
    ) -> Option<&'a str> {
        // Quota-only, last-only and repeated samples do not advance usage.
        let total = counter.total_usage?;
        if thread.previous_cumulative == Some(total) {
            return None;
        }
        if let Some(owner) = self.take_owner(thread, counter, total, timing) {
            return Some(owner);
        }
        let owner = thread.counter_turn_id(counter.turn_id.as_deref())?;
        let (&owner, &end) = prefixes.get_key_value(owner)?;
        if index > end {
            return None;
        }
        self.by_turn.remove(owner);
        if let Some(last) = counter.last_usage
            && total.has_valid_breakdown()
            && total.delta_from(thread.previous_cumulative.unwrap_or_default()) == Some(last)
        {
            self.by_turn.insert(owner, Unmatched::Counter(counter));
        }
        Some(owner)
    }

    fn take_owner(
        &mut self,
        thread: &mut ThreadBuilder,
        counter: &TokenCountEvent,
        total: TokenUsage,
        timing: &RequestTiming<'_>,
    ) -> Option<&'a str> {
        let explicit = counter.turn_id.as_deref();
        let owner = explicit.or(self.implicit_owner)?;
        if self.implicit_owner == Some(owner) {
            self.implicit_owner = None;
        } else {
            self.finished_at = None;
        }
        let Unmatched::Native(request) = self.by_turn.remove(owner)? else {
            return None;
        };
        let last = counter.last_usage?;
        if !total.has_valid_breakdown() || !last.has_valid_breakdown() {
            return None;
        }
        if !thread.incomplete_counter_boundary
            && self.unreported_native == request.usage
            && timing.has_output_after_native(request)
            && let Some(baseline) = total.delta_from(last)
            && baseline.delta_from(thread.previous_cumulative.unwrap_or_default())
                == Some(request.usage)
        {
            self.unreported_native = TokenUsage::default();
            thread.previous_cumulative = Some(baseline);
            return None;
        }
        if last != request.usage || total.total_tokens < request.usage.total_tokens {
            return None;
        }
        let owner = request.turn_id.as_str();
        let delta = total.delta_from(thread.previous_cumulative.unwrap_or_default());
        if explicit.is_none() && thread.counter_turn_id(None) != Some(owner) {
            // Ending a nested turn resumes its caller before the final mirror
            // can arrive. Only an adjacent same-flush counter with the exact
            // increment can safely follow the finished turn.
            let finished = self.finished_at?;
            let delay = counter
                .timestamp
                .signed_duration_since(finished)
                .num_milliseconds();
            if !counter.has_explicit_timestamp
                || !request.has_explicit_timestamp
                || request.timestamp > finished
                || !(0..=SAME_FLUSH_MS).contains(&delay)
                || delta != Some(request.usage)
            {
                return None;
            }
        }
        if self.unreported_native != request.usage && delta == Some(self.unreported_native) {
            // A single delayed counter can acknowledge several native requests,
            // including an outer one whose explicit counter has yet to arrive.
            self.by_turn
                .retain(|_, pending| matches!(pending, Unmatched::Counter(_)));
            self.implicit_owner = None;
            self.unreported_native = TokenUsage::default();
        } else {
            self.unreported_native = self
                .unreported_native
                .delta_from(request.usage)
                .unwrap_or_default();
        }
        Some(owner)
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
