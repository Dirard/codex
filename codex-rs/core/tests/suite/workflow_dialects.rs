//! Fork: scripts written for Claude Code's Workflow tool run unchanged, and the fork's first
//! scripts keep their semantics (`specs/claude-workflows-on-codex-2026-12-21.md`, UC1).

use super::*;
use codex_workflow::LEGACY_DIALECT_NOTE;
use pretty_assertions::assert_eq;

/// The parent calls `workflow` with `arguments`, then acknowledges the tool result and the
/// completion notification.
fn parent_starts(responses: &ScriptedResponses, arguments: Value) {
    responses.parent_calls(
        "parent_start",
        "workflow",
        &arguments.to_string(),
        WORKFLOW_CALL_ID,
    );
    responses.parent_after_tool(WORKFLOW_CALL_ID);
    responses.rule(
        "parent_notified",
        usize::MAX,
        Duration::ZERO,
        |body| is_parent(body) && body.contains(NOTIFICATION_MARKER),
        message("resp-parent-notified", "The workflow finished."),
    );
}

/// The start result of the first `workflow` call, wherever the parent saw it.
fn start_result(responses: &ScriptedResponses) -> Value {
    let body = ["parent_after_tool", "parent_notified"]
        .into_iter()
        .flat_map(|rule| responses.served(rule))
        .next()
        .expect("the parent saw the tool result");
    serde_json::from_str(&call_output(&body, WORKFLOW_CALL_ID).expect("output"))
        .expect("start result")
}

/// Runs the script of `arguments` to its end and returns the run and its result.
async fn run_to_end(test: &TestCodex) -> Result<(RunSnapshot, Value)> {
    test.submit_turn("run it").await?;
    let run = finished_run(&test.codex).await;
    assert_eq!(run.status, RunStatus::Completed, "{run:?}");
    let result = run_result(&test.codex, &run.run_id);
    Ok((run, result))
}

/// R1.5, R1.6, R1.8, R1.3: phase objects select the globals of Claude Code: stages get
/// `(prev, item, index)` and pass `null` on, an exception ends its item, `args` is mutable or
/// undefined, `budget` is synchronous.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_globals_follow_their_contracts() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let script = r#"export const meta = { name: 'claude', description: 'Claude globals', phases: [{ title: 'Work', detail: 'stages', model: 'opus' }] };
phase('Work');
const show = (value) => value === undefined ? 'undefined' : value;
const seen = [];
const piped = await pipeline(['a', 'b', 'c', 'd'],
  async (prev, item, index) => {
    seen.push([prev, item, index]);
    if (item === 'c') { throw new Error('stage failed'); }
    return { a: null, b: undefined, d: 'D' }[item];
  },
  async (prev, item, index) => { seen.push([show(prev), item, index]); return item === 'b' ? undefined : `${prev} ${item} ${index}`; });
if (args) { args.list.push(2); }
return {
  piped, seen, args: show(args), legacy: [typeof budget.limit, typeof budget.used],
  total: budget.total, spent: budget.spent(), unlimited: budget.remaining() === Infinity,
};
"#;
    for (arguments, args, total) in [
        (json!({ "script": script }), json!("undefined"), Value::Null),
        (
            json!({ "script": script, "args": null, "budget_tokens": 9 }),
            json!("undefined"),
            json!(9),
        ),
        (
            json!({ "script": script, "args": { "list": [1] } }),
            json!({ "list": [1, 2] }),
            Value::Null,
        ),
    ] {
        let server = start_mock_server().await;
        let responses = ScriptedResponses::mount(&server).await;
        parent_starts(&responses, arguments);
        let test = build(&server, |_| {}).await?;
        let (run, result) = run_to_end(&test).await?;
        assert_eq!(
            result,
            json!({
                "piped": ["null a 0", null, null, "D d 3"],
                "seen": [
                    ["a", "a", 0], ["b", "b", 1], ["c", "c", 2], ["d", "d", 3],
                    [null, "a", 0], ["undefined", "b", 1], ["D", "d", 3],
                ],
                "args": args,
                "legacy": ["undefined", "undefined"],
                "total": total,
                "spent": 0,
                "unlimited": total.is_null(),
            })
        );
        assert_eq!(
            run.phases
                .iter()
                .map(|phase| phase.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Work"]
        );
        assert_eq!(run.logs_tail.len(), 1, "{:?}", run.logs_tail);
        assert!(
            run.logs_tail[0].starts_with("pipeline item 2 stage 0 failed: Error: stage failed")
        );
        assert_eq!(start_result(&responses).get("dialect"), None);
    }
    Ok(())
}

/// R1.6, R1.7: a call past the budget or the agent limit throws `WorkflowBudgetError`, which
/// `parallel` turns into null; the reasons are recorded as before. `spent()` is up to date
/// with the last answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_calls_past_the_budget_throw() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let script = r#"export const meta = { name: 'spent', description: 'Runs out', phases: [{ title: 'Work' }] };
const first = await agent('TASK-EXPENSIVE');
const spent = budget.spent();
let error = null;
try { await agent('TASK-SKIPPED'); } catch (caught) { error = [caught instanceof WorkflowBudgetError, caught.name, caught.message]; }
const rest = await parallel([() => agent('TASK-SKIPPED-TOO'), () => 7]);
return { first, spent, error, rest, remaining: budget.remaining() };
"#;
    for (budget_tokens, max_agents, reason, cause, remaining) in [
        (
            Some(500),
            10,
            "budget_exhausted",
            "the run spent 700 of its 500 budget tokens",
            json!(0),
        ),
        (
            None,
            1,
            "agent_limit",
            "the run already started 1 agents",
            Value::Null,
        ),
    ] {
        let server = start_mock_server().await;
        let responses = ScriptedResponses::mount(&server).await;
        parent_starts(
            &responses,
            json!({ "script": script, "budget_tokens": budget_tokens }),
        );
        responses.agent("TASK-EXPENSIVE", "answer", (900, 300, 100));
        let test = build(&server, move |config| {
            config.workflows.max_agents_per_run = max_agents;
        })
        .await?;
        let (run, result) = run_to_end(&test).await?;
        assert_eq!(
            result,
            json!({
                "first": "answer",
                "spent": 700,
                "error": [true, "WorkflowBudgetError", format!("agent() did not start: {cause}")],
                "rest": [null, 7],
                "remaining": remaining,
            })
        );
        assert_eq!(run.null_reasons.get(reason), Some(&2), "{run:?}");
        assert!(
            run.logs_tail
                .iter()
                .any(|line| line.starts_with("parallel item 0 failed: WorkflowBudgetError:")),
            "{:?}",
            run.logs_tail
        );
        assert!(responses.served("unmatched").is_empty());
    }
    Ok(())
}

/// R1.1, R1.2, R1.11: string phases keep the semantics of the fork's first scripts, and the
/// run says so in its log and in the tool answer; a stage with three parameters, which such a
/// script would call with an index in place of the item, throws.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn legacy_scripts_keep_their_semantics() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    let script = r#"export const meta = { name: 'legacy v1', description: 'Groups', phases: ['Survey'] };
const names = await pipeline(['a', 'b'], async (group, i) => `${group}-${i}.json`);
const failed = await workflow('fails');
let wide = null;
try { await pipeline([1], async (prev, item, i) => item); } catch (error) { wide = `${error.name}: ${error.message}`; }
return { names, failed, wide, args, frozen: Object.isFrozen(args), limit: budget.limit, used: await budget.used() };
"#;
    parent_starts(
        &responses,
        json!({ "script": script, "args": { "n": 1 }, "budget_tokens": 9 }),
    );
    let test = build(&server, |_| {}).await?;
    save_workflows(test.codex_home_path())?;
    let (run, result) = run_to_end(&test).await?;
    assert_eq!(
        result,
        json!({
            "names": ["a-0.json", "b-1.json"],
            "failed": null,
            "wide": "TypeError: pipeline(): stage 0 has 3 parameters, but stages of a script with string meta.phases get (value, index); write phases: [{ title }] in meta to get (value, item, index)",
            "args": { "n": 1 },
            "frozen": true,
            "limit": 9,
            "used": 0,
        })
    );
    // R1.4: the replaced name is in the log too.
    assert_eq!(
        run.logs_tail[..2],
        [
            LEGACY_DIALECT_NOTE.to_string(),
            "meta.name \"legacy v1\" runs as legacy-v1".to_string(),
        ]
    );
    let start = start_result(&responses);
    assert_eq!(start["dialect"], json!(LEGACY_DIALECT_NOTE));
    assert_eq!(start["name"], json!("legacy-v1"));
    // The journal starts with the same lines.
    let journal = journal_records(&test, &run.run_id);
    assert_eq!(journal[0]["kind"], json!("run_started"));
    assert_eq!(journal[1]["message"], json!(LEGACY_DIALECT_NOTE));
    Ok(())
}

// The test needs symbolic links and permission globs of Unix paths.
#[cfg(unix)]
mod nesting {
    use super::*;
    use codex_protocol::models::PermissionProfile;
    use codex_protocol::permissions::FileSystemAccessMode;
    use codex_protocol::permissions::FileSystemPath;
    use codex_protocol::permissions::FileSystemSandboxEntry;
    use codex_protocol::permissions::FileSystemSandboxPolicy;
    use codex_protocol::permissions::NetworkSandboxPolicy;
    use pretty_assertions::assert_eq;

    const CLAUDE_INNER: &str = r#"export const meta = { name: 'claude.inner', description: 'Claude dialect', phases: [{ title: 'Inner' }] };
return { stage: await pipeline(['x'], async (prev, item, index) => [item, index]), total: budget.total, args: typeof args };
"#;

    const LEGACY_INNER: &str = r#"export const meta = { name: 'legacy-inner', description: 'Legacy dialect', phases: ['Inner'] };
return { stage: await pipeline(['x'], async (value, index) => [value, index]), limit: budget.limit, frozen: Object.isFrozen(args), args };
"#;

    /// The calls of an outer script, whose dialect is chosen by its `phases`.
    const NESTING_BODY: &str = r#"const caught = async (target) => {
  try { return await workflow(target); } catch (error) { return `${error.name}: ${error.message}`; }
};
return {
  legacy: await workflow('legacy-inner', { n: 1 }),
  claude: await workflow({ scriptPath: 'scripts/claude-inner.js' }),
  stage: await pipeline(['x'], async (a, b) => b),
  fails: await caught('fails'),
  absent: await caught({ scriptPath: 'scripts/absent.js' }),
  folder: await caught({ scriptPath: 'scripts' }),
  invalid: await caught({ scriptPath: 'scripts/notes.txt' }),
  denied: await caught({ scriptPath: 'secret/inner.js' }),
  link: await caught({ scriptPath: 'scripts/link.js' }),
  other: await caught({ name: 'fails' }),
};
"#;

    /// R1.1, R1.9: a nested script has its own dialect whatever its caller has; a script file is
    /// read from the working directory within the permissions of the thread, also behind a
    /// symbolic link. Only a Claude caller gets the exception of a nested script.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn nested_scripts_keep_their_own_dialect() -> Result<()> {
        skip_if_no_network!(Ok(()));
        for (phases, stage, fails) in [
            ("['Outer']", json!([0]), Value::Null),
            (
                "[{ title: 'Outer' }]",
                json!(["x"]),
                json!("Error: nested failure"),
            ),
        ] {
            let server = start_mock_server().await;
            let responses = ScriptedResponses::mount(&server).await;
            let script = format!(
                "export const meta = {{ name: 'outer', description: 'Nests', phases: {phases} }};\n{NESTING_BODY}"
            );
            parent_starts(&responses, json!({ "script": script }));
            let test = build(&server, |_| {}).await?;
            save_workflows(test.codex_home_path())?;
            std::fs::write(
                test.codex_home_path().join("workflows/legacy-inner.js"),
                LEGACY_INNER,
            )?;
            let scripts = test.workspace_path("scripts");
            let secret = test.workspace_path("secret");
            std::fs::create_dir_all(&scripts)?;
            std::fs::create_dir_all(&secret)?;
            std::fs::write(scripts.join("claude-inner.js"), CLAUDE_INNER)?;
            std::fs::write(scripts.join("notes.txt"), "TOP SECRET NOTES")?;
            std::fs::write(secret.join("inner.js"), CLAUDE_INNER)?;
            std::os::unix::fs::symlink(secret.join("inner.js"), scripts.join("link.js"))?;
            // Everything is readable except `secret`.
            let mut policy = FileSystemSandboxPolicy::default();
            policy.entries.push(FileSystemSandboxEntry {
                path: FileSystemPath::GlobPattern {
                    pattern: format!("{}/secret/**", test.config.cwd.as_path().display()),
                },
                access: FileSystemAccessMode::Deny,
                missing_path_behavior: None,
            });

            test.submit_turn_with_permission_profile(
                "run it",
                PermissionProfile::from_runtime_permissions(
                    &policy,
                    NetworkSandboxPolicy::Restricted,
                ),
            )
            .await?;
            let run = finished_run(&test.codex).await;
            assert_eq!(run.status, RunStatus::Completed, "{run:?}");
            let result = run_result(&test.codex, &run.run_id);
            assert_eq!(
                result["legacy"],
                json!({ "stage": [["x", 0]], "limit": null, "frozen": true, "args": { "n": 1 } })
            );
            assert_eq!(
                result["claude"],
                json!({ "stage": [["x", 0]], "total": null, "args": "undefined" })
            );
            assert_eq!((&result["stage"], &result["fails"]), (&stage, &fails));
            let cwd = test.config.cwd.as_path();
            for (key, target, expected) in [
                ("absent", "scripts/absent.js", "cannot be read"),
                ("folder", "scripts", "is not a regular file"),
                ("invalid", "scripts/notes.txt", "missing meta export"),
                ("denied", "secret/inner.js", "do not allow reading"),
                ("link", "scripts/link.js", "do not allow reading"),
            ] {
                let error = result[key].as_str().expect(key);
                assert!(
                    error.starts_with(&format!(
                        "Error: workflow({{\"scriptPath\":\"{target}\"}}): "
                    )),
                    "{error}"
                );
                assert!(error.contains(expected), "{error}");
                assert!(
                    error.contains(&cwd.join(target).display().to_string()),
                    "{error}"
                );
                assert!(!error.contains("SECRET"), "{error}");
            }
            assert!(
                result["other"]
                    .as_str()
                    .is_some_and(|error| error.starts_with("TypeError: ")),
                "{result}"
            );

            let logs = journal_records(&test, &run.run_id)
                .into_iter()
                .filter(|record| record["kind"] == "log")
                .map(|record| record["message"].as_str().expect("message").to_string())
                .collect::<Vec<_>>();
            let has = |line: String| assert!(logs.contains(&line), "{line} in {logs:?}");
            has(format!(
                "workflow legacy-inner started ({}); legacy dialect",
                test.codex_home_path()
                    .join("workflows/legacy-inner.js")
                    .display()
            ));
            has(format!(
                "workflow claude-inner started ({})",
                cwd.join("scripts/claude-inner.js").display()
            ));
            has("meta.name \"claude.inner\" runs as claude-inner".to_string());
        }
        Ok(())
    }
}

/// R1.10: the tool runs a script file by `script_path` or `scriptPath`, relative to the
/// working directory, and names it in its answer, in the log and in the approval question; a
/// call with another source beside it, or for a file it cannot read, creates no run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workflow_tool_runs_a_script_file() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let script = "export const meta = { name: 'from-file', description: 'd' };\nreturn args;\n";
    for key in ["script_path", "scriptPath"] {
        let server = start_mock_server().await;
        let responses = ScriptedResponses::mount(&server).await;
        parent_starts(&responses, json!({ key: "flows/run.js", "args": 5 }));
        let test = build(&server, |_| {}).await?;
        let path = test.config.cwd.as_path().join("flows/run.js");
        std::fs::create_dir_all(path.parent().expect("folder"))?;
        std::fs::write(&path, script)?;
        let (run, result) = run_to_end(&test).await?;
        assert_eq!((run.name.as_str(), result), ("from-file", json!(5)));
        assert_eq!(
            start_result(&responses)["source"],
            json!(path.display().to_string())
        );
        assert_eq!(
            run.logs_tail,
            vec![format!("workflow from-file started ({})", path.display())]
        );
    }

    for (arguments, expected) in [
        (
            json!({ "script_path": "run.js", "script": script }),
            "pass only one of `script`, `script_path` and `name`",
        ),
        (
            json!({ "script_path": "run.js", "name": "verify" }),
            "pass only one of `script`, `script_path` and `name`",
        ),
        (json!({ "script_path": "absent.js" }), "cannot be read"),
        (json!({ "script_path": "." }), "is not a regular file"),
        (
            json!({ "resumeFromRunId": "wf-00000000" }),
            "unknown workflow run `wf-00000000`",
        ),
    ] {
        let server = start_mock_server().await;
        let responses = ScriptedResponses::mount(&server).await;
        parent_starts(&responses, arguments);
        let test = build(&server, |_| {}).await?;
        test.submit_turn("run it").await?;
        let output = call_output(&responses.served("parent_after_tool")[0], WORKFLOW_CALL_ID)
            .expect("output");
        assert!(output.contains(expected), "{output}");
        assert!(output.ends_with("No run was created."), "{output}");
        assert!(test.codex.workflow_runs().is_empty());
    }

    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    parent_starts(&responses, json!({ "script_path": "run.js" }));
    let test = build(&server, |config| {
        config.workflows.require_approval = codex_core::config::WorkflowApproval::Always;
    })
    .await?;
    let path = test.config.cwd.as_path().join("run.js");
    std::fs::write(&path, script)?;
    test.codex.start_or_steer_turn(user_turn("run it")).await?;
    let request = core_test_support::wait_for_event_match(&test.codex, |event| match event {
        EventMsg::RequestUserInput(request) => Some(request.clone()),
        _ => None,
    })
    .await;
    assert!(
        request.questions[0].question.starts_with(&format!(
            "Run workflow \"from-file\" from {} in the background?",
            path.display()
        )),
        "{}",
        request.questions[0].question
    );
    Ok(())
}
