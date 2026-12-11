//! Fork: turn state queries of the fork. A child of `state::turn`, so it reaches the private
//! fields.

use super::TurnState;

impl TurnState {
    /// Fork: whether the turn waits for an approval (dynamic workflow, R10.2). Permission
    /// requests wait in the active turn's prompts (`Prompts::fork_has_pending_permissions`).
    pub(crate) fn has_pending_approvals(&self) -> bool {
        !self
            .pending_approvals
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }
}
