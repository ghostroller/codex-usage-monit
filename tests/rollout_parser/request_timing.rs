use super::{config, timestamp, usage, write_jsonl};
use codex_usage_monit::domain::{EstimatedOutputSpeed, RolloutDataset};
use codex_usage_monit::rollout::{RolloutCache, scan_rollouts};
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
fn late_inner_mirror_is_counted_once_after_completion_or_abort() {
    for end in ["task_complete", "turn_aborted"] {
        for owner in [None, Some("inner")] {
            assert_single_mirrored_request(task(2_001, end, "inner"), owner);
        }
    }
}

#[test]
fn quota_only_event_preserves_pending_mirror() {
    for owner in [None, Some("inner")] {
        assert_single_mirrored_request(
            row(
                2_001,
                "event_msg",
                json!({"type":"token_count","rate_limits":{
                    "limit_id":"codex","primary":{"used_percent":10,"window_minutes":300}
                }}),
            ),
            owner,
        );
    }
}

fn nested_request() -> Vec<Value> {
    let tokens = usage(100, 0, 300, 0, 400);
    let mut native = turn_request(2_000, "inner", "inner-request", 300);
    native["payload"]["turn_token_usage"] = tokens;
    vec![
        row(0, "session_meta", json!({"id":"owner"})),
        task(0, "task_started", "outer"),
        task(1_000, "task_started", "inner"),
        native,
    ]
}

fn counter(ms: i64, owner: Option<&str>) -> Value {
    let tokens = usage(100, 0, 300, 0, 400);
    let mut payload = json!({"type":"token_count","info":{
        "total_token_usage":tokens,"last_token_usage":tokens
    }});
    if let Some(owner) = owner {
        payload["turn_id"] = json!(owner);
    }
    row(ms, "event_msg", payload)
}

#[test]
fn equal_legacy_request_survives_with_or_without_a_preceding_counter() {
    for (owner, preceding) in [
        (None, true),
        (Some("outer"), true),
        (None, false),
        (Some("outer"), false),
    ] {
        let dir = TempDir::new().unwrap();
        let mut native = request(2_000, "first", 300);
        native["payload"]["turn_token_usage"] = usage(100, 0, 300, 0, 400);
        let mut second = counter(8_001, owner);
        second["payload"]["info"]["total_token_usage"] = usage(200, 0, 600, 0, 800);
        let mut rows = vec![
            row(0, "session_meta", json!({"id":"owner"})),
            task(0, "task_started", "outer"),
            row(0, "turn_context", json!({"turn_id":"outer"})),
        ];
        if preceding {
            rows.push(counter(1_999, owner));
        }
        rows.extend([
            native,
            row(
                2_001,
                "event_msg",
                json!({"type":"token_count","rate_limits":{
                    "limit_id":"codex","primary":{"used_percent":10,"window_minutes":300}
                }}),
            ),
            output(5_000),
            row(
                8_000,
                "response_item",
                json!({"type":"message","role":"assistant","turn_id":"outer"}),
            ),
            second,
        ]);
        write_jsonl(
            &dir.path().join("sessions/rollout-request.jsonl"),
            &rows,
            false,
        );
        let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 800);
        assert_eq!(dataset.calls.len(), 2);
        assert_eq!(dataset.rate_observations.len(), 1);
        let speed = dataset.turns[0].estimated_output_speed.unwrap();
        assert_eq!((speed.request_count, speed.output_tokens), (2, 600));
    }
}

#[test]
fn combined_inner_counter_clears_the_earlier_outer_request_in_either_order() {
    for owner in [Some("inner"), None] {
        for counter_first in [true, false] {
            let dir = TempDir::new().unwrap();
            let mut outer = request(2_000, "first", 300);
            outer["payload"]["turn_token_usage"] = usage(100, 0, 300, 0, 400);
            let mut inner = turn_request(4_001, "inner", "second", 400);
            inner["payload"]["turn_token_usage"] = usage(100, 0, 400, 0, 500);
            let mut combined = counter(if counter_first { 4_000 } else { 4_002 }, owner);
            combined["payload"]["info"]["total_token_usage"] = usage(200, 0, 700, 0, 900);
            combined["payload"]["info"]["last_token_usage"] = usage(100, 0, 400, 0, 500);
            let mut last = counter(8_001, Some("outer"));
            last["payload"]["info"]["total_token_usage"] = usage(300, 0, 1_000, 0, 1_300);
            let mut rows = vec![
                row(0, "session_meta", json!({"id":"owner"})),
                task(0, "task_started", "outer"),
                outer,
                task(2_100, "task_started", "inner"),
            ];
            rows.extend(if counter_first {
                [combined, inner]
            } else {
                [inner, combined]
            });
            rows.extend([
                task(4_003, "task_complete", "inner"),
                output(5_000),
                row(
                    8_000,
                    "response_item",
                    json!({"type":"message","role":"assistant","turn_id":"outer"}),
                ),
                last,
            ]);
            write_jsonl(
                &dir.path().join("sessions/rollout-request.jsonl"),
                &rows,
                false,
            );
            if counter_first {
                let partial = scan_rollouts(&config(dir.path()), at(4_000)).unwrap();
                assert_eq!(partial.tasks[0].token_usage.total_tokens, 900);
                assert_eq!(partial.calls.len(), 2);
                assert_eq!(partial.calls[1].turn_id.as_deref(), Some("inner"));
                assert_eq!(partial.calls[1].tokens.total_tokens, 500);
                assert_eq!(
                    partial.calls[1].timestamp.to_rfc3339_millis_z(),
                    timestamp(at(4_000))
                );
            }
            let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
            assert_eq!(dataset.calls.len(), 3);
            assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1_300);
            assert_eq!(dataset.calls[2].turn_id.as_deref(), Some("outer"));
            assert_eq!(
                dataset.calls[2].timestamp.to_rfc3339_millis_z(),
                timestamp(at(8_001))
            );
        }
    }
}

fn combined_counter_with_new_output(legacy_prefix: bool) -> Vec<Value> {
    let mut rows = vec![
        row(0, "session_meta", json!({"id":"owner"})),
        task(0, "task_started", "outer"),
        row(0, "turn_context", json!({"turn_id":"outer"})),
    ];
    let mut first = request(5_000, "first", 300);
    let mut combined = counter(9_001, Some("outer"));
    if legacy_prefix {
        let mut prefix = counter(2_000, Some("outer"));
        let tokens = usage(100, 0, 400, 0, 500);
        prefix["payload"]["info"] = json!({"total_token_usage":tokens,"last_token_usage":tokens});
        rows.extend([prefix, output(2_500)]);
        first["payload"]["turn_token_usage"] = usage(200, 0, 700, 0, 900);
        combined["payload"]["info"]["total_token_usage"] = usage(300, 0, 1_000, 0, 1_300);
    } else {
        first["payload"]["turn_token_usage"] = usage(100, 0, 300, 0, 400);
        combined["payload"]["info"]["total_token_usage"] = usage(200, 0, 600, 0, 800);
    }
    rows.extend([
        first,
        output(7_000),
        row(
            9_000,
            "response_item",
            json!({"type":"message","role":"assistant","turn_id":"outer"}),
        ),
        combined,
    ]);
    rows
}

#[test]
fn preceding_counter_cannot_hide_an_extra_request_in_a_new_inner_turn() {
    let dir = TempDir::new().unwrap();
    let mut combined = counter(4_000, Some("inner"));
    combined["payload"]["info"]["total_token_usage"] = usage(200, 0, 600, 0, 800);
    let mut inner = turn_request(4_001, "inner", "second", 300);
    inner["payload"]["turn_token_usage"] = usage(200, 0, 600, 0, 800);
    let rows = [
        row(0, "session_meta", json!({"id":"owner"})),
        task(0, "task_started", "outer"),
        request(2_000, "first", 300),
        task(2_100, "task_started", "inner"),
        combined,
        inner,
    ];
    write_jsonl(
        &dir.path().join("sessions/rollout-request.jsonl"),
        &rows,
        false,
    );
    let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
    assert_eq!(dataset.calls.len(), 3);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1_200);
    assert_eq!(dataset.calls[1].turn_id.as_deref(), Some("inner"));
    assert_eq!(dataset.calls[2].turn_id.as_deref(), Some("inner"));
}

#[test]
fn preceding_counter_pairs_with_the_native_suffix_only_when_visible() {
    for legacy_prefix in [false, true] {
        let dir = TempDir::new().unwrap();
        let mut rows = combined_counter_with_new_output(legacy_prefix);
        let mut second = request(9_002, "second", 300);
        if legacy_prefix {
            second["payload"]["turn_token_usage"] = usage(300, 0, 1_000, 0, 1_300);
            let mut repeated = rows.last().unwrap().clone();
            repeated["payload"]["rate_limits"] = json!({
                "limit_id":"codex","primary":{"used_percent":10,"window_minutes":300}
            });
            rows.push(repeated);
        } else {
            rows.push(row(
                9_001,
                "event_msg",
                json!({"type":"token_count","rate_limits":{
                    "limit_id":"codex","primary":{"used_percent":10,"window_minutes":300}
                }}),
            ));
        }
        rows.push(second);
        write_jsonl(
            &dir.path().join("sessions/rollout-request.jsonl"),
            &rows,
            false,
        );
        let mut cache = RolloutCache::new();
        let (calls, total, output) = if legacy_prefix {
            (3, 1_300, 1_000)
        } else {
            (2, 800, 600)
        };
        for (now, last_request) in [(9_001, 9_001), (60_000, 9_002)] {
            let dataset = cache.scan(&config(dir.path()), at(now)).unwrap();
            assert_eq!(dataset.calls.len(), calls);
            assert_eq!(dataset.tasks[0].token_usage.total_tokens, total);
            assert_eq!(dataset.rate_observations.len(), 1);
            assert_eq!(
                dataset
                    .calls
                    .last()
                    .unwrap()
                    .timestamp
                    .to_rfc3339_millis_z(),
                timestamp(at(last_request))
            );
            let speed = dataset.turns[0].estimated_output_speed.unwrap();
            assert_eq!(speed.output_tokens, output);
        }
    }
}

#[test]
fn preceding_counter_keeps_a_distinct_legacy_call_or_repeated_response() {
    let mut distinct = request(9_002, "third", 300);
    distinct["payload"]["turn_token_usage"] = usage(300, 0, 900, 0, 1_200);
    for (next, expected) in [
        (distinct, 1_200),
        (request(11_000, "later", 300), 1_200),
        (request(9_002, "first", 300), 800),
    ] {
        let dir = TempDir::new().unwrap();
        let mut rows = combined_counter_with_new_output(false);
        rows.push(next);
        write_jsonl(
            &dir.path().join("sessions/rollout-request.jsonl"),
            &rows,
            false,
        );
        let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, expected);
        assert_eq!(
            dataset.calls[1].timestamp.to_rfc3339_millis_z(),
            timestamp(at(9_001))
        );
    }
}

fn replay_usage(records: &[Value], now: i64) -> RolloutDataset {
    let dir = TempDir::new().unwrap();
    write_jsonl(
        &dir.path().join("sessions/rollout-replay.jsonl"),
        records,
        false,
    );
    scan_rollouts(&config(dir.path()), at(now)).unwrap()
}

fn cumulative_counter(ms: i64, turn: &str, count: u64) -> Value {
    let mut sample = counter(ms, Some(turn));
    sample["payload"]["info"]["total_token_usage"] =
        usage(100 * count, 0, 300 * count, 0, 400 * count);
    sample
}

#[test]
fn replayed_response_cannot_subtract_usage_from_a_nested_counter() {
    let first = request(1_000, "first", 300);
    let records = [
        row(0, "session_meta", json!({"id":"owner"})),
        task(0, "task_started", "outer"),
        first.clone(),
        counter(1_001, Some("outer")),
        first,
        task(2_000, "task_started", "inner"),
        cumulative_counter(3_000, "inner", 3),
        turn_request(4_000, "inner", "later", 300),
        cumulative_counter(4_001, "inner", 4),
    ];
    let dataset = replay_usage(&records, 5_000);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1_600);
    assert_eq!(dataset.calls.len(), 3);
    assert_eq!(dataset.calls[1].turn_id.as_deref(), Some("inner"));
    assert_eq!(dataset.calls[1].tokens.total_tokens, 800);
}

#[test]
fn later_turn_total_can_disprove_a_tentative_mirror_only_when_visible() {
    for (same_response, extra_legacy) in [(false, true), (true, true), (false, false)] {
        let mut rows = combined_counter_with_new_output(false);
        rows.push(request(9_002, "second", 300));
        let mut proof = request(12_000, if same_response { "second" } else { "third" }, 300);
        let count = 2 + u64::from(!same_response) + u64::from(extra_legacy);
        proof["payload"]["turn_token_usage"] = usage(100 * count, 0, 300 * count, 0, 400 * count);
        rows.extend([output(10_000), proof]);
        if !same_response {
            rows.push(cumulative_counter(12_001, "outer", count));
        }
        let partial = replay_usage(&rows, 11_000);
        assert_eq!(partial.tasks[0].token_usage.total_tokens, 800);
        let final_data = replay_usage(&rows, 13_000);
        assert_eq!(final_data.tasks[0].token_usage.total_tokens, count * 400);
        assert_eq!(final_data.calls.len() as u64, count);
    }
}

#[test]
fn late_response_enrichment_uses_the_original_position_in_its_turn() {
    for (response, through) in [("second", 2), ("third", 3)] {
        for extra in [0, 1] {
            let mut rows = combined_counter_with_new_output(false);
            let mut enriched = request(12_000, response, 300);
            let count = through + extra;
            enriched["payload"]["turn_token_usage"] =
                usage(100 * count, 0, 300 * count, 0, 400 * count);
            rows.extend([
                request(9_002, "second", 300),
                request(10_000, "third", 300),
                request(11_000, "fourth", 300),
                enriched,
            ]);
            let dataset = replay_usage(&rows, 13_000);
            assert_eq!(dataset.tasks[0].token_usage.total_tokens, (4 + extra) * 400);
        }
    }
}

#[test]
fn full_native_prefix_can_establish_coverage_outside_the_flush_window() {
    let mut rows = combined_counter_with_new_output(false);
    let mut second = request(9_200, "second", 300);
    second["payload"]["turn_token_usage"] = usage(200, 0, 600, 0, 800);
    rows.push(second);
    let dataset = replay_usage(&rows, 10_000);
    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 800);
}

#[test]
fn legacy_prefix_and_repeated_implicit_quota_use_the_resolved_counter_owner() {
    for (keep_native, implicit_first, implicit_repeat) in [
        (false, false, false),
        (true, false, true),
        (true, true, false),
    ] {
        let mut rows = combined_counter_with_new_output(true);
        let mut sample = rows.pop().unwrap();
        let mut next = request(9_002, "second", 300);
        let expected = if keep_native {
            next["payload"]["turn_token_usage"] = usage(300, 0, 1_000, 0, 1_300);
            1_300
        } else {
            rows.retain(|r| r["type"] != "token_usage_record");
            sample["payload"]["info"]["total_token_usage"] = usage(200, 0, 700, 0, 900);
            next["payload"]["turn_token_usage"] = usage(200, 0, 700, 0, 900);
            900
        };
        let mut repeated = sample.clone();
        for (record, implicit) in [
            (&mut sample, implicit_first),
            (&mut repeated, implicit_repeat),
        ] {
            if implicit {
                record["payload"].as_object_mut().unwrap().remove("turn_id");
            }
        }
        repeated["payload"]["rate_limits"] =
            json!({"limit_id":"codex","primary":{"used_percent":10,"window_minutes":300}});
        rows.extend([sample, repeated, next]);
        let dataset = replay_usage(&rows, 60_000);
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, expected);
        assert_eq!(dataset.rate_observations.len(), 1);
        assert_eq!(
            dataset.rate_observations[0].turn_id.as_deref(),
            Some("outer")
        );
    }
}

#[test]
fn multiple_unreported_requests_are_acknowledged_before_a_new_legacy_call() {
    for nested in [false, true] {
        let mut rows = combined_counter_with_new_output(false);
        rows.insert(4, request(6_000, "second", 300));
        rows.pop();
        let owner = if nested {
            rows.push(task(9_000, "task_started", "inner"));
            "inner"
        } else {
            "outer"
        };
        rows.push(cumulative_counter(9_001, owner, 3));
        let dataset = replay_usage(&rows, 60_000);
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1_200);
        assert_eq!(dataset.calls.len(), 3);
        assert_eq!(dataset.calls[2].turn_id.as_deref(), Some(owner));
        assert_eq!(dataset.calls[2].tokens.total_tokens, 400);
    }
}

#[test]
fn partial_batch_retains_the_remaining_outer_requests_for_the_inner_counter() {
    for covered in [1, 2] {
        let rows = [
            row(0, "session_meta", json!({"id":"owner"})),
            task(0, "task_started", "outer"),
            request(1_000, "first", 300),
            request(2_000, "second", 300),
            request(3_000, "third", 300),
            cumulative_counter(3_001, "outer", covered),
            task(4_000, "task_started", "inner"),
            cumulative_counter(5_000, "inner", 4),
        ];
        let dataset = replay_usage(&rows, 6_000);
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1_600);
        assert_eq!(dataset.calls[3].turn_id.as_deref(), Some("inner"));
        assert_eq!(dataset.calls[3].tokens.total_tokens, 400);
    }
}

#[test]
fn mirror_boundaries_compare_fractional_milliseconds_in_both_directions() {
    for (micros, matched) in [(-500, false), (0, true), (100_000, true), (100_500, false)] {
        let mut rows = combined_counter_with_new_output(false);
        let anchor = at(9_001);
        rows.last_mut().unwrap()["timestamp"] = json!(anchor.to_rfc3339());
        let mut next = request(9_002, "second", 300);
        next["timestamp"] = json!((anchor + Duration::microseconds(micros)).to_rfc3339());
        rows.push(next);
        let expected = if matched { 800 } else { 1_200 };
        assert_eq!(
            replay_usage(&rows, 60_000).tasks[0]
                .token_usage
                .total_tokens,
            expected,
            "{micros}"
        );

        let mut nested = nested_request();
        let mut end = task(9_001, "task_complete", "inner");
        end["timestamp"] = json!(anchor.to_rfc3339());
        let mut late = counter(9_002, None);
        late["timestamp"] = json!((anchor + Duration::microseconds(micros)).to_rfc3339());
        nested.extend([end, late]);
        assert_eq!(
            replay_usage(&nested, 60_000).tasks[0]
                .token_usage
                .total_tokens,
            expected - 400,
            "{micros}"
        );
    }
}

#[test]
fn delayed_counter_covering_two_native_requests_cannot_be_split_again() {
    for second_turn in ["outer", "inner"] {
        let dir = TempDir::new().unwrap();
        let mut first = request(2_000, "first", 300);
        first["payload"]["turn_token_usage"] = usage(100, 0, 300, 0, 400);
        let mut rows = vec![
            row(0, "session_meta", json!({"id":"owner"})),
            task(0, "task_started", "outer"),
            row(0, "turn_context", json!({"turn_id":"outer"})),
            first,
        ];
        if second_turn == "inner" {
            rows.push(task(2_001, "task_started", "inner"));
        }
        let mut second = turn_request(4_000, second_turn, "second", 300);
        second["payload"]["turn_token_usage"] = if second_turn == "outer" {
            usage(200, 0, 600, 0, 800)
        } else {
            usage(100, 0, 300, 0, 400)
        };
        let mut delayed = counter(8_001, Some(second_turn));
        delayed["payload"]["info"]["total_token_usage"] = usage(200, 0, 600, 0, 800);
        rows.extend([
            second,
            row(
                5_000,
                "response_item",
                json!({"type":"function_call_output","turn_id":second_turn}),
            ),
            row(
                8_000,
                "response_item",
                json!({"type":"message","role":"assistant","turn_id":second_turn}),
            ),
            delayed,
        ]);
        if second_turn == "inner" {
            rows.push(task(8_002, "task_complete", "inner"));
        }
        let mut last = counter(8_003, Some("outer"));
        last["payload"]["info"]["total_token_usage"] = usage(300, 0, 900, 0, 1_200);
        rows.push(last);
        write_jsonl(
            &dir.path().join("sessions/rollout-request.jsonl"),
            &rows,
            false,
        );
        let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1_200);
        assert_eq!(dataset.calls.len(), 3);
        assert_eq!(dataset.calls[2].turn_id.as_deref(), Some("outer"));
        assert_eq!(
            dataset.calls[2].timestamp.to_rfc3339_millis_z(),
            timestamp(at(8_003))
        );
    }
}

#[test]
fn interleaved_preceding_counters_are_paired_by_owner_once() {
    let dir = TempDir::new().unwrap();
    let mut rows = vec![
        row(0, "session_meta", json!({"id":"owner"})),
        task(0, "task_started", "outer"),
        task(1, "task_started", "inner"),
    ];
    let sample = |ms, turn, n: u64| {
        let mut count = counter(ms, Some(turn));
        count["payload"]["info"]["total_token_usage"] = usage(100 * n, 0, 300 * n, 0, 400 * n);
        count
    };
    rows.extend([sample(1_998, "outer", 1), sample(1_999, "inner", 2)]);
    for turn in ["outer", "inner"] {
        let mut native = turn_request(2_000, turn, turn, 300);
        native["payload"]["turn_token_usage"] = usage(100, 0, 300, 0, 400);
        rows.push(native);
    }
    rows.extend([sample(4_000, "outer", 3), sample(6_000, "inner", 4)]);
    write_jsonl(
        &dir.path().join("sessions/rollout-request.jsonl"),
        &rows,
        false,
    );
    let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
    assert_eq!(dataset.calls.len(), 4);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1_600);
    assert!(
        dataset
            .turns
            .iter()
            .all(|turn| turn.token_usage.total_tokens == 800)
    );
}

#[test]
fn explicit_inner_mirror_survives_interleaved_outer_evidence() {
    for end in ["task_complete", "turn_aborted"] {
        for repeat in [false, true] {
            let dir = TempDir::new().unwrap();
            let mut rows = nested_request();
            let mut outer = counter(500, Some("outer"));
            let tokens = usage(100, 0, 400, 0, 500);
            outer["payload"]["info"] =
                json!({"total_token_usage":tokens,"last_token_usage":tokens});
            rows.insert(2, outer.clone());
            rows.push(task(2_001, end, "inner"));
            if repeat {
                outer["timestamp"] = json!(timestamp(at(2_002)));
                rows.push(outer);
            } else {
                rows.push(row(2_002, "turn_context", json!({"turn_id":"outer"})));
            }
            let mut inner = counter(2_003, Some("inner"));
            inner["payload"]["info"]["total_token_usage"] = usage(200, 0, 700, 0, 900);
            rows.push(inner);
            write_jsonl(
                &dir.path().join("sessions/rollout-request.jsonl"),
                &rows,
                false,
            );
            let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
            assert_eq!(dataset.tasks[0].token_usage.total_tokens, 900);
            assert_eq!(dataset.calls.len(), 2);
            assert_eq!(dataset.calls[1].turn_id.as_deref(), Some("inner"));
        }
    }
}

#[test]
fn interleaved_explicit_counters_only_consume_their_own_native_request() {
    let dir = TempDir::new().unwrap();
    let mut rows = nested_request();
    let mut outer = counter(2_004, Some("outer"));
    outer["payload"]["info"]["total_token_usage"] = usage(200, 0, 600, 0, 800);
    rows.extend([
        task(2_001, "task_complete", "inner"),
        request(2_002, "outer-request", 300),
        counter(2_003, Some("inner")),
        outer,
    ]);
    write_jsonl(
        &dir.path().join("sessions/rollout-request.jsonl"),
        &rows,
        false,
    );
    let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 800);
}

#[test]
fn explicit_outer_counter_cannot_end_or_invalidate_inner_timing() {
    for counter_at in [1_500, 3_002] {
        let mut outer = counter(counter_at, Some("outer"));
        let tokens = usage(100, 0, 400, 0, 500);
        outer["payload"]["info"] = json!({"total_token_usage":tokens,"last_token_usage":tokens});
        let mut rows = vec![
            row(0, "session_meta", json!({"id":"owner"})),
            task(0, "task_started", "outer"),
            task(1_000, "task_started", "inner"),
            row(1_000, "turn_context", json!({"turn_id":"inner"})),
            turn_request(3_000, "inner", "native", 300),
            task(3_003, "task_complete", "inner"),
        ];
        rows.insert(if counter_at < 3_000 { 4 } else { 5 }, outer);
        let speed = speed_in_turn(&rows, "inner", false).unwrap();
        assert_eq!((speed.duration_ms, speed.output_tokens), (2_000, 300));
    }
}

fn assert_single_mirrored_request(intervening: Value, owner: Option<&str>) {
    let dir = TempDir::new().unwrap();
    let mut rows = nested_request();
    let rate_samples = 1 + usize::from(intervening["payload"].get("rate_limits").is_some());
    let mut mirror = counter(2_002, owner);
    mirror["payload"]["rate_limits"] =
        json!({"limit_id":"codex","primary":{"used_percent":12,"window_minutes":300}});
    rows.extend([intervening, mirror]);
    write_jsonl(
        &dir.path().join("sessions/rollout-request.jsonl"),
        &rows,
        false,
    );
    let mut cfg = config(dir.path());
    cfg.rollout_cache_dir = Some(dir.path().join("cache"));
    let first = scan_rollouts(&cfg, at(60_000)).unwrap();
    let mut reopened = RolloutCache::new();
    let cached = reopened.scan(&cfg, at(60_000)).unwrap();
    assert_eq!(reopened.last_refresh().disk_exact_reused_files, 1);
    for dataset in [first, cached] {
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 400);
        assert_eq!(dataset.calls.len(), 1);
        assert_eq!(dataset.calls[0].turn_id.as_deref(), Some("inner"));
        assert_eq!(dataset.rate_observations.len(), rate_samples);
        assert!(
            dataset
                .rate_observations
                .iter()
                .all(|sample| sample.turn_id.as_deref() == Some("inner"))
        );
    }
}

#[test]
fn resumed_outer_request_with_identical_tokens_is_not_an_inner_mirror() {
    for (input, next) in [
        (None, counter(2_003, Some("outer"))),
        (Some(output(2_002)), counter(2_003, None)),
        (None, counter(4_000, None)),
        (Some(request(4_000, "new", 300)), counter(4_001, None)),
    ] {
        let dir = TempDir::new().unwrap();
        let mut rows = nested_request();
        rows.push(task(2_001, "task_complete", "inner"));
        rows.extend(input);
        rows.push(next);
        write_jsonl(
            &dir.path().join("sessions/rollout-request.jsonl"),
            &rows,
            false,
        );
        let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
        assert_eq!(dataset.calls.len(), 2);
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 800);
        assert_eq!(dataset.turns.len(), 2);
        assert!(
            dataset
                .turns
                .iter()
                .all(|turn| turn.token_usage.total_tokens == 400)
        );
    }
}

#[test]
fn counter_after_an_intervening_context_does_not_claim_a_stale_request() {
    let dir = TempDir::new().unwrap();
    let rows = [
        row(0, "session_meta", json!({"id":"owner"})),
        task(0, "task_started", "outer"),
        request(1_000, "original", 300),
        row(1_100, "turn_context", json!({"turn_id":"inner"})),
        task(1_200, "task_complete", "inner"),
        counter(1_201, None),
    ];
    write_jsonl(
        &dir.path().join("sessions/rollout-request.jsonl"),
        &rows,
        false,
    );
    let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 800);
}

#[test]
fn conflicting_envelope_root_prevents_child_aggregation() {
    let dir = TempDir::new().unwrap();
    let mut parent = [
        row(0, "session_meta", json!({"id":"owner"})),
        row(
            0,
            "event_msg",
            json!({"type":"task_started","turn_id":"outer","root_turn_id":"outer"}),
        ),
        row(
            0,
            "turn_context",
            json!({"turn_id":"outer","model":"gpt-5.4"}),
        ),
        request(2_000, "parent-response", 300),
        task(5_000, "task_complete", "outer"),
    ];
    let mut child_request = turn_request(3_000, "inner", "child-response", 300);
    child_request["payload"]["thread_id"] = json!("child");
    let child = [
        row(
            1_000,
            "session_meta",
            json!({"id":"child",
            "source":{"subagent":{"thread_spawn":{"parent_thread_id":"owner"}}}}),
        ),
        row(
            1_000,
            "event_msg",
            json!({"type":"task_started","turn_id":"inner","thread_id":"child",
            "root_turn_id":"different","turn_attribution":{
                "turn_id":"inner","parent_turn_id":"outer","root_turn_id":"different"
            }}),
        ),
        row(
            1_000,
            "turn_context",
            json!({"turn_id":"inner","model":"gpt-5.4"}),
        ),
        child_request,
        task(5_000, "task_complete", "inner"),
    ];
    write_jsonl(
        &dir.path().join("sessions/rollout-child.jsonl"),
        &child,
        false,
    );
    for (root, expected) in [("outer", None), ("different", Some(600))] {
        parent[1]["payload"]["root_turn_id"] = json!(root);
        write_jsonl(
            &dir.path().join("sessions/rollout-parent.jsonl"),
            &parent,
            false,
        );
        let dataset = scan_rollouts(&config(dir.path()), at(60_000)).unwrap();
        assert_eq!(dataset.turns.len(), 2);
        assert!(
            dataset
                .turns
                .iter()
                .all(|turn| turn.estimated_output_speed.is_some())
        );
        let parent_turn = dataset
            .turns
            .iter()
            .find(|turn| turn.turn_id == "outer")
            .unwrap();
        assert_eq!(
            parent_turn
                .estimated_output_speed_with_subagents
                .map(|speed| speed.output_tokens),
            expected
        );
        let session = dataset
            .tasks
            .iter()
            .find(|task| task.thread_id == "owner")
            .unwrap();
        assert_eq!(
            session
                .estimated_output_speed_with_subagents
                .unwrap()
                .output_tokens,
            600
        );
    }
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
