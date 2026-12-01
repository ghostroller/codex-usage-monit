use serde_json::json;

use crate::domain::TokenUsage;
use crate::time::{Duration, UtcTimestamp};

use super::{
    ParsedEvent, RequestTiming, RequestWindow, TimingEvidenceKind, completed_item, response_item,
};

#[test]
fn delivered_agent_message_requires_a_new_request_anchor() {
    let base = UtcTimestamp::from_utc(2026, 10, 4, 12, 0, 0).unwrap();
    let at = |seconds| base + Duration::seconds(seconds);
    let mut timing = RequestTiming::default();
    timing.start_turn("turn");
    timing.observe(None, TimingEvidenceKind::ToolOutput, Some(at(1)));

    let delivery = json!({
        "type": "agent_message",
        "author": "/root/worker",
        "recipient": "/root",
        "internal_chat_message_metadata_passthrough": {"turn_id": "turn"}
    });
    let Some(ParsedEvent::RequestTiming {
        timestamp,
        turn_id,
        kind,
    }) = response_item(delivery.as_object().unwrap(), Some(at(2)), "thread")
    else {
        panic!("delivered agent input must retain its timing effect");
    };
    assert_eq!(kind, TimingEvidenceKind::Gap);
    timing.observe(turn_id.as_deref(), kind, timestamp);

    let completion = json!({"turn_id": "turn", "item": {"type": "AgentMessage"}});
    let Some(ParsedEvent::RequestTiming {
        timestamp,
        turn_id,
        kind,
    }) = completed_item(completion.as_object().unwrap(), Some(at(4)))
    else {
        panic!("assistant completion must retain its timing effect");
    };
    assert_eq!(kind, TimingEvidenceKind::ModelOutput);
    timing.observe(turn_id.as_deref(), kind, timestamp);
    assert!(
        timing
            .native("turn", "unanchored", TokenUsage::default(), Some(at(4)))
            .is_none()
    );

    timing.observe(None, TimingEvidenceKind::ToolOutput, Some(at(5)));
    assert_eq!(
        timing.native("turn", "reanchored", TokenUsage::default(), Some(at(7))),
        Some(RequestWindow {
            started_at: at(5),
            ended_at: at(7),
        })
    );
}
