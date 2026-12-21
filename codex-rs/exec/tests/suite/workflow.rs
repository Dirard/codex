//! Fork: `codex exec` waits for workflow runs (`specs/dynamic-workflow-2026-10-25.md`, R7.5).
#![cfg(not(target_os = "windows"))]

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use core_test_support::responses;
use core_test_support::test_codex_exec::test_codex_exec;
use serde_json::Value;
use serde_json::json;
use wiremock::Mock;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

// Fork: `codex exec workflow` (specs/claude-workflows-on-codex-2026-12-21.md, UC4).
#[path = "workflow_command.rs"]
mod command;

const AGENT_MARKER: &str = "You are a workflow agent started by an orchestration script";
const NOTIFICATION_MARKER: &str = "<workflow_notification>";
const AGENT_SCRIPT: &str = "export const meta = { name: 'exec-run', description: 'd' };\nreturn await agent('TASK-EXEC');\n";

/// Answers the parent and the workflow agent by request content.
#[derive(Clone, Default)]
struct Routed {
    served: Arc<Mutex<Vec<&'static str>>>,
    script: String,
    agent_delay: Duration,
    /// How long the answer that ends the first turn takes.
    after_tool_delay: Duration,
}

fn message(id: &str, text: &str) -> String {
    responses::sse(vec![
        responses::ev_response_created(id),
        responses::ev_assistant_message(&format!("msg-{id}"), text),
        responses::ev_completed(id),
    ])
}

/// The directories of every workflow run under `home`.
fn run_dirs(home: &Path) -> Vec<PathBuf> {
    let children = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect()
    };
    children(&home.join("workflows"))
        .iter()
        .flat_map(|thread| children(thread))
        .collect()
}

fn journal_records(run_dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(run_dir.join("journal.jsonl"))
        .expect("journal")
        .lines()
        .map(|line| serde_json::from_str(line).expect("record"))
        .collect()
}

fn send_signal(pid: u32, signal: libc::c_int) {
    let pid = libc::pid_t::try_from(pid).expect("pid");
    // SAFETY: `pid` is a child process of this test that nobody has waited for yet.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

/// The built-in provider would first try WebSockets, which the mock server does not speak.
fn provider_config(server: &wiremock::MockServer) -> String {
    format!(
        r#"model_provider = "mock"

[model_providers.mock]
name = "mock"
base_url = "{}/v1"
env_key = "CODEX_API_KEY"
wire_api = "responses"
supports_websockets = false
request_max_retries = 0
stream_max_retries = 0
"#,
        server.uri()
    )
}

fn has_call_output(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|body| {
        body["input"].as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| item["type"] == "function_call_output" && item["call_id"] == "wf-1")
        })
    })
}

impl Respond for Routed {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body).to_string();
        let (name, sse, delay) = if body.contains(AGENT_MARKER) {
            (
                "agent",
                message("resp-agent", "the agent answer"),
                self.agent_delay,
            )
        } else if body.contains(NOTIFICATION_MARKER) {
            (
                "notified",
                message("resp-notified", "FINAL: the workflow finished"),
                Duration::ZERO,
            )
        } else if has_call_output(&body) {
            (
                "after_tool",
                message("resp-after-tool", "Started; waiting for the notification."),
                self.after_tool_delay,
            )
        } else {
            let arguments = json!({ "script": self.script }).to_string();
            (
                "start",
                responses::sse(vec![
                    responses::ev_response_created("resp-start"),
                    responses::ev_function_call("wf-1", "workflow", &arguments),
                    responses::ev_completed("resp-start"),
                ]),
                Duration::ZERO,
            )
        };
        self.served.lock().expect("served").push(name);
        responses::sse_response(sse).set_delay(delay)
    }
}

async fn run_exec(
    agent_delay: Duration,
    extra: &[&str],
) -> anyhow::Result<(String, Vec<&'static str>)> {
    run_exec_with_flags(
        test_codex_exec(),
        agent_delay,
        &["features.workflows=true"],
        extra,
    )
    .await
}

/// [`run_exec`] in `test` with `flags` instead of an explicit `features.workflows=true`.
async fn run_exec_with_flags(
    test: core_test_support::test_codex_exec::TestCodexExecBuilder,
    agent_delay: Duration,
    flags: &[&str],
    extra: &[&str],
) -> anyhow::Result<(String, Vec<&'static str>)> {
    let server = responses::start_mock_server().await;
    let routed = Routed {
        served: Arc::default(),
        script: AGENT_SCRIPT.to_string(),
        agent_delay,
        after_tool_delay: Duration::ZERO,
    };
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(routed.clone())
        .mount(&server)
        .await;

    let mut cmd = test.cmd_with_server(&server);
    cmd.arg("--skip-git-repo-check")
        .arg("-C")
        .arg(test.cwd_path())
        .arg("-c")
        .arg("features.collab=true")
        .arg("-c")
        .arg("features.multi_agent_v2=true");
    for arg in flags.iter().chain(extra) {
        cmd.arg("-c").arg(arg);
    }
    let output = cmd
        .arg("run the workflow")
        .timeout(Duration::from_secs(60))
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let served = routed.served.lock().expect("served").clone();
    Ok((stdout, served))
}

/// R7.5: exec stays alive after its first turn, processes the turn started by the run's
/// notification and prints that turn's final message.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_waits_for_workflow_runs_and_prints_the_notification_turn() -> anyhow::Result<()> {
    let (stdout, served) = run_exec(Duration::from_millis(1500), &[]).await?;
    assert!(stdout.contains("FINAL: the workflow finished"), "{stdout}");
    assert_eq!(served, vec!["start", "after_tool", "agent", "notified"]);
    Ok(())
}

/// Fork-features-default-on R4.2: `workflows` is on by default, and exec waits for a run the
/// same way without an explicit flag (production defaults, without the harness pins of UC6).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_waits_for_workflow_runs_with_the_default() -> anyhow::Result<()> {
    let test = test_codex_exec();
    core_test_support::fork_defaults::use_production_feature_defaults(test.home_path());
    let (stdout, served) = run_exec_with_flags(test, Duration::from_millis(1500), &[], &[]).await?;
    assert!(stdout.contains("FINAL: the workflow finished"), "{stdout}");
    assert_eq!(served, vec!["start", "after_tool", "agent", "notified"]);
    Ok(())
}

/// R7.5: after `workflows.exec_wait_timeout_ms` exec cancels the run and processes the turn
/// of its `cancelled` notification before exiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_cancels_runs_after_the_wait_timeout() -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let (stdout, served) = run_exec(
        Duration::from_secs(120),
        &["workflows.exec_wait_timeout_ms=1000"],
    )
    .await?;
    assert!(started.elapsed() < Duration::from_secs(60));
    assert!(stdout.contains("FINAL: the workflow finished"), "{stdout}");
    // The agent may be cancelled before its first request reaches the model.
    assert_eq!(&served[..2], &["start", "after_tool"]);
    assert_eq!(served.last(), Some(&"notified"));
    Ok(())
}

/// What `codex exec` left after a SIGTERM while its run was active.
struct Interrupted {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed: Duration,
    /// The file of `--output-last-message`.
    last_message: String,
    run_id: String,
    last_record: Value,
}

/// Starts `codex exec` with a run whose agent answers after two minutes, and sends SIGTERM
/// once the first turn reached its last step and the agent started, plus `pause`.
async fn interrupt_exec(
    after_tool_delay: Duration,
    pause: Duration,
    args: &[&str],
) -> anyhow::Result<Interrupted> {
    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let routed = Routed {
        served: Arc::default(),
        script: AGENT_SCRIPT.to_string(),
        agent_delay: Duration::from_secs(120),
        after_tool_delay,
    };
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(routed.clone())
        .mount(&server)
        .await;
    std::fs::write(
        test.cwd_path().join("schema.json"),
        json!({ "type": "object", "properties": {}, "required": [], "additionalProperties": false })
            .to_string(),
    )?;
    std::fs::write(
        test.home_path().join("config.toml"),
        provider_config(&server),
    )?;
    let mut child = std::process::Command::new(codex_utils_cargo_bin::cargo_bin("codex-exec")?)
        .current_dir(test.cwd_path())
        .env("CODEX_HOME", test.home_path())
        .env("CODEX_SQLITE_HOME", test.home_path())
        .env("CODEX_API_KEY", "dummy")
        .args(core_test_support::fork_defaults::upstream_test_exec_args(
            test.home_path(),
        ))
        .args(["-c", "features.collab=true"])
        .args(["-c", "features.multi_agent_v2=true"])
        .args(["-c", "features.workflows=true"])
        .args(["--skip-git-repo-check", "-o", "last.txt"])
        .args(args)
        .arg("run the workflow")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let waited = tokio::time::timeout(Duration::from_secs(30), async {
        let reached = |step| routed.served.lock().expect("served").contains(&step);
        while !(reached("after_tool") && reached("agent")) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if waited.is_err() {
        let _ = child.kill();
        anyhow::bail!("the first turn did not reach its last step");
    }
    tokio::time::sleep(pause).await;
    let signalled = Instant::now();
    send_signal(child.id(), libc::SIGTERM);
    let output = tokio::time::timeout(
        Duration::from_secs(90),
        tokio::task::spawn_blocking(move || child.wait_with_output()),
    )
    .await???;
    let runs = run_dirs(test.home_path());
    assert_eq!(runs.len(), 1, "{runs:?}");
    Ok(Interrupted {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).to_string(),
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        elapsed: signalled.elapsed(),
        last_message: std::fs::read_to_string(test.cwd_path().join("last.txt"))?,
        run_id: runs[0]
            .file_name()
            .and_then(|name| name.to_str())
            .expect("run id")
            .to_string(),
        last_record: journal_records(&runs[0]).pop().expect("records"),
    })
}

/// Dialects R5.1: a signal during the turn, or while exec waits for the run between turns, ends
/// the wait: exec names the run, prints no earlier answer and fails, also with an output schema,
/// and the run is recorded as interrupted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_leaves_active_runs_on_a_signal() -> anyhow::Result<()> {
    let long_turn = Duration::from_secs(120);
    let between_turns = Duration::from_millis(1500);
    for (after_tool_delay, pause, args) in [
        (long_turn, Duration::from_millis(500), &[][..]),
        (Duration::ZERO, between_turns, &[]),
        (
            Duration::ZERO,
            between_turns,
            &["--output-schema", "schema.json"],
        ),
    ] {
        let done = interrupt_exec(after_tool_delay, pause, args).await?;
        let case = format!("{after_tool_delay:?} {args:?}: {}", done.stderr);
        assert_eq!(done.code, Some(1), "{case}");
        assert!(done.elapsed < Duration::from_secs(60), "{case}");
        assert!(
            done.stderr.contains(&format!(
                "codex exec was interrupted while workflow runs were active: {}.",
                done.run_id
            )),
            "{case}"
        );
        assert_eq!(done.stdout, "", "{case}");
        assert_eq!(done.last_message, "", "{case}");
        assert_eq!(done.last_record["kind"], "run_finished", "{case}");
        assert_eq!(done.last_record["status"], "interrupted", "{case}");
    }
    Ok(())
}

/// Answers `codex exec review --workflow`: the parent starts the built-in `review` by name,
/// its scope agent finds nothing to review, and the notification turn ends the run.
#[derive(Clone, Default)]
struct ReviewRouted {
    served: Arc<Mutex<Vec<(&'static str, String)>>>,
}

impl Respond for ReviewRouted {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body).to_string();
        let (name, sse) = if body.contains(AGENT_MARKER) {
            let scope = json!({
                "target": "changes against main",
                "diff_command": "git diff HEAD --",
                "revision": null,
                "files": [],
                "focus": null,
                "empty_reason": "no changes against main",
            });
            ("agent", message("resp-agent", &scope.to_string()))
        } else if body.contains(NOTIFICATION_MARKER) {
            (
                "notified",
                message("resp-notified", "FINAL: the review found nothing"),
            )
        } else if has_call_output(&body) {
            (
                "after_tool",
                message("resp-after-tool", "Started the review."),
            )
        } else {
            let arguments =
                json!({ "name": "builtin-review", "args": { "effort": "low", "base": "main" } })
                    .to_string();
            (
                "start",
                responses::sse(vec![
                    responses::ev_response_created("resp-start"),
                    responses::ev_function_call("wf-1", "workflow", &arguments),
                    responses::ev_completed("resp-start"),
                ]),
            )
        };
        self.served.lock().expect("served").push((name, body));
        responses::sse_response(sse)
    }
}

/// Builtin-workflows R10.1, R10.4: `codex exec review --workflow=low --base main` starts an
/// ordinary turn with the canonical review text instead of `review/start`, and prints the
/// final message of the turn the run's notification starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_review_workflow_sends_the_canonical_turn() -> anyhow::Result<()> {
    let test = test_codex_exec();
    let server = responses::start_mock_server().await;
    let routed = ReviewRouted::default();
    Mock::given(method("POST"))
        .and(path_regex(".*/responses$"))
        .respond_with(routed.clone())
        .mount(&server)
        .await;

    let mut cmd = test.cmd_with_server(&server);
    cmd.arg("--skip-git-repo-check")
        .arg("-C")
        .arg(test.cwd_path());
    for feature in ["collab", "multi_agent_v2", "workflows", "builtin_workflows"] {
        cmd.arg("-c").arg(format!("features.{feature}=true"));
    }
    let output = cmd
        .args(["review", "--workflow=low", "--base", "main"])
        .timeout(Duration::from_secs(60))
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("FINAL: the review found nothing"),
        "{stdout}"
    );
    let served = routed.served.lock().expect("served").clone();
    assert_eq!(
        served.iter().map(|(name, _)| *name).collect::<Vec<_>>(),
        vec!["start", "after_tool", "agent", "notified"]
    );
    let first = &served[0].1;
    let expected = serde_json::to_string(&codex_workflow::review_turn_text(
        &json!({ "effort": "low", "base": "main" }),
    ))?;
    // The turn carries the canonical text, as a JSON string inside the request body.
    assert!(first.contains(expected.trim_matches('"')), "{first}");
    assert!(
        !first.contains("Review the code changes against the base branch"),
        "{first}"
    );
    Ok(())
}
