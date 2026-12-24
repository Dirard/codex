//! Shared native MAv2 child preparation and spawning.
//!
//! Callers supply captured step settings; the configured agent backend owns child lifetimes.

use crate::agent::api::AgentInput;
use crate::agent::api::SpawnRequest;
use crate::agent::child_config::SpawnConfigOptions;
use crate::agent::child_config::SpawnConfigVersion;
use crate::agent::child_config::prepare_agent_spawn_config;
use crate::agent::helper_daybreak::turn::explicit_program_for_agent;
use crate::agent::next_thread_spawn_depth;
use crate::agent::types::AgentMessage;
use crate::agent::types::LiveAgent;
use crate::agent::types::MessageDeliveryMode;
use crate::agent::types::SpawnAgentForkMode;
use crate::agent::types::SpawnAgentOptions;
use crate::agent::types::SpawnProgramSource;
use crate::agent::types::WorkflowChildSpawn;
use crate::agent::worktree_isolation::AgentWorktreeBinding;
use crate::agent::worktree_isolation::PreparedAgentWorktree;
use crate::agent::worktree_isolation::prepare_agent_worktree;
use crate::agent::worktree_isolation::resolve_isolation;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::Config;
use crate::session::multi_agents::session_usage_hints;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_features::AgentIsolation;
use codex_prompts::ResolvedMultiAgentMessages;
use codex_protocol::AgentPath;
use codex_protocol::error::CodexErr;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_tool_call_id::ToolCallId;

/// Child creation options; omitted overrides retain native MAv2 inheritance and role rules.
pub struct ThreadCreateRequest {
    pub task_name: String,
    /// `None` starts fresh; `FullHistory` uses native fork preparation.
    pub fork_mode: Option<SpawnAgentForkMode>,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub service_tier: Option<String>,
}

pub(crate) struct ThreadSpawnRequest {
    pub task_name: String,
    /// Explicit encoding: hosts normally provide plaintext; native tools can forward ciphertext.
    pub message: AgentMessage,
    /// `None` starts fresh; `FullHistory` uses native fork preparation.
    pub fork_mode: Option<SpawnAgentForkMode>,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub service_tier: Option<String>,
    /// Fork: `None` uses the prepared child config's default, so a role config file can choose.
    pub isolation: Option<AgentIsolation>,
}

impl ThreadSpawnRequest {
    pub(crate) fn into_parts(
        self,
    ) -> Result<(ThreadCreateRequest, AgentMessage), ThreadSpawnError> {
        let message_text = match &self.message {
            AgentMessage::Plaintext(text) | AgentMessage::Encrypted(text) => text,
        };
        if message_text.trim().is_empty() {
            return Err(ThreadSpawnError::Preparation(
                "Empty message can't be sent to an agent".to_string(),
            ));
        }
        Ok((
            ThreadCreateRequest {
                task_name: self.task_name,
                fork_mode: self.fork_mode,
                agent_type: self.agent_type,
                model: self.model,
                reasoning_effort: self.reasoning_effort,
                service_tier: self.service_tier,
            },
            self.message,
        ))
    }
}

pub(crate) struct ChildSpawnSettings {
    pub(crate) config: Config,
    pub(crate) source: SessionSource,
    pub(crate) options: SpawnAgentOptions,
}

/// Child runtime and its effective configuration.
pub struct ThreadSpawnResult {
    pub agent: LiveAgent,
    pub config: ThreadConfigSnapshot,
    pub task_name: AgentPath,
    /// Fork: the child's managed worktree when it was spawned with worktree isolation.
    pub worktree: Option<std::sync::Arc<AgentWorktreeBinding>>,
}

/// Fork: settings of a child started by a workflow run (dynamic workflow, UC3). The run counts
/// its own agent starts (UC4, R4.2).
pub(crate) struct WorkflowSpawnOptions {
    pub final_output_json_schema: Option<serde_json::Value>,
    /// Appended to the child's developer instructions.
    pub developer_instructions: String,
}

/// Separates preparation errors from backend failures to preserve native tool error reporting.
#[derive(Debug, thiserror::Error)]
pub enum ThreadSpawnError {
    #[error("{0}")]
    Preparation(String),
    /// Fork: worktree isolation was requested but cannot be provided; no child was spawned.
    #[error("{0}")]
    IsolationUnavailable(String),
    #[error(transparent)]
    Backend(#[from] CodexErr),
}

pub(crate) async fn spawn(
    session: &Session,
    step_context: &StepContext,
    call_id: &ToolCallId,
    request: ThreadSpawnRequest,
    environment_ids: Option<Vec<String>>,
) -> Result<ThreadSpawnResult, ThreadSpawnError> {
    spawn_with(
        session,
        step_context,
        call_id,
        request,
        environment_ids,
        /*workflow*/ None,
    )
    .await
}

/// Fork: start a fresh child for a workflow run with collaboration tools disabled and the
/// workflow agent instructions (dynamic workflow, UC3, R3.1, R3.4).
pub(crate) async fn spawn_workflow_child(
    session: &Session,
    step_context: &StepContext,
    call_id: &str,
    request: ThreadSpawnRequest,
    workflow: WorkflowSpawnOptions,
) -> Result<ThreadSpawnResult, ThreadSpawnError> {
    spawn_with(
        session,
        step_context,
        &ToolCallId::from(call_id),
        request,
        /*environment_ids*/ None,
        Some(workflow),
    )
    .await
}

/// Fork: the upstream `spawn` body; a child's prepared worktree is discarded when the backend
/// refuses the child. The parent's environment grant is applied in `prepare_with`, before the
/// worktree is made from it.
async fn spawn_with(
    session: &Session,
    step_context: &StepContext,
    call_id: &ToolCallId,
    request: ThreadSpawnRequest,
    environment_ids: Option<Vec<String>>,
    workflow: Option<WorkflowSpawnOptions>,
) -> Result<ThreadSpawnResult, ThreadSpawnError> {
    // Fork: isolation is not part of the host-facing `ThreadCreateRequest`.
    let isolation = request.isolation;
    let (request, message) = request.into_parts()?;
    let (settings, task_name, prepared_worktree) = prepare_with(
        session,
        step_context,
        call_id,
        request,
        isolation,
        environment_ids,
        workflow,
    )
    .await?;
    let request = SpawnRequest {
        caller: session.thread_id,
        config: settings.config,
        input: AgentInput::Message {
            message,
            mode: MessageDeliveryMode::TriggerTurn,
            source_response_id: step_context.source_response_id.get().cloned(),
            source_tool_call_id: session
                .services
                .rollout_thread_trace
                .is_enabled()
                .then(|| call_id.clone()),
        },
        source: settings.source,
        options: settings.options,
    };
    let (agent, config) = match session.services.agent_control.spawn(request).await {
        Ok(spawned) => spawned,
        Err(err) => {
            // The backend never registered the child, so its worktree holds no work (R2.7).
            if let Some(prepared) = prepared_worktree {
                prepared.discard().await;
            }
            return Err(err.into());
        }
    };
    step_context
        .turn
        .session_telemetry
        .record_multi_agent_spawned(
            session.session_id(),
            &step_context.turn.sub_id,
            agent.thread_id,
        );
    Ok(ThreadSpawnResult {
        agent,
        config,
        task_name,
        worktree: prepared_worktree.map(|prepared| prepared.binding),
    })
}

/// Prepare the native child settings without choosing its coordination backend.
pub(crate) async fn prepare(
    session: &Session,
    step_context: &StepContext,
    call_id: &str,
    request: ThreadCreateRequest,
) -> Result<(ChildSpawnSettings, AgentPath), ThreadSpawnError> {
    // Fork: a host-created child stays in its parent's checkout; only the native spawn tool
    // and workflow runs own a managed worktree (agent-worktree-isolation spec).
    let (settings, task_name, _worktree) = prepare_with(
        session,
        step_context,
        call_id,
        request,
        Some(AgentIsolation::None),
        /*environment_ids*/ None,
        /*workflow*/ None,
    )
    .await?;
    Ok((settings, task_name))
}

/// Fork: the upstream `prepare` body. It also applies the parent's environment grant of
/// `spawn`, resolves the child's isolation and returns its prepared worktree, which the caller
/// owns.
async fn prepare_with(
    session: &Session,
    step_context: &StepContext,
    call_id: &str,
    request: ThreadCreateRequest,
    isolation: Option<AgentIsolation>,
    environment_ids: Option<Vec<String>>,
    workflow: Option<WorkflowSpawnOptions>,
) -> Result<(ChildSpawnSettings, AgentPath, Option<PreparedAgentWorktree>), ThreadSpawnError> {
    let turn = &step_context.turn;
    let ThreadCreateRequest {
        task_name,
        fork_mode,
        agent_type,
        model,
        reasoning_effort,
        service_tier,
    } = request;
    let role_name = agent_type
        .as_deref()
        .map(str::trim)
        .filter(|role| !role.is_empty());
    let prepared = prepare_agent_spawn_config(
        session,
        step_context,
        SpawnConfigOptions {
            version: SpawnConfigVersion::V2,
            full_history_fork: matches!(fork_mode, Some(SpawnAgentForkMode::FullHistory)),
            role_name,
            model: model.as_deref(),
            reasoning_effort,
            service_tier,
        },
    )
    .await
    .map_err(ThreadSpawnError::Preparation)?;
    let mut config = prepared.config;
    if let Some(workflow) = &workflow {
        // Fork: workflow agents answer their script and do not delegate (R3.4).
        config.multi_agent_v2.disable_native_tools = true;
        config.developer_instructions = Some(match config.developer_instructions.take() {
            Some(existing) if !existing.trim().is_empty() => {
                format!("{existing}\n\n{}", workflow.developer_instructions)
            }
            _ => workflow.developer_instructions.clone(),
        });
    }
    let task_name = turn
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root)
        .join(&task_name)
        .map_err(ThreadSpawnError::Preparation)?;
    // Fork: upstream applies the grant in `spawn`; here it narrows the inherited environments
    // first, so a worktree is made only from an environment the child is granted.
    let inherited_environments = match environment_ids {
        Some(ids) => {
            let selected = step_context
                .inherited_environments
                .select_for_child(&step_context.environment_names, &ids)
                .map_err(ThreadSpawnError::Preparation)?;
            config.spawn_environment_ids = Some(
                selected
                    .registrations()
                    .map(|state| state.selection().environment_id.clone())
                    .collect(),
            );
            selected
        }
        None => step_context.inherited_environments.clone(),
    };
    // Fork: resolve isolation after the role config file has shaped the child config, then
    // move the child into its own worktree before anything captures its cwd (spec UC1, UC2).
    // Fork: a read-only explorer gets a worktree only when the spawn asks for one explicitly
    // (explorer-and-questions spec, R9.1).
    let explorer = crate::agent::explorer_profile::skips_default_isolation(&turn.config, role_name);
    let isolation = match isolation {
        None if explorer => AgentIsolation::None,
        isolation => {
            resolve_isolation(isolation, &config).map_err(ThreadSpawnError::IsolationUnavailable)?
        }
    };
    let prepared_worktree = if isolation == AgentIsolation::Worktree {
        if !session.services.agent_control.supports_worktree_isolation() {
            return Err(ThreadSpawnError::IsolationUnavailable(
                "worktree isolation requires the local agent backend".to_string(),
            ));
        }
        let thread_id = session
            .services
            .local_agent_runtime
            .generate_child_thread_id(session.thread_id);
        // An explorer's worktree note judges the parent checkout by its read-only access and
        // gives no edit instructions (explorer-and-questions spec, R9.2, R9.3).
        let inherited = if explorer {
            crate::agent::explorer_profile::clamp_environment_snapshot(&inherited_environments)
        } else {
            inherited_environments.clone()
        };
        Some(
            prepare_agent_worktree(
                &session
                    .services
                    .local_agent_runtime
                    .worktrees
                    .creations(session.thread_id),
                thread_id,
                &inherited,
                &mut config,
                &task_name,
                explorer,
            )
            .await
            .map_err(ThreadSpawnError::IsolationUnavailable)?,
        )
    } else {
        None
    };
    let environments = prepared_worktree
        .as_ref()
        .map(|prepared| prepared.environments.clone())
        .unwrap_or(inherited_environments);
    let spawn_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
        parent_thread_id: session.thread_id,
        depth: next_thread_spawn_depth(&turn.session_source),
        agent_path: Some(task_name.clone()),
        agent_nickname: None,
        agent_role: prepared.role_name,
    });
    let multi_agent_v2_usage_hints = if matches!(fork_mode, Some(SpawnAgentForkMode::FullHistory))
        && turn.multi_agent_version.uses_v2_runtime()
    {
        let child_model_info = match config.model.as_deref() {
            Some(model) if model != turn.model_info().slug => Some(
                session
                    .services
                    .models_manager
                    .get_model_info(model, &config.to_models_manager_config())
                    .await,
            ),
            _ => None,
        };
        let child_multi_agent_messages = ResolvedMultiAgentMessages::for_roles(
            turn.multi_agent_version,
            Some(child_model_info.as_ref().unwrap_or(turn.model_info())),
        );
        Some(session_usage_hints(
            session,
            &config.multi_agent_v2,
            child_multi_agent_messages,
            !config.update_plan_enabled && config.model_catalog.is_none(),
            /*config_tools_enabled*/ false,
        ))
    } else {
        None
    };
    Ok((
        ChildSpawnSettings {
            config,
            source: spawn_source,
            options: SpawnAgentOptions {
                service_tier: prepared.service_tier,
                request_country: step_context.settings.request_country().clone(),
                fork_parent_spawn_call_id: fork_mode.as_ref().map(|_| call_id.to_string()),
                fork_mode,
                parent_thread_id: Some(session.thread_id),
                parent_turn_id: Some(turn.sub_id.clone()),
                root_turn_id: turn.turn_metadata_state.root_turn_id(),
                inherited_client_metadata: turn.turn_metadata_state.client_metadata_for_child(),
                turn_trigger: turn.turn_metadata_state.current_turn_trigger(),
                environments: Some(environments),
                disabled_plugin_ids: Some(turn.disabled_plugin_ids.clone()),
                multi_agent_v2_usage_hints,
                cyber_access_program: explicit_program_for_agent(turn),
                cyber_access_program_source: SpawnProgramSource::ParentTurn,
                worktree: prepared_worktree
                    .as_ref()
                    .map(PreparedAgentWorktree::spawn_worktree),
                workflow_child: workflow.map(|workflow| WorkflowChildSpawn {
                    final_output_json_schema: workflow.final_output_json_schema,
                }),
            },
        },
        task_name,
        prepared_worktree,
    ))
}
