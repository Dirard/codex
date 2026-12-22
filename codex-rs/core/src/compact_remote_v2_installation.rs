//! Materializes and installs foreground or prepared V2 compaction through a shared path.
//! A rejected or still-over-budget prepared result may fall back to one foreground request.
//! Prepared prefixes are validated by the history replacement primitive before mutation.
//! A foreground summary-only candidate without headroom is installed with a warning when it
//! keeps a quarter of the headroom target below its limits and shrinks the context; a
//! hopeless automatic request is never sent.

use super::*;
use crate::compact::assemble_compaction_history;
use crate::compact::build_compaction_context_for_window;
use crate::compact_continuation_fork::CarryoverBudget;
use crate::compact_continuation_fork::Continuation;
use crate::context::world_state::split_prefix_updates;
use crate::context_manager::updates::merge_world_state_updates;
use crate::session::CompactedHistoryInstallation;
use crate::session::PrefixCompactionInstallation;
use codex_protocol::protocol::WarningEvent;
use codex_rollout_trace::CompactionCheckpointTracePayload;
use tracing::warn;

#[cfg(test)]
#[path = "compact_remote_v2_installation_tests.rs"]
mod tests;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_compaction(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    replacement_step_context: &Arc<StepContext>,
    mut client_session: Option<&mut ModelClientSession>,
    world_state: &WorldState,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    mut started_item: Option<&TurnItem>,
    candidate: Option<BackgroundCompactionCandidate>,
    fallback: CompactionFallback,
) -> CodexResult<bool> {
    let candidate = if candidate.is_none() && fallback != CompactionFallback::Skip {
        let pending = crate::session::async_compaction::wait_for_pending(sess, step_context);
        // Let the turn runner record the initial prompt before interrupt cleanup.
        let prepared = if matches!(compaction_metadata.phase(), CompactionPhase::PreTurn) {
            pending.or_cancel(&step_context.turn_cancellation).await?
        } else {
            pending.await
        };
        prepared.map(|candidate| *candidate)
    } else {
        candidate
    };
    let mut installed_prefix = false;
    if let Some(candidate) = candidate {
        let installed = build_and_install_compaction(
            sess,
            step_context,
            replacement_step_context,
            client_session.as_deref_mut(),
            world_state,
            compaction_metadata,
            analytics_details,
            started_item,
            Some(candidate),
        )
        .await?;
        if installed {
            installed_prefix = true;
            // Fork: count the installed history once, as validation under the state lock did.
            // Session usage was just recomputed from this history and would add the live
            // suffix a second time.
            let turn = &replacement_step_context.turn;
            let scope = turn.config.model_auto_compact_token_limit_scope;
            let base_instructions = sess.get_base_instructions().await;
            let installed_tokens = estimate_candidate_request_tokens(
                sess.clone_history().await.annotated_items(),
                &base_instructions,
                turn.model_info().as_ref(),
                tool_declaration_tokens(replacement_step_context),
            );
            let status = crate::session::context_window::context_window_token_status_for_usage(
                turn.config.as_ref(),
                turn.model_info().as_ref(),
                installed_tokens,
                matches!(scope, AutoCompactTokenLimitScope::BodyAfterPrefix)
                    .then_some(installed_tokens),
            );
            let fits = if enforces_compaction_headroom(&turn.session_source) {
                compaction_candidate_overflow(&status, scope) == 0
            } else {
                !status.token_limit_reached
            };
            let input_overflow = match fallback {
                CompactionFallback::BeforeInput(tokens) => {
                    status.input_reaches_limit(tokens, /*already_compacted*/ true)
                }
                CompactionFallback::Foreground | CompactionFallback::Skip => false,
            };
            if fits && !input_overflow {
                return Ok(true);
            }
            // The live suffix can leave an adopted prefix over budget. Try the existing
            // foreground path once, with a new item: adoption already completed its item.
            started_item = None;
        } else if fallback == CompactionFallback::Skip {
            return Ok(false);
        }
    }
    let foreground = build_and_install_compaction(
        sess,
        step_context,
        replacement_step_context,
        client_session,
        world_state,
        compaction_metadata,
        analytics_details,
        started_item,
        /*candidate*/ None,
    )
    .await;
    // Fork: a compaction that only the incoming text asked for declines without headroom (F1).
    let foreground = headroom::fork_decline_before_input(
        sess,
        &replacement_step_context.turn,
        fallback,
        foreground,
    )
    .await;
    match foreground {
        Ok(installed) => Ok(installed_prefix || installed),
        Err(err) => Err(err),
    }
}

/// Builds the replacement candidate and installs it. Foreground candidates shrink retained
/// messages until they leave the fork headroom; when even summary-only misses it, the step
/// "install the candidate with the smallest headroom deficit" applies (soft headroom).
#[allow(clippy::too_many_arguments)]
async fn build_and_install_compaction(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    replacement_step_context: &Arc<StepContext>,
    mut client_session: Option<&mut ModelClientSession>,
    world_state: &WorldState,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    started_item: Option<&TurnItem>,
    candidate: Option<BackgroundCompactionCandidate>,
) -> CodexResult<bool> {
    let turn_context = &step_context.turn;
    if let Some(candidate) = &candidate
        && (candidate.model_info.slug != step_context.settings.model_info.slug
            || candidate.model_info.comp_hash != step_context.settings.model_info.comp_hash)
    {
        return Ok(false);
    }
    let needs_start = started_item.is_none();
    let compaction_item = started_item
        .cloned()
        .unwrap_or_else(|| TurnItem::ContextCompaction(ContextCompactionItem::new()));
    let compaction_id = compaction_item.id();
    let compaction_trace = sess.services.rollout_thread_trace.compaction_trace_context(
        turn_context.sub_id.as_str(),
        compaction_id.as_str(),
        candidate
            .as_ref()
            .map_or(turn_context.model_info().slug.as_str(), |candidate| {
                candidate.model_info.slug.as_str()
            }),
        turn_context.provider.info().name.as_str(),
    );
    let defer_start = sess.defer_compaction_start(turn_context, compaction_metadata.phase());
    if needs_start && candidate.is_none() && !defer_start {
        sess.emit_turn_item_started(turn_context, &compaction_item)
            .await;
    }
    let (attempt, compaction_turn_context, prefix) = if let Some(candidate) = candidate {
        let mut attempt = candidate.attempt;
        if compaction_trace.is_enabled() {
            attempt.trace_input_history =
                Some(sess.clone_history().await.raw_items().cloned().collect());
        }
        (
            attempt,
            turn_context,
            Some((
                candidate.prefix,
                candidate.model_info,
                candidate.cutoff_world_state,
            )),
        )
    } else {
        // Fork: a prepared candidate that was declined falls back here after its hooks ran.
        reject_hopeless_auto_compaction(
            sess,
            turn_context,
            replacement_step_context,
            compaction_metadata.trigger(),
        )
        .await?;
        let mut request = crate::hook_runtime::sampling::SamplingRequest::new(
            codex_hooks::SamplingKind::ForegroundCompaction,
        );
        let attempt = run_remote_compact_v2_attempt(
            &mut request,
            sess,
            step_context,
            &compaction_trace,
            compaction_metadata,
            analytics_details,
            RemoteCompactV2AttemptInput::Foreground(client_session.as_deref_mut()),
        )
        .await;
        let (attempt, compaction_turn_context) = match attempt {
            Ok(attempt) => (attempt, turn_context),
            Err(error) => {
                let fallback_turn_context = &replacement_step_context.turn;
                if !should_retry_with_current_model(&error, turn_context, fallback_turn_context) {
                    return Err(error);
                }
                sess.set_last_known_step_context(replacement_step_context)
                    .await;
                let fallback_compaction_trace =
                    sess.services.rollout_thread_trace.compaction_trace_context(
                        fallback_turn_context.sub_id.as_str(),
                        compaction_id.as_str(),
                        fallback_turn_context.model_info().slug.as_str(),
                        fallback_turn_context.provider.info().name.as_str(),
                    );
                let fallback_result = run_remote_compact_v2_attempt(
                    &mut request,
                    sess,
                    replacement_step_context,
                    &fallback_compaction_trace,
                    compaction_metadata,
                    analytics_details,
                    RemoteCompactV2AttemptInput::Foreground(client_session),
                )
                .await;
                record_model_fallback(
                    &sess.services.session_telemetry,
                    turn_context.model_info().slug.as_str(),
                    fallback_turn_context.model_info().slug.as_str(),
                    compaction_metadata.reason(),
                    compaction_metadata.implementation(),
                    fallback_result.as_ref().err(),
                );
                match fallback_result {
                    Ok(attempt) => (attempt, fallback_turn_context),
                    Err(fallback_error)
                        if crate::tasks::ends_turn_as_interrupted(&fallback_error)
                            || crate::responses_retry::is_terminal_sampling_outcome(
                                &fallback_error,
                            ) =>
                    {
                        return Err(fallback_error);
                    }
                    Err(_) => return Err(error),
                }
            }
        };
        (attempt, compaction_turn_context, None)
    };
    let RemoteCompactV2Attempt {
        rejected_audio_file_ids,
        input_goal_ids,
        trace_input_history,
        prompt_input,
        prompt_input_metadata,
        compaction_output,
        compaction_response_id,
        token_usage,
        owned_client_session: _owned_client_session,
    } = attempt;
    if prefix.is_none()
        && let Some(usage) = &token_usage
    {
        analytics_details.active_context_tokens_before = Some(usage.input_tokens);
    }
    let retained_image_budget = if sess.enabled(Feature::CompactionImageBudget) {
        RetainedImageBudget::Enabled
    } else {
        RetainedImageBudget::Disabled
    };
    let audio_durations = crate::session::file_audio::snapshot(sess).await;
    // Fork: the headroom loop (docs/fork/02 F1) rebuilds the candidate with the same active
    // input context (#65128), so the live history it borrows outlives the loop.
    let live_history = sess.clone_history().await;
    let active_context = ActiveInputContext::from_history(&live_history);
    let quote_guardian_replies = sess.services.model_client.quotes_guardian_replies();
    // Fork: the latest steps and a note follow the checkpoint (`compact_continuation_fork.rs`).
    let live_items = live_history.annotated_items();
    let continuation = Continuation::new(
        sess,
        turn_context,
        compaction_metadata.phase(),
        live_items,
        prefix
            .as_ref()
            .map_or(live_items.len(), |(prefix, ..)| prefix.len),
    );
    let features = sess.features();
    let pending_mail = crate::compact_pending_input::pending_mail_sequence(live_items);
    let kept_elsewhere = |envelope: &ResponseItemEnvelope| {
        envelope.is_always_retained()
            || active_context.contains(envelope)
            || is_retained_for_remote_compaction_v2(
                envelope,
                features.get(),
                quote_guardian_replies,
            )
            || pending_mail.is_some_and(|first| is_retained_pending_mail(envelope, first))
    };
    let build_candidate = |budget: CarryoverBudget| {
        let steps = continuation
            .as_ref()
            .map(|continuation| continuation.steps(budget, kept_elsewhere))
            .unwrap_or_default();
        let (compacted_history, retained_images) = build_v2_compacted_history(
            &active_context,
            &prompt_input,
            &prompt_input_metadata,
            compaction_output.clone(),
            quote_guardian_replies,
            features.get(),
            budget.messages(steps.tokens),
            retained_image_budget,
            audio_durations.as_ref(),
        );
        let compacted_history = match &continuation {
            Some(continuation) => continuation.place_checkpoint(compacted_history),
            None => compacted_history,
        };
        (compacted_history, retained_images, steps)
    };
    let mut budget = CarryoverBudget::remote(/*with_steps*/ continuation.is_some());
    let (mut compacted_history, mut retained_images, mut steps) = build_candidate(budget);
    let mut soft_headroom = None;
    let complete_replacement = if prefix.is_none() {
        let prepared_window = sess.prepare_auto_compact_window().await;
        let (window_prefix, context, world_state_baseline) = build_compaction_context_for_window(
            sess.as_ref(),
            replacement_step_context,
            world_state,
            Some(prepared_window.ids.clone()),
        )
        .await;
        let base_instructions = sess.get_base_instructions().await;
        let replacement_turn = &replacement_step_context.turn;
        let replacement_model_info = replacement_turn.model_info();
        let tool_tokens = tool_declaration_tokens(replacement_step_context);
        let mut attempts = 0;
        let new_history = loop {
            let new_history = assemble_compaction_history(
                compacted_history.clone(),
                window_prefix.clone(),
                context.clone(),
            );
            let new_history = match &continuation {
                Some(continuation) => continuation.complete(new_history, &steps),
                None => new_history,
            };
            // The candidate keeps the active input context itself (#65128), so it is the
            // history the installer installs.
            let candidate_tokens = estimate_candidate_request_tokens(
                &new_history,
                &base_instructions,
                replacement_model_info.as_ref(),
                tool_tokens,
            );
            let scope = replacement_turn.config.model_auto_compact_token_limit_scope;
            let status = context_window_token_status_for_usage(
                replacement_turn.config.as_ref(),
                replacement_model_info.as_ref(),
                candidate_tokens,
                matches!(scope, AutoCompactTokenLimitScope::BodyAfterPrefix)
                    .then_some(candidate_tokens),
            );
            let overflow = if enforces_compaction_headroom(&replacement_turn.session_source) {
                compaction_candidate_overflow(&status, scope)
            } else {
                0
            };
            // Shrink from what was actually retained; a larger budget rebuilds the same
            // candidate. Pending mail can follow the summary, so the summary is skipped by value.
            // Active input context is retained whatever the budget, so it is not counted; the
            // steps share the budget, so they are.
            let retained_tokens = compacted_history
                .iter()
                .filter(|envelope| {
                    envelope.item != compaction_output && !active_context.contains(envelope)
                })
                .map(|envelope| {
                    estimate_item_token_count_with_audio(&envelope.item, audio_durations.as_ref())
                })
                .fold(0i64, i64::saturating_add);
            let carried_tokens = usize::try_from(retained_tokens)
                .unwrap_or(0)
                .saturating_add(steps.tokens);
            // The steps leave room for the input that waits for this window. That input does not
            // make a candidate unacceptable, as without the steps.
            let input_overflow = continuation.as_ref().map_or(0, |continuation| {
                waiting_input_overflow(
                    &status,
                    scope,
                    continuation.waiting_input_tokens,
                    carried_tokens,
                )
            });
            if overflow == 0 && (input_overflow == 0 || budget.total == 0) {
                break new_history;
            }
            if budget.total == 0 {
                // Summary-only has the smallest headroom deficit of all candidates. Install it
                // when it keeps a quarter of the headroom below its limits and shrinks the
                // context it replaces.
                let current_tokens = estimate_candidate_request_tokens(
                    sess.clone_history().await.annotated_items(),
                    &base_instructions,
                    replacement_model_info.as_ref(),
                    tool_tokens,
                );
                if !soft_headroom_accepts(&status, scope, current_tokens) {
                    return Err(CodexErr::ContextWindowExceeded);
                }
                soft_headroom = Some(SoftHeadroomInstall {
                    candidate_tokens,
                    target_tokens: candidate_tokens.saturating_sub(overflow),
                    context_window_tokens: status.full_context_window_limit,
                });
                break new_history;
            }
            attempts += 1;
            budget.shrink(attempts, carried_tokens, overflow.max(input_overflow));
            (compacted_history, retained_images, steps) = build_candidate(budget);
        };
        Some((new_history, world_state_baseline, prepared_window))
    } else {
        None
    };
    let reviewer_compaction_hash = reviewer_compaction_hash(sess, turn_context).await;
    let installed = if let Some((prefix, model_info, cutoff_world_state)) = prefix {
        let (initial_context, world_state_baseline) = sess
            .build_initial_context_with_world_state(replacement_step_context, &cutoff_world_state)
            .await;
        let (prefix_context, initial_context) = split_prefix_updates(initial_context);
        let initial_context = merge_world_state_updates(initial_context)
            .into_iter()
            .map(ResponseItemEnvelope::new)
            .collect();
        sess.replace_compacted_history(
            compacted_history,
            replacement_step_context.to_turn_context_item(),
            world_state_baseline,
            rejected_audio_file_ids,
            CompactedHistoryInstallation::Prefix(PrefixCompactionInstallation {
                prefix,
                prefix_context,
                initial_context,
                window_prefix_ids: cutoff_world_state
                    .window_prefix_ids()
                    .chain(world_state.window_prefix_ids())
                    .collect(),
                reset_world_state_sections: world_state
                    .full_context_excluded_section_ids()
                    .chain(cutoff_world_state.full_context_excluded_section_ids())
                    .collect(),
                model_info: &model_info,
                compaction_response_id,
                reviewer_compaction_hash,
                turn_context,
                started_item: needs_start.then_some(&compaction_item),
                // Fork: the prepared-prefix headroom check counts tool declarations
                // (docs/fork/02 F3, R3).
                tool_declaration_tokens: tool_declaration_tokens(replacement_step_context),
                continuation: continuation
                    .as_ref()
                    .map(|continuation| (continuation, steps)),
            }),
        )
        .await
    } else {
        let Some((new_history, world_state_baseline, prepared_window)) = complete_replacement
        else {
            return Err(CodexErr::Fatal(
                "foreground compaction must have a validated history".to_string(),
            ));
        };
        let window_number = prepared_window.window_number;
        let window_ids = prepared_window.ids.clone();
        if !sess
            .commit_prepared_auto_compact_window(prepared_window)
            .await
        {
            return Err(CodexErr::Fatal(
                "auto-compact window changed while validating replacement history".to_string(),
            ));
        }
        let installation = CompactedHistoryMetadata {
            input_goal_ids,
            message: String::new(),
            window_number,
            window_ids,
            compaction_response_id: Some(compaction_response_id),
            compaction_model_hash: compaction_turn_context.model_info().comp_hash.clone(),
            reviewer_compaction_hash,
        };
        if needs_start && defer_start {
            sess.emit_turn_item_started(turn_context, &compaction_item)
                .await;
        }
        sess.replace_compacted_history(
            new_history,
            replacement_step_context.to_turn_context_item(),
            world_state_baseline,
            rejected_audio_file_ids,
            installation,
        )
        .await
    };
    if !installed {
        return Ok(false);
    }
    // Rejected candidates must not supply analytics for a later foreground attempt.
    if let Some(token_usage) = token_usage {
        analytics_details.compaction_summary_tokens = Some(token_usage.output_tokens);
        analytics_details.cached_input_tokens = Some(token_usage.cached_input_tokens);
        analytics_details.cache_write_input_tokens = Some(token_usage.cache_write_input_tokens);
    }
    analytics_details.retained_image_count = Some(retained_images);
    if let Some(trace_input_history) = trace_input_history.as_deref() {
        let replacement_history = sess
            .clone_history()
            .await
            .raw_items()
            .cloned()
            .collect::<Vec<_>>();
        compaction_trace.record_installed(&CompactionCheckpointTracePayload {
            input_history: trace_input_history,
            replacement_history: &replacement_history,
        });
    }
    sess.recompute_token_usage(&replacement_step_context.turn)
        .await;
    sess.emit_turn_item_completed(compaction_turn_context, compaction_item)
        .await;
    if let Some(soft_headroom) = soft_headroom {
        warn!(
            turn_id = %turn_context.sub_id,
            candidate_tokens = soft_headroom.candidate_tokens,
            target_tokens = soft_headroom.target_tokens,
            context_window_tokens = ?soft_headroom.context_window_tokens,
            "installed a compaction candidate without the required headroom"
        );
        sess.send_event(
            compaction_turn_context,
            EventMsg::Warning(WarningEvent {
                message: soft_headroom.warning_message(),
            }),
        )
        .await;
    }
    Ok(true)
}

/// Automatic compaction retries every turn, so it must not pay for a request that cannot fit:
/// fail before the request, and tell the user why. An explicit `/compact` still sends it, as
/// upstream.
pub(super) async fn reject_hopeless_auto_compaction(
    sess: &Session,
    turn_context: &TurnContext,
    replacement_step_context: &StepContext,
    trigger: CompactionTrigger,
) -> CodexResult<()> {
    if !matches!(trigger, CompactionTrigger::Auto) {
        return Ok(());
    }
    let base_instructions = sess.get_prompt_base_instructions().await;
    let Some(overflow) =
        mandatory_request_overflows_window(replacement_step_context, &base_instructions)
    else {
        return Ok(());
    };
    warn!(
        turn_id = %turn_context.sub_id,
        mandatory_tokens = overflow.mandatory_tokens,
        context_window_tokens = ?overflow.context_window_tokens,
        "instructions and tool declarations alone exceed the context window; \
         skipping a compaction that cannot fit"
    );
    sess.send_event(
        turn_context,
        EventMsg::Warning(WarningEvent {
            message: overflow.warning_message(),
        }),
    )
    .await;
    Err(CodexErr::ContextWindowExceeded)
}

/// A summary-only candidate installed although it misses the headroom target.
struct SoftHeadroomInstall {
    candidate_tokens: i64,
    target_tokens: i64,
    context_window_tokens: Option<i64>,
}

impl SoftHeadroomInstall {
    fn warning_message(&self) -> String {
        let window = self
            .context_window_tokens
            .map(|tokens| format!(" of a {tokens}-token window"))
            .unwrap_or_default();
        format!(
            "Context compaction left less headroom than intended: the compacted context uses \
             about {} tokens{window}, above the {}-token target, so it may compact again soon. \
             Starting a new thread frees the most room.",
            self.candidate_tokens, self.target_tokens
        )
    }
}

async fn reviewer_compaction_hash(sess: &Session, turn_context: &TurnContext) -> Option<String> {
    if crate::context::GuardianContextMode::from_history(
        sess.conversation_history_snapshot().await.as_ref(),
    ) == crate::context::GuardianContextMode::Legacy
        && let Some(review_turn) = sess.turn_context_for_sub_id(&turn_context.sub_id).await
    {
        // Previous-model compaction must remain compatible with the continuing turn's
        // reviewer, including model changes accepted while compaction was running.
        let mut review_context = crate::guardian::GuardianReviewContext::from(&review_turn);
        review_context.model_info = review_turn.capture_current_model_info();
        let (_, reviewer) = crate::guardian::resolve_review_model(sess, &review_context)
            .await
            .ok()?;
        reviewer.comp_hash.clone()
    } else {
        None
    }
}
