//! Fork: local compaction requests carry the step's tools for prompt-cache parity
//! (docs/fork/02-compaction-context.md F7), and a prepared compaction window renders its
//! canonical context once (F1, `compact_remote_v2_installation.rs`). A local replacement carries
//! the steps and the note of `compact_continuation_fork.rs` and is measured like a remote one.

use std::sync::Arc;

use super::COMPACT_USER_MESSAGE_MAX_TOKENS;
use super::assemble_compaction_history;
use super::build_compacted_history_with_limit;
use super::run_compact_task_inner_impl;
use crate::client::ModelClientSession;
use crate::compact_continuation_fork::CarryoverBudget;
use crate::compact_continuation_fork::Continuation;
use crate::compact_continuation_fork::is_checkpoint;
use crate::compact_model_fallback::record_model_fallback;
use crate::compact_model_fallback::should_retry_with_current_model;
use crate::compact_pending_input::insert_summary;
use crate::compact_pending_input::is_retained_pending_mail;
use crate::compact_pending_input::pending_mail_sequence;
use crate::compact_remote_v2::CandidateHeadroom;
use crate::compact_remote_v2::RetainedImageBudget;
use crate::compact_remote_v2::is_retained_for_remote_compaction_v2;
use crate::compact_remote_v2::select_kept_messages;
use crate::compact_remote_v2::truncate_retained_messages_for_remote_compaction;
use crate::context::CompactionSummary;
use crate::context::ContextualUserFragment;
use crate::context::world_state::ActiveInputContext;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::context::world_state::split_prefix_updates;
use crate::context_manager::ContextManager;
use crate::context_manager::estimate_item_token_count_with_audio;
use crate::context_manager::updates::merge_world_state_updates;
use crate::hook_runtime::sampling::SamplingRequest;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::state::AutoCompactWindowIds;
use crate::stream_events_utils::last_assistant_message_from_item;
use codex_analytics::CompactionPhase;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_model_provider::RemoteCompactionSupport;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_tools::ToolSpec;
use codex_user_input::LocalImagePreparation;
use codex_user_input::ResolvedUserInput;

/// Sent only on the single retry after a local compaction response called a tool or, with
/// `compaction_continuation`, wrote no visible text. The bundled
/// compaction prompt (`prompts/templates/compact/prompt.md`) already forbids tool calls, because
/// local compaction requests carry the step's tools (`specs/fork-tool-guidance-2026-11-08.md`
/// UC4, R4.4); a custom `compact_prompt` keeps its own text, and this reminder covers both.
const LOCAL_COMPACTION_SUMMARY_REMINDER: &str =
    "Reply with the handoff summary as plain text. Do not call tools.";
/// A terminal, non-network failure once the corrective retry called a tool again.
const LOCAL_COMPACTION_TOOL_CALL_ERROR: &str = "Context compaction failed: the model called a \
     tool instead of writing a summary, even after a reminder. The conversation history was \
     left unchanged.";
/// The same failure once the retry wrote nothing visible.
const LOCAL_COMPACTION_EMPTY_SUMMARY_ERROR: &str = "Context compaction failed: the model did not \
     write a summary, even after a reminder. The conversation history was left unchanged.";

/// The prefix and ordinary context of a compaction replacement, rendered for `window_ids`
/// when the window was prepared ahead of the candidate, else as upstream renders it.
pub(crate) async fn build_compaction_context_for_window(
    sess: &Session,
    step_context: &StepContext,
    world_state: &WorldState,
    window_ids: Option<AutoCompactWindowIds>,
) -> (Vec<ResponseItem>, Vec<ResponseItem>, WorldStateSnapshot) {
    let (updates, snapshot) = match window_ids {
        Some(ids) => {
            sess.build_initial_context_with_world_state_for_window(step_context, world_state, ids)
                .await
        }
        None => {
            sess.build_initial_context_with_world_state(step_context, world_state)
                .await
        }
    };
    let (prefix, context) = split_prefix_updates(updates);
    (prefix, merge_world_state_updates(context), snapshot)
}

/// Tools are sent for prompt-cache parity, but a request whose input already declares them
/// (Responses Lite, Bedrock, GCP) sends only the hosted web search, exactly like the ordinary
/// request in that window. Decided per attempt: trimming may drop the declaration from the input.
pub(super) fn prompt_tools(
    step_context: &StepContext,
    turn_input: &[ResponseItem],
) -> Arc<[ToolSpec]> {
    let tools = step_context.tool_router.model_visible_specs();
    if step_context.incremental_tools_feature().is_some()
        && turn_input
            .iter()
            .any(|item| matches!(item, ResponseItem::AdditionalTools { .. }))
    {
        tools
            .iter()
            .filter(|tool| matches!(tool, ToolSpec::WebSearch { .. }))
            .cloned()
            .collect()
    } else {
        tools
    }
}

/// Why a completed local compaction response is no summary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MissingSummary {
    ToolCall,
    /// Only reasoning, or nothing at all.
    NoText,
}

impl MissingSummary {
    /// Checked before the response is recorded: afterwards the last assistant reply in history
    /// would pass for the summary. `reject_empty` is off without `compaction_continuation`,
    /// where upstream's tests expect an empty response to be installed.
    pub(super) fn of_response(output: &[ResponseItem], reject_empty: bool) -> Option<Self> {
        if tool_call_without_summary(output) {
            return Some(Self::ToolCall);
        }
        let has_text = || {
            output.iter().any(|item| {
                last_assistant_message_from_item(item, /*plan_mode*/ false).is_some()
            })
        };
        (reject_empty && !has_text()).then_some(Self::NoText)
    }

    fn error_message(self) -> &'static str {
        match self {
            Self::ToolCall => LOCAL_COMPACTION_TOOL_CALL_ERROR,
            Self::NoText => LOCAL_COMPACTION_EMPTY_SUMMARY_ERROR,
        }
    }
}

/// A tool call was never run; asks once more, explicitly, instead of installing an earlier
/// assistant reply as the summary. A second response without a summary fails the compaction.
pub(super) fn remind_once(
    missing: MissingSummary,
    summary_reminder_sent: &mut bool,
    history: &mut ContextManager,
    step_context: &StepContext,
) -> CodexResult<()> {
    if *summary_reminder_sent {
        return Err(CodexErr::InvalidRequest(
            missing.error_message().to_string(),
        ));
    }
    *summary_reminder_sent = true;
    let (reminder, _) = ResolvedUserInput::into_message(
        &[ResolvedUserInput::text(
            LOCAL_COMPACTION_SUMMARY_REMINDER.to_string(),
        )],
        LocalImagePreparation::Process,
    );
    history.record_items(&[reminder.into()], step_context.output_truncation());
    Ok(())
}

/// What the attempts of one local compaction share.
pub(super) struct SharedAttempt<'a> {
    pub(super) request: SamplingRequest,
    /// The turn's own connection for an automatic compaction: a websocket already holds the
    /// history there, and only the request for the summary is sent.
    pub(super) client_session: &'a mut ModelClientSession,
    pub(super) item: TurnItem,
    pub(super) started: bool,
}

/// Compaction-continuation R5.8: a compaction that a model switch causes asks the previous model
/// first, and the current one when that fails, as a remote compaction does. Without the second
/// request a session whose previous model is gone could never take another turn: the switch is
/// recorded only after the compaction.
pub(super) async fn run_with_model_fallback(
    sess: &Arc<Session>,
    step_context: Arc<StepContext>,
    replacement_step_context: Arc<StepContext>,
    client_session: &mut ModelClientSession,
    world_state: Arc<WorldState>,
    compaction_metadata: CompactionTurnMetadata,
) -> CodexResult<String> {
    let mut shared = SharedAttempt {
        request: SamplingRequest::new(codex_hooks::SamplingKind::ForegroundCompaction),
        client_session,
        item: TurnItem::ContextCompaction(ContextCompactionItem::new()),
        started: false,
    };
    let previous = Arc::clone(&step_context.turn);
    let result = run_compact_task_inner_impl(
        Arc::clone(sess),
        step_context,
        Arc::clone(&replacement_step_context),
        Arc::clone(&world_state),
        compaction_metadata,
        &mut shared,
    )
    .await;
    let error = match result {
        Ok(summary) => return Ok(summary),
        Err(error) => error,
    };
    let current = Arc::clone(&replacement_step_context.turn);
    if !should_retry_with_current_model(&error, &previous, &current) {
        return Err(error);
    }
    sess.set_last_known_step_context(&replacement_step_context)
        .await;
    let fallback = run_compact_task_inner_impl(
        Arc::clone(sess),
        Arc::clone(&replacement_step_context),
        replacement_step_context,
        world_state,
        compaction_metadata,
        &mut shared,
    )
    .await;
    record_model_fallback(
        &sess.services.session_telemetry,
        previous.model_info().slug.as_str(),
        current.model_info().slug.as_str(),
        compaction_metadata.reason(),
        compaction_metadata.implementation(),
        fallback.as_ref().err(),
    );
    match fallback {
        Err(fallback_error)
            if !crate::tasks::ends_turn_as_interrupted(&fallback_error)
                && !crate::responses_retry::is_terminal_sampling_outcome(&fallback_error) =>
        {
            Err(error)
        }
        fallback => fallback,
    }
}

/// Compaction-continuation UC5: how this turn compacts. With `local_compaction` the model writes
/// the summary itself for every provider; without it, and in a review session, the provider
/// decides, as upstream does.
pub(crate) fn remote_compaction(turn_context: &TurnContext) -> RemoteCompactionSupport {
    if turn_context
        .config
        .features
        .enabled(Feature::LocalCompaction)
        && !crate::guardian::is_basic_session_source(&turn_context.session_source)
    {
        return RemoteCompactionSupport::Unsupported;
    }
    turn_context.provider.capabilities().remote_compaction
}

/// Makes room for a compaction request that is too long for the model. The oldest item goes
/// first, but an earlier summary stays while anything else can go: nothing else in the window
/// holds what it says. The last `requests` items ask for the new summary.
pub(super) fn remove_oldest_item(history: &mut ContextManager, requests: usize) {
    let removable = history.raw_items().len().saturating_sub(requests);
    let position = history
        .raw_items()
        .take(removable)
        .position(|item| !is_checkpoint(item))
        .unwrap_or(0);
    history.remove_item_at(position);
}

/// A local replacement with the window it was rendered for, which is current by now.
pub(super) struct LocalReplacement {
    pub(super) items: Vec<ResponseItemEnvelope>,
    pub(super) world_state_baseline: WorldStateSnapshot,
    pub(super) window_number: u64,
    pub(super) window_ids: AutoCompactWindowIds,
}

/// Builds the replacement of a local compaction and advances to its window. With
/// `compaction_continuation` it keeps the messages a remote one keeps, images included. The
/// latest steps and a note follow the summary, and the candidate is rebuilt with less until it
/// leaves the headroom of F1 and room for the input that waits for it, without another request.
/// Unlike a remote one it is installed even when the summary alone misses that headroom: the
/// local path has no error for it.
///
/// `live_history` holds the response of the compaction; `compactor_input` is the input of its
/// last request.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_local_replacement(
    sess: &Session,
    turn_context: &TurnContext,
    replacement_step_context: &StepContext,
    world_state: &WorldState,
    phase: CompactionPhase,
    live_history: &ContextManager,
    compactor_input: &ContextManager,
    summary_text: &str,
) -> CodexResult<LocalReplacement> {
    let live_items = live_history.annotated_items();
    let active = ActiveInputContext::from_history(live_history);
    let pending_mail = pending_mail_sequence(compactor_input.annotated_items());
    let quote_guardian_replies = sess.services.model_client.quotes_guardian_replies();
    let is_kept_message = |envelope: &ResponseItemEnvelope| {
        is_retained_for_remote_compaction_v2(
            envelope,
            &turn_context.config.features,
            quote_guardian_replies,
        ) || pending_mail.is_some_and(|first| is_retained_pending_mail(envelope, first))
    };
    let kept_elsewhere = |envelope: &ResponseItemEnvelope| {
        envelope.is_always_retained() || active.contains(envelope) || is_kept_message(envelope)
    };
    let continuation = Continuation::new(
        sess,
        turn_context,
        phase,
        live_items,
        /*steps_end*/ live_items.len(),
    );
    let headroom = CandidateHeadroom::new(sess, replacement_step_context).await;
    let mut budget = match &continuation {
        Some(_) => CarryoverBudget::local(headroom.limit()),
        None => CarryoverBudget::messages_only(COMPACT_USER_MESSAGE_MAX_TOKENS),
    };
    let window = sess.prepare_auto_compact_window().await;
    let (prefix, context, world_state_baseline) = build_compaction_context_for_window(
        sess,
        replacement_step_context,
        world_state,
        Some(window.ids.clone()),
    )
    .await;
    let mut summary = ResponseItemEnvelope::new(ContextualUserFragment::into(
        CompactionSummary::new(summary_text.to_string()),
    ));
    summary.set_turn_id_if_missing(&turn_context.sub_id);
    let image_budget = RetainedImageBudget::of_session(sess);
    let mut attempts = 0;
    let items = loop {
        let steps = continuation
            .as_ref()
            .map(|continuation| continuation.steps(budget, kept_elsewhere))
            .unwrap_or_default();
        let Some(continuation) = &continuation else {
            let retained = retained_history(
                &active,
                live_history,
                compactor_input,
                summary_text,
                &turn_context.sub_id,
                budget.messages(steps.tokens),
            )?;
            break assemble_compaction_history(retained, prefix, context);
        };
        let kept = select_kept_messages(
            &active,
            live_items,
            is_kept_message,
            budget.messages(steps.tokens),
            image_budget,
            &live_history.file_audio_durations,
        );
        let retained =
            continuation.place_checkpoint(insert_summary(kept, summary.clone(), pending_mail));
        let carried_tokens = retained
            .iter()
            .filter(|envelope| !is_checkpoint(&envelope.item) && !active.contains(envelope))
            .map(|envelope| {
                estimate_item_token_count_with_audio(
                    &envelope.item,
                    &live_history.file_audio_durations,
                )
            })
            .filter_map(|tokens| usize::try_from(tokens).ok())
            .sum::<usize>()
            .saturating_add(steps.tokens);
        let candidate = continuation.complete(
            assemble_compaction_history(retained, prefix.clone(), context.clone()),
            &steps,
        );
        let overflow = headroom.overflow(
            &candidate,
            continuation.waiting_input_tokens,
            carried_tokens,
        );
        if overflow == 0 || budget.total == 0 {
            break candidate;
        }
        attempts += 1;
        budget.shrink(attempts, carried_tokens, overflow);
    };
    let (window_number, window_ids) = (window.window_number, window.ids.clone());
    if !sess.commit_prepared_auto_compact_window(window).await {
        return Err(CodexErr::Fatal(
            "auto-compact window changed while building the local replacement".to_string(),
        ));
    }
    Ok(LocalReplacement {
        items,
        world_state_baseline,
        window_number,
        window_ids,
    })
}

/// Upstream's kept messages, unread mail and summary, within `message_budget`. Only without
/// `compaction_continuation`: texts alone, without the images.
fn retained_history(
    active: &ActiveInputContext<'_>,
    live_history: &ContextManager,
    compactor_input: &ContextManager,
    summary_text: &str,
    turn_id: &str,
    message_budget: usize,
) -> CodexResult<Vec<ResponseItemEnvelope>> {
    let mut history = build_compacted_history_with_limit(
        active,
        live_history.annotated_items(),
        summary_text,
        message_budget,
        &live_history.file_audio_durations,
    );
    if let Some(summary_item) = history.last_mut() {
        // This replacement history skips `record_conversation_items`; only the appended summary
        // belongs to this compaction turn.
        summary_item.set_turn_id_if_missing(turn_id);
    }
    // Use the final compactor input, so an overflow retry cannot restore discarded input.
    let pending_sequence = pending_mail_sequence(compactor_input.annotated_items());
    let Some(first) = pending_sequence else {
        return Ok(history);
    };
    let summary = history
        .pop()
        .ok_or_else(|| CodexErr::Fatal("local compaction summary is missing".to_string()))?;
    // A client may also have explicitly retained this mail. Use the final
    // compactor input for pending mail so each delivery appears once.
    history.retain(|item| !is_retained_pending_mail(item, first));
    history.extend(
        compactor_input
            .annotated_items()
            .iter()
            .filter(|envelope| is_retained_pending_mail(envelope, first))
            .cloned(),
    );
    history.sort_by_key(|envelope| {
        envelope
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.history_sequence)
    });
    let history = truncate_retained_messages_for_remote_compaction(
        active,
        history,
        message_budget,
        &compactor_input.file_audio_durations,
    );
    Ok(insert_summary(history, summary, pending_sequence))
}

/// Client-executed tool calls that a compaction response must not leave unanswered.
fn is_tool_call(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::FunctionCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::LocalShellCall { .. }
            | ResponseItem::ToolSearchCall { .. }
    )
}

/// Requests carry tools for prompt-cache parity, so a model may call one instead of
/// summarizing. When a response calls a tool, only its last visible assistant message can be
/// the summary, and only if it follows the last call and is not commentary: a preamble before
/// a call would otherwise replace the whole history.
pub(super) fn tool_call_without_summary(output: &[ResponseItem]) -> bool {
    let Some(last_tool_call) = output.iter().rposition(is_tool_call) else {
        return false;
    };
    let summary = output.iter().enumerate().rev().find(|(_, item)| {
        last_assistant_message_from_item(item, /*plan_mode*/ false).is_some()
    });
    !summary.is_some_and(|(index, item)| {
        index > last_tool_call
            && !matches!(
                item,
                ResponseItem::Message {
                    phase: Some(MessagePhase::Commentary),
                    ..
                }
            )
    })
}

#[cfg(test)]
#[path = "compact_fork_tests.rs"]
mod tests;
