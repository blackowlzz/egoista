//! History projection: compact replays, bounded pages, the tail reader and the
//! refresh cadence (ports of `history-*.ts`, `side-chat.ts#projectHistoryItems`
//! and `provider-history-order.ts`).

use std::sync::Arc;

use egoista_contracts::DomainEvent;
use serde::{Deserialize, Serialize};

pub mod items;
pub mod order;
pub mod page;
pub mod refresh_schedule;
pub mod replay;
pub mod response;
pub mod tail;

/// One stored event and its log position. The event is shared: a replay, the
/// cached snapshot and every page cut from it hold the same allocation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub seq: i64,
    pub event: Arc<DomainEvent>,
}

impl HistoryEntry {
    pub fn new(seq: i64, event: DomainEvent) -> Self {
        Self { seq, event: Arc::new(event) }
    }
}

/// The item an event streams into or finalizes.
pub fn history_item_id(event: &DomainEvent) -> Option<&str> {
    match event {
        DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item } => Some(&item.id),
        DomainEvent::ItemDelta { item_id, .. } => Some(item_id),
        _ => None,
    }
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// The turn an event belongs to for page boundaries; `None` for thread-level events.
pub fn history_turn_key(event: &DomainEvent) -> Option<&str> {
    match event {
        DomainEvent::TurnStarted { turn } => non_empty(&turn.id),
        DomainEvent::ItemStarted { item } | DomainEvent::ItemCompleted { item } => {
            non_empty(&item.turn_id)
        }
        DomainEvent::ItemDelta { turn_id, .. }
        | DomainEvent::TurnCompleted { turn_id, .. }
        | DomainEvent::PlanUpdated { turn_id, .. }
        | DomainEvent::DiffUpdated { turn_id, .. } => non_empty(turn_id),
        DomainEvent::UserInputRequested { request } => Some(&request.turn_id),
        DomainEvent::ApprovalReviewStarted { review }
        | DomainEvent::ApprovalReviewCompleted { review } => non_empty(&review.turn_id),
        _ => None,
    }
}

/// The wire name of an event's type, as stored in `history_state_events.type`.
pub fn event_type(event: &DomainEvent) -> &'static str {
    match event {
        DomainEvent::ThreadStarted { .. } => "thread.started",
        DomainEvent::TurnStarted { .. } => "turn.started",
        DomainEvent::ItemStarted { .. } => "item.started",
        DomainEvent::ItemDelta { .. } => "item.delta",
        DomainEvent::ItemCompleted { .. } => "item.completed",
        DomainEvent::TurnCompleted { .. } => "turn.completed",
        DomainEvent::ThreadError { .. } => "thread.error",
        DomainEvent::PlanUpdated { .. } => "plan.updated",
        DomainEvent::UsageUpdated { .. } => "usage.updated",
        DomainEvent::DiffUpdated { .. } => "diff.updated",
        DomainEvent::ApprovalRequested { .. } => "approval.requested",
        DomainEvent::ApprovalResolved { .. } => "approval.resolved",
        DomainEvent::UserInputRequested { .. } => "user_input.requested",
        DomainEvent::UserInputResolved { .. } => "user_input.resolved",
        DomainEvent::ApprovalReviewStarted { .. } => "approval.review.started",
        DomainEvent::ApprovalReviewCompleted { .. } => "approval.review.completed",
    }
}
