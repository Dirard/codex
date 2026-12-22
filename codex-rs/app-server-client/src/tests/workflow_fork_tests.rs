//! Fork: the embedded client reaches the start of a workflow run
//! (`specs/claude-workflows-on-codex-2026-12-21.md`, UC4.1); the runs themselves are tested in
//! `codex-core` and `codex-exec`.
use super::*;
use codex_core::HostWorkflowRequest;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn a_workflow_starts_only_on_a_loaded_thread_that_can_run_it() {
    let client = start_test_client(SessionSource::Exec).await;
    let request = HostWorkflowRequest {
        script: Some("export const meta = { name: 'x', description: 'd' };\nreturn 1;\n".into()),
        ..Default::default()
    };

    let missing = client
        .fork_start_workflow(ThreadId::new(), request.clone())
        .await
        .unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound);

    // The refusal comes from the thread, so the request reached it.
    let started: ThreadStartResponse = client
        .request_typed(ClientRequest::ThreadStart {
            request_id: RequestId::Integer(1),
            params: ThreadStartParams {
                ephemeral: Some(true),
                ..ThreadStartParams::default()
            },
        })
        .await
        .unwrap();
    let thread_id = ThreadId::from_string(&started.thread.id).unwrap();
    let refused = client
        .fork_start_workflow(thread_id, request.clone())
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("saved to disk"), "{refused}");

    let start = client.fork_start_workflow(thread_id, request);
    client.shutdown().await.unwrap();
    start.await.unwrap_err();
}
