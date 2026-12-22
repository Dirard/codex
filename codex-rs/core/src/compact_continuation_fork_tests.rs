use super::*;
use codex_history::CodexHarnessMetadata;
use codex_login::CodexAuth;
use codex_protocol::models::MessagePhase;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_utils_output_truncation::approx_token_count;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;

const TURN: &str = "turn-current";

/// Builds a history with sequences in order, as recording assigns them.
#[derive(Default)]
struct History {
    items: Vec<ResponseItemEnvelope>,
    sampled_through: Option<u64>,
}

impl History {
    fn push(mut self, item: Value) -> Self {
        let mut item = item;
        item["internal_chat_message_metadata_passthrough"] = json!({"turn_id": TURN});
        self.items.push(ResponseItemEnvelope {
            item: serde_json::from_value(item).expect("valid response item"),
            metadata: Some(CodexHarnessMetadata {
                history_sequence: Some(self.items.len() as u64 + 1),
                sampled_through_sequence: Some(0),
                ..Default::default()
            }),
        });
        self
    }

    fn in_turn(mut self, turn_id: &str) -> Self {
        let last = self.items.last_mut().expect("an item");
        let mut item = serde_json::to_value(&last.item).expect("json");
        item["internal_chat_message_metadata_passthrough"] = json!({"turn_id": turn_id});
        last.item = serde_json::from_value(item).expect("valid response item");
        self
    }

    fn user(self, text: &str) -> Self {
        self.push(message("user", text))
    }

    fn developer(self, text: &str) -> Self {
        self.push(message("developer", text))
    }

    fn assistant(self, text: &str) -> Self {
        self.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        }))
    }

    fn reasoning(self) -> Self {
        self.push(json!({"type": "reasoning", "summary": [], "encrypted_content": "thinking"}))
    }

    fn call(self, id: &str, input: &str) -> Self {
        self.push(json!({
            "type": "custom_tool_call",
            "call_id": id,
            "name": "exec",
            "input": input,
        }))
    }

    fn output(self, id: &str, output: impl Into<Value>) -> Self {
        self.push(json!({
            "type": "custom_tool_call_output",
            "call_id": id,
            "output": output.into(),
        }))
    }

    fn checkpoint(self) -> Self {
        self.push(json!({"type": "compaction", "encrypted_content": "sealed"}))
    }

    /// The output of the last item belongs to a compaction request.
    fn compaction_output(mut self) -> Self {
        let last = self.items.last_mut().expect("an item");
        last.metadata.get_or_insert_default().compaction_output = true;
        self
    }

    /// The model has received everything so far.
    fn sampled(mut self) -> Self {
        self.sampled_through = Some(self.items.len() as u64);
        self
    }

    fn build(mut self) -> Vec<ResponseItemEnvelope> {
        if let Some(sampled_through) = self.sampled_through {
            let last = self.items.last_mut().expect("an item");
            last.metadata
                .get_or_insert_default()
                .sampled_through_sequence = Some(sampled_through);
        }
        self.items
    }
}

fn message(role: &str, text: &str) -> Value {
    json!({
        "type": "message",
        "role": role,
        "content": [{"type": "input_text", "text": text}],
    })
}

/// `tokens` tokens of text that starts with `label`.
fn text(label: &str, tokens: usize) -> String {
    let mut text = format!("{label} ");
    text.push_str(&"x".repeat(tokens * 4 - text.len()));
    text
}

fn steps(history: &[ResponseItemEnvelope], budget: usize) -> Vec<ResponseItemEnvelope> {
    recent_steps(history, history.len(), |_| false, budget)
}

/// One line per item: its kind and the start of its text.
fn outline(items: &[ResponseItemEnvelope]) -> Vec<String> {
    items
        .iter()
        .map(|envelope| {
            let item = serde_json::to_value(&envelope.item).expect("json");
            let kind = match item["type"].as_str().expect("type") {
                "message" => item["role"].as_str().expect("role").to_string(),
                "custom_tool_call" => "call".to_string(),
                "custom_tool_call_output" => "result".to_string(),
                kind => kind.to_string(),
            };
            let text = match &envelope.item {
                ResponseItem::CustomToolCall { call_id, .. }
                | ResponseItem::CustomToolCallOutput { call_id, .. } => call_id.clone(),
                _ if ContinuationNote::is_note(&envelope.item) => "note".to_string(),
                _ => item["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default()
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            };
            format!("{kind} {text}").trim_end().to_string()
        })
        .collect()
}

fn total_tokens(items: &[ResponseItemEnvelope]) -> usize {
    items.iter().map(item_tokens).sum()
}

fn result_text(envelope: &ResponseItemEnvelope) -> String {
    let ResponseItem::CustomToolCallOutput { output, .. } = &envelope.item else {
        panic!("expected a result, got {envelope:?}");
    };
    output.body.to_text().expect("text result")
}

/// R1.3: messages take their half first, so calls that fill the budget do not push them out;
/// whole calls are kept newest first, and nothing before the last answered message is a step.
#[test]
fn messages_come_before_calls_and_newer_calls_before_older_ones() {
    let mut history = History::default()
        .user("old")
        .assistant("old-answer")
        .user("request")
        .assistant("plan");
    for index in 0..6 {
        let id = format!("call-{index}");
        history = history
            .call(&id, "run")
            .output(&id, text("log", 900))
            .assistant(&format!("status-{index}"));
    }
    let history = history.sampled().build();

    let kept = steps(&history, /*budget*/ 3_000);

    assert_eq!(
        outline(&kept),
        [
            "assistant plan",
            "assistant status-0",
            "assistant status-1",
            "assistant status-2",
            "call call-3",
            "result call-3",
            "assistant status-3",
            "call call-4",
            "result call-4",
            "assistant status-4",
            "call call-5",
            "result call-5",
            "assistant status-5",
        ]
    );
    assert!(total_tokens(&kept) <= 3_000);
}

/// R1.3: the newest message of the model is cut in the middle rather than dropped, and older
/// ones do not take its place.
#[test]
fn an_oversized_newest_message_is_cut_in_the_middle() {
    let long = format!("start {} finish", "x".repeat(40_000));
    let history = History::default()
        .user("request")
        .assistant("earlier")
        .assistant(&long)
        .sampled()
        .build();

    let kept = steps(&history, /*budget*/ 4_000);

    let [only] = kept.as_slice() else {
        panic!("expected one message, got {:?}", outline(&kept));
    };
    let text = last_assistant_message_from_item(&only.item, /*plan_mode*/ false).expect("text");
    assert!(text.starts_with("start "), "{text}");
    assert!(text.ends_with(" finish"), "{text}");
    assert!(text.contains("tokens truncated"), "{text}");
    assert!((1_900..=2_000).contains(&item_tokens(only)));
}

/// R1.3, R1.4: results the model has not seen share the budget, so parallel calls all stay.
#[test]
fn unseen_parallel_results_share_the_budget() {
    let mut history = History::default().user("request");
    for index in 0..5 {
        history = history.call(&format!("call-{index}"), "run");
    }
    history = history.sampled();
    for index in 0..5 {
        history = history.output(&format!("call-{index}"), text("log", 8_000));
    }
    let history = history.build();

    let kept = steps(&history, STEPS_TOKEN_BUDGET);

    assert_eq!(
        outline(&kept),
        [
            "call call-0",
            "call call-1",
            "call call-2",
            "call call-3",
            "call call-4",
            "result call-0",
            "result call-1",
            "result call-2",
            "result call-3",
            "result call-4",
        ]
    );
    for result in &kept[5..] {
        let tokens = result_tokens(result);
        assert!((4_500..=4_800).contains(&tokens), "{tokens}");
    }
    assert!(total_tokens(&kept) <= STEPS_TOKEN_BUDGET);
}

/// R1.3: a small unseen result leaves its part of the budget to a large one.
#[test]
fn a_small_unseen_result_leaves_room_for_a_large_one() {
    let history = History::default()
        .user("request")
        .call("large", "run")
        .call("small", "run")
        .sampled()
        .output("large", text("log", 9_000))
        .output("small", "ok")
        .build();

    let kept = steps(&history, /*budget*/ 10_000);

    let large = result_tokens(&kept[2]);
    assert!((7_900..=UNSEEN_RESULTS_TOKENS).contains(&large), "{large}");
    assert_eq!(result_text(&kept[3]), "ok");
}

/// R1.3: a call that does not fit ends the selection; its input is never cut, and older calls
/// do not take its place. The last message stays.
#[test]
fn a_call_larger_than_the_budget_ends_the_selection() {
    let history = History::default()
        .user("request")
        .call("older", "run")
        .output("older", "done")
        .assistant("writing")
        .call("huge", &text("patch", 6_000))
        .sampled()
        .output("huge", "done")
        .build();

    assert_eq!(
        outline(&steps(&history, /*budget*/ 3_000)),
        ["assistant writing"]
    );
    // The same for a call whose result the model already saw.
    let seen = History::default()
        .user("request")
        .call("older", "run")
        .output("older", "done")
        .assistant("writing")
        .call("huge", &text("patch", 6_000))
        .output("huge", "done")
        .sampled()
        .build();
    assert_eq!(
        outline(&steps(&seen, /*budget*/ 3_000)),
        ["assistant writing"]
    );
}

/// R1.3: only the newest call shortens its results further to fit.
#[test]
fn only_the_newest_call_shortens_its_results_to_fit() {
    let history = History::default()
        .user("request")
        .call("older", "run")
        .output("older", text("log", 900))
        .call("newest", &text("input", 300))
        .output("newest", text("log", 900))
        .sampled()
        .build();

    let kept = steps(&history, /*budget*/ 800);
    assert_eq!(outline(&kept), ["call newest", "result newest"]);
    assert!(result_text(&kept[1]).contains("tokens truncated"));
    assert!(total_tokens(&kept) <= 800);

    let kept = steps(&history, /*budget*/ 1_800);
    assert_eq!(outline(&kept), ["call newest", "result newest"]);
    assert_eq!(result_text(&kept[1]), text("log", 900));
}

/// R1.3, R1.4: `notify` gives one call many results. They stay together, and the limit covers
/// all of them: the newest keep text, the oldest only a marker.
#[test]
fn many_results_of_one_call_share_one_limit() {
    let mut history = History::default().user("request").call("cell", "run");
    for index in 0..64 {
        history = history.output("cell", text(&format!("note-{index}"), 100));
    }
    let history = history.sampled().build();

    let kept = steps(&history, STEPS_TOKEN_BUDGET);

    assert_eq!(kept.len(), 65);
    let results = kept[1..].iter().map(result_tokens).sum::<usize>();
    assert!(results <= SEEN_RESULTS_TOKENS, "{results}");
    assert!(result_text(&kept[64]).starts_with("note-63 x"));
    let oldest = result_text(&kept[1]);
    assert!(oldest.contains("tokens truncated"), "{oldest}");
    assert!(!oldest.contains("note-0"), "{oldest}");
}

/// R1.4: a result the model saw keeps 1,000 tokens and a new one 8,000; media become text, and
/// reasoning, context and other developer messages are no steps.
#[test]
fn results_are_limited_and_media_replaced() {
    let history = History::default()
        .user("request")
        .developer("<environment_context>")
        .reasoning()
        .call("seen", "run")
        .output("seen", text("log", 3_000))
        .call("image", "view")
        .output(
            "image",
            json!([
                {"type": "input_text", "text": "screenshot"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"},
                {"type": "input_audio", "audio_url": "data:audio/wav;base64,AAAA"},
            ]),
        )
        .call("new", "run")
        .sampled()
        .output("new", text("log", 12_000))
        .build();

    let kept = steps(&history, STEPS_TOKEN_BUDGET);

    assert_eq!(
        outline(&kept),
        [
            "call seen",
            "result seen",
            "call image",
            "result image",
            "call new",
            "result new",
        ]
    );
    let seen = result_tokens(&kept[1]);
    assert!((900..=SEEN_RESULTS_TOKENS).contains(&seen), "{seen}");
    assert_eq!(
        result_text(&kept[3]),
        format!("screenshot\n{OMITTED_IMAGE}\n{OMITTED_AUDIO}")
    );
    let new = result_tokens(&kept[5]);
    assert!((7_900..=UNSEEN_RESULTS_TOKENS).contains(&new), "{new}");
}

/// R1.4: a session of an older version has no sampling checkpoint, and resume writes 0 to its
/// items. Then a result is seen when the model answered after it.
#[test]
fn without_a_sampling_checkpoint_position_tells_what_was_seen() {
    let history = History::default()
        .user("request")
        .call("seen", "run")
        .output("seen", text("log", 3_000))
        .reasoning()
        .call("new", "run")
        .output("new", text("log", 3_000))
        .build();

    let kept = steps(&history, STEPS_TOKEN_BUDGET);

    assert!(result_tokens(&kept[1]) <= SEEN_RESULTS_TOKENS);
    assert_eq!(result_text(&kept[3]), text("log", 3_000));
}

/// R1.4: a call without a result and a result without its call would break the next request,
/// and the answer of the compaction request is no step.
#[test]
fn incomplete_calls_and_compaction_output_are_no_steps() {
    let history = History::default()
        .user("request")
        .output("orphan", "late")
        .call("running", "run")
        .assistant("working")
        .assistant("SUMMARY")
        .compaction_output()
        .build();

    assert_eq!(
        outline(&steps(&history, STEPS_TOKEN_BUDGET)),
        ["assistant working"]
    );
}

/// R1.4: items the window keeps anyway are not repeated, and their call goes with them.
#[test]
fn items_kept_elsewhere_are_not_repeated() {
    let history = History::default()
        .user("request")
        .call("pinned", "run")
        .output("pinned", "kept")
        .assistant("working")
        .sampled()
        .build();
    let kept = recent_steps(
        &history,
        history.len(),
        |envelope| history_sequence(envelope) == Some(3),
        STEPS_TOKEN_BUDGET,
    );
    assert_eq!(outline(&kept), ["assistant working"]);
}

fn wakeup(prompt: &str) -> Value {
    message(
        "user",
        &format!(
            "<codex_internal_context source=\"scheduled_wakeup\">\n{prompt}\n</codex_internal_context>"
        ),
    )
}

fn terminal_notification(report: &str) -> Value {
    message(
        "user",
        &format!(
            "<background_terminal_notification>\n{report}\n</background_terminal_notification>"
        ),
    )
}

fn agent_message(text: &str) -> Value {
    json!({
        "type": "agent_message",
        "author": "/root/worker",
        "recipient": "/root",
        "content": [{"type": "input_text", "text": text}],
    })
}

/// R1.4: the steps of a turn that no user message started hold its task and the newest input
/// after it, once each; a turn the user started has its task in the kept messages.
#[test]
fn the_task_of_an_automatic_turn_is_a_step() {
    for (name, task) in [
        ("wakeup", wakeup("check the deploy")),
        ("terminal", terminal_notification("session 1 exited")),
        (
            "agent",
            agent_message("Message Type: FINAL_ANSWER\nPayload:\nall green"),
        ),
    ] {
        let history = History::default()
            .user("request")
            .in_turn("turn-old")
            .assistant("answer")
            .in_turn("turn-old")
            .push(task.clone())
            .assistant("checking")
            .push(terminal_notification("session 2 exited"))
            .call("status", "run")
            .push(terminal_notification("session 3 exited"))
            .output("status", "ok")
            .sampled()
            .build();
        let kept = steps(&history, STEPS_TOKEN_BUDGET);
        let expected = [1, 2, 3, 5, 6, 7].map(|index: usize| history[index].item.clone());
        assert_eq!(
            kept.into_iter()
                .map(ResponseItemEnvelope::into_item)
                .collect::<Vec<_>>(),
            expected,
            "{name}"
        );
    }

    let user_turn = History::default()
        .user("request")
        .assistant("checking")
        .push(terminal_notification("session 2 exited"))
        .assistant("done")
        .sampled()
        .build();
    assert_eq!(
        outline(&steps(&user_turn, STEPS_TOKEN_BUDGET)),
        ["assistant checking", "assistant done"]
    );
}

/// R1.4: a message steered into an automatic turn ends the region, but not the task, also when
/// an earlier compaction moved that message before the steps.
#[test]
fn a_steered_message_does_not_hide_the_task() {
    let history = History::default()
        .push(wakeup("check the deploy"))
        .assistant("checking")
        .user("also the logs")
        .assistant("both")
        .sampled()
        .build();
    assert_eq!(
        outline(&steps(&history, STEPS_TOKEN_BUDGET)),
        ["user <codex_internal_context", "assistant both"]
    );

    let mut compacted = history;
    compacted.swap(0, 2);
    assert_eq!(
        outline(&steps(&compacted, STEPS_TOKEN_BUDGET)),
        [
            "assistant checking",
            "user <codex_internal_context",
            "assistant both"
        ]
    );
}

/// R1.4: a long task is cut to its limit and leaves room for the newest message; an encrypted
/// one cannot be cut and stays out.
#[test]
fn a_long_task_is_limited() {
    let long = text("inspect", 3_000);
    let history = History::default()
        .push(wakeup(&long))
        .assistant("checking")
        .sampled()
        .build();
    let kept = steps(&history, STEPS_TOKEN_BUDGET);
    assert_eq!(
        outline(&kept),
        ["user <codex_internal_context", "assistant checking"]
    );
    assert!(item_tokens(&kept[0]) <= SEEN_RESULTS_TOKENS);
    let task = serde_json::to_value(&kept[0].item).expect("json");
    assert!(InternalModelContextFragment::matches_text(
        task["content"][0]["text"].as_str().expect("text")
    ));

    let encrypted = History::default()
        .push(json!({
            "type": "agent_message",
            "author": "/root",
            "recipient": "/root/worker",
            "content": [{"type": "encrypted_content", "encrypted_content": "A".repeat(40_000)}],
        }))
        .assistant("checking")
        .sampled()
        .build();
    assert_eq!(
        outline(&steps(&encrypted, STEPS_TOKEN_BUDGET)),
        ["assistant checking"]
    );
}

const ABORTED: &str =
    "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>";

/// R1.4, R2.1: a message interrupted before any output is cancelled: it is not handled later,
/// and the marker stays among the steps, whichever role it has.
#[test]
fn an_interrupted_message_is_cancelled_and_its_marker_kept() {
    for role in ["user", "developer"] {
        let history = History::default()
            .user("request")
            .assistant("answer")
            .user("cancelled")
            .push(message(role, ABORTED))
            .build();
        assert_eq!(unanswered_from(&history), 4, "{role}");
        assert!(UnhandledInput::from_history(&history).0.is_empty());
        assert_eq!(
            outline(&steps(&history, STEPS_TOKEN_BUDGET)),
            [
                "assistant answer".to_string(),
                format!("{role} <turn_aborted>"),
            ]
        );
    }
}

/// R1.3, R2.1: after a failed turn and "go on" that failed too, the message is unanswered and
/// the work before it is still a step. Reasoning and the output of a compaction attempt are no
/// answer.
#[test]
fn an_unanswered_message_does_not_end_the_steps() {
    let history = History::default()
        .user("request")
        .assistant("plan")
        .call("build", "run")
        .output("build", "ok")
        .user("go on")
        .reasoning()
        .assistant("SUMMARY")
        .compaction_output()
        .build();

    assert_eq!(UnhandledInput::from_history(&history).0, HashSet::from([5]));
    assert_eq!(
        outline(&steps(&history, STEPS_TOKEN_BUDGET)),
        ["assistant plan", "call build", "result build"]
    );
}

/// R2.1: answered messages stay before the checkpoint even when they are newer than unread
/// mail, and without a sampling checkpoint an answer after the mail means it was read.
#[test]
fn answered_messages_stay_before_the_checkpoint() {
    let history = History::default()
        .push(agent_message("Message Type: MESSAGE\nold mail"))
        .user("one")
        .assistant("answer")
        .user("two")
        .assistant("answer")
        .user("three")
        .assistant("answer")
        .push(agent_message("Message Type: MESSAGE\nnew mail"))
        .user("four")
        .build();
    let unhandled = UnhandledInput::from_history(&history);
    assert_eq!(unhandled.0, HashSet::from([8, 9]));

    let checkpoint = History::default().checkpoint().build().remove(0);
    let checkpoint = ResponseItemEnvelope::new(checkpoint.into_item());
    let mut retained = history
        .iter()
        .filter(|envelope| !is_reply(envelope))
        .cloned()
        .collect::<Vec<_>>();
    // Upstream puts it before the first mail that has no delivery proof.
    retained.insert(0, checkpoint);
    let note =
        ResponseItemEnvelope::new(ContextualUserFragment::into(ContinuationNote::BetweenTurns));
    let placed = place_checkpoint(retained, &unhandled);
    let steps = recent_steps(
        &history,
        history.len(),
        |envelope| is_agent_mail(&envelope.item),
        STEPS_TOKEN_BUDGET,
    );
    let placed = insert_steps(placed, &steps);
    let placed = insert_note(placed, note, &unhandled);
    assert_eq!(
        outline(&placed),
        [
            "agent_message Message",
            "user one",
            "user two",
            "user three",
            "compaction",
            "assistant answer",
            "developer note",
            "agent_message Message",
            "user four",
        ]
    );
}

/// R1.3: a subagent may have no user message at all; then everything it did is a step, but an
/// earlier checkpoint and its note are not.
#[test]
fn steps_of_an_earlier_checkpoint_stay_without_its_note() {
    let note: ResponseItem = ContextualUserFragment::into(ContinuationNote::MidTurn);
    let history = History::default()
        .checkpoint()
        .assistant("earlier")
        .push(serde_json::to_value(note).expect("json"))
        .call("build", "run")
        .output("build", "ok")
        .sampled()
        .build();
    assert_eq!(
        outline(&steps(&history, STEPS_TOKEN_BUDGET)),
        ["assistant earlier", "call build", "result build"]
    );
}

/// R1.2: a background checkpoint keeps the live tail, so the steps end at its cutoff, and there
/// are none when the last answered message is in the tail.
#[test]
fn steps_end_at_the_background_cutoff() {
    let history = History::default()
        .user("request")
        .assistant("before")
        .assistant("after")
        .user("second")
        .assistant("answer")
        .sampled()
        .build();
    let up_to = |end: usize, cutoff: usize| {
        outline(&recent_steps(
            &history[..end],
            cutoff,
            |_| false,
            STEPS_TOKEN_BUDGET,
        ))
    };
    assert_eq!(up_to(3, 2), ["assistant before"]);
    assert!(up_to(5, 2).is_empty());
}

/// R1.2, R1.5: a background replacement is completed over the history it replaces, so a message
/// that joined the live tail after the steps were chosen still follows the note. When the steps
/// do not fit, only they are left out.
#[test]
fn a_prepared_replacement_is_completed_over_the_current_history() {
    let captured = History::default()
        .user("request")
        .call("build", "run")
        .sampled()
        .output("build", "ok");
    let current = History {
        items: captured.items.clone(),
        sampled_through: captured.sampled_through,
    }
    .user("late")
    .build();
    let captured = captured.build();
    let continuation = Continuation {
        history: &captured,
        steps_end: captured.len(),
        unhandled: UnhandledInput::from_history(&captured),
        note: ResponseItemEnvelope::new(ContextualUserFragment::into(ContinuationNote::MidTurn)),
        waiting_input_tokens: 0,
    };
    let steps = continuation.steps(CarryoverBudget::remote(/*with_steps*/ true), |_| false);
    let checkpoint = History::default().checkpoint().build().remove(0);
    let replacement = vec![
        current[0].clone(),
        ResponseItemEnvelope::new(checkpoint.into_item()),
        current[3].clone(),
    ];
    let complete = |fits: bool| {
        outline(
            &continuation.complete_prepared(&current, replacement.clone(), &steps, |items| {
                !fits && items.len() > replacement.len() + 1
            }),
        )
    };

    assert_eq!(
        complete(/*fits*/ true),
        [
            "user request",
            "compaction",
            "call build",
            "result build",
            "developer note",
            "user late",
        ]
    );
    assert_eq!(
        complete(/*fits*/ false),
        ["user request", "compaction", "developer note", "user late"]
    );
}

/// R1.5: how the budgets of a candidate follow from its total.
#[test]
fn carryover_budgets() {
    let remote = CarryoverBudget::remote(/*with_steps*/ true);
    assert_eq!(remote.total, 88_000);
    for (total, steps) in [(88_000, 24_000), (30_000, 10_000), (0, 0)] {
        let budget = CarryoverBudget { total, ..remote };
        assert_eq!(budget.steps(), steps);
        assert_eq!(budget.messages(steps), total - steps);
    }
    assert_eq!(remote.messages(/*steps_tokens*/ 1_000), 64_000);
    assert_eq!(
        CarryoverBudget::remote(/*with_steps*/ false).messages(/*steps_tokens*/ 0),
        64_000
    );

    for (limit, total) in [
        (Some(57_600), 14_400),
        (Some(100_000), 25_000),
        (Some(244_800), 88_000),
        (None, 88_000),
    ] {
        assert_eq!(CarryoverBudget::local(limit).total, total);
    }

    let mut budget = remote;
    budget.shrink(
        /*attempts*/ 1, /*carried_tokens*/ 30_000, /*overflow*/ 4_000,
    );
    assert_eq!(budget.total, 26_000);
    budget.shrink(
        /*attempts*/ 2, /*carried_tokens*/ 26_000, /*overflow*/ 30_000,
    );
    assert_eq!(budget.total, 0);
    let mut budget = remote;
    budget.shrink(
        /*attempts*/ 3, /*carried_tokens*/ 30_000, /*overflow*/ 1,
    );
    assert_eq!(budget.total, 0);
}

/// R1.4: shares are equal, a small need passes its rest on, and the floor protects the newest.
#[test]
fn fair_shares_prefer_the_newest_needs() {
    assert_eq!(fair_shares(&[10, 10], 30, 0, 0), [10, 10]);
    assert_eq!(fair_shares(&[100, 10, 100], 90, 0, 0), [40, 10, 40]);
    assert_eq!(fair_shares(&[100, 100, 100], 230, 100, 8), [100, 100, 8]);
    assert_eq!(fair_shares(&[100, 100], 20, 100, 8), [12, 8]);
    assert!(fair_shares(&[], 20, 100, 8).is_empty());
}

/// R1.6, R1.7: the notes are developer messages of their own kind and carry nothing that
/// changes between compactions.
#[test]
fn notes_are_annotated_developer_messages() {
    for note in [
        ContinuationNote::MidTurn,
        ContinuationNote::AgentMidTurn,
        ContinuationNote::BetweenTurns,
        ContinuationNote::OpenWork,
        ContinuationNote::AgentOpenWork,
    ] {
        let item: ResponseItem = ContextualUserFragment::into(note);
        assert!(ContinuationNote::is_note(&item));
        assert!(!is_task_input(&ResponseItemEnvelope::new(item.clone())));
        assert!(!crate::context_manager::is_user_turn_boundary(&item));
        let item = serde_json::to_value(&item).expect("json");
        assert_eq!(item["role"], "developer");
        assert_eq!(
            item["internal_chat_message_metadata_passthrough"]["content_item_kinds"],
            json!(["compaction.continuation"])
        );
        let text = item["content"][0]["text"].as_str().expect("text");
        assert!(!text.contains(|ch: char| ch.is_ascii_digit()), "{text}");
        assert!(approx_token_count(text) < 600);
    }
}

/// R1.8: a child inherits from a checkpoint with the note what it inherits from the parent's
/// ordinary history: messages and final answers, but no note, calls or interim messages.
#[test]
fn a_child_does_not_inherit_the_steps() {
    let mut history = History::default()
        .user("request")
        .checkpoint()
        .assistant("commentary")
        .call("build", "run")
        .output("build", "ok")
        .assistant("final")
        .build();
    for (index, phase) in [
        (2, MessagePhase::Commentary),
        (5, MessagePhase::FinalAnswer),
    ] {
        let ResponseItem::Message { phase: slot, .. } = &mut history[index].item else {
            panic!("expected a message");
        };
        *slot = Some(phase);
    }

    let mut without_note = history.clone();
    remove_steps_for_child(&mut without_note);
    assert_eq!(without_note, history);

    history.push(ResponseItemEnvelope::new(ContextualUserFragment::into(
        ContinuationNote::MidTurn,
    )));
    remove_steps_for_child(&mut history);
    assert_eq!(
        outline(&history),
        ["user request", "compaction", "assistant final"]
    );
}

/// R2.3: the phase chooses the note, and the turn corrects it where the phase does not tell
/// what comes next. In a child thread the open turn has a note of its own.
#[tokio::test]
async fn the_phase_and_the_turn_choose_the_note() {
    let (_session, mut turn) = crate::session::tests::make_session_and_context().await;
    turn.session_source = SessionSource::SubAgent(SubAgentSource::Other("child".to_string()));
    for (phase, expected) in [
        (CompactionPhase::MidTurn, ContinuationNote::AgentMidTurn),
        (CompactionPhase::PreTurn, ContinuationNote::BetweenTurns),
    ] {
        assert_eq!(ContinuationNote::for_phase(&turn, phase), expected);
    }

    turn.session_source = SessionSource::Cli;
    let note = |phase| ContinuationNote::for_phase(&turn, phase);
    use ContinuationNote::BetweenTurns;
    use ContinuationNote::MidTurn;
    assert_eq!(note(CompactionPhase::MidTurn), MidTurn);
    assert_eq!(note(CompactionPhase::PreTurn), BetweenTurns);

    set_model_owes_step(&turn, /*owes_step*/ false);
    assert_eq!(note(CompactionPhase::MidTurn), BetweenTurns);
    assert_eq!(note(CompactionPhase::PreTurn), BetweenTurns);

    set_model_owes_step(&turn, /*owes_step*/ true);
    assert_eq!(note(CompactionPhase::MidTurn), MidTurn);
    assert_eq!(note(CompactionPhase::PreTurn), MidTurn);
    assert_eq!(note(CompactionPhase::PostTurn), BetweenTurns);
    assert_eq!(note(CompactionPhase::StandaloneTurn), BetweenTurns);
}

/// R2.2: the reminder speaks to the reader of the thread, and there is none where the window
/// has neither a checkpoint nor steps: without the feature and after a token-budget reset.
#[tokio::test]
async fn the_reminder_needs_a_compacted_window() {
    let reminder = async |continuation, token_budget, source| {
        let (session, turn, _events) =
            crate::session::tests::make_session_and_context_with_auth_and_config_and_rx(
                CodexAuth::from_api_key("test"),
                Vec::new(),
                |config| {
                    for (feature, enabled) in [
                        (Feature::CompactionContinuation, continuation),
                        (Feature::TokenBudget, token_budget),
                    ] {
                        config
                            .features
                            .set_enabled(feature, enabled)
                            .expect("set feature");
                    }
                },
            )
            .await;
        let mut turn = Arc::into_inner(turn).expect("the only owner of the turn");
        turn.session_source = source;
        open_work_reminder(&session, &turn)
    };
    let child = SessionSource::SubAgent(SubAgentSource::Other("child".to_string()));
    let note = |note| Some(ContextualUserFragment::into(note));
    for (continuation, token_budget, source, expected) in [
        (
            true,
            false,
            SessionSource::Cli,
            note(ContinuationNote::OpenWork),
        ),
        (true, false, child, note(ContinuationNote::AgentOpenWork)),
        (true, true, SessionSource::Cli, None),
        (false, false, SessionSource::Cli, None),
    ] {
        let actual = reminder(continuation, token_budget, source).await;
        assert_eq!(actual, expected);
    }
}
