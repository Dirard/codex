//! Fork: hooks of `process_manager.rs`.

use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::unified_exec::UnifiedExecProcessManager;

impl UnifiedExecProcessManager {
    /// [`Self::wait_while_paused`] for the output collector: a pause (any pending approval or
    /// elicitation of the session) freezes the yield deadline of a running process only. An
    /// exited process finishes collecting, or an unrelated prompt would hold its result and,
    /// for a command that exits within the early-exit grace, its `ExecCommandEnd`
    /// (docs/fork/reports/2026-11-07-ci-network-approval.md). Once the process exited this
    /// returns zero, so the post-exit close wait never grows with a pause.
    pub(super) async fn fork_wait_while_running_and_paused(
        receiver: &mut watch::Receiver<bool>,
        exit_signal: &CancellationToken,
    ) -> Duration {
        if exit_signal.is_cancelled() {
            return Duration::ZERO;
        }
        let paused_at = Instant::now();
        tokio::select! {
            paused_for = Self::wait_while_paused(receiver) => paused_for,
            () = exit_signal.cancelled() => paused_at.elapsed(),
        }
    }
}
