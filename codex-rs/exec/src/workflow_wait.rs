//! Fork: `codex exec` stays alive while workflow runs of its thread are active
//! (`specs/dynamic-workflow-2026-10-25.md`, UC7 R7.5).
//!
//! When the first turn completes and runs are still working, exec keeps processing the
//! turns their completion notifications start. After `workflows.exec_wait_timeout_ms` it
//! cancels the remaining runs and processes the cancellation's turn for a bounded time.
//!
//! The same hooks also wait for background terminals (`terminal_wait`,
//! `specs/background-exec-notifications-2026-10-25.md` UC7) and for scheduled wakeups
//! (`wakeup_wait`, `specs/scheduled-wakeups-2026-11-07.md` UC7): exec stays while any of the
//! three waits asks for it.
//!
//! A signal ends the wait for runs, during a turn and between turns alike: exec names the
//! runs it leaves, whose status becomes `interrupted` when the thread shuts down, and exits
//! with an error (`specs/claude-workflows-on-codex-2026-12-21.md`, UC5).

use std::time::Duration;

use codex_app_server_client::AppServerClient;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ThreadWorkflowCancelParams;
use codex_app_server_protocol::ThreadWorkflowCancelResponse;
use codex_app_server_protocol::ThreadWorkflowListParams;
use codex_app_server_protocol::ThreadWorkflowListResponse;
use tokio::time::Instant;
use tracing::info;
use tracing::warn;

use crate::RequestIdSequencer;
use crate::event_processor::EventProcessor;
use crate::send_request_with_response;

#[path = "terminal_wait.rs"]
mod terminal_wait;
use terminal_wait::TerminalWait;
// Fork: scheduled wakeups (specs/scheduled-wakeups-2026-11-07.md, UC7).
#[path = "wakeup_wait.rs"]
mod wakeup_wait;
use wakeup_wait::WakeupWait;

/// How long exec processes the turn started by a cancellation before it exits anyway.
const CANCEL_GRACE: Duration = Duration::from_secs(120);
/// Longest shutdown after a signal that left runs behind: such an exec exits within a minute
/// of the signal (dialects R5.1).
const ABANDONED_SHUTDOWN_LIMIT: Duration = Duration::from_secs(45);

/// State of exec while it waits for workflow runs.
pub(crate) struct WorkflowWait {
    deadline: Instant,
    cancelled: bool,
    /// A turn started by a workflow notification is being processed.
    pub(crate) turn_in_progress: bool,
}

impl WorkflowWait {
    pub(crate) fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            cancelled: false,
            turn_in_progress: false,
        }
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    /// Whether the wait already cancelled its runs and only finishes their last turn.
    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled
    }

    /// R7.5: the wait timed out; cancel the remaining runs and give their turn a grace period.
    pub(crate) async fn cancel_remaining(
        &mut self,
        client: &AppServerClient,
        request_ids: &mut RequestIdSequencer,
        thread_id: &str,
    ) {
        self.cancelled = true;
        self.deadline = Instant::now() + CANCEL_GRACE;
        for run_id in active_workflow_runs(client, request_ids, thread_id).await {
            warn!(%run_id, "exec wait for workflow runs timed out; cancelling");
            if let Err(err) = send_request_with_response::<ThreadWorkflowCancelResponse>(
                client,
                ClientRequest::ThreadWorkflowCancel {
                    request_id: request_ids.next(),
                    params: ThreadWorkflowCancelParams {
                        thread_id: thread_id.to_string(),
                        run_id: run_id.clone(),
                    },
                },
                "thread/workflow/cancel",
            )
            .await
            {
                warn!(%run_id, "failed to cancel workflow run: {err}");
            }
        }
    }
}

/// The wait of `run_exec_session` for the workflow runs of its primary thread. Its
/// `fork_*` methods are the hooks of the session loop in `lib.rs`.
pub(crate) struct ExecWorkflowWait {
    workflows_enabled: bool,
    timeout: Duration,
    thread_id: String,
    wait: Option<WorkflowWait>,
    /// A signal arrived, or the last completed turn of the thread was interrupted: exec no
    /// longer waits for runs (dialects R5.1).
    interrupted: bool,
    /// Exec stopped waiting for runs because of a signal.
    abandoned: bool,
    /// Background terminals of the thread (UC7 of the background exec notifications spec).
    terminals: TerminalWait,
    /// Scheduled wakeups and `/loop` of the thread (scheduled wakeups, UC7).
    wakeups: WakeupWait,
}

impl ExecWorkflowWait {
    /// Without a local config (`codex exec --remote`) exec waits for nothing.
    pub(crate) fn new(config: Option<&codex_core::config::Config>, thread_id: &str) -> Self {
        Self {
            workflows_enabled: config
                .is_some_and(|config| config.features.enabled(codex_features::Feature::Workflows)),
            timeout: config.map_or(Duration::ZERO, |config| {
                Duration::from_millis(config.workflows.exec_wait_timeout_ms)
            }),
            thread_id: thread_id.to_string(),
            wait: None,
            interrupted: false,
            abandoned: false,
            terminals: TerminalWait::new(config, thread_id),
            wakeups: WakeupWait::new(config, thread_id),
        }
    }

    /// Whether exec waits for runs or terminals; the deadline branch of the loop is active
    /// only then.
    pub(crate) fn fork_is_waiting(&self) -> bool {
        self.wait.is_some() || self.terminals.is_waiting() || self.wakeups.is_waiting()
    }

    /// When a timer of a wait fires next; a day away while exec does not wait.
    pub(crate) fn fork_deadline(&self) -> Instant {
        [
            self.wait.as_ref().map(WorkflowWait::deadline),
            self.terminals.next_wakeup(),
            self.wakeups.next_wakeup(),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(24 * 60 * 60))
    }

    /// A timer fired. The workflow wait cancels the remaining runs the first time it times
    /// out, then gives up; the terminal wait checks the thread again or gives up after its
    /// timeout with a warning and an error exit (UC7, R7.2, R7.3). Returns whether exec stops.
    pub(crate) async fn fork_on_timeout(
        &mut self,
        client: &AppServerClient,
        request_ids: &mut RequestIdSequencer,
        event_processor: &mut dyn EventProcessor,
        error_seen: &mut bool,
    ) -> bool {
        let now = Instant::now();
        if self.terminals.is_waiting() && self.terminals.next_wakeup().is_some_and(|at| at <= now) {
            self.terminals
                .on_tick(client, request_ids, event_processor, error_seen)
                .await;
        }
        // Fork: scheduled wakeups (R7.3).
        if self.wakeups.is_waiting() && self.wakeups.next_wakeup().is_some_and(|at| at <= now) {
            self.wakeups
                .on_tick(client, request_ids, event_processor, error_seen)
                .await;
        }
        let Some(wait) = self.wait.as_mut() else {
            return !self.terminals.is_waiting() && !self.wakeups.is_waiting();
        };
        if wait.deadline() > now {
            return false;
        }
        if wait.cancelled() {
            warn!("the turn after cancelling workflow runs did not finish in time");
            return true;
        }
        wait.cancel_remaining(client, request_ids, &self.thread_id)
            .await;
        false
    }

    /// Between workflow or terminal turns there is nothing to interrupt, so exec stops
    /// waiting. Leaving terminals that still owe a notification is reported like the timeout:
    /// a warning that names them and an error exit (background exec notifications, review
    /// 2026-10-27 P3-5). Leaving workflow runs is reported the same way (dialects R5.1).
    pub(crate) async fn fork_stops_on_interrupt(
        &mut self,
        client: &AppServerClient,
        request_ids: &mut RequestIdSequencer,
        event_processor: &mut dyn EventProcessor,
        error_seen: &mut bool,
    ) -> bool {
        self.interrupted = true;
        let workflow_idle = self
            .wait
            .as_ref()
            .is_some_and(|wait| !wait.turn_in_progress);
        let terminals_idle = self.terminals.is_waiting() && !self.terminals.turn_in_progress();
        let wakeups_idle = self.wakeups.is_waiting() && !self.wakeups.turn_in_progress();
        let stops = (self.wait.is_none() || workflow_idle)
            && (!self.terminals.is_waiting() || terminals_idle)
            && (!self.wakeups.is_waiting() || wakeups_idle)
            && (self.wait.is_some() || self.terminals.is_waiting() || self.wakeups.is_waiting());
        if stops {
            if self.wait.is_some() {
                let runs = active_workflow_runs(client, request_ids, &self.thread_id).await;
                self.abandon(&runs, event_processor);
                *error_seen = true;
            }
            self.terminals
                .on_interrupt(client, request_ids, event_processor, error_seen)
                .await;
            // Fork: Ctrl-C cancels a scheduled wakeup exec waits for (R7.4).
            self.wakeups
                .on_interrupt(client, request_ids, event_processor, error_seen)
                .await;
        }
        stops
    }

    /// Whether exec drops `notification`. While exec waits, a turn started on its thread
    /// by a workflow notification becomes the task (R7.5).
    pub(crate) fn fork_skip_notification(
        &mut self,
        notification: &codex_app_server_protocol::ServerNotification,
        task_id: &mut String,
    ) -> bool {
        // Exec's own turn backfill reads paginated threads with `includeTurns`; while it
        // waits for workflow turns, the resulting notice would reach the output although
        // the user cannot act on it.
        if is_backfill_deprecation_notice(notification) {
            return true;
        }
        self.terminals.observe(notification, task_id);
        self.wakeups.observe(notification, task_id); // Fork: scheduled wakeups (R7.1)
        if let codex_app_server_protocol::ServerNotification::TurnCompleted(payload) = notification
            && payload.thread_id == self.thread_id
            && payload.turn.status == codex_app_server_protocol::TurnStatus::Interrupted
        {
            self.interrupted = true;
        }
        if let Some(wait) = self.wait.as_mut()
            && let codex_app_server_protocol::ServerNotification::TurnStarted(payload) =
                notification
            && payload.thread_id == self.thread_id
        {
            *task_id = payload.turn.id.clone();
            wait.turn_in_progress = true;
        }
        false
    }

    /// Instead of shutting down after a turn, keeps processing workflow notification
    /// turns while runs of the thread are active (R7.5), and background terminal turns
    /// while the thread still owes the model a terminal notification (background exec
    /// notifications UC7, R7.1). Returns whether exec waits.
    pub(crate) async fn fork_keep_waiting(
        &mut self,
        client: &AppServerClient,
        request_ids: &mut RequestIdSequencer,
        event_processor: &mut dyn EventProcessor,
    ) -> bool {
        let terminals = self
            .terminals
            .keep_waiting(client, request_ids, event_processor)
            .await;
        let workflows = self
            .keep_waiting_for_workflows(client, request_ids, event_processor)
            .await;
        // Fork: and while the thread has a scheduled wakeup or `/loop` (scheduled wakeups R7.5).
        let wakeups = self.wakeups.keep_waiting(client, request_ids).await;
        (terminals || workflows || wakeups) && !self.abandoned
    }

    async fn keep_waiting_for_workflows(
        &mut self,
        client: &AppServerClient,
        request_ids: &mut RequestIdSequencer,
        event_processor: &mut dyn EventProcessor,
    ) -> bool {
        if !self.workflows_enabled || self.wait.as_ref().is_some_and(WorkflowWait::cancelled) {
            return false;
        }
        let runs = active_workflow_runs(client, request_ids, &self.thread_id).await;
        if runs.is_empty() {
            return false;
        }
        // An interrupted thread does not start a turn for the notification of a run, so the
        // wait would last until its timeout. A turn can also complete before the interrupt
        // reaches the server; the signal ends the wait then too.
        if self.interrupted {
            self.abandon(&runs, event_processor);
            return false;
        }
        let timeout = self.timeout;
        let wait = self.wait.get_or_insert_with(|| WorkflowWait::new(timeout));
        wait.turn_in_progress = false;
        true
    }

    /// Dialects R5.1: stop waiting for `runs` and name them.
    fn abandon(&mut self, runs: &[String], event_processor: &mut dyn EventProcessor) {
        self.wait = None;
        self.abandoned = true;
        event_processor.process_warning(abandoned_warning(runs));
    }

    /// Whether a signal made exec leave workflow runs. The answer of the turn before the signal
    /// is not the result of the task then, so exec does not print it and fails.
    pub(crate) fn fork_abandoned_runs(&self) -> bool {
        self.abandoned
    }

    /// Shuts the client down, which settles the runs that exec leaves as `interrupted`; a
    /// shutdown after a signal is bounded.
    pub(crate) async fn fork_shutdown(&self, client: AppServerClient) -> std::io::Result<()> {
        if !self.abandoned {
            return client.shutdown().await;
        }
        tokio::time::timeout(ABANDONED_SHUTDOWN_LIMIT, client.shutdown())
            .await
            .unwrap_or_else(|_| Err(std::io::ErrorKind::TimedOut.into()))
    }
}

/// What exec says about the runs a signal made it leave.
fn abandoned_warning(runs: &[String]) -> String {
    if runs.is_empty() {
        return "codex exec was interrupted while it waited for the end of a workflow run"
            .to_string();
    }
    format!(
        "codex exec was interrupted while workflow runs were active: {}. They stop with it; `codex exec workflow --resume <run id>` continues a run.",
        runs.join(", ")
    )
}

/// The deprecation notice app-server sends for exec's own `thread/read` backfill.
pub(crate) fn is_backfill_deprecation_notice(
    notification: &codex_app_server_protocol::ServerNotification,
) -> bool {
    matches!(
        notification,
        codex_app_server_protocol::ServerNotification::DeprecationNotice(notice)
            if notice.summary.contains("omit `includeTurns`")
    )
}

/// Ids of the thread's runs that have not finished.
pub(crate) async fn active_workflow_runs(
    client: &AppServerClient,
    request_ids: &mut RequestIdSequencer,
    thread_id: &str,
) -> Vec<String> {
    match send_request_with_response::<ThreadWorkflowListResponse>(
        client,
        ClientRequest::ThreadWorkflowList {
            request_id: request_ids.next(),
            params: ThreadWorkflowListParams {
                thread_id: thread_id.to_string(),
            },
        },
        "thread/workflow/list",
    )
    .await
    {
        Ok(response) => {
            let active: Vec<String> = response
                .runs
                .into_iter()
                .filter(|run| !run.status.is_terminal())
                .map(|run| run.run_id)
                .collect();
            if !active.is_empty() {
                info!(runs = ?active, "waiting for workflow runs before exiting");
            }
            active
        }
        Err(err) => {
            warn!("thread/workflow/list failed: {err}");
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_app_server_protocol::DeprecationNoticeNotification;
    use codex_app_server_protocol::ServerNotification;

    #[test]
    fn the_warning_names_the_runs_left_behind() {
        let warning = abandoned_warning(&["wf-00000001".to_string(), "wf-00000002".to_string()]);
        assert!(warning.contains("wf-00000001, wf-00000002"), "{warning}");
        assert!(!abandoned_warning(&[]).contains("--resume"));
    }

    #[test]
    fn only_the_backfill_notice_is_dropped() {
        let notice = |summary: &str| {
            ServerNotification::DeprecationNotice(DeprecationNoticeNotification {
                summary: summary.to_string(),
                details: None,
            })
        };
        assert!(is_backfill_deprecation_notice(&notice(
            "Full-history hydration is deprecated for paginated threads; omit `includeTurns` or set it to `false`, then page with `thread/turns/list` and `thread/items/list`."
        )));
        assert!(!is_backfill_deprecation_notice(&notice(
            "Some other deprecation."
        )));
    }
}
