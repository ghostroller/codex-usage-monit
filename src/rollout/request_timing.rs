//! Estimate completed request windows from local rollout milestones.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::domain::{AgentInteraction, EstimatedOutputSpeed, TokenUsage, UsageCall};
use crate::time::UtcTimestamp;

use super::parsed_events::ParsedEvents;
use super::{
    NATIVE_USAGE_EVENT_ID_PREFIX, ParsedEvent, RequestUsageEvent, ThreadBuilder,
    nonempty_string_field_in,
};

mod tree;

const MIN_OUTPUT_TOKENS: u64 = 200;
const MIN_DURATION_MS: u64 = 1_000;
const MAX_TOKENS_PER_SECOND: u128 = 10_000;
pub(super) const SAME_FLUSH_MS: i64 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum TimingEvidenceKind {
    Input,
    UserInput(UserInputSource),
    ToolOutput,
    ModelOutput,
    Gap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum UserInputSource {
    EventMessage,
    ResponseItem,
    CompletedItem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RequestWindow {
    started_at: UtcTimestamp,
    ended_at: UtcTimestamp,
}

impl RequestWindow {
    fn duration_ms(self) -> Option<u64> {
        self.ended_at
            .signed_duration_since(self.started_at)
            .num_milliseconds()
            .try_into()
            .ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RequestTimingEvidence {
    Window(RequestWindow),
    Conflict,
}

pub(super) fn insert_evidence(
    evidence: &mut Arc<HashMap<String, RequestTimingEvidence>>,
    usage_event_id: String,
    value: RequestTimingEvidence,
) {
    Arc::make_mut(evidence)
        .entry(usage_event_id)
        .and_modify(|previous| {
            if *previous != value {
                *previous = RequestTimingEvidence::Conflict;
            }
        })
        .or_insert(value);
}

#[derive(Default)]
pub(super) struct RequestTiming<'a> {
    turn_id: Option<String>,
    open_task_starts: HashSet<&'a str>,
    ready_at: Option<UtcTimestamp>,
    last_user_input: Option<(UserInputSource, UtcTimestamp)>,
    started_at: Option<UtcTimestamp>,
    last_model_output: Option<UtcTimestamp>,
    tool_output_after_model: Option<UtcTimestamp>,
    last_terminal_at: Option<UtcTimestamp>,
    pending_mirror: Option<(&'a str, UtcTimestamp, TokenUsage)>,
    seen_native: HashSet<&'a str>,
}

impl<'a> RequestTiming<'a> {
    pub(super) fn reset_turns(&mut self) {
        self.open_task_starts.clear();
        self.set_turn(None);
    }

    fn set_turn(&mut self, turn_id: Option<&str>) {
        self.turn_id = turn_id.map(str::to_owned);
        self.last_terminal_at = None;
        self.clear_request();
    }

    pub(super) fn start_turn(&mut self, turn_id: &'a str) {
        self.set_turn(Some(turn_id));
        self.open_task_starts.insert(turn_id);
    }

    pub(super) fn finish_turn(&mut self, turn_id: &str, resumed: Option<&str>) {
        self.open_task_starts.remove(turn_id);
        if self.turn_id.as_deref() == Some(turn_id) {
            self.set_turn(resumed);
        }
    }

    pub(super) fn context(&mut self, turn_id: Option<&'a str>, at: Option<UtcTimestamp>) {
        if self.turn_id.as_deref() != turn_id {
            if self
                .turn_id
                .as_deref()
                .is_some_and(|id| self.open_task_starts.contains(id))
            {
                return;
            }
            self.set_turn(turn_id);
        }
        self.observe(turn_id, TimingEvidenceKind::Input, at);
    }

    pub(super) fn observe(
        &mut self,
        turn_id: Option<&str>,
        kind: TimingEvidenceKind,
        at: Option<UtcTimestamp>,
    ) {
        if self.turn_id.is_none() || turn_id.is_some_and(|id| self.turn_id.as_deref() != Some(id)) {
            return;
        }
        let Some(at) = at.filter(|_| kind != TimingEvidenceKind::Gap) else {
            self.clear_request();
            return;
        };
        if self.last_terminal_at.is_some_and(|end| at < end)
            || self.ready_at.is_some_and(|ready| at < ready)
            || self.last_model_output.is_some_and(|last| at < last)
        {
            self.clear_request();
            return;
        }
        let previous_input = self.last_user_input.take();
        match kind {
            TimingEvidenceKind::Input => self.ready_at = Some(at),
            TimingEvidenceKind::UserInput(source) => {
                // Several wire forms can describe one input in the same flush.
                // Keep its first timestamp without caching message content.
                let anchor = previous_input
                    .filter(|(previous_source, first)| {
                        *previous_source != source
                            && at.signed_duration_since(*first).num_milliseconds() <= SAME_FLUSH_MS
                    })
                    .map_or(at, |(_, first)| first);
                self.last_user_input = Some((source, anchor));
                self.ready_at = Some(anchor);
            }
            TimingEvidenceKind::ToolOutput => {
                self.ready_at = Some(at);
                if self.last_model_output.is_some() {
                    self.tool_output_after_model = Some(at);
                }
            }
            TimingEvidenceKind::ModelOutput => {
                // Older rollouts may append model items immediately after their
                // token counter. Reloading that output must not anchor a new request.
                if self.last_terminal_at.is_some_and(|end| {
                    at.signed_duration_since(end).num_milliseconds() <= SAME_FLUSH_MS
                }) && self.ready_at.is_none()
                {
                    return;
                }
                self.started_at = self.started_at.or(self.ready_at);
                self.last_model_output = Some(at);
                self.tool_output_after_model = None;
            }
            TimingEvidenceKind::Gap => unreachable!("gaps handled before timestamped evidence"),
        }
    }

    pub(super) fn native(
        &mut self,
        turn_id: &'a str,
        response_id: &'a str,
        usage: TokenUsage,
        at: Option<UtcTimestamp>,
    ) -> Option<RequestWindow> {
        if !self.seen_native.insert(response_id) {
            return None;
        }
        if self.turn_id.as_deref() != Some(turn_id) {
            return None;
        }
        let window = self.finish_request(at, false);
        self.pending_mirror = at.map(|at| (response_id, at, usage));
        window
    }

    pub(super) fn has_seen_response(&self, response_id: &str) -> bool {
        self.seen_native.contains(response_id)
    }

    pub(super) fn is_current_task(&self, turn_id: &str) -> bool {
        self.turn_id.as_deref() == Some(turn_id) && self.open_task_starts.contains(turn_id)
    }

    /// A tool result alone can precede a delayed mirror. A fresh input followed
    /// by model output establishes that another request has actually started.
    pub(super) fn has_output_after_native(&self, request: &RequestUsageEvent) -> bool {
        self.turn_id.as_deref() == Some(request.turn_id.as_str())
            && self.pending_mirror.is_some_and(|(id, completed, _)| {
                id == request.response_id && self.started_at.is_some_and(|start| start >= completed)
            })
    }

    pub(super) fn conflicting_mirror(
        &self,
        owner: Option<&str>,
        at: Option<UtcTimestamp>,
        total: Option<TokenUsage>,
        last: Option<TokenUsage>,
    ) -> Option<&'a str> {
        let (response_id, completed_at, usage) = self.pending_mirror?;
        let delay = at?.signed_duration_since(completed_at).num_milliseconds();
        // A nonzero counter written in the same flush with different usage
        // cannot independently establish a separate >=1s request.
        (owner.is_none_or(|id| self.turn_id.as_deref() == Some(id))
            && self.ready_at.is_none()
            && (0..=SAME_FLUSH_MS).contains(&delay)
            && total.is_some_and(|total| total.has_valid_breakdown())
            && last
                .is_some_and(|last| last.has_valid_breakdown() && !last.is_zero() && last != usage))
        .then_some(response_id)
    }

    pub(super) fn legacy(
        &mut self,
        at: Option<UtcTimestamp>,
        turn_id: Option<&str>,
    ) -> Option<RequestWindow> {
        // An interleaved counter cannot close another turn's open request.
        if self.turn_id.is_none() || self.turn_id.as_deref() != turn_id {
            return None;
        }
        self.finish_request(at, true)
    }

    fn clear_request(&mut self) {
        self.ready_at = None;
        self.last_user_input = None;
        self.started_at = None;
        self.last_model_output = None;
        self.tool_output_after_model = None;
        self.pending_mirror = None;
    }

    fn finish_request(
        &mut self,
        at: Option<UtcTimestamp>,
        legacy_counter: bool,
    ) -> Option<RequestWindow> {
        let start = self.started_at.or(self.ready_at);
        let model_end = self.last_model_output;
        let tool_output = self.tool_output_after_model;
        self.clear_request();
        let end = at?;
        if self.last_terminal_at.is_some_and(|last| end < last)
            || model_end.is_some_and(|last| end < last)
        {
            return None;
        }
        self.last_terminal_at = Some(end);
        let estimated_end = if let Some(tool) = tool_output.filter(|_| legacy_counter) {
            // Older rollouts sometimes emit token_count after tool execution.
            // Only same-flush writes put the last model output before that wait.
            if tool > end || end.signed_duration_since(tool).num_milliseconds() > SAME_FLUSH_MS {
                return None;
            }
            model_end?
        } else {
            end
        };
        self.ready_at = tool_output.filter(|tool| *tool >= estimated_end && *tool <= end);
        let started_at = start?;
        (started_at < estimated_end).then_some(RequestWindow {
            started_at,
            ended_at: estimated_end,
        })
    }
}

pub(super) fn push_gap(events: &mut ParsedEvents, timestamp: Option<UtcTimestamp>) {
    if timestamp.is_none()
        && matches!(
            events.iter().next_back(),
            None | Some(ParsedEvent::RequestTiming {
                kind: TimingEvidenceKind::Gap,
                timestamp: None,
                turn_id: None,
            })
        )
    {
        return;
    }
    events.push(ParsedEvent::RequestTiming {
        timestamp,
        turn_id: None,
        kind: TimingEvidenceKind::Gap,
    });
}

pub(super) fn response_item(
    payload: &Map<String, Value>,
    timestamp: Option<UtcTimestamp>,
) -> Option<ParsedEvent> {
    let metadata = payload
        .get("internal_chat_message_metadata_passthrough")
        .or_else(|| payload.get("internalChatMessageMetadataPassthrough"))
        .and_then(Value::as_object);
    let turn_id = metadata
        .and_then(|metadata| nonempty_string_field_in(metadata, &["turn_id", "turnId"]))
        .or_else(|| nonempty_string_field_in(payload, &["turn_id", "turnId"]));
    let kind = match payload.get("type").and_then(Value::as_str)? {
        "message" => match payload.get("role").and_then(Value::as_str) {
            Some("user") => TimingEvidenceKind::UserInput(UserInputSource::ResponseItem),
            Some("assistant") => TimingEvidenceKind::ModelOutput,
            _ => return None,
        },
        "function_call_output" | "custom_tool_call_output" | "tool_search_output" => {
            TimingEvidenceKind::ToolOutput
        }
        "reasoning"
        | "function_call"
        | "custom_tool_call"
        | "local_shell_call"
        | "tool_search_call"
        | "web_search_call"
        | "image_generation_call" => TimingEvidenceKind::ModelOutput,
        // A response-item agent_message is model input addressed to an agent.
        // The AgentMessage completion event below is a distinct output item.
        "agent_message" | "compaction" | "context_compaction" => TimingEvidenceKind::Gap,
        _ => return None,
    };
    Some(ParsedEvent::RequestTiming {
        timestamp,
        turn_id: turn_id.map(str::to_owned),
        kind,
    })
}

pub(super) fn completed_item(
    payload: &Map<String, Value>,
    timestamp: Option<UtcTimestamp>,
) -> Option<ParsedEvent> {
    let kind = match payload.get("item")?.get("type")?.as_str()? {
        "UserMessage" | "userMessage" | "user_message" => {
            TimingEvidenceKind::UserInput(UserInputSource::CompletedItem)
        }
        "ContextCompaction" | "contextCompaction" | "context_compaction" => TimingEvidenceKind::Gap,
        "AgentMessage" | "Reasoning" | "agentMessage" | "reasoning" => {
            TimingEvidenceKind::ModelOutput
        }
        "FunctionCallOutput" | "functionCallOutput" => TimingEvidenceKind::ToolOutput,
        _ => return None,
    };
    Some(ParsedEvent::RequestTiming {
        timestamp,
        turn_id: nonempty_string_field_in(payload, &["turn_id", "turnId"]).map(str::to_owned),
        kind,
    })
}

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Estimates {
    pub(super) by_turn: HashMap<(String, String), EstimatedOutputSpeed>,
    pub(super) turns_with_subagents: HashMap<(String, String), EstimatedOutputSpeed>,
    pub(super) with_subagents: HashMap<String, EstimatedOutputSpeed>,
}

type TurnKey<'a> = (&'a str, &'a str);

pub(super) fn aggregate(
    calls: &[UsageCall],
    threads: &HashMap<String, ThreadBuilder>,
    interactions: &[AgentInteraction],
) -> Estimates {
    // Parallel or duplicated file segments can expose a native request and a
    // legacy replica without sharing the same identity. A native completion
    // inside the fallback window makes that fallback attribution ambiguous.
    let mut native_terminals = HashMap::<(&str, &str), Vec<UtcTimestamp>>::new();
    for call in calls {
        let Some(turn_id) = call.turn_id.as_deref() else {
            continue;
        };
        if call
            .usage_event_id
            .as_deref()
            .is_some_and(|id| id.starts_with(NATIVE_USAGE_EVENT_ID_PREFIX))
        {
            native_terminals
                .entry((&call.thread_id, turn_id))
                .or_default()
                .push(call.timestamp);
        }
    }
    for terminals in native_terminals.values_mut() {
        terminals.sort_unstable();
    }

    let mut samples = HashMap::<(&str, &str), Vec<Sample>>::new();
    let mut seen = HashSet::new();
    for call in calls {
        let Some((turn_id, id)) = call.turn_id.as_deref().zip(call.usage_event_id.as_deref())
        else {
            continue;
        };
        let key = (call.thread_id.as_str(), turn_id);
        let Some(RequestTimingEvidence::Window(window)) = threads
            .get(&call.thread_id)
            .and_then(|thread| thread.request_timing.get(id))
        else {
            continue;
        };
        if !id.starts_with(NATIVE_USAGE_EVENT_ID_PREFIX)
            && native_terminals.get(&key).is_some_and(|terminals| {
                terminals
                    .get(terminals.partition_point(|at| *at <= window.started_at))
                    .is_some_and(|at| *at <= call.timestamp)
            })
        {
            continue;
        }
        let output = call.tokens.output_tokens;
        let Some(duration) = window.duration_ms() else {
            continue;
        };
        if !call.request_usage_exact
            || output < MIN_OUTPUT_TOKENS
            || duration < MIN_DURATION_MS
            || u128::from(output) * 1_000 > MAX_TOKENS_PER_SECOND * u128::from(duration)
            || !seen.insert(id)
        {
            continue;
        }
        samples.entry(key).or_default().push(Sample {
            window: *window,
            output_tokens: output,
            duration_ms: duration,
        });
    }
    let mut estimates = Estimates::default();
    let mut accepted_by_thread = HashMap::<&str, Vec<Sample>>::new();
    let mut turn_ranges = HashMap::new();
    for ((thread, turn), mut samples) in samples {
        let accepted = accepted_by_thread.entry(thread).or_default();
        let first = accepted.len();
        retain_non_overlapping(&mut samples, accepted);
        turn_ranges.insert((thread, turn), first..accepted.len());
        let accepted = &accepted[first..];
        let (output, duration) =
            accepted
                .iter()
                .fold((0_u64, 0_u64), |(output, duration), sample| {
                    (
                        output.saturating_add(sample.output_tokens),
                        duration.saturating_add(sample.duration_ms),
                    )
                });
        if let Some(speed) = EstimatedOutputSpeed::new(output, duration, accepted.len() as u64) {
            estimates
                .by_turn
                .insert((thread.to_owned(), turn.to_owned()), speed);
        }
    }
    let parents = tree::local_parents(threads, interactions);
    if !parents.is_empty() {
        let accepted_by_turn = turn_ranges
            .into_iter()
            .map(|(key, range)| (key, &accepted_by_thread[key.0][range]))
            .collect();
        estimates.turns_with_subagents =
            tree::aggregate_turns(threads, &parents, &accepted_by_turn);
        estimates.with_subagents = tree::aggregate_sessions(&parents, &accepted_by_thread);
    }
    estimates
}

#[derive(Clone, Copy)]
struct Sample {
    window: RequestWindow,
    output_tokens: u64,
    duration_ms: u64,
}

fn retain_non_overlapping(samples: &mut [Sample], accepted: &mut Vec<Sample>) {
    samples.sort_unstable_by_key(|sample| sample.window.started_at);
    let mut latest_end = None::<UtcTimestamp>;
    for (index, sample) in samples.iter().enumerate() {
        let overlaps = latest_end.is_some_and(|end| end > sample.window.started_at)
            || samples
                .get(index + 1)
                .is_some_and(|next| next.window.started_at < sample.window.ended_at);
        latest_end = Some(latest_end.map_or(sample.window.ended_at, |end| {
            end.max(sample.window.ended_at)
        }));
        if !overlaps {
            accepted.push(*sample);
        }
    }
}
