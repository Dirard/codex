//! Fork: delivery of a child's terminal result to its parent, loaded or not.
//!
//! Results are queue-only mail. A loaded parent receives it before the child publishes its
//! terminal status; an unloaded parent keeps it in the runtime mailbox. Workflow children
//! report to their run instead (`specs/dynamic-workflow-2026-10-25.md`, UC3). A V3 worker's
//! completed turn sends only the fork's notes (worktree checkpoint, pending wakeup).

use super::*;
use crate::agent::api::AgentTurnOutcome;

impl LocalAgentControl {
    /// Delivers a terminal result to a loaded or unloaded parent.
    ///
    /// Loaded recipients receive the mail synchronously, before the sender publishes its
    /// terminal status, while their residency is pinned. Queue-only mail for an unloaded
    /// recipient is retained in the runtime mailbox, as `submit_inter_agent_communication` does.
    /// Results are queue-only; turn-triggering mail belongs to `send_inter_agent_communication`,
    /// which also carries turn start options.
    ///
    /// A terminal result follows upstream's rules for agent-tree suspension: it counts as an
    /// unconfirmed write from the moment it is handed over until its recipient records it, it
    /// does not wait for an eviction that owns the recipient's residency gate (the evicting
    /// runtime puts the mail it received ahead of it in the mailbox), and its sender, which
    /// holds tree membership until it publishes the result, is not admitted again.
    pub(crate) async fn enqueue_inter_agent_communication(
        &self,
        agent_id: ThreadId,
        communication: InterAgentCommunication,
        context: AgentCommunicationContext,
    ) -> CodexResult<String> {
        let state = self.runtime.upgrade()?;
        let terminal_result = context.kind == AgentCommunicationKind::Result;
        // Publish only at the handover: a published result stays an unconfirmed write until
        // it is recorded, and a dropped delivery never releases it.
        let publish = || {
            Some(MessageDelivery::publish(
                &context,
                state.extensions.message_lifecycle_contributors(),
                (terminal_result || context.kind == AgentCommunicationKind::ParentMessage)
                    .then_some(&self.runtime.unconfirmed_results),
            ))
        };
        let log_content = crate::agent_communication::send_log_content(&communication);
        // A second attempt observes the registry after an eviction that raced the pin.
        let mut attempts_left = 2;
        let communication_id = loop {
            attempts_left -= 1;
            let (thread, guard) = {
                // Choose the loaded recipient or the eviction mailbox while reload is fenced.
                let threads = state.threads.read().await;
                let thread = match threads.get(&agent_id) {
                    Some(thread) if thread.session_source.is_internal() => {
                        return Err(CodexErr::ThreadNotFound(agent_id));
                    }
                    thread => thread,
                };
                let guard = thread
                    .filter(|_| terminal_result)
                    .and_then(|thread| Arc::clone(&thread.residency_gate).try_read_owned().ok());
                if !communication.trigger_turn
                    && (thread.is_none() || (terminal_result && guard.is_none()))
                {
                    let _membership = (!terminal_result)
                        .then(|| self.runtime.admit_start())
                        .transpose()?;
                    if thread.is_none() {
                        self.runtime.ensure_agent_known(agent_id)?;
                    }
                    let submission_id = uuid::Uuid::now_v7().to_string();
                    self.runtime.mailboxes.enqueue(
                        agent_id,
                        Some(submission_id.clone()),
                        vec![crate::PendingAgentMessage::new(communication, publish())],
                    )?;
                    break submission_id;
                }
                (
                    thread.cloned().ok_or(CodexErr::ThreadNotFound(agent_id))?,
                    guard,
                )
            };
            if communication.trigger_turn {
                thread
                    .ensure_execution_capacity_for_turn_start(self)
                    .await?;
            }
            let _residency_guard = match guard {
                Some(guard) => {
                    self.runtime.touch_v2_recipient(&thread);
                    Some(guard)
                }
                None => match thread
                    .session
                    .services
                    .local_agent_runtime
                    .pin_v2_residency(&thread)
                    .await
                {
                    Ok(guard) => guard,
                    Err(err)
                        if attempts_left > 0
                            && matches!(err.details(), CodexErrorDetails::ThreadNotFound(_)) =>
                    {
                        continue;
                    }
                    Err(err) => return Err(err),
                },
            };
            break thread
                .session
                .enqueue_inter_agent_communication(crate::PendingAgentMessage::new(
                    communication,
                    publish(),
                ))
                .await;
        };
        crate::agent_communication::emit_agent_communication_send(
            &communication_id,
            &context,
            log_content.as_deref(),
            agent_id,
        );
        Ok(communication_id)
    }

    /// `send_inter_agent_communication` for a child's terminal result. Results are queue-only
    /// and never start a turn, so `start_options` is not used.
    pub(super) async fn deliver_result_communication(
        &self,
        agent_id: ThreadId,
        communication: InterAgentCommunication,
        context: AgentCommunicationContext,
        _start_options: TurnStartOptions,
    ) -> CodexResult<String> {
        self.enqueue_inter_agent_communication(agent_id, communication, context)
            .await
    }

    /// The completed turn of a V3 worker, which reports its result itself (#65076): the parent
    /// gets no completion text, only what the fork adds to the completion mail
    /// ([`Self::fork_completion_notes`]), as a queue-only result mail of its own. An isolated
    /// worker's changes are thus on its branch before the parent hears that the turn ended
    /// (spec UC4), though a report the worker sent during the turn can reach the parent
    /// earlier. A pending wakeup is named (R6.1). A worker with neither sends nothing.
    pub(super) async fn fork_report_worker_turn(
        &self,
        thread_id: ThreadId,
        parent_thread_id: ThreadId,
        parent_agent_path: AgentPath,
        child_agent_path: AgentPath,
    ) {
        let notes = self.fork_completion_notes(thread_id).await;
        if notes.is_empty() {
            return;
        }
        let Some(message) = format_inter_agent_completion_message(
            parent_agent_path.clone(),
            child_agent_path.clone(),
            &AgentStatus::Completed(Some(notes.join("\n\n"))),
        ) else {
            return;
        };
        let mut communication = InterAgentCommunication::new(
            child_agent_path,
            parent_agent_path,
            Vec::new(),
            message,
            /*trigger_turn*/ false,
        );
        communication.id = Some(codex_protocol::ResponseItemId::with_suffix(
            "amsg",
            uuid::Uuid::now_v7(),
        ));
        if let Err(err) = self
            .deliver_result_communication(
                parent_thread_id,
                communication,
                AgentCommunicationContext::new(AgentCommunicationKind::Result, thread_id),
                TurnStartOptions::default(),
            )
            .await
        {
            tracing::debug!(
                "failed to send the turn notes of worker {thread_id} to parent thread {parent_thread_id}: {err}"
            );
        }
    }

    /// A workflow child reports to its run, never to the parent (dynamic workflow, UC3).
    pub(super) fn deliver_to_workflow(
        &self,
        child_agent_path: &AgentPath,
        outcome: &AgentTurnOutcome,
    ) -> bool {
        self.runtime
            .workflow_children
            .deliver(child_agent_path, outcome)
    }

    /// Spawns a child whose first input is mail, as `spawn_agent` does for V2 children.
    #[cfg(test)]
    pub(crate) async fn spawn_agent_with_communication(
        &self,
        config: Config,
        communication: InterAgentCommunication,
        context: AgentCommunicationContext,
        session_source: Option<SessionSource>,
        options: crate::agent::types::SpawnAgentOptions,
    ) -> CodexResult<LiveAgent> {
        let (spawned_agent, _) = Box::pin(self.spawn_agent_internal(
            config,
            super::spawn::SpawnInitialInput::InterAgentCommunication(communication, context),
            session_source,
            options,
        ))
        .await?;
        Ok(spawned_agent)
    }
}
