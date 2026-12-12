use std::fs::{self, File};
use std::io::Write;
use std::time::{Duration, SystemTime};

use codex_usage_monit::config::CollectConfig;
use codex_usage_monit::domain::{
    AgentInteractionKind, Confidence, Provenance, TaskRecord, TaskStatus, TokenUsage, TurnStatus,
};
use codex_usage_monit::rollout::{RolloutCache, scan_rollouts};
use codex_usage_monit::time::{Duration as SignedDuration, UtcTimestamp};
use serde_json::{Value, json};
use tempfile::TempDir;

#[path = "rollout_parser/request_timing.rs"]
mod request_timing;

fn timestamp(value: UtcTimestamp) -> String {
    value.to_rfc3339_millis_z()
}

fn usage(input: u64, cached: u64, output: u64, reasoning: u64, total: u64) -> Value {
    json!({
        "input_tokens": input,
        "cached_input_tokens": cached,
        "output_tokens": output,
        "reasoning_output_tokens": reasoning,
        "total_tokens": total
    })
}

fn usage_with_cache_write(
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    total: u64,
) -> Value {
    json!({
        "input_tokens": input,
        "cached_input_tokens": cached,
        "cache_write_input_tokens": cache_write,
        "output_tokens": output,
        "reasoning_output_tokens": reasoning,
        "total_tokens": total
    })
}

fn camel_usage_with_cache_write(
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
    reasoning: u64,
    total: u64,
) -> Value {
    json!({
        "inputTokens": input,
        "cachedInputTokens": cached,
        "cacheWriteInputTokens": cache_write,
        "outputTokens": output,
        "reasoningOutputTokens": reasoning,
        "totalTokens": total
    })
}

fn write_jsonl(path: &std::path::Path, records: &[Value], malformed_tail: bool) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = File::create(path).unwrap();
    for record in records {
        writeln!(file, "{}", serde_json::to_string(record).unwrap()).unwrap();
    }
    if malformed_tail {
        writeln!(file, "{{ definitely not json").unwrap();
    }
}

fn config(home: &std::path::Path) -> CollectConfig {
    CollectConfig {
        codex_home: home.to_owned(),
        ..CollectConfig::default()
    }
}

fn simple_task_rollout(
    started_at: UtcTimestamp,
    session_payload: Value,
    turn_id: &str,
    title: &str,
) -> Vec<Value> {
    vec![
        json!({
            "timestamp": timestamp(started_at),
            "type": "session_meta",
            "payload": session_payload
        }),
        json!({
            "timestamp": timestamp(started_at),
            "type": "event_msg",
            "payload": {
                "type": "task_started",
                "turn_id": turn_id,
                "started_at": timestamp(started_at)
            }
        }),
        json!({
            "timestamp": timestamp(started_at + SignedDuration::milliseconds(1)),
            "type": "event_msg",
            "payload": {"type": "user_message", "message": title}
        }),
        json!({
            "timestamp": timestamp(started_at + SignedDuration::milliseconds(2)),
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": turn_id}
        }),
    ]
}

#[test]
fn latest_session_index_title_overrides_the_first_message_without_bypassing_redaction() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp.path().join("sessions/rollout-titled.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "renamed-thread", "timestamp": timestamp(now)}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "Original first message"}
            }),
        ],
        false,
    );
    // Timestamp order, rather than file order, determines the latest rename.
    write_jsonl(
        &temp.path().join("session_index.jsonl"),
        &[
            json!({
                "id": "renamed-thread",
                "thread_name": "Current Desktop title",
                "updated_at": timestamp(now + SignedDuration::seconds(2))
            }),
            json!({
                "id": "renamed-thread",
                "thread_name": "Older title written later",
                "updated_at": timestamp(now + SignedDuration::seconds(1))
            }),
            json!({
                "id": "renamed-thread",
                "thread_name": "   ",
                "updated_at": timestamp(now + SignedDuration::seconds(3))
            }),
        ],
        true,
    );

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(2)).unwrap();
    assert_eq!(dataset.tasks[0].title, "Current Desktop title");

    let mut redacted = config(temp.path());
    redacted.redact_content = true;
    let dataset = scan_rollouts(&redacted, now + SignedDuration::seconds(2)).unwrap();
    assert_eq!(dataset.tasks[0].title, "[redacted]");
}

#[test]
fn reconstructs_turn_deltas_ignores_duplicates_and_starts_a_new_epoch_on_reset() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let t0 = now - SignedDuration::minutes(4);
    let t1 = now - SignedDuration::minutes(3);
    let t2 = now - SignedDuration::minutes(2);
    let path = temp
        .path()
        .join("sessions/2026/07/12/rollout-synthetic.jsonl");

    let records = vec![
        json!({
            "timestamp": timestamp(t0),
            "type": "session_meta",
            "payload": {
                "id": "thread-1",
                "timestamp": timestamp(t0),
                "cwd": "/work/project",
                "source": "vscode"
            }
        }),
        json!({
            "timestamp": timestamp(t0),
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "turn-1", "started_at": t0.timestamp()}
        }),
        json!({
            "timestamp": timestamp(t0),
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "  Investigate   the token counter  "}
        }),
        json!({
            "timestamp": timestamp(t0),
            "type": "turn_context",
            "payload": {"turn_id": "turn-1", "model": "gpt-test", "effort": "high"}
        }),
        json!({
            "timestamp": timestamp(t0 + SignedDuration::seconds(5)),
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": usage(8, 2, 2, 1, 10)},
                "rate_limits": {
                    "limit_id": "codex",
                    "primary": {"used_percent": 12.0, "window_minutes": 300, "resets_at": (now + SignedDuration::hours(2)).timestamp()},
                    "secondary": {"used_percent": 3.0, "window_minutes": 10080, "resets_at": (now + SignedDuration::days(4)).timestamp()}
                }
            }
        }),
        // Codex can persist the same cumulative notification more than once.
        json!({
            "timestamp": timestamp(t0 + SignedDuration::seconds(6)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(8, 2, 2, 1, 10)}}
        }),
        json!({
            "timestamp": timestamp(t0 + SignedDuration::seconds(7)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(12, 3, 3, 1, 15)}}
        }),
        json!({
            "timestamp": timestamp(t1),
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": "turn-1", "completed_at": t1.timestamp(), "duration_ms": 60_000}
        }),
        json!({
            "timestamp": timestamp(t1 + SignedDuration::seconds(1)),
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "turn-2", "started_at": t1.timestamp() + 1}
        }),
        json!({
            "timestamp": timestamp(t1 + SignedDuration::seconds(1)),
            "type": "turn_context",
            "payload": {"turn_id": "turn-2", "model": "gpt-next", "reasoning_effort": "medium"}
        }),
        json!({
            "timestamp": timestamp(t1 + SignedDuration::seconds(3)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(18, 5, 4, 1, 22)}}
        }),
        // Every cumulative field moves backwards, indicating a new counter epoch.
        json!({
            "timestamp": timestamp(t1 + SignedDuration::seconds(4)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(3, 0, 1, 0, 4)}}
        }),
        json!({
            "timestamp": timestamp(t1 + SignedDuration::seconds(5)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(5, 1, 2, 0, 7)}}
        }),
        json!({
            "timestamp": timestamp(t2),
            "type": "event_msg",
            "payload": {"type": "turn_aborted", "turn_id": "turn-2", "reason": "interrupted", "completed_at": t2.timestamp()}
        }),
        // Unknown records are valid input and must not make the scan partial.
        json!({"timestamp": timestamp(t2), "type": "future_record", "payload": {"anything": true}}),
    ];
    write_jsonl(&path, &records, true);

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.stats.discovered_files, 1);
    assert_eq!(dataset.stats.scanned_files, 1);
    assert_eq!(dataset.stats.parsed_lines, records.len());
    assert_eq!(dataset.stats.skipped_lines, 1);
    assert_eq!(dataset.stats.ambiguous_token_resets, 2);
    assert_eq!(dataset.tasks.len(), 1);
    assert_eq!(dataset.turns.len(), 2);
    assert_eq!(
        dataset.calls.len(),
        3,
        "duplicate cumulative usage was counted"
    );

    let task = &dataset.tasks[0];
    assert_eq!(task.title, "Investigate the token counter");
    assert_eq!(
        task.cwd.as_deref(),
        Some(std::path::Path::new("/work/project"))
    );
    assert_eq!(task.source.as_deref(), Some("vscode"));
    assert_eq!(task.status, TaskStatus::Interrupted);
    assert_eq!(task.status_provenance, Provenance::LocalExact);
    assert_eq!(task.status_confidence, Confidence::High);
    assert_eq!(task.turn_count, 2);
    assert_eq!(
        task.token_usage,
        TokenUsage {
            unclassified_tokens: 0,
            input_tokens: 12,
            cached_input_tokens: 4,
            cache_write_input_tokens: 0,
            output_tokens: 3,
            reasoning_output_tokens: 0,
            total_tokens: 15,
        }
    );

    let turn_1 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .unwrap();
    assert_eq!(turn_1.status, TurnStatus::Completed);
    assert_eq!(turn_1.model.as_deref(), Some("gpt-test"));
    assert_eq!(turn_1.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        turn_1.message_preview.as_deref(),
        Some("Investigate the token counter")
    );
    assert_eq!(turn_1.token_usage.total_tokens, 5);
    assert_eq!(turn_1.duration_ms, Some(60_000));

    let turn_2 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "turn-2")
        .unwrap();
    assert_eq!(turn_2.status, TurnStatus::Interrupted);
    assert_eq!(turn_2.model.as_deref(), Some("gpt-next"));
    assert_eq!(turn_2.reasoning_effort.as_deref(), Some("medium"));
    assert_eq!(turn_2.message_preview, None);
    assert_eq!(turn_2.token_usage.total_tokens, 10);

    assert_eq!(dataset.rate_observations.len(), 1);
    let limits = &dataset.rate_observations[0];
    assert_eq!(limits.turn_id.as_deref(), Some("turn-1"));
    assert_eq!(
        limits.primary.as_ref().unwrap().window_duration_mins,
        Some(300)
    );
    assert_eq!(
        limits.secondary.as_ref().unwrap().window_duration_mins,
        Some(10_080)
    );
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("counter reset"))
    );
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("malformed JSON"))
    );
}

#[test]
fn counts_an_exact_first_sample_after_a_cumulative_counter_epoch_reset() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp
        .path()
        .join("sessions/rollout-exact-counter-epoch.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "epoch-thread"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "epoch-turn-1"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage(80, 30, 20, 5, 100),
                        "last_token_usage": usage(80, 30, 20, 5, 100)
                    }
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "epoch-turn-1"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "epoch-turn-2"}
            }),
            // A resumed process starts a new counter epoch. Since total and
            // last are identical, this first sample is exact rather than
            // ambiguous and must be counted.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage(16, 4, 4, 1, 20),
                        "lastTokenUsage": usage(16, 4, 4, 1, 20)
                    }
                }
            }),
            // Repeated notifications from the new epoch remain deduplicated.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage(16, 4, 4, 1, 20),
                        "last_token_usage": usage(16, 4, 4, 1, 20)
                    }
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage(28, 10, 7, 2, 35),
                        "last_token_usage": usage(12, 6, 3, 1, 15)
                    }
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "epoch-turn-2"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "epoch-turn-3"}
            }),
            // The first sample of a new epoch can still be larger than the
            // previous epoch. total == last remains the decisive signal.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage(160, 60, 40, 10, 200),
                        "last_token_usage": usage(160, 60, 40, 10, 200)
                    }
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "epoch-turn-3"}
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.stats.ambiguous_token_resets, 0);
    assert_eq!(dataset.calls.len(), 4);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 335);
    let turn_1 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "epoch-turn-1")
        .unwrap();
    let turn_2 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "epoch-turn-2")
        .unwrap();
    let turn_3 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "epoch-turn-3")
        .unwrap();
    assert_eq!(turn_1.token_usage.total_tokens, 100);
    assert_eq!(turn_2.token_usage.total_tokens, 35);
    assert_eq!(turn_3.token_usage.total_tokens, 200);
    assert!(
        dataset
            .warnings
            .iter()
            .all(|warning| !warning.contains("counter reset"))
    );
}

#[test]
fn omitted_same_thread_predecessor_counts_only_known_last_request_and_marks_partial() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let thread_id = "019f52c6-60d1-72e3-8f3f-b348d83da52e";
    let old_at = now - SignedDuration::days(2);
    let old_path = temp.path().join(format!(
        "sessions/2026/08/27/rollout-2026-08-27T00-00-00-{thread_id}.jsonl"
    ));
    let current_path = temp.path().join(format!(
        "sessions/2026/08/29/rollout-2026-08-29T00-00-00-{thread_id}.jsonl"
    ));
    write_jsonl(
        &old_path,
        &[
            json!({
                "timestamp": timestamp(old_at),
                "type": "session_meta",
                "payload": {"id": thread_id, "timestamp": timestamp(old_at)}
            }),
            json!({
                "timestamp": timestamp(old_at + SignedDuration::seconds(1)),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": usage(900, 0, 0, 0, 900),
                    "last_token_usage": usage(100, 0, 0, 0, 100)
                }}
            }),
        ],
        false,
    );
    write_jsonl(
        &current_path,
        &[
            json!({
                "timestamp": timestamp(now - SignedDuration::minutes(1)),
                "type": "session_meta",
                "payload": {"id": thread_id, "timestamp": timestamp(old_at)}
            }),
            json!({
                "timestamp": timestamp(now - SignedDuration::seconds(50)),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "current-turn"}
            }),
            json!({
                "timestamp": timestamp(now - SignedDuration::seconds(40)),
                "type": "turn_context",
                "payload": {"turn_id": "current-turn", "model": "gpt-current"}
            }),
            json!({
                "timestamp": timestamp(now - SignedDuration::seconds(30)),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": usage(1_000, 0, 0, 0, 1_000),
                    "last_token_usage": usage(100, 0, 0, 0, 100)
                }}
            }),
        ],
        false,
    );
    File::options()
        .write(true)
        .open(&old_path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60))
        .unwrap();

    let mut scan_config = config(temp.path());
    scan_config.lookback_days = 1;
    let dataset = scan_rollouts(&scan_config, now).unwrap();

    assert_eq!(dataset.stats.discovered_files, 1);
    assert_eq!(dataset.calls.len(), 1);
    assert_eq!(dataset.calls[0].tokens.total_tokens, 100);
    assert!(dataset.calls[0].request_usage_exact);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 100);
    assert_eq!(dataset.turns[0].token_usage.total_tokens, 100);
    assert_eq!(dataset.stats.ambiguous_token_resets, 1);
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("outside the selected rollout boundary"))
    );
}

#[test]
fn omitted_owner_probe_budget_degrades_unknown_boundary_without_unbounded_reads() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    for index in 0..70 {
        let path = temp
            .path()
            .join(format!("sessions/old/rollout-unknown-{index}.jsonl"));
        write_jsonl(&path, &[json!({"type": "unknown"})], false);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60))
            .unwrap();
    }
    let current_path = temp.path().join("sessions/current/rollout-selected.jsonl");
    write_jsonl(
        &current_path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "selected-thread"}
            }),
            json!({
                "timestamp": timestamp(now + SignedDuration::seconds(1)),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": usage(10, 0, 0, 0, 10)
                }}
            }),
        ],
        false,
    );

    let mut scan_config = config(temp.path());
    scan_config.lookback_days = 1;
    let dataset = scan_rollouts(&scan_config, now + SignedDuration::seconds(1)).unwrap();

    assert!(dataset.calls.is_empty());
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 0);
    assert_eq!(dataset.stats.ambiguous_token_resets, 1);
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("outside the selected rollout boundary"))
    );
}

#[test]
fn unrelated_canonical_uuid_inventory_does_not_consume_owner_probe_budget() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    for index in 0..70_u64 {
        let unrelated_thread = format!("00000000-0000-0000-0000-{index:012x}");
        let path = temp.path().join(format!(
            "sessions/old/rollout-2026-08-27T00-00-00-{unrelated_thread}.jsonl"
        ));
        write_jsonl(
            &path,
            &[json!({"type": "session_meta", "payload": {"id": unrelated_thread}})],
            false,
        );
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60))
            .unwrap();
    }
    let selected_thread = "ffffffff-ffff-ffff-ffff-ffffffffffff";
    write_jsonl(
        &temp.path().join(format!(
            "sessions/current/rollout-2026-08-29T00-00-00-{selected_thread}.jsonl"
        )),
        &[
            json!({"timestamp": timestamp(now), "type": "session_meta", "payload": {"id": selected_thread}}),
            json!({"timestamp": timestamp(now + SignedDuration::seconds(1)), "type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": usage(10, 0, 0, 0, 10)
            }}}),
        ],
        false,
    );

    let mut scan_config = config(temp.path());
    scan_config.lookback_days = 1;
    let dataset = scan_rollouts(&scan_config, now + SignedDuration::seconds(1)).unwrap();

    assert_eq!(dataset.calls.len(), 1);
    assert_eq!(dataset.calls[0].tokens.total_tokens, 10);
    assert_eq!(dataset.stats.ambiguous_token_resets, 0);
}

#[test]
fn exhausted_owner_probe_byte_budget_is_uncertain_not_a_proven_absence() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let old_path = temp.path().join("sessions/old/rollout-large-prelude.jsonl");
    write_jsonl(
        &old_path,
        &[
            json!({"type": "unknown", "payload": "x".repeat(70 * 1024)}),
            json!({"type": "session_meta", "payload": {"id": "selected-thread"}}),
        ],
        false,
    );
    File::options()
        .write(true)
        .open(&old_path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(2 * 24 * 60 * 60))
        .unwrap();
    write_jsonl(
        &temp.path().join("sessions/current/rollout-selected.jsonl"),
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "selected-thread"}
            }),
            json!({
                "timestamp": timestamp(now + SignedDuration::seconds(1)),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {
                    "total_token_usage": usage(10, 0, 0, 0, 10)
                }}
            }),
        ],
        false,
    );

    let mut scan_config = config(temp.path());
    scan_config.lookback_days = 1;
    let dataset = scan_rollouts(&scan_config, now + SignedDuration::seconds(1)).unwrap();

    assert!(dataset.calls.is_empty());
    assert_eq!(dataset.stats.ambiguous_token_resets, 1);
}

#[test]
fn same_thread_files_replay_by_content_time_after_mtime_is_reversed() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let first_at = now - SignedDuration::minutes(2);
    let second_at = now - SignedDuration::minutes(1);
    let thread_id = "019f52c6-60d1-72e3-8f3f-b348d83da52e";
    let first_path = temp
        .path()
        .join(format!("sessions/rollout-z-first-{thread_id}.jsonl"));
    let second_path = temp
        .path()
        .join(format!("sessions/rollout-a-second-{thread_id}.jsonl"));
    write_jsonl(
        &first_path,
        &[
            json!({"timestamp": timestamp(first_at), "type": "session_meta", "payload": {"id": thread_id, "timestamp": timestamp(first_at)}}),
            json!({"timestamp": timestamp(first_at + SignedDuration::seconds(1)), "type": "event_msg", "payload": {"type": "task_started", "turn_id": "first-turn"}}),
            json!({"timestamp": timestamp(first_at + SignedDuration::seconds(2)), "type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": usage(100, 0, 0, 0, 100),
                "last_token_usage": usage(100, 0, 0, 0, 100)
            }}}),
            json!({"timestamp": timestamp(first_at + SignedDuration::seconds(3)), "type": "event_msg", "payload": {"type": "task_complete", "turn_id": "first-turn"}}),
        ],
        false,
    );
    write_jsonl(
        &second_path,
        &[
            json!({"timestamp": timestamp(second_at), "type": "session_meta", "payload": {"id": thread_id, "timestamp": timestamp(first_at)}}),
            json!({"timestamp": timestamp(second_at + SignedDuration::seconds(1)), "type": "event_msg", "payload": {"type": "task_started", "turn_id": "second-turn"}}),
            json!({"timestamp": timestamp(second_at + SignedDuration::seconds(2)), "type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": usage(150, 0, 0, 0, 150),
                "last_token_usage": usage(50, 0, 0, 0, 50)
            }}}),
            json!({"timestamp": timestamp(second_at + SignedDuration::seconds(3)), "type": "event_msg", "payload": {"type": "task_complete", "turn_id": "second-turn"}}),
        ],
        false,
    );
    let modified = SystemTime::now();
    File::options()
        .write(true)
        .open(&first_path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    File::options()
        .write(true)
        .open(&second_path)
        .unwrap()
        .set_modified(modified - Duration::from_secs(1))
        .unwrap();

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 150);
    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.calls[0].tokens.total_tokens, 100);
    assert_eq!(dataset.calls[1].tokens.total_tokens, 50);
    assert_eq!(dataset.stats.ambiguous_token_resets, 0);
}

#[test]
fn overlapping_same_thread_file_times_mark_replay_order_ambiguous() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let thread_id = "overlapping-thread";
    let first_path = temp.path().join("sessions/rollout-a-overlap.jsonl");
    let second_path = temp.path().join("sessions/rollout-b-overlap.jsonl");
    write_jsonl(
        &first_path,
        &[
            json!({"timestamp": timestamp(now), "type": "session_meta", "payload": {"id": thread_id}}),
            json!({"timestamp": timestamp(now + SignedDuration::seconds(10)), "type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": usage(100, 0, 0, 0, 100)}}}),
        ],
        false,
    );
    write_jsonl(
        &second_path,
        &[
            json!({"timestamp": timestamp(now + SignedDuration::seconds(5)), "type": "session_meta", "payload": {"id": thread_id}}),
            json!({"timestamp": timestamp(now + SignedDuration::seconds(15)), "type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": usage(150, 0, 0, 0, 150)}}}),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(15)).unwrap();

    assert_eq!(dataset.stats.ambiguous_token_resets, 2);
    assert_eq!(dataset.calls.len(), 1);
    assert_eq!(dataset.calls[0].tokens.total_tokens, 50);
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("non-overlapping content timestamp order"))
    );
}

#[test]
fn missing_same_thread_content_times_mark_replay_order_ambiguous() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    for (name, total) in [("a", 100), ("b", 150)] {
        write_jsonl(
            &temp
                .path()
                .join(format!("sessions/rollout-{name}-untimed.jsonl")),
            &[
                json!({"type": "session_meta", "payload": {"id": "untimed-thread"}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                    "total_token_usage": usage(total, 0, 0, 0, total)
                }}}),
            ],
            false,
        );
    }

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(4)).unwrap();

    assert_eq!(dataset.stats.ambiguous_token_resets, 2);
    assert_eq!(dataset.calls.len(), 1);
    assert_eq!(dataset.calls[0].tokens.total_tokens, 50);
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("non-overlapping content timestamp order"))
    );
}

#[test]
fn missing_replay_event_time_is_ambiguous_even_when_session_times_are_ordered() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let thread_id = "partially-timed-thread";
    write_jsonl(
        &temp.path().join("sessions/rollout-a-timed.jsonl"),
        &[
            json!({"timestamp": timestamp(now - SignedDuration::minutes(2)), "type": "session_meta", "payload": {"id": thread_id}}),
            json!({"timestamp": timestamp(now - SignedDuration::minutes(2) + SignedDuration::seconds(1)), "type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": usage(100, 0, 0, 0, 100),
                "last_token_usage": usage(100, 0, 0, 0, 100)
            }}}),
        ],
        false,
    );
    write_jsonl(
        &temp.path().join("sessions/rollout-b-partially-timed.jsonl"),
        &[
            json!({"timestamp": timestamp(now - SignedDuration::minutes(1)), "type": "session_meta", "payload": {"id": thread_id}}),
            json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": usage(150, 0, 0, 0, 150),
                "last_token_usage": usage(50, 0, 0, 0, 50)
            }}}),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.stats.ambiguous_token_resets, 1);
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("non-overlapping content timestamp order"))
    );
}

#[test]
fn selected_file_without_an_owner_makes_first_cumulative_total_partial() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    write_jsonl(
        &temp.path().join("sessions/rollout-unknown-owner.jsonl"),
        &[json!({"type": "unknown"})],
        false,
    );
    write_jsonl(
        &temp.path().join("sessions/rollout-selected-owner.jsonl"),
        &[
            json!({"timestamp": timestamp(now), "type": "session_meta", "payload": {"id": "selected-owner-thread"}}),
            json!({"timestamp": timestamp(now + SignedDuration::seconds(1)), "type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": usage(10, 0, 0, 0, 10)
            }}}),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(1)).unwrap();

    assert!(dataset.calls.is_empty());
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 0);
    assert_eq!(dataset.stats.ambiguous_token_resets, 1);
}

#[test]
fn skipped_selected_line_makes_first_cumulative_total_partial() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    write_jsonl(
        &temp.path().join("sessions/rollout-skipped-line.jsonl"),
        &[
            json!({"timestamp": timestamp(now), "type": "session_meta", "payload": {"id": "skipped-line-thread"}}),
            json!({"timestamp": timestamp(now + SignedDuration::seconds(1)), "type": "event_msg", "payload": {"type": "token_count", "info": {
                "total_token_usage": usage(10, 0, 0, 0, 10)
            }}}),
        ],
        true,
    );

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(1)).unwrap();

    assert_eq!(dataset.stats.skipped_lines, 1);
    assert!(dataset.calls.is_empty());
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 0);
    assert_eq!(dataset.stats.ambiguous_token_resets, 1);
}

#[test]
fn preserves_exact_per_request_usage_and_cache_write_fields() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp
        .path()
        .join("sessions/rollout-long-context-requests.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "long-context-thread"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "long-context-turn"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage_with_cache_write(272_000, 100, 30, 1, 0, 272_001),
                        "last_token_usage": usage_with_cache_write(272_000, 100, 30, 1, 0, 272_001)
                    }
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "totalTokenUsage": camel_usage_with_cache_write(544_001, 250, 70, 2, 0, 544_003),
                        "lastTokenUsage": camel_usage_with_cache_write(272_001, 150, 40, 1, 0, 272_002)
                    }
                }
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.calls.len(), 2);
    assert!(dataset.calls[0].request_usage_exact);
    assert_eq!(dataset.calls[0].tokens.input_tokens, 272_000);
    assert_eq!(dataset.calls[0].tokens.cache_write_input_tokens, 30);
    assert!(dataset.calls[1].request_usage_exact);
    assert_eq!(dataset.calls[1].tokens.input_tokens, 272_001);
    assert_eq!(dataset.calls[1].tokens.cache_write_input_tokens, 40);
    assert_eq!(dataset.tasks[0].token_usage.cache_write_input_tokens, 70);
}

#[test]
fn estimated_output_speed_weights_native_requests_without_tool_wait_or_usage_mirrors() {
    let temp = TempDir::new().unwrap();
    let started_at = UtcTimestamp::now();
    let record = |elapsed_ms, kind: &str, payload: Value| {
        json!({
            "timestamp": timestamp(started_at + SignedDuration::milliseconds(elapsed_ms)),
            "type": kind,
            "payload": payload
        })
    };
    let first_usage = usage(100, 0, 400, 100, 500);
    let second_usage = usage(120, 0, 900, 200, 1_020);
    let turn_usage = usage(220, 0, 1_300, 300, 1_520);
    let next_usage = usage(80, 0, 250, 0, 330);
    write_jsonl(
        &temp.path().join("sessions/rollout-output-speed.jsonl"),
        &[
            record(0, "session_meta", json!({"id": "speed-thread"})),
            record(
                0,
                "event_msg",
                json!({"type": "task_started", "turn_id": "timed-turn"}),
            ),
            record(
                0,
                "response_item",
                json!({"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "Read the file"}
                ]}),
            ),
            record(
                2_000,
                "response_item",
                json!({"type": "function_call", "name": "exec_command", "call_id": "call-read"}),
            ),
            record(
                2_000,
                "token_usage_record",
                json!({"thread_id": "speed-thread", "turn_id": "timed-turn",
                    "response_id": "resp-one", "usage": first_usage, "turn_token_usage": first_usage}),
            ),
            record(
                90_000,
                "response_item",
                json!({"type": "function_call_output", "call_id": "call-read", "output": "result"}),
            ),
            record(
                90_000,
                "event_msg",
                json!({"type": "token_count", "info": {"total_token_usage": first_usage,
                    "last_token_usage": first_usage}}),
            ),
            record(
                93_000,
                "response_item",
                json!({"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "Finished"}
                ]}),
            ),
            record(
                93_000,
                "token_usage_record",
                json!({"thread_id": "speed-thread", "turn_id": "timed-turn",
                    "response_id": "resp-two", "usage": second_usage, "turn_token_usage": turn_usage}),
            ),
            record(
                94_000,
                "event_msg",
                json!({"type": "token_count", "info": {"total_token_usage": turn_usage,
                    "last_token_usage": second_usage}}),
            ),
            record(
                95_000,
                "event_msg",
                json!({"type": "task_complete", "turn_id": "timed-turn", "duration_ms": 95_000}),
            ),
            record(
                96_000,
                "event_msg",
                json!({"type": "task_started", "turn_id": "untimed-turn"}),
            ),
            record(
                97_500,
                "token_usage_record",
                json!({"thread_id": "speed-thread", "turn_id": "untimed-turn",
                    "response_id": "resp-three", "usage": next_usage, "turn_token_usage": next_usage}),
            ),
            record(
                98_000,
                "event_msg",
                json!({"type": "task_complete", "turn_id": "untimed-turn", "duration_ms": 2_000}),
            ),
        ],
        false,
    );

    let dataset = scan_rollouts(
        &config(temp.path()),
        started_at + SignedDuration::seconds(100),
    )
    .unwrap();
    assert_eq!(dataset.calls.len(), 3);

    let timed = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "timed-turn")
        .unwrap();
    assert_eq!(timed.duration_ms, Some(95_000));
    assert_eq!(timed.token_usage.output_tokens, 1_300);
    let speed = timed.estimated_output_speed.unwrap();
    assert_eq!(speed.request_count, 2);
    assert_eq!(speed.output_tokens, 1_300);
    assert_eq!(speed.duration_ms, 5_000);
    assert_eq!(speed.tokens_per_second, 260.0);

    let untimed = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "untimed-turn")
        .unwrap();
    assert_eq!(untimed.duration_ms, Some(2_000));
    assert_eq!(untimed.token_usage.output_tokens, 250);
    assert!(untimed.estimated_output_speed.is_none());
}

#[test]
fn inter_agent_delivery_invalidates_an_unproven_request_window_only() {
    let temp = TempDir::new().unwrap();
    let started_at = UtcTimestamp::now();
    let at = |seconds| started_at + SignedDuration::seconds(seconds);
    let record = |seconds, kind: &str, payload: Value| json!({"timestamp": timestamp(at(seconds)), "type": kind, "payload": payload});
    let request = |seconds, response: &str, output| {
        record(
            seconds,
            "token_usage_record",
            json!({"thread_id": "agent-thread",
            "turn_id": "agent-turn", "response_id": response,
            "usage": usage(100, 0, output, 10, 100 + output)}),
        )
    };
    let mut records = vec![
        record(0, "session_meta", json!({"id": "agent-thread"})),
        record(
            0,
            "event_msg",
            json!({"type": "task_started", "turn_id": "agent-turn"}),
        ),
        record(
            0,
            "turn_context",
            json!({"turn_id": "agent-turn", "model": "gpt-5.4"}),
        ),
        record(
            2,
            "response_item",
            json!({"type": "function_call", "name": "exec_command",
            "call_id": "command"}),
        ),
        request(2, "first", 400),
        record(
            3,
            "response_item",
            json!({"type": "function_call_output",
            "call_id": "command", "output": "Finished"}),
        ),
        request(12, "uncertain", 800),
        record(
            14,
            "response_item",
            json!({"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "Continue"}]}),
        ),
        request(16, "recovered", 600),
        record(
            17,
            "event_msg",
            json!({"type": "task_complete", "turn_id": "agent-turn"}),
        ),
    ];
    let path = temp
        .path()
        .join("sessions/rollout-inter-agent-timing.jsonl");
    write_jsonl(&path, &records, false);
    let dataset = scan_rollouts(&config(temp.path()), at(17)).unwrap();
    assert_eq!(
        dataset.turns[0]
            .estimated_output_speed
            .unwrap()
            .request_count,
        3
    );

    records.insert(
        6,
        record(
            10,
            "inter_agent_communication_metadata",
            json!({"trigger_turn": false}),
        ),
    );
    write_jsonl(&path, &records, false);
    let dataset = scan_rollouts(&config(temp.path()), at(17)).unwrap();
    assert_eq!(dataset.calls.len(), 3);
    let turn = &dataset.turns[0];
    assert_eq!(turn.token_usage.output_tokens, 1_800);
    let speed = turn.estimated_output_speed.unwrap();
    assert_eq!(speed.output_tokens, 1_000);
    assert_eq!(speed.duration_ms, 4_000);
    assert_eq!(speed.request_count, 2);
    assert_eq!(speed.tokens_per_second, 250.0);
}

#[test]
fn estimated_output_speed_excludes_tool_wait_before_a_legacy_counter_is_written() {
    let temp = TempDir::new().unwrap();
    let started_at = UtcTimestamp::now();
    let request_started_at = started_at + SignedDuration::seconds(5);
    let response_at = request_started_at + SignedDuration::seconds(2);
    let tool_finished_at = response_at + SignedDuration::seconds(20);
    let turn_completed_at = response_at + SignedDuration::seconds(30);
    let request_usage = usage(100, 0, 400, 50, 500);
    let path = temp
        .path()
        .join("sessions/rollout-legacy-output-speed.jsonl");
    let mut records = [
        json!({
            "timestamp": timestamp(started_at),
            "type": "session_meta",
            "payload": {"id": "legacy-speed-thread"}
        }),
        json!({
            "timestamp": timestamp(started_at),
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "legacy-turn"}
        }),
        json!({
            "timestamp": timestamp(request_started_at),
            "type": "turn_context",
            "payload": {"turn_id": "legacy-turn", "model": "gpt-5.4"}
        }),
        json!({
            "timestamp": timestamp(response_at),
            "type": "response_item",
            "payload": {"type": "function_call", "name": "exec_command",
                "call_id": "legacy-command", "arguments": "{}"}
        }),
        json!({
            "timestamp": timestamp(tool_finished_at),
            "type": "response_item",
            "payload": {"type": "function_call_output",
                "call_id": "legacy-command", "output": "Finished"}
        }),
        json!({
            "timestamp": timestamp(tool_finished_at),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": request_usage,
                "last_token_usage": request_usage}}
        }),
        json!({
            "timestamp": timestamp(turn_completed_at),
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": "legacy-turn"}
        }),
    ];
    write_jsonl(&path, &records, false);

    let dataset = scan_rollouts(&config(temp.path()), turn_completed_at).unwrap();
    let turn = &dataset.turns[0];
    assert_eq!(turn.duration_ms, Some(37_000));
    let speed = turn.estimated_output_speed.unwrap();
    assert_eq!(speed.output_tokens, 400);
    assert_eq!(speed.duration_ms, 2_000);
    assert_eq!(speed.request_count, 1);
    assert_eq!(speed.tokens_per_second, 200.0);

    records[5]["timestamp"] = json!(timestamp(
        tool_finished_at + SignedDuration::milliseconds(101)
    ));
    write_jsonl(&path, &records, false);
    let dataset = scan_rollouts(&config(temp.path()), turn_completed_at).unwrap();
    assert_eq!(dataset.turns[0].token_usage.output_tokens, 400);
    assert!(dataset.turns[0].estimated_output_speed.is_none());
}

#[test]
fn does_not_treat_a_mismatched_last_sample_as_one_request() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp
        .path()
        .join("sessions/rollout-unverified-request-boundary.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "unverified-thread"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "unverified-turn"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {"total_token_usage": usage(100, 0, 0, 0, 100)}
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": usage(300_100, 0, 0, 0, 300_100),
                        "last_token_usage": usage(299_999, 0, 0, 0, 299_999)
                    }
                }
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.calls[1].tokens.input_tokens, 300_000);
    assert!(!dataset.calls[1].request_usage_exact);
}

#[test]
fn ignores_non_finite_string_quota_percentages() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp.path().join("sessions/rollout-non-finite.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "thread-non-finite"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {"total_token_usage": usage(8, 2, 2, 1, 10)},
                    "rate_limits": {
                        "limit_id": "codex",
                        "primary": {
                            "used_percent": "NaN",
                            "window_minutes": 300,
                            "resets_at": (now + SignedDuration::hours(2)).timestamp()
                        }
                    }
                }
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 10);
    assert_eq!(dataset.rate_observations.len(), 1);
    assert!(dataset.rate_observations[0].primary.is_none());
}

#[test]
fn captures_service_tier_at_turn_start_and_preserves_it_until_changed() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp
        .path()
        .join("sessions/2026/07/13/rollout-service-tier.jsonl");
    let event = |offset: i64, payload: Value| {
        json!({
            "timestamp": timestamp(now + SignedDuration::seconds(offset)),
            "type": "event_msg",
            "payload": payload
        })
    };
    let records = vec![
        json!({
            "timestamp": timestamp(now),
            "type": "session_meta",
            "payload": {"id": "tier-thread", "timestamp": timestamp(now)}
        }),
        event(
            1,
            json!({"type": "task_started", "turn_id": "tierless-finished-turn"}),
        ),
        event(
            2,
            json!({"type": "task_complete", "turn_id": "tierless-finished-turn"}),
        ),
        event(
            3,
            json!({
                "type": "thread_settings_applied",
                "thread_settings": {"service_tier": "default"}
            }),
        ),
        event(
            4,
            json!({"type": "task_started", "turn_id": "default-turn"}),
        ),
        event(
            5,
            json!({"type": "task_complete", "turn_id": "default-turn"}),
        ),
        event(
            6,
            json!({
                "type": "thread_settings_applied",
                "thread_settings": {"service_tier": "priority"}
            }),
        ),
        event(7, json!({"type": "task_started", "turn_id": "fast-turn"})),
        event(8, json!({"type": "task_complete", "turn_id": "fast-turn"})),
        // Live rollouts do not necessarily repeat unchanged thread settings.
        event(
            9,
            json!({"type": "task_started", "turn_id": "inherited-fast-turn"}),
        ),
        event(
            10,
            json!({"type": "task_complete", "turn_id": "inherited-fast-turn"}),
        ),
        // Replayed activation events must not backfill a completed historical turn.
        event(
            11,
            json!({"type": "task_started", "turn_id": "tierless-finished-turn"}),
        ),
        event(
            12,
            json!({
                "type": "thread_settings_applied",
                "thread_settings": {"service_tier": "future-tier"}
            }),
        ),
        event(
            13,
            json!({"type": "task_started", "turn_id": "unknown-tier-turn"}),
        ),
        event(
            14,
            json!({"type": "task_complete", "turn_id": "unknown-tier-turn"}),
        ),
        event(
            15,
            json!({
                "type": "thread_settings_applied",
                "thread_settings": {"service_tier": null}
            }),
        ),
        event(
            16,
            json!({"type": "task_started", "turn_id": "unproven-null-tier-turn"}),
        ),
        event(
            17,
            json!({"type": "task_complete", "turn_id": "unproven-null-tier-turn"}),
        ),
    ];
    write_jsonl(&path, &records, false);

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(18)).unwrap();
    let turn = |id: &str| {
        dataset
            .turns
            .iter()
            .find(|turn| turn.turn_id == id)
            .unwrap()
    };

    let default_turn = turn("default-turn");
    assert_eq!(default_turn.service_tier.as_deref(), Some("default"));
    assert!(!default_turn.is_fast());

    let tierless_finished_turn = turn("tierless-finished-turn");
    assert_eq!(tierless_finished_turn.service_tier, None);
    assert!(!tierless_finished_turn.is_fast());

    let fast_turn = turn("fast-turn");
    assert_eq!(fast_turn.service_tier.as_deref(), Some("priority"));
    assert!(fast_turn.is_fast());

    let inherited_fast_turn = turn("inherited-fast-turn");
    assert_eq!(
        inherited_fast_turn.service_tier.as_deref(),
        Some("priority")
    );
    assert!(inherited_fast_turn.is_fast());

    let unknown_tier_turn = turn("unknown-tier-turn");
    assert_eq!(
        unknown_tier_turn.service_tier.as_deref(),
        Some("future-tier")
    );
    assert!(!unknown_tier_turn.is_fast());

    let unproven_null_tier_turn = turn("unproven-null-tier-turn");
    assert_eq!(unproven_null_tier_turn.service_tier, None);
    assert!(!unproven_null_tier_turn.is_fast());
}

#[test]
fn usage_calls_keep_their_turn_service_tier_without_changing_token_deltas() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp
        .path()
        .join("sessions/2026/07/13/rollout-fast-usage.jsonl");
    let event = |offset: i64, payload: Value| {
        json!({
            "timestamp": timestamp(now + SignedDuration::seconds(offset)),
            "type": "event_msg",
            "payload": payload
        })
    };
    let records = vec![
        json!({
            "timestamp": timestamp(now),
            "type": "session_meta",
            "payload": {"id": "fast-usage-thread", "timestamp": timestamp(now)}
        }),
        event(
            1,
            json!({
                "type": "thread_settings_applied",
                "thread_settings": {"service_tier": "default"}
            }),
        ),
        event(
            2,
            json!({"type": "task_started", "turn_id": "standard-turn"}),
        ),
        event(
            3,
            json!({
                "type": "token_count",
                "info": {"total_token_usage": usage(10, 0, 0, 0, 10)}
            }),
        ),
        event(
            4,
            json!({"type": "task_complete", "turn_id": "standard-turn"}),
        ),
        event(
            5,
            json!({
                "type": "thread_settings_applied",
                "thread_settings": {"service_tier": "priority"}
            }),
        ),
        event(6, json!({"type": "task_started", "turn_id": "fast-turn"})),
        event(
            7,
            json!({
                "type": "token_count",
                "info": {"total_token_usage": usage(20, 0, 0, 0, 20)}
            }),
        ),
        event(8, json!({"type": "task_complete", "turn_id": "fast-turn"})),
        // A later thread setting must not relabel the completed turn's final delta.
        event(
            9,
            json!({
                "type": "thread_settings_applied",
                "thread_settings": {"service_tier": "default"}
            }),
        ),
        event(
            10,
            json!({
                "type": "token_count",
                "info": {"total_token_usage": usage(30, 0, 0, 0, 30)}
            }),
        ),
    ];
    write_jsonl(&path, &records, false);

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(11)).unwrap();

    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 30);
    assert_eq!(dataset.calls.len(), 3);
    assert_eq!(
        dataset
            .calls
            .iter()
            .map(|call| call.service_tier.as_deref())
            .collect::<Vec<_>>(),
        vec![Some("default"), Some("priority"), Some("priority")]
    );
    let standard_turn = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "standard-turn")
        .unwrap();
    assert_eq!(standard_turn.token_usage.total_tokens, 10);
    let fast_turn = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "fast-turn")
        .unwrap();
    assert_eq!(fast_turn.token_usage.total_tokens, 20);
}

#[test]
fn resumes_the_parent_turn_after_a_nested_turn_completes() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp.path().join("sessions/rollout-nested-turns.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "nested-thread", "timestamp": timestamp(now)}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "outer"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {"total_token_usage": usage(8, 0, 2, 0, 10)}}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "inner"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "inner prompt"}
            }),
            // Steering messages do not replace the first preview for a turn.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "inner steering"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "turn_context",
                "payload": {"turn_id": "outer", "model": "outer-model"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {"total_token_usage": usage(16, 0, 4, 0, 20)}}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "inner"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "outer followup"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {"total_token_usage": usage(24, 0, 6, 0, 30)}}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "outer"}
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    let outer = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "outer")
        .unwrap();
    let inner = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "inner")
        .unwrap();

    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 30);
    assert_eq!(outer.token_usage.total_tokens, 20);
    assert_eq!(inner.token_usage.total_tokens, 10);
    assert_eq!(outer.status, TurnStatus::Completed);
    assert_eq!(inner.status, TurnStatus::Completed);
    assert_eq!(outer.message_preview.as_deref(), Some("outer followup"));
    assert_eq!(inner.message_preview.as_deref(), Some("inner prompt"));
}

#[test]
fn associates_only_active_or_explicit_messages_without_guessing_a_future_turn() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp
        .path()
        .join("sessions/rollout-message-association.jsonl");
    let long_message = "x".repeat(80);
    let unassigned_message = "t".repeat(120);
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "message-thread", "timestamp": timestamp(now)}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "turn-1"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "turn-1"}
            }),
            // With no active turn, this cannot be assigned safely.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": unassigned_message}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "turn-2"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "turn-2"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "turn-3"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": long_message}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "turn-3"}
            }),
            // A future payload may provide an explicit turn id even after completion.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "turn_id": "turn-1", "message": "late explicit prompt"}
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    let turn_1 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "turn-1")
        .unwrap();
    let turn_2 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "turn-2")
        .unwrap();
    let turn_3 = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "turn-3")
        .unwrap();

    assert_eq!(
        turn_1.message_preview.as_deref(),
        Some("late explicit prompt")
    );
    assert_eq!(dataset.tasks[0].title.chars().count(), 96);
    assert!(dataset.tasks[0].title.ends_with("..."));
    assert_eq!(turn_2.message_preview, None);
    assert_eq!(turn_3.message_preview.as_ref().unwrap().chars().count(), 72);
    assert!(turn_3.message_preview.as_ref().unwrap().ends_with("..."));
}

#[test]
fn parses_response_item_user_messages_without_treating_internal_context_as_prompts() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp
        .path()
        .join("sessions/rollout-response-item-messages.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "response-thread"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "response-turn"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "# AGENTS.md instructions for /work/project\n<INSTRUCTIONS>ignore</INSTRUCTIONS>"},
                        {"type": "input_text", "text": "<environment_context>generated</environment_context>"},
                        {"type": "input_text", "text": "<recommended_plugins>generated</recommended_plugins>"}
                    ],
                    "internal_chat_message_metadata_passthrough": {"turn_id": "response-turn"}
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "turn_context",
                "payload": {"turn_id": "response-turn", "model": "gpt-response"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "# Files mentioned by the user:\n\n## chart.png: /tmp/chart.png\n\n## My request:\nInspect the attached image"},
                        {"type": "input_image", "image_url": "data:image/png;base64,ignored"},
                        {"type": "input_text", "text": "and report the mismatch"}
                    ],
                    "internal_chat_message_metadata_passthrough": {"turn_id": "response-turn"}
                }
            }),
            // Steering within the same turn does not replace its first prompt.
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "also check the labels"}],
                    "internal_chat_message_metadata_passthrough": {"turn_id": "response-turn"}
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "response-turn"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "mixed-turn"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "raw fallback prompt"}],
                    "internalChatMessageMetadataPassthrough": {"turnId": "mixed-turn"}
                }
            }),
            // Older Codex versions emit both forms. The canonical event_msg
            // preview wins without creating a second turn message.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "user_message",
                    "turn_id": "mixed-turn",
                    "message": "# Files mentioned by the user:\n\n## chart.png: /tmp/chart.png\n\n## My request for Codex:\ncanonical mixed prompt"
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "mixed-turn"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "nested-outer"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "nested canonical prompt"}],
                    "internal_chat_message_metadata_passthrough": {"turn_id": "nested-outer"}
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "nested-inner"}
            }),
            // A legacy duplicate without a turn id follows the explicit
            // response item while another turn is at the top of the stack.
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "nested canonical prompt"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "nested-inner"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "nested-outer"}
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(
        dataset.tasks[0].title,
        "Inspect the attached image and report the mismatch"
    );
    let response_turn = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "response-turn")
        .unwrap();
    let mixed_turn = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "mixed-turn")
        .unwrap();
    let nested_outer = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "nested-outer")
        .unwrap();
    let nested_inner = dataset
        .turns
        .iter()
        .find(|turn| turn.turn_id == "nested-inner")
        .unwrap();
    assert_eq!(
        response_turn.message_preview.as_deref(),
        Some("Inspect the attached image and report the mismatch")
    );
    assert_eq!(
        mixed_turn.message_preview.as_deref(),
        Some("canonical mixed prompt")
    );
    assert_eq!(
        nested_outer.message_preview.as_deref(),
        Some("nested canonical prompt")
    );
    assert_eq!(nested_inner.message_preview, None);

    let mut redacted = config(temp.path());
    redacted.redact_content = true;
    let redacted = scan_rollouts(&redacted, now).unwrap();
    assert_eq!(redacted.tasks[0].title, "[redacted]");
    assert!(
        redacted
            .turns
            .iter()
            .all(|turn| turn.message_preview.is_none())
    );
}

#[test]
fn source_labels_distinguish_clients_roles_and_fallbacks() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let cases = vec![
        (
            "desktop-thread",
            json!({
                "id": "desktop-thread",
                "source": "vscode",
                "originator": "Codex Desktop",
                "thread_source": "user"
            }),
            "desktop",
        ),
        (
            "cli-thread",
            json!({
                "id": "cli-thread",
                "source": "cli",
                "originator": "codex-tui",
                "thread_source": "user"
            }),
            "cli",
        ),
        (
            "subagent-thread",
            json!({
                "id": "subagent-thread",
                "source": {"subagent": {"other": "worker"}},
                "originator": "Codex Desktop",
                "thread_source": "subagent"
            }),
            "subagent",
        ),
        (
            "fallback-thread",
            json!({"id": "fallback-thread", "source": "exec"}),
            "exec",
        ),
    ];

    for (index, (_, payload, _)) in cases.iter().enumerate() {
        write_jsonl(
            &temp
                .path()
                .join(format!("sessions/rollout-source-{index}.jsonl")),
            &[json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": payload
            })],
            false,
        );
    }

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    for (thread_id, _, expected) in cases {
        let task = dataset
            .tasks
            .iter()
            .find(|task| task.thread_id == thread_id)
            .unwrap();
        assert_eq!(task.source.as_deref(), Some(expected));
    }
}

#[test]
fn joins_exact_spawn_and_interacted_agent_activity_to_parent_turns() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::from_timestamp_millis(UtcTimestamp::now().timestamp_millis()).unwrap();
    let requested_at = now - SignedDuration::seconds(4);
    let started_at = now - SignedDuration::seconds(3);
    let interacted_at = now - SignedDuration::seconds(1);
    write_jsonl(
        &temp.path().join("sessions/rollout-parent.jsonl"),
        &[
            json!({
                "timestamp": timestamp(requested_at),
                "type": "session_meta",
                "payload": {"id": "parent-thread", "source": "vscode"}
            }),
            json!({
                "timestamp": timestamp(requested_at),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "spawn-turn"}
            }),
            json!({
                "timestamp": timestamp(requested_at),
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "spawn_agent",
                    "call_id": "call-spawn",
                    "internal_chat_message_metadata_passthrough": {"turn_id": "spawn-turn"}
                }
            }),
            json!({
                "timestamp": timestamp(started_at),
                "type": "event_msg",
                "payload": {
                    "type": "sub_agent_activity",
                    "kind": "started",
                    "event_id": "call-spawn",
                    "agent_thread_id": "child-thread",
                    "occurred_at_ms": started_at.timestamp_millis()
                }
            }),
            json!({
                "timestamp": timestamp(started_at),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "spawn-turn"}
            }),
            json!({
                "timestamp": timestamp(interacted_at),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "followup-turn"}
            }),
            json!({
                "timestamp": timestamp(interacted_at),
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "followup_task",
                    "call_id": "call-followup",
                    "internalChatMessageMetadataPassthrough": {"turnId": "followup-turn"}
                }
            }),
            json!({
                "timestamp": timestamp(interacted_at),
                "type": "event_msg",
                "payload": {
                    "type": "sub_agent_activity",
                    "kind": "interacted",
                    "eventId": "call-followup",
                    "agentThreadId": "child-thread",
                    "occurredAtMs": interacted_at.timestamp_millis()
                }
            }),
            json!({
                "timestamp": timestamp(interacted_at),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "followup-turn"}
            }),
        ],
        false,
    );
    write_jsonl(
        &temp.path().join("sessions/rollout-child.jsonl"),
        &[json!({
            "timestamp": timestamp(started_at),
            "type": "session_meta",
            "payload": {
                "id": "child-thread",
                "source": {"subagent": {"thread_spawn": {
                    "parent_thread_id": "parent-thread",
                    "agent_role": null
                }}},
                "thread_source": "subagent"
            }
        })],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(dataset.agent_interactions.len(), 2);
    let spawn = dataset
        .agent_interactions
        .iter()
        .find(|interaction| interaction.kind == AgentInteractionKind::SpawnStarted)
        .unwrap();
    assert_eq!(spawn.parent_thread_id, "parent-thread");
    assert_eq!(spawn.parent_turn_id, "spawn-turn");
    assert_eq!(spawn.child_thread_id, "child-thread");
    assert_eq!(spawn.call_id, "call-spawn");
    assert_eq!(spawn.requested_at, Some(requested_at));
    assert_eq!(spawn.occurred_at, Some(started_at));
    assert_eq!(spawn.provenance, Provenance::LocalExact);

    let interacted = dataset
        .agent_interactions
        .iter()
        .find(|interaction| interaction.kind == AgentInteractionKind::Interacted)
        .unwrap();
    assert_eq!(interacted.parent_turn_id, "followup-turn");
    assert_eq!(interacted.child_thread_id, "child-thread");
    assert_eq!(interacted.provenance, Provenance::LocalExact);
    let serialized = serde_json::to_value(spawn).unwrap();
    assert_eq!(serialized["kind"], "spawn_started");
    assert_eq!(serialized["parentTurnId"], "spawn-turn");
    assert_eq!(serialized["childThreadId"], "child-thread");

    let mut redacted = config(temp.path());
    redacted.redact_content = true;
    let redacted = scan_rollouts(&redacted, now).unwrap();
    assert_eq!(redacted.agent_interactions, dataset.agent_interactions);
}

#[test]
fn collaborative_output_speed_unions_parallel_local_request_windows() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |seconds| now + SignedDuration::seconds(seconds);
    let record = |seconds, kind: &str, payload: Value| json!({"timestamp": timestamp(at(seconds)), "type": kind, "payload": payload});
    let event = |seconds, payload| record(seconds, "event_msg", payload);
    let start = |seconds, turn: &str| {
        [
            event(
                seconds,
                json!({"type": "task_started", "turn_id": turn,
                "started_at": timestamp(at(seconds))}),
            ),
            record(
                seconds,
                "turn_context",
                json!({"turn_id": turn, "model": "gpt-5.4"}),
            ),
        ]
    };
    let complete =
        |seconds, turn: &str| event(seconds, json!({"type": "task_complete", "turn_id": turn}));
    let spawn = |seconds, turn: &str, call: &str| {
        record(
            seconds,
            "response_item",
            json!({"type": "function_call", "name": "spawn_agent",
            "call_id": call, "internal_chat_message_metadata_passthrough": {"turn_id": turn}}),
        )
    };
    let spawned = |seconds, call: &str, child: &str| {
        event(
            seconds,
            json!({"type": "sub_agent_activity", "kind": "started", "event_id": call,
            "agent_thread_id": child, "occurred_at_ms": at(seconds).timestamp_millis()}),
        )
    };
    let request = |seconds, thread: &str, turn: &str, response: &str, tokens| {
        record(
            seconds,
            "token_usage_record",
            json!({"thread_id": thread, "turn_id": turn,
            "response_id": response, "usage": usage(30, 0, tokens, 5, 30 + tokens)}),
        )
    };

    let root_turn = "root-turn";
    let child_turn = "child-turn";
    let leaf_turn = "leaf-turn";
    let fork_turn = "fork-turn";
    let mut root = vec![record(0, "session_meta", json!({"id": "root"}))];
    root.extend(start(0, root_turn));
    root.extend([
        spawn(1, root_turn, "spawn-child"),
        spawned(2, "spawn-child", "child"),
        spawned(2, "spawn-child", "child"),
        request(4, "root", root_turn, "root-first", 400),
        event(
            4,
            json!({"type": "token_count", "info": {
                "last_token_usage": usage(30, 0, 400, 5, 430),
                "total_token_usage": usage(30, 0, 400, 5, 430)
            }}),
        ),
        record(
            10,
            "response_item",
            json!({"type": "function_call_output",
            "call_id": "spawn-child", "output": "Child started"}),
        ),
        request(12, "root", root_turn, "root-second", 250),
        complete(15, root_turn),
    ]);
    write_jsonl(
        &temp.path().join("sessions/rollout-root.jsonl"),
        &root,
        false,
    );

    let mut child = vec![record(
        2,
        "session_meta",
        json!({
            "id": "child", "timestamp": timestamp(at(2)), "thread_source": "subagent",
            "source": {"subagent": {"thread_spawn": {"parent_thread_id": "root", "agent_role": null}}}
        }),
    )];
    child.extend(start(2, child_turn));
    child.extend([
        spawn(5, child_turn, "spawn-leaf"),
        request(6, "child", child_turn, "child-first", 450),
        spawned(8, "spawn-leaf", "leaf"),
        complete(9, child_turn),
    ]);
    write_jsonl(
        &temp.path().join("sessions/rollout-child.jsonl"),
        &child,
        false,
    );

    // The locally observed call and activity prove the edge without child metadata.
    let mut leaf = vec![record(8, "session_meta", json!({"id": "leaf"}))];
    leaf.extend(start(8, leaf_turn));
    leaf.extend([
        request(9, "leaf", leaf_turn, "leaf-first", 250),
        complete(9, leaf_turn),
    ]);
    write_jsonl(
        &temp.path().join("sessions/rollout-leaf.jsonl"),
        &leaf,
        false,
    );

    let mut fork = vec![record(
        13,
        "session_meta",
        json!({
            "id": "fork", "timestamp": timestamp(at(13)), "source": "vscode", "forked_from_id": "root"
        }),
    )];
    fork.extend(start(13, fork_turn));
    fork.extend([
        request(15, "fork", fork_turn, "fork-first", 700),
        complete(15, fork_turn),
    ]);
    write_jsonl(
        &temp.path().join("sessions/rollout-fork.jsonl"),
        &fork,
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), at(16)).unwrap();
    assert_eq!(dataset.calls.len(), 5);
    assert_eq!(dataset.agent_interactions.len(), 2);
    let task = |thread: &str| {
        dataset
            .tasks
            .iter()
            .find(|task| task.thread_id == thread)
            .unwrap()
    };
    let own = |turn: &str| {
        dataset
            .turns
            .iter()
            .find(|record| record.turn_id == turn)
            .unwrap()
            .estimated_output_speed
            .unwrap()
    };
    for (turn_id, output, duration, count) in [
        (root_turn, 650, 6_000, 2),
        (child_turn, 450, 4_000, 1),
        (leaf_turn, 250, 1_000, 1),
        (fork_turn, 700, 2_000, 1),
    ] {
        let speed = own(turn_id);
        assert_eq!(
            (speed.output_tokens, speed.duration_ms, speed.request_count),
            (output, duration, count)
        );
    }
    let root_speed = task("root").estimated_output_speed_with_subagents.unwrap();
    assert_eq!(root_speed.output_tokens, 1_350);
    assert_eq!(root_speed.duration_ms, 9_000);
    assert_eq!(root_speed.request_count, 4);
    assert_eq!(root_speed.tokens_per_second, 150.0);

    let child_speed = task("child").estimated_output_speed_with_subagents.unwrap();
    assert_eq!(child_speed.output_tokens, 700);
    assert_eq!(child_speed.duration_ms, 5_000);
    assert_eq!(child_speed.request_count, 2);
    assert_eq!(child_speed.tokens_per_second, 140.0);
    assert!(task("leaf").estimated_output_speed_with_subagents.is_none());
    assert!(task("fork").estimated_output_speed_with_subagents.is_none());
}

#[test]
fn collaborative_turn_output_speed_tracks_only_attributed_child_turns() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |seconds| now + SignedDuration::seconds(seconds);
    let record = |seconds, kind: &str, payload: Value| json!({"timestamp": timestamp(at(seconds)), "type": kind, "payload": payload});
    let event = |seconds, payload| record(seconds, "event_msg", payload);
    let start = |seconds, turn: &str, parent_turn: Option<&str>| {
        let root_turn = parent_turn.unwrap_or(turn);
        [
            event(
                seconds,
                json!({"type": "task_started", "turn_id": turn, "root_turn_id": root_turn,
                "started_at": timestamp(at(seconds)), "turn_attribution": {
                    "turn_id": turn, "parent_turn_id": parent_turn, "root_turn_id": root_turn,
                    "initiating_agent_path": parent_turn.map(|_| "/root"), "turn_trigger": "composer"
                }}),
            ),
            record(
                seconds,
                "turn_context",
                json!({"turn_id": turn, "model": "gpt-5.4"}),
            ),
        ]
    };
    let request = |seconds, thread: &str, turn: &str, root_turn: &str, output| {
        record(
            seconds,
            "token_usage_record",
            json!({"thread_id": thread, "session_id": "scope-root", "turn_id": turn,
                "root_turn_id": root_turn, "response_id": format!("response-{turn}"),
                "usage": usage(100, 0, output, 10, 100 + output)}),
        )
    };
    let complete =
        |seconds, turn: &str| event(seconds, json!({"type": "task_complete", "turn_id": turn}));
    let interaction = |turn: &str, call: &str, name: &str, kind: &str, called, delivered| {
        [
            record(
                called,
                "response_item",
                json!({"type": "function_call", "name": name, "call_id": call,
                    "internal_chat_message_metadata_passthrough": {"turn_id": turn}}),
            ),
            event(
                delivered,
                json!({"type": "item_completed", "thread_id": "scope-root", "turn_id": turn,
                    "started_at_ms": at(called).timestamp_millis(),
                    "completed_at_ms": at(delivered).timestamp_millis(),
                    "item": {"type": "SubAgentActivity", "id": call, "kind": kind,
                        "agent_thread_id": "scope-child", "agent_path": "/root/worker"}}),
            ),
        ]
    };

    let init = "root-initial";
    let followup = "root-followup";
    let child_init = "child-initial";
    let child_followup = "child-followup";
    let unassigned = "child-unassigned";
    let contradictory = "child-contradictory";
    let mut root_records = vec![record(
        0,
        "session_meta",
        json!({"id": "scope-root", "agent_path": "/root"}),
    )];
    root_records.extend(start(0, init, None));
    root_records.extend(interaction(
        init,
        "spawn-call",
        "spawn_agent",
        "started",
        1,
        2,
    ));
    root_records.extend([request(4, "scope-root", init, init, 300), complete(5, init)]);
    root_records.extend(start(15, followup, None));
    root_records.extend(interaction(
        followup,
        "followup-call",
        "followup_task",
        "interacted",
        16,
        17,
    ));
    root_records.extend([
        request(19, "scope-root", followup, followup, 300),
        complete(30, followup),
    ]);
    write_jsonl(
        &temp.path().join("sessions/rollout-scope-root.jsonl"),
        &root_records,
        false,
    );

    let mut child_records = vec![record(
        2,
        "session_meta",
        json!({
            "id": "scope-child", "timestamp": timestamp(at(2)), "agent_path": "/root/worker",
            "source": {"subagent": {"thread_spawn": {"parent_thread_id": "scope-root", "agent_role": null}}}
        }),
    )];
    child_records.extend(start(2, child_init, Some(init)));
    child_records.extend([
        request(6, "scope-child", child_init, init, 300),
        complete(6, child_init),
    ]);
    child_records.extend(start(17, child_followup, Some(followup)));
    child_records.extend([
        request(21, "scope-child", child_followup, followup, 450),
        complete(21, child_followup),
    ]);
    // This child work happens while the second parent turn is still open, but
    // its own root and absence of a parent record establish no delegation.
    child_records.extend(start(22, unassigned, None));
    child_records.extend([
        request(24, "scope-child", unassigned, unassigned, 900),
        complete(24, unassigned),
    ]);
    let [mut contradictory_start, contradictory_context] = start(25, contradictory, Some(followup));
    contradictory_start["payload"]["root_turn_id"] = json!(init);
    contradictory_start["payload"]["turn_attribution"]["root_turn_id"] = json!(init);
    child_records.extend([
        contradictory_start,
        contradictory_context,
        request(27, "scope-child", contradictory, init, 700),
        complete(27, contradictory),
    ]);
    // A later copy disagrees with the original attribution for this turn.
    let replay_conflict = "child-conflicting-replay";
    child_records.extend(start(28, replay_conflict, Some(followup)));
    let [mut conflicting_start, _] = start(31, replay_conflict, Some(followup));
    conflicting_start["payload"]["turn_attribution"]["root_turn_id"] = json!(init);
    child_records.extend([
        request(30, "scope-child", replay_conflict, followup, 800),
        complete(30, replay_conflict),
        conflicting_start,
    ]);
    write_jsonl(
        &temp.path().join("sessions/rollout-scope-child.jsonl"),
        &child_records,
        false,
    );

    let mut config = config(temp.path());
    config.rollout_cache_dir = Some(temp.path().join("cache"));
    let dataset = scan_rollouts(&config, at(32)).unwrap();
    let mut reopened = RolloutCache::new();
    let cached = reopened.scan(&config, at(32)).unwrap();
    assert_eq!(reopened.last_refresh().disk_exact_reused_files, 2);
    assert_eq!(cached.turns, dataset.turns);
    assert_eq!(dataset.calls.len(), 7);
    let turn = |id: &str| {
        dataset
            .turns
            .iter()
            .find(|turn| turn.turn_id == id)
            .unwrap()
    };
    let initial_speed = turn(init).estimated_output_speed_with_subagents.unwrap();
    assert_eq!(initial_speed.output_tokens, 600);
    assert_eq!(initial_speed.duration_ms, 6_000);
    assert_eq!(initial_speed.request_count, 2);
    assert_eq!(initial_speed.tokens_per_second, 100.0);

    let followup_speed = turn(followup)
        .estimated_output_speed_with_subagents
        .unwrap();
    assert_eq!(followup_speed.output_tokens, 750);
    assert_eq!(followup_speed.duration_ms, 6_000);
    assert_eq!(followup_speed.request_count, 2);
    assert_eq!(followup_speed.tokens_per_second, 125.0);
    assert_eq!(
        turn(followup).estimated_output_speed.unwrap().output_tokens,
        300
    );
    assert_eq!(
        turn(unassigned)
            .estimated_output_speed
            .unwrap()
            .output_tokens,
        900
    );
    assert_eq!(
        turn(contradictory)
            .estimated_output_speed
            .unwrap()
            .output_tokens,
        700
    );
    assert_eq!(
        turn(replay_conflict)
            .estimated_output_speed
            .unwrap()
            .output_tokens,
        800
    );
    assert!(
        turn(unassigned)
            .estimated_output_speed_with_subagents
            .is_none()
    );
}

#[test]
fn joins_agent_activity_when_the_activity_precedes_its_function_call() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    write_jsonl(
        &temp.path().join("sessions/rollout-parent.jsonl"),
        &[
            json!({
                "timestamp": timestamp(now - SignedDuration::seconds(3)),
                "type": "session_meta",
                "payload": {"id": "parent-thread", "source": "vscode"}
            }),
            json!({
                "timestamp": timestamp(now - SignedDuration::seconds(2)),
                "type": "event_msg",
                "payload": {
                    "type": "sub_agent_activity",
                    "kind": "started",
                    "event_id": "call-out-of-order",
                    "agent_thread_id": "child-thread"
                }
            }),
            json!({
                "timestamp": timestamp(now - SignedDuration::seconds(1)),
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "spawn_agent",
                    "call_id": "call-out-of-order",
                    "internal_chat_message_metadata_passthrough": {"turn_id": "parent-turn"}
                }
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(dataset.agent_interactions.len(), 1);
    assert_eq!(dataset.agent_interactions[0].parent_turn_id, "parent-turn");
    assert_eq!(
        dataset.agent_interactions[0].child_thread_id,
        "child-thread"
    );
}

#[test]
fn rejects_malformed_mismatched_and_contradictory_agent_links() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    write_jsonl(
        &temp.path().join("sessions/rollout-parent.jsonl"),
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "parent-thread", "source": "vscode"}
            }),
            // A call without an explicit parent turn is not attributable.
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {"type": "function_call", "name": "spawn_agent", "call_id": "call-no-turn"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "sub_agent_activity", "kind": "started", "event_id": "call-no-turn", "agent_thread_id": "child-no-turn"}
            }),
            // Both halves are well-formed but their opaque ids do not match.
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {
                    "type": "function_call", "name": "spawn_agent", "call_id": "call-left",
                    "internal_chat_message_metadata_passthrough": {"turn_id": "turn-left"}
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "sub_agent_activity", "kind": "started", "event_id": "call-right", "agent_thread_id": "child-mismatch"}
            }),
            // Matching event ids still cannot override contradictory child metadata.
            json!({
                "timestamp": timestamp(now),
                "type": "response_item",
                "payload": {
                    "type": "function_call", "name": "spawn_agent", "call_id": "call-contradictory",
                    "internal_chat_message_metadata_passthrough": {"turn_id": "turn-contradictory"}
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "sub_agent_activity", "kind": "started", "event_id": "call-contradictory", "agent_thread_id": "child-contradictory"}
            }),
        ],
        false,
    );
    write_jsonl(
        &temp.path().join("sessions/rollout-child.jsonl"),
        &[json!({
            "timestamp": timestamp(now),
            "type": "session_meta",
            "payload": {
                "id": "child-contradictory",
                "source": {"subagent": {"thread_spawn": {"parent_thread_id": "different-parent"}}},
                "thread_source": "subagent"
            }
        })],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert!(dataset.agent_interactions.is_empty());
}

#[test]
fn deduplicates_identical_agent_evidence_and_omits_ambiguous_links() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let call = |call_id: &str, turn_id: &str| {
        json!({
            "timestamp": timestamp(now),
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "spawn_agent",
                "call_id": call_id,
                "internal_chat_message_metadata_passthrough": {"turn_id": turn_id}
            }
        })
    };
    let activity = |call_id: &str, child_thread_id: &str| {
        json!({
            "timestamp": timestamp(now),
            "type": "event_msg",
            "payload": {
                "type": "sub_agent_activity",
                "kind": "started",
                "event_id": call_id,
                "agent_thread_id": child_thread_id
            }
        })
    };
    write_jsonl(
        &temp.path().join("sessions/rollout-parent.jsonl"),
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "parent-thread", "source": "vscode"}
            }),
            // Replayed identical evidence must collapse to one exact edge.
            call("call-duplicate", "turn-duplicate"),
            call("call-duplicate", "turn-duplicate"),
            activity("call-duplicate", "child-duplicate"),
            activity("call-duplicate", "child-duplicate"),
            // One call id claiming two turns is ambiguous.
            call("call-turn-conflict", "turn-left"),
            call("call-turn-conflict", "turn-right"),
            activity("call-turn-conflict", "child-turn-conflict"),
            // One event id claiming two children is ambiguous.
            call("call-child-conflict", "turn-child-conflict"),
            activity("call-child-conflict", "child-left"),
            activity("call-child-conflict", "child-right"),
            // A child cannot have two different initial parent-turn edges.
            call("call-shared-one", "turn-shared-one"),
            activity("call-shared-one", "child-shared"),
            call("call-shared-two", "turn-shared-two"),
            activity("call-shared-two", "child-shared"),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(dataset.agent_interactions.len(), 1);
    let interaction = &dataset.agent_interactions[0];
    assert_eq!(interaction.call_id, "call-duplicate");
    assert_eq!(interaction.parent_turn_id, "turn-duplicate");
    assert_eq!(interaction.child_thread_id, "child-duplicate");
}

#[test]
fn legacy_subagent_parent_metadata_does_not_fabricate_a_turn_link() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    write_jsonl(
        &temp.path().join("sessions/rollout-child.jsonl"),
        &[json!({
            "timestamp": timestamp(now),
            "type": "session_meta",
            "payload": {
                "id": "legacy-child",
                "parent_thread_id": "legacy-parent",
                "source": {"subagent": {"other": "worker"}},
                "thread_source": "subagent"
            }
        })],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(
        dataset.tasks[0].parent_thread_id.as_deref(),
        Some("legacy-parent")
    );
    assert!(dataset.agent_interactions.is_empty());
}

#[test]
fn preserves_direct_parent_chains_and_metadata_fallback_priority() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let root_id = "root-thread";
    let child_id = "child-thread";
    let grandchild_id = "grandchild-thread";
    let nested_id = "nested-only-thread";
    let self_id = "self-parent-thread";
    let ordinary_fork_id = "ordinary-user-fork";

    let root_started = now - SignedDuration::minutes(10);
    write_jsonl(
        &temp.path().join("sessions/rollout-root.jsonl"),
        &simple_task_rollout(
            root_started,
            json!({
                "id": root_id,
                "session_id": root_id,
                "timestamp": timestamp(root_started),
                "source": "vscode"
            }),
            "root-turn",
            "root task",
        ),
        false,
    );

    let child_started = now - SignedDuration::minutes(8);
    write_jsonl(
        &temp.path().join("sessions/rollout-child.jsonl"),
        &simple_task_rollout(
            child_started,
            json!({
                "id": child_id,
                "session_id": root_id,
                "forked_from_id": root_id,
                "timestamp": timestamp(child_started),
                "source": {"subagent": {"other": "worker"}},
                "thread_source": "subagent"
            }),
            "child-turn",
            "child task",
        ),
        false,
    );

    let grandchild_started = now - SignedDuration::minutes(6);
    write_jsonl(
        &temp.path().join("sessions/rollout-grandchild.jsonl"),
        &simple_task_rollout(
            grandchild_started,
            json!({
                "id": grandchild_id,
                "session_id": root_id,
                "parentThreadId": child_id,
                "forkedFromId": root_id,
                "timestamp": timestamp(grandchild_started),
                "source": {"subagent": {"other": "worker"}},
                "threadSource": "subagent"
            }),
            "grandchild-turn",
            "grandchild task",
        ),
        false,
    );

    let nested_started = now - SignedDuration::minutes(4);
    write_jsonl(
        &temp.path().join("sessions/rollout-nested.jsonl"),
        &simple_task_rollout(
            nested_started,
            json!({
                "id": nested_id,
                "session_id": root_id,
                "parent_thread_id": root_id,
                "forked_from_id": root_id,
                "timestamp": timestamp(nested_started),
                "source": {"subAgent": {"threadSpawn": {
                    "parentThreadId": child_id
                }}},
                "threadSource": "subagent"
            }),
            "nested-turn",
            "nested fallback task",
        ),
        false,
    );

    let ordinary_started = now - SignedDuration::minutes(3);
    write_jsonl(
        &temp.path().join("sessions/rollout-ordinary-fork.jsonl"),
        &simple_task_rollout(
            ordinary_started,
            json!({
                "id": ordinary_fork_id,
                "session_id": root_id,
                "forked_from_id": root_id,
                "timestamp": timestamp(ordinary_started),
                "source": "vscode",
                "thread_source": "user"
            }),
            "ordinary-fork-turn",
            "ordinary user fork",
        ),
        false,
    );

    let self_started = now - SignedDuration::minutes(2);
    write_jsonl(
        &temp.path().join("sessions/rollout-self.jsonl"),
        &simple_task_rollout(
            self_started,
            json!({
                "id": self_id,
                "session_id": root_id,
                "parent_thread_id": self_id,
                "timestamp": timestamp(self_started),
                "source": {"subagent": {"thread_spawn": {
                    "parent_thread_id": self_id
                }}},
                "thread_source": "subagent"
            }),
            "self-turn",
            "self parent task",
        ),
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    let parent_of = |thread_id: &str| {
        dataset
            .tasks
            .iter()
            .find(|task| task.thread_id == thread_id)
            .unwrap()
            .parent_thread_id
            .as_deref()
    };

    assert_eq!(parent_of(root_id), None);
    assert_eq!(parent_of(child_id), Some(root_id));
    assert_eq!(parent_of(grandchild_id), Some(child_id));
    assert_eq!(parent_of(nested_id), Some(child_id));
    assert_eq!(parent_of(ordinary_fork_id), None);
    assert_eq!(parent_of(self_id), None);
}

#[test]
fn upgrades_parent_priority_when_a_thread_spans_multiple_rollout_files() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let thread_id = "child-thread";
    let root_id = "root-thread";
    let direct_parent_id = "direct-parent-thread";
    let old_path = temp.path().join("sessions/rollout-01-old-fork.jsonl");
    let new_path = temp.path().join("sessions/rollout-02-new-nested.jsonl");

    write_jsonl(
        &old_path,
        &simple_task_rollout(
            now - SignedDuration::minutes(2),
            json!({
                "id": thread_id,
                "forked_from_id": root_id,
                "timestamp": timestamp(now - SignedDuration::minutes(2)),
                "source": {"subagent": {"other": "worker"}},
                "thread_source": "subagent"
            }),
            "old-turn",
            "old task",
        ),
        false,
    );
    write_jsonl(
        &new_path,
        &simple_task_rollout(
            now - SignedDuration::minutes(1),
            json!({
                "id": thread_id,
                "parent_thread_id": root_id,
                "forked_from_id": root_id,
                "timestamp": timestamp(now - SignedDuration::minutes(1)),
                "source": {"subagent": {"thread_spawn": {
                    "parent_thread_id": direct_parent_id
                }}},
                "thread_source": "subagent"
            }),
            "new-turn",
            "new task",
        ),
        false,
    );

    let modified = SystemTime::now();
    File::options()
        .write(true)
        .open(&old_path)
        .unwrap()
        .set_modified(modified - Duration::from_secs(2))
        .unwrap();
    File::options()
        .write(true)
        .open(&new_path)
        .unwrap()
        .set_modified(modified - Duration::from_secs(1))
        .unwrap();

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    let task = dataset
        .tasks
        .iter()
        .find(|task| task.thread_id == thread_id)
        .unwrap();

    assert_eq!(task.parent_thread_id.as_deref(), Some(direct_parent_id));
}

#[test]
fn task_record_parent_id_is_optional_in_legacy_json_and_uses_camel_case() {
    let legacy = json!({
        "threadId": "legacy-thread",
        "title": "legacy task",
        "cwd": null,
        "source": null,
        "createdAt": null,
        "updatedAt": null,
        "status": "completed",
        "statusProvenance": "local_exact",
        "statusConfidence": "high",
        "tokenUsage": {
            "inputTokens": 0,
            "cachedInputTokens": 0,
            "outputTokens": 0,
            "reasoningOutputTokens": 0,
            "totalTokens": 0
        },
        "turnCount": 0,
        "windowTokenUsage": {
            "inputTokens": 0,
            "cachedInputTokens": 0,
            "outputTokens": 0,
            "reasoningOutputTokens": 0,
            "totalTokens": 0
        },
        "localTokenSharePercent": 0.0,
        "estimatedQuotaPercent": 0.0,
        "quotaConfidence": "unknown"
    });

    let mut task: TaskRecord = serde_json::from_value(legacy).unwrap();
    assert_eq!(task.parent_thread_id, None);
    assert!(!task.archived);
    assert!(
        serde_json::to_value(&task)
            .unwrap()
            .get("parentThreadId")
            .is_none()
    );

    task.parent_thread_id = Some("parent-thread".to_string());
    let serialized = serde_json::to_value(task).unwrap();
    assert_eq!(serialized["parentThreadId"], "parent-thread");
    assert_eq!(serialized["archived"], false);
}

#[test]
fn child_native_usage_starts_own_history_without_a_task_started_event() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |seconds| timestamp(now - SignedDuration::seconds(seconds));
    let request = |seconds, owner: &str| {
        json!({
            "type": "token_usage_record", "timestamp": at(seconds),
            "payload": {"thread_id": owner, "turn_id": owner, "response_id": owner,
                        "usage": usage(100, 0, 300, 0, 400)}
        })
    };
    let mut foreign = request(4, "parent");
    foreign["thread_id"] = json!("child");
    let mut contradictory = request(3, "child");
    contradictory["payload"]["threadId"] = json!("parent");
    write_jsonl(
        &temp.path().join("sessions/rollout-child.jsonl"),
        &[
            json!({"type": "session_meta", "timestamp": at(5), "payload": {
                "id": "child", "source": {"subagent": {"thread_spawn": {"parent_thread_id": "parent"}}}
            }}),
            foreign,
            contradictory,
            json!({"type": "token_usage_record", "timestamp": at(3), "payload": {
                "thread_id": "child", "turn_id": "incomplete"
            }}),
            json!({"type": "token_usage_record", "timestamp": at(3), "payload": {
                "threadId": "child", "turn_id": "child", "response_id": "bad",
                "usage": {"input_tokens": -100}
            }}),
            json!({"type": "event_msg", "timestamp": at(2), "payload": {
                "type": "user_message", "message": "inherited parent prompt", "turn_id": "parent"
            }}),
            json!({"type": "event_msg", "timestamp": at(2), "payload": {
                "type": "token_count", "turn_id": "parent",
                "info": {"total_token_usage": usage(100, 0, 400, 0, 500)}
            }}),
            request(1, "child"),
            json!({"type": "event_msg", "timestamp": at(0), "payload": {
                "type": "task_complete", "turn_id": "child"
            }}),
        ],
        false,
    );
    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(dataset.stats.skipped_lines, 2);
    assert_eq!(dataset.stats.ambiguous_token_resets, 0);
    assert_eq!(dataset.calls.len(), 1);
    assert_eq!(dataset.calls[0].thread_id, "child");
    assert_eq!(dataset.calls[0].timestamp.to_rfc3339_millis_z(), at(1));
    assert_eq!(dataset.turns.len(), 1);
    assert_eq!(dataset.turns[0].token_usage.total_tokens, 400);
    assert!(dataset.turns[0].message_preview.is_none());
    assert_ne!(dataset.tasks[0].title, "inherited parent prompt");
}

#[test]
fn ignores_embedded_parent_history_but_uses_its_cumulative_token_baseline() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let parent_started = now - SignedDuration::minutes(20);
    let child_created = now - SignedDuration::minutes(2);
    let path = temp.path().join("sessions/2026/07/12/rollout-child.jsonl");
    let child_id = "019f52c6-60d1-72e3-8f3f-b348d83da52e";
    let parent_id = "019f52ac-7a9f-7fd1-8dda-e775ef950785";
    let parent_turn = "019f52ad-ebf8-7820-88e0-57a3c1053e90";
    // Same UUIDv7 millisecond as the child thread but lexically smaller in the
    // random portion. Ownership must use the timestamp, not full UUID order.
    let child_turn = "019f52c6-60d1-7000-8000-000000000001";
    let records = vec![
        // A subagent rollout identifies its owner first.
        json!({
            "timestamp": timestamp(child_created),
            "type": "session_meta",
            "payload": {
                "id": child_id,
                "parent_thread_id": parent_id,
                "timestamp": timestamp(child_created),
                "cwd": "/work/child",
                "source": {"subagent": {"thread_spawn": {
                    "parent_thread_id": parent_id,
                    "agent_role": null
                }}}
            }
        }),
        // Some real rollouts replay parent events before the explicit parent
        // session_meta. Fork metadata must put the parser in foreign mode
        // immediately so these records only contribute a counter baseline.
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(100)),
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": parent_turn, "started_at": parent_started.timestamp()}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(110)),
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "spawn_agent",
                "call_id": "foreign-pre-call",
                "internal_chat_message_metadata_passthrough": {"turn_id": parent_turn}
            }
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(120)),
            "type": "event_msg",
            "payload": {
                "type": "sub_agent_activity",
                "kind": "started",
                "event_id": "foreign-pre-call",
                "agent_thread_id": "foreign-pre-child"
            }
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(150)),
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "foreign parent prompt"}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(200)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(40, 15, 10, 2, 50)}}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(300)),
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": parent_turn}
        }),
        // Codex then replays the parent's metadata and full history into the
        // same physical file before appending the child's own events.
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(1)),
            "type": "session_meta",
            "payload": {"id": parent_id, "timestamp": timestamp(parent_started), "source": "vscode"}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(2)),
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": parent_turn, "started_at": parent_started.timestamp()}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(2_100)),
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "name": "spawn_agent",
                "call_id": "foreign-replayed-call",
                "internal_chat_message_metadata_passthrough": {"turn_id": parent_turn}
            }
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::microseconds(2_200)),
            "type": "event_msg",
            "payload": {
                "type": "sub_agent_activity",
                "kind": "started",
                "event_id": "foreign-replayed-call",
                "agent_thread_id": "foreign-replayed-child"
            }
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(2)),
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": usage(80, 30, 20, 4, 100)},
                "rate_limits": {"limit_id": "codex", "primary": {"used_percent": 40, "window_minutes": 300}}
            }
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(3)),
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": parent_turn}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(4)),
            "type": "event_msg",
            "payload": {
                "type": "thread_settings_applied",
                "thread_settings": {"model": "gpt-child", "service_tier": "priority"}
            }
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(300)),
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": child_turn, "started_at": child_created.timestamp()}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(301)),
            "type": "turn_context",
            "payload": {"turn_id": child_turn, "model": "gpt-child", "effort": "high"}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::milliseconds(302)),
            "type": "event_msg",
            "payload": {"type": "user_message", "message": "implement the child task"}
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::seconds(1)),
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {"total_token_usage": usage(100, 35, 25, 5, 125)},
                "rate_limits": {"limit_id": "codex", "primary": {"used_percent": 41, "window_minutes": 300}}
            }
        }),
        json!({
            "timestamp": timestamp(child_created + SignedDuration::seconds(2)),
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": child_turn}
        }),
    ];
    write_jsonl(&path, &records, false);

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.tasks.len(), 1);
    assert_eq!(dataset.tasks[0].thread_id, child_id);
    assert_eq!(
        dataset.tasks[0].parent_thread_id.as_deref(),
        Some(parent_id)
    );
    assert_eq!(dataset.tasks[0].title, "implement the child task");
    assert_eq!(dataset.tasks[0].source.as_deref(), Some("subagent"));
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 25);
    assert_eq!(dataset.turns.len(), 1);
    assert_eq!(dataset.turns[0].turn_id, child_turn);
    assert_eq!(
        dataset.turns[0].message_preview.as_deref(),
        Some("implement the child task")
    );
    assert_eq!(dataset.turns[0].token_usage.total_tokens, 25);
    assert_eq!(dataset.turns[0].service_tier.as_deref(), Some("priority"));
    assert!(dataset.turns[0].is_fast());
    assert_eq!(dataset.calls.len(), 1);
    assert_eq!(dataset.calls[0].tokens.total_tokens, 25);
    assert_eq!(dataset.calls[0].service_tier.as_deref(), Some("priority"));
    assert!(dataset.agent_interactions.is_empty());
    assert_eq!(dataset.rate_observations.len(), 1);
    assert_eq!(
        dataset.rate_observations[0]
            .primary
            .as_ref()
            .unwrap()
            .used_percent,
        41.0
    );
    assert!(
        dataset
            .warnings
            .iter()
            .all(|warning| !warning.contains("counter reset"))
    );
}

#[test]
fn inherits_only_compatible_plain_subagent_thread_settings() {
    let cases = [
        (
            "priority",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": null}}),
            vec![json!({"model": "gpt-child", "service_tier": "priority"})],
            "gpt-child",
            Some("priority"),
        ),
        (
            "implicit-default",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": null}}),
            vec![json!({"model": "gpt-child", "service_tier": null})],
            "gpt-child",
            Some("default"),
        ),
        (
            "omitted-default",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": null}}),
            vec![json!({"model": "gpt-child"})],
            "gpt-child",
            Some("default"),
        ),
        (
            "newer-omitted-default",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": null}}),
            vec![
                json!({"model": "gpt-child", "service_tier": "priority"}),
                json!({"model": "gpt-child"}),
            ],
            "gpt-child",
            Some("default"),
        ),
        (
            "custom-role",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": "reviewer"}}),
            vec![json!({"model": "gpt-child", "service_tier": "priority"})],
            "gpt-child",
            None,
        ),
        (
            "legacy-metadata",
            json!({"thread_spawn": {"parent_thread_id": "parent"}}),
            vec![json!({"model": "gpt-child", "service_tier": "priority"})],
            "gpt-child",
            None,
        ),
        (
            "model-override",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": null}}),
            vec![json!({"model": "gpt-parent", "service_tier": "priority"})],
            "gpt-child",
            None,
        ),
        (
            "invalid-tier",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": null}}),
            vec![json!({"model": "gpt-child", "service_tier": 42})],
            "gpt-child",
            None,
        ),
        (
            "newer-invalid-clears-priority",
            json!({"thread_spawn": {"parent_thread_id": "parent", "agent_role": null}}),
            vec![
                json!({"model": "gpt-child", "service_tier": "priority"}),
                json!({"model": "gpt-child", "service_tier": 42}),
            ],
            "gpt-child",
            None,
        ),
    ];

    for (name, subagent, settings, child_model, expected_tier) in cases {
        let temp = TempDir::new().unwrap();
        let now = UtcTimestamp::now();
        let child_id = format!("child-{name}");
        let child_turn = format!("turn-{name}");
        let path = temp.path().join(format!("sessions/rollout-{name}.jsonl"));
        let mut records = vec![
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {
                    "id": child_id,
                    "timestamp": timestamp(now),
                    "source": {"subagent": subagent}
                }
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "parent", "timestamp": timestamp(now)}
            }),
        ];
        records.extend(settings.into_iter().map(|settings| {
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {
                    "type": "thread_settings_applied",
                    "thread_settings": settings
                }
            })
        }));
        records.extend([
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "token_count", "info": {"total_token_usage": usage(80, 30, 20, 4, 100)}}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "task_started", "turn_id": child_turn, "started_at": now.timestamp()}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "turn_context",
                    "payload": {"turn_id": child_turn, "model": child_model}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "token_count", "info": {"total_token_usage": usage(100, 35, 25, 5, 125)}}
                }),
            ]);
        write_jsonl(&path, &records, false);

        let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
        assert_eq!(dataset.turns.len(), 1, "{name}");
        assert_eq!(
            dataset.turns[0].service_tier.as_deref(),
            expected_tier,
            "{name}"
        );
        assert_eq!(
            dataset.calls[0].service_tier.as_deref(),
            expected_tier,
            "{name}"
        );
    }
}

#[test]
fn newer_child_settings_override_inherited_thread_spawn_settings() {
    let cases = [
        (
            "priority",
            json!({"model": "gpt-child", "service_tier": "priority"}),
            Some("priority"),
        ),
        (
            "null-default",
            json!({"model": "gpt-child", "service_tier": null}),
            Some("default"),
        ),
        (
            "omitted-default",
            json!({"model": "gpt-child"}),
            Some("default"),
        ),
        (
            "invalid",
            json!({"model": "gpt-child", "service_tier": 42}),
            None,
        ),
    ];

    for (name, child_settings, expected_tier) in cases {
        let temp = TempDir::new().unwrap();
        let now = UtcTimestamp::now();
        let path = temp
            .path()
            .join(format!("sessions/rollout-child-tier-{name}.jsonl"));
        write_jsonl(
            &path,
            &[
                json!({
                    "timestamp": timestamp(now),
                    "type": "session_meta",
                    "payload": {
                        "id": "child",
                        "timestamp": timestamp(now),
                        "source": {"subagent": {"thread_spawn": {
                            "parent_thread_id": "parent",
                            "agent_role": null
                        }}}
                    }
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "session_meta",
                    "payload": {"id": "parent", "timestamp": timestamp(now)}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {
                        "type": "thread_settings_applied",
                        "thread_settings": {"model": "gpt-child", "service_tier": "priority"}
                    }
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "token_count", "info": {"total_token_usage": usage(80, 30, 20, 4, 100)}}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "task_started", "turn_id": "setup-turn", "started_at": now.timestamp()}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "turn_context",
                    "payload": {"turn_id": "setup-turn", "model": "gpt-child"}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "task_complete", "turn_id": "setup-turn"}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {
                        "type": "thread_settings_applied",
                        "thread_settings": {"model": "gpt-child", "service_tier": "priority"}
                    }
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "task_started", "turn_id": "child-turn", "started_at": now.timestamp()}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {
                        "type": "thread_settings_applied",
                        "thread_settings": child_settings
                    }
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "turn_context",
                    "payload": {"turn_id": "child-turn", "model": "gpt-child"}
                }),
                json!({
                    "timestamp": timestamp(now),
                    "type": "event_msg",
                    "payload": {"type": "token_count", "info": {"total_token_usage": usage(100, 35, 25, 5, 125)}}
                }),
            ],
            false,
        );

        let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
        assert_eq!(dataset.turns.len(), 2, "{name}");
        let child_turn = dataset
            .turns
            .iter()
            .find(|turn| turn.turn_id == "child-turn")
            .unwrap();
        assert_eq!(child_turn.service_tier.as_deref(), expected_tier, "{name}");
        assert_eq!(
            dataset.calls[0].service_tier.as_deref(),
            expected_tier,
            "{name}"
        );
    }
}

#[test]
fn attributes_a_final_token_update_after_task_completion_to_the_last_turn() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let path = temp.path().join("sessions/rollout-final-token.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": "thread-final"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "turn-final"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "turn_context",
                "payload": {"turn_id": "turn-final", "model": "gpt-final"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {"total_token_usage": usage(8, 2, 2, 1, 10)}}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "task_complete", "turn_id": "turn-final"}
            }),
            json!({
                "timestamp": timestamp(now),
                "type": "event_msg",
                "payload": {"type": "token_count", "info": {"total_token_usage": usage(12, 3, 3, 1, 15)}}
            }),
        ],
        false,
    );

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();

    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 15);
    assert_eq!(dataset.turns[0].token_usage.total_tokens, 15);
    assert_eq!(dataset.turns[0].model.as_deref(), Some("gpt-final"));
    assert_eq!(dataset.calls.len(), 2);
    assert!(
        dataset
            .calls
            .iter()
            .all(|call| call.turn_id.as_deref() == Some("turn-final"))
    );
}

#[test]
fn scans_archived_sessions_filters_old_mtime_and_redacts_active_task_titles() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let active_at = now - SignedDuration::seconds(10);
    let archived = temp.path().join("archived_sessions/rollout-archived.jsonl");
    write_jsonl(
        &archived,
        &[
            json!({
                "timestamp": timestamp(active_at),
                "type": "session_meta",
                "payload": {"id": "active-thread", "timestamp": timestamp(active_at), "source": {"subagent": {"name": "worker"}}}
            }),
            json!({
                "timestamp": timestamp(active_at),
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "this must not be retained"}
            }),
            json!({
                "timestamp": timestamp(active_at),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "active-turn", "started_at": active_at.timestamp()}
            }),
        ],
        false,
    );

    let old = temp.path().join("sessions/2025/01/01/rollout-old.jsonl");
    write_jsonl(
        &old,
        &[json!({
            "timestamp": "2025-01-01T00:00:00Z",
            "type": "session_meta",
            "payload": {"id": "old-thread"}
        })],
        false,
    );
    File::options()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60))
        .unwrap();

    // Scanner roots are intentionally narrow; auth.json must never be opened.
    fs::write(
        temp.path().join("auth.json"),
        "not json and not readable as a rollout",
    )
    .unwrap();

    let mut scan_config = config(temp.path());
    scan_config.lookback_days = 1;
    scan_config.active_grace = Duration::from_secs(60);
    scan_config.redact_content = true;
    let dataset = scan_rollouts(&scan_config, now).unwrap();

    assert_eq!(dataset.stats.discovered_files, 1);
    assert_eq!(dataset.stats.scanned_files, 1);
    assert_eq!(dataset.stats.truncated_files, 0);
    assert_eq!(dataset.tasks.len(), 1);
    let task = &dataset.tasks[0];
    assert_eq!(task.thread_id, "active-thread");
    assert!(task.archived);
    assert_eq!(task.title, "[redacted]");
    assert!(
        dataset
            .turns
            .iter()
            .all(|turn| turn.message_preview.is_none())
    );
    assert_eq!(task.source.as_deref(), Some("subagent"));
    assert_eq!(task.status, TaskStatus::Running);
    assert_eq!(task.status_provenance, Provenance::Inferred);
    assert_eq!(task.status_confidence, Confidence::Medium);
    assert_eq!(dataset.turns[0].status, TurnStatus::InProgress);
}

#[test]
fn active_rollout_copy_wins_over_an_archived_copy_for_resume_eligibility() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let records = [
        json!({
            "timestamp": timestamp(now),
            "type": "session_meta",
            "payload": {
                "id": "shared-thread",
                "timestamp": timestamp(now),
                "cwd": "/tmp/project",
                "originator": "codex_cli_rs"
            }
        }),
        json!({
            "timestamp": timestamp(now + SignedDuration::seconds(1)),
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "shared-turn"}
        }),
        json!({
            "timestamp": timestamp(now + SignedDuration::seconds(2)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(8, 2, 2, 1, 10)}}
        }),
        json!({
            "timestamp": timestamp(now + SignedDuration::seconds(3)),
            "type": "event_msg",
            "payload": {"type": "token_count", "info": {"total_token_usage": usage(16, 4, 4, 2, 20)}}
        }),
        json!({
            "timestamp": timestamp(now + SignedDuration::seconds(4)),
            "type": "event_msg",
            "payload": {"type": "task_complete", "turn_id": "shared-turn"}
        }),
    ];
    for directory in ["archived_sessions", "sessions"] {
        write_jsonl(
            &temp
                .path()
                .join(directory)
                .join(format!("rollout-{directory}.jsonl")),
            &records,
            false,
        );
    }

    let dataset = scan_rollouts(&config(temp.path()), now + SignedDuration::seconds(4)).unwrap();

    assert_eq!(dataset.tasks.len(), 1);
    assert_eq!(dataset.tasks[0].thread_id, "shared-thread");
    assert!(!dataset.tasks[0].archived);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 20);
    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.stats.ambiguous_token_resets, 0);
}

#[test]
fn archived_prefix_combines_optional_turn_evidence_only_for_the_current_scan() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |seconds| timestamp(now - SignedDuration::seconds(seconds));
    let config = config(temp.path());
    let active = temp.path().join("sessions/rollout-active.jsonl");
    let archived = temp.path().join("archived_sessions/rollout-copy.jsonl");
    let mut records = vec![
        json!({"timestamp": at(5), "type":"session_meta", "payload":{"id":"owner"}}),
        json!({"timestamp": at(5), "type":"event_msg", "payload":{"type":"task_started","turn_id":"outer"}}),
        json!({"timestamp": at(4), "type":"event_msg", "payload":{"type":"token_count","info":{
            "total_token_usage":usage(100,0,300,0,400), "last_token_usage":usage(100,0,300,0,400)
        }}}),
        json!({"timestamp": at(3), "type":"event_msg", "payload":{"type":"task_started","turn_id":"inner"}}),
        json!({"timestamp": at(2), "type":"event_msg", "payload":{"type":"token_count","info":{
            "total_token_usage":usage(200,0,700,0,900), "last_token_usage":usage(100,0,400,0,500)
        }}}),
    ];
    let mut copy = records.clone();
    records[1]["payload"]["root_turn_id"] = json!("outer");
    copy[4]["payload"]["turn_id"] = json!("outer");
    records.push(json!({"timestamp": at(1), "type":"event_msg", "payload":{"type":"task_complete","turn_id":"inner"}}));
    write_jsonl(&active, &records, false);
    write_jsonl(&archived, &copy, false);
    let mut cache = RolloutCache::new();
    let dataset = cache.scan(&config, now).unwrap();
    assert_eq!(dataset.stats.ambiguous_token_resets, 0);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 900);
    assert!(!dataset.tasks[0].archived);
    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.calls[1].turn_id.as_deref(), Some("outer"));

    // Reusing the active cache entry must not retain the archive's extra ID.
    fs::remove_file(&archived).unwrap();
    let alone = cache
        .scan(&config, now + SignedDuration::minutes(1))
        .unwrap();
    assert_eq!(alone.calls.len(), 2);
    assert_eq!(alone.calls[1].turn_id.as_deref(), Some("inner"));

    // Explicit disagreements must still trigger the overlap diagnostic.
    for field in ["root_turn_id", "turn_id"] {
        let mut conflict = records.clone();
        let index = if field == "root_turn_id" { 1 } else { 4 };
        records[index]["payload"][field] = json!("outer");
        conflict[index]["payload"][field] = json!("inner");
        write_jsonl(&active, &records, false);
        write_jsonl(&archived, &conflict, false);
        let divergent = scan_rollouts(&config, now).unwrap();
        assert!(
            divergent
                .warnings
                .iter()
                .any(|warning| warning.contains("non-overlapping content timestamp order"))
        );
    }
}

#[test]
fn archived_prefix_ignores_line_shifts_and_preserves_active_counter_diagnostics() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |seconds| timestamp(now - SignedDuration::seconds(seconds));
    let active = temp.path().join("sessions/rollout-active.jsonl");
    let archived = temp.path().join("archived_sessions/rollout-copy.jsonl");
    let records = [
        json!({"timestamp": at(5), "type":"session_meta", "payload":{"id":"owner"}}),
        json!({"timestamp": at(4), "type":"event_msg", "payload":{"type":"task_started","turn_id":"outer"}}),
        json!({"timestamp": at(3), "type":"event_msg", "payload":{"type":"token_count","info":{
            "total_token_usage":usage(100,0,300,0,400), "last_token_usage":usage(100,0,300,0,400)
        }}}),
        json!({"timestamp": at(2), "type":"event_msg", "payload":{"type":"token_count","turn_id":"outer","info":{
            "total_token_usage":usage(300,0,900,0,1200), "last_token_usage":usage(200,0,600,0,800)
        }}}),
        json!({"timestamp": at(1), "type":"event_msg", "payload":{"type":"token_count","info":{
            "total_token_usage":usage(10,0,30,0,40)
        }}}),
    ];
    let mut copy = records.to_vec();
    copy[4]["payload"]["turn_id"] = json!("outer");
    copy.insert(0, json!({"type":"prelude","payload":{"ver":1}}));
    write_jsonl(&active, &records, false);
    write_jsonl(&archived, &copy, false);

    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1200);
    assert_eq!(dataset.calls.len(), 2);
    assert_eq!(dataset.stats.ambiguous_token_resets, 1);
    assert!(dataset.warnings.iter().any(|warning| {
        warning.contains("token counter reset") && warning.contains("rollout-active.jsonl line 5;")
    }));

    // The matching totals alone cannot establish an identical prefix.
    copy[4]["payload"]["info"]["last_token_usage"] = usage(100, 0, 300, 0, 400);
    write_jsonl(&archived, &copy, false);
    let divergent = scan_rollouts(&config(temp.path()), now).unwrap();
    assert!(
        divergent
            .warnings
            .iter()
            .any(|warning| warning.contains("non-overlapping content timestamp order"))
    );
}

#[test]
fn archived_prefix_aligns_activity_after_user_input_with_or_without_redaction() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |seconds| timestamp(now - SignedDuration::seconds(seconds));
    let active = temp.path().join("sessions/rollout-active.jsonl");
    let archived = temp.path().join("archived_sessions/rollout-copy.jsonl");
    for message in [
        json!({"timestamp":at(7),"type":"event_msg","payload":{
            "type":"user_message","turn_id":"a","message":"Hello"
        }}),
        json!({"timestamp":at(7),"type":"response_item","payload":{
            "type":"message","role":"user","turn_id":"a","content":[{"type":"input_text","text":"Hello"}]
        }}),
    ] {
        let records = vec![
            json!({"timestamp":at(8),"type":"session_meta","payload":{"id":"owner"}}),
            json!({"timestamp":at(8),"type":"event_msg","payload":{"type":"task_started","turn_id":"a"}}),
            message,
            json!({"timestamp":at(5),"type":"response_item","payload":{"type":"message","role":"assistant","turn_id":"a"}}),
            json!({"timestamp":at(4),"type":"event_msg","payload":{"type":"token_count","info":{
                "total_token_usage":usage(100,0,300,0,400),"last_token_usage":usage(100,0,300,0,400)
            }}}),
            json!({"timestamp":at(3),"type":"event_msg","payload":{"type":"token_count","info":{
                "total_token_usage":usage(200,0,700,0,900),"last_token_usage":usage(100,0,400,0,500)
            }}}),
        ];
        let mut longer = records.clone();
        longer.insert(
            3,
            json!({"timestamp":at(6),"type":"heartbeat","payload":{}}),
        );
        for (local, copy) in [(&records, &longer), (&longer, &records)] {
            write_jsonl(&active, local, false);
            write_jsonl(&archived, copy, false);
            for redact in [false, true] {
                let mut scan_config = config(temp.path());
                scan_config.redact_content = redact;
                let dataset = scan_rollouts(&scan_config, now).unwrap();
                assert_eq!(dataset.tasks[0].token_usage.total_tokens, 900);
                assert_eq!(dataset.calls.len(), 2);
                assert_eq!(
                    dataset.tasks[0].title,
                    if redact { "[redacted]" } else { "Hello" }
                );
            }
        }
        // A heartbeat must still lie between the input and the next output.
        longer[3]["timestamp"] = json!(at(8));
        write_jsonl(&active, &longer, false);
        write_jsonl(&archived, &records, false);
        let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
        assert!(
            dataset
                .warnings
                .iter()
                .any(|warning| warning.contains("non-overlapping content timestamp order"))
        );
    }
}

#[test]
fn archived_prefix_aligns_only_bounded_activity_away_from_request_pairs() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |seconds| timestamp(now - SignedDuration::seconds(seconds));
    let active = temp.path().join("sessions/rollout-active.jsonl");
    let archived = temp.path().join("archived_sessions/rollout-copy.jsonl");
    let records = vec![
        json!({"timestamp":at(8),"type":"session_meta","payload":{"id":"owner"}}),
        json!({"timestamp":at(8),"type":"event_msg","payload":{"type":"task_started","turn_id":"a"}}),
        json!({"timestamp":at(7),"type":"turn_context","payload":{"turn_id":"a"}}),
        json!({"timestamp":at(5),"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":usage(100,0,300,0,400), "last_token_usage":usage(100,0,300,0,400)
        }}}),
        json!({"timestamp":at(3),"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":usage(300,0,900,0,1200), "last_token_usage":usage(200,0,600,0,800)
        }}}),
    ];
    let heartbeat = |seconds| json!({"timestamp":at(seconds),"type":"heartbeat","payload":{}});
    for extra_in_archive in [true, false] {
        let mut local = records.clone();
        let mut copy = records.clone();
        copy[3]["payload"]["turn_id"] = json!("a");
        let longer = if extra_in_archive {
            &mut copy
        } else {
            &mut local
        };
        longer.insert(3, heartbeat(6));
        write_jsonl(&active, &local, false);
        write_jsonl(&archived, &copy, false);
        let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 1200);
        assert_eq!(dataset.calls.len(), 2);
        assert_eq!(dataset.stats.ambiguous_token_resets, 0);
    }

    write_jsonl(&active, &records, false);
    for (index, extra) in [
        (3, heartbeat(8)), // Before the context's timestamp.
        (3, heartbeat(4)), // Later than the next counter.
        (4, heartbeat(4)), // After a counter, adjacency may affect pairing.
        (5, heartbeat(2)), // Nothing bounds an archive-only tail.
        (
            3,
            json!({"timestamp":at(6),"type":"compacted","payload":{}}),
        ),
    ] {
        let mut copy = records.clone();
        copy.insert(index, extra);
        write_jsonl(&archived, &copy, false);
        let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
        assert!(
            dataset
                .warnings
                .iter()
                .any(|warning| warning.contains("non-overlapping content timestamp order"))
        );
    }
}

#[test]
fn reports_files_truncated_by_the_scan_limit() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    for index in 0..3 {
        let path = temp.path().join(format!("sessions/rollout-{index}.jsonl"));
        write_jsonl(
            &path,
            &[json!({
                "timestamp": timestamp(now),
                "type": "session_meta",
                "payload": {"id": format!("thread-{index}")}
            })],
            false,
        );
    }

    let mut scan_config = config(temp.path());
    scan_config.max_files = 2;
    let dataset = scan_rollouts(&scan_config, now).unwrap();

    assert_eq!(dataset.stats.discovered_files, 3);
    assert_eq!(dataset.stats.scanned_files, 2);
    assert_eq!(dataset.stats.truncated_files, 1);
    assert_eq!(dataset.tasks.len(), 2);
}

#[test]
fn missing_codex_home_is_reported_as_incomplete() {
    let temp = TempDir::new().unwrap();
    let missing = temp.path().join("missing-codex-home");

    let dataset = scan_rollouts(&config(&missing), UtcTimestamp::now()).unwrap();

    assert!(dataset.tasks.is_empty());
    assert_eq!(dataset.stats.unreadable_files, 1);
    assert!(
        dataset
            .warnings
            .iter()
            .any(|warning| warning.contains("no Codex rollout directories"))
    );
}

#[test]
fn an_extreme_lookback_does_not_overflow() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let mut scan_config = config(temp.path());
    scan_config.lookback_days = i64::MAX;

    let dataset = scan_rollouts(&scan_config, now).unwrap();

    assert_eq!(dataset.stats.discovered_files, 0);
    assert_eq!(dataset.stats.unreadable_files, 1);
}

#[test]
fn marks_an_unclosed_turn_stale_after_the_active_grace_period() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let old_activity = now - SignedDuration::minutes(10);
    let path = temp.path().join("sessions/rollout-stale.jsonl");
    write_jsonl(
        &path,
        &[
            json!({
                "timestamp": timestamp(old_activity),
                "type": "session_meta",
                "payload": {"id": "stale-thread", "timestamp": timestamp(old_activity)}
            }),
            json!({
                "timestamp": timestamp(old_activity),
                "type": "event_msg",
                "payload": {"type": "task_started", "turn_id": "stale-turn"}
            }),
        ],
        false,
    );

    let mut scan_config = config(temp.path());
    scan_config.active_grace = Duration::from_secs(30);
    let dataset = scan_rollouts(&scan_config, now).unwrap();

    assert_eq!(dataset.tasks[0].status, TaskStatus::Stale);
    assert_eq!(dataset.tasks[0].status_provenance, Provenance::Stale);
    assert_eq!(dataset.tasks[0].status_confidence, Confidence::Low);
    assert_eq!(dataset.turns[0].status, TurnStatus::Stale);
}

#[test]
fn native_usage_normalizes_total_only_records_across_mirrors_and_archives() {
    let now = UtcTimestamp::now();
    let at = |ms| timestamp(now - SignedDuration::milliseconds(ms));
    for archive in [false, true] {
        let temp = TempDir::new().unwrap();
        let mut records = vec![
            json!({"timestamp":at(3000),"type":"session_meta","payload":{"id":"owner"}}),
            json!({"timestamp":at(2000),"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
            json!({"timestamp":at(1000),"type":"token_usage_record","payload":{
                "thread_id":"owner","turn_id":"turn","response_id":"resp","usage":{"total_tokens":400}
            }}),
        ];
        if archive {
            write_jsonl(
                &temp.path().join("archived_sessions/rollout-copy.jsonl"),
                &records,
                false,
            );
        } else {
            records.push(json!({"timestamp":at(999),"type":"event_msg","payload":{
                "type":"token_count","turn_id":"turn","info":{
                    "total_token_usage":{"total_tokens":400},"last_token_usage":{"total_tokens":400}
                }
            }}));
        }
        records[2]["payload"]["usage"]["unclassified_tokens"] = json!(0);
        write_jsonl(
            &temp.path().join("sessions/rollout-active.jsonl"),
            &records,
            false,
        );
        let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
        assert!(dataset.warnings.is_empty(), "{:?}", dataset.warnings);
        assert_eq!(dataset.calls.len(), 1);
        assert_eq!(dataset.calls[0].tokens.unclassified_tokens, 400);
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, 400);
    }
}

#[test]
fn native_usage_camel_case_turn_total_proves_or_disproves_a_mirror() {
    let now = UtcTimestamp::now();
    let at = |ms| timestamp(now - SignedDuration::milliseconds(ms));
    let request = |ms, id: &str, n: u64| {
        json!({"timestamp":at(ms),"type":"token_usage_record","payload":{
            "threadId":"owner","turnId":"turn","responseId":id,
            "usage":{"inputTokens":40,"outputTokens":260,"totalTokens":300},
            "turnTokenUsage":{"inputTokens":40*n,"outputTokens":260*n,"totalTokens":300*n}
        }})
    };
    for (prefix, expected) in [(false, 1), (true, 3)] {
        let temp = TempDir::new().unwrap();
        let mut records = vec![
            json!({"timestamp":at(6000),"type":"session_meta","payload":{"id":"owner"}}),
            json!({"timestamp":at(5500),"type":"event_msg","payload":{"type":"task_started","turn_id":"turn"}}),
        ];
        if prefix {
            records.extend([
                request(5000, "first", 1),
                json!({"timestamp":at(3500),"type":"response_item","payload":{
                    "type":"function_call_output","turn_id":"turn","call_id":"call"
                }}),
                json!({"timestamp":at(2000),"type":"response_item","payload":{
                    "type":"message","role":"assistant","turn_id":"turn"
                }}),
            ]);
        }
        let count = if prefix { 2 } else { 1 };
        records.push(json!({"timestamp":at(1000),"type":"event_msg","payload":{
            "type":"token_count","turnId":"turn","info":{
                "totalTokenUsage":usage(40*count,0,260*count,0,300*count),
                "lastTokenUsage":usage(40,0,260,0,300)
            }
        }}));
        records.push(request(999, "last", expected));
        write_jsonl(
            &temp.path().join("sessions/rollout-native.jsonl"),
            &records,
            false,
        );
        let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
        assert!(dataset.warnings.is_empty(), "{:?}", dataset.warnings);
        assert_eq!(dataset.tasks[0].token_usage.total_tokens, expected * 300);
        assert_eq!(dataset.calls.len() as u64, expected);
    }
}

#[test]
fn native_usage_conflicting_aliases_preserve_the_inherited_segment() {
    let temp = TempDir::new().unwrap();
    let now = UtcTimestamp::now();
    let at = |ms| timestamp(now - SignedDuration::milliseconds(ms));
    let request = |ms, tokens: Value| {
        json!({"timestamp":at(ms),"type":"token_usage_record","payload":{
            "threadId":"child","turnId":"turn","responseId":"id","usage":tokens
        }})
    };
    write_jsonl(
        &temp.path().join("sessions/rollout-child.jsonl"),
        &[
            json!({"timestamp":at(5000),"type":"session_meta","payload":{
                "id":"child","source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent"}}}
            }}),
            request(
                4000,
                json!({"totalTokens":0,"unclassified_tokens":0,"unclassifiedTokens":-2}),
            ),
            request(
                3900,
                json!({"input_tokens":1,"inputTokens":2,"totalTokens":1}),
            ),
            json!({"timestamp":at(3000),"type":"event_msg","payload":{
                "type":"user_message","turn_id":"parent","message":"parent text"
            }}),
            json!({"timestamp":at(2000),"type":"event_msg","payload":{
                "type":"token_count","turn_id":"parent","info":{
                    "total_token_usage":{"total_tokens":3000},"last_token_usage":{"total_tokens":3000}
                }
            }}),
            request(1000, json!({"totalTokens":300})),
        ],
        false,
    );
    let dataset = scan_rollouts(&config(temp.path()), now).unwrap();
    assert_eq!(dataset.stats.skipped_lines, 2);
    assert_eq!(dataset.tasks[0].token_usage.total_tokens, 300);
    assert_ne!(dataset.tasks[0].title, "parent text");
    assert_eq!(dataset.turns.len(), 1);
    assert_eq!(dataset.turns[0].turn_id, "turn");
}
