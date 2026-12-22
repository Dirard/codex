//! Fork: after a compaction the model goes on with its work instead of answering the last user
//! message again (`specs/compaction-continuation-2026-12-21.md`, `compaction_continuation`).
//!
//! The tests compare outlines of whole requests, because the order of the window is the
//! behavior: kept messages, checkpoint, latest steps, note, then only what is new.

use anyhow::Result;
use codex_core::CodexThread;
use codex_core::ForkSnapshot;
use codex_core::RecoverTurnRequest;
use codex_core::StartIfIdleSubmission;
use codex_core::StartThreadOptions;
use codex_core::TurnInputRequest;
use codex_core::compact::SUMMARIZATION_PROMPT;
use codex_core::compact::SUMMARY_PREFIX;
use codex_core::config::Config;
use codex_features::Feature;
use codex_history::InitialHistory;
use codex_history::RolloutItem;
use codex_login::CodexAuth;
use codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID;
use codex_models_manager::bundled_models_response;
use codex_prompts::LEGACY_SUMMARY_PREFIX;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSettingsOverrides;
use codex_protocol::turn_input::TurnInput;
use codex_protocol::user_input::UserInput;
use core_test_support::hooks::trust_discovered_hooks;
use core_test_support::responses::ResponsesRequest;
use core_test_support::responses::WebSocketRequest;
use core_test_support::responses::ev_assistant_message;
use core_test_support::responses::ev_completed;
use core_test_support::responses::ev_completed_with_tokens;
use core_test_support::responses::ev_exec_command_call;
use core_test_support::responses::ev_function_call;
use core_test_support::responses::ev_function_call_with_namespace;
use core_test_support::responses::ev_reasoning_item;
use core_test_support::responses::ev_response_created;
use core_test_support::responses::mount_response_handler;
use core_test_support::responses::mount_response_sequence;
use core_test_support::responses::mount_sse_sequence;
use core_test_support::responses::sse;
use core_test_support::responses::sse_failed;
use core_test_support::responses::sse_response;
use core_test_support::responses::start_mock_server;
use core_test_support::responses::start_websocket_server;
use core_test_support::responses::strip_metadata_from_json;
use core_test_support::skip_if_no_network;
use core_test_support::streaming_sse::StreamingSseChunk;
use core_test_support::streaming_sse::StreamingSseServer;
use core_test_support::streaming_sse::start_streaming_sse_server;
use core_test_support::test_codex::TestCodex;
use core_test_support::test_codex::TestCodexBuilder;
use core_test_support::test_codex::test_codex;
use core_test_support::wait_for_event;
use core_test_support::wait_for_event_match;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use test_case::test_case;
use tokio::sync::oneshot;
use wiremock::ResponseTemplate;

const MID_TURN: &str = "note mid_turn";
const BETWEEN_TURNS: &str = "note between_turns";
const OPEN_WORK: &str = "note open_work";
const CHECKPOINT: &str = "checkpoint";
const SUMMARY: &str = "SUMMARY_TEXT";
/// Over the auto-compaction limit of every test that compacts by reported usage.
const OVER_LIMIT: i64 = 200_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compactor {
    Remote,
    Local,
}

impl Compactor {
    fn response(self) -> String {
        match self {
            Self::Remote => sse(vec![
                compaction_output(SUMMARY),
                ev_completed_with_tokens("compact", /*total_tokens*/ 100),
            ]),
            Self::Local => sse(vec![
                ev_assistant_message("summary", SUMMARY),
                ev_completed_with_tokens("compact", /*total_tokens*/ 100),
            ]),
        }
    }

    fn is_request(self, input: &[Value]) -> bool {
        match self {
            Self::Remote => input
                .last()
                .is_some_and(|item| item["type"] == "compaction_trigger"),
            Self::Local => input
                .iter()
                .any(|item| message_text(item).is_some_and(|text| text == SUMMARIZATION_PROMPT)),
        }
    }
}

fn compaction_output(value: &str) -> Value {
    json!({"type": "response.output_item.done", "item": {
        "type": "compaction", "encrypted_content": value
    }})
}

/// The harness turns the fork's default-on features off, so each test turns this one on.
fn codex_with(compactor: Compactor, enabled: bool) -> TestCodexBuilder {
    test_codex()
        .with_auth(CodexAuth::create_dummy_chatgpt_auth_for_testing())
        .with_config(move |config| {
            if compactor == Compactor::Local {
                config.model_provider.name = "OpenAI (test)".to_string();
            }
            config.model_provider.supports_websockets = false;
            config.model_context_window = Some(200_000);
            config.model_auto_compact_token_limit = Some(100_000);
            config.update_plan_enabled = true;
            set_feature(config, Feature::EnableRequestCompression, false);
            set_feature(config, Feature::CompactionContinuation, enabled);
        })
}

fn set_feature(config: &mut Config, feature: Feature, enabled: bool) {
    config
        .features
        .set_enabled(feature, enabled)
        .expect("set feature");
}

/// A tool call that succeeds and leaves "Plan updated" in history.
fn plan_call(call_id: &str) -> Value {
    ev_function_call(
        call_id,
        "update_plan",
        r#"{"plan":[{"step":"build","status":"in_progress"}]}"#,
    )
}

fn message_text(item: &Value) -> Option<&str> {
    item["content"][0]["text"].as_str()
}

/// One line per item. Canonical context counts as one `context`; long texts are cut.
fn outline(input: &[Value]) -> Vec<String> {
    let mut lines = Vec::<String>::new();
    for item in input {
        let line = match item["type"].as_str().unwrap_or("message") {
            "message" => message_line(item),
            "agent_message" => format!("mail {}", short(message_text(item).unwrap_or_default())),
            "function_call" | "custom_tool_call" => {
                format!("call {}", item["call_id"].as_str().unwrap_or_default())
            }
            "function_call_output" | "custom_tool_call_output" => {
                format!("result {}", item["call_id"].as_str().unwrap_or_default())
            }
            "compaction" => CHECKPOINT.to_string(),
            "additional_tools" => "context".to_string(),
            kind => kind.to_string(),
        };
        if line != "context" || lines.last().is_none_or(|last| last != "context") {
            lines.push(line);
        }
    }
    lines
}

/// The outline where context updates between the messages do not matter.
fn without_context(input: &[Value]) -> Vec<String> {
    let mut lines = outline(input);
    lines.retain(|line| line != "context");
    lines
}

fn message_line(item: &Value) -> String {
    let role = item["role"].as_str().unwrap_or_default();
    let text = message_text(item).unwrap_or_default();
    if text.starts_with("<turn_aborted>") {
        "aborted".to_string()
    } else if text.starts_with("<compaction_continuation>") {
        assert_eq!(role, "developer");
        if text.contains("in the middle of your turn") {
            MID_TURN.to_string()
        } else if text.contains("arrived while Codex was compacting") {
            OPEN_WORK.to_string()
        } else {
            BETWEEN_TURNS.to_string()
        }
    } else if text.starts_with(SUMMARY_PREFIX) {
        CHECKPOINT.to_string()
    } else if text.starts_with("<background_terminal_notification>")
        || text.starts_with("<codex_internal_context")
    {
        "notification".to_string()
    } else if role == "developer"
        || (role == "user" && (text.starts_with('<') || text.starts_with("# AGENTS.md")))
    {
        "context".to_string()
    } else {
        format!("{role} {}", short(text))
    }
}

fn short(text: &str) -> String {
    text.chars().take(24).collect()
}

fn outlines(requests: &[ResponsesRequest]) -> Vec<Vec<String>> {
    requests
        .iter()
        .map(|request| outline(&request.input()))
        .collect()
}

fn text_input(text: &str) -> TurnInputRequest {
    TurnInputRequest::user_input(vec![UserInput::Text {
        text: text.to_string(),
        text_elements: Vec::new(),
    }])
}

async fn wait_for_turn_end(test: &TestCodex) {
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
    })
    .await;
}

/// Starts a turn that needs an idle thread, which reports the end of a turn shortly before it
/// is idle.
async fn start_when_idle<F>(start: impl Fn() -> F) -> Result<()>
where
    F: Future<Output = CodexResult<StartIfIdleSubmission>>,
{
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(start().await?, StartIfIdleSubmission::Started { .. }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    })
    .await?
}

async fn compact(test: &TestCodex) -> Result<()> {
    test.codex.submit(Op::Compact).await?;
    wait_for_turn_end(test).await;
    Ok(())
}

/// Ids, metadata and the working directory differ between two sessions with the same history.
fn comparable(test: &TestCodex, value: Value) -> Value {
    fn strip_ids(value: Value) -> Value {
        match value {
            Value::Array(values) => values.into_iter().map(strip_ids).collect(),
            Value::Object(mut map) => {
                map.remove("id");
                map.into_iter()
                    .map(|(key, value)| (key, strip_ids(value)))
                    .collect::<serde_json::Map<_, _>>()
                    .into()
            }
            value => value,
        }
    }
    let cwd = test.cwd_path().display().to_string();
    let text = strip_ids(strip_metadata_from_json(value)).to_string();
    serde_json::from_str(&text.replace(&cwd, "<CWD>")).expect("comparable JSON")
}

/// R1.2, R1.6, R1.9: a mid-turn compaction keeps the model's steps after the checkpoint and ends
/// with the note. With the feature off the window is upstream's. The compaction request is the
/// same either way, so its cached prefix is too.
#[test_case(Compactor::Remote)]
#[test_case(Compactor::Local)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mid_turn_compaction_keeps_the_latest_steps(compactor: Compactor) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut compaction_requests = Vec::new();
    for enabled in [true, false] {
        let server = start_mock_server().await;
        let mock = mount_sse_sequence(
            &server,
            vec![
                sse(vec![
                    ev_reasoning_item("thinking", &["plan"], &[]),
                    ev_assistant_message("reply", "I will build it."),
                    plan_call("plan"),
                    ev_completed_with_tokens("first", OVER_LIMIT),
                ]),
                compactor.response(),
                sse(vec![
                    ev_assistant_message("done", "Built."),
                    ev_completed_with_tokens("last", /*total_tokens*/ 100),
                ]),
            ],
        )
        .await;
        let test = codex_with(compactor, enabled).build(&server).await?;
        test.submit_turn("Build it.").await?;

        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        assert!(compactor.is_request(&requests[1].input()));
        let expected: &[&str] = if enabled {
            &[
                "context",
                "user Build it.",
                CHECKPOINT,
                "assistant I will build it.",
                "call plan",
                "result plan",
                MID_TURN,
            ]
        } else {
            &["context", "user Build it.", CHECKPOINT]
        };
        assert_eq!(outline(&requests[2].input()), expected);
        let body = requests[1].body_json();
        let request = json!({
            "input": body["input"],
            "instructions": body["instructions"],
            "tools": body["tools"],
        });
        compaction_requests.push(comparable(&test, request));
    }
    assert_eq!(compaction_requests[0], compaction_requests[1]);
    Ok(())
}

/// R1.7: the next compaction drops the note and keeps the steps, so a window has one note, and
/// resume and a fork before the next message replay the window as saved.
#[test_case(Compactor::Remote)]
#[test_case(Compactor::Local)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_note_per_window_survives_resume_and_rollback(compactor: Compactor) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let step = |id: &str| {
        sse(vec![
            ev_assistant_message(id, id),
            plan_call(&format!("call-{id}")),
            ev_completed_with_tokens(id, OVER_LIMIT),
        ])
    };
    let answer = |id: &str| {
        sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ])
    };
    let mock = mount_sse_sequence(
        &server,
        vec![
            step("one"),
            compactor.response(),
            step("two"),
            compactor.response(),
            answer("final"),
            answer("second"),
            answer("resumed"),
            answer("forked"),
        ],
    )
    .await;
    let test = codex_with(compactor, /*enabled*/ true)
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    let window = [
        "context",
        "user Build it.",
        CHECKPOINT,
        "assistant one",
        "call call-one",
        "result call-one",
        "assistant two",
        "call call-two",
        "result call-two",
        MID_TURN,
    ];
    assert_eq!(outline(&mock.requests()[4].input()), window);
    let installed = mock.requests()[4].input();

    test.submit_turn("Now test it.").await?;
    test.codex.shutdown_and_wait().await?;
    let home = Arc::clone(&test.home);
    let rollout_path = test
        .session_configured
        .rollout_path
        .clone()
        .expect("rollout path");
    let resumed = codex_with(compactor, /*enabled*/ true)
        .resume(&server, home, rollout_path.clone())
        .await?;
    resumed.submit_turn("Go on.").await?;
    let input = mock.requests()[6].input();
    assert_eq!(input[..installed.len()], installed[..]);
    assert_eq!(
        without_context(&input[installed.len()..]),
        [
            "assistant final",
            "user Now test it.",
            "assistant second",
            "user Go on.",
        ]
    );

    let forked = resumed
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::TruncateBeforeNthUserMessage(1),
            StartThreadOptions::new(resumed.config.clone()),
            rollout_path,
        )
        .await?;
    forked
        .thread
        .start_or_steer_turn(text_input("Something else."))
        .await?;
    wait_for_event(&forked.thread, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    assert_eq!(
        without_context(&mock.requests()[7].input()),
        window[1..]
            .iter()
            .copied()
            .chain(["assistant final", "user Something else."])
            .collect::<Vec<_>>()
    );
    Ok(())
}

fn chunk(gate: Option<oneshot::Receiver<()>>, events: Vec<Value>) -> StreamingSseChunk {
    StreamingSseChunk {
        gate,
        body: sse(events),
    }
}

/// A thread whose model answers through `server`, in request order and with gates.
async fn streaming_codex(
    server: &StreamingSseServer,
    builder: TestCodexBuilder,
) -> Result<(wiremock::MockServer, TestCodex)> {
    let config_server = start_mock_server().await;
    let base_url = format!("{}/v1", server.uri());
    let test = builder
        .with_config(move |config| config.model_provider.base_url = Some(base_url))
        .build(&config_server)
        .await?;
    Ok((config_server, test))
}

async fn streamed_inputs(server: &StreamingSseServer) -> Vec<Vec<Value>> {
    server
        .requests()
        .await
        .iter()
        .map(|body| {
            let body: Value = serde_json::from_slice(body).expect("request body");
            body["input"].as_array().expect("input").clone()
        })
        .collect()
}

/// R1.2: a background checkpoint puts the steps before its cutoff between the checkpoint and
/// the live tail, and the note after the tail. The task of the automatic turn stays in the tail.
/// R1.5: when the steps do not fit, it is installed without them and without another request.
#[test_case(/*steps_fit*/ true)]
#[test_case(/*steps_fit*/ false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn background_compaction_keeps_the_steps_before_its_cutoff(steps_fit: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (release_background, background_gate) = oneshot::channel();
    let (release_foreground, foreground_gate) = oneshot::channel();
    let draft = if steps_fit {
        "Drafted.".to_string()
    } else {
        format!("Drafted. {}", "x".repeat(/*n*/ 60_000))
    };
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![chunk(
            None,
            vec![
                plan_call("draft"),
                ev_completed_with_tokens("one", /*total_tokens*/ 100),
            ],
        )],
        vec![chunk(
            None,
            vec![
                ev_assistant_message("draft", &draft),
                ev_completed_with_tokens("two", /*total_tokens*/ 15_000),
            ],
        )],
        vec![chunk(
            Some(background_gate),
            vec![
                compaction_output(SUMMARY),
                ev_completed_with_tokens("compact", /*total_tokens*/ 100),
            ],
        )],
        vec![
            chunk(None, vec![ev_assistant_message("check", "Checking.")]),
            chunk(
                Some(foreground_gate),
                vec![
                    plan_call("check"),
                    ev_completed_with_tokens("three", /*total_tokens*/ 16_000),
                ],
            ),
        ],
        vec![chunk(
            None,
            vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("four", /*total_tokens*/ 100),
            ],
        )],
    ])
    .await;
    let builder = codex_with(Compactor::Remote, /*enabled*/ true).with_config(move |config| {
        set_feature(config, Feature::AsyncCompaction, true);
        config.async_compaction_threshold_percent = 5;
        config.model_auto_compact_token_limit = Some(BACKGROUND_LIMIT);
        config.base_instructions = Some("Work on the task.".to_string());
    });
    let (_config_server, test) = streaming_codex(&server, builder).await?;

    test.submit_text_turn(&format!("Draft it: {}", "o".repeat(32_000)))
        .await?;
    server.wait_for_request_count(/*count*/ 3).await;
    start_when_idle(|| {
        let input = TurnInput::ResponseItem(wakeup("Check the draft."));
        test.codex.start_turn_if_idle(TurnInputRequest::new(input))
    })
    .await?;
    server.wait_for_request_count(/*count*/ 4).await;
    release_background.send(()).expect("release background");
    test.codex.wait_for_background_compaction_for_test().await;
    release_foreground.send(()).expect("release foreground");
    server.wait_for_request_count(/*count*/ 5).await;
    wait_for_turn_end(&test).await;

    let inputs = streamed_inputs(&server).await;
    assert_eq!(inputs.len(), 5);
    let steps: &[&str] = if steps_fit {
        &["call draft", "result draft", "assistant Drafted."]
    } else {
        &[]
    };
    let expected = ["context", "user Draft it: oooooooooooooo", CHECKPOINT]
        .iter()
        .chain(steps)
        .chain(&[
            "notification",
            "assistant Checking.",
            "call check",
            "result check",
            MID_TURN,
        ])
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(outline(&inputs[4]), expected);
    Ok(())
}

/// Three quarters of it hold the instructions, the tools, a message of 8,000 tokens and a short
/// tail, but not steps of 12,000 tokens as well.
const BACKGROUND_LIMIT: i64 = 24_000;

fn wakeup(prompt: &str) -> ResponseItem {
    serde_json::from_value(json!({
        "type": "message",
        "role": "user",
        "content": [{
            "type": "input_text",
            "text": format!(
                "<codex_internal_context source=\"scheduled_wakeup\">\n{prompt}\n</codex_internal_context>"
            ),
        }],
    }))
    .expect("wakeup item")
}

/// The history estimate of the installed window, as the first `TokenCount` after a compaction
/// reports it, plus the tools the next request sends outside history.
fn window_tokens(estimate: i64, request: &ResponsesRequest) -> i64 {
    let tools = request.body_json()["tools"].to_string().len();
    estimate + i64::try_from(tools / 4).expect("tool tokens")
}

/// R1.5: with long kept messages and steps the remote candidate shrinks until it leaves a
/// quarter of a small window free; the newest reply and the latest call survive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_candidate_with_steps_leaves_headroom_in_a_small_window() -> Result<()> {
    skip_if_no_network!(Ok(()));
    const LIMIT: i64 = 60_000;
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("old", "Noted."),
                ev_completed_with_tokens("zero", /*total_tokens*/ 100),
            ]),
            sse(vec![
                ev_assistant_message("early", &format!("Early {}", "e".repeat(40_000))),
                plan_call("early"),
                ev_completed_with_tokens("one", /*total_tokens*/ 1_000),
            ]),
            sse(vec![
                ev_assistant_message("latest", "Latest."),
                plan_call("latest"),
                ev_completed_with_tokens("two", OVER_LIMIT),
            ]),
            Compactor::Remote.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_config(|config| {
            config.model_context_window = Some(LIMIT);
            config.model_auto_compact_token_limit = Some(LIMIT);
        })
        .build(&server)
        .await?;
    test.submit_turn(&format!("Old {}", "o".repeat(160_000)))
        .await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    wait_for_event(&test.codex, is_compaction_start).await;
    let estimate = wait_for_event_match(&test.codex, reported_tokens).await;
    wait_for_turn_end(&test).await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(
        without_context(&requests[4].input()),
        [
            "user Old oooooooooooooooooooo",
            "user Build it.",
            CHECKPOINT,
            "call early",
            "result early",
            "assistant Latest.",
            "call latest",
            "result latest",
            MID_TURN,
        ]
    );
    let used = window_tokens(estimate, &requests[4]);
    assert!(used <= LIMIT - LIMIT / 4, "{used}");
    Ok(())
}

fn is_compaction_start(event: &EventMsg) -> bool {
    matches!(event, EventMsg::ItemStarted(event)
        if matches!(event.item, codex_protocol::items::TurnItem::ContextCompaction(_)))
}

/// The estimate a compaction reports for the window it installed carries no input tokens.
fn reported_tokens(event: &EventMsg) -> Option<i64> {
    let EventMsg::TokenCount(event) = event else {
        return None;
    };
    let usage = &event.info.as_ref()?.last_token_usage;
    (usage.input_tokens == 0 && usage.total_tokens > 1_000).then_some(usage.total_tokens)
}

/// R1.5: in a small window the local path starts with a quarter of the limit and rebuilds
/// until the headroom is free, without another summary request. A provider that reports no
/// usage makes the thread estimate its context, so a window installed too full would compact
/// again before the next step.
#[test_case(/*context_window*/ 32_000)]
#[test_case(/*context_window*/ 64_000)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_compaction_leaves_headroom_in_a_small_window(context_window: i64) -> Result<()> {
    skip_if_no_network!(Ok(()));
    const STEPS: usize = 30;
    let server = start_mock_server().await;
    let step = AtomicUsize::new(0);
    let mock = mount_response_handler(&server, move |request| {
        if Compactor::Local.is_request(&request.input()) {
            return sse_response(Compactor::Local.response());
        }
        let step = step.fetch_add(1, Ordering::SeqCst);
        sse_response(sse(if step < STEPS {
            vec![
                ev_exec_command_call(&format!("step-{step}"), "python3 -c \"print('x' * 9000)\""),
                ev_completed("step"),
            ]
        } else {
            vec![ev_assistant_message("done", "Done."), ev_completed("done")]
        }))
    })
    .await;
    let test = codex_with(Compactor::Local, /*enabled*/ true)
        .with_config(move |config| {
            config.model_context_window = Some(context_window);
            config.model_auto_compact_token_limit = None;
            config.base_instructions = Some("Work on the task.".to_string());
        })
        .build(&server)
        .await?;
    test.submit_turn("Run every step.").await?;

    let requests = mock.requests();
    let compactions = requests
        .iter()
        .enumerate()
        .filter(|(_, request)| Compactor::Local.is_request(&request.input()))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), compactions.len() + STEPS + 1);
    assert!(!compactions.is_empty());
    for pair in compactions.windows(2) {
        assert!(
            pair[1] - pair[0] > 2,
            "compacted again at once: {compactions:?}"
        );
    }
    let window = outline(&requests[compactions[0] + 1].input());
    let last_step = compactions[0] - 1;
    assert_eq!(
        window[window.len() - 3..],
        [
            format!("call step-{last_step}"),
            format!("result step-{last_step}"),
            MID_TURN.to_string(),
        ]
    );
    Ok(())
}

/// R1.5: the message that starts a turn joins the window of the compaction before it at once.
/// Steps that leave the headroom can still push a long message over a small window, so they
/// leave it room as well.
#[test_case(Compactor::Remote, /*message_chars*/ 80_000)]
#[test_case(Compactor::Local, /*message_chars*/ 90_000)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steps_leave_room_for_the_message_that_waits(
    compactor: Compactor,
    message_chars: usize,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    const WINDOW: i64 = 32_000;
    /// Codex keeps 5 % of the window of a model in reserve.
    const USABLE_WINDOW: usize = 30_400;
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("built", &format!("Built {}", "b".repeat(60_000))),
                ev_completed_with_tokens("first", /*total_tokens*/ 25_000),
            ]),
            compactor.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(compactor, /*enabled*/ true)
        .with_config(|config| {
            config.model_context_window = Some(WINDOW);
            config.model_auto_compact_token_limit = None;
        })
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    test.submit_turn(&format!("Read {}", "r".repeat(message_chars)))
        .await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        without_context(&requests[2].input()),
        [
            "user Build it.",
            CHECKPOINT,
            "assistant Built bbbbbbbbbbbbbbbbbb",
            BETWEEN_TURNS,
            "user Read rrrrrrrrrrrrrrrrrrr",
        ]
    );
    // As the context is estimated: the texts of the input, the instructions and the tools.
    let texts = requests[2]
        .input()
        .iter()
        .filter_map(|item| item["content"].as_array())
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .map(str::len)
        .sum::<usize>();
    let body = requests[2].body_json();
    let instructions = body["instructions"].as_str().unwrap_or_default().len();
    let used = (texts + instructions + body["tools"].to_string().len()) / 4;
    assert!(used <= USABLE_WINDOW, "{used}");
    Ok(())
}

/// R1.8: a child that inherits the parent's history gets its messages and the checkpoint, but
/// neither the note nor the parent's calls and interim messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forked_child_does_not_inherit_the_steps_and_the_note() -> Result<()> {
    skip_if_no_network!(Ok(()));
    const CHILD_TASK: &str = "Check the changelog.";
    let server = start_mock_server().await;
    let commentary = json!({"type": "response.output_item.done", "item": {
        "type": "message", "role": "assistant", "id": "msg_plan", "phase": "commentary",
        "content": [{"type": "output_text", "text": "I will delegate."}],
    }});
    let mock = mount_response_handler(&server, move |request| {
        let input = request.input();
        let lines = outline(&input);
        let has = |line: &str| lines.iter().any(|other| other == line);
        let events = if Compactor::Remote.is_request(&input) {
            return sse_response(Compactor::Remote.response());
        } else if has("user Check the changelog.") {
            vec![
                ev_assistant_message("child", "Checked."),
                ev_completed_with_tokens("child", /*total_tokens*/ 100),
            ]
        } else if has("result spawn") {
            vec![
                ev_assistant_message("done", "Delegated."),
                ev_completed_with_tokens("done", /*total_tokens*/ 100),
            ]
        } else if has(MID_TURN) {
            vec![
                ev_function_call_with_namespace(
                    "spawn",
                    "multi_agent_v1",
                    "spawn_agent",
                    &json!({"message": CHILD_TASK, "fork_context": true}).to_string(),
                ),
                ev_completed_with_tokens("spawn", /*total_tokens*/ 100),
            ]
        } else {
            vec![
                commentary.clone(),
                plan_call("plan"),
                ev_completed_with_tokens("first", OVER_LIMIT),
            ]
        };
        sse_response(sse(events))
    })
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_config(|config| set_feature(config, Feature::Collab, true))
        .build(&server)
        .await?;
    test.submit_turn("Release it.").await?;

    let child = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let child = outlines(&mock.requests())
                .into_iter()
                .find(|lines| lines.iter().any(|line| line == "user Check the changelog."));
            if let Some(child) = child {
                return child;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    let child = child
        .iter()
        .map(String::as_str)
        .filter(|line| *line != "context")
        .collect::<Vec<_>>();
    assert_eq!(
        child,
        ["user Release it.", CHECKPOINT, "user Check the changelog."]
    );
    Ok(())
}

/// R1.9: Guardian reviewers keep their window whatever the feature says.
#[test_case(Compactor::Remote)]
#[test_case(Compactor::Local)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_guardian_window_does_not_change(compactor: Compactor) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut windows = Vec::new();
    for enabled in [true, false] {
        let server = start_mock_server().await;
        let answer = |id: &str| {
            sse(vec![
                ev_assistant_message(id, "allow"),
                ev_completed_with_tokens(id, /*total_tokens*/ 100),
            ])
        };
        let mock = mount_sse_sequence(
            &server,
            vec![answer("one"), compactor.response(), answer("two")],
        )
        .await;
        let test = codex_with(compactor, enabled).build(&server).await?;
        let reviewer = test
            .thread_manager
            .start_thread(StartThreadOptions {
                session_source: Some(SessionSource::SubAgent(SubAgentSource::Other(
                    "guardian".to_string(),
                ))),
                ..test.start_thread_options().await
            })
            .await?
            .thread;
        let turn_end = |event: &EventMsg| matches!(event, EventMsg::TurnComplete(event) if event.error.is_none());
        reviewer
            .start_or_steer_turn(text_input("Review one."))
            .await?;
        wait_for_event(&reviewer, turn_end).await;
        reviewer.submit(Op::Compact).await?;
        wait_for_event(&reviewer, turn_end).await;
        reviewer
            .start_or_steer_turn(text_input("Review two."))
            .await?;
        wait_for_event(&reviewer, turn_end).await;
        let requests = mock.requests();
        assert_eq!(requests.len(), 3);
        windows.push(comparable(&test, Value::Array(requests[2].input())));
    }
    assert_eq!(windows[0], windows[1]);
    let window = outline(windows[0].as_array().expect("input"));
    assert!(window.iter().any(|line| line == CHECKPOINT), "{window:?}");
    assert!(
        !window.iter().any(|line| line.starts_with("note ")),
        "{window:?}"
    );
    Ok(())
}

/// R1.10: the marker of an interruption follows the mid-turn note, in the thread itself and in
/// a fork of the unfinished turn, so both histories show that the turn is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interruption_after_the_note_is_visible() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (_hold, gate) = oneshot::channel();
    let answer = || {
        vec![chunk(
            None,
            vec![
                ev_assistant_message("other", "Other."),
                ev_completed_with_tokens("other", /*total_tokens*/ 100),
            ],
        )]
    };
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![chunk(
            None,
            vec![
                plan_call("plan"),
                ev_completed_with_tokens("first", OVER_LIMIT),
            ],
        )],
        vec![StreamingSseChunk {
            gate: None,
            body: Compactor::Remote.response(),
        }],
        vec![chunk(Some(gate), Vec::new())],
        answer(),
        answer(),
    ])
    .await;
    let (_config_server, test) =
        streaming_codex(&server, codex_with(Compactor::Remote, /*enabled*/ true)).await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    server.wait_for_request_count(/*count*/ 3).await;

    test.codex.ensure_rollout_materialized().await;
    test.codex.flush_rollout().await?;
    let forked = test
        .thread_manager
        .fork_legacy_thread(
            ForkSnapshot::Interrupted,
            StartThreadOptions::new(test.config.clone()),
            test.codex.rollout_path().expect("rollout path"),
        )
        .await?
        .thread;
    forked
        .start_or_steer_turn(text_input("What is this?"))
        .await?;
    server.wait_for_request_count(/*count*/ 4).await;

    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    test.codex
        .start_or_steer_turn(text_input("What is this?"))
        .await?;
    server.wait_for_request_count(/*count*/ 5).await;

    let inputs = streamed_inputs(&server).await;
    for input in &inputs[3..] {
        assert_eq!(
            without_context(input),
            [
                "user Build it.",
                CHECKPOINT,
                "call plan",
                "result plan",
                MID_TURN,
                "aborted",
                "user What is this?",
            ]
        );
    }
    Ok(())
}

/// R1.3, R2.1, R2.3: a turn failed after some work, and "Go on." failed too, after reasoning
/// alone. The work stays among the steps, and the unanswered message follows the note.
#[test_case(Compactor::Remote)]
#[test_case(Compactor::Local)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_message_follows_the_note(compactor: Compactor) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let failure = |mut events: Vec<Value>| {
        let failed = sse_failed("failed", "invalid_prompt", "Invalid request.");
        events.insert(
            0,
            json!({"type": "response.created", "response": {"id": "failed"}}),
        );
        format!("{}{failed}", sse(events))
    };
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("reply", "I will build it."),
                plan_call("plan"),
                ev_completed_with_tokens("first", /*total_tokens*/ 100),
            ]),
            failure(Vec::new()),
            failure(vec![ev_reasoning_item("thinking", &["go on"], &[])]),
            compactor.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(compactor, /*enabled*/ true)
        .build(&server)
        .await?;
    for text in ["Build it.", "Go on."] {
        test.codex.start_or_steer_turn(text_input(text)).await?;
        wait_for_turn_end(&test).await;
    }
    compact(&test).await?;
    test.codex.start_or_steer_turn(text_input("Hello?")).await?;
    wait_for_turn_end(&test).await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 5);
    assert_eq!(
        outline(&requests[4].input()),
        [
            "context",
            "user Build it.",
            CHECKPOINT,
            "assistant I will build it.",
            "call plan",
            "result plan",
            "context",
            BETWEEN_TURNS,
            "user Go on.",
            "user Hello?",
        ]
    );
    Ok(())
}

/// R2.1: a message interrupted before any output is cancelled: it stays before the checkpoint,
/// the marker is among the steps, and only the new message follows the note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_message_stays_before_the_checkpoint() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse_response(sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ]))
    };
    let mock = mount_response_sequence(
        &server,
        vec![
            answer("one"),
            answer("never").set_delay(Duration::from_secs(60)),
            sse_response(Compactor::Remote.response()),
            answer("two"),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    test.codex
        .start_or_steer_turn(text_input("Drop it."))
        .await?;
    wait_for_requests(&mock, /*count*/ 2).await?;
    test.codex.submit(Op::Interrupt).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnAborted(_))
    })
    .await;
    compact(&test).await?;
    test.submit_turn("Hello?").await?;

    assert_eq!(
        outline(&mock.requests()[3].input()),
        [
            "context",
            "user Build it.",
            "context",
            "user Drop it.",
            CHECKPOINT,
            "assistant one",
            "aborted",
            BETWEEN_TURNS,
            "user Hello?",
        ]
    );
    Ok(())
}

async fn wait_for_requests(
    mock: &core_test_support::responses::ResponseMock,
    count: usize,
) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(20), async {
        while mock.requests().len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    Ok(())
}

fn saved_message(role: &str, text: &str) -> Value {
    let kind = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    json!({"type": "message", "role": role, "content": [{"type": kind, "text": text}]})
}

/// A thread over a history without the metadata that newer versions record.
async fn older_session(test: &TestCodex, items: Vec<Value>) -> Result<Arc<CodexThread>> {
    let items = items
        .into_iter()
        .map(|item| {
            serde_json::from_value::<ResponseItem>(item)
                .map(|item| RolloutItem::ResponseItem(item.into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let thread = test
        .thread_manager
        .fork_thread_from_history(
            ForkSnapshot::Interrupted,
            test.start_thread_options().await,
            InitialHistory::Forked(items),
        )
        .await?;
    Ok(thread.thread)
}

/// R2.1: a session of an older version proves no delivery, so its first mail counts as unread
/// for retention. The messages answered after that mail still stay before the note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answered_messages_of_an_older_session_stay_before_the_note() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            Compactor::Remote.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .build(&server)
        .await?;
    let mut items = vec![json!({
        "type": "agent_message",
        "author": "/root/worker",
        "recipient": "/root",
        "content": [{"type": "input_text", "text": "Message Type: NEW_TASK\nReport."}],
    })];
    for text in ["One.", "Two.", "Three."] {
        items.push(saved_message("user", text));
        items.push(saved_message("assistant", "Answered."));
    }
    let thread = older_session(&test, items).await?;
    let turn_end = |event: &EventMsg| matches!(event, EventMsg::TurnComplete(_));
    thread.submit(Op::Compact).await?;
    wait_for_event(&thread, turn_end).await;
    thread.start_or_steer_turn(text_input("Four.")).await?;
    wait_for_event(&thread, turn_end).await;

    assert_eq!(
        outline(&mock.requests()[1].input()),
        [
            "context",
            "mail Message Type: NEW_TASK\nR",
            "user One.",
            "user Two.",
            "context",
            "user Three.",
            CHECKPOINT,
            "assistant Answered.",
            // The snapshot has no turn boundaries, so the fork closes it as an open turn.
            "aborted",
            BETWEEN_TURNS,
            "user Four.",
        ]
    );
    Ok(())
}

/// R3.3: the summary of a session saved with upstream's prefix is a checkpoint, not a message of
/// the user, so the next compaction replaces it on both paths.
#[test_case(Compactor::Remote)]
#[test_case(Compactor::Local)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_summary_with_the_old_prefix_is_no_user_message(compactor: Compactor) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            compactor.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(compactor, /*enabled*/ true)
        .build(&server)
        .await?;
    let thread = older_session(
        &test,
        vec![
            saved_message("user", "One."),
            saved_message("user", &format!("{LEGACY_SUMMARY_PREFIX}\nOLD_SUMMARY")),
            saved_message("user", "Two."),
            saved_message("assistant", "Answered."),
        ],
    )
    .await?;
    let turn_end = |event: &EventMsg| matches!(event, EventMsg::TurnComplete(_));
    thread.submit(Op::Compact).await?;
    wait_for_event(&thread, turn_end).await;
    thread.start_or_steer_turn(text_input("Three.")).await?;
    wait_for_event(&thread, turn_end).await;

    let requests = mock.requests();
    assert!(requests[0].body_contains_text("OLD_SUMMARY"));
    assert_eq!(
        without_context(&requests[1].input()),
        [
            "user One.",
            "user Two.",
            CHECKPOINT,
            "assistant Answered.",
            "aborted",
            BETWEEN_TURNS,
            "user Three.",
        ]
    );
    Ok(())
}

/// R1.1, R2.1: a tool call settles a message, so a question that the model has only started to
/// look into stays before the checkpoint. The note must not call it closed, or the turn ends
/// without an answer to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_note_does_not_close_a_question_without_an_answer() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (release_build, build_gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![chunk(
            Some(build_gate),
            vec![
                plan_call("build"),
                ev_completed_with_tokens("first", /*total_tokens*/ 100),
            ],
        )],
        vec![chunk(
            None,
            vec![
                plan_call("look"),
                ev_completed_with_tokens("second", OVER_LIMIT),
            ],
        )],
        vec![StreamingSseChunk {
            gate: None,
            body: Compactor::Remote.response(),
        }],
        vec![chunk(
            None,
            vec![
                ev_assistant_message("done", "Port 8080. Built."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ],
        )],
    ])
    .await;
    let builder = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_config(|config| set_feature(config, Feature::InstantInterrupt, false));
    let (_config_server, test) = streaming_codex(&server, builder).await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    server.wait_for_request_count(/*count*/ 1).await;
    test.codex
        .start_or_steer_turn(text_input("Which port is it?"))
        .await?;
    release_build.send(()).expect("release build");
    wait_for_turn_end(&test).await;

    let inputs = streamed_inputs(&server).await;
    assert_eq!(inputs.len(), 4);
    assert_eq!(
        without_context(&inputs[3]),
        [
            "user Build it.",
            "user Which port is it?",
            CHECKPOINT,
            "call look",
            "result look",
            MID_TURN,
        ]
    );
    let note = inputs[3].last().and_then(message_text).expect("the note");
    assert!(
        note.contains("a missing reply alone does not make a message above an open request"),
        "{note}"
    );
    Ok(())
}

/// R2.2: a message sent during a mid-turn compaction follows the note, once. With
/// `InstantInterrupt` the next request carries it, and a reminder of the open work follows it;
/// otherwise the model takes its step first and needs none.
#[test_case(/*instant_interrupt*/ true)]
#[test_case(/*instant_interrupt*/ false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_sent_during_compaction_follows_the_note(instant_interrupt: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (release_compaction, compaction_gate) = oneshot::channel();
    let answer = |id: &str| {
        vec![chunk(
            None,
            vec![
                ev_assistant_message(id, id),
                ev_completed_with_tokens(id, /*total_tokens*/ 100),
            ],
        )]
    };
    let mut responses = vec![
        vec![chunk(
            None,
            vec![
                plan_call("plan"),
                ev_completed_with_tokens("first", OVER_LIMIT),
            ],
        )],
        vec![StreamingSseChunk {
            gate: Some(compaction_gate),
            body: Compactor::Remote.response(),
        }],
    ];
    if !instant_interrupt {
        responses.push(vec![chunk(
            None,
            vec![
                plan_call("step"),
                ev_completed_with_tokens("step", /*total_tokens*/ 100),
            ],
        )]);
    }
    responses.push(answer("done"));
    let (server, _completions) = start_streaming_sse_server(responses).await;
    let builder = codex_with(Compactor::Remote, /*enabled*/ true).with_config(move |config| {
        set_feature(config, Feature::InstantInterrupt, instant_interrupt);
    });
    let (_config_server, test) = streaming_codex(&server, builder).await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    server.wait_for_request_count(/*count*/ 2).await;
    test.codex
        .start_or_steer_turn(text_input("Add logs."))
        .await?;
    release_compaction.send(()).expect("release compaction");
    wait_for_turn_end(&test).await;

    let inputs = streamed_inputs(&server).await;
    let window = [
        "context",
        "user Build it.",
        CHECKPOINT,
        "call plan",
        "result plan",
        MID_TURN,
    ];
    let (step, reminder): (&[&str], &[&str]) = if instant_interrupt {
        (&[], &[OPEN_WORK])
    } else {
        assert_eq!(outline(&inputs[2]), window);
        (&["call step", "result step"], &[])
    };
    let expected = window
        .iter()
        .chain(step)
        .chain(&["user Add logs."])
        .chain(reminder)
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(outline(inputs.last().expect("a request")), expected);
    Ok(())
}

/// A turn that runs a tool, compacts and then gets `answers`, one response each. The compaction
/// waits for the returned sender.
async fn turn_in_compaction(
    answers: Vec<Vec<Value>>,
    builder: TestCodexBuilder,
) -> Result<(
    StreamingSseServer,
    wiremock::MockServer,
    TestCodex,
    oneshot::Sender<()>,
)> {
    let (release, gate) = oneshot::channel();
    let step = vec![
        plan_call("plan"),
        ev_completed_with_tokens("first", OVER_LIMIT),
    ];
    let compaction = StreamingSseChunk {
        gate: Some(gate),
        body: Compactor::Remote.response(),
    };
    let mut responses = vec![vec![chunk(None, step)], vec![compaction]];
    responses.extend(answers.into_iter().map(|answer| vec![chunk(None, answer)]));
    let (server, _completions) = start_streaming_sse_server(responses).await;
    let (config_server, test) = streaming_codex(&server, builder).await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    server.wait_for_request_count(/*count*/ 2).await;
    Ok((server, config_server, test, release))
}

fn done(id: &str) -> Vec<Value> {
    vec![
        ev_assistant_message(id, id),
        ev_completed_with_tokens(id, /*total_tokens*/ 100),
    ]
}

/// R2.2: the hook blocks the message, and a tool output beside it goes through. The model never
/// sees the message, so nothing reminds it of one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocked_message_brings_no_reminder() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let builder = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_pre_build_hook(|home| {
            super::hooks::write_user_prompt_submit_hook(home, "Add logs.", "Not now.")
                .expect("write the hook");
        })
        .with_config(|config| {
            trust_discovered_hooks(config);
            set_feature(config, Feature::InstantInterrupt, true);
        });
    let (server, _config_server, test, release) =
        turn_in_compaction(vec![done("done")], builder).await?;
    let report = serde_json::from_value(json!({
        "type": "function_call_output",
        "name": "browser_info",
        "namespace": "agent",
        "output": "The page is ready.",
    }))?;
    let report = TurnInputRequest::new(TurnInput::ResponseItem(report));
    for input in [text_input("Add logs."), report] {
        test.codex.start_or_steer_turn(input).await?;
    }
    release.send(()).expect("release compaction");
    wait_for_turn_end(&test).await;

    let inputs = streamed_inputs(&server).await;
    assert_eq!(
        without_context(inputs.last().expect("a request")),
        [
            "user Build it.",
            CHECKPOINT,
            "call plan",
            "result plan",
            MID_TURN,
            "result ",
        ]
    );
    Ok(())
}

/// R1.8: the reminder stands behind the checkpoint as an ordinary item. A child that inherits
/// the history gets the message, but not the reminder of the parent's work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forked_child_does_not_inherit_the_reminder() -> Result<()> {
    skip_if_no_network!(Ok(()));
    const CHILD_TASK: &str = "Check the changelog.";
    let spawn = vec![
        ev_function_call_with_namespace(
            "spawn",
            "multi_agent_v1",
            "spawn_agent",
            &json!({"message": CHILD_TASK, "fork_context": true}).to_string(),
        ),
        ev_completed_with_tokens("spawn", /*total_tokens*/ 100),
    ];
    let builder = codex_with(Compactor::Remote, /*enabled*/ true).with_config(|config| {
        set_feature(config, Feature::Collab, true);
        set_feature(config, Feature::InstantInterrupt, true);
    });
    let (server, _config_server, test, release) =
        turn_in_compaction(vec![spawn, done("one"), done("two")], builder).await?;
    test.codex
        .start_or_steer_turn(text_input("Add logs."))
        .await?;
    release.send(()).expect("release compaction");
    // The parent and the child answer in any order.
    server.wait_for_request_count(/*count*/ 5).await;

    let inputs = streamed_inputs(&server).await;
    assert_eq!(
        outline(&inputs[2]).last().map(String::as_str),
        Some(OPEN_WORK)
    );
    let child = inputs
        .iter()
        .map(|input| without_context(input))
        .find(|lines| lines.iter().any(|line| line == "user Check the changelog."))
        .expect("the child's request");
    assert_eq!(
        child,
        [
            "user Build it.",
            CHECKPOINT,
            "user Add logs.",
            "user Check the changelog.",
        ]
    );
    Ok(())
}

/// R2.3: a recovered turn starts without input and samples at once, so its pre-turn compaction
/// tells the model to go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recovered_turn_goes_on_after_a_pre_turn_compaction() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                plan_call("plan"),
                ev_completed_with_tokens("first", /*total_tokens*/ 100),
            ]),
            // Marks the context as full, so the next turn compacts before it samples.
            sse_failed(
                "full",
                "context_length_exceeded",
                "Your input exceeds the context window of this model.",
            ),
            Compactor::Remote.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .build(&server)
        .await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    let turn_id = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::TurnComplete(event) => Some(event.turn_id.clone()),
        _ => None,
    })
    .await;
    start_when_idle(|| {
        test.codex.recover_turn_if_idle(RecoverTurnRequest {
            turn_id: turn_id.clone(),
            thread_settings: Default::default(),
            trace: None,
            prompt_cache_ttl: None,
            cyber_access_program: None,
        })
    })
    .await?;
    wait_for_turn_end(&test).await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        outline(&requests[3].input()),
        [
            "context",
            "user Build it.",
            CHECKPOINT,
            "call plan",
            "result plan",
            MID_TURN,
        ]
    );
    Ok(())
}

/// R2.3: an automatic turn has empty input too, but its task waits in the queue: the window
/// closes the old work, and the task follows the note.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_task_of_an_automatic_turn_follows_the_note() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("built", "Built."),
                ev_completed_with_tokens("first", OVER_LIMIT),
            ]),
            Compactor::Remote.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    start_when_idle(|| {
        let input = TurnInput::ResponseItem(wakeup("Check the deploy."));
        test.codex.start_turn_if_idle(TurnInputRequest::new(input))
    })
    .await?;
    wait_for_turn_end(&test).await;

    let requests = mock.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        outline(&requests[2].input()),
        [
            "context",
            "user Build it.",
            CHECKPOINT,
            "assistant Built.",
            BETWEEN_TURNS,
            "notification",
        ]
    );
    Ok(())
}

/// R2.3: when the model gave its final answer and a queued message keeps the turn open, the
/// compaction before that message closes the answered work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_queued_behind_the_final_answer_follows_the_note() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let (release_answer, answer_gate) = oneshot::channel();
    let (server, _completions) = start_streaming_sse_server(vec![
        vec![
            chunk(None, vec![ev_assistant_message("built", "Built.")]),
            chunk(
                Some(answer_gate),
                vec![ev_completed_with_tokens("first", OVER_LIMIT)],
            ),
        ],
        vec![StreamingSseChunk {
            gate: None,
            body: Compactor::Remote.response(),
        }],
        vec![chunk(
            None,
            vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ],
        )],
    ])
    .await;
    let builder = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_config(|config| set_feature(config, Feature::InstantInterrupt, false));
    let (_config_server, test) = streaming_codex(&server, builder).await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    server.wait_for_request_count(/*count*/ 1).await;
    test.codex
        .start_or_steer_turn(text_input("Now test it."))
        .await?;
    release_answer.send(()).expect("release answer");
    wait_for_turn_end(&test).await;

    let inputs = streamed_inputs(&server).await;
    assert_eq!(inputs.len(), 3);
    assert_eq!(
        outline(&inputs[2]),
        [
            "context",
            "user Build it.",
            CHECKPOINT,
            "assistant Built.",
            BETWEEN_TURNS,
            "user Now test it.",
        ]
    );
    Ok(())
}

/// R2.3: a compaction after the answer closes the turn on both paths. The local one does not
/// record its response, and the answer is still the last step.
#[test_case(Compactor::Remote)]
#[test_case(Compactor::Local)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compaction_after_the_answer_closes_the_turn(compactor: Compactor) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                plan_call("plan"),
                ev_completed_with_tokens("first", /*total_tokens*/ 100),
            ]),
            sse(vec![
                ev_assistant_message("built", "Built."),
                ev_completed_with_tokens("second", OVER_LIMIT),
            ]),
            compactor.response(),
            sse(vec![
                ev_assistant_message("done", "Done."),
                ev_completed_with_tokens("last", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(compactor, /*enabled*/ true)
        .with_config(|config| config.model_post_turn_compact_threshold_percent = 50)
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    assert_eq!(mock.requests().len(), 3);
    test.submit_turn("Now test it.").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(
        outline(&requests[3].input()),
        [
            "context",
            "user Build it.",
            CHECKPOINT,
            "call plan",
            "result plan",
            "assistant Built.",
            BETWEEN_TURNS,
            "user Now test it.",
        ]
    );
    Ok(())
}

/// R2.4: `/compact` starts no work, neither when idle nor when it replaces a running turn. The
/// next message starts an ordinary turn.
#[test_case(/*mid_turn*/ false)]
#[test_case(/*mid_turn*/ true)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn manual_compaction_starts_no_work(mid_turn: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse_response(sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ]))
    };
    let step = sse_response(sse(vec![
        plan_call("plan"),
        ev_completed_with_tokens("first", /*total_tokens*/ 100),
    ]));
    let second: ResponseTemplate = if mid_turn {
        answer("never").set_delay(Duration::from_secs(60))
    } else {
        answer("Built.")
    };
    let mock = mount_response_sequence(
        &server,
        vec![
            step,
            second,
            sse_response(Compactor::Remote.response()),
            answer("Later."),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .build(&server)
        .await?;
    test.codex
        .start_or_steer_turn(text_input("Build it."))
        .await?;
    wait_for_requests(&mock, /*count*/ 2).await?;
    if !mid_turn {
        wait_for_turn_end(&test).await;
    }
    test.codex.submit(Op::Compact).await?;
    wait_for_event(&test.codex, |event| {
        matches!(event, EventMsg::TurnComplete(_))
    })
    .await;
    // Anything that started work after the compaction would send its request by now.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(mock.requests().len(), 3);

    test.codex.start_or_steer_turn(text_input("Go on.")).await?;
    wait_for_turn_end(&test).await;
    let answer: &[&str] = if mid_turn { &[] } else { &["assistant Built."] };
    let expected = [
        "context",
        "user Build it.",
        CHECKPOINT,
        "call plan",
        "result plan",
    ]
    .iter()
    .chain(answer)
    .chain(&[BETWEEN_TURNS, "user Go on."])
    .copied()
    .collect::<Vec<_>>();
    assert_eq!(outline(&mock.requests()[3].input()), expected);
    Ok(())
}

/// R2.5: a session that switches from local to remote compaction does not carry the old
/// summary along as a user message, whatever the feature says.
#[test_case(/*enabled*/ true)]
#[test_case(/*enabled*/ false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_summary_does_not_survive_a_remote_compaction(enabled: bool) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ])
    };
    let mock = mount_sse_sequence(
        &server,
        vec![
            answer("one"),
            Compactor::Local.response(),
            answer("two"),
            Compactor::Remote.response(),
            answer("three"),
        ],
    )
    .await;
    let test = codex_with(Compactor::Local, enabled).build(&server).await?;
    test.submit_turn("Build it.").await?;
    compact(&test).await?;
    test.submit_turn("Test it.").await?;
    assert!(mock.requests()[2].body_contains_text(SUMMARY));
    test.codex.shutdown_and_wait().await?;
    let rollout_path = test
        .session_configured
        .rollout_path
        .clone()
        .expect("rollout path");
    let resumed = codex_with(Compactor::Remote, enabled)
        .resume(&server, Arc::clone(&test.home), rollout_path)
        .await?;
    compact(&resumed).await?;
    resumed.submit_turn("Go on.").await?;

    let window = mock.requests()[4].input();
    let summaries = window
        .iter()
        .filter_map(message_text)
        .filter(|text| text.contains(SUMMARY))
        .count();
    assert_eq!(summaries, 0);
    let checkpoints = outline(&window)
        .into_iter()
        .filter(|line| line == CHECKPOINT)
        .count();
    assert_eq!(checkpoints, 1);
    Ok(())
}

/// R5.2: with `local_compaction` a provider that could compact is asked for a summary like any
/// other request, by an automatic compaction and by `/compact`. Without it the provider compacts.
#[test_case(/*enabled*/ true, Compactor::Local)]
#[test_case(/*enabled*/ false, Compactor::Remote)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_compaction_decides_who_writes_the_summary(
    enabled: bool,
    expected: Compactor,
) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ])
    };
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                plan_call("plan"),
                ev_completed_with_tokens("first", OVER_LIMIT),
            ]),
            expected.response(),
            answer("built"),
            expected.response(),
            answer("tested"),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_config(move |config| set_feature(config, Feature::LocalCompaction, enabled))
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    compact(&test).await?;
    test.submit_turn("Test it.").await?;

    let compactors = mock
        .requests()
        .iter()
        .map(|request| {
            let input = request.input();
            [Compactor::Remote, Compactor::Local]
                .into_iter()
                .find(|compactor| compactor.is_request(&input))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        compactors,
        [None, Some(expected), None, Some(expected), None]
    );
    Ok(())
}

/// R5.2: Bedrock declares the tools in history without Responses Lite. The request for the
/// summary then sends the same top-level tools as an ordinary request, not all of them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_summary_request_repeats_no_tools_on_bedrock() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("one", "one"),
                ev_completed_with_tokens("one", /*total_tokens*/ 100),
            ]),
            Compactor::Local.response(),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_model_info_override("gpt-5.4", |model| model.use_responses_lite = false)
        .with_config(|config| {
            config.model = Some("gpt-5.4".to_string());
            config.model_provider_id = AMAZON_BEDROCK_PROVIDER_ID.to_string();
            set_feature(config, Feature::LocalCompaction, /*enabled*/ true);
        })
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    compact(&test).await?;

    let requests = mock.requests();
    assert!(Compactor::Local.is_request(&requests[1].input()));
    let declarations = requests[0].inputs_of_type("additional_tools");
    assert_eq!(declarations.len(), 1);
    assert_eq!(requests[1].inputs_of_type("additional_tools"), declarations);
    assert_eq!(
        requests[1].body_json()["tools"],
        requests[0].body_json()["tools"]
    );
    Ok(())
}

/// R5.5: a session that the provider compacted before goes on: the model reads the opaque
/// checkpoint when it writes its summary, and only the summary is left in the new window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_local_summary_replaces_a_remote_checkpoint() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ])
    };
    let mock = mount_sse_sequence(
        &server,
        vec![
            answer("one"),
            Compactor::Remote.response(),
            answer("two"),
            Compactor::Local.response(),
            answer("three"),
        ],
    )
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    compact(&test).await?;
    test.submit_turn("Test it.").await?;
    test.codex.shutdown_and_wait().await?;
    let rollout_path = test
        .session_configured
        .rollout_path
        .clone()
        .expect("rollout path");
    let resumed = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_config(|config| set_feature(config, Feature::LocalCompaction, /*enabled*/ true))
        .resume(&server, Arc::clone(&test.home), rollout_path)
        .await?;
    compact(&resumed).await?;
    resumed.submit_turn("Go on.").await?;

    let requests = mock.requests();
    let opaque = |request: &ResponsesRequest| request.inputs_of_type("compaction").len();
    assert!(Compactor::Local.is_request(&requests[3].input()));
    assert_eq!(opaque(&requests[3]), 1);
    assert_eq!(opaque(&requests[4]), 0);
    let checkpoints = outline(&requests[4].input())
        .into_iter()
        .filter(|line| line == CHECKPOINT)
        .count();
    assert_eq!(checkpoints, 1);
    Ok(())
}

/// R5.7: a local summary keeps the messages that a remote one keeps: more than upstream's local
/// budget of 20,000 tokens, and the images with the label that names their file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_ways_keep_the_same_messages_and_images() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let mut windows = Vec::new();
    for compactor in [Compactor::Remote, Compactor::Local] {
        let server = start_mock_server().await;
        let answer = |id: &str| {
            sse(vec![
                ev_assistant_message(id, id),
                ev_completed_with_tokens(id, /*total_tokens*/ 100),
            ])
        };
        let mock = mount_sse_sequence(
            &server,
            vec![
                answer("one"),
                answer("two"),
                compactor.response(),
                answer("three"),
            ],
        )
        .await;
        let test = codex_with(compactor, /*enabled*/ true)
            .with_config(|config| {
                config.model_context_window = Some(800_000);
                config.model_auto_compact_token_limit = Some(700_000);
            })
            .build(&server)
            .await?;
        let screenshot = test.home.path().join("screenshot.png");
        image::ImageBuffer::from_pixel(/*width*/ 8, /*height*/ 8, image::Luma([7u8]))
            .save(&screenshot)?;
        test.submit_turn(&format!("First rule. {}", "word ".repeat(24_000)))
            .await?;
        test.codex
            .start_or_steer_turn(TurnInputRequest::user_input(vec![
                UserInput::LocalImage {
                    path: screenshot.clone(),
                    detail: None,
                },
                UserInput::Text {
                    text: "Match this picture.".to_string(),
                    text_elements: Vec::new(),
                },
            ]))
            .await?;
        wait_for_turn_end(&test).await;
        compact(&test).await?;
        test.submit_turn("Go on.").await?;

        let window = mock.requests()[3].clone();
        assert_eq!(window.message_input_image_urls("user").len(), 1);
        assert!(window.body_contains_text("screenshot.png"));
        assert!(window.body_contains_text("First rule."));
        assert!(!window.body_contains_text("tokens truncated"));
        windows.push(outline(&window.input()));
    }
    assert_eq!(windows[0], windows[1]);
    Ok(())
}

/// R5.8: a session whose previous model is gone compacts with the current one, in one
/// compaction as the client sees it. The failed switch would otherwise repeat on every turn.
#[test_case(Compactor::Remote)]
#[test_case(Compactor::Local)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_compaction_falls_back_to_the_current_model(compactor: Compactor) -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse_response(sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ]))
    };
    let gone = ResponseTemplate::new(404).set_body_json(json!({"error": {
        "message": "Model not found", "type": "invalid_request_error", "param": "model"
    }}));
    let mock = mount_response_sequence(
        &server,
        vec![
            answer("one"),
            gone,
            sse_response(compactor.response()),
            answer("two"),
        ],
    )
    .await;
    let (previous, current) = ("gpt-5.5", "gpt-5.6");
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_model(previous)
        .with_config(move |config| {
            let mut previous_info = bundled_models_response()
                .expect("bundled models")
                .models
                .into_iter()
                .find(|model| model.slug == previous)
                .expect("bundled model");
            previous_info.comp_hash = Some("hash-a".to_string());
            let mut current_info = previous_info.clone();
            current_info.slug = current.to_string();
            current_info.comp_hash = Some("hash-b".to_string());
            config.model_catalog = Some(ModelsResponse {
                models: vec![previous_info, current_info],
            });
            config.model_provider.stream_max_retries = Some(0);
            set_feature(
                config,
                Feature::LocalCompaction,
                compactor == Compactor::Local,
            );
        })
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    test.codex
        .start_or_steer_turn(
            TurnInputRequest::user_input(vec![UserInput::Text {
                text: "Test it.".to_string(),
                text_elements: Vec::new(),
            }])
            .with_thread_settings(ThreadSettingsOverrides {
                model: Some(current.to_string()),
                ..Default::default()
            }),
        )
        .await?;
    let mut compactions = (0, 0);
    loop {
        match wait_for_event(&test.codex, |_| true).await {
            EventMsg::ItemStarted(event) => {
                compactions.0 += usize::from(matches!(event.item, TurnItem::ContextCompaction(_)));
            }
            EventMsg::ItemCompleted(event) => {
                compactions.1 += usize::from(matches!(event.item, TurnItem::ContextCompaction(_)));
            }
            EventMsg::Error(error) => anyhow::bail!("turn failed: {error:?}"),
            EventMsg::TurnComplete(_) => break,
            _ => {}
        }
    }

    assert_eq!(compactions, (1, 1));
    let requests = mock.requests();
    let models = requests
        .iter()
        .map(|request| request.body_json()["model"].clone())
        .collect::<Vec<_>>();
    assert_eq!(models, [previous, previous, current, current]);
    assert!(compactor.is_request(&requests[1].input()));
    assert!(compactor.is_request(&requests[2].input()));
    assert!(requests[3].body_contains_text("Test it."));
    Ok(())
}

/// R5.9: an automatic compaction asks for the summary on the connection of its turn, which
/// already holds the history, so only the request for the summary is sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_automatic_local_compaction_continues_on_the_connection_of_its_turn() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_websocket_server(vec![vec![
        vec![ev_response_created("warm"), ev_completed("warm")],
        vec![
            ev_response_created("first"),
            plan_call("plan"),
            ev_completed_with_tokens("first", OVER_LIMIT),
        ],
        vec![
            ev_response_created("compact"),
            ev_assistant_message("summary", SUMMARY),
            ev_completed_with_tokens("compact", /*total_tokens*/ 100),
        ],
        vec![
            ev_response_created("done"),
            ev_assistant_message("done", "done"),
            ev_completed_with_tokens("done", /*total_tokens*/ 100),
        ],
    ]])
    .await;
    let test = codex_with(Compactor::Remote, /*enabled*/ true)
        .with_config(|config| set_feature(config, Feature::LocalCompaction, /*enabled*/ true))
        .build_with_websocket_server(&server)
        .await?;
    // A turn that starts before the warm-up request leaves it out.
    server
        .wait_for_request(/*connection_index*/ 0, /*request_index*/ 0)
        .await;
    test.submit_turn("Build it.").await?;

    let requests = server
        .single_connection()
        .iter()
        .map(WebSocketRequest::body_json)
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 4);
    let summary_request = &requests[2];
    assert_eq!(summary_request["previous_response_id"], "first");
    assert_eq!(
        outline(summary_request["input"].as_array().expect("input"))
            .iter()
            .filter(|line| line.starts_with("user Build it."))
            .count(),
        0
    );
    assert!(Compactor::Local.is_request(summary_request["input"].as_array().expect("input")));
    test.codex.shutdown_and_wait().await?;
    server.shutdown().await;
    Ok(())
}

/// R3.4: a local response with reasoning alone is no summary: the model is reminded once, and
/// its next answer becomes the summary, not the reply before the compaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_local_summary_is_asked_for_once_more() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let mock = mount_sse_sequence(
        &server,
        vec![
            sse(vec![
                ev_assistant_message("one", "Built."),
                ev_completed_with_tokens("one", /*total_tokens*/ 100),
            ]),
            empty_response(),
            Compactor::Local.response(),
            sse(vec![
                ev_assistant_message("two", "Tested."),
                ev_completed_with_tokens("two", /*total_tokens*/ 100),
            ]),
        ],
    )
    .await;
    let test = codex_with(Compactor::Local, /*enabled*/ true)
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    compact(&test).await?;
    test.submit_turn("Test it.").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    let reminder = "Reply with the handoff summary as plain text. Do not call tools.";
    assert!(!requests[1].body_contains_text(reminder));
    assert!(requests[2].body_contains_text(reminder));
    let summaries = requests[3]
        .input()
        .iter()
        .filter_map(message_text)
        .filter(|text| text.starts_with(SUMMARY_PREFIX))
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(summaries, [format!("{SUMMARY_PREFIX}\n{SUMMARY}")]);
    Ok(())
}

fn empty_response() -> String {
    sse(vec![
        ev_reasoning_item("thinking", &["what to write"], &[]),
        ev_completed_with_tokens("empty", /*total_tokens*/ 100),
    ])
}

/// R3.4: a second response without text fails the compaction and leaves the history as it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_empty_summary_fails_and_keeps_the_history() -> Result<()> {
    skip_if_no_network!(Ok(()));
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ])
    };
    let mock = mount_sse_sequence(
        &server,
        vec![
            answer("one"),
            empty_response(),
            empty_response(),
            answer("two"),
        ],
    )
    .await;
    let test = codex_with(Compactor::Local, /*enabled*/ true)
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    test.codex.submit(Op::Compact).await?;
    let error = wait_for_event_match(&test.codex, |event| match event {
        EventMsg::Error(error) => Some(error.message.clone()),
        _ => None,
    })
    .await;
    assert_eq!(
        error,
        "Context compaction failed: the model did not write a summary, even after a reminder. \
         The conversation history was left unchanged."
    );
    wait_for_turn_end(&test).await;
    test.submit_turn("Test it.").await?;

    let requests = mock.requests();
    assert_eq!(requests.len(), 4);
    let first = requests[0].input();
    let after = requests[3].input();
    assert_eq!(after[..first.len()], first[..]);
    assert_eq!(
        outline(&after[first.len()..]),
        ["assistant one", "user Test it."]
    );
    Ok(())
}

/// R3.5: a custom `compact_prompt` replaces only the prompt; the summary keeps the prefix that
/// tells the model whose notes these are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_custom_compact_prompt_keeps_the_summary_prefix() -> Result<()> {
    skip_if_no_network!(Ok(()));
    const PROMPT: &str = "List the open tasks.\nNothing else.";
    let server = start_mock_server().await;
    let answer = |id: &str| {
        sse(vec![
            ev_assistant_message(id, id),
            ev_completed_with_tokens(id, /*total_tokens*/ 100),
        ])
    };
    let mock = mount_sse_sequence(
        &server,
        vec![answer("one"), Compactor::Local.response(), answer("two")],
    )
    .await;
    let test = codex_with(Compactor::Local, /*enabled*/ true)
        .with_config(|config| config.compact_prompt = Some(PROMPT.to_string()))
        .build(&server)
        .await?;
    test.submit_turn("Build it.").await?;
    compact(&test).await?;
    test.submit_turn("Test it.").await?;

    let requests = mock.requests();
    let prompt = requests[1].input();
    assert_eq!(message_text(prompt.last().expect("prompt")), Some(PROMPT));
    assert!(!requests[1].body_contains_text("CONTEXT CHECKPOINT COMPACTION"));
    assert!(
        requests[2]
            .input()
            .iter()
            .filter_map(message_text)
            .any(|text| text == format!("{SUMMARY_PREFIX}\n{SUMMARY}"))
    );
    Ok(())
}
