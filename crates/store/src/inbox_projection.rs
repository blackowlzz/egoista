//! Port of `inbox-projection.ts`: a chat's non-default sidebar status.

use std::collections::BTreeSet;

use egoista_contracts::{DomainEvent, DomainEventStatus};

use crate::in_every_product_name;

/// What the store appends, as the server starts again, after it ended a turn its
/// last run left open, in the wording of every product name a stored chat may hold.
fn is_restart_notice(message: &str) -> bool {
    in_every_product_name(|name| {
        format!("Turn interrupted: {name} restarted. Send a new message to continue.")
    })
    .iter()
    .any(|notice| notice == message)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InboxLast {
    #[default]
    Idle,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InboxProjection {
    /// Open approval request ids; `None` when there are none.
    pub approvals: Option<BTreeSet<String>>,
    /// Open user-input request ids; `None` when there are none.
    pub inputs: Option<BTreeSet<String>>,
    pub last: InboxLast,
    /// Its last turn was cut when the app closed (the restart notice), until another ends.
    pub stopped: bool,
}

impl InboxProjection {
    pub fn is_empty(&self) -> bool {
        self.last == InboxLast::Idle && self.approvals.is_none() && self.inputs.is_none() && !self.stopped
    }

    pub fn apply(&mut self, event: &DomainEvent) {
        match event {
            DomainEvent::ApprovalRequested { request } => {
                self.approvals.get_or_insert_with(BTreeSet::new).insert(request.id.clone());
            }
            DomainEvent::ApprovalResolved { id } => remove(&mut self.approvals, id),
            DomainEvent::UserInputRequested { request } => {
                self.inputs.get_or_insert_with(BTreeSet::new).insert(request.id.to_string());
            }
            DomainEvent::UserInputResolved { id } => remove(&mut self.inputs, id),
            DomainEvent::ThreadError { message, .. } => {
                if is_restart_notice(message) {
                    self.stopped = true;
                } else {
                    self.last = InboxLast::Failed;
                    self.stopped = false;
                }
            }
            DomainEvent::TurnCompleted { status, .. } => {
                self.last = if *status == DomainEventStatus::Failed {
                    InboxLast::Failed
                } else {
                    InboxLast::Idle
                };
                self.stopped = false;
            }
            _ => {}
        }
    }
}

fn remove(set: &mut Option<BTreeSet<String>>, id: &str) {
    if let Some(ids) = set
        && ids.remove(id) && ids.is_empty() {
            *set = None;
        }
}

pub fn affects_inbox_projection(event: &DomainEvent) -> bool {
    matches!(
        event,
        DomainEvent::ApprovalRequested { .. }
            | DomainEvent::ApprovalResolved { .. }
            | DomainEvent::UserInputRequested { .. }
            | DomainEvent::UserInputResolved { .. }
            | DomainEvent::ThreadError { .. }
            | DomainEvent::TurnCompleted { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;

    #[test]
    fn tracks_requests_failures_and_restart_stops() {
        let mut projection = InboxProjection::default();
        assert!(projection.is_empty());
        projection.apply(&approval_requested("a1"));
        projection.apply(&user_input_requested("q1", "t1"));
        assert_eq!(projection.approvals.as_ref().unwrap().len(), 1);
        projection.apply(&DomainEvent::ApprovalResolved { id: "a1".into() });
        assert!(projection.approvals.is_none());
        projection.apply(&DomainEvent::UserInputResolved { id: "q1".into() });
        assert!(projection.inputs.is_none());
        projection.apply(&thread_error("boom"));
        assert_eq!(projection.last, InboxLast::Failed);
        projection.apply(&thread_error(
            "Turn interrupted: TasteCode restarted. Send a new message to continue.",
        ));
        assert!(projection.stopped);
        assert_eq!(projection.last, InboxLast::Failed);
        projection.apply(&turn_completed("t2", DomainEventStatus::Completed));
        assert!(projection.is_empty());
    }
}
