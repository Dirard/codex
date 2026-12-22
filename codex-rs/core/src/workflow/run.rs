//! One workflow run: its state, its Code Mode cell and its lifecycle (UC2, UC5, UC7, UC9).

use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeSession;
use codex_code_mode::CodeModeSessionCellExecutionLimits;
use codex_code_mode::CodeModeSessionDelegate;
use codex_code_mode::CodeModeToolKind;
use codex_code_mode::ExecuteRequest;
use codex_code_mode::RuntimeResponse;
use codex_code_mode::ToolDefinition;
use codex_code_mode::WaitRequest;
use codex_protocol::ThreadId;
use codex_protocol::protocol::MultiAgentVersion;
use codex_tools::ToolName;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::truncate_text;
use codex_workflow::CachedAnswer;
use codex_workflow::HOST_TOOLS;
use codex_workflow::IsolatedAgent;
use codex_workflow::Journal;
use codex_workflow::JournalCache;
use codex_workflow::JournalEvent;
use codex_workflow::LEGACY_DIALECT_NOTE;
use codex_workflow::MAX_RESULT_BYTES;
use codex_workflow::ParsedScript;
use codex_workflow::RunSnapshot;
use codex_workflow::RunStatus;
use codex_workflow::RunTracker;
use codex_workflow::TokenCharge;
use codex_workflow::WorkflowMeta;
use codex_workflow::check_args_size;
use codex_workflow::display_error;
use codex_workflow::is_builtin_source;
use codex_workflow::parse_script;
use codex_workflow::render_notification;
use codex_workflow::validate_args;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use serde_json::json;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use super::delegate::WorkflowCellDelegate;
use super::gate::OrderedGate;
use super::now_ms;
use super::registry::WorkflowRegistry;
use crate::agent::api::AgentTarget;
use crate::config::WorkflowBudgetMode;
use crate::config::WorkflowStructuredOutput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;

/// How long one `execute` or `wait` observation of the cell lasts; the run loops on it.
const CELL_YIELD_TIME_MS: u64 = 30_000;
/// How long cancellation waits for in-flight calls to interrupt their agents.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// Limits of one run, resolved from `[workflows]` and the tool call (UC4, UC5).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RunLimits {
    pub(crate) max_concurrent_agents: usize,
    pub(crate) max_agents_per_run: usize,
    pub(crate) capacity_wait_ms: u64,
    pub(crate) budget_tokens: Option<u64>,
    pub(crate) notification_max_tokens: usize,
    pub(crate) max_heap_bytes: usize,
    pub(crate) budget_mode: WorkflowBudgetMode,
    /// R5.4: charged tokens above which running agents are interrupted; only in hard mode
    /// with a budget.
    pub(crate) hard_budget_threshold: Option<u64>,
    pub(crate) structured_output: WorkflowStructuredOutput,
}

/// A run's state shared by the run task, its cell delegate, tools and clients.
pub(crate) struct WorkflowRun {
    pub(crate) id: String,
    pub(crate) meta: WorkflowMeta,
    pub(crate) limits: RunLimits,
    pub(crate) parent_turn_id: String,
    tracker: Mutex<RunTracker>,
    revision: watch::Sender<u64>,
    updates: broadcast::Sender<String>,
    result_json: Mutex<Option<String>>,
    script_error: Mutex<Option<String>>,
    journal: Journal,
    pub(crate) gate: OrderedGate,
    /// Agents this run started: the run's own start limit (UC4, R4.2).
    started_agents: AtomicUsize,
    /// Cancels queued calls, running agents and the cell.
    cancel: CancellationToken,
    cancel_status: Mutex<Option<RunStatus>>,
    children: Mutex<HashMap<u64, ThreadId>>,
    key_ordinals: Mutex<HashMap<String, u64>>,
    /// Signalled when an agent of this run finishes, so capacity waits retry.
    pub(crate) capacity_freed: Notify,
    finished: watch::Sender<bool>,
    /// The script and args of a run whose journal lives in memory (R6.6), for `resume_from`
    /// without them (R6.3); a persistent run reads them from `script.js` and `args.json`.
    ephemeral_files: Option<(String, String)>,
    /// Answers of the run this one resumes (R6.3); dropped when the run finishes.
    resume_cache: Mutex<Option<JournalCache>>,
    /// R5.4: cancelled once a hard-mode run spends above its threshold.
    hard_budget: CancellationToken,
    /// R5.4: the threshold was crossed and logged; set once.
    hard_budget_hit: AtomicBool,
    /// R3.12: the provider refused native structured output during this run.
    native_schema_rejected: AtomicBool,
    /// Resume rule of `specs/claude-workflows-on-codex-2026-12-21.md` R3.1: a call that
    /// started an agent has ended.
    live_ended: AtomicBool,
    /// Lines [`Self::log_once`] has written.
    logged_once: Mutex<HashSet<String>>,
    /// The end of the run queues a notification that wakes the parent thread.
    notify_parent: bool,
}

/// Input of [`start_run`] after static validation.
pub(crate) struct StartRunRequest {
    pub(crate) meta: WorkflowMeta,
    pub(crate) script: String,
    pub(crate) body: String,
    pub(crate) args_json: String,
    pub(crate) budget_tokens: Option<u64>,
    /// The journal of the run that `resume_from` names (R6.3).
    pub(crate) resume: Option<JournalCache>,
    /// The script gets the globals of the legacy dialect
    /// (`specs/claude-workflows-on-codex-2026-12-21.md`, R1.1).
    pub(crate) legacy: bool,
    /// Lines the run log starts with, before anything the script writes.
    pub(crate) notes: Vec<String>,
    /// Tell the parent thread about the end of the run (UC7). A host that waits for the run
    /// itself turns it off: the notification would start a turn of the root model.
    pub(crate) notify_parent: bool,
}

/// A run of an earlier process rebuilt from its directory (R6.4, R6.7).
pub(crate) struct RestoredRun {
    pub(crate) id: String,
    pub(crate) meta: WorkflowMeta,
    pub(crate) tracker: RunTracker,
    pub(crate) journal: Journal,
    pub(crate) result_json: Option<String>,
}

/// Everything a [`WorkflowRun`] is built from.
struct RunParts {
    id: String,
    meta: WorkflowMeta,
    limits: RunLimits,
    parent_turn_id: String,
    tracker: RunTracker,
    updates: broadcast::Sender<String>,
    journal: Journal,
    ephemeral_files: Option<(String, String)>,
    resume: Option<JournalCache>,
    result_json: Option<String>,
    /// A terminal run of an earlier process: nothing to cancel or wait for.
    restored: bool,
    notify_parent: bool,
}

impl WorkflowRun {
    fn from_parts(parts: RunParts) -> Self {
        let RunParts {
            id,
            meta,
            limits,
            parent_turn_id,
            tracker,
            updates,
            journal,
            ephemeral_files,
            resume,
            result_json,
            restored,
            notify_parent,
        } = parts;
        let cancel = CancellationToken::new();
        if restored {
            cancel.cancel();
        }
        Self {
            id,
            meta,
            limits,
            parent_turn_id,
            revision: watch::channel(tracker.revision()).0,
            tracker: Mutex::new(tracker),
            updates,
            result_json: Mutex::new(result_json),
            script_error: Mutex::new(None),
            journal,
            gate: OrderedGate::new(limits.max_concurrent_agents),
            started_agents: AtomicUsize::new(0),
            cancel,
            cancel_status: Mutex::new(None),
            children: Mutex::new(HashMap::new()),
            key_ordinals: Mutex::new(HashMap::new()),
            capacity_freed: Notify::new(),
            finished: watch::channel(restored).0,
            ephemeral_files,
            resume_cache: Mutex::new(resume),
            hard_budget: CancellationToken::new(),
            hard_budget_hit: AtomicBool::new(false),
            native_schema_rejected: AtomicBool::new(false),
            live_ended: AtomicBool::new(false),
            logged_once: Mutex::new(HashSet::new()),
            notify_parent,
        }
    }

    pub(crate) fn status(&self) -> RunStatus {
        self.tracker().status()
    }

    fn tracker(&self) -> std::sync::MutexGuard<'_, RunTracker> {
        self.tracker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// UC8: the run snapshot; the per-call list only with `include_agents`.
    pub(crate) fn snapshot(&self, include_agents: bool) -> RunSnapshot {
        self.tracker().snapshot(include_agents)
    }

    /// `specs/fork-tool-guidance-2026-11-08.md` UC3, R3.1: record where the isolated agent
    /// of a call left its changes, for the notification and `workflow_status`.
    pub(crate) fn record_isolated_agent(&self, entry: IsolatedAgent) {
        self.tracker().isolated_agent(entry);
    }

    /// UC3, R3.1: every isolated agent of the run, in call order.
    pub(crate) fn isolated_agents(&self) -> Vec<IsolatedAgent> {
        self.tracker().isolated_agents()
    }

    pub(crate) fn subscribe_revision(&self) -> watch::Receiver<u64> {
        self.revision.subscribe()
    }

    /// Apply a change to the snapshot and publish the new revision, if the change made one.
    pub(crate) fn update<T>(&self, change: impl FnOnce(&mut RunTracker) -> T) -> T {
        let (value, before, after) = {
            let mut tracker = self.tracker();
            let before = tracker.revision();
            let value = change(&mut tracker);
            (value, before, tracker.revision())
        };
        if after != before {
            self.revision.send_replace(after);
            let _ = self.updates.send(self.id.clone());
        }
        value
    }

    /// UC6: append to the journal; failures are logged, the run goes on.
    pub(crate) fn journal(&self, event: JournalEvent) {
        if let Err(error) = self.journal.append(event) {
            warn!(run_id = %self.id, %error, "failed to append to the workflow journal");
        }
    }

    pub(crate) fn journal_dir(&self) -> Option<std::path::PathBuf> {
        self.journal.dir().map(std::path::Path::to_path_buf)
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(crate) fn cancellation(&self) -> &CancellationToken {
        &self.cancel
    }

    /// UC9: stop the run; the first requested status wins.
    pub(crate) fn cancel(&self, status: RunStatus) {
        {
            let mut cancel_status = self
                .cancel_status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cancel_status.is_none() && !self.status().is_terminal() {
                *cancel_status = Some(status);
            }
        }
        self.cancel.cancel();
    }

    /// The status a cancellation asked for, before the run settles.
    pub(crate) fn cancel_status(&self) -> Option<RunStatus> {
        *self
            .cancel_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The full result as JSON text.
    pub(crate) fn result_json(&self) -> Option<String> {
        self.result_json
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// UC5, R5.1: tokens charged to the run. The snapshot is the only count, so the budget,
    /// the hard threshold and every client see the same number.
    pub(crate) fn charged_tokens(&self) -> u64 {
        self.tracker().charged_tokens()
    }

    /// UC5: whether charged tokens reached the run's limit.
    pub(crate) fn budget_exhausted(&self) -> bool {
        self.limits
            .budget_tokens
            .is_some_and(|limit| self.charged_tokens() >= limit)
    }

    /// UC5, R5.1: charge one model response of the agent of call `seq` as it is recorded. A
    /// call that already settled its tokens takes no more: its agent's total holds the
    /// response (R5.1).
    pub(crate) fn charge_live(&self, seq: u64, tokens: TokenCharge) {
        if self.update(|tracker| tracker.agent_charged(seq, tokens)) {
            self.check_hard_budget();
        }
    }

    /// R5.1: settle the tokens of call `seq` from its agent's total usage, once; only what
    /// live charging did not count yet is added. Returns the call's tokens.
    pub(crate) fn settle_call_tokens(&self, seq: u64, total: TokenCharge) -> TokenCharge {
        let tokens = self.update(|tracker| tracker.settle_agent_tokens(seq, total));
        self.check_hard_budget();
        tokens
    }

    /// R5.4: in hard mode, stop running agents once the run spent above its threshold; the
    /// first call that sees it cancels and logs.
    fn check_hard_budget(&self) {
        let Some(threshold) = self.limits.hard_budget_threshold else {
            return;
        };
        let spent = self.charged_tokens();
        if spent > threshold && !self.hard_budget_hit.swap(true, Ordering::AcqRel) {
            self.hard_budget.cancel();
            self.log_line(&format!(
                "the run spent {spent} tokens, above its hard budget of {threshold}; running agents are interrupted"
            ));
        }
    }

    /// R5.4: cancelled once a hard-mode run exceeded its threshold.
    pub(crate) fn hard_budget(&self) -> &CancellationToken {
        &self.hard_budget
    }

    /// Record a line in the run log and the journal.
    pub(crate) fn log_line(&self, line: &str) {
        let message = self.update(|tracker| tracker.log(line));
        self.journal(JournalEvent::Log { message });
    }

    /// [`Self::log_line`], but only the first time the run logs `line`.
    pub(crate) fn log_once(&self, line: String) {
        let first = self
            .logged_once
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(line.clone());
        if first {
            self.log_line(&line);
        }
    }

    /// `specs/claude-workflows-on-codex-2026-12-21.md` R3.1: a call whose agent started has
    /// ended, so whatever the script does next may depend on what that agent changed.
    pub(crate) fn mark_live_ended(&self) {
        self.live_ended.store(true, Ordering::Release);
    }

    /// R6.3: the source answer of the call with `key` and `ordinal` and the source run's id,
    /// if this run resumes a run that answered it; the snapshot's resume counts follow. A
    /// `legacy` call may take its answer at any time, any other only until the first agent of
    /// this run ends ([`Self::mark_live_ended`]).
    pub(crate) fn take_cached(
        &self,
        key: &str,
        ordinal: u64,
        legacy: bool,
    ) -> Option<(CachedAnswer, String)> {
        if !legacy && self.live_ended.load(Ordering::Acquire) {
            return None;
        }
        let mut cache = self
            .resume_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cache = cache.as_mut()?;
        let answer = cache.take(key, ordinal)?;
        let stats = cache.stats();
        let from = stats.from.clone();
        self.update(|tracker| tracker.set_resume(stats));
        Some((answer, from))
    }

    /// R6.3, R6.6: a finished run keeps only what clients and `resume_from` read: its
    /// snapshot, result and journal. The resume cache and the call-key counts are dropped.
    fn release_finished_state(&self) {
        self.resume_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        std::mem::take(
            &mut *self
                .key_ordinals
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
    }

    /// R3.12: whether schema calls of this run put the schema in the task.
    pub(crate) fn schema_in_prompt(&self) -> bool {
        match self.limits.structured_output {
            WorkflowStructuredOutput::Prompt => true,
            WorkflowStructuredOutput::Native => false,
            WorkflowStructuredOutput::Auto => self.native_schema_rejected.load(Ordering::Acquire),
        }
    }

    /// R3.12: the provider refused native structured output; returns whether this is the
    /// first refusal of the run, which is then logged.
    pub(crate) fn reject_native_schema(&self) -> bool {
        let first = !self.native_schema_rejected.swap(true, Ordering::AcqRel);
        if first {
            self.log_line(
                "the model provider rejected native structured output; schema calls of this run now put the schema in the task",
            );
        }
        first
    }

    /// The script and args the run started with (R6.3): from the run directory of a
    /// persistent run, from memory for an ephemeral one.
    pub(crate) async fn script_and_args(&self) -> Result<(String, String), String> {
        if let Some((script, args_json)) = &self.ephemeral_files {
            return Ok((script.clone(), args_json.clone()));
        }
        let Some(dir) = self.journal_dir() else {
            return Err(format!(
                "workflow run `{}` kept no script to resume",
                self.id
            ));
        };
        tokio::task::spawn_blocking(move || codex_workflow::read_run_files(&dir))
            .await
            .map_err(|error| error.to_string())
            .and_then(|files| files.map_err(|error| error.to_string()))
            .map_err(|error| {
                format!(
                    "failed to read the script and args of workflow run `{}`: {error}",
                    self.id
                )
            })
    }

    /// Records of the run's journal (R6.3).
    pub(crate) fn journal_records(&self) -> std::io::Result<Vec<codex_workflow::JournalRecord>> {
        self.journal.records()
    }

    /// R6.4, R6.7: a terminal run of an earlier process, rebuilt from its journal. It has no
    /// cell; cancelling it returns its snapshot (R9.4).
    pub(crate) fn restored(run: RestoredRun, updates: broadcast::Sender<String>) -> Self {
        let limits = RunLimits {
            max_concurrent_agents: 1,
            max_agents_per_run: 0,
            capacity_wait_ms: 0,
            budget_tokens: run.tracker.snapshot(false).budget_tokens,
            notification_max_tokens: 0,
            max_heap_bytes: 0,
            budget_mode: WorkflowBudgetMode::Soft,
            hard_budget_threshold: None,
            structured_output: WorkflowStructuredOutput::Auto,
        };
        Self::from_parts(RunParts {
            id: run.id,
            meta: run.meta,
            limits,
            parent_turn_id: String::new(),
            tracker: run.tracker,
            updates,
            journal: run.journal,
            ephemeral_files: None,
            resume: None,
            result_json: run.result_json,
            restored: true,
            notify_parent: false,
        })
    }

    /// UC5, R5.1: `budget.used()` and `budget.remaining()` of the script.
    pub(crate) fn budget_json(&self) -> JsonValue {
        let used = self.charged_tokens();
        json!({
            "limit": self.limits.budget_tokens,
            "used": used,
            "remaining": self.limits.budget_tokens.map(|limit| limit.saturating_sub(used)),
        })
    }

    /// UC4, R4.2, R4.4: reserve one of the run's agent starts before a spawn; a spawned agent
    /// keeps it, a failed spawn returns it with [`Self::release_agent_start`].
    pub(crate) fn reserve_agent_start(&self) -> bool {
        self.started_agents
            .try_update(Ordering::AcqRel, Ordering::Acquire, |started| {
                (started < self.limits.max_agents_per_run).then_some(started + 1)
            })
            .is_ok()
    }

    /// Return a start reserved by a call that did not spawn.
    pub(crate) fn release_agent_start(&self) {
        let _ = self
            .started_agents
            .try_update(Ordering::AcqRel, Ordering::Acquire, |started| {
                Some(started.saturating_sub(1))
            });
    }

    /// UC6, R6.2: ordinal of a call among the run's calls with the same key.
    pub(crate) fn next_ordinal(&self, key: &str) -> u64 {
        let mut ordinals = self
            .key_ordinals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ordinal = ordinals.entry(key.to_string()).or_default();
        let current = *ordinal;
        *ordinal += 1;
        current
    }

    pub(crate) fn register_child(&self, seq: u64, thread_id: ThreadId) {
        self.children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(seq, thread_id);
    }

    pub(crate) fn remove_child(&self, seq: u64) {
        self.children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&seq);
        self.capacity_freed.notify_waiters();
    }

    fn live_children(&self) -> Vec<(u64, ThreadId)> {
        self.children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(seq, thread_id)| (*seq, *thread_id))
            .collect()
    }

    /// Wait until the run task finished and delivered its notification.
    pub(crate) async fn wait_finished(&self) {
        let mut finished = self.finished.subscribe();
        let _ = finished.wait_for(|finished| *finished).await;
    }

    /// UC2: record a `phase`, `log`, result or script error from the cell.
    pub(crate) fn record_event(&self, input: Option<JsonValue>) -> Result<JsonValue, String> {
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum CellEvent {
            Phase { seq: u64, title: String },
            Log { message: String },
            Result { value_json: String },
            Error { message: String },
        }
        let event: CellEvent = serde_json::from_value(input.unwrap_or(JsonValue::Null))
            .map_err(|error| format!("invalid workflow event: {error}"))?;
        match event {
            CellEvent::Phase { seq, title } => {
                let title = codex_workflow::truncate_chars(&title, 120);
                self.update(|tracker| tracker.set_phase(seq, &title));
                self.journal(JournalEvent::Phase { title });
            }
            CellEvent::Log { message } => {
                let message = self.update(|tracker| tracker.log(&message));
                self.journal(JournalEvent::Log { message });
            }
            CellEvent::Result { value_json } => {
                if value_json.len() > MAX_RESULT_BYTES {
                    *self
                        .script_error
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(format!(
                        "the workflow result has {} bytes of JSON; the limit is {MAX_RESULT_BYTES}",
                        value_json.len()
                    ));
                } else {
                    *self
                        .result_json
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(value_json);
                }
            }
            CellEvent::Error { message } => {
                *self
                    .script_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(display_error(&message));
            }
        }
        Ok(json!({}))
    }
}

/// Host tools of a workflow cell.
fn host_tool_definitions() -> Vec<ToolDefinition> {
    HOST_TOOLS
        .iter()
        .map(|name| ToolDefinition {
            name: (*name).to_string(),
            tool_name: ToolName::plain(*name),
            description: "Workflow host callback.".to_string(),
            kind: CodeModeToolKind::Function,
            signature: None,
            input_schema: None,
            input_schema_max_bytes: None,
            output_schema: None,
        })
        .collect()
}

/// UC1: register a run, persist its script and args and start it in the background.
pub(crate) fn start_run(
    session: &Arc<Session>,
    step_context: &Arc<StepContext>,
    request: StartRunRequest,
) -> Result<Arc<WorkflowRun>, String> {
    let registry = WorkflowRegistry::for_session(session);
    let config = &step_context.turn.config;
    let workflows = *config.workflows;
    let active = registry.active_run_ids();
    if active.len() >= workflows.max_active_runs {
        return Err(format!(
            "this thread already has {} active workflow runs ({}); wait for their notifications or cancel one with workflow_cancel",
            active.len(),
            active.join(", ")
        ));
    }
    let runs_dir =
        (!config.ephemeral).then(|| super::resume::thread_runs_dir(config, session.thread_id));
    // After a restart the registry is empty; an id must not reuse an earlier run's journal.
    let run_id =
        registry.allocate_id(|id| runs_dir.as_ref().is_some_and(|dir| dir.join(id).exists()));
    let journal = match &runs_dir {
        None => Journal::in_memory(),
        Some(dir) => Journal::create(
            dir.join(&run_id).as_path(),
            &request.script,
            &request.args_json,
        )
        .map_err(|error| format!("failed to create the workflow journal: {error}"))?,
    };
    let budget_tokens = request.budget_tokens.or(workflows.default_budget_tokens);
    let limits = RunLimits {
        max_concurrent_agents: workflows.max_concurrent_agents,
        max_agents_per_run: workflows.max_agents_per_run,
        capacity_wait_ms: workflows.capacity_wait_ms,
        budget_tokens,
        notification_max_tokens: workflows.notification_max_tokens,
        max_heap_bytes: workflows.max_heap_bytes,
        budget_mode: workflows.budget_mode,
        hard_budget_threshold: budget_tokens
            .filter(|_| workflows.budget_mode == WorkflowBudgetMode::Hard)
            .map(|budget| workflows.hard_budget_threshold(budget)),
        structured_output: workflows.structured_output,
    };
    let started_at_ms = now_ms();
    let mut tracker = RunTracker::new(
        run_id.clone(),
        request.meta.name.clone(),
        request.meta.description.clone(),
        &request.meta.phases,
        limits.budget_tokens,
        started_at_ms,
    );
    let resume_stats = request.resume.as_ref().map(JournalCache::stats);
    if let Some(stats) = &resume_stats {
        tracker.set_resume(stats.clone());
    }
    let ephemeral_files = journal
        .dir()
        .is_none()
        .then(|| (request.script.clone(), request.args_json.clone()));
    let run = Arc::new(WorkflowRun::from_parts(RunParts {
        id: run_id.clone(),
        meta: request.meta,
        limits,
        parent_turn_id: step_context.turn.sub_id.clone(),
        tracker,
        updates: registry.update_sender(),
        journal,
        ephemeral_files,
        resume: request.resume,
        result_json: None,
        restored: false,
        notify_parent: request.notify_parent,
    }));
    run.journal(JournalEvent::RunStarted {
        run_id: run_id.clone(),
        name: run.meta.name.clone(),
        script_sha256: codex_workflow::sha256_hex(request.script.as_bytes()),
        args_sha256: codex_workflow::sha256_hex(request.args_json.as_bytes()),
        parent_turn_id: run.parent_turn_id.clone(),
        resume_from: resume_stats.as_ref().map(|stats| stats.from.clone()),
        started_at_ms: Some(started_at_ms),
        budget_tokens: limits.budget_tokens,
        resume_source_results: resume_stats.as_ref().map(|stats| stats.source_results),
    });
    for note in &request.notes {
        run.log_line(note);
    }
    registry.insert(Arc::clone(&run));
    let _ = run.updates.send(run_id);
    // Builtin-workflows R4.1, R4.2: the frozen `engine` global, fixed at the run's start.
    let engine = codex_workflow::WorkflowEngineInfo {
        max_concurrent_agents: limits.max_concurrent_agents,
        max_agents_per_run: limits.max_agents_per_run,
        worktree_isolation: config
            .features
            .enabled(codex_features::Feature::AgentWorktreeIsolation),
        read_only_explorers: crate::agent::explorer_profile::enabled(config),
    };
    let source = codex_workflow::build_cell_source(
        &request.body,
        &request.args_json,
        limits.budget_tokens,
        &engine,
        request.legacy,
    );
    tokio::spawn(run_main(
        Arc::clone(session),
        Arc::clone(step_context),
        Arc::clone(&run),
        source,
    ));
    Ok(run)
}

enum CellEnd {
    Completed { error_text: Option<String> },
    Terminated,
}

/// UC2: run the cell on the run's own delegate until it ends, then settle the run and
/// notify the parent (UC7).
async fn run_main(
    session: Arc<Session>,
    step_context: Arc<StepContext>,
    run: Arc<WorkflowRun>,
    source: String,
) {
    let outcome = execute_cell(&session, &step_context, &run, source).await;
    // Calls the script left running end with its cell.
    run.cancel.cancel();
    interrupt_children(&session, &run).await;
    let script_error = run
        .script_error
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let (status, error) = match (run.cancel_status(), outcome) {
        (Some(status), _) => (status, None),
        (None, Err(error)) => (RunStatus::Failed, Some(error)),
        (None, Ok(_)) if script_error.is_some() => (RunStatus::Failed, script_error),
        (
            None,
            Ok(CellEnd::Completed {
                error_text: Some(error),
            }),
        ) => (RunStatus::Failed, Some(display_error(&error))),
        (None, Ok(CellEnd::Completed { error_text: None })) if run.result_json().is_some() => {
            (RunStatus::Completed, None)
        }
        (None, Ok(_)) => (
            RunStatus::Failed,
            Some("the workflow cell ended without a result".to_string()),
        ),
    };
    finish_run(&session, &run, status, error).await;
}

async fn execute_cell(
    session: &Arc<Session>,
    step_context: &Arc<StepContext>,
    run: &Arc<WorkflowRun>,
    source: String,
) -> Result<CellEnd, String> {
    let provider = session.services.code_mode_service.session_provider();
    let code_mode = provider
        .create_session_with_limits(CodeModeSessionCellExecutionLimits {
            max_yield_time_ms: None,
            max_heap_size_bytes: Some(run.limits.max_heap_bytes),
        })
        .await
        .map_err(|error| format!("failed to start the workflow cell: {error}"))?;
    let result = drive_cell(session, step_context, run, code_mode.as_ref(), source).await;
    if let Err(error) = code_mode.shutdown().await {
        warn!(run_id = %run.id, %error, "failed to shut down the workflow cell session");
    }
    result
}

/// A script that may start a run, and what the log of the run says about it first.
pub(crate) struct CheckedScript {
    pub(crate) parsed: ParsedScript,
    /// For [`StartRunRequest::notes`]: the legacy dialect and a replaced `meta.name`
    /// (`specs/claude-workflows-on-codex-2026-12-21.md`, R1.4, R1.11).
    pub(crate) notes: Vec<String>,
    /// [`LEGACY_DIALECT_NOTE`] for a legacy script; `None` for a built-in one, whose dialect
    /// is not its reader's concern.
    pub(crate) dialect: Option<&'static str>,
}

/// Why [`check_script`] refused a script; no run was created.
#[derive(Debug)]
pub(crate) enum ScriptRefusal {
    Static(codex_workflow::ScriptError),
    /// The args do not match `meta.args`; the text ends with their usage.
    Args(String),
    Syntax(String),
}

impl fmt::Display for ScriptRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Static(error) => write!(formatter, "{error}"),
            Self::Args(error) => formatter.write_str(error),
            Self::Syntax(error) => write!(formatter, "the script does not compile: {error}"),
        }
    }
}

/// UC1: every check of a script and its args before a run, for the `workflow` tool and for a
/// host that starts a run itself. The checks that need no cell come first.
pub(crate) async fn check_script(
    session: &Session,
    script: &str,
    args_json: &str,
) -> Result<CheckedScript, ScriptRefusal> {
    check_args_size(args_json).map_err(ScriptRefusal::Static)?;
    let parsed = parse_script(script).map_err(ScriptRefusal::Static)?;
    // Builtin-workflows R3.2: args that do not match `meta.args` are answered with the usage.
    validate_args(&parsed.meta, args_json).map_err(ScriptRefusal::Args)?;
    // N5: a script that does not compile creates no run and no journal.
    check_script_syntax(session, &parsed.body)
        .await
        .map_err(ScriptRefusal::Syntax)?;
    let dialect = (parsed.legacy && !is_builtin_source(script)).then_some(LEGACY_DIALECT_NOTE);
    let notes = dialect
        .map(str::to_string)
        .into_iter()
        .chain(renamed_note(&parsed))
        .collect();
    Ok(CheckedScript {
        parsed,
        notes,
        dialect,
    })
}

/// `specs/claude-workflows-on-codex-2026-12-21.md` R1.4: the log line of a script whose
/// `meta.name` had to be changed.
pub(crate) fn renamed_note(parsed: &ParsedScript) -> Option<String> {
    parsed
        .source_name
        .as_ref()
        .map(|source_name| format!("meta.name {source_name:?} runs as {}", parsed.meta.name))
}

/// How long the syntax check of a script may take.
const SYNTAX_CHECK_YIELD_MS: u64 = 30_000;

/// The syntax check after `const body = <the script body>;`: compiles the body as the strict
/// body of an async function and, for a `SyntaxError`, throws its message with the line.
///
/// R8/K3 (live recheck 3 and its review): the `AsyncFunction` constructor closes the body with
/// its own `}`, so a prefix cut inside an open block, call or bracket was closed by that `}`
/// and failed with the same message as a real stray token — the binary search then landed on
/// the line that opened the block instead of the line of the error. Each prefix is now checked
/// with a trailing unterminated comment (`"\n/*"`): the comment swallows the wrapper's `}`, so
/// the prefix fails with the target message only when the error lies inside the prefix itself,
/// which makes the search monotone and lands on the real line. When the whole body with that
/// comment fails with a different message than the body alone, the body's own error was the
/// wrapper's `}` meeting an unclosed construct, so the script is unclosed and no line is named.
const SYNTAX_CHECK_SOURCE: &str = r#"(() => {
  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
  const failure = (text) => {
    try {
      new AsyncFunction(`"use strict";${text}\n`);
      return null;
    } catch (error) {
      return error instanceof SyntaxError ? String(error.message) : null;
    }
  };
  const message = failure(body);
  if (message === null) {
    return;
  }
  const unclosed = "a block, call or bracket is not closed before the end of the script";
  if (message === "Unexpected end of input" || failure(body + "\n/*") !== message) {
    throw `SyntaxError: ${unclosed}`;
  }
  const lines = body.split("\n");
  let low = 1;
  let high = lines.length;
  while (low < high) {
    const middle = Math.floor((low + high) / 2);
    if (failure(lines.slice(0, middle).join("\n") + "\n/*") === message) {
      high = middle;
    } else {
      low = middle + 1;
    }
  }
  throw `SyntaxError: ${message} (line ${low})`;
})();
"#;

/// N5 (live recheck 2026-10-27): compiles a validated script body in a Code Mode session of
/// its own before a run is registered, so a syntax error answers the `workflow` call instead
/// of a failed run's notification. Only a `SyntaxError` is returned: a check that cannot run
/// leaves the run to report it.
///
/// F4: the body is compiled, never run. The `AsyncFunction` constructor parses it as the
/// strict body of an async function, which is what the run's cell wraps it in
/// (`async function __wf_main()` in a module): the body cannot close that function and leave
/// code at the top level, so a stray `}` is a `SyntaxError` here as it is in the cell.
///
/// R6 (live recheck 2 2026-10-27): V8 gives the message of a `SyntaxError` without its place,
/// so the check names the line itself: the first line whose prefix of the script fails with
/// the same message. The body keeps the lines of the script, so the number is the script's.
/// R8/K3 (live recheck 3): each prefix is probed with a trailing unterminated comment so an
/// open block is not closed by the wrapper and the search lands on the real line; an unclosed
/// script names no line but says a block, call or bracket is not closed.
async fn check_script_syntax(session: &Session, body: &str) -> Result<(), String> {
    let body = serde_json::to_string(body)
        .map_err(|error| format!("the script cannot be checked: {error}"))?;
    let provider = session.services.code_mode_service.session_provider();
    let code_mode = match provider.create_session().await {
        Ok(code_mode) => code_mode,
        Err(error) => {
            warn!(%error, "cannot start the workflow syntax check");
            return Ok(());
        }
    };
    let request = ExecuteRequest {
        tool_call_id: "workflow-syntax-check".to_string(),
        enabled_tools: Vec::new(),
        namespace_instructions: Default::default(),
        source: format!("const body = {body};\n{SYNTAX_CHECK_SOURCE}"),
        yield_time_ms: Some(SYNTAX_CHECK_YIELD_MS),
        max_output_tokens: Some(1_000),
    };
    let delegate: Arc<dyn CodeModeSessionDelegate> =
        Arc::new(codex_code_mode::NoopCodeModeSessionDelegate);
    let response = match code_mode.execute(request, delegate, /*preempt*/ None).await {
        Ok(started) => started.initial_response().await,
        Err(error) => Err(error),
    };
    if let Err(error) = code_mode.shutdown().await {
        warn!(%error, "failed to shut down the workflow syntax check");
    }
    match response {
        Ok(RuntimeResponse::Result {
            error_text: Some(error),
            ..
        }) if error.contains("SyntaxError") => Err(display_error(error.trim())),
        Ok(_) => Ok(()),
        Err(error) => {
            warn!(%error, "the workflow syntax check did not run");
            Ok(())
        }
    }
}

async fn drive_cell(
    session: &Arc<Session>,
    step_context: &Arc<StepContext>,
    run: &Arc<WorkflowRun>,
    code_mode: &dyn CodeModeSession,
    source: String,
) -> Result<CellEnd, String> {
    let delegate: Arc<dyn CodeModeSessionDelegate> = Arc::new(WorkflowCellDelegate::new(
        Arc::clone(session),
        Arc::clone(step_context),
        Arc::clone(run),
    ));
    let request = ExecuteRequest {
        tool_call_id: format!("workflow-{}", run.id),
        enabled_tools: host_tool_definitions(),
        namespace_instructions: Default::default(),
        source,
        yield_time_ms: Some(CELL_YIELD_TIME_MS),
        max_output_tokens: Some(1_000),
    };
    let started = code_mode
        .execute(request, delegate, /*preempt*/ None)
        .await
        .map_err(|error| format!("failed to start the workflow cell: {error}"))?;
    let cell_id = started.cell_id.clone();
    // Dropping the first response abandons the cell and drops its calls, so it lives until a
    // cancelled run has let them interrupt their agents and record themselves.
    let first_response = started.initial_response();
    tokio::pin!(first_response);
    let mut response = tokio::select! {
        response = &mut first_response => response?,
        _ = run.cancel.cancelled() => return terminate_cell(session, run, code_mode, cell_id).await,
    };
    loop {
        match response {
            RuntimeResponse::Yielded { .. } => {
                let wait = code_mode.wait(
                    WaitRequest {
                        cell_id: cell_id.clone(),
                        yield_time_ms: CELL_YIELD_TIME_MS,
                        max_output_tokens: None,
                    },
                    /*preempt*/ None,
                );
                response = tokio::select! {
                    outcome = wait => RuntimeResponse::from(outcome?),
                    _ = run.cancel.cancelled() => {
                        return terminate_cell(session, run, code_mode, cell_id).await;
                    }
                };
            }
            RuntimeResponse::Terminated { .. } => return Ok(CellEnd::Terminated),
            RuntimeResponse::Result { error_text, .. } => {
                return Ok(CellEnd::Completed { error_text });
            }
        }
    }
}

/// UC9: let in-flight calls interrupt their agents, then stop the cell.
async fn terminate_cell(
    session: &Arc<Session>,
    run: &Arc<WorkflowRun>,
    code_mode: &dyn CodeModeSession,
    cell_id: CellId,
) -> Result<CellEnd, String> {
    let deadline = tokio::time::Instant::now() + CANCEL_GRACE;
    while !run.live_children().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    interrupt_children(session, run).await;
    if let Err(error) = code_mode.terminate(cell_id.into()).await {
        warn!(run_id = %run.id, %error, "failed to terminate the workflow cell");
    }
    // The end of the cell dropped the calls that were still making their worktrees. A host may
    // exit once the run is over, and its shutdown has less time than a large checkout takes.
    session
        .services
        .local_agent_runtime
        .worktrees
        .wait_for_creations(session.thread_id)
        .await;
    Ok(CellEnd::Terminated)
}

/// Interrupt agents whose calls did not settle, and record those calls as null.
async fn interrupt_children(session: &Arc<Session>, run: &Arc<WorkflowRun>) {
    for (seq, thread_id) in run.live_children() {
        if let Err(error) = session
            .services
            .agent_control
            .interrupt(
                session.thread_id,
                AgentTarget::Id(thread_id),
                MultiAgentVersion::V2,
            )
            .await
        {
            warn!(run_id = %run.id, %thread_id, %error, "failed to interrupt a workflow agent");
        }
        session
            .services
            .local_agent_runtime
            .workflow_children()
            .finish_call_for_thread(thread_id);
        run.remove_child(seq);
    }
    let reason = match run.cancel_status() {
        Some(RunStatus::Interrupted) => codex_workflow::null_reason::INTERRUPTED,
        _ => codex_workflow::null_reason::CANCELLED,
    };
    run.update(|tracker| tracker.settle_open_calls(reason));
}

/// UC7: settle the snapshot and journal, then deliver one notification to the parent, unless
/// the run was started without one.
async fn finish_run(
    session: &Arc<Session>,
    run: &Arc<WorkflowRun>,
    status: RunStatus,
    error: Option<String>,
) {
    let result_json = run.result_json();
    let preview = result_json.as_ref().map(|json| {
        truncate_text(
            json,
            TruncationPolicy::Tokens(run.limits.notification_max_tokens),
        )
    });
    let error = error.map(|error| truncate_text(&error, TruncationPolicy::Tokens(1_000)));
    let finished_at = now_ms();
    run.update(|tracker| tracker.finish(status, finished_at, preview.clone(), error.clone()));
    let snapshot = run.snapshot(/*include_agents*/ false);
    run.journal(JournalEvent::RunFinished {
        status: status.as_str().to_string(),
        result_bytes: result_json.as_ref().map_or(0, String::len),
        tokens: TokenCharge {
            charged: snapshot.charged_tokens,
            cached: snapshot.cached_tokens,
        },
        error,
        finished_at_ms: Some(finished_at),
    });
    // R6.1, R6.7: keep the result next to the journal for runs rebuilt from disk. It is
    // written after `run_finished` and replaces the file whole, so a crash leaves either no
    // result or a whole one, never a result of a run the next load marks interrupted.
    if let Some(result) = &result_json
        && let Err(error) = run.journal.write_result(result)
    {
        warn!(run_id = %run.id, %error, "failed to persist the workflow result");
    }
    // R6.8: index the finished run, so a later process lists it without reading its journal.
    if let Some(thread_dir) = run
        .journal_dir()
        .as_deref()
        .and_then(std::path::Path::parent)
        && let Err(error) = codex_workflow::append_index(thread_dir, &snapshot)
    {
        warn!(run_id = %run.id, %error, "failed to index the finished workflow run");
    }
    run.release_finished_state();
    // R8.5: runs by status, duration and charged tokens.
    if let Some(metrics) = codex_otel::global() {
        let tags = [("status", status.as_str())];
        let _ = metrics.counter("codex.workflow.runs", /*inc*/ 1, &tags);
        let _ = metrics.histogram(
            "codex.workflow.run_duration_ms",
            i64::try_from(snapshot.duration_ms(finished_at)).unwrap_or(i64::MAX),
            &tags,
        );
        let _ = metrics.histogram(
            "codex.workflow.charged_tokens",
            i64::try_from(snapshot.charged_tokens).unwrap_or(i64::MAX),
            &tags,
        );
    }
    if run.notify_parent {
        // `specs/fork-tool-guidance-2026-11-08.md` UC3, R3.1: every isolated agent and its target.
        let text = render_notification(
            &snapshot,
            &run.isolated_agents(),
            preview.as_deref(),
            finished_at,
        );
        session.deliver_workflow_notification(text).await;
    }
    run.finished.send_replace(true);
}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
