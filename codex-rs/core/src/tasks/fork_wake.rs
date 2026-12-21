//! Fork (H5 in `docs/fork/01-multi-agent-runtime.md`, review 2026-10-27 P2-2): what a wake
//! owes when it does not start its turn.
//!
//! `maybe_start_turn_for_pending_work_with_sub_id` starts its task only in the turn
//! reservation it holds. An interrupt can take that reservation while the wake builds its
//! context or awaits plugins, token usage and the `BeforeTaskRegistration` hooks; upstream
//! then refuses the start as superseded (#67139, #69198). The wake's mail and background
//! notifications are safe: they stay in the thread queues until the task registers, under the
//! same lock as the last reservation check. Here such a wake closes the turn start it
//! announced, and the V1 follow-up watcher starts only with a registered task (H3).

use std::sync::Arc;

use codex_analytics::TurnAnalyticsMetadata;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::turn_input::NotSubmittedReason;
use codex_protocol::turn_input::TurnInputSubmission;

use crate::agent::control::fork_completion::FollowupCompletionWatcher;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

impl Session {
    /// After `start_reserved_task` of a wake: a started turn gets its follow-up watcher; a wake
    /// that lost its reservation drops the holder record its start hook wrote, and extensions
    /// that saw the turn start see it aborted.
    pub(super) async fn fork_settle_wake(
        &self,
        turn_context: &TurnContext,
        submission: TurnInputSubmission,
        watcher: Option<FollowupCompletionWatcher>,
    ) {
        match submission {
            TurnInputSubmission::Started { .. } => {
                if let Some(watcher) = watcher {
                    watcher.start();
                }
            }
            TurnInputSubmission::NotSubmitted {
                reason: NotSubmittedReason::Superseded,
            } => {
                // K4: the turn never started, so drop any holder record its start hook wrote,
                // or a close would wait the full grace period for a turn that is not coming.
                self.fork_drop_holder_turn(turn_context).await;
                if turn_start_announced(turn_context) {
                    self.emit_turn_abort_lifecycle(
                        TurnAbortReason::Interrupted,
                        turn_context.extension_data.as_ref(),
                    )
                    .await;
                }
            }
            TurnInputSubmission::NotSubmitted { .. }
            | TurnInputSubmission::Steered { .. }
            | TurnInputSubmission::Accepted => {}
        }
    }
}

/// Whether `emit_turn_start_lifecycle` ran for this turn: it publishes the turn's analytics
/// metadata in the turn store before it calls the contributors.
fn turn_start_announced(turn_context: &TurnContext) -> bool {
    turn_context
        .extension_data
        .get::<Arc<dyn TurnAnalyticsMetadata>>()
        .is_some()
}
