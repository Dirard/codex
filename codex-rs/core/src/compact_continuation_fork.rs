//! Fork: what a compacted window needs so that the model goes on with its work instead of
//! answering the last user message again (`specs/compaction-continuation-2026-12-21.md`,
//! feature `compaction_continuation`).
//!
//! UC1 "append the latest steps and the mid-turn note" and UC2 "place unanswered messages after
//! the note" share one layout for the remote, local and background windows: older messages,
//! canonical context, the last answered message, the checkpoint, the steps, the note, and then
//! only what the model has not handled yet: unanswered user messages and unread agent mail.
//!
//! Guardian reviewers keep their window whatever the feature says.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::ops::Range;

use codex_analytics::CompactionPhase;
use codex_features::Feature;
use codex_history::ResponseItemEnvelope;
use codex_protocol::items::TurnItem;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ContentItemKind;
use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::FunctionCallOutputPayload;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::input_text;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::TruncationPolicy;
use codex_utils_output_truncation::truncate_function_output_payload;
use codex_utils_output_truncation::truncate_text;

use crate::compact::is_summary_message;
use crate::compact_remote_v2::RETAINED_MESSAGE_TOKEN_BUDGET;
use crate::compact_remote_v2::truncate_message_text_to_token_budget;
use crate::context::AgentMessageBoardNotification;
use crate::context::ContextualUserFragment;
use crate::context::InternalModelContextFragment;
use crate::context::SubagentNotification;
use crate::context::TurnAborted;
use crate::context::UserGoalUpdate;
use crate::context::is_background_notification_item;
use crate::context_manager::estimate_item_token_count;
use crate::context_manager::sampled_through;
use crate::event_mapping::parse_turn_item;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::stream_events_utils::last_assistant_message_from_item;
use crate::tools::is_matching_tool_output;
use crate::tools::output_call_id;

/// Most tokens the steps may take, whatever room the window has.
const STEPS_TOKEN_BUDGET: usize = 24_000;
/// Results of one call that the model already saw, in total.
const SEEN_RESULTS_TOKENS: usize = 1_000;
/// Results of one call that the model has not seen yet, in total.
const UNSEEN_RESULTS_TOKENS: usize = 8_000;
/// Calls with unseen results share the budget only while each result keeps this much.
const MIN_UNSEEN_RESULTS_TOKENS: usize = 500;
/// Several results of one call share its limit only while each keeps this much.
const MIN_RESULT_TOKENS: usize = 100;
/// A result whose text is dropped still costs its truncation marker.
const TRUNCATION_MARKER_TOKENS: usize = 8;

const OMITTED_IMAGE: &str = "[image omitted after compaction; open the file again if you need it]";
const OMITTED_AUDIO: &str = "[audio omitted after compaction; open the file again if you need it]";
const OMITTED_ENCRYPTED_OUTPUT: &str = "[encrypted output omitted after compaction]";

/// The developer message after the steps. It is read many turns later in the same window, so
/// both texts say when they stop applying, and neither carries a time, an id or a counter that
/// would change the cached prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContinuationNote {
    /// The turn is still open and the model owes its next step.
    MidTurn,
    /// The same in a child thread: whoever started it gets only the final answer.
    AgentMidTurn,
    /// Nothing is owed until a message or a notification arrives.
    BetweenTurns,
    /// Behind a message that waited for a mid-turn compaction ([`open_work_reminder`]).
    OpenWork,
    /// The same in a child thread.
    AgentOpenWork,
}

impl ContinuationNote {
    pub(crate) const KIND: &'static str = "compaction.continuation";

    /// UC2: the phase chooses the note, except where the turn says otherwise
    /// ([`set_model_owes_step`]).
    fn for_phase(turn_context: &TurnContext, phase: CompactionPhase) -> Self {
        let owes_step = turn_context
            .extension_data
            .get::<ModelOwesStep>()
            .map(|owes_step| owes_step.0);
        let owes_step = match phase {
            CompactionPhase::MidTurn => owes_step.unwrap_or(true),
            CompactionPhase::PreTurn => owes_step.unwrap_or(false),
            CompactionPhase::PostTurn | CompactionPhase::StandaloneTurn => false,
        };
        if !owes_step {
            Self::BetweenTurns
        } else if turn_context.session_source.is_non_root_agent() {
            Self::AgentMidTurn
        } else {
            Self::MidTurn
        }
    }

    fn is_note(item: &ResponseItem) -> bool {
        matches!(item, ResponseItem::Message { role, content, .. }
            if role == "developer" && all_text(content, Self::matches_text))
    }
}

impl ContextualUserFragment for ContinuationNote {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn content_kind(&self) -> ContentItemKind {
        ContentItemKind(Self::KIND.to_string())
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        ("<compaction_continuation>", "</compaction_continuation>")
    }

    fn body(&self) -> ContentItem {
        input_text(match self {
            Self::MidTurn => MID_TURN_NOTE,
            Self::AgentMidTurn => AGENT_MID_TURN_NOTE,
            Self::BetweenTurns => BETWEEN_TURNS_NOTE,
            Self::OpenWork => OPEN_WORK_NOTE,
            Self::AgentOpenWork => AGENT_OPEN_WORK_NOTE,
        })
    }
}

/// The mid-turn note around `go_on` and `reply`: how to go on and how to answer a new message
/// depend on who reads what the model writes during the turn.
macro_rules! mid_turn_note {
    ($go_on:literal, $reply:literal) => {
        concat!(
            "\n\
            Codex compacted the context in the middle of your turn. When this note was written, \
            that turn was still open and you had already received every message above. You were \
            working on the task that the compacted history and your latest steps show, which may \
            differ from the latest user message.\n\n",
            $go_on,
            " Do not mention the compaction.\n\n\
            A message that comes after this note during the same turn is new. It does not end \
            this work unless it says so: ",
            $reply,
            ", and then take the next step in the same turn. The final answer closes the turn, so \
            keep it until the work is done or a new message stops or replaces it.\n\n\
            Most of your earlier replies and tool results were removed to save space, so a \
            missing reply alone does not make a message above an open request: the compacted \
            history and your latest steps show what is still open. Treat a finished step as \
            finished: if you doubt it, inspect the file, commit, or process instead of doing it \
            again. If a terminal, agent, or workflow run is still listed as active, use it \
            instead of starting the same one again.\n\n\
            This note covers that one turn. It stops applying once you have given the final \
            answer, once the turn was interrupted, and in any thread or agent forked from this \
            one. From then on, follow the newest message, and go back to the old work only if \
            that message asks for it or brings a result you were waiting for. Work that the user \
            interrupted stays stopped until the user asks for it.\n"
        )
    };
}

const MID_TURN_NOTE: &str = mid_turn_note!(
    "While that turn lasts, go on from your last step. The user followed the turn up to here and \
    knows what you found, did, and promised, so begin with the step itself: the next tool call, \
    the next part of the result, or the final answer if everything is done. Do not put a message \
    before it that sums up the work so far, confirms a request or its result again, or says how \
    you will go on. Later progress messages, too, say only what the user has not heard yet. Make \
    the final answer as complete as the task asks, even where you wrote parts of it before, but \
    leave out side questions that you already answered.",
    "answer it in a progress message"
);

const AGENT_MID_TURN_NOTE: &str = mid_turn_note!(
    "While that turn lasts, go on from your last step, and begin with the step itself: the next \
    tool call, or the final answer if everything is done. Do not put a message before it that \
    sums up the work so far or says how you will go on. Of all you write in this turn, only the \
    final answer reaches the agent or script that gave you the task, so put the complete result \
    into it, in the form that the task asks for, including the parts you wrote before.",
    "handle it; if it needs a reply before you finish, answer a user in a progress message, and \
    an agent with a message to it if you have a tool for that"
);

const BETWEEN_TURNS_NOTE: &str = "\n\
    Codex compacted the context between turns. When this note was written, your last answer or \
    turn was over and you had already received every message above. Most of your earlier \
    replies and tool results were removed to save space, so a message above without a reply \
    is not an open request.\n\n\
    This note asks for nothing: do not start or resume work because of it. Act on the messages \
    and notifications that come after it. The compacted history and the steps after it are \
    background: what was done and decided, which rules apply, and what was running or \
    unfinished at that moment. Anything later outranks them.\n\n\
    If a later message continues the earlier work, go on from where that work stands by then, \
    without a recap and without repeating finished steps. If it is about something else, do \
    only that. Unfinished work waits for a message that asks for it or brings a result you \
    were waiting for. Work that the user interrupted waits for the user.\n";

/// The reminder around `reply`, which depends on who reads what the model writes.
macro_rules! open_work_note {
    ($reply:literal) => {
        concat!(
            "\n\
            The new message above arrived while Codex was compacting the context. Your turn is \
            still open, and the work that the compacted history and your latest steps show is \
            not finished. Unless the message stops or replaces that work, it comes on top of it: ",
            $reply,
            ", and then take the next step of the work in this same turn. Do not answer it with a \
            final answer: that closes the turn and drops the rest of the work. This reminder \
            covers only that message, and it does not apply in a thread or agent forked from \
            this one.\n"
        )
    };
}

const OPEN_WORK_NOTE: &str = open_work_note!("answer it in a progress message");

const AGENT_OPEN_WORK_NOTE: &str = open_work_note!(
    "handle it; if it needs a reply before you finish, answer a user in a progress message, and \
    an agent with a message to it if you have a tool for that"
);

/// UC2, R2.2: the item to record behind a message that waited for a mid-turn compaction while
/// the model owed a step. In the new window the message is the newest request, and the model
/// closed the turn with its answer although the note before it says not to. A token-budget reset
/// leaves neither a checkpoint nor steps, so there is no work to point to.
pub(crate) fn open_work_reminder(
    sess: &Session,
    turn_context: &TurnContext,
) -> Option<ResponseItem> {
    if !applies_to(sess, turn_context) || turn_context.config.features.enabled(Feature::TokenBudget)
    {
        return None;
    }
    let note = if turn_context.session_source.is_non_root_agent() {
        ContinuationNote::AgentOpenWork
    } else {
        ContinuationNote::OpenWork
    };
    Some(ContextualUserFragment::into(note))
}

/// Guardian reviewers keep upstream's window whatever the feature says.
fn applies_to(sess: &Session, turn_context: &TurnContext) -> bool {
    sess.enabled(Feature::CompactionContinuation)
        && !crate::guardian::is_basic_session_source(&turn_context.session_source)
}

/// Whether the model must take the next step by itself, kept on the turn like
/// `StandaloneCompaction`, so a compaction by the previous model of a model switch sees it too.
struct ModelOwesStep(bool);

/// UC2: the turn loop sets this before a compaction whose phase does not tell what comes next:
/// a turn that starts without any input samples at once, and a mid-turn compaction can follow
/// the final answer while a queued message waits.
pub(crate) fn set_model_owes_step(turn_context: &TurnContext, owes_step: bool) {
    turn_context.extension_data.insert(ModelOwesStep(owes_step));
}

/// Text tokens of the input that waits for a pre-turn compaction, kept on the turn like
/// [`ModelOwesStep`]. The input joins the new window at once, so the steps leave it room.
struct WaitingInputTokens(i64);

pub(crate) fn set_waiting_input_tokens(turn_context: &TurnContext, tokens: i64) {
    turn_context
        .extension_data
        .insert(WaitingInputTokens(tokens));
}

/// Tokens a replacement candidate may carry over besides its checkpoint, context and note. The
/// headroom loop (docs/fork/02-compaction-context.md F1) shrinks `total` until the candidate
/// fits; the steps come first, and kept messages take what they leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CarryoverBudget {
    pub(crate) total: usize,
    messages: usize,
}

impl CarryoverBudget {
    /// Without steps the remote window keeps upstream's message budget.
    pub(crate) fn remote(with_steps: bool) -> Self {
        let steps = if with_steps { STEPS_TOKEN_BUDGET } else { 0 };
        Self {
            total: RETAINED_MESSAGE_TOKEN_BUDGET + steps,
            messages: RETAINED_MESSAGE_TOKEN_BUDGET,
        }
    }

    /// The remote budget, but `limit`, the smallest limit the headroom counts against, may be
    /// small: a window that the budget would fill by half starts with a quarter of it.
    pub(crate) fn local(limit: Option<i64>) -> Self {
        let mut budget = Self::remote(/*with_steps*/ true);
        if let Some(limit) = limit.and_then(|limit| usize::try_from(limit.max(0)).ok())
            && limit < 2 * budget.total
        {
            budget.total = budget.total.min(limit / 4);
        }
        budget
    }

    /// Only messages, as upstream keeps them.
    pub(crate) fn messages_only(messages: usize) -> Self {
        Self {
            total: messages,
            messages,
        }
    }

    pub(crate) fn steps(self) -> usize {
        (self.total / 3).min(STEPS_TOKEN_BUDGET)
    }

    pub(crate) fn messages(self, steps_tokens: usize) -> usize {
        self.messages.min(self.total.saturating_sub(steps_tokens))
    }

    /// The next candidate of the headroom loop after `attempts` that overflowed: from what the
    /// last one carried, because a budget above that rebuilds the same candidate. The third
    /// attempt carries nothing.
    pub(crate) fn shrink(&mut self, attempts: usize, carried_tokens: usize, overflow: i64) {
        self.total = if attempts >= 3 {
            0
        } else {
            self.total
                .min(carried_tokens)
                .saturating_sub(usize::try_from(overflow).unwrap_or(usize::MAX))
        };
    }
}

/// Steps chosen for one candidate, with their token estimate.
#[derive(Debug, Default)]
pub(crate) struct RecentSteps {
    pub(crate) items: Vec<ResponseItemEnvelope>,
    pub(crate) tokens: usize,
}

/// What the feature adds to one compaction, read from the live history: the request may carry
/// shortened results.
pub(crate) struct Continuation<'a> {
    history: &'a [ResponseItemEnvelope],
    /// Items from here on stay in the window by themselves (a background checkpoint keeps the
    /// live tail), so the steps end before them.
    steps_end: usize,
    unhandled: UnhandledInput,
    note: ResponseItemEnvelope,
    /// Counted against the limits by `waiting_input_overflow`.
    pub(crate) waiting_input_tokens: i64,
}

impl<'a> Continuation<'a> {
    /// `None` leaves the window as upstream builds it.
    pub(crate) fn new(
        sess: &Session,
        turn_context: &TurnContext,
        phase: CompactionPhase,
        history: &'a [ResponseItemEnvelope],
        steps_end: usize,
    ) -> Option<Self> {
        if !applies_to(sess, turn_context) {
            return None;
        }
        let mut note: ResponseItem =
            ContextualUserFragment::into(ContinuationNote::for_phase(turn_context, phase));
        note.set_turn_id_if_missing(&turn_context.sub_id);
        Some(Self {
            history,
            steps_end: steps_end.min(history.len()),
            unhandled: UnhandledInput::from_history(history),
            note: ResponseItemEnvelope::new(note),
            waiting_input_tokens: turn_context
                .extension_data
                .get::<WaitingInputTokens>()
                .filter(|_| matches!(phase, CompactionPhase::PreTurn))
                .map_or(0, |tokens| tokens.0),
        })
    }

    /// `kept_elsewhere` names the items the window carries anyway.
    pub(crate) fn steps(
        &self,
        budget: CarryoverBudget,
        kept_elsewhere: impl Fn(&ResponseItemEnvelope) -> bool,
    ) -> RecentSteps {
        let items = recent_steps(
            self.history,
            self.steps_end,
            |envelope| self.unhandled.contains(envelope) || kept_elsewhere(envelope),
            budget.steps(),
        );
        let tokens = items.iter().map(item_tokens).sum();
        RecentSteps { items, tokens }
    }

    /// The kept items around the checkpoint, before the canonical context joins them.
    pub(crate) fn place_checkpoint(
        &self,
        retained: Vec<ResponseItemEnvelope>,
    ) -> Vec<ResponseItemEnvelope> {
        place_checkpoint(retained, &self.unhandled)
    }

    /// Completes a replacement whose canonical context is already in place: that context goes
    /// before the last real message, and an agent message among the steps would attract it.
    pub(crate) fn complete(
        &self,
        history: Vec<ResponseItemEnvelope>,
        steps: &RecentSteps,
    ) -> Vec<ResponseItemEnvelope> {
        self.complete_before(&self.unhandled, history, &steps.items)
    }

    /// Completes a background replacement under the session-state lock. `installed_over` is the
    /// history it replaces: input can join the live tail after `self` read the history, and
    /// belongs after the note too. A replacement that overflows with the steps goes in without
    /// them: declining it would pay for a second compaction request.
    pub(crate) fn complete_prepared(
        &self,
        installed_over: &[ResponseItemEnvelope],
        history: Vec<ResponseItemEnvelope>,
        steps: &RecentSteps,
        overflows: impl Fn(&[ResponseItemEnvelope]) -> bool,
    ) -> Vec<ResponseItemEnvelope> {
        let unhandled = UnhandledInput::from_history(installed_over);
        if !steps.items.is_empty() {
            let completed = self.complete_before(&unhandled, history.clone(), &steps.items);
            if !overflows(&completed) {
                return completed;
            }
        }
        self.complete_before(&unhandled, history, &[])
    }

    fn complete_before(
        &self,
        unhandled: &UnhandledInput,
        history: Vec<ResponseItemEnvelope>,
        steps: &[ResponseItemEnvelope],
    ) -> Vec<ResponseItemEnvelope> {
        insert_note(insert_steps(history, steps), self.note.clone(), unhandled)
    }
}

/// Input the model has not handled yet, by history sequence, which compaction keeps.
#[derive(Debug, Default)]
struct UnhandledInput(HashSet<u64>);

impl UnhandledInput {
    /// Position decides for user messages. The sampling checkpoint cannot: a resumed older
    /// session has none, and its whole history would look new. Unread mail follows the
    /// checkpoint when there is one.
    fn from_history(history: &[ResponseItemEnvelope]) -> Self {
        let unanswered_from = unanswered_from(history);
        let seen = SeenInput::new(history);
        Self(
            history
                .iter()
                .enumerate()
                .filter(|(position, envelope)| {
                    (*position >= unanswered_from && is_user_message(envelope))
                        || (matches!(envelope.item, ResponseItem::AgentMessage { .. })
                            && !seen.contains(*position, envelope))
                })
                .filter_map(|(_, envelope)| history_sequence(envelope))
                .collect(),
        )
    }

    fn contains(&self, envelope: &ResponseItemEnvelope) -> bool {
        history_sequence(envelope).is_some_and(|sequence| self.0.contains(&sequence))
    }
}

/// What the model already received.
struct SeenInput {
    sampled_through: u64,
    last_model_item: Option<usize>,
}

impl SeenInput {
    fn new(history: &[ResponseItemEnvelope]) -> Self {
        Self {
            sampled_through: sampled_through(history),
            last_model_item: history.iter().rposition(|envelope| {
                !is_compaction_output(envelope)
                    && (matches!(envelope.item, ResponseItem::Reasoning { .. })
                        || is_checkpoint(&envelope.item)
                        || is_reply(envelope))
            }),
        }
    }

    /// Zero means no checkpoint: a resumed session of an older version writes it to every item.
    /// Then an item is seen when the model answered after it.
    fn contains(&self, position: usize, envelope: &ResponseItemEnvelope) -> bool {
        if self.sampled_through == 0 {
            self.last_model_item.is_some_and(|last| position < last)
        } else {
            history_sequence(envelope).is_some_and(|sequence| sequence <= self.sampled_through)
        }
    }
}

/// UC2 "place unanswered messages after the note": the first position after everything that
/// settles the messages before it: a visible reply, a tool call, a checkpoint, or the marker of
/// an interrupted turn, which cancels them. Reasoning alone settles nothing, and neither does
/// the output of this or an earlier compaction attempt.
fn unanswered_from(history: &[ResponseItemEnvelope]) -> usize {
    history
        .iter()
        .rposition(|envelope| {
            is_reply(envelope)
                || is_checkpoint(&envelope.item)
                || is_turn_aborted_marker(&envelope.item)
        })
        .map_or(0, |position| position + 1)
}

/// UC2: moves the checkpoint after every kept item but the unhandled input. Upstream's
/// `insert_summary` puts it before everything newer than the first unread mail, answered
/// messages included, and after an unanswered message.
fn place_checkpoint(
    mut retained: Vec<ResponseItemEnvelope>,
    unhandled: &UnhandledInput,
) -> Vec<ResponseItemEnvelope> {
    let Some(position) = checkpoint_position(&retained) else {
        return retained;
    };
    let checkpoint = retained.remove(position);
    let (unhandled, mut history): (Vec<_>, Vec<_>) = retained
        .into_iter()
        .partition(|envelope| unhandled.contains(envelope));
    history.push(checkpoint);
    history.extend(unhandled);
    history
}

/// UC1 "append the latest steps": right after the checkpoint.
fn insert_steps(
    mut history: Vec<ResponseItemEnvelope>,
    steps: &[ResponseItemEnvelope],
) -> Vec<ResponseItemEnvelope> {
    let position = after_checkpoint(&history);
    history.splice(position..position, steps.iter().cloned());
    history
}

/// The note closes what the model already received, so it goes right before the first unhandled
/// input after the checkpoint, or last.
fn insert_note(
    mut history: Vec<ResponseItemEnvelope>,
    note: ResponseItemEnvelope,
    unhandled: &UnhandledInput,
) -> Vec<ResponseItemEnvelope> {
    let start = after_checkpoint(&history);
    let position = history[start..]
        .iter()
        .position(|envelope| unhandled.contains(envelope))
        .map_or(history.len(), |offset| start + offset);
    history.insert(position, note);
    history
}

fn checkpoint_position(history: &[ResponseItemEnvelope]) -> Option<usize> {
    history
        .iter()
        .rposition(|envelope| is_checkpoint(&envelope.item))
}

fn after_checkpoint(history: &[ResponseItemEnvelope]) -> usize {
    checkpoint_position(history).map_or(history.len(), |position| position + 1)
}

/// UC1: the model's visible messages and tool calls after the last answered user message, in
/// their order and within `budget`. An unanswered message does not end the steps: after a
/// failed turn and "go on", the work before that message is what the model has to go on with.
///
/// Up to half of the budget goes to the marker of an interruption, to the task of a turn that
/// no user message started, and to the model's messages, newest first. The calls take the rest
/// with whole results or shortened ones; a call itself is never cut, because a cut input would
/// show an action that did not happen.
fn recent_steps(
    history: &[ResponseItemEnvelope],
    steps_end: usize,
    kept_elsewhere: impl Fn(&ResponseItemEnvelope) -> bool,
    budget: usize,
) -> Vec<ResponseItemEnvelope> {
    let last_answered = history
        .iter()
        .rposition(|envelope| is_reply(envelope) || is_checkpoint(&envelope.item))
        .and_then(|reply| history[..reply].iter().rposition(is_user_message));
    let region = last_answered.map_or(0, |position| position + 1)..steps_end;
    if budget == 0 || region.is_empty() {
        return Vec::new();
    }
    let seen = SeenInput::new(history);
    let mut selected = BTreeMap::new();

    let mut left = budget / 2;
    let mut keep = |left: &mut usize, position: usize, envelope: ResponseItemEnvelope| {
        *left = left.saturating_sub(item_tokens(&envelope));
        selected.insert(position, envelope);
    };
    if let Some(position) = region
        .clone()
        .rev()
        .find(|position| is_turn_aborted_marker(&history[*position].item))
        && item_tokens(&history[position]) <= left
    {
        keep(&mut left, position, history[position].clone());
    }
    let messages = region
        .clone()
        .rev()
        .filter(|position| {
            is_visible_message(&history[*position]) && !kept_elsewhere(&history[*position])
        })
        .collect::<Vec<_>>();
    // The task must not push the newest message of the model out.
    let reserved = messages
        .first()
        .map_or(0, |newest| item_tokens(&history[*newest]).min(left / 4));
    let task = turn_task(history, &region)
        .into_iter()
        .filter(|position| !kept_elsewhere(&history[*position]))
        .collect::<Vec<_>>();
    for (index, position) in task.iter().enumerate() {
        let envelope = &history[*position];
        let limit = if seen.contains(*position, envelope) {
            SEEN_RESULTS_TOKENS
        } else {
            UNSEEN_RESULTS_TOKENS
        };
        let share = left.saturating_sub(reserved) / (task.len() - index);
        if let Some(envelope) = shortened_message(envelope, limit.min(share)) {
            keep(&mut left, *position, envelope);
        }
    }
    for position in &messages {
        let envelope = &history[*position];
        if item_tokens(envelope) <= left {
            keep(&mut left, *position, envelope.clone());
            continue;
        }
        if Some(position) == messages.first()
            && let Some(envelope) = shortened_message(envelope, left)
        {
            keep(&mut left, *position, envelope);
        }
        break;
    }

    let left = budget - (budget / 2 - left);
    select_calls(
        call_groups(history, region, &seen, kept_elsewhere),
        left,
        &mut selected,
    );
    selected.into_values().collect()
}

/// The task of a turn that no user message started: what started it, and the newest such input
/// after that, which may be a notification that arrived mid-turn. The turn is the last one with
/// any activity; sequences order its input, because compaction moves kept messages before the
/// steps.
fn turn_task(history: &[ResponseItemEnvelope], region: &Range<usize>) -> Vec<usize> {
    let last_turn = history
        .iter()
        .rev()
        .filter(|envelope| {
            !is_compaction_output(envelope)
                && (is_reply(envelope)
                    || is_task_input(envelope)
                    || is_turn_aborted_marker(&envelope.item)
                    || matches!(envelope.item, ResponseItem::Reasoning { .. })
                    || output_call_id(&envelope.item).is_some())
        })
        .find_map(|envelope| envelope.item.turn_id());
    let order = |position: &usize| (history_sequence(&history[*position]), *position);
    let started_by = last_turn.and_then(|turn| {
        (0..history.len())
            .filter(|position| {
                let envelope = &history[*position];
                envelope.item.turn_id() == Some(turn)
                    && (is_user_message(envelope) || is_task_input(envelope))
            })
            .min_by_key(order)
    });
    if started_by.is_some_and(|position| is_user_message(&history[position])) {
        return Vec::new();
    }
    let newest = region
        .clone()
        .filter(|position| is_task_input(&history[*position]))
        .max_by_key(order)
        .filter(|newest| started_by.is_none_or(|start| order(&start) < order(newest)));
    started_by
        .filter(|start| *start < region.end)
        .into_iter()
        .chain(newest)
        .collect()
}

/// A call and all its results; `notify` in code mode adds results to a finished call.
struct CallGroup {
    call: (usize, ResponseItemEnvelope),
    results: Vec<(usize, ResponseItemEnvelope)>,
    unseen: bool,
}

impl CallGroup {
    /// Cost of everything but the text of the results.
    fn fixed_tokens(&self) -> usize {
        let results: usize = self
            .results
            .iter()
            .map(|(_, result)| item_tokens(result).saturating_sub(result_tokens(result)))
            .sum();
        item_tokens(&self.call.1) + results
    }

    /// Text of the results within the limit of one call. Markers of dropped texts stay.
    fn needed_tokens(&self) -> usize {
        let limit = if self.unseen {
            UNSEEN_RESULTS_TOKENS
        } else {
            SEEN_RESULTS_TOKENS
        };
        let results: usize = self
            .results
            .iter()
            .map(|(_, result)| result_tokens(result))
            .sum();
        results.min(limit).max(self.least_tokens())
    }

    fn least_tokens(&self) -> usize {
        self.results
            .iter()
            .map(|(_, result)| result_tokens(result).min(TRUNCATION_MARKER_TOKENS))
            .sum()
    }

    /// Keeps the group with `tokens` for the text of its results and returns its cost.
    fn keep(self, tokens: usize, selected: &mut BTreeMap<usize, ResponseItemEnvelope>) -> usize {
        let needs = self
            .results
            .iter()
            .rev()
            .map(|(_, result)| result_tokens(result))
            .collect::<Vec<_>>();
        let shares = fair_shares(&needs, tokens, MIN_RESULT_TOKENS, TRUNCATION_MARKER_TOKENS);
        let mut cost = item_tokens(&self.call.1);
        for ((position, result), share) in self.results.into_iter().rev().zip(shares) {
            let result = shortened_result(result, share);
            cost += item_tokens(&result);
            selected.insert(position, result);
        }
        selected.insert(self.call.0, self.call.1);
        cost
    }
}

/// Calls with their results, newest first. A call without a result and a result without its
/// call stay out: the next request would be invalid. So do hosted tools and tool search, whose
/// output the new window declares again.
fn call_groups(
    history: &[ResponseItemEnvelope],
    region: Range<usize>,
    seen: &SeenInput,
    kept_elsewhere: impl Fn(&ResponseItemEnvelope) -> bool,
) -> Vec<CallGroup> {
    let mut groups = Vec::<CallGroup>::new();
    let mut incomplete = Vec::<bool>::new();
    for position in region {
        let envelope = &history[position];
        let excluded = is_compaction_output(envelope) || kept_elsewhere(envelope);
        if matches!(
            envelope.item,
            ResponseItem::FunctionCall { .. }
                | ResponseItem::CustomToolCall { .. }
                | ResponseItem::LocalShellCall { .. }
        ) {
            groups.push(CallGroup {
                call: (position, envelope.clone()),
                results: Vec::new(),
                unseen: false,
            });
            incomplete.push(excluded);
        } else if let Some(index) = groups
            .iter()
            .rposition(|group| is_matching_tool_output(&group.call.1.item, &envelope.item))
        {
            let group = &mut groups[index];
            group.unseen |= !seen.contains(position, envelope);
            group.results.push((position, without_media(envelope)));
            incomplete[index] |= excluded;
        }
    }
    let mut groups = groups
        .into_iter()
        .zip(incomplete)
        .filter(|(group, incomplete)| !incomplete && !group.results.is_empty())
        .map(|(group, _)| group)
        .collect::<Vec<_>>();
    groups.sort_by_key(|group| std::cmp::Reverse(group.results.last().map(|(last, _)| *last)));
    groups
}

/// Results the model has not seen come first and share the budget; the other calls follow,
/// newest first. The first call that does not fit ends the selection, so the steps never skip
/// a newer call for an older one. Only the newest call may shorten its results below the usual
/// limit to fit.
fn select_calls(
    groups: Vec<CallGroup>,
    mut left: usize,
    selected: &mut BTreeMap<usize, ResponseItemEnvelope>,
) {
    let (unseen, seen): (Vec<_>, Vec<_>) = groups.into_iter().partition(|group| group.unseen);
    let unseen_count = unseen.len();
    let mut committed = 0;
    let mut admitted = Vec::new();
    for group in unseen {
        let floor = group.fixed_tokens() + group.needed_tokens().min(MIN_UNSEEN_RESULTS_TOKENS);
        let newest_fits =
            admitted.is_empty() && group.fixed_tokens() + group.least_tokens() <= left;
        if committed + floor > left && !newest_fits {
            break;
        }
        committed += floor;
        admitted.push(group);
        if committed > left {
            break;
        }
    }
    let ended = admitted.len() < unseen_count || committed > left;
    let no_calls_yet = admitted.is_empty();
    let needs = admitted
        .iter()
        .map(CallGroup::needed_tokens)
        .collect::<Vec<_>>();
    let fixed: usize = admitted.iter().map(CallGroup::fixed_tokens).sum();
    let shares = fair_shares(
        &needs,
        left.saturating_sub(fixed),
        /*floor*/ 0,
        /*rest*/ 0,
    );
    for (group, share) in admitted.into_iter().zip(shares) {
        left = left.saturating_sub(group.keep(share, selected));
    }
    if ended {
        return;
    }
    for (index, group) in seen.into_iter().enumerate() {
        let (fixed, needed) = (group.fixed_tokens(), group.needed_tokens());
        if fixed + needed <= left {
            left = left.saturating_sub(group.keep(needed, selected));
            continue;
        }
        if index == 0 && no_calls_yet && fixed + group.least_tokens() <= left {
            group.keep(left - fixed, selected);
        }
        break;
    }
}

/// Splits `budget` between `needs`, listed newest first: small needs are met in full and the
/// others share equally. Once the shares would fall below `floor`, the oldest needs get only
/// `rest`.
fn fair_shares(needs: &[usize], budget: usize, floor: usize, rest: usize) -> Vec<usize> {
    let mut shares = needs
        .iter()
        .map(|need| *need.min(&rest))
        .collect::<Vec<_>>();
    let mut left = budget.saturating_sub(shares.iter().sum());
    let mut sharing = 0;
    let mut floors = 0;
    for need in needs {
        floors += need.min(&floor).saturating_sub(rest);
        if sharing > 0 && floors > left {
            break;
        }
        sharing += 1;
    }
    left += shares[..sharing].iter().sum::<usize>();
    let mut smallest_first = (0..sharing).collect::<Vec<_>>();
    smallest_first.sort_by_key(|index| needs[*index]);
    for (done, index) in smallest_first.into_iter().enumerate() {
        let share = needs[index].min(left / (sharing - done));
        shares[index] = share;
        left -= share;
    }
    shares
}

/// Cuts a message in the middle until the whole item costs at most `tokens`. Encrypted content
/// cannot be cut.
fn shortened_message(
    envelope: &ResponseItemEnvelope,
    tokens: usize,
) -> Option<ResponseItemEnvelope> {
    if item_tokens(envelope) <= tokens {
        return Some(envelope.clone());
    }
    let mut text_tokens = tokens;
    while text_tokens > 0 {
        let mut shortened = envelope.clone();
        match &mut shortened.item {
            ResponseItem::AgentMessage { content, .. } => {
                for part in content {
                    match part {
                        AgentMessageInputContent::InputText { text } => {
                            *text = truncate_text(text, TruncationPolicy::Tokens(text_tokens));
                        }
                        AgentMessageInputContent::EncryptedContent { .. } => return None,
                    }
                }
            }
            ResponseItem::Message {
                encrypted_content, ..
            } => {
                *encrypted_content = None;
                shortened = truncate_message_text_to_token_budget(shortened, text_tokens)?;
            }
            _ => return None,
        }
        let excess = item_tokens(&shortened).saturating_sub(tokens);
        if excess == 0 {
            return Some(shortened);
        }
        text_tokens = text_tokens.saturating_sub(excess);
    }
    None
}

/// Cuts the text of a result in the middle to `tokens`, never below its truncation marker: a
/// call must keep every result.
fn shortened_result(mut envelope: ResponseItemEnvelope, tokens: usize) -> ResponseItemEnvelope {
    if result_tokens(&envelope) <= tokens {
        return envelope;
    }
    if let Some(output) = result_payload_mut(&mut envelope.item)
        && let FunctionCallOutputBody::ContentItems(content) = &mut output.body
    {
        // Truncation keeps encrypted parts whole.
        for part in content {
            if matches!(part, FunctionCallOutputContentItem::EncryptedContent { .. }) {
                *part = FunctionCallOutputContentItem::InputText {
                    text: OMITTED_ENCRYPTED_OUTPUT.to_string(),
                };
            }
        }
    }
    if let Some(metadata) = &mut envelope.metadata {
        metadata.mark_retained_sources_incomplete();
    }
    let mut text_tokens = tokens;
    loop {
        let mut shortened = envelope.clone();
        if let Some(output) = result_payload_mut(&mut shortened.item) {
            truncate_function_output_payload(
                output,
                TruncationPolicy::Tokens(text_tokens),
                |_audio| 0,
            );
        }
        let excess = result_tokens(&shortened).saturating_sub(tokens);
        if excess == 0 || text_tokens == 0 {
            return shortened;
        }
        text_tokens = text_tokens.saturating_sub(excess);
    }
}

/// Media of a result was usually read once from a file, so the path in the call is enough.
fn without_media(envelope: &ResponseItemEnvelope) -> ResponseItemEnvelope {
    let mut envelope = envelope.clone();
    let mut replaced = false;
    if let Some(output) = result_payload_mut(&mut envelope.item)
        && let FunctionCallOutputBody::ContentItems(content) = &mut output.body
    {
        for part in content {
            let placeholder = match part {
                FunctionCallOutputContentItem::InputImage { .. } => OMITTED_IMAGE,
                FunctionCallOutputContentItem::InputAudio { .. } => OMITTED_AUDIO,
                FunctionCallOutputContentItem::InputText { .. }
                | FunctionCallOutputContentItem::EncryptedContent { .. } => continue,
            };
            *part = FunctionCallOutputContentItem::InputText {
                text: placeholder.to_string(),
            };
            replaced = true;
        }
    }
    // These describe the replaced parts by position or file id.
    if replaced && let Some(metadata) = &mut envelope.metadata {
        metadata.image_replay_sources.clear();
        metadata.file_audio_transcripts.clear();
        metadata.inline_audio_transcripts.clear();
        metadata.omitted_tool_audio_transcripts.clear();
    }
    envelope
}

fn result_payload_mut(item: &mut ResponseItem) -> Option<&mut FunctionCallOutputPayload> {
    match item {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => Some(output),
        _ => None,
    }
}

/// Tokens of a result without the ids and names around it.
fn result_tokens(envelope: &ResponseItemEnvelope) -> usize {
    let (call_id, name, namespace) = match &envelope.item {
        ResponseItem::FunctionCallOutput {
            call_id,
            name,
            namespace,
            ..
        } => (call_id.as_deref(), name.as_deref(), namespace.as_deref()),
        ResponseItem::CustomToolCallOutput { call_id, name, .. } => {
            (Some(call_id.as_str()), name.as_deref(), None)
        }
        _ => return 0,
    };
    let labels = [call_id, name, namespace]
        .into_iter()
        .flatten()
        .map(str::len)
        .sum::<usize>();
    item_tokens(envelope).saturating_sub(labels / 4)
}

fn item_tokens(envelope: &ResponseItemEnvelope) -> usize {
    usize::try_from(estimate_item_token_count(&envelope.item)).unwrap_or(0)
}

fn history_sequence(envelope: &ResponseItemEnvelope) -> Option<u64> {
    envelope.metadata.as_ref()?.history_sequence
}

/// The answer of a compaction request, recorded in the live history by the local path.
fn is_compaction_output(envelope: &ResponseItemEnvelope) -> bool {
    envelope
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.compaction_output)
}

/// The opaque item of a remote compaction or the summary of a local one, which has the user
/// role.
pub(crate) fn is_checkpoint(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::Compaction { .. } | ResponseItem::ContextCompaction { .. }
    ) || matches!(
        parse_turn_item(item),
        Some(TurnItem::UserMessage(user)) if is_summary_message(&user.message())
    )
}

fn is_user_message(envelope: &ResponseItemEnvelope) -> bool {
    !envelope
        .metadata
        .as_ref()
        .is_some_and(|metadata| metadata.realtime_session_end_input)
        && matches!(
            parse_turn_item(&envelope.item),
            Some(TurnItem::UserMessage(user)) if !is_summary_message(&user.message())
        )
}

fn is_agent_mail(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::AgentMessage { .. })
        // Older rollouts store agent mail as assistant messages.
        || matches!(item, ResponseItem::Message { role, content, .. }
            if role == "assistant" && InterAgentCommunication::is_message_content(content))
}

/// A message the user could read, except the answer of a compaction request.
fn is_visible_message(envelope: &ResponseItemEnvelope) -> bool {
    !is_compaction_output(envelope)
        && !is_agent_mail(&envelope.item)
        && last_assistant_message_from_item(&envelope.item, /*plan_mode*/ false).is_some()
}

fn is_reply(envelope: &ResponseItemEnvelope) -> bool {
    is_visible_message(envelope)
        || (!is_compaction_output(envelope)
            && matches!(
                envelope.item,
                ResponseItem::FunctionCall { .. }
                    | ResponseItem::CustomToolCall { .. }
                    | ResponseItem::LocalShellCall { .. }
                    | ResponseItem::ToolSearchCall { .. }
                    | ResponseItem::WebSearchCall { .. }
                    | ResponseItem::ImageGenerationCall { .. }
            ))
}

/// Input that can start a turn without the user: a goal, a wakeup or a recovery, a notification,
/// a hook prompt, or agent mail. An edit of the goal by the user is not one: its installer keeps
/// the edits the checkpoint did not see.
fn is_task_input(envelope: &ResponseItemEnvelope) -> bool {
    let item = &envelope.item;
    is_agent_mail(item)
        || is_background_notification_item(item)
        || matches!(parse_turn_item(item), Some(TurnItem::HookPrompt(_)))
        || (UserGoalUpdate::message_text(item).is_none()
            && matches!(item, ResponseItem::Message { role, content, .. }
            if role == "user"
                && all_text(content, |text| {
                    InternalModelContextFragment::matches_text(text)
                        || SubagentNotification::matches_text(text)
                        || AgentMessageBoardNotification::matches_text(text)
                })))
}

/// Interrupting a turn leaves this marker with the user or the developer role.
fn is_turn_aborted_marker(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, content, .. }
        if (role == "user" || role == "developer")
            && all_text(content, TurnAborted::matches_text))
}

fn all_text(content: &[ContentItem], matches: impl Fn(&str) -> bool) -> bool {
    !content.is_empty()
        && content
            .iter()
            .all(|part| matches!(part, ContentItem::InputText { text } if matches(text)))
}

/// UC1, R1.8: the history a child agent inherits from a checkpoint of its parent keeps neither
/// the note nor the parent's calls and interim messages, as it keeps none that the parent
/// recorded after the checkpoint. Checkpoints without the note are left to upstream's rules.
pub(crate) fn remove_steps_for_child(history: &mut Vec<ResponseItemEnvelope>) {
    if !history
        .iter()
        .any(|envelope| ContinuationNote::is_note(&envelope.item))
    {
        return;
    }
    history.retain(|envelope| {
        if envelope.child_retention() == Some(true) {
            return true;
        }
        match &envelope.item {
            ResponseItem::Message { role, phase, .. } if role == "assistant" => matches!(
                phase,
                Some(MessagePhase::PartialAnswer | MessagePhase::FinalAnswer)
            ),
            ResponseItem::FunctionCall { .. }
            | ResponseItem::CustomToolCall { .. }
            | ResponseItem::LocalShellCall { .. } => false,
            item => output_call_id(item).is_none() && !ContinuationNote::is_note(item),
        }
    });
}

#[cfg(test)]
#[path = "compact_continuation_fork_tests.rs"]
mod tests;
