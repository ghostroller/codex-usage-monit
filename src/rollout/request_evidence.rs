//! Reconcile source-owned request records with their legacy counter mirrors.
use std::collections::{HashMap, HashSet, VecDeque};

use crate::domain::TokenUsage;
use crate::time::UtcTimestamp;

use super::request_timing::{RequestTiming, same_flush};
use super::{
    NATIVE_USAGE_EVENT_ID_PREFIX, ParsedEvent, ParsedEvents, RequestUsageEvent, RolloutDataset,
    ThreadBuilder, TokenCountEvent, push_replay_warning,
};

struct RequestPrefix<'a> {
    usage: &'a TokenUsage,
    through: TokenUsage,
    index: usize,
}

#[derive(Default)]
struct TurnRequests<'a> {
    requests: HashMap<&'a str, RequestPrefix<'a>>,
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
        // A repeated response can fill in a missing turn total. Its total
        // describes the original prefix, never requests appended since then.
        let prefix = state
            .requests
            .entry(&request.response_id)
            .or_insert_with(|| {
                state.sum.add_assign(request.usage);
                RequestPrefix {
                    usage: &request.usage,
                    through: state.sum,
                    index,
                }
            });
        state.inconsistent |= *prefix.usage != request.usage;
        if let Some(total) = request.turn_usage {
            if total == prefix.through {
                state.covered_through = state.covered_through.max(Some(prefix.index));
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
    Native {
        last: &'a RequestUsageEvent,
        earlier: VecDeque<&'a RequestUsageEvent>,
        sum: TokenUsage,
    },
    Counter(&'a TokenCountEvent),
}

enum FollowingRequest<'a> {
    Mirror(&'a str),
    Separate,
}

/// Explicit counters can arrive out of order across nested turns. Each turn
/// can have a batch of unreported requests or a counter awaiting its request.
#[derive(Default)]
pub(super) struct PendingMirror<'a> {
    by_turn: HashMap<&'a str, Unmatched<'a>>,
    // Counters are cumulative across the whole thread, including callers.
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
                // Pair a preceding counter once, so a later equal-sized
                // legacy request cannot be mistaken for another copy.
                let (mut sum, earlier) = match self.by_turn.remove(owner) {
                    Some(Unmatched::Counter(counter))
                        if counter.last_usage == Some(request.usage) =>
                    {
                        self.implicit_owner = None;
                        return;
                    }
                    Some(Unmatched::Native {
                        last,
                        mut earlier,
                        sum,
                    }) => {
                        earlier.push_back(last);
                        (sum, earlier)
                    }
                    _ => (TokenUsage::default(), VecDeque::new()),
                };
                sum.add_assign(request.usage);
                self.unreported_native.add_assign(request.usage);
                self.by_turn.insert(
                    owner,
                    Unmatched::Native {
                        last: request,
                        earlier,
                        sum,
                    },
                );
                self.implicit_owner = Some(owner);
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
    /// spans several requests, advance just the native part of its baseline
    /// and leave the new legacy request to normal delta accounting.
    pub(super) fn reconcile_counter(
        &mut self,
        thread: &mut ThreadBuilder,
        counter: &'a TokenCountEvent,
        timing: &RequestTiming<'_>,
        prefixes: &HashMap<&'a str, usize>,
        index: usize,
        following: impl Iterator<Item = &'a ParsedEvent>,
    ) -> Option<&'a str> {
        // Quota-only, last-only and repeated samples do not advance usage.
        let total = counter.total_usage?;
        if thread.previous_cumulative == Some(total) {
            return None;
        }
        // A thread counter can acknowledge earlier native requests and also
        // precede the last one. Check this before consuming a same-sized older
        // request or splitting the last increment into a legacy call.
        if !thread.incomplete_counter_boundary
            && let Some(last) = counter.last_usage
            && !last.is_zero()
            && last.has_valid_breakdown()
            && total.has_valid_breakdown()
            && let Some(baseline) = total.delta_from(last)
            && baseline.delta_from(thread.previous_cumulative.unwrap_or_default())
                == Some(self.unreported_native)
            && let Some(owner) = thread.counter_turn_id(counter.turn_id.as_deref())
        {
            // A zero pending sum is possible after a legacy-only prefix.
            // The last increment can still be a mirror of the next request.
            let separate = match self.following_request(thread, owner, counter, timing, following) {
                Some(FollowingRequest::Mirror(next)) => {
                    self.acknowledge_native();
                    self.by_turn.insert(next, Unmatched::Counter(counter));
                    return Some(next);
                }
                Some(FollowingRequest::Separate) => true,
                None => self.has_separate_request(thread, owner, counter, timing),
            };
            if separate {
                self.acknowledge_native();
                thread.previous_cumulative = Some(baseline);
                // A complete native prefix can independently establish
                // coverage even outside the same-flush pairing window.
            }
        }
        if let Some(owner) = self.take_owner(thread, counter, total) {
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

    fn following_request(
        &self,
        thread: &ThreadBuilder,
        owner: &str,
        counter: &TokenCountEvent,
        timing: &RequestTiming<'_>,
        mut following: impl Iterator<Item = &'a ParsedEvent>,
    ) -> Option<FollowingRequest<'a>> {
        // Quota updates can repeat the same counter. They are still replayed
        // for their rate limits, but cannot introduce another usage increment.
        let ParsedEvent::RequestUsage(next) = following.find(|event| {
            !matches!(event, ParsedEvent::TokenCount(sample)
                if (sample.total_usage.is_none() && sample.last_usage.is_none() && sample.rate_limits.is_some())
                || (sample.total_usage == counter.total_usage
                    && sample.last_usage == counter.last_usage
                    && thread.counter_turn_id(sample.turn_id.as_deref()) == Some(owner)))
        })?
        else {
            return None;
        };
        if counter.last_usage != Some(next.usage)
            || next.turn_id != owner
            || !counter.has_explicit_timestamp
            || !next.has_explicit_timestamp
            || !same_flush(counter.timestamp, next.timestamp)
            || timing.has_seen_response(&next.response_id)
        {
            return None;
        }
        // Another turn's usage can mask a missing call in the thread total.
        // Use the previous reported turn total or its visible prefix.
        let reported = match self.by_turn.get(owner) {
            Some(Unmatched::Native { last, .. }) => last.turn_usage,
            _ => None,
        };
        let before = reported.unwrap_or(thread.turns.get(owner)?.token_usage);
        if let Some(after) = next
            .turn_usage
            .or_else(|| subsequent_turn_total(next, counter, timing, following))
            && (counter.total_usage?.delta_from(after).is_none()
                || after.delta_from(before) != Some(next.usage))
        {
            return Some(FollowingRequest::Separate);
        }
        Some(FollowingRequest::Mirror(next.turn_id.as_str()))
    }

    fn has_separate_request(
        &self,
        thread: &ThreadBuilder,
        owner: &str,
        counter: &TokenCountEvent,
        timing: &RequestTiming<'_>,
    ) -> bool {
        let mut known = TokenUsage::default();
        if let Some(pending) = self.by_turn.get(owner) {
            let Unmatched::Native { last, sum, .. } = pending else {
                return false;
            };
            if !timing.has_output_after_native(last) {
                return false;
            }
            known = *sum;
            if known == self.unreported_native {
                return true;
            }
        }
        // A newly active inner turn cannot own its caller's native record.
        // An ended turn or an unrelated context is not such a caller.
        let Some((current, callers)) = thread.active_turn_ids.split_last() else {
            return false;
        };
        if current != owner || !timing.is_current_task(owner) || !counter.has_explicit_timestamp {
            return false;
        }
        for caller in callers {
            if let Some(Unmatched::Native { last, sum, .. }) = self.by_turn.get(caller.as_str())
                && last.has_explicit_timestamp
                && last.timestamp <= counter.timestamp
            {
                known.add_assign(*sum);
            }
        }
        !known.is_zero() && known == self.unreported_native
    }

    fn acknowledge_native(&mut self) {
        self.by_turn
            .retain(|_, pending| matches!(pending, Unmatched::Counter(_)));
        self.implicit_owner = None;
        self.unreported_native = TokenUsage::default();
    }

    fn take_owner(
        &mut self,
        thread: &ThreadBuilder,
        counter: &TokenCountEvent,
        total: TokenUsage,
    ) -> Option<&'a str> {
        let explicit = counter.turn_id.as_deref();
        let owner = explicit.or(self.implicit_owner)?;
        let delta = total.delta_from(thread.previous_cumulative.unwrap_or_default());
        // A delayed counter may acknowledge only the oldest requests in a
        // batch. Keep the rest associated with the turn that produced them.
        if thread.counter_turn_id(explicit) == Some(owner)
            && let Some(delta) = delta
            && total.has_valid_breakdown()
            && let Some(reported) = counter.last_usage
            && let Some(Unmatched::Native { last, earlier, sum }) = self.by_turn.get_mut(owner)
            && let Some(count) = covered_batch_prefix(earlier, delta, reported)
        {
            earlier.drain(..count);
            *sum = sum.delta_from(delta).unwrap_or_default();
            self.unreported_native = self.unreported_native.delta_from(delta).unwrap_or_default();
            return Some(last.turn_id.as_str());
        }
        if self.implicit_owner == Some(owner) {
            self.implicit_owner = None;
        } else {
            self.finished_at = None;
        }
        let Unmatched::Native { last: request, .. } = self.by_turn.remove(owner)? else {
            return None;
        };
        let last = counter.last_usage?;
        if !total.has_valid_breakdown() || !last.has_valid_breakdown() {
            return None;
        }
        if last != request.usage || total.total_tokens < request.usage.total_tokens {
            return None;
        }
        let owner = request.turn_id.as_str();
        if explicit.is_none() && thread.counter_turn_id(None) != Some(owner) {
            // Ending a nested turn resumes its caller before the final mirror
            // can arrive. Only an adjacent same-flush counter with the exact
            // increment can safely follow the finished turn.
            let finished = self.finished_at?;
            if !counter.has_explicit_timestamp
                || !request.has_explicit_timestamp
                || request.timestamp > finished
                || !same_flush(finished, counter.timestamp)
                || delta != Some(request.usage)
            {
                return None;
            }
        }
        if self.unreported_native != request.usage && delta == Some(self.unreported_native) {
            // A single delayed counter can acknowledge several native requests,
            // including an outer one whose explicit counter has yet to arrive.
            self.acknowledge_native();
        } else {
            self.unreported_native = self
                .unreported_native
                .delta_from(request.usage)
                .unwrap_or_default();
        }
        Some(owner)
    }
}

fn covered_batch_prefix(
    earlier: &VecDeque<&RequestUsageEvent>,
    mut delta: TokenUsage,
    last: TokenUsage,
) -> Option<usize> {
    for (index, request) in earlier.iter().enumerate() {
        delta = delta.delta_from(request.usage)?;
        if delta.is_zero() {
            return (last == request.usage).then_some(index + 1);
        }
    }
    None
}

// A later turn total can disprove an otherwise plausible mirror. Subtract
// only distinct native requests since the candidate. Stop at the next new
// counter so a legacy increment cannot be moved back across a later request.
// The caller already bounds this iterator to the visible replay segment.
fn subsequent_turn_total<'a>(
    candidate: &RequestUsageEvent,
    counter: &TokenCountEvent,
    timing: &RequestTiming<'_>,
    following: impl Iterator<Item = &'a ParsedEvent>,
) -> Option<TokenUsage> {
    let mut through_response = HashMap::new();
    let mut additional = TokenUsage::default();
    for event in following {
        match event {
            ParsedEvent::RequestUsage(request) if request.turn_id == candidate.turn_id => {
                if timing.has_seen_response(&request.response_id) {
                    continue;
                }
                // A duplicate may supply its cumulative after newer requests.
                // The cumulative describes the first occurrence of this ID.
                let through = through_response
                    .entry(request.response_id.as_str())
                    .or_insert_with(|| {
                        if request.response_id == candidate.response_id {
                            return TokenUsage::default();
                        }
                        additional.add_assign(request.usage);
                        additional
                    });
                if let Some(total) = request.turn_usage {
                    return total.delta_from(*through);
                }
            }
            ParsedEvent::TokenCount(sample)
                if sample.total_usage.is_some() && sample.total_usage != counter.total_usage =>
            {
                break;
            }
            ParsedEvent::SessionMeta { .. } | ParsedEvent::ForeignCounterBaseline { .. } => break,
            _ => {}
        }
    }
    None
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
