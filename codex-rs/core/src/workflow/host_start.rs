//! Workflow runs that a host starts itself, without a turn of the root model
//! (`specs/claude-workflows-on-codex-2026-12-21.md`, UC4): `codex exec workflow`.

use std::path::PathBuf;

use codex_protocol::protocol::MultiAgentVersion;
use codex_protocol::turn_input::CyberAccessProgram;
use tokio_util::sync::CancellationToken;

use super::WORKFLOW_TURN_TRIGGER;
use super::resume::host_resume_source;
use super::resume::thread_runs_dir;
use super::run::CheckedScript;
use super::run::StartRunRequest;
use super::run::check_script;
use super::run::start_run;
use super::workflows_available;
use crate::codex_thread::CodexThread;
use crate::session::SessionSettingsUpdate;
use crate::session::new_submission_id;
use crate::session::session::Session;
use crate::session::turn_context::NewTurnContextOptions;
use crate::session::turn_context::TurnContext;

/// What a host runs. With `resume_from` everything left out comes from that run (R4.9).
#[derive(Clone, Debug, Default)]
pub struct HostWorkflowRequest {
    /// The text of the script; required without `resume_from`.
    pub script: Option<String>,
    /// JSON text, passed to the script byte for byte; without it `args` is undefined.
    pub args_json: Option<String>,
    pub budget_tokens: Option<u64>,
    /// The id of a run of any thread of this `CODEX_HOME`, whose process has stopped or which
    /// has finished.
    pub resume_from: Option<String>,
    /// The access program that the user chose for the thread, as a turn of its own would send
    /// it. The agents of the run inherit it.
    pub cyber_access_program: Option<CyberAccessProgram>,
}

/// A run started by [`CodexThread::start_workflow_run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostWorkflowRun {
    pub run_id: String,
    pub name: String,
    /// `$CODEX_HOME/workflows/<thread>/<run>`.
    pub run_dir: PathBuf,
}

impl CodexThread {
    /// Fork: step "Начать run без хода корня" of the spec (UC4.1, R4.2–R4.4): start a run on
    /// this idle thread as the `workflow` tool would, but with no turn, no approval question and
    /// no notification at its end, so the root model gets no request. The call is the approval:
    /// `workflows.require_approval` guards runs that the model decides to start (R4.3).
    ///
    /// The run is registered in the last step, after the last `await`: a caller that drops the
    /// future before it returns has started nothing.
    pub async fn start_workflow_run(
        &self,
        request: HostWorkflowRequest,
    ) -> Result<HostWorkflowRun, String> {
        let session = &self.session;
        // The model connection warmed up at the start of the thread waits for a first turn, and
        // it may send a request of its own.
        if let Some(prewarm) = session.take_session_startup_prewarm().await {
            prewarm.abort().await;
        }
        let turn_id = new_submission_id();
        let (turn, _) = session
            .new_turn_with_sub_id(
                turn_id.clone(),
                SessionSettingsUpdate::default(),
                NewTurnContextOptions {
                    cyber_access_program: request.cyber_access_program,
                    ..Default::default()
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        check_host_can_run(session, &turn)?;
        // The registration of a turn's task sets these; the agents of the run inherit them.
        turn.turn_metadata_state.set_root_turn_id(turn_id);
        turn.turn_metadata_state
            .set_turn_trigger(WORKFLOW_TURN_TRIGGER.to_string());

        let HostWorkflowRequest {
            mut script,
            mut args_json,
            mut budget_tokens,
            resume_from,
            cyber_access_program: _,
        } = request;
        let mut resume = None;
        if let Some(run_id) = resume_from {
            let source = host_resume_source(turn.config.codex_home.as_path(), &run_id).await?;
            if script.is_none() || args_json.is_none() {
                let (source_script, source_args) = source.files?;
                script.get_or_insert(source_script);
                args_json.get_or_insert(source_args);
            }
            budget_tokens = budget_tokens.or(source.budget_tokens);
            resume = Some(source.cache);
        }
        let script = script.ok_or("a script or a run to resume is required")?;
        let args_json = args_json.unwrap_or_else(|| "null".to_string());
        serde_json::from_str::<serde::de::IgnoredAny>(&args_json)
            .map_err(|error| format!("args are not JSON: {error}"))?;
        let CheckedScript { parsed, notes, .. } = check_script(session, &script, &args_json)
            .await
            .map_err(|refusal| refusal.to_string())?;

        let step_context = session
            .capture_step_context(turn, &CancellationToken::new())
            .await
            .map_err(|error| error.to_string())?;
        let run = start_run(
            session,
            &step_context,
            StartRunRequest {
                meta: parsed.meta,
                script,
                body: parsed.body,
                args_json,
                budget_tokens,
                resume,
                legacy: parsed.legacy,
                notes,
                notify_parent: false,
            },
        )?;
        Ok(HostWorkflowRun {
            run_dir: thread_runs_dir(&step_context.turn.config, session.thread_id).join(&run.id),
            run_id: run.id.clone(),
            name: run.meta.name.clone(),
        })
    }
}

/// R4.4: why this thread cannot run a workflow, checked before anything is read or started.
fn check_host_can_run(session: &Session, turn: &TurnContext) -> Result<(), String> {
    let config = &turn.config;
    if !config.features.enabled(codex_features::Feature::Workflows) {
        return Err(
            "workflows are disabled; enable them with `-c features.workflows=true`".to_string(),
        );
    }
    if config.ephemeral {
        return Err(
            "a workflow started by a host needs a thread that is saved to disk".to_string(),
        );
    }
    if turn.multi_agent_version != MultiAgentVersion::V2 {
        return Err(format!(
            "workflows need multi-agent version 2, which model {} does not select; enable it with `-c features.multi_agent_v2=true`",
            turn.model_info().slug
        ));
    }
    if !workflows_available(session) {
        return Err(
            "workflows need the Code Mode host, which this Codex cannot start; the `codex-code-mode-host` program must be installed beside `codex`"
                .to_string(),
        );
    }
    Ok(())
}
