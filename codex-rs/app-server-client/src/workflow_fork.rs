//! Fork: workflow runs that the embedding command starts itself
//! (`specs/claude-workflows-on-codex-2026-12-21.md`, UC4.1).

use std::future::Future;
use std::io::Result as IoResult;

use codex_core::HostWorkflowRequest;
use codex_core::HostWorkflowRun;
use codex_protocol::ThreadId;

use crate::InProcessAppServerClient;

impl InProcessAppServerClient {
    /// Starts a workflow run on a thread loaded in this embedded server, without a turn of its
    /// model; see `CodexThread::start_workflow_run`. The future does not borrow the client,
    /// whose events the caller has to serve meanwhile. Dropping it before it returns starts
    /// nothing.
    pub fn fork_start_workflow(
        &self,
        thread_id: ThreadId,
        request: HostWorkflowRequest,
    ) -> impl Future<Output = IoResult<HostWorkflowRun>> + Send + use<> {
        let reader = self.thread_permissions_reader.clone();
        async move { reader.fork_start_workflow(thread_id, request).await }
    }
}
