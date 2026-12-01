use super::{config, timestamp, usage, write_jsonl};
use codex_usage_monit::domain::EstimatedOutputSpeed;
use codex_usage_monit::rollout::scan_rollouts;
use codex_usage_monit::time::{Duration, UtcTimestamp};
use serde_json::{Value, json};
use std::sync::OnceLock;
use tempfile::TempDir;

fn at(ms: i64) -> UtcTimestamp {
    static START: OnceLock<UtcTimestamp> = OnceLock::new();
    *START.get_or_init(UtcTimestamp::now) + Duration::milliseconds(ms)
}

fn row(ms: i64, kind: &str, payload: Value) -> Value {
    json!({"timestamp":timestamp(at(ms)), "type":kind, "payload":payload})
}

fn task(ms: i64, kind: &str, turn: &str) -> Value {
    row(ms, "event_msg", json!({"type":kind,"turn_id":turn}))
}

fn request(ms: i64, response: &str, output: u64) -> Value {
    turn_request(ms, "outer", response, output)
}

fn turn_request(ms: i64, turn: &str, response: &str, output: u64) -> Value {
    row(
        ms,
        "token_usage_record",
        json!({"thread_id":"owner","turn_id":turn,
        "response_id":response,"usage":usage(100, 0, output, 0, output + 100)}),
    )
}

fn output(ms: i64) -> Value {
    row(
        ms,
        "response_item",
        json!({"type":"function_call_output","turn_id":"outer","call_id":"call"}),
    )
}

fn speed(rows: Vec<Value>, redacted: bool) -> Option<EstimatedOutputSpeed> {
    let mut records = vec![
        row(0, "session_meta", json!({"id":"owner"})),
        task(0, "task_started", "outer"),
        row(
            0,
            "turn_context",
            json!({"turn_id":"outer","model":"fixture"}),
        ),
    ];
    records.extend(rows);
    records.push(task(60_000, "task_complete", "outer"));
    speed_in_turn(&records, "outer", redacted)
}

fn speed_in_turn(records: &[Value], turn_id: &str, redacted: bool) -> Option<EstimatedOutputSpeed> {
    let dir = TempDir::new().unwrap();
    write_jsonl(
        &dir.path().join("sessions/rollout-request.jsonl"),
        records,
        false,
    );
    let mut cfg = config(dir.path());
    cfg.redact_content = redacted;
    let dataset = scan_rollouts(&cfg, at(60_000)).unwrap();
    dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == turn_id)
        .unwrap()
        .estimated_output_speed
}

#[test]
fn equivalent_user_input_forms_anchor_the_request_even_when_redacted() {
    let event = |ms| {
        row(
            ms,
            "event_msg",
            json!({"type":"user_message","turn_id":"outer","message":"Continue"}),
        )
    };
    let response = |ms| {
        row(
            ms,
            "response_item",
            json!({"type":"message","role":"user","turn_id":"outer","content":[{"type":"input_text","text":"Continue"}]}),
        )
    };
    let item = |ms| {
        row(
            ms,
            "event_msg",
            json!({"type":"item_completed","turn_id":"outer","item":{"type":"UserMessage","id":"input","content":[{"type":"text","text":"Continue"}]}}),
        )
    };
    for redact in [false, true] {
        for mut forms in [
            vec![event(30_000)],
            vec![response(30_000)],
            vec![item(30_000)],
            vec![response(30_000), event(30_015), item(30_025)],
            vec![event(30_000), response(30_010)],
        ] {
            forms.push(request(32_000, "one", 400));
            let estimate = speed(forms, redact).unwrap();
            assert_eq!((estimate.duration_ms, estimate.request_count), (2_000, 1));
        }
    }
}

#[test]
fn compaction_requires_a_fresh_anchor_for_the_next_request() {
    for barrier in [
        row(11_000, "compacted", json!({"window_number":1})),
        row(
            11_000,
            "event_msg",
            json!({"type":"item_completed","turn_id":"outer","item":{"type":"ContextCompaction"}}),
        ),
    ] {
        let estimate = speed(
            vec![
                output(1_000),
                barrier,
                request(13_000, "uncertain", 600),
                output(14_000),
                request(16_000, "certain", 400),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            (
                estimate.output_tokens,
                estimate.duration_ms,
                estimate.request_count
            ),
            (400, 2_000, 1)
        );
    }
}

#[test]
fn outer_turn_resumes_only_after_fresh_input_on_nested_finish_or_abort() {
    for end in ["task_complete", "turn_aborted"] {
        let estimate = speed(
            vec![
                task(1_000, "task_started", "inner"),
                task(2_000, end, "inner"),
                request(3_000, "unanchored", 600),
                output(4_000),
                request(6_000, "anchored", 400),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            (
                estimate.output_tokens,
                estimate.duration_ms,
                estimate.request_count
            ),
            (400, 2_000, 1)
        );
    }
}

#[test]
fn nested_finish_preserves_whether_the_outer_turn_had_a_task_start() {
    for explicit_start in [false, true] {
        let mut rows = vec![row(0, "session_meta", json!({"id":"owner"}))];
        if explicit_start {
            rows.push(task(0, "task_started", "outer"));
        }
        rows.extend([
            row(0, "turn_context", json!({"turn_id":"outer"})),
            task(1_000, "task_started", "inner"),
            task(2_000, "task_complete", "inner"),
            row(3_000, "turn_context", json!({"turn_id":"next"})),
            turn_request(5_000, "next", "next-request", 400),
        ]);
        let speed = speed_in_turn(&rows, "next", false);
        assert_eq!(
            speed.map(|speed| speed.duration_ms),
            (!explicit_start).then_some(2_000)
        );
    }
}

#[test]
fn nested_unscoped_user_input_cannot_time_an_inner_request() {
    let outer_input = json!({"type":"message","role":"user","turn_id":"outer",
        "content":[{"type":"input_text","text":"Outer prompt"}]});
    let forms = [
        row(
            1_010,
            "event_msg",
            json!({"type":"user_message","message":"Outer prompt"}),
        ),
        row(
            1_010,
            "response_item",
            json!({"type":"message","role":"user",
            "content":[{"type":"input_text","text":"Outer prompt"}]}),
        ),
        row(
            1_010,
            "event_msg",
            json!({"type":"item_completed",
            "item":{"type":"UserMessage","content":[{"type":"text","text":"Outer prompt"}]}}),
        ),
    ];
    for redacted in [true, false] {
        for input in &forms {
            let rows = [
                row(0, "session_meta", json!({"id":"owner"})),
                task(0, "task_started", "outer"),
                row(1_000, "response_item", outer_input.clone()),
                task(1_005, "task_started", "inner"),
                input.clone(),
                turn_request(3_010, "inner", "unanchored", 600),
                row(
                    4_000,
                    "event_msg",
                    json!({"type":"user_message","turn_id":"inner","message":"Inner prompt"}),
                ),
                turn_request(6_000, "inner", "anchored", 400),
            ];
            let speed = speed_in_turn(&rows, "inner", redacted).unwrap();
            assert_eq!(
                (speed.output_tokens, speed.duration_ms, speed.request_count),
                (400, 2_000, 1)
            );
        }
    }
}

#[test]
fn nested_counter_mirrors_use_the_same_turn_as_replayed_usage() {
    let first = usage(100, 0, 300, 0, 400);
    let second = usage(100, 0, 400, 0, 500);
    let counter = |ms, total: &Value, last: &Value| {
        row(
            ms,
            "event_msg",
            json!({"type":"token_count","info":{"total_token_usage":total,"last_token_usage":last}}),
        )
    };
    for end in ["task_complete", "turn_aborted"] {
        let dir = TempDir::new().unwrap();
        let mut rows = vec![
            row(0, "session_meta", json!({"id":"owner"})),
            task(0, "task_started", "outer"),
            task(1_000, "task_started", "inner"),
            turn_request(2_000, "inner", "inner-request", 300),
        ];
        if end == "turn_aborted" {
            // Refreshing an already active outer context keeps inner on top.
            rows.push(row(2_001, "turn_context", json!({"turn_id":"outer"})));
        }
        rows.extend([
            counter(2_005, &first, &first),
            task(2_200, end, "inner"),
            turn_request(4_000, "outer", "outer-request", 400),
            counter(4_005, &usage(200, 0, 700, 0, 900), &second),
            task(5_000, "task_complete", "outer"),
        ]);
        write_jsonl(
            &dir.path().join("sessions/rollout-request.jsonl"),
            &rows,
            false,
        );
        let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
        assert_eq!(dataset.calls.len(), 2);
        for (turn, expected_output) in [("inner", 300), ("outer", 400)] {
            let turn = dataset
                .turns
                .iter()
                .find(|row| row.turn_id == turn)
                .unwrap();
            assert_eq!(turn.token_usage.output_tokens, expected_output);
        }
    }
}

#[test]
fn previous_cumulative_repeat_keeps_the_next_native_request_window() {
    let counter = |ms, total, last| {
        row(
            ms,
            "event_msg",
            json!({"type":"token_count","info":{
        "total_token_usage":total,"last_token_usage":last}}),
        )
    };
    let first = usage(100, 0, 400, 0, 500);
    let run = |last_counter| {
        speed(
            vec![
                request(2_000, "first", 400),
                counter(2_000, &first, &first),
                output(10_000),
                request(12_000, "second", 600),
                last_counter,
            ],
            false,
        )
        .unwrap()
    };
    let duplicate = run(counter(12_040, &first, &first));
    assert_eq!(
        (
            duplicate.request_count,
            duplicate.output_tokens,
            duplicate.duration_ms
        ),
        (2, 1_000, 4_000)
    );
    let conflict = run(counter(
        12_040,
        &usage(200, 0, 1_100, 0, 1_300),
        &usage(100, 0, 700, 0, 800),
    ));
    assert_eq!((conflict.request_count, conflict.output_tokens), (1, 400));
}

#[test]
fn foreign_milestones_and_other_turn_metadata_do_not_retime_the_owner() {
    for spelling in [
        "internal_chat_message_metadata_passthrough",
        "internalChatMessageMetadataPassthrough",
    ] {
        for (thread, turn) in [("other", "outer"), ("owner", "other")] {
            let mut tool = json!({"type":"function_call_output","call_id":"tool"});
            tool[spelling] = json!({"threadId":thread,"turnId":turn});
            let estimate = speed(
                vec![
                    row(4_000, "response_item", tool),
                    row(
                        4_500,
                        "event_msg",
                        json!({"type":"item_completed","threadId":"other","turnId":"outer",
                    "item":{"type":"FunctionCallOutput"}}),
                    ),
                    request(6_000, "one", 600),
                ],
                false,
            )
            .unwrap();
            assert_eq!(estimate.duration_ms, 6_000);
        }
    }
}

#[test]
fn copied_parent_start_cannot_claim_a_child_even_within_timestamp_tolerance() {
    let parent = "019a0edf-0000-7000-8000-000000000000";
    let parent_turn = "019a0edf-ffff-7000-8000-000000000000";
    let child = "019a0ee0-0000-7000-8000-000000000000";
    let child_turn = "019a0ee0-0001-7000-8000-000000000000";
    for explicit_owner in [false, true] {
        let dir = TempDir::new().unwrap();
        let mut start =
            json!({"type":"task_started","turn_id":parent_turn,"started_at":timestamp(at(0))});
        if explicit_owner {
            start["threadId"] = json!(parent);
        }
        let parent_usage = usage(100, 0, 400, 0, 500);
        let total = usage(200, 0, 600, 0, 800);
        let mut parent_count = row(
            100,
            "event_msg",
            json!({"type":"token_count","thread_id":parent,"info":{
            "total_token_usage":parent_usage,"last_token_usage":parent_usage}}),
        );
        if !explicit_owner {
            parent_count["payload"]
                .as_object_mut()
                .unwrap()
                .remove("thread_id");
        }
        let shared = [
            row(0, "event_msg", start),
            parent_count,
            task(200, "task_complete", parent_turn),
        ];
        let mut parent_rows = vec![row(0, "session_meta", json!({"id":parent}))];
        parent_rows.extend(shared.iter().cloned());
        let mut child_rows = vec![row(
            1_000,
            "session_meta",
            json!({"id":child,"timestamp":timestamp(at(1_000)),
            "source":{"subagent":{"thread_spawn":{"parent_thread_id":parent}}}}),
        )];
        child_rows.extend(shared);
        child_rows.extend([
            task(1_100, "task_started", child_turn),
            row(
                4_000,
                "event_msg",
                json!({"type":"token_count","info":{"total_token_usage":total}}),
            ),
            task(5_000, "task_complete", child_turn),
        ]);
        let sessions = dir.path().join("sessions");
        write_jsonl(&sessions.join("rollout-parent.jsonl"), &parent_rows, false);
        write_jsonl(&sessions.join("rollout-child.jsonl"), &child_rows, false);
        let dataset = scan_rollouts(&config(dir.path()), at(10_000)).unwrap();
        assert_eq!(dataset.turns.len(), 2);
        let child = dataset
            .tasks
            .iter()
            .find(|task| task.thread_id == child)
            .unwrap();
        assert_eq!(child.token_usage.output_tokens, 200);
        assert_eq!(dataset.calls.len(), 2);
    }
}
