//! Fork: `codex exec workflow` (`specs/claude-workflows-on-codex-2026-12-21.md`, UC4).

use std::io::BufRead;
use std::io::BufReader;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use core_test_support::responses;
use core_test_support::test_codex_exec::TestCodexExecBuilder;
use core_test_support::test_codex_exec::test_codex_exec;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use wiremock::Mock;
use wiremock::MockServer;
use wiremock::Request;
use wiremock::Respond;
use wiremock::ResponseTemplate;
use wiremock::matchers::method;
use wiremock::matchers::path;
use wiremock::matchers::path_regex;

use super::AGENT_MARKER;
use super::journal_records;
use super::message;
use super::provider_config;
use super::run_dirs;
use super::send_signal;

const LIMIT: Duration = Duration::from_secs(60);
const LONG: Duration = Duration::from_secs(120);

/// The answer to an agent's request with this body, and how long it takes.
type Answer = Arc<dyn Fn(&str) -> (String, Duration) + Send + Sync>;

/// Serves the agents of a run. A request that is not an agent's is one of the root model, which
/// the command must never make (R4.2).
#[derive(Clone)]
struct Model {
    answer: Answer,
    /// `root`, or the task marker of an agent (`TASK-…`), in the order of arrival.
    requests: Arc<Mutex<Vec<String>>>,
    /// The body of the last request.
    last_body: Arc<Mutex<String>>,
}

impl Respond for Model {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body = String::from_utf8_lossy(&request.body).to_string();
        self.last_body.lock().expect("body").clone_from(&body);
        if !body.contains(AGENT_MARKER) {
            self.requests.lock().expect("requests").push("root".into());
            return responses::sse_response(message("resp-root", "The root model answered."));
        }
        let task: String = body
            .split("TASK-")
            .nth(1)
            .unwrap_or_default()
            .chars()
            .take_while(char::is_ascii_uppercase)
            .collect();
        self.requests.lock().expect("requests").push(task);
        let (sse, delay) = (self.answer)(&body);
        responses::sse_response(sse).set_delay(delay)
    }
}

struct WorkflowExec {
    test: TestCodexExecBuilder,
    server: MockServer,
    model: Model,
}

struct Finished {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

/// Agents that answer at once.
fn echo_answers(_: &str) -> (String, Duration) {
    (message("resp-agent", "the answer"), Duration::ZERO)
}

impl WorkflowExec {
    async fn new(
        answer: impl Fn(&str) -> (String, Duration) + Send + Sync + 'static,
    ) -> anyhow::Result<Self> {
        let test = test_codex_exec();
        let server = responses::start_mock_server().await;
        std::fs::write(
            test.home_path().join("config.toml"),
            provider_config(&server)
                + "\n[features]\ncollab = true\nworkflows = true\n\n[features.multi_agent_v2]\nenabled = true\ntool_namespace = \"agents\"\n",
        )?;
        let model = Model {
            answer: Arc::new(answer),
            requests: Arc::default(),
            last_body: Arc::default(),
        };
        Mock::given(method("POST"))
            .and(path_regex(".*/responses$"))
            .respond_with(model.clone())
            .mount(&server)
            .await;
        Ok(Self {
            test,
            server,
            model,
        })
    }

    /// A file in the working folder of the command.
    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.test.cwd_path().join(name);
        std::fs::write(&path, text).expect("write a file");
        path
    }

    fn config(&self, more: &str) {
        let path = self.test.home_path().join("config.toml");
        let text = std::fs::read_to_string(&path).expect("config");
        std::fs::write(path, format!("{text}\n{more}")).expect("config");
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(
            codex_utils_cargo_bin::cargo_bin("codex-exec").expect("the codex-exec binary"),
        );
        command
            .current_dir(self.test.cwd_path())
            .env("TOKIO_WORKER_THREADS", "2")
            .env("CODEX_HOME", self.test.home_path())
            .env("CODEX_SQLITE_HOME", self.test.home_path())
            .env("CODEX_API_KEY", "dummy")
            .args(core_test_support::fork_defaults::upstream_test_exec_args(
                self.test.home_path(),
            ))
            .arg("--skip-git-repo-check")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    async fn run(&self, args: &[&str]) -> anyhow::Result<Finished> {
        finish(self.command(args).spawn()?, Instant::now()).await
    }

    fn requests(&self) -> Vec<String> {
        self.model.requests.lock().expect("requests").clone()
    }

    async fn wait_for_request(&self, task: &str) {
        wait_until(task, || {
            self.requests().iter().any(|request| request == task)
        })
        .await;
    }

    fn only_run(&self) -> PathBuf {
        let mut runs = run_dirs(self.test.home_path());
        assert_eq!(runs.len(), 1, "{runs:?}");
        runs.remove(0)
    }
}

async fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Waits for the end of `child`; `since` is when what is measured began.
async fn finish(child: Child, since: Instant) -> anyhow::Result<Finished> {
    let pid = child.id();
    let waited = tokio::time::timeout(
        LIMIT,
        tokio::task::spawn_blocking(move || child.wait_with_output()),
    )
    .await;
    let Ok(output) = waited else {
        send_signal(pid, libc::SIGKILL);
        anyhow::bail!("codex exec did not end within {LIMIT:?}");
    };
    let output = output??;
    Ok(Finished {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout)?,
        stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        elapsed: since.elapsed(),
    })
}

fn run_id(dir: &Path) -> String {
    dir.file_name()
        .and_then(|name| name.to_str())
        .expect("run id")
        .to_string()
}

/// The status in the last record of the journal in `dir`.
fn final_status(dir: &Path) -> Value {
    let last = journal_records(dir).pop().expect("records");
    assert_eq!(last["kind"], "run_finished", "{last}");
    last["status"].clone()
}

const ONE_AGENT: &str = r#"export const meta = { name: 'one', description: 'd', phases: [{ title: 'Ask' }] };
phase('Ask');
return await agent('TASK-ONE', { label: 'one' });
"#;

/// R4.1, R4.2, R4.5: the script gets the bytes of the args, and stdout and `-o` get those of
/// its JSON: neither the order of keys nor a number is rewritten. Only the agent's request
/// reaches the model. `-C` moves the agents, not the files of the command line.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_workflow_prints_the_exact_result() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(echo_answers).await?;
    exec.file(
        "script.js",
        r#"export const meta = { name: 'exact', description: 'd', phases: [{ title: 'Ask' }] };
const answer = await agent('TASK-ONE');
return { b: 1e21, a: 'юникод ✓\n', answer, z: args.z, y: args.y };
"#,
    );
    let args = "{ \"z\": [1, 2.50],\n  \"y\": \"\\u0434а\" }\n";
    exec.file("args.json", args);
    let output = exec.file("out.json", "the result of an earlier run");
    let folder = exec.test.cwd_path().join("agent-folder");
    std::fs::create_dir(&folder)?;
    let done = exec
        .run(&[
            "-C",
            "agent-folder",
            "-o",
            "out.json",
            "workflow",
            "script.js",
            "--args",
            "@args.json",
        ])
        .await?;
    let expected = r#"{"b":1e+21,"a":"юникод ✓\n","answer":"the answer","z":[1,2.5],"y":"да"}"#;
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, format!("{expected}\n"));
    assert_eq!(std::fs::read_to_string(output)?, expected);
    assert_eq!(exec.requests(), vec!["ONE"]);
    let body = exec.model.last_body.lock().expect("body").clone();
    assert!(body.contains("agent-folder"), "{body}");

    let run = exec.only_run();
    assert_eq!(std::fs::read_to_string(run.join("args.json"))?, args);
    assert_eq!(std::fs::read_to_string(run.join("result.json"))?, expected);
    let progress: Vec<&str> = done
        .stderr
        .lines()
        .skip_while(|line| !line.starts_with("workflow exact: run "))
        .collect();
    assert_eq!(
        progress[..3],
        [
            format!(
                "workflow exact: run {}, journal {}",
                run_id(&run),
                run.display()
            )
            .as_str(),
            "agent 1 started",
            "agent 1 done, 0 tokens",
        ],
        "{}",
        done.stderr
    );
    assert!(
        progress[3].starts_with("workflow exact completed in ")
            && progress[3].ends_with(": 1 answer, 0 null, 0 tokens"),
        "{progress:?}"
    );
    assert_eq!(
        progress[4..],
        [format!("result: {}", run.join("result.json").display())]
    );
    Ok(())
}

/// R4.2: with the features of a release an agent that writes to the root thread starts no turn
/// of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_mail_does_not_wake_the_root() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|body: &str| {
        let sse = if body.contains("function_call_output") {
            message("resp-agent-2", "sent")
        } else {
            responses::sse(vec![
                responses::ev_response_created("resp-agent-1"),
                responses::ev_function_call(
                    "mail-1",
                    "send_message",
                    &json!({ "target": "/root", "message": "hello" }).to_string(),
                ),
                responses::ev_completed("resp-agent-1"),
            ])
        };
        (sse, Duration::ZERO)
    })
    .await?;
    std::fs::write(
        exec.test.home_path().join("config.toml"),
        provider_config(&exec.server),
    )?;
    core_test_support::fork_defaults::use_production_feature_defaults(exec.test.home_path());
    exec.file("script.js", ONE_AGENT);
    let done = exec
        .run(&[
            "-c",
            "features.multi_agent_v2=true",
            "workflow",
            "script.js",
        ])
        .await?;
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "\"sent\"\n");
    assert_eq!(exec.requests(), vec!["ONE", "ONE"]);
    Ok(())
}

/// R4.1, R4.4, R4.5, R4.6, R4.7: a failed run and refused arguments give code 1, a flag error
/// code 2; stdout stays empty and stderr says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failures_have_their_exit_codes() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(echo_answers).await?;
    exec.file(
        "throws.js",
        "export const meta = { name: 'throws', description: 'd' };\nlog('before');\nthrow new Error('the script gave up');\n",
    );
    exec.file("broken.js", "export const meta = { name: 'x' };\n");
    exec.file("script.js", ONE_AGENT);

    let failed = exec.run(&["workflow", "throws.js"]).await?;
    assert_eq!((failed.code, failed.stdout.as_str()), (Some(1), ""));
    let id = run_id(&exec.only_run());
    for expected in [
        "log: before".to_string(),
        "workflow throws failed in ".to_string(),
        "error: Error: the script gave up".to_string(),
        format!("workflow --resume {id}"),
    ] {
        assert!(
            failed.stderr.contains(&expected),
            "{expected}: {}",
            failed.stderr
        );
    }

    let cases: &[(&[&str], i32, &str)] = &[
        (&["workflow", "broken.js"], 1, "description"),
        (
            &["workflow", "script.js", "--args", "{x: 1}"],
            1,
            "--args is not JSON",
        ),
        (
            &["workflow", "script.js", "--json"],
            1,
            "does not support --json",
        ),
        (
            &["do it", "workflow", "script.js"],
            1,
            "a prompt before `workflow`",
        ),
        (
            &["-c", "features.workflows=false", "workflow", "script.js"],
            1,
            "features.workflows=true",
        ),
        (
            &["workflow", "script.js", "--no-such-flag"],
            2,
            "--no-such-flag",
        ),
        (&["workflow"], 2, "<SCRIPT>"),
    ];
    for (args, code, expected) in cases {
        let done = exec.run(args).await?;
        assert_eq!(
            (done.code, done.stdout.as_str()),
            (Some(*code), ""),
            "{args:?}: {}",
            done.stderr
        );
        assert!(
            done.stderr.contains(expected),
            "{args:?} without {expected}: {}",
            done.stderr
        );
    }
    assert_eq!(exec.requests(), Vec::<String>::new());
    assert_eq!(run_dirs(exec.test.home_path()).len(), 1);
    Ok(())
}

/// R4.1, R4.5: whatever ends the command, the output file does not keep an earlier result; the
/// script itself is no output file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_earlier_result_never_survives() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|_: &str| (message("resp-agent", "late"), LONG)).await?;
    exec.file(
        "throws.js",
        "export const meta = { name: 'throws', description: 'd' };\nthrow new Error('x');\n",
    );
    let script = exec.file("script.js", ONE_AGENT);
    for args in [
        &["-o", "out.json", "workflow", "throws.js"][..],
        &["-o", "out.json", "workflow", "missing.js"],
        &["-o", "out.json", "--worktree", "workflow", "script.js"],
    ] {
        let output = exec.file("out.json", "old");
        let done = exec.run(args).await?;
        assert_eq!(done.code, Some(1), "{args:?}: {}", done.stderr);
        assert_eq!(std::fs::read_to_string(output)?, "", "{args:?}");
    }

    let output = exec.file("out.json", "old");
    let child = exec
        .command(&["-o", "out.json", "workflow", "script.js"])
        .spawn()?;
    exec.wait_for_request("ONE").await;
    send_signal(child.id(), libc::SIGKILL);
    let killed = finish(child, Instant::now()).await?;
    assert_eq!((killed.code, killed.stdout.as_str()), (None, ""));
    assert_eq!(std::fs::read_to_string(output)?, "");

    std::os::unix::fs::symlink(&script, exec.test.cwd_path().join("alias.js"))?;
    for output in ["script.js", "./script.js", "alias.js"] {
        let done = exec.run(&["-o", output, "workflow", "script.js"]).await?;
        assert_eq!(done.code, Some(1), "{}", done.stderr);
        assert!(
            done.stderr.contains("is the input file script.js"),
            "{}",
            done.stderr
        );
        assert_eq!(std::fs::read_to_string(&script)?, ONE_AGENT);
    }
    Ok(())
}

/// R4.1, R4.7: only a regular file of a sensible size is read; a FIFO would block the command.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_files_are_refused_at_once() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(echo_answers).await?;
    exec.file("script.js", ONE_AGENT);
    exec.file("big.js", &" ".repeat(codex_workflow::MAX_SCRIPT_BYTES + 1));
    exec.file("big.json", &" ".repeat(codex_workflow::MAX_ARGS_BYTES + 1));
    std::fs::create_dir(exec.test.cwd_path().join("folder"))?;
    let fifo = exec.test.cwd_path().join("fifo");
    assert!(Command::new("mkfifo").arg(&fifo).status()?.success());
    for (file, expected) in [
        ("folder", "is not a regular file"),
        ("fifo", "is not a regular file"),
        ("big.js", "the limit is"),
    ] {
        let done = exec.run(&["workflow", file]).await?;
        assert_eq!(done.code, Some(1), "{file}: {}", done.stderr);
        assert!(done.stderr.contains(expected), "{file}: {}", done.stderr);
        let args = format!("@{}", file.replace("big.js", "big.json"));
        let done = exec
            .run(&["workflow", "script.js", "--args", &args])
            .await?;
        assert_eq!(done.code, Some(1), "{args}: {}", done.stderr);
        assert!(done.stderr.contains(expected), "{args}: {}", done.stderr);
    }
    assert_eq!(exec.requests(), Vec::<String>::new());
    Ok(())
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Turns the working folder into a repository with `a.txt` and lets agents work in worktrees.
fn isolate(exec: &WorkflowExec) {
    let cwd = exec.test.cwd_path();
    exec.file("a.txt", "base\n");
    git(cwd, &["init", "--quiet", "-b", "main"]);
    git(cwd, &["config", "user.name", "Codex Test"]);
    git(cwd, &["config", "user.email", "codex@example.invalid"]);
    git(cwd, &["add", "a.txt"]);
    git(
        cwd,
        &["commit", "--quiet", "--no-gpg-sign", "-m", "initial"],
    );
    exec.config("[features.agent_worktree_isolation]\nenabled = true\n");
}

/// An agent that changes `a.txt` in its folder and then answers, `delay` later.
fn edits_then_answers(body: &str, delay: Duration) -> (String, Duration) {
    runs_then_answers("echo changed > a.txt", body, delay)
}

fn runs_then_answers(cmd: &str, body: &str, delay: Duration) -> (String, Duration) {
    if body.contains("function_call_output") {
        return (message("resp-edit-2", "edited"), delay);
    }
    let arguments = json!({ "cmd": cmd, "login": false }).to_string();
    let sse = responses::sse(vec![
        responses::ev_response_created("resp-edit-1"),
        responses::ev_function_call("edit-1", "exec_command", &arguments),
        responses::ev_completed("resp-edit-1"),
    ]);
    (sse, Duration::ZERO)
}

/// The branch and base that the summary names for `agent 1 [edit]`; the branch has the change.
fn check_changes(exec: &WorkflowExec, stderr: &str) {
    let line = stderr
        .lines()
        .find(|line| line.starts_with("agent 1 [edit] changes: "))
        .unwrap_or_else(|| panic!("no changes in {stderr}"));
    let part = |name: &str| {
        line.split(name)
            .nth(1)
            .and_then(|rest| rest.split(',').next())
            .unwrap_or_else(|| panic!("no{name}in {line}"))
            .to_string()
    };
    let (branch, base) = (part(" branch "), part(" base "));
    let cwd = exec.test.cwd_path();
    assert!(branch.starts_with("codex/agents/"), "{line}");
    // The base holds the uncommitted files of the checkout too, so only the edit differs.
    assert_eq!(git(cwd, &["diff", "--name-only", &base, &branch]), "a.txt");
    assert!(
        part(" worktree ").starts_with(&*exec.test.home_path().to_string_lossy()),
        "{line}"
    );
    assert_eq!(git(cwd, &["show", &format!("{branch}:a.txt")]), "changed");
}

/// R4.6: a burst of log lines arrives whole, and the summary names the reason of a null and the
/// branch of an isolated agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn progress_is_complete_and_the_summary_names_the_changes() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|body: &str| {
        if body.contains("TASK-EDIT") {
            edits_then_answers(body, Duration::ZERO)
        } else {
            (message("resp-agent", "not JSON"), Duration::ZERO)
        }
    })
    .await?;
    isolate(&exec);
    exec.file(
        "script.js",
        r#"export const meta = { name: 'burst', description: 'd', phases: [{ title: 'Work' }] };
const edited = await agent('TASK-EDIT', { label: 'edit', isolation: 'worktree' });
const schema = { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'], additionalProperties: false };
const none = await agent('TASK-NULL', { label: 'none', schema });
for (let i = 0; i < 100; i++) log(`line ${i}`);
return { edited, none };
"#,
    );
    let done = exec
        .run(&["-s", "danger-full-access", "workflow", "script.js"])
        .await?;
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    assert_eq!(done.stdout, "{\"edited\":\"edited\",\"none\":null}\n");
    let lines: Vec<&str> = done
        .stderr
        .lines()
        .filter(|line| line.starts_with("log: line "))
        .collect();
    let expected: Vec<String> = (0..100).map(|i| format!("log: line {i}")).collect();
    assert_eq!(lines, expected);
    for expected in [
        "agent 2 [none] null: schema_invalid",
        ": 1 answer, 1 null (schema_invalid: 1), ",
    ] {
        assert!(
            done.stderr.contains(expected),
            "{expected}: {}",
            done.stderr
        );
    }
    check_changes(&exec, &done.stderr);
    Ok(())
}

/// R4.6: text of a script or an agent stays inside its own entry. It starts no line that looks
/// like one of the command, which a caller takes branches from, and no control sequence of it
/// reaches the terminal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_of_the_run_cannot_pose_as_the_command() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|_: &str| {
        let answer = "found\nagent 9 [x] changes: branch evil, base 0, worktree /\u{1b}[2J\u{7}";
        (message("resp-agent", answer), Duration::ZERO)
    })
    .await?;
    exec.file(
        "script.js",
        r#"export const meta = { name: 'pose', description: 'd', phases: [{ title: 'Work' }] };
const answer = await agent('TASK-ONE', { label: 'one\nresult: /evil' });
phase(`Next\r\nworkflow pose completed`);
log(answer);
throw new Error(answer);
"#,
    );
    let done = exec.run(&["workflow", "script.js"]).await?;
    assert_eq!(done.code, Some(1), "{}", done.stderr);
    let entries: Vec<&str> = done
        .stderr
        .lines()
        .skip_while(|line| !line.starts_with("workflow pose: run "))
        .skip(1)
        .collect();
    let forged = "    agent 9 [x] changes: branch evil, base 0, worktree /";
    assert_eq!(
        entries[..6],
        [
            "agent 1 [one result: /evil] started",
            "agent 1 [one result: /evil] done, 0 tokens",
            "phase: Next",
            "    workflow pose completed",
            "log: found",
            forged,
        ],
        "{}",
        done.stderr
    );
    assert!(
        entries[6].starts_with("workflow pose failed in "),
        "{entries:?}"
    );
    assert_eq!(entries[7..9], ["error: Error: found", forged]);
    for line in &entries[9..] {
        assert!(
            line.starts_with("    ") || line.starts_with("continue with: "),
            "{entries:?}"
        );
    }
    assert!(
        !done.stderr.contains(['\u{1b}', '\u{7}', '\r']),
        "{:?}",
        done.stderr
    );
    Ok(())
}

/// R4.6: the branch of an agent that committed its changes itself is named like any other,
/// although no commit on it is the host's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_summary_names_the_branch_of_an_agent_that_commits() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|body: &str| {
        let cmd = "echo changed > a.txt && git commit --quiet --no-gpg-sign -a -m own";
        runs_then_answers(cmd, body, Duration::ZERO)
    })
    .await?;
    isolate(&exec);
    exec.file(
        "script.js",
        r#"export const meta = { name: 'commit', description: 'd', phases: [{ title: 'Work' }] };
return await agent('TASK-EDIT', { label: 'edit', isolation: 'worktree' });
"#,
    );
    let done = exec
        .run(&["-s", "danger-full-access", "workflow", "script.js"])
        .await?;
    assert_eq!(done.code, Some(0), "{}", done.stderr);
    check_changes(&exec, &done.stderr);
    Ok(())
}

/// Reads the stderr of `child` up to a line with `text`; the reader is returned, so that the
/// pipe stays open.
fn read_stderr_until(child: &mut Child, text: &str) -> BufReader<std::process::ChildStderr> {
    let mut stderr = BufReader::new(child.stderr.take().expect("stderr"));
    let mut seen = String::new();
    loop {
        let mut line = String::new();
        let read = stderr.read_line(&mut line).expect("read stderr");
        assert!(read > 0, "no {text:?} in {seen}");
        if line.contains(text) {
            return stderr;
        }
        seen.push_str(&line);
    }
}

/// R4.5, R4.6: a closed stderr ends the progress, not the run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closed_stderr_does_not_stop_the_run() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|_: &str| {
        (
            message("resp-agent", "the answer"),
            Duration::from_millis(500),
        )
    })
    .await?;
    exec.file("script.js", ONE_AGENT);
    let mut child = exec.command(&["workflow", "script.js"]).spawn()?;
    drop(read_stderr_until(&mut child, "workflow one: run wf-"));
    let done = finish(child, Instant::now()).await?;
    assert_eq!(
        (done.code, done.stdout.as_str()),
        (Some(0), "\"the answer\"\n")
    );
    Ok(())
}

/// R4.7, R4.8: SIGTERM cancels the run, and the summary still comes; the second SIGTERM of
/// `timeout` a moment later changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signal_cancels_the_run() -> anyhow::Result<()> {
    for repeat in [None, Some(Duration::from_millis(1))] {
        let exec = WorkflowExec::new(|_: &str| (message("resp-agent", "late"), LONG)).await?;
        exec.file("script.js", ONE_AGENT);
        let output = exec.file("out.json", "old");
        let child = exec
            .command(&["-o", "out.json", "workflow", "script.js"])
            .spawn()?;
        exec.wait_for_request("ONE").await;
        let signalled = Instant::now();
        send_signal(child.id(), libc::SIGTERM);
        if let Some(pause) = repeat {
            tokio::time::sleep(pause).await;
            send_signal(child.id(), libc::SIGTERM);
        }
        let done = finish(child, signalled).await?;
        assert_eq!(
            (done.code, done.stdout.as_str()),
            (Some(130), ""),
            "{}",
            done.stderr
        );
        assert!(done.elapsed < Duration::from_secs(30), "{:?}", done.elapsed);
        assert_eq!(std::fs::read_to_string(output)?, "");
        let run = exec.only_run();
        assert_eq!(final_status(&run), "cancelled");
        for expected in [
            "agent 1 [one] null: cancelled".to_string(),
            "workflow one cancelled in ".to_string(),
            format!("workflow --resume {}", run_id(&run)),
        ] {
            assert!(
                done.stderr.contains(&expected),
                "{expected}: {}",
                done.stderr
            );
        }
    }
    Ok(())
}

/// R4.8: a second signal ends the command at once, even while its shutdown waits for something.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_signal_ends_the_command_at_once() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|_: &str| (message("resp-agent", "late"), LONG)).await?;
    exec.file("script.js", ONE_AGENT);
    std::fs::write(
        exec.test.home_path().join("hooks.json"),
        json!({ "hooks": { "SessionEnd": [{ "hooks": [{ "type": "command", "command": "touch ended; sleep 30" }] }] } })
            .to_string(),
    )?;
    let child = exec
        .command(&["--dangerously-bypass-hook-trust", "workflow", "script.js"])
        .spawn()?;
    exec.wait_for_request("ONE").await;
    send_signal(child.id(), libc::SIGTERM);
    let hook_started = exec.test.cwd_path().join("ended");
    wait_until("the hook at the end of the session", || {
        hook_started.exists()
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let second = Instant::now();
    send_signal(child.id(), libc::SIGTERM);
    let done = finish(child, second).await?;
    assert_eq!(done.code, Some(130), "{}", done.stderr);
    assert!(done.elapsed < Duration::from_secs(2), "{:?}", done.elapsed);
    Ok(())
}

/// R4.8: a signal while the start waits for an MCP server ends the command without a run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signal_during_the_start_leaves_no_run() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(echo_answers).await?;
    let mcp = responses::start_mock_server().await;
    let asked = Arc::new(Mutex::new(0));
    let count = Arc::clone(&asked);
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(move |_: &Request| {
            *count.lock().expect("count") += 1;
            ResponseTemplate::new(500).set_delay(Duration::from_secs(10))
        })
        .mount(&mcp)
        .await;
    exec.config(&format!(
        "[mcp_servers.slow]\nurl = \"{}/mcp\"\n",
        mcp.uri()
    ));
    exec.file("script.js", ONE_AGENT);
    let mut child = exec.command(&["workflow", "script.js"]).spawn()?;
    // The summary of the configuration ends with the operation; the handler follows it.
    let stderr = read_stderr_until(&mut child, "workflow script.js");
    wait_until("the MCP server", || *asked.lock().expect("count") > 0).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let signalled = Instant::now();
    send_signal(child.id(), libc::SIGTERM);
    let done = finish(child, signalled).await?;
    drop(stderr);
    assert_eq!((done.code, done.stdout.as_str()), (Some(130), ""));
    assert!(done.elapsed < Duration::from_secs(30), "{:?}", done.elapsed);
    assert_eq!(exec.requests(), Vec::<String>::new());
    assert_eq!(run_dirs(exec.test.home_path()), Vec::<PathBuf>::new());
    Ok(())
}

/// R4.6, R4.8: what an isolated agent changed before a signal is on the branch that the summary
/// names, although the agent gave no answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signal_keeps_the_changes_of_an_isolated_agent() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(|body: &str| edits_then_answers(body, LONG)).await?;
    isolate(&exec);
    exec.file(
        "script.js",
        r#"export const meta = { name: 'edit', description: 'd', phases: [{ title: 'Work' }] };
return await agent('TASK-EDIT', { label: 'edit', isolation: 'worktree' });
"#,
    );
    let child = exec
        .command(&["-s", "danger-full-access", "workflow", "script.js"])
        .spawn()?;
    // The second request carries the output of the edit.
    wait_until("the edit", || exec.requests().len() == 2).await;
    let signalled = Instant::now();
    send_signal(child.id(), libc::SIGTERM);
    let done = finish(child, signalled).await?;
    assert_eq!(done.code, Some(130), "{}", done.stderr);
    assert!(done.elapsed < Duration::from_secs(30), "{:?}", done.elapsed);
    assert!(
        done.stderr.contains("agent 1 [edit] null: cancelled"),
        "{}",
        done.stderr
    );
    check_changes(&exec, &done.stderr);
    Ok(())
}

/// R4.8: a signal while the checkout of an isolated agent is made leaves neither the checkout
/// nor its registration: nothing would ever clean up one without its owner record.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signal_during_the_checkout_of_an_agent_leaves_no_worktree() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let exec = WorkflowExec::new(echo_answers).await?;
    isolate(&exec);
    exec.file(
        "script.js",
        r#"export const meta = { name: 'checkout', description: 'd', phases: [{ title: 'Work' }] };
return await agent('TASK-ONE', { isolation: 'worktree' });
"#,
    );
    // A checkout that takes longer than the embedded app-server gives its threads to shut down.
    let bin = exec.test.home_path().join("bin");
    std::fs::create_dir(&bin)?;
    let started = bin.join("started");
    let path = std::env::var_os("PATH").expect("PATH");
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
        .expect("git");
    let wrapper = bin.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" reset --hard \"*) : > '{}'; sleep 6;; esac\nexec '{}' \"$@\"\n",
            started.display(),
            real.display()
        ),
    )?;
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755))?;
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(&path)))?;
    let child = exec
        .command(&["workflow", "script.js"])
        .env("PATH", path)
        .spawn()?;
    wait_until("the checkout", || started.is_file()).await;
    let signalled = Instant::now();
    send_signal(child.id(), libc::SIGTERM);
    let done = finish(child, signalled).await?;
    assert_eq!(done.code, Some(130), "{}", done.stderr);
    assert!(done.elapsed < Duration::from_secs(30), "{:?}", done.elapsed);
    let worktrees = git(exec.test.cwd_path(), &["worktree", "list", "--porcelain"]);
    assert_eq!(worktrees.matches("worktree ").count(), 1, "{worktrees}");
    let left = walk(&exec.test.home_path().join("worktrees"));
    assert_eq!(left, Vec::<PathBuf>::new());
    assert_eq!(exec.requests(), Vec::<String>::new());
    Ok(())
}

/// Every file below `folder`.
fn walk(folder: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .flat_map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => walk(&entry.path()),
            _ => vec![entry.path()],
        })
        .collect()
}

/// R4.9: a killed run continues by its id: its answer is reused and its journal is left alone.
/// While its process lives, a second one is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_run_is_resumed_by_its_id() -> anyhow::Result<()> {
    let blocked = Arc::new(Mutex::new(true));
    let held = Arc::clone(&blocked);
    let exec = WorkflowExec::new(move |body: &str| {
        if body.contains("TASK-TWO") {
            let delay = if *held.lock().expect("held") {
                LONG
            } else {
                Duration::ZERO
            };
            (message("resp-two", "second"), delay)
        } else {
            (message("resp-one", "first"), Duration::ZERO)
        }
    })
    .await?;
    exec.file(
        "script.js",
        r#"export const meta = { name: 'pair', description: 'd', phases: [{ title: 'Ask' }] };
const one = await agent('TASK-ONE');
const two = await agent(`TASK-TWO after ${one}`);
return [one, two, args];
"#,
    );
    let child = exec
        .command(&["workflow", "script.js", "--args", "\"kept\""])
        .spawn()?;
    exec.wait_for_request("TWO").await;
    let source = exec.only_run();
    let id = run_id(&source);

    let refused = exec.run(&["workflow", "--resume", &id]).await?;
    assert_eq!(
        (refused.code, refused.stdout.as_str()),
        (Some(1), ""),
        "{}",
        refused.stderr
    );
    let thread = source
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .expect("thread id");
    assert!(
        refused.stderr.contains(&id) && refused.stderr.contains(thread),
        "{}",
        refused.stderr
    );
    assert_eq!(exec.requests(), vec!["ONE", "TWO"]);

    send_signal(child.id(), libc::SIGKILL);
    finish(child, Instant::now()).await?;
    let journal = std::fs::read(source.join("journal.jsonl"))?;
    *blocked.lock().expect("held") = false;
    let resumed = exec.run(&["workflow", "--resume", &id]).await?;
    assert_eq!(resumed.code, Some(0), "{}", resumed.stderr);
    assert_eq!(resumed.stdout, "[\"first\",\"second\",\"kept\"]\n");
    assert!(
        resumed
            .stderr
            .contains(": 2 answers (1 reused), 0 null, 0 tokens"),
        "{}",
        resumed.stderr
    );
    assert_eq!(exec.requests(), vec!["ONE", "TWO", "TWO"]);
    assert_eq!(std::fs::read(source.join("journal.jsonl"))?, journal);
    Ok(())
}

/// UC4.1: the agents of the run get the access program that a turn of the command would send,
/// and a choice the model cannot serve stops the command before any agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exec_workflow_agents_get_the_chosen_access_program() -> anyhow::Result<()> {
    let exec = WorkflowExec::new(echo_answers).await?;
    exec.file("script.js", ONE_AGENT);
    let model = |slug: &str, programs: &[&str]| {
        json!({
            "slug": slug, "display_name": slug, "base_instructions": "Test instructions",
            "supported_reasoning_levels": [], "shell_type": "disabled", "visibility": "list",
            "supported_in_api": true, "priority": 0, "support_verbosity": false,
            "truncation_policy": {"mode": "tokens", "limit": 10000},
            "experimental_supported_tools": [],
            "available_access_programs": {"cyber": programs}
        })
    };
    let catalog = exec.test.home_path().join("catalog.json");
    std::fs::write(
        &catalog,
        serde_json::to_vec(&json!({"models": [
            model("gpt-both", &["standard", "daybreak_blue"]),
            model("gpt-standard", &["standard"]),
        ]}))?,
    )?;
    let config = exec.test.home_path().join("config.toml");
    let text = std::fs::read_to_string(&config)?
        .replace("env_key = \"CODEX_API_KEY\"", "requires_openai_auth = true");
    std::fs::write(
        &config,
        format!(
            "daybreak = true\nmodel_catalog_json = '{}'\n{text}\n[model_providers.mock.capabilities]\ncyber_access_programs = true\n",
            catalog.display()
        ),
    )?;

    for (args, program) in [
        (vec!["-m", "gpt-both"], "daybreak_blue"),
        (vec!["-m", "gpt-both", "-c", "daybreak=false"], "standard"),
    ] {
        let args = [args.as_slice(), &["workflow", "script.js"]].concat();
        let done = exec.run(&args).await?;
        assert_eq!(done.code, Some(0), "{}", done.stderr);
        let body = exec.model.last_body.lock().expect("body").clone();
        let body: Value = serde_json::from_str(&body)?;
        assert_eq!(body["access_programs"], json!({"cyber": program}));
    }
    assert_eq!(exec.requests(), vec!["ONE", "ONE"]);

    let refused = exec
        .run(&["-m", "gpt-standard", "workflow", "script.js"])
        .await?;
    assert_eq!(
        (refused.code, refused.stdout.as_str()),
        (Some(1), ""),
        "{}",
        refused.stderr
    );
    assert!(
        refused
            .stderr
            .contains("Daybreak is unavailable for model gpt-standard"),
        "{}",
        refused.stderr
    );
    assert_eq!(exec.requests(), vec!["ONE", "ONE"]);
    Ok(())
}
