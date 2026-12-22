//! Fork: scripts written for Claude Code's Workflow tool run unchanged, and the fork's first
//! scripts keep their semantics (`specs/claude-workflows-on-codex-2026-12-21.md`, UC1–UC3).

use super::*;
use codex_workflow::LEGACY_DIALECT_NOTE;
use pretty_assertions::assert_eq;

/// The sentence that lifts the answer limit of an explorer (R2.3).
const UNCAPPED_MARKER: &str =
    "The result limit of the explorer profile does not apply to this task";

/// The parent calls `workflow` with `arguments`, then acknowledges the tool result and the
/// completion notification.
pub(super) fn parent_starts(responses: &ScriptedResponses, arguments: Value) {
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

/// R2.5–R2.7: a plain schema reaches the provider in its strict form, and the script gets the
/// answer in the author's terms; a schema without a strict form goes in the task of its call
/// only, and the log names each keyword nobody checks once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_schemas_reach_the_provider_as_strict() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    let script = r#"export const meta = { name: 'schemas', description: 'Claude schemas', phases: [{ title: 'Ask' }] };
const text = { type: 'string' };
const counts = await agent('TASK-COUNTS', { schema: { type: 'object', additionalProperties: { type: 'integer' } } });
const reference = { type: 'object', properties: { a: { $ref: '#/$defs/x' } }, $defs: { x: text } };
const first = await agent('TASK-REF-1', { schema: reference });
const second = await agent('TASK-REF-2', { schema: reference });
const found = await agent('TASK-FOUND', { schema: {
  type: 'object', required: ['items'],
  properties: {
    items: { type: 'array', uniqueItems: true, items: { type: 'object', required: ['file'], properties: { file: text, note: text } } },
    summary: { type: 'string', default: '' },
  },
} });
return { counts, first, second, found };
"#;
    parent_starts(&responses, json!({ "script": script }));
    responses.agent("TASK-COUNTS", "{\"x\": \"many\"}", (0, 0, 0));
    responses.correction("TASK-COUNTS", "{\"x\": 2}");
    responses.agent("TASK-REF-1", "{\"a\": \"one\"}", (0, 0, 0));
    responses.agent("TASK-REF-2", "{\"a\": \"two\"}", (0, 0, 0));
    responses.agent(
        "TASK-FOUND",
        "{\"items\": [{\"file\": \"a.py\", \"note\": null}, {\"file\": \"a.py\", \"note\": null}], \"summary\": null}",
        (0, 0, 0),
    );
    responses.correction(
        "TASK-FOUND",
        "{\"items\": [{\"file\": \"a.py\", \"note\": null}, {\"file\": \"b.py\", \"note\": \"n\"}], \"summary\": null}",
    );
    let test = build(&server, |_| {}).await?;
    let (run, result) = run_to_end(&test).await?;
    assert_eq!(
        result,
        json!({
            "counts": { "x": 2 },
            "first": { "a": "one" },
            "second": { "a": "two" },
            "found": { "items": [{ "file": "a.py" }, { "file": "b.py", "note": "n" }] },
        })
    );
    for rule in [
        "TASK-COUNTS",
        "TASK-COUNTS-correction",
        "TASK-REF-1",
        "TASK-REF-2",
    ] {
        let body = &responses.served(rule)[0];
        assert!(!body.contains("\"json_schema\""), "{rule}: {body}");
        assert!(body.contains("JSON schema:"), "{rule}: {body}");
    }
    // The strict form asks for every property, and the corrective turn keeps it.
    let nullable = json!({ "anyOf": [{ "type": "string" }, { "type": "null" }] });
    for rule in ["TASK-FOUND", "TASK-FOUND-correction"] {
        let body: Value = serde_json::from_str(&responses.served(rule)[0])?;
        let mut schema = body["text"]["format"]["schema"].clone();
        // The order of `required` follows the map order of the build.
        for required in ["/required", "/properties/items/items/required"] {
            let names = schema.pointer_mut(required).expect(required);
            names
                .as_array_mut()
                .expect("names")
                .sort_by_key(Value::to_string);
        }
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["items", "summary"],
                "properties": {
                    "items": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["file", "note"],
                            "properties": { "file": { "type": "string" }, "note": nullable },
                        },
                    },
                    "summary": nullable,
                },
            }),
            "{rule}"
        );
    }
    assert!(
        responses.served("TASK-FOUND-correction")[0].contains("$.items[1]: duplicate item"),
        "the answer is checked by the author's schema"
    );
    for keyword in ["$defs", "$ref"] {
        assert_eq!(
            run.logs_tail
                .iter()
                .filter(
                    |line| line.starts_with(&format!("schema keyword `{keyword}` is not checked"))
                )
                .count(),
            1,
            "{:?}",
            run.logs_tail
        );
    }
    // R2.8: the journal keeps what the script got.
    let journaled = journal_records(&test, &run.run_id)
        .into_iter()
        .rfind(|record| record["kind"] == "agent_finished")
        .expect("the last answer");
    assert_eq!(journaled["value"], result["found"]);
    Ok(())
}

/// R2.1–R2.4: Claude names of agents, models and efforts start Codex agents instead of failing
/// every call; the log says once what each name became. An explorer's answer reaches a Claude
/// script whole, and the agent knows it; a legacy script gets it cut, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_agent_options_run_codex_agents() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let long_answer = "finding ".repeat(400);
    for (phases, whole, model, effort, effort_line) in [
        (
            "[{ title: 'Look' }]",
            true,
            "gpt-5.5",
            json!("xhigh"),
            "model gpt-5.5 does not support effort `max`; `xhigh` is used instead",
        ),
        // A model outside the catalog advertises no effort.
        (
            "['Look']",
            false,
            "gpt-5.4",
            Value::Null,
            "model gpt-5.4 does not support any effort; `max` is left out",
        ),
    ] {
        let server = start_mock_server().await;
        let responses = ScriptedResponses::mount(&server).await;
        let script = format!(
            r#"export const meta = {{ name: 'options', description: 'Claude options', phases: {phases} }};
const general = await agent('TASK-GENERAL', {{ agentType: 'general-purpose', model: 'opus', effort: 'max' }});
const again = await agent('TASK-AGAIN', {{ model: 'opus', effort: 'max' }});
const found = await agent('TASK-EXPLORE', {{ agentType: 'Explore', model: 'claude-haiku-4-5[1m]' }});
return {{ general, again, found }};
"#
        );
        parent_starts(&responses, json!({ "script": script }));
        responses.agent("TASK-GENERAL", "done", (0, 0, 0));
        responses.agent("TASK-AGAIN", "done again", (0, 0, 0));
        responses.agent("TASK-EXPLORE", &long_answer, (0, 0, 0));
        let test = test_codex()
            .with_model(model)
            .with_config(|config| {
                for feature in [
                    Feature::Collab,
                    Feature::MultiAgentV2,
                    Feature::Workflows,
                    Feature::ExplorerProfile,
                ] {
                    config.features.enable(feature).expect("feature");
                }
                config.workflows.require_approval = codex_core::config::WorkflowApproval::Never;
                config.explorer_profile.max_result_tokens = 50;
            })
            .build(&server)
            .await?;
        let (run, result) = run_to_end(&test).await?;
        assert_eq!(result["general"], json!("done"), "{run:?}");
        assert_eq!(result["again"], json!("done again"));
        let found = result["found"].as_str().expect("text");
        assert_eq!(found == long_answer, whole, "{found}");
        assert_eq!(
            found.contains("[explorer_profile: this result was truncated"),
            !whole,
            "{found}"
        );
        let request = |marker: &str| responses.served(marker)[0].clone();
        assert_eq!(request("TASK-EXPLORE").contains(UNCAPPED_MARKER), whole);
        assert!(!request("TASK-GENERAL").contains(UNCAPPED_MARKER));
        assert!(!request("TASK-GENERAL").contains("# Explorer profile"));
        for marker in ["TASK-GENERAL", "TASK-AGAIN", "TASK-EXPLORE"] {
            let body: Value = serde_json::from_str(&request(marker))?;
            assert_eq!(body["model"], json!(model), "{marker}");
            if marker != "TASK-EXPLORE" {
                assert_eq!(body["reasoning"]["effort"], effort, "{marker}");
            }
        }
        for line in [
            format!("model `opus` is a Claude name; its agents run with {model}"),
            format!("model `claude-haiku-4-5[1m]` is a Claude name; its agents run with {model}"),
            effort_line.to_string(),
        ] {
            assert_eq!(
                run.logs_tail
                    .iter()
                    .filter(|logged| **logged == line)
                    .count(),
                1,
                "{line} in {:?}",
                run.logs_tail
            );
        }
        assert!(run.null_reasons.is_empty(), "{run:?}");
    }
    Ok(())
}

/// A script written for Claude Code's Workflow tool, without semicolons and with every name and
/// shape of that tool.
const CLAUDE_REVIEW_SCRIPT: &str = r#"export const meta = {
  name: 'review-files',
  description: 'Find a bug in each file, then verify it adversarially',
  whenToUse: 'demo',
  phases: [{ title: 'Find', detail: 'one per file' }, { title: 'Verify', detail: 'refute' }],
}
const FINDING = { type: 'object', properties: { bug: { type: 'boolean' }, note: { type: 'string' }, tags: { type: 'array', uniqueItems: true, items: { type: 'string' } } }, required: ['bug'] }
const VERDICT = { type: 'object', properties: { real: { type: 'boolean' } }, required: ['real'] }
phase('Find')
const r = await pipeline(args.files,
  f => agent(`Read ${f} in the current directory. Is its function buggy? Answer briefly.`, { label: `find:${f}`, phase: 'Find', schema: FINDING, model: 'haiku', effort: 'low', agentType: 'general-purpose' }),
  (found, f, i) => found && found.bug
    ? agent(`Read ${f}. Claim: ${found.note}. Is the claim real?`, { label: `verify:${f}`, phase: 'Verify', schema: VERDICT, effort: 'low' }).then(v => ({ file: f, index: i, ...found, real: v?.real ?? null }))
    : { file: f, index: i, bug: false })
log(`spent ${budget.spent()} of ${budget.total}`)
return r.filter(Boolean)
"#;

/// UC1, UC2: such a script runs unchanged: no call is refused, optional fields the agents left
/// out are absent, and the budget counts all three answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claude_script_runs_unchanged() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    parent_starts(
        &responses,
        json!({ "script": CLAUDE_REVIEW_SCRIPT, "args": { "files": ["a.py", "b.py"] } }),
    );
    responses.agent(
        "Read a.py in the current directory",
        "{\"bug\": true, \"note\": \"off by one\", \"tags\": null}",
        (100, 0, 10),
    );
    responses.agent(
        "Read b.py in the current directory",
        "{\"bug\": false, \"note\": null, \"tags\": [\"clean\"]}",
        (100, 0, 10),
    );
    responses.agent(
        "Read a.py. Claim: off by one. Is the claim real?",
        "{\"real\": true}",
        (100, 0, 10),
    );
    let test = build(&server, |_| {}).await?;
    let (run, result) = run_to_end(&test).await?;
    assert_eq!(
        result,
        json!([
            { "file": "a.py", "index": 0, "bug": true, "note": "off by one", "real": true },
            { "file": "b.py", "index": 1, "bug": false },
        ])
    );
    assert!(run.null_reasons.is_empty(), "{run:?}");
    assert_eq!(run.agents.total(), 3, "{run:?}");
    assert_eq!(
        run.phases
            .iter()
            .map(|phase| phase.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Find", "Verify"]
    );
    assert_eq!(
        run.logs_tail.last().map(String::as_str),
        Some("spent 330 of null")
    );
    Ok(())
}

/// Scripts cut long answers with `slice()`, which can leave half of a character that takes two
/// UTF-16 units. The host refuses such JSON, so it becomes U+FFFD in every text that leaves the
/// script: the cut must neither fail `agent()` nor keep the run waiting for a `log()`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn text_cut_inside_a_character_reaches_the_host() -> Result<()> {
    skip_if_no_network!(Ok(()));
    for phases in ["[{ title: 'Work' }]", "['Work']"] {
        let server = start_mock_server().await;
        let responses = ScriptedResponses::mount(&server).await;
        let script = format!(
            r#"export const meta = {{ name: 'cut', description: 'Cuts text', phases: {phases} }};
const cut = 'ok \u{{1f44d}} done'.slice(0, 4);
phase(cut);
log(cut);
const answer = await agent(`TASK-CUT ${{cut}}|`, {{ label: cut }});
const nested = await workflow('echo', {{ text: cut }});
return {{ answer, nested, [cut]: cut }};
"#
        );
        parent_starts(&responses, json!({ "script": script }));
        responses.agent("TASK-CUT ok \u{fffd}|", "done", (0, 0, 0));
        let test = build(&server, |_| {}).await?;
        let dir = test.codex_home_path().join("workflows");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("echo.js"),
            "export const meta = { name: 'echo', description: 'd' };\nreturn args.text;\n",
        )?;
        let (run, result) = run_to_end(&test).await?;
        assert_eq!(
            result,
            json!({ "answer": "done", "nested": "ok \u{fffd}", "ok \u{fffd}": "ok \u{fffd}" })
        );
        assert!(
            run.logs_tail.contains(&"ok \u{fffd}".to_string()),
            "{:?}",
            run.logs_tail
        );
        assert_eq!(
            run.phases.last().map(|phase| phase.title.as_str()),
            Some("ok \u{fffd}")
        );
    }
    Ok(())
}

/// A finished run of the test's thread whose journal holds `answers`: the prompt of a call
/// without options, and its answer, `None` for a call that ended with null.
fn write_source_run(test: &TestCodex, answers: &[(&str, Option<&str>)]) -> Result<()> {
    let dir = run_dir(test, OLD_RUN_ID);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("script.js"), ONE_SLOW_AGENT)?;
    std::fs::write(dir.join("args.json"), "null")?;
    let tokens = json!({ "charged": 0, "cached": 0 });
    let mut records = vec![
        json!({"kind": "run_started", "run_id": OLD_RUN_ID, "name": "source", "script_sha256": "s", "args_sha256": "a", "parent_turn_id": "t", "resume_from": null}),
    ];
    records.extend(answers.iter().map(|(prompt, answer)| {
        json!({
            "kind": "agent_finished",
            "key": codex_workflow::call_key(prompt, &serde_json::Map::new()),
            "ordinal": 0,
            "ok": answer.is_some(),
            "value": answer,
            "reason": answer.is_none().then_some("errored"),
            "tokens": tokens,
        })
    }));
    records.push(json!({"kind": "run_finished", "status": "completed", "result_bytes": 0, "tokens": tokens, "error": null}));
    let journal = records
        .into_iter()
        .zip(1..)
        .map(|(mut record, seq)| {
            record["seq"] = json!(seq);
            format!("{record}\n")
        })
        .collect::<String>();
    std::fs::write(dir.join("journal.jsonl"), journal)?;
    Ok(())
}

/// The result of `script` resumed from [`write_source_run`], and how many of the source's
/// answers it reused. Agents answer `live <marker>`.
async fn resume_source_run(
    script: &str,
    answers: &[(&'static str, Option<&str>)],
    live: &[&'static str],
) -> Result<(Value, u64)> {
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    parent_starts(
        &responses,
        json!({ "script": script, "resume_from": OLD_RUN_ID }),
    );
    for marker in live {
        responses.agent(marker, &format!("live {marker}"), (0, 0, 0));
    }
    let test = build(&server, |_| {}).await?;
    write_source_run(&test, answers)?;
    test.submit_turn("run it").await?;
    let run_id = new_run_id(&test.codex, &[OLD_RUN_ID]).await;
    let run = finished_run_with_id(&test.codex, &run_id).await;
    assert_eq!(run.status, RunStatus::Completed, "{run:?}");
    for marker in live {
        assert_eq!(responses.served(marker).len(), 1, "{marker}");
    }
    assert!(
        responses.served("unmatched").is_empty(),
        "{:?}",
        responses.rule_order()
    );
    let served = run.resume.expect("a resumed run").served;
    Ok((run_result(&test.codex, &run_id), served))
}

/// R3.1, R3.2: in the Claude dialect a call after an agent of this run ended runs again, since
/// it may see what that agent changed, while neighbours of a failed call keep their answers; a
/// legacy script reuses answers wherever its calls are.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claude_resume_reruns_what_follows_a_live_call() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let sequence = |phases: &str| {
        format!(
            "export const meta = {{ name: 'sequence', description: 'd', phases: {phases} }};\nconst fix = await agent('TASK-FIX-NEW');\nconst check = await agent('TASK-CHECK');\nreturn {{ fix, check }};\n"
        )
    };
    let source = [
        ("TASK-FIX-OLD", Some("old fix")),
        ("TASK-CHECK", Some("old check")),
    ];
    assert_eq!(
        resume_source_run(
            &sequence("[{ title: 'Fix' }]"),
            &source,
            &["TASK-FIX-NEW", "TASK-CHECK"]
        )
        .await?,
        (
            json!({ "fix": "live TASK-FIX-NEW", "check": "live TASK-CHECK" }),
            0
        )
    );
    assert_eq!(
        resume_source_run(&sequence("['Fix']"), &source, &["TASK-FIX-NEW"]).await?,
        (
            json!({ "fix": "live TASK-FIX-NEW", "check": "old check" }),
            1
        )
    );

    let fan_out = r#"export const meta = { name: 'fan-out', description: 'd', phases: [{ title: 'Ask' }] };
return await parallel(['TASK-A', 'TASK-B', 'TASK-C'].map(task => () => agent(task)));
"#;
    assert_eq!(
        resume_source_run(
            fan_out,
            &[
                ("TASK-A", Some("old a")),
                ("TASK-B", None),
                ("TASK-C", Some("old c")),
            ],
            &["TASK-B"]
        )
        .await?,
        (json!(["old a", "live TASK-B", "old c"]), 2)
    );
    Ok(())
}

/// R3.1: a call that failed before it had an agent changed nothing, so the answers after it are
/// still reused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn calls_without_an_agent_keep_the_journal_open() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let source = [
        ("TASK-ONE", Some("one")),
        ("TASK-TWO after one", Some("two")),
    ];
    let unknown_role = r#"export const meta = { name: 'role', description: 'd', phases: [{ title: 'Ask' }] };
return await parallel([
  () => agent('TASK-ROLE', { agent_type: 'no-such-role' }),
  () => pipeline(['TASK-ONE'], (prev, item) => agent(item), (prev) => agent(`TASK-TWO after ${prev}`)),
]);
"#;
    assert_eq!(
        resume_source_run(unknown_role, &source, &[]).await?,
        (json!([null, ["two"]]), 2)
    );
    let no_isolation = r#"export const meta = { name: 'isolation', description: 'd', phases: [{ title: 'Ask' }] };
const isolated = await agent('TASK-ISOLATED', { isolation: 'worktree' });
const one = await agent('TASK-ONE');
const two = await agent(`TASK-TWO after ${one}`);
return { isolated, one, two };
"#;
    assert_eq!(
        resume_source_run(no_isolation, &source, &[]).await?,
        (json!({ "isolated": null, "one": "one", "two": "two" }), 2)
    );
    Ok(())
}
