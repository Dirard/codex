//! Fork: tool plan hooks of `spec_plan_fork.rs`.

use super::*;
use pretty_assertions::assert_eq;

/// R3: the stub of a direct-only tool does not take the Code Mode name of a nested tool, so a
/// dynamic `new-context` stays callable as `tools.new_context` beside the direct-only
/// `new_context` of the token budget.
#[tokio::test]
async fn direct_only_stub_does_not_shadow_a_nested_tool() {
    let plan = probe_with(
        |turn| {
            set_features(
                turn,
                &[
                    Feature::CodeMode,
                    Feature::CodeModeOnly,
                    Feature::TokenBudget,
                ],
            )
        },
        ToolPlanInputs {
            dynamic_tools: vec![dynamic_tool(
                /*namespace*/ None,
                "new-context",
                /*defer_loading*/ false,
            )],
            ..ToolPlanInputs::default()
        },
    )
    .await;

    assert_eq!(plan.exposure("new_context"), ToolExposure::DirectModelOnly);
    assert_eq!(
        plan.code_mode_tool_names.get("new_context"),
        Some(&ToolName::plain("new-context"))
    );
    // The direct tool stays visible to the model; `exec` declares the dynamic tool.
    plan.assert_visible_contains(&["new_context"]);
    let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
        panic!("expected code mode exec tool");
    };
    assert!(
        exec.description
            .contains("### `new_context` (`new-context`)\nnew-context dynamic tool")
    );
    assert!(exec.description.contains("new_context(args:"));
}

/// Explorer-and-questions R2.9: the `multi_env_copy_file` extension tool, stubbed for the plan.
struct CopyFileStub;

impl ToolExecutor for CopyFileStub {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("multi_env_copy_file")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(ResponsesApiTool {
            name: "multi_env_copy_file".to_string(),
            description: "Copy a file between two environments.".to_string(),
            strict: false,
            defer_loading: None,
            parameters: codex_tools::JsonSchema::default(),
            output_schema: None,
        })
    }

    fn handle<'a>(&'a self, _call: ExtensionToolCall<'a>) -> codex_tools::ToolExecutorFuture<'a> {
        Box::pin(async { panic!("spec planning should not execute extension tools") })
    }
}

fn annotated_mcp_tool(name: &str, read_only_hint: Option<bool>) -> ToolInfo {
    let mut info = mcp_tool("probe", "mcp__probe", name);
    info.tool.annotations =
        read_only_hint.map(|read_only| rmcp::model::ToolAnnotations::new().read_only(read_only));
    info
}

fn explorer_source(role: &str) -> SessionSource {
    SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: ThreadId::new(),
        depth: 1,
        agent_path: None,
        agent_nickname: None,
        agent_role: Some(role.to_string()),
    })
}

/// The plan of a child with `role`, `apply_patch`, three MCP tools (`peek` annotated
/// read-only, `poke` annotated writing, `plain` without annotations), a client tool and the
/// `multi_env_copy_file` extension, after the explorer hook ran.
async fn explorer_plan(explorer_profile: bool, role: &str, code_mode: bool) -> ToolPlanProbe {
    explorer_plan_with(
        explorer_profile,
        role,
        code_mode,
        &[],
        std::collections::HashSet::new(),
    )
    .await
}

/// [`explorer_plan`] with `extra_mcp_tools` and the `(server, tool)` pairs that the catalog
/// cache marks read-only.
async fn explorer_plan_with(
    explorer_profile: bool,
    role: &str,
    code_mode: bool,
    extra_mcp_tools: &[ToolInfo],
    cached_read_only_tools: std::collections::HashSet<(codex_mcp::McpServerKey, String)>,
) -> ToolPlanProbe {
    let (_session, mut turn) = make_session_and_context().await;
    set_feature(&mut turn, Feature::ExplorerProfile, explorer_profile);
    if code_mode {
        set_features(&mut turn, &[Feature::CodeMode]);
    }
    update_turn_settings_for_test(&mut turn, |settings| {
        Arc::make_mut(&mut settings.model_info).apply_patch_tool_type =
            Some(ApplyPatchToolType::Freeform);
    });
    turn.session_source = explorer_source(role);
    let mut mcp_tools = vec![
        annotated_mcp_tool("peek", Some(true)),
        annotated_mcp_tool("poke", Some(false)),
        annotated_mcp_tool("plain", /*read_only_hint*/ None),
    ];
    mcp_tools.extend_from_slice(extra_mcp_tools);
    let mcp = codex_mcp::McpBinding::empty(mcp_config_for_test(&turn.config));
    let model_info = turn.model_info();
    let mut registry = build_core_tool_registry(
        &turn,
        model_info,
        &turn.initial_environments,
        &mcp,
        /*tool_suggest_candidates*/ None,
        /*wait_for_environment_tool_config*/ None,
    );
    let runtimes = mcp_tools
        .iter()
        .map(|info| {
            let runtime: Arc<dyn CoreToolRuntime> =
                Arc::new(McpHandler::new(info.clone()).expect("MCP tool spec should build"));
            RegisteredTool {
                runtime,
                exposure: ToolExposure::Direct,
                model_spec: None,
                native_review: crate::tools::registry::NativeReview::Disabled,
                is_trusted: false,
            }
        })
        .collect();
    let hosted_specs = append_source_tools(
        &turn,
        model_info,
        &mut registry,
        runtimes,
        vec![Arc::new(CopyFileStub) as Arc<dyn ToolExecutor>],
        &[dynamic_tool(
            /*namespace*/ None,
            "client_echo",
            /*defer_loading*/ false,
        )],
    );
    crate::agent::explorer_profile::hide_unavailable_tools(
        &turn.config,
        &turn.session_source,
        mcp_tools.iter(),
        || cached_read_only_tools,
        &mut registry,
    );
    ToolPlanProbe::from_router(ToolRouter::from_registry(
        &turn,
        model_info,
        registry,
        hosted_specs,
        &Default::default(),
    ))
}

fn explorer_hidden_tools() -> [ToolName; 5] {
    [
        ToolName::plain("apply_patch"),
        ToolName::plain("multi_env_copy_file"),
        ToolName::plain("client_echo"),
        ToolName::namespaced("mcp__probe", "poke"),
        ToolName::namespaced("mcp__probe", "plain"),
    ]
}

/// R2.9: an explorer sees neither `apply_patch`, `multi_env_copy_file`, MCP tools without
/// `readOnlyHint: true` nor client tools, in its tool list or in Code Mode; they stay
/// registered, so a call still reaches the handler's refusal. Other children see them all.
#[tokio::test]
async fn explorer_hides_tools_it_cannot_call() {
    for (explorer_profile, role, hidden) in [
        (true, "explorer", true),
        (false, "explorer", false),
        (true, "worker", false),
    ] {
        let plan = explorer_plan(explorer_profile, role, /*code_mode*/ false).await;
        let case = format!("profile={explorer_profile} role={role}");
        for name in explorer_hidden_tools() {
            let exposure = plan.exposure(&name.to_string());
            assert_eq!(exposure == ToolExposure::Hidden, hidden, "{case}: {name:?}");
        }
        assert_eq!(
            plan.exposure(&ToolName::namespaced("mcp__probe", "peek").to_string()),
            ToolExposure::Direct,
            "{case}"
        );
        plan.assert_visible_contains(&["exec_command", "mcp__probe"]);
        assert_eq!(
            plan.visible_names.iter().any(|name| name == "apply_patch"),
            !hidden,
            "{case}: {:?}",
            plan.visible_names
        );
        assert_eq!(
            plan.visible_names
                .iter()
                .any(|name| name == "multi_env_copy_file" || name == "client_echo"),
            !hidden,
            "{case}: {:?}",
            plan.visible_names
        );
        let expected_mcp: &[&str] = if hidden {
            &["peek"]
        } else {
            &["peek", "plain", "poke"]
        };
        let mut mcp_functions = plan.namespace_function_names("mcp__probe").to_vec();
        mcp_functions.sort();
        assert_eq!(mcp_functions, expected_mcp, "{case}");
    }
}

/// R2.9, review 2026-10-27 P2: a tool from the catalog cache has no annotations; the explorer
/// shows it when the cache keeps the server's `readOnlyHint: true` for it, and live
/// annotations win over the cached hint.
#[tokio::test]
async fn explorer_shows_cached_read_only_tools() {
    let cached = std::collections::HashSet::from([
        (
            codex_mcp::McpServerKey::unscoped("probe"),
            "cached_peek".to_string(),
        ),
        (
            codex_mcp::McpServerKey::unscoped("probe"),
            "poke".to_string(),
        ),
    ]);
    let plan = explorer_plan_with(
        /*explorer_profile*/ true,
        "explorer",
        /*code_mode*/ false,
        &[
            annotated_mcp_tool("cached_peek", /*read_only_hint*/ None),
            annotated_mcp_tool("cached_poke", /*read_only_hint*/ None),
        ],
        cached,
    )
    .await;
    let mut mcp_functions = plan.namespace_function_names("mcp__probe").to_vec();
    mcp_functions.sort();
    assert_eq!(mcp_functions, ["cached_peek", "peek"]);
    for hidden in ["cached_poke", "poke", "plain"] {
        assert_eq!(
            plan.exposure(&ToolName::namespaced("mcp__probe", hidden).to_string()),
            ToolExposure::Hidden,
            "{hidden}"
        );
    }
}

/// R2.9: hidden tools stay out of the nested Code Mode tools too.
#[tokio::test]
async fn explorer_hides_tools_from_code_mode() {
    for (explorer_profile, hidden) in [(true, true), (false, false)] {
        let plan = explorer_plan(explorer_profile, "explorer", /*code_mode*/ true).await;
        let nested = plan.code_mode_tool_names.values().collect::<Vec<_>>();
        assert!(
            nested.contains(&&ToolName::namespaced("mcp__probe", "peek")),
            "{nested:?}"
        );
        for name in explorer_hidden_tools() {
            assert_eq!(
                nested.contains(&&name),
                !hidden,
                "profile={explorer_profile}: {name:?} in {nested:?}"
            );
        }
    }
}

/// R2.9: `build_tool_router` runs the explorer hook, so an explorer's real tool plan has no
/// `apply_patch` and no client tools.
#[tokio::test]
async fn explorer_tool_router_hides_write_and_client_tools() {
    for (explorer_profile, hidden) in [(true, true), (false, false)] {
        let (session, mut turn) = make_session_and_context().await;
        set_feature(&mut turn, Feature::ExplorerProfile, explorer_profile);
        update_turn_settings_for_test(&mut turn, |settings| {
            Arc::make_mut(&mut settings.model_info).apply_patch_tool_type =
                Some(ApplyPatchToolType::Freeform);
        });
        turn.session_source = explorer_source("explorer");
        // R2.10: with multi-agent V2 the plan registers `spawn_agent`.
        turn.multi_agent_version = MultiAgentVersion::V2;
        let dynamic_tools = vec![dynamic_tool(
            /*namespace*/ None,
            "client_echo",
            /*defer_loading*/ false,
        )];
        let turn = Arc::new(turn);
        let step_context = StepContext::for_test(Arc::clone(&turn));
        let router = crate::tools::spec_plan::build_tool_router(
            &session,
            step_context.turn.as_ref(),
            &step_context.settings.model_info,
            &step_context.environments,
            &step_context.mcp,
            /*apps_enabled*/ false,
            &turn.extension_data,
            /*tool_suggest_candidates*/ None,
            &dynamic_tools,
        )
        .expect("build explorer tool router");
        let plan = ToolPlanProbe::from_router(router);
        plan.assert_visible_contains(&["exec_command"]);
        plan.assert_registered_contains(&["apply_patch", "client_echo"]);
        for name in ["apply_patch", "client_echo"] {
            assert_eq!(
                plan.visible_names.iter().any(|visible| visible == name),
                !hidden,
                "profile={explorer_profile}: {name} in {:?}",
                plan.visible_names
            );
        }
        // R2.10: an explorer does not see `spawn_agent`; a call still reaches the refusal.
        let spawn_agent = plan
            .registered_names
            .iter()
            .find(|name| name.ends_with("spawn_agent"))
            .unwrap_or_else(|| panic!("V2 registers spawn_agent: {:?}", plan.registered_names));
        assert_eq!(
            plan.exposure(spawn_agent) == ToolExposure::Hidden,
            hidden,
            "profile={explorer_profile}: {spawn_agent}"
        );
    }
}

/// Agent-worktree-isolation R11.1: `apply_agent_worktree` sits beside the MultiAgentV2 tools
/// only while worktree isolation is enabled, and a read-only explorer does not get it.
#[tokio::test]
async fn apply_agent_worktree_is_offered_only_with_isolation() {
    let apply = ToolName::namespaced("agents", "apply_agent_worktree").to_string();
    for (isolation, explorer, offered) in [
        (true, false, true),
        (false, false, false),
        (true, true, false),
    ] {
        let plan = probe(|turn| {
            set_feature(turn, Feature::MultiAgentV2, /*enabled*/ true);
            set_feature(turn, Feature::AgentWorktreeIsolation, isolation);
            set_feature(turn, Feature::ExplorerProfile, explorer);
            update_config(turn, |config| {
                config.multi_agent_v2.tool_namespace = Some("agents".to_string());
            });
            if explorer {
                turn.session_source = explorer_source("explorer");
            }
        })
        .await;
        assert_eq!(
            plan.registered_names.contains(&apply),
            offered,
            "isolation={isolation} explorer={explorer}: {:?}",
            plan.registered_names
        );
        assert_eq!(
            plan.namespace_function_names("agents")
                .iter()
                .any(|name| name == "apply_agent_worktree"),
            offered
        );
    }
}

/// Code Mode cell output budget R1.3, R1.4 (specs/code-mode-cell-output-budget-2026-10-29.md):
/// `exec` and `wait` name the step's output truncation in tokens once the user configured
/// `tool_output_token_limit` or `[output_truncation] max_bytes`; without that they keep the
/// bundled 10 000 tokens, also for a fallback model that cuts tool output at 10 000 bytes.
#[tokio::test]
async fn code_mode_descriptions_name_the_configured_output_budget() {
    use codex_models_manager::ModelsManagerConfig;
    use codex_models_manager::model_info::model_info_from_slug;
    use codex_models_manager::model_info::with_config_overrides;

    let bundled = codex_models_manager::bundled_models_response()
        .expect("bundled model catalog should load")
        .models
        .into_iter()
        .find(|model| model.slug == "gpt-5.5")
        .expect("bundled catalog should list gpt-5.5");
    let fallback = model_info_from_slug("unknown-fallback-model");
    for (model, tool_output_token_limit, max_bytes, expected_tokens) in [
        // Default config: the bundled catalog cuts tool output at 10 000 tokens.
        (&bundled, None, None, 10_000),
        (&bundled, Some(400_000), None, 400_000),
        // `[output_truncation] max_bytes = 8000` caps the raised limit, or the model policy.
        (&bundled, Some(400_000), Some(8_000), 2_000),
        (&bundled, None, Some(8_000), 2_000),
        // The fallback metadata cuts tool output at 10 000 bytes; cells keep 10 000 tokens.
        (&fallback, None, None, 10_000),
        (&fallback, Some(400_000), None, 400_000),
    ] {
        // The models manager applies `tool_output_token_limit` to the model policy.
        let model_info = with_config_overrides(
            model.clone(),
            &ModelsManagerConfig {
                tool_output_token_limit,
                ..ModelsManagerConfig::default()
            },
        );
        let case = format!("{} {tool_output_token_limit:?} {max_bytes:?}", model.slug);
        let plan = probe(|turn| {
            set_features(turn, &[Feature::CodeMode]);
            update_turn_settings_for_test(turn, |settings| {
                Arc::make_mut(&mut settings.model_info).truncation_policy =
                    model_info.truncation_policy;
            });
            update_config(turn, |config| {
                config.tool_output_token_limit = tool_output_token_limit;
                config.output_truncation.max_bytes = max_bytes;
            });
        })
        .await;

        let defaults = format!("Defaults to {expected_tokens} tokens.");
        let ToolSpec::Freeform(exec) = plan.visible_spec(codex_code_mode::PUBLIC_TOOL_NAME) else {
            panic!("expected code mode exec tool");
        };
        assert!(
            exec.description.contains(&format!(
                "`max_output_tokens` sets the token budget for direct `exec` results. {defaults}"
            )),
            "{case}: {}",
            exec.description
        );
        let ToolSpec::Function(wait) = plan.visible_spec(codex_code_mode::WAIT_TOOL_NAME) else {
            panic!("expected code mode wait tool");
        };
        assert!(
            wait.description.contains(&format!(
                "`max_tokens` limits how much new output this wait call returns. {defaults}"
            )),
            "{case}: {}",
            wait.description
        );
        let max_tokens = wait
            .parameters
            .properties
            .as_ref()
            .and_then(|properties| properties.get("max_tokens"))
            .and_then(|parameter| parameter.description.as_deref());
        assert_eq!(
            max_tokens,
            Some(format!("Output token budget for this wait call. {defaults}").as_str()),
            "{case}"
        );
    }
}

/// Fork tool guidance UC2 (`specs/fork-tool-guidance-2026-11-08.md`): `spawn_agent` and
/// `wait_agent` mention workflows exactly where the turn offers the `workflow` tool, and say that
/// agent results wake the caller only for a root with `wake_on_agent_messages`.
#[tokio::test]
async fn agent_tool_guidance_follows_the_turn() {
    use crate::tools::registry::ToolRegistry;
    use crate::tools::spec_plan::fork;

    for (workflows, child, workflows_available) in [
        (true, false, true),
        (true, false, false),
        (true, true, true),
        (false, false, true),
    ] {
        let (_session, mut turn) = make_session_and_context().await;
        set_feature(&mut turn, Feature::MultiAgentV2, /*enabled*/ true);
        set_feature(&mut turn, Feature::Workflows, workflows);
        if child {
            turn.session_source = explorer_source("worker");
        }
        let mut workflow_tools = ToolRegistry::default();
        crate::workflow::add_workflow_tools(&turn, workflows_available, &mut workflow_tools);
        let offered = workflow_tools.entries().next().is_some();
        let case = format!("workflows {workflows}, child {child}, available {workflows_available}");
        assert_eq!(
            offered,
            workflows && !child && workflows_available,
            "{case}"
        );
        assert_eq!(
            fork::wait_agent_options(&turn, workflows_available).workflows,
            offered,
            "{case}"
        );
        assert_eq!(
            fork::spawn_agent_options(&turn, workflows_available).workflows,
            offered,
            "{case}"
        );
    }

    // UC6, R6.4: `codex exec` ends with the turn, so its root must collect answers itself.
    for (wake, child, exec, expected) in [
        (false, false, false, false),
        (true, false, false, true),
        (true, true, false, false),
        (true, false, true, false),
    ] {
        let (_session, mut turn) = make_session_and_context().await;
        set_feature(&mut turn, Feature::MultiAgentV2, /*enabled*/ true);
        set_feature(&mut turn, Feature::WakeOnAgentMessages, wake);
        // The test session is an `exec` one; name the source of each case explicitly.
        turn.session_source = if child {
            explorer_source("worker")
        } else if exec {
            codex_protocol::protocol::SessionSource::Exec
        } else {
            codex_protocol::protocol::SessionSource::Cli
        };
        assert_eq!(
            fork::wait_agent_options(&turn, /*workflows_available*/ false).agent_results_wake,
            expected,
            "wake {wake}, child {child}, exec {exec}"
        );
        assert_eq!(
            fork::spawn_agent_options(&turn, /*workflows_available*/ false).agent_results_wake,
            expected,
            "wake {wake}, child {child}, exec {exec}"
        );
    }
}
