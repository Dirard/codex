//! Fork: real TUI startup never runs turns through a background server of another build
//! and never ends because a background server is unusable; the session continues on the
//! embedded app-server with a startup warning (`specs/daemon-version-guard-2026-11-08.md`).

use super::focus_palette::PtyCodex;
use super::focus_palette::write_test_config;
use anyhow::Result;
use anyhow::ensure;
use codex_app_server_protocol::JSONRPCMessage;
use futures::SinkExt;
use futures::StreamExt;
use serde_json::json;
use std::cell::Cell;
use std::path::Path;
use tempfile::TempDir;
use tokio::net::UnixListener;
use tokio_tungstenite::tungstenite::Message;

thread_local! {
    static FORK_DAEMON_POLICY: Cell<bool> = const { Cell::new(false) };
}

/// Whether a PTY Codex started on this thread keeps the upstream daemon policy.
pub(super) fn upstream_daemon_policy() -> bool {
    !FORK_DAEMON_POLICY.get()
}

fn with_fork_policy(start: impl FnOnce() -> Result<PtyCodex>) -> Result<PtyCodex> {
    FORK_DAEMON_POLICY.set(true);
    let started = start();
    FORK_DAEMON_POLICY.set(false);
    started
}

fn start_with_fork_policy(cwd: &Path, home: TempDir) -> Result<PtyCodex> {
    with_fork_policy(|| PtyCodex::start(cwd, home, &[]))
}

/// Serves the control socket of `home` as a daemon of another version. Every connection
/// gets an identity handshake: the guard's probe and the daemon status query. Any other
/// request means the session used this daemon and ends the task with an error.
fn serve_daemon_of_another_version(home: &Path) -> Result<tokio::task::JoinHandle<Result<()>>> {
    let socket = codex_app_server_client::app_server_control_socket_path(home)?;
    let directory = socket
        .parent()
        .ok_or_else(|| anyhow::anyhow!("the control socket has no directory"))?;
    std::fs::create_dir_all(directory)?;
    let listener = UnixListener::bind(socket.as_path())?;
    Ok(tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await?;
            let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                continue;
            };
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let JSONRPCMessage::Request(request) = serde_json::from_str(&text)? else {
                    continue;
                };
                anyhow::ensure!(
                    request.method == "initialize",
                    "the session used a daemon of another build: {}",
                    request.method
                );
                let response = json!({"id": request.id, "result": {
                    "userAgent": "daemon-test/0.0.1",
                    "codexHome": "/tmp/daemon-test",
                    "platformFamily": "unix",
                    "platformOs": "linux",
                    "experimentalProtocolDigest": "another-build",
                }});
                socket
                    .send(Message::Text(response.to_string().into()))
                    .await?;
            }
        }
    }))
}

/// Fails when the session sent the fake daemon anything but an identity handshake.
async fn expect_daemon_unused(server: tokio::task::JoinHandle<Result<()>>) -> Result<()> {
    if server.is_finished() {
        server.await??;
        anyhow::bail!("the fake daemon stopped");
    }
    server.abort();
    Ok(())
}

/// Opens the collapsed startup warning, checks it, and confirms the embedded app-server.
fn expect_embedded_session_with_warning(terminal: &mut PtyCodex, warning: &str) -> Result<()> {
    terminal.wait_for_startup()?;
    terminal.wait_for_screen("warning")?;
    terminal.write_input(b"\x14")?;
    terminal.wait_for_screen("Running without the shared background server")?;
    ensure!(
        terminal.screen_contains(warning),
        "missing {warning:?}:\n{}",
        terminal.screen_contents()
    );
    terminal.write_input(b"\x14")?;
    terminal.write_input(b"/status")?;
    terminal.wait_for_screen("show current session configuration")?;
    terminal.read_output(std::time::Duration::from_millis(/*millis*/ 200))?;
    terminal.write_input(b"\r")?;
    terminal.wait_for_screen("Model:")?;
    ensure!(!terminal.screen_contains("unix://"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_of_another_version_is_replaced_by_the_embedded_app_server() -> Result<()> {
    let cwd = codex_utils_cargo_bin::repo_root()?;
    let home = tempfile::tempdir_in("/tmp")?;
    write_test_config(home.path(), &cwd)?;
    let server = serve_daemon_of_another_version(home.path())?;
    let mut terminal = start_with_fork_policy(&cwd, home)?;
    let version = env!("CARGO_PKG_VERSION");
    expect_embedded_session_with_warning(
        &mut terminal,
        &format!("it runs Codex 0.0.1, not this session's Codex {version}"),
    )?;
    expect_daemon_unused(server).await
}

/// `fork <id> --worktree` looks its source thread up before the session's own daemon check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worktree_fork_does_not_look_threads_up_through_a_daemon_of_another_version() -> Result<()>
{
    let cwd = codex_utils_cargo_bin::repo_root()?;
    let home = tempfile::tempdir_in("/tmp")?;
    write_test_config(home.path(), &cwd)?;
    let server = serve_daemon_of_another_version(home.path())?;

    // A missing thread ends the lookup before any checkout is created.
    let missing = "00000000-0000-0000-0000-000000000001";
    let mut terminal =
        with_fork_policy(|| PtyCodex::start_cli(&cwd, home, &["fork", "--worktree", missing]))?;
    let expected = "Session not found";
    if terminal.wait_for_screen(expected).is_err() {
        // Codex exits right after printing the error, so its last output can still be unread.
        for _ in 0..10 {
            terminal.read_output(std::time::Duration::from_millis(/*millis*/ 50))?;
        }
    }
    expect_daemon_unused(server).await?;
    ensure!(
        terminal.screen_contains(expected),
        "missing {expected:?}:\n{}",
        terminal.screen_contents()
    );
    Ok(())
}

/// A new user of the fork: daemon auto-start is on, and this CLI has no complete package
/// to install the daemon from.
#[test]
fn failed_daemon_start_continues_on_the_embedded_app_server() -> Result<()> {
    let cwd = codex_utils_cargo_bin::repo_root()?;
    let home = tempfile::tempdir_in("/tmp")?;
    write_test_config(home.path(), &cwd)?;
    let config = home.path().join("config.toml");
    let contents = std::fs::read_to_string(&config)?;
    std::fs::write(
        config,
        contents.replace("features.daemon_auto_start = false\n", ""),
    )?;
    let mut terminal = start_with_fork_policy(&cwd, home)?;
    expect_embedded_session_with_warning(&mut terminal, "it could not start")
}
