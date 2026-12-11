//! Fork: the workflow residency pool (`specs/dynamic-workflow-2026-10-25.md`, UC4).
//!
//! Workflow children have their own residency pool, so a run neither consumes nor evicts
//! the agents the model delegates to directly. The pool is a second `V2ResidencyState`
//! inside the first one, under the same lock.

use super::*;

/// The residency pool a V2 child counts against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResidencyPool {
    Agents,
    Workflow,
}

impl ResidencyPool {
    /// Workflow children use the workflow pool.
    pub(crate) fn for_spawn(options: &crate::agent::types::SpawnAgentOptions) -> Self {
        if options.workflow_child.is_some() {
            Self::Workflow
        } else {
            Self::Agents
        }
    }

    /// The pool capacity. The workflow pool holds the agents that every allowed run may have
    /// working at once; `agents_capacity` is the capacity of the agents pool.
    pub(super) fn capacity(self, config: &Config, agents_capacity: usize) -> usize {
        match self {
            Self::Agents => agents_capacity,
            Self::Workflow => config
                .workflows
                .max_concurrent_agents
                .saturating_mul(config.workflows.max_active_runs)
                .max(1),
        }
    }
}

impl V2ResidencyState {
    /// The residents and pending reservations of `pool`.
    pub(super) fn pool(&mut self, pool: ResidencyPool) -> &mut Self {
        match pool {
            ResidencyPool::Agents => self,
            ResidencyPool::Workflow => self.workflow.get_or_insert_with(Box::default),
        }
    }

    /// The pool that holds `thread_id`, as a resident or a pending reservation: a workflow
    /// child stays in its own pool.
    pub(super) fn pool_of(&mut self, thread_id: ThreadId) -> &mut Self {
        let in_workflow_pool = self.workflow.as_ref().is_some_and(|workflow| {
            workflow.residents.contains(&thread_id) || workflow.pending.contains(&thread_id)
        });
        if in_workflow_pool {
            self.pool(ResidencyPool::Workflow)
        } else {
            self
        }
    }

    /// Leave every pool.
    pub(super) fn remove_resident(&mut self, thread_id: ThreadId) {
        self.residents
            .retain(|resident_thread_id| *resident_thread_id != thread_id);
        if let Some(workflow) = self.workflow.as_mut() {
            workflow
                .residents
                .retain(|resident_thread_id| *resident_thread_id != thread_id);
        }
    }
}

impl LocalAgentControl {
    /// A reloaded workflow child returns to the workflow pool.
    pub(super) fn reload_pool(&self, thread_id: ThreadId) -> ResidencyPool {
        if self.runtime.workflow_children.is_workflow_thread(thread_id) {
            ResidencyPool::Workflow
        } else {
            ResidencyPool::Agents
        }
    }

    /// Reserve a slot for `thread_id` in `pool`; a spawn names its pool before the workflow
    /// run binds the new thread.
    pub(in crate::agent::control) async fn reserve_v2_residency_slot_in(
        &self,
        state: &Arc<ThreadManagerState>,
        config: &Config,
        membership: &AgentTreeMembership,
        thread_id: ThreadId,
        pool: ResidencyPool,
    ) -> CodexResult<V2ResidencySlot> {
        let capacity = pool.capacity(
            config,
            config
                .effective_agent_max_threads(MultiAgentVersion::V2)
                .unwrap_or(usize::MAX),
        );
        Arc::clone(&self.runtime.residency)
            .reserve_slot(state, capacity, membership, thread_id, pool)
            .await
    }
}

impl CodexThread {
    /// Fork (agent worktree isolation, P2-1): the loaded agent rests: it started its work
    /// and could be unloaded now, with no turn, background work or pending trigger.
    pub(crate) async fn fork_at_rest(&self) -> bool {
        !matches!(
            self.agent_status().await,
            crate::agent::AgentStatus::PendingInit
        ) && super::is_unloadable(self).await
    }

    /// Fork (R7, deferred-fixes-3): the agent is actively in a turn, as opposed to resting with
    /// only background work. A close names such an agent as still working and waits for it; an
    /// agent at rest whose only tie to the worktree is a background process is named by the
    /// process check instead, with the session_id and command that stop it.
    pub(crate) async fn fork_in_turn(&self) -> bool {
        matches!(
            self.agent_status().await,
            crate::agent::AgentStatus::PendingInit | crate::agent::AgentStatus::Running
        ) || self.session.active_turn.lock().await.is_some()
    }
}

/// Unloading would kill an armed process or skip a turn a notification starts (other queued
/// notifications are recorded by the shutdown, R3.6, R2.5), or a workflow run still waits
/// for this child's answer.
pub(super) async fn blocks_eviction(thread: &CodexThread) -> bool {
    thread.session.background_terminals_block_eviction().await
        || thread
            .session
            .services
            .local_agent_runtime
            .workflow_children
            .has_pending_call(thread.session.thread_id)
        // Scheduled wakeups (R6.3): unloading would lose a child's pending wakeup.
        || crate::fork_wakeup::pending_wakeup(&thread.session.services.thread_extension_data)
            .is_some()
}

impl LocalAgentRuntime {
    /// Fork (scheduled wakeups R6.1, R6.2): the pending wakeup of a loaded agent.
    pub(crate) async fn fork_pending_wakeup(
        &self,
        thread_id: ThreadId,
    ) -> Option<crate::fork_wakeup::PendingWakeupView> {
        let thread = self.upgrade().ok()?.get_thread(thread_id).await.ok()?;
        crate::fork_wakeup::pending_wakeup(thread.thread_extension_data())
    }
}
