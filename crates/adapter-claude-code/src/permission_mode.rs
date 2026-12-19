//! The Claude Code permission mode each access level runs with (port of `permission-mode.ts`).
use egoista_contracts as c;

pub fn permission_mode(approval: c::ApprovalMode) -> &'static str {
    match approval {
        c::ApprovalMode::Ask => "default",
        c::ApprovalMode::Auto => "acceptEdits",
        c::ApprovalMode::AutoReview => "auto",
        c::ApprovalMode::Full => "bypassPermissions",
    }
}

/// The access level a saved permission mode stands for; plan mode and unknown ones have none.
pub fn approval_for(mode: &str) -> Option<c::ApprovalMode> {
    Some(match mode {
        "default" => c::ApprovalMode::Ask,
        "acceptEdits" => c::ApprovalMode::Auto,
        "auto" => c::ApprovalMode::AutoReview,
        "bypassPermissions" => c::ApprovalMode::Full,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        for a in [c::ApprovalMode::Ask, c::ApprovalMode::Auto, c::ApprovalMode::AutoReview, c::ApprovalMode::Full] {
            assert_eq!(approval_for(permission_mode(a)), Some(a));
        }
        assert_eq!(approval_for("plan"), None);
    }
}
