//! Fork: background work around turns and shutdown: background terminal exit notifications
//! (specs/background-exec-notifications-2026-10-25.md), finished workflow runs
//! (specs/dynamic-workflow-2026-10-25.md) and agent worktrees
//! (specs/agent-worktree-isolation-2026-10-25.md).

use super::TurnInput;
use super::session::Session;
use crate::unified_exec::TerminatedProcesses;

impl Session {
    /// Fork: drains the thread queue for a starting turn. Background notifications (terminal
    /// exits, finished workflow runs) describe events that happened before this turn, so an
    /// agent turn samples them with its own input instead of one step later. Commands of the
    /// session (compaction, review, a user shell command) leave them in the thread queue, with
    /// their wake: they would record a waking notification without a model step, and an abort
    /// would drop it (background-exec R3.8, dynamic workflow R7.7). Returns the pending items
    /// and the turn input.
    pub(crate) fn fork_drain_turn_input(
        &self,
        agent_turn: bool,
        mut input: Vec<TurnInput>,
    ) -> (Vec<TurnInput>, Vec<TurnInput>) {
        let mut pending_items = self.input_queue.drain_mailbox_input_items();
        if agent_turn {
            let notifications = self.input_queue.fork_take_background_notifications();
            if input.is_empty() {
                pending_items.extend(notifications);
            } else {
                input.splice(0..0, notifications);
            }
        }
        (pending_items, input)
    }

    /// Fork: after the shutdown stopped the session's processes, records what their armed
    /// background terminals owe the model while persistence is still open, so a resumed thread
    /// learns what happened to them (background-exec-notifications R2.5); then interrupts
    /// workflow runs and their agents (dynamic workflow, R9.3). An ephemeral thread also removes
    /// its saved tool outputs (tool-output-spill, R5.5).
    pub(crate) async fn fork_on_processes_terminated(&self, terminated: TerminatedProcesses) {
        self.record_background_terminals_at_shutdown(terminated)
            .await;
        if let Some(workflows) = crate::workflow::WorkflowRegistry::existing(self) {
            workflows.shutdown().await;
        }
        let config = self.get_config().await;
        if config.ephemeral {
            crate::tools::output_spill::store::discard_threads(
                config.codex_home.as_path(),
                &[self.thread_id],
            )
            .await;
        }
    }

    /// Fork: with the session's processes stopped, finalizes agent worktrees once the agent
    /// tree stops; eviction alone keeps them (spec agent-worktree-isolation UC6).
    pub(crate) async fn fork_finalize_agent_worktrees(&self) {
        let runtime = &self.services.local_agent_runtime;
        runtime
            .worktrees
            .session_stopped(
                self.thread_id,
                runtime.is_tree_root(self.thread_id),
                runtime.shutdown.is_cancelled(),
            )
            .await;
    }
}
