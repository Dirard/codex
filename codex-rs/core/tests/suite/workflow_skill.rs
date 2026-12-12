//! Fork: the bundled `write-workflow-scripts` skill (`specs/workflow-skill-2026-12-11.md`).
//!
//! - UC1: the `workflow` description of a root with the fork's defaults points to the skill
//!   while bundled skills and skill instructions are on.
//! - UC3: only a step that exposes `workflow` lists the skill in its catalog and opens it with
//!   `skills.read`; workflow agents and roots without workflows do not see it.
//! - UC2.2: the engine accepts every example script of the skill with its example `args`.
//!
//! The tests run against the scripted Responses mock of the workflow suite.

use super::*;
use codex_core::config::Config;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_skills_extension::SkillsExtensionConfig;
use core_test_support::fork_defaults::use_production_feature_defaults;
use pretty_assertions::assert_eq;
use test_case::test_case;

/// The pointer paragraph of R1.1.
const SKILL_POINTER: &str = "Before writing a workflow script, read the `write-workflow-scripts` skill in full if it is listed and its full text is not already in your context.";

/// The catalog line of the skill starts like this (R3.3).
const CATALOG_LINE: &str = "- write-workflow-scripts: ";

/// The skills extension as production installs it.
fn skills_extensions() -> Arc<ExtensionRegistry<Config>> {
    let mut extensions = ExtensionRegistryBuilder::<Config>::new();
    codex_skills_extension::install(&mut extensions, |config: &Config| SkillsExtensionConfig {
        include_instructions: config.include_skill_instructions,
        catalog_layout: config.skill_catalog_layout,
        catalog_deltas_enabled: config.features.enabled(Feature::SkillCatalogDeltas),
        omit_descriptions: config.features.enabled(Feature::OmitSkillDescriptions),
        max_context_tokens: config.skill_max_context_tokens,
        bundled_skills_enabled: config.bundled_skills_enabled(),
        cloud_skill_enabled: config.cloud_skill_enabled,
    });
    Arc::new(extensions.build())
}

/// A root with the fork's default features plus MultiAgentV2, `extra_config` appended to its
/// `config.toml`, and workflows that start without approval.
fn root_builder(extra_config: &'static str) -> core_test_support::test_codex::TestCodexBuilder {
    test_codex()
        .with_pre_build_hook(move |home| {
            use_production_feature_defaults(home);
            std::fs::write(
                home.join("config.toml"),
                format!("[features]\nmulti_agent_v2 = true\n{extra_config}"),
            )
            .expect("write config.toml");
        })
        .with_config(|config| {
            config.workflows.require_approval = codex_core::config::WorkflowApproval::Never;
        })
}

/// The description of the `workflow` tool in a request body, if the request offers it.
fn workflow_description(body: &str) -> Option<String> {
    let body: Value = serde_json::from_str(body).expect("json");
    body["tools"]
        .as_array()?
        .iter()
        .find(|tool| tool["name"] == "workflow")
        .and_then(|tool| tool["description"].as_str())
        .map(str::to_string)
}

/// The text of every developer message in a request body.
fn developer_texts(body: &str) -> Vec<String> {
    let body: Value = serde_json::from_str(body).expect("json");
    body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["role"] == "developer")
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|content| content["text"].as_str().map(str::to_string))
        .collect()
}

/// The catalog line of the skill in a request body, if any.
fn catalog_line(body: &str) -> Option<String> {
    developer_texts(body)
        .iter()
        .flat_map(|text| text.lines())
        .find(|line| line.starts_with(CATALOG_LINE))
        .map(str::to_string)
}

/// R1.1, R1.3: with the fork's defaults the `workflow` description carries the pointer; with
/// bundled skills off or skill instructions off it does not.
#[test_case("", true; "defaults")]
#[test_case("[skills.bundled]\nenabled = false\n", false; "bundled skills off")]
#[test_case("[skills]\ninclude_instructions = false\n", false; "skill instructions off")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn workflow_description_points_to_the_skill(
    extra_config: &'static str,
    pointer: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    responses.rule(
        "root",
        1,
        Duration::ZERO,
        |_| true,
        message("resp-root", "hi"),
    );
    let test = root_builder(extra_config).build(&server).await?;
    test.submit_turn("hello").await?;

    let description = workflow_description(&responses.served("root")[0])
        .expect("the root is offered the workflow tool");
    assert_eq!(
        description.contains(SKILL_POINTER),
        pointer,
        "{description}"
    );
    assert_eq!(
        description.contains("write-workflow-scripts"),
        pointer,
        "{description}"
    );
    Ok(())
}

/// R3.2, R3.3, R3.7: the root's catalog lists the skill with its file only while the step
/// exposes `workflow` and the user did not disable the skill.
#[test_case("", true, true; "workflows on")]
#[test_case("workflows = false\n", false, false; "workflows off")]
#[test_case(
    "[[skills.config]]\nname = \"write-workflow-scripts\"\nenabled = false\n",
    true,
    false;
    "skill disabled"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_lists_the_skill_only_beside_the_workflow_tool(
    extra_config: &'static str,
    workflows: bool,
    listed: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    responses.rule(
        "root",
        1,
        Duration::ZERO,
        |_| true,
        message("resp-root", "hi"),
    );
    let test = root_builder(extra_config)
        .with_extensions(skills_extensions())
        .build(&server)
        .await?;
    test.submit_turn("hello").await?;

    let body = &responses.served("root")[0];
    assert_eq!(workflow_description(body).is_some(), workflows);
    let line = catalog_line(body);
    assert_eq!(line.is_some(), listed, "{:?}", developer_texts(body));
    if let Some(line) = line {
        assert!(line.ends_with("write-workflow-scripts/SKILL.md)"), "{line}");
        assert!(line.contains("(file: "), "{line}");
    }
    // The settings skill keeps its own rule: no `config_tools`, no line.
    assert!(
        !developer_texts(body)
            .iter()
            .any(|text| text.contains("- match-settings-to-the-task: ")),
        "{:?}",
        developer_texts(body)
    );
    Ok(())
}

/// R3.5: a workflow agent has no `workflow` tool, so neither the pointer nor the catalog line
/// reaches it, while its root has both.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn workflow_agents_do_not_see_the_skill() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    let script = "export const meta = { name: 'skill', description: 'd' };\nreturn await agent('TASK-SKILL');\n";
    responses.parent_runs_workflow(script, Value::Null);
    responses.agent("TASK-SKILL", "ok", (0, 0, 0));
    let test = root_builder("")
        .with_extensions(skills_extensions())
        .build(&server)
        .await?;

    test.submit_turn("run it").await?;
    let run = finished_run(&test.codex).await;
    assert_eq!(run.status, RunStatus::Completed, "{run:?}");
    let root = &responses.served("parent_start")[0];
    assert!(catalog_line(root).is_some(), "{:?}", developer_texts(root));
    assert!(
        workflow_description(root).is_some_and(|text| text.contains(SKILL_POINTER)),
        "{root}"
    );
    let agent = &responses.served("TASK-SKILL")[0];
    assert_eq!(workflow_description(agent), None);
    assert!(!agent.contains("write-workflow-scripts"), "{agent}");
    Ok(())
}

/// R3.3: with host reads on, `skills.read` opens the explicit-only skill by name in a step
/// that lists it, and its references with it; with workflows off it stays unreadable.
#[test_case("", true; "workflows on")]
#[test_case("workflows = false\n", false; "workflows off")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skills_read_opens_the_skill_only_beside_the_workflow_tool(
    extra_config: &'static str,
    readable: bool,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let responses = ScriptedResponses::mount(&server).await;
    let read = |call_id: &str, args: Value| {
        core_test_support::responses::ev_function_call_with_namespace(
            call_id,
            "skills",
            "read",
            &args.to_string(),
        )
    };
    responses.rule(
        "read",
        1,
        Duration::ZERO,
        |body| !body.contains("function_call_output"),
        sse(vec![
            ev_response_created("resp-read"),
            read("read-skill", json!({ "package": "write-workflow-scripts" })),
            read(
                "read-traps",
                json!({
                    "package": "write-workflow-scripts",
                    "resource": "references/engine-traps.md",
                }),
            ),
            completed("resp-read", 0, 0, 0),
        ]),
    );
    responses.rule(
        "after_read",
        1,
        Duration::ZERO,
        |body| body.contains("function_call_output"),
        message("resp-after-read", "read"),
    );
    let test = root_builder(extra_config)
        .with_extensions(skills_extensions())
        .with_config(|config| {
            config
                .features
                .enable(Feature::HostSkillsRead)
                .expect("enable host reads");
        })
        .build(&server)
        .await?;
    test.submit_turn("Read the workflow skill.").await?;

    let body = &responses.served("after_read")[0];
    let skill = call_output(body, "read-skill").expect("skills.read output");
    let traps = call_output(body, "read-traps").expect("skills.read output");
    if readable {
        let contents = |output: &str| -> String {
            serde_json::from_str::<Value>(output).expect("json")["contents"]
                .as_str()
                .unwrap_or_else(|| panic!("contents in {output}"))
                .to_string()
        };
        assert_eq!(
            contents(&skill),
            codex_skills::system_skill_file("write-workflow-scripts/SKILL.md").expect("bundled")
        );
        assert_eq!(
            contents(&traps),
            codex_skills::system_skill_file("write-workflow-scripts/references/engine-traps.md")
                .expect("bundled")
        );
    } else {
        for output in [&skill, &traps] {
            assert!(
                serde_json::from_str::<Value>(output)
                    .ok()
                    .and_then(|value| value.get("contents").cloned())
                    .is_none(),
                "{output}"
            );
        }
    }
    Ok(())
}

/// One example of `references/examples.md`: its script and the `args` of its first comment.
struct Example {
    name: String,
    script: String,
    args: Value,
}

fn examples() -> Vec<Example> {
    let text = codex_skills::system_skill_file("write-workflow-scripts/references/examples.md")
        .expect("the examples are bundled");
    text.split("```js\n")
        .skip(1)
        .map(|block| {
            let script = block
                .split_once("\n```")
                .expect("a closed code block")
                .0
                .to_string();
            let args = script
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("// args: "))
                .expect("every example starts with `// args:`");
            let name = script
                .split_once("name: '")
                .and_then(|(_, rest)| rest.split_once('\''))
                .expect("meta names the example")
                .0
                .to_string();
            Example {
                name,
                args: serde_json::from_str(args).expect("example args are JSON"),
                script: script.clone(),
            }
        })
        .collect()
}

/// R2.2.3: the engine accepts every example with its example `args`: the static checks,
/// `meta.args` and compilation pass, the run starts its agents, and it is cancelled before
/// they answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_engine_accepts_every_example_script() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let examples = examples();
    assert_eq!(
        examples
            .iter()
            .map(|example| example.name.as_str())
            .collect::<Vec<_>>(),
        ["audit-modules", "find-all-places", "check-change"]
    );
    for example in examples {
        let server = start_mock_server().await;
        let responses = ScriptedResponses::mount(&server).await;
        responses.parent_runs_workflow(&example.script, example.args.clone());
        responses.rule(
            "agents",
            usize::MAX,
            Duration::from_secs(60),
            |body| body.contains(AGENT_MARKER),
            message("resp-agent", "{}"),
        );
        let test = root_builder("").build(&server).await?;

        test.submit_turn("run it").await?;
        let output = call_output(&responses.served("parent_after_tool")[0], WORKFLOW_CALL_ID)
            .expect("workflow output");
        assert!(
            !output.contains("No run was created"),
            "{}: {output}",
            example.name
        );
        let started: Value = serde_json::from_str(&output)?;
        assert_eq!(started["status"], "running", "{}: {output}", example.name);
        assert_eq!(started["name"], example.name.as_str());
        let run_id = started["run_id"].as_str().expect("run_id").to_string();

        let deadline = tokio::time::Instant::now() + RUN_TIMEOUT;
        loop {
            let (run, _) = test
                .codex
                .workflow_run(&run_id, /*include_result*/ false)
                .expect("run exists");
            assert!(!run.status.is_terminal(), "{}: {run:?}", example.name);
            if run.agents.running > 0 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{}: no agent started: {run:?}",
                example.name
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let cancelled = test.codex.cancel_workflow_run(&run_id).await.expect("run");
        assert_eq!(
            cancelled.status,
            RunStatus::Cancelled,
            "{}: {cancelled:?}",
            example.name
        );
        assert!(
            !cancelled
                .logs_tail
                .iter()
                .any(|line| line.contains("TypeError")),
            "{}: {:?}",
            example.name,
            cancelled.logs_tail
        );
    }
    Ok(())
}
