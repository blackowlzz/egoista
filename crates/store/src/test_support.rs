//! Event builders for tests, written as the wire JSON they stand for.

use egoista_contracts::{DomainEvent, DomainEventStatus, Item, ItemStatus};
use serde_json::json;

use crate::history::HistoryEntry;

pub fn event(value: serde_json::Value) -> DomainEvent {
    serde_json::from_value(value).expect("valid test event")
}

/// Entries with sequences 1, 2, 3...
pub fn entries(events: Vec<DomainEvent>) -> Vec<HistoryEntry> {
    events.into_iter().enumerate().map(|(index, event)| HistoryEntry::new(index as i64 + 1, event)).collect()
}

pub fn thread_started(id: &str) -> DomainEvent {
    event(json!({"type": "thread.started", "thread": {"id": id, "provider": "codex", "workspacePath": "/w", "createdAt": 1}}))
}

pub fn turn_started(id: &str, created_at: f64) -> DomainEvent {
    event(json!({"type": "turn.started", "turn": {"id": id, "threadId": "thread", "status": "running", "createdAt": created_at}}))
}

pub fn turn_completed(id: &str, status: DomainEventStatus) -> DomainEvent {
    event(json!({"type": "turn.completed", "turnId": id, "status": status}))
}

fn status_name(status: ItemStatus) -> &'static str {
    match status {
        ItemStatus::Started => "started",
        ItemStatus::Completed => "completed",
        ItemStatus::Failed => "failed",
    }
}

pub fn message_item(id: &str, turn_id: &str, status: ItemStatus, text: &str) -> Item {
    serde_json::from_value(json!({
        "id": id, "turnId": turn_id, "type": "message", "role": "assistant",
        "status": status_name(status), "text": text, "createdAt": 1
    }))
    .expect("valid item")
}

pub fn user_message(id: &str, turn_id: &str, text: &str) -> Item {
    serde_json::from_value(json!({
        "id": id, "turnId": turn_id, "type": "message", "role": "user",
        "status": "completed", "text": text, "createdAt": 1
    }))
    .expect("valid item")
}

pub fn command_item(id: &str, turn_id: &str, command: &str, output: &str) -> Item {
    serde_json::from_value(json!({
        "id": id, "turnId": turn_id, "type": "command", "status": "completed",
        "command": command, "text": output, "createdAt": 1
    }))
    .expect("valid item")
}

pub fn item_started(item: &Item) -> DomainEvent {
    DomainEvent::ItemStarted { item: item.clone() }
}

pub fn item_completed(item: &Item) -> DomainEvent {
    DomainEvent::ItemCompleted { item: item.clone() }
}

pub fn item_delta(turn_id: &str, item_id: &str, text: &str) -> DomainEvent {
    DomainEvent::ItemDelta { item_id: item_id.into(), text_delta: text.into(), turn_id: turn_id.into() }
}

pub fn usage(tokens: f64, context_window: Option<f64>, cumulative: bool) -> DomainEvent {
    let mut usage = json!({
        "inputTokens": tokens, "cachedInputTokens": 0, "outputTokens": 0,
        "reasoningTokens": 0, "totalTokens": tokens
    });
    if let Some(window) = context_window {
        usage["contextWindow"] = json!(window);
    }
    if cumulative {
        usage["cumulative"] = json!(true);
    }
    event(json!({"type": "usage.updated", "usage": usage}))
}

pub fn approval_requested(id: &str) -> DomainEvent {
    event(json!({"type": "approval.requested", "request": {"id": id, "kind": "command", "createdAt": 1}}))
}

pub fn user_input_requested(id: &str, turn_id: &str) -> DomainEvent {
    event(json!({"type": "user_input.requested", "request": {
        "id": id, "turnId": turn_id, "createdAt": 1, "autoResolutionMs": null,
        "questions": [{"id": "q", "header": "H", "question": "Which?", "allowOther": true, "secret": false}]
    }}))
}

pub fn thread_error(message: &str) -> DomainEvent {
    event(json!({"type": "thread.error", "threadId": "thread", "message": message}))
}

pub fn diff_updated(turn_id: &str, diff: &str) -> DomainEvent {
    event(json!({"type": "diff.updated", "turnId": turn_id, "diff": diff}))
}
