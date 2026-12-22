//! Fork: direct access of an embedder to `CodexThread::start_workflow_run`
//! (`specs/claude-workflows-on-codex-2026-12-21.md`, UC4.1). It takes the way of
//! [`ThreadPermissionsReader::read`], past the protocol: only the local `codex exec workflow`
//! starts runs, so no client-facing method exists for it.

use codex_core::HostWorkflowRequest;
use codex_core::HostWorkflowRun;

use super::*;

impl ThreadPermissionsReader {
    /// Starts a workflow run on a loaded thread without a turn. Dropping the future before it
    /// returns starts nothing.
    pub async fn fork_start_workflow(
        &self,
        thread_id: ThreadId,
        request: HostWorkflowRequest,
    ) -> IoResult<HostWorkflowRun> {
        let thread_manager = self
            .thread_manager
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| {
                IoError::new(
                    ErrorKind::BrokenPipe,
                    "in-process app-server runtime is closed",
                )
            })?;
        let thread = thread_manager
            .get_thread(thread_id)
            .await
            .map_err(|err| IoError::new(ErrorKind::NotFound, err))?;
        drop(thread_manager);
        thread
            .start_workflow_run(request)
            .await
            .map_err(IoError::other)
    }
}
