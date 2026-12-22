//! Fork: workflow runs that a host starts without a turn of the root model
//! (`specs/claude-workflows-on-codex-2026-12-21.md`, UC4).

use super::*;
use codex_core::HostWorkflowRequest;
use pretty_assertions::assert_eq;

fn request(script: &str) -> HostWorkflowRequest {
    HostWorkflowRequest {
        script: Some(script.to_string()),
        ..Default::default()
    }
}

/// The turn metadata that an agent's request carries.
fn turn_metadata(body: &str) -> Value {
    let body: Value = serde_json::from_str(body).expect("request body");
    let metadata = body["client_metadata"]["x-codex-turn-metadata"]
        .as_str()
        .unwrap_or_else(|| panic!("no turn metadata in {}", body["client_metadata"]));
    serde_json::from_str(metadata).expect("turn metadata")
}

const HOST_SCRIPT: &str = r#"export const meta = { name: 'host', description: 'Started by a host', phases: [{ title: 'Work' }] };
phase('Work');
const VERDICT = { type: 'object', properties: { ok: { type: 'boolean' } }, required: ['ok'], additionalProperties: false };
const text = await agent(`TASK-TEXT ${args.topic}`);
const verdict = await agent('TASK-SCHEMA', { schema: VERDICT });
const isolated = await agent('TASK-ISOLATED', { isolation: 'worktree' });
return { text, verdict, isolated };
"#;

/// R4.2, R4.3: agents work from a step without a turn: a plain one, one with a schema and an
/// isolated one answer and know the root turn; the thread gets no turn and the root model no
/// request, also after the run ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_started_run_needs_no_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    responses.agent("TASK-TEXT bugs", "the text", (100, 0, 10));
    responses.agent("TASK-SCHEMA", "{\"ok\": true}", (100, 0, 10));
    responses.agent("TASK-ISOLATED", "isolated answer", (100, 0, 10));
    let test = isolated_workflow_builder()
        .with_config(|config| {
            // The start by a host is the approval.
            config.workflows.require_approval = codex_core::config::WorkflowApproval::Always;
        })
        .build(&server)
        .await?;

    let started = test
        .codex
        .start_workflow_run(HostWorkflowRequest {
            args_json: Some("{\"topic\": \"bugs\"}".to_string()),
            ..request(HOST_SCRIPT)
        })
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(started.name, "host");
    assert_eq!(started.run_dir, run_dir(&test, &started.run_id));
    assert_eq!(
        std::fs::read_to_string(started.run_dir.join("args.json"))?,
        "{\"topic\": \"bugs\"}"
    );
    assert_eq!(
        std::fs::read_to_string(started.run_dir.join("script.js"))?,
        HOST_SCRIPT
    );

    let run = finished_run(&test.codex).await;
    assert_eq!(run.status, RunStatus::Completed, "{run:?}");
    assert_eq!(
        run_result(&test.codex, &run.run_id),
        json!({ "text": "the text", "verdict": { "ok": true }, "isolated": "isolated answer" })
    );
    // The turn that a notification would start begins within this time.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!test.codex.has_active_turn().await);
    assert_eq!(
        responses.rule_order(),
        vec!["TASK-TEXT bugs", "TASK-SCHEMA", "TASK-ISOLATED"]
    );
    // The step's own id takes the place of the turn that would have started the run.
    let step_id = journal_records(&test, &run.run_id)[0]["parent_turn_id"].clone();
    for agent in responses.rule_order() {
        let metadata = turn_metadata(&responses.served(&agent)[0]);
        assert_eq!(metadata["root_turn_id"], step_id, "{agent}: {metadata}");
        assert_eq!(metadata["parent_turn_id"], step_id, "{agent}: {metadata}");
    }
    Ok(())
}

const ONE_AGENT: &str = r#"export const meta = { name: 'one', description: 'd', phases: [{ title: 'Ask' }] };
return await agent('TASK-ONE');
"#;

/// The error of a start with `request`; no agent, no run and no run directory come of it.
async fn refused_start(
    configure: impl FnOnce(&mut codex_core::config::Config) + Send + 'static,
    request: HostWorkflowRequest,
) -> Result<String> {
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    let test = build(&server, configure).await?;
    let error = test
        .codex
        .start_workflow_run(request)
        .await
        .expect_err("the start is refused");
    assert!(test.codex.workflow_runs().is_empty());
    assert!(!test.codex_home_path().join("workflows").exists());
    assert_eq!(responses.rule_order(), Vec::<String>::new());
    Ok(error)
}

/// R4.4: a thread that cannot run workflows and a script that fails its checks are refused
/// before anything starts, and the error says what to change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_start_is_refused_before_anything_runs() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let disabled = refused_start(
        |config| {
            config
                .features
                .disable(Feature::Workflows)
                .expect("feature");
        },
        request(ONE_AGENT),
    )
    .await?;
    assert!(disabled.contains("features.workflows=true"), "{disabled}");

    let version_1 = refused_start(
        |config| {
            config.model = Some("gpt-5.4".to_string());
            config
                .features
                .disable(Feature::MultiAgentV2)
                .expect("feature");
        },
        request(ONE_AGENT),
    )
    .await?;
    assert!(
        version_1.contains("model gpt-5.4")
            && version_1.contains("-c features.multi_agent_v2=true"),
        "{version_1}"
    );

    let syntax = refused_start(
        |_| {},
        request("export const meta = { name: 'bad', description: 'd' };\nconst x = ;\n"),
    )
    .await?;
    assert!(
        syntax.contains("does not compile") && syntax.contains("line 2"),
        "{syntax}"
    );

    let args = refused_start(
        |_| {},
        HostWorkflowRequest {
            args_json: Some("{topic: 1}".to_string()),
            ..request(ONE_AGENT)
        },
    )
    .await?;
    assert!(args.contains("args are not JSON"), "{args}");

    let nothing = refused_start(|_| {}, HostWorkflowRequest::default()).await?;
    assert!(nothing.contains("a script or a run to resume"), "{nothing}");
    Ok(())
}

/// The run directory of `run_id` under another thread, as a process that has stopped left it.
fn write_stopped_run(
    test: &TestCodex,
    thread_id: &str,
    run_id: &str,
) -> Result<std::path::PathBuf> {
    let dir = test
        .codex_home_path()
        .join("workflows")
        .join(thread_id)
        .join(run_id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("script.js"),
        r#"export const meta = { name: 'stopped', description: 'd', phases: [{ title: 'Ask' }] };
const one = await agent('TASK-ONE');
const two = await agent(`TASK-TWO after ${one}`);
return { one, two, topic: args.topic, total: budget.total };
"#,
    )?;
    std::fs::write(dir.join("args.json"), "{\"topic\": \"bugs\"}")?;
    let started = json!({"seq": 1, "kind": "run_started", "run_id": run_id, "name": "stopped", "script_sha256": "s", "args_sha256": "a", "parent_turn_id": "t", "resume_from": null, "budget_tokens": 5000});
    let answered = json!({
        "seq": 2,
        "kind": "agent_finished",
        "key": codex_workflow::call_key("TASK-ONE", &serde_json::Map::new()),
        "ordinal": 0,
        "ok": true,
        "value": "one",
        "reason": null,
        "tokens": { "charged": 10, "cached": 0 },
    });
    // The process was killed inside its next record.
    std::fs::write(
        dir.join("journal.jsonl"),
        format!("{started}\n{answered}\n{{\"seq\": 3, \"ki"),
    )?;
    Ok(dir)
}

const STOPPED_THREAD: &str = "019b0000-0000-7000-8000-000000000001";
const OTHER_THREAD: &str = "019b0000-0000-7000-8000-000000000002";

/// R4.9: a run of another thread whose process has stopped continues by its id alone, with its
/// script, args, budget and answers; its directory stays as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_continues_a_stopped_run_of_another_thread() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    responses.agent("TASK-TWO after one", "two", (100, 0, 10));
    let test = build(&server, |_| {}).await?;
    let source = write_stopped_run(&test, STOPPED_THREAD, OLD_RUN_ID)?;
    let journal = std::fs::read(source.join("journal.jsonl"))?;

    let resume = HostWorkflowRequest {
        resume_from: Some(OLD_RUN_ID.to_string()),
        ..Default::default()
    };
    let started = test
        .codex
        .start_workflow_run(resume.clone())
        .await
        .map_err(anyhow::Error::msg)?;
    assert_eq!(started.name, "stopped");
    let run = finished_run(&test.codex).await;
    assert_eq!(run.status, RunStatus::Completed, "{run:?}");
    assert_eq!(
        run_result(&test.codex, &run.run_id),
        json!({ "one": "one", "two": "two", "topic": "bugs", "total": 5000 })
    );
    assert_eq!(run.resume.expect("a resumed run").served, 1);
    assert_eq!(responses.rule_order(), vec!["TASK-TWO after one"]);
    assert_eq!(std::fs::read(source.join("journal.jsonl"))?, journal);

    // Two threads with one run id: the caller has to say which.
    write_stopped_run(&test, OTHER_THREAD, OLD_RUN_ID)?;
    let ambiguous = test
        .codex
        .start_workflow_run(resume)
        .await
        .expect_err("two runs");
    assert!(
        ambiguous.contains(STOPPED_THREAD) && ambiguous.contains(OTHER_THREAD),
        "{ambiguous}"
    );
    for (run_id, expected) in [
        ("wf-0badc0de", "no workflow run `wf-0badc0de`"),
        ("../../secret", "is not the id of a workflow run"),
    ] {
        let error = test
            .codex
            .start_workflow_run(HostWorkflowRequest {
                resume_from: Some(run_id.to_string()),
                ..Default::default()
            })
            .await
            .expect_err("no such run");
        assert!(error.contains(expected), "{error}");
    }
    Ok(())
}

/// R4.9: an unfinished run of a thread that a live process has loaded is not continued.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn host_leaves_a_run_of_a_live_thread_alone() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    let test = build(&server, |_| {}).await?;
    // The test's own thread is loaded, so its writer lock is held.
    let live_thread = test.session_configured.thread_id.to_string();
    write_stopped_run(&test, &live_thread, OLD_RUN_ID)?;
    let error = test
        .codex
        .start_workflow_run(HostWorkflowRequest {
            resume_from: Some(OLD_RUN_ID.to_string()),
            ..Default::default()
        })
        .await
        .expect_err("the run is active");
    assert!(
        error.contains(OLD_RUN_ID)
            && error.contains(&live_thread)
            && error.contains("still active"),
        "{error}"
    );
    assert_eq!(responses.rule_order(), Vec::<String>::new());
    Ok(())
}
