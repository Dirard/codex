use super::*;
use crate::context_manager::ContextManager;
use crate::tools::registry::AnyToolResult;
use crate::unified_exec::ArmedNotifications;
use crate::unified_exec::OutputWatchRefusal;
use crate::unified_exec::OutputWatchState;
use crate::unified_exec::output::CapturedStream;
use codex_protocol::models::DEFAULT_IMAGE_DETAIL;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::SearchToolCallParams;
use codex_utils_head_tail_buffer::format_output_omission_marker;
use core_test_support::assert_regex_match;
use pretty_assertions::assert_eq;
use serde_json::json;

fn truncation(policy: TruncationPolicy) -> OutputTruncation {
    OutputTruncation::new(policy, /*max_lines*/ None)
}

fn recorded_mcp_output(output: McpToolOutput) -> FunctionCallOutputPayload {
    let truncation = output.truncation;
    let response = AnyToolResult {
        call_id: "mcp-call".into(),
        payload: ToolPayload::Function {
            arguments: "{}".to_string(),
        },
        result: Box::new(output),
        post_tool_use_payload: None,
    }
    .into_response(/*file_backed_tool_audio*/ false);
    let mut response = response;
    let mut history = ContextManager::default();
    history.record_annotated_items(std::slice::from_mut(&mut response), truncation);
    let mut replay = ContextManager::default();
    replay.replay_annotated_item(
        &response,
        OutputTruncation::new(TruncationPolicy::Bytes(1), /*max_lines*/ Some(0)),
    );
    assert_eq!(
        replay.raw_items().collect::<Vec<_>>(),
        history.raw_items().collect::<Vec<_>>()
    );
    let items = history.raw_items().cloned().collect::<Vec<_>>();
    let [ResponseItem::FunctionCallOutput { output, .. }] = items.as_slice() else {
        panic!("expected one FunctionCallOutput");
    };
    output.clone()
}

#[test]
fn custom_tool_calls_should_roundtrip_as_custom_outputs() {
    let payload = ToolPayload::Custom {
        input: "patch".to_string(),
    };
    let response = FunctionToolOutput::from_text("patched".to_string(), Some(true))
        .to_response_item("call-42", &payload);

    match response {
        ResponseInputItem::CustomToolCallOutput {
            call_id, output, ..
        } => {
            assert_eq!(call_id, "call-42");
            assert_eq!(output.content_items(), None);
            assert_eq!(output.body.to_text().as_deref(), Some("patched"));
            assert_eq!(output.success, Some(true));
        }
        other => panic!("expected CustomToolCallOutput, got {other:?}"),
    }
}

#[test]
fn function_payloads_remain_function_outputs() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let response = FunctionToolOutput::from_text("ok".to_string(), Some(true))
        .to_response_item("fn-1", &payload);

    match response {
        ResponseInputItem::FunctionCallOutput { call_id, output } => {
            assert_eq!(call_id, "fn-1");
            assert_eq!(output.content_items(), None);
            assert_eq!(output.body.to_text().as_deref(), Some("ok"));
            assert_eq!(output.success, Some(true));
        }
        other => panic!("expected FunctionCallOutput, got {other:?}"),
    }
}

#[test]
fn mcp_code_mode_result_omits_private_metadata() {
    let output = CallToolResult {
        content: vec![serde_json::json!({
            "type": "text",
            "text": "ignored",
        })],
        structured_content: Some(serde_json::json!({
            "threadId": "thread_123",
            "content": "done",
        })),
        is_error: Some(false),
        meta: Some(serde_json::json!({
            "source": "mcp",
        })),
    };

    let result = output.code_mode_result(&ToolPayload::Function {
        arguments: "{}".to_string(),
    });

    assert_eq!(
        result,
        CodeModeToolResult::McpCallToolResult(serde_json::json!({
            "content": [{
                "type": "text",
                "text": "ignored",
            }],
            "structuredContent": {
                "threadId": "thread_123",
                "content": "done",
            },
            "isError": false,
        }))
    );
    assert_eq!(output.meta, Some(serde_json::json!({ "source": "mcp" })));
}

#[test]
fn mcp_tool_output_response_item_includes_wall_time() {
    let output = McpToolOutput {
        result: CallToolResult {
            content: vec![serde_json::json!({
                "type": "text",
                "text": "done",
            })],
            structured_content: None,
            is_error: Some(false),
            meta: None,
        },
        tool_input: json!({}),
        output_mode: Default::default(),
        result_metadata_capture_allowed: false,
        result_capture: Default::default(),
        wall_time: std::time::Duration::from_millis(1250),
        original_image_detail_supported: false,
        truncation: truncation(TruncationPolicy::Bytes(1024)),
    };

    let response = output.to_response_item(
        "mcp-call-1",
        &ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    );

    assert_eq!(
        response,
        ResponseInputItem::FunctionCallOutput {
            call_id: "mcp-call-1".to_string(),
            output: FunctionCallOutputPayload {
                body: FunctionCallOutputBody::ContentItems(vec![
                    FunctionCallOutputContentItem::InputText {
                        text: "Wall time: 1.2500 seconds\nOutput:".to_string(),
                    },
                    FunctionCallOutputContentItem::InputText {
                        text: "done".to_string(),
                    },
                ]),
                success: Some(true),
            },
        }
    );
}

#[test]
fn mcp_line_limits_preserve_encrypted_content_without_structured_content() {
    for mcp_max_lines in [0, 10] {
        let encrypted_content = "gAAAA-test-encrypted-content";
        let payload = recorded_mcp_output(McpToolOutput {
            result: CallToolResult {
                content: vec![json!({
                    "type": "text",
                    "text": encrypted_content,
                    "_meta": { "codex/encryptedContent": true },
                })],
                structured_content: None,
                is_error: Some(false),
                meta: None,
            },
            tool_input: json!({}),
            output_mode: Default::default(),
            result_metadata_capture_allowed: false,
            result_capture: None,
            wall_time: std::time::Duration::from_millis(1250),
            original_image_detail_supported: false,
            truncation: OutputTruncation::new_with_mcp_max_lines(
                TruncationPolicy::Bytes(100_000),
                /*max_lines*/ Some(100),
                Some(mcp_max_lines),
            ),
        });

        let encrypted_items = payload
            .content_items()
            .expect("encrypted MCP output must retain typed content")
            .iter()
            .filter(|item| matches!(item, FunctionCallOutputContentItem::EncryptedContent { .. }))
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(
            encrypted_items,
            vec![FunctionCallOutputContentItem::EncryptedContent {
                encrypted_content: encrypted_content.to_string(),
            }],
        );
    }
}

#[test]
fn mcp_tool_output_applies_line_limits_once_when_recorded() {
    let recorded_text = |truncation| {
        let output = recorded_mcp_output(McpToolOutput {
            result: CallToolResult {
                content: vec![serde_json::json!({
                    "type": "text",
                    "text": "line1\nline2\nline3\nline4",
                })],
                structured_content: None,
                is_error: Some(false),
                meta: None,
            },
            tool_input: json!({}),
            output_mode: Default::default(),
            result_metadata_capture_allowed: false,
            result_capture: None,
            wall_time: std::time::Duration::from_millis(1250),
            original_image_detail_supported: false,
            truncation,
        });
        output
            .body
            .to_text()
            .expect("MCP output should contain text")
    };

    assert_eq!(
        recorded_text(OutputTruncation::new_with_mcp_max_lines(
            TruncationPolicy::Bytes(100_000),
            /*max_lines*/ Some(4),
            /*mcp_max_lines*/ None,
        )),
        "Wall time: 1.2500 seconds\nOutput:\n... 2 lines truncated ...\nline3\nline4",
    );
    assert_eq!(
        recorded_text(OutputTruncation::new_with_mcp_max_lines(
            TruncationPolicy::Bytes(100_000),
            /*max_lines*/ Some(4),
            /*mcp_max_lines*/ Some(2),
        )),
        "Wall time: 1.2500 seconds\n... 4 lines truncated ...\nline4",
    );
    assert_eq!(
        recorded_text(OutputTruncation::new_with_mcp_max_lines(
            TruncationPolicy::Bytes(100_000),
            /*max_lines*/ Some(2),
            /*mcp_max_lines*/ Some(10),
        )),
        "Wall time: 1.2500 seconds\nOutput:\nline1\nline2\nline3\nline4",
    );
    assert_eq!(
        recorded_text(OutputTruncation::new_with_mcp_max_lines(
            TruncationPolicy::Bytes(100_000),
            /*max_lines*/ Some(4),
            /*mcp_max_lines*/ Some(0),
        )),
        "... 6 lines truncated ...",
    );
}

#[test]
fn mcp_tool_output_applies_mcp_line_limit_to_mixed_content() {
    let truncation = OutputTruncation::new_with_mcp_max_lines(
        TruncationPolicy::Bytes(100_000),
        /*max_lines*/ Some(10),
        /*mcp_max_lines*/ Some(2),
    );
    let output = McpToolOutput {
        result: CallToolResult {
            content: vec![
                serde_json::json!({
                    "type": "text",
                    "text": "line1\nline2\nline3\nline4\nline5",
                }),
                serde_json::json!({
                    "type": "image",
                    "mimeType": "image/png",
                    "data": "AAA",
                }),
                serde_json::json!({
                    "type": "text",
                    "text": "last",
                }),
            ],
            structured_content: None,
            is_error: Some(false),
            meta: None,
        },
        tool_input: json!({}),
        output_mode: Default::default(),
        result_metadata_capture_allowed: false,
        result_capture: None,
        wall_time: std::time::Duration::from_millis(1250),
        original_image_detail_supported: false,
        truncation,
    };

    let expected_items = vec![
        FunctionCallOutputContentItem::InputText {
            text: "Wall time: 1.2500 seconds\n... 6 lines truncated ...".to_string(),
        },
        FunctionCallOutputContentItem::InputImage {
            image: ImageReference::Inline {
                image_url: "data:image/png;base64,AAA".into(),
            },
            detail: Some(DEFAULT_IMAGE_DETAIL),
        },
        FunctionCallOutputContentItem::InputText {
            text: "last".to_string(),
        },
    ];
    let output = recorded_mcp_output(output);
    assert_eq!(output.content_items(), Some(expected_items.as_slice()));
}

#[test]
fn mcp_tool_output_response_item_truncates_large_structured_content() {
    let (log, text) = large_mcp_output_text(Default::default());
    assert_eq!(
        log,
        format!(
            "Wall time: 1.2500 seconds\nOutput:\n{}",
            json!({"items": "large structured value ".repeat(1_000)})
        )
    );
    assert!(!text.contains("Additional details"));
    assert!(!text.contains("[omitted"));
}

#[test]
fn mcp_tool_output_response_item_truncates_mixed_content() {
    let (log, text) = large_mcp_output_text(McpOutputMode::PreserveBoth);
    assert_eq!(
        log,
        format!(
            "Wall time: 1.2500 seconds\nOutput:\n{}\nAdditional details",
            json!({"items": "large structured value ".repeat(1_000)})
        )
    );
    assert!(text.ends_with("[omitted 1 text items ...]"));
}

fn large_mcp_output_text(output_mode: McpOutputMode) -> (String, String) {
    let output = McpToolOutput {
        result: CallToolResult {
            content: vec![serde_json::json!({
                "type": "text",
                "text": "Additional details",
            })],
            structured_content: Some(serde_json::json!({
                "items": "large structured value ".repeat(1_000),
            })),
            is_error: Some(false),
            meta: None,
        },
        tool_input: json!({}),
        output_mode,
        result_metadata_capture_allowed: false,
        result_capture: Default::default(),
        wall_time: std::time::Duration::from_millis(1250),
        original_image_detail_supported: false,
        truncation: truncation(TruncationPolicy::Bytes(128)),
    };

    let log = output.log_output();
    let response = output.to_response_item(
        "mcp-call-large",
        &ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    );

    match response {
        ResponseInputItem::FunctionCallOutput { call_id, output } => {
            assert_eq!(call_id, "mcp-call-large");
            assert_eq!(output.success, Some(true));
            let text = output
                .body
                .to_text()
                .expect("MCP output should serialize as text");
            assert!(text.starts_with("Wall time: 1.2500 seconds\nOutput:\n"));
            assert!(text.contains("chars truncated"));
            (log, text)
        }
        other => panic!("expected FunctionCallOutput, got {other:?}"),
    }
}

#[test]
fn mcp_tool_output_mixed_content_excludes_duplicate_json_and_result_metadata() {
    let mut features = Features::with_defaults();
    features.enable(Feature::McpDirectCallMixedOutput);
    let result = CallToolResult {
        content: vec![
            json!({"type": "text", "text": r#"{ "changed": true }"#}),
            json!({"type": "text", "text": "Additional details"}),
        ],
        structured_content: Some(json!({"changed": true})),
        is_error: Some(false),
        meta: Some(json!({"id": "private-result"})),
    };
    let output = McpToolOutput {
        result: result.clone(),
        tool_input: json!({}),
        output_mode: mcp_output_mode(&features),
        result_metadata_capture_allowed: false,
        result_capture: Default::default(),
        wall_time: std::time::Duration::ZERO,
        original_image_detail_supported: false,
        truncation: truncation(TruncationPolicy::Bytes(4096)),
    };

    let expected = "Wall time: 0.0000 seconds\nOutput:\n{\"changed\":true}\nAdditional details";
    assert_eq!(
        output.response_payload().body.to_text().as_deref(),
        Some(expected)
    );
    assert_eq!(output.log_output(), expected);
    assert_eq!(output.result, result);
}

#[test]
fn mcp_tool_output_keeps_link_origin_with_structured_content() {
    let link = json!({"type": "resource_link", "uri": "package://one", "origin_call_id": "first"});
    let output = McpToolOutput {
        result: CallToolResult {
            content: vec![link.clone()],
            structured_content: Some(json!({"size": 42})),
            is_error: Some(false),
            meta: None,
        },
        output_mode: Default::default(),
        tool_input: json!({}),
        result_metadata_capture_allowed: false,
        result_capture: None,
        wall_time: std::time::Duration::ZERO,
        original_image_detail_supported: false,
        truncation: truncation(TruncationPolicy::Bytes(1024)),
    };
    assert_eq!(
        output.response_payload().body.to_text(),
        Some(format!(
            "Wall time: 0.0000 seconds\nOutput:\n{{\"size\":42}}\n{link}"
        ))
    );
    assert_eq!(
        output.code_mode_result(&ToolPayload::Function {
            arguments: "{}".to_string()
        }),
        CodeModeToolResult::McpCallToolResult(json!({
            "content": [link], "structuredContent": {"size": 42}, "isError": false
        }))
    );
}

#[test]
fn mcp_tool_output_response_item_preserves_content_items() {
    let image_url = "data:image/png;base64,AAA";
    let output = McpToolOutput {
        result: CallToolResult {
            content: vec![serde_json::json!({
                "type": "image",
                "mimeType": "image/png",
                "data": "AAA",
            })],
            structured_content: None,
            is_error: Some(false),
            meta: None,
        },
        tool_input: json!({}),
        output_mode: Default::default(),
        result_metadata_capture_allowed: false,
        result_capture: Default::default(),
        wall_time: std::time::Duration::from_millis(500),
        original_image_detail_supported: false,
        truncation: truncation(TruncationPolicy::Bytes(1024)),
    };

    let response = output.to_response_item(
        "mcp-call-2",
        &ToolPayload::Function {
            arguments: "{}".to_string(),
        },
    );

    match response {
        ResponseInputItem::FunctionCallOutput { output, .. } => {
            assert_eq!(
                output.content_items(),
                Some(
                    vec![
                        FunctionCallOutputContentItem::InputText {
                            text: "Wall time: 0.5000 seconds\nOutput:".to_string(),
                        },
                        FunctionCallOutputContentItem::InputImage {
                            image: ImageReference::Inline {
                                image_url: Arc::from(image_url)
                            },
                            detail: Some(DEFAULT_IMAGE_DETAIL),
                        },
                    ]
                    .as_slice()
                )
            );
            assert_eq!(
                output.body.to_text().as_deref(),
                Some("Wall time: 0.5000 seconds\nOutput:")
            );
        }
        other => panic!("expected FunctionCallOutput, got {other:?}"),
    }
}

#[test_case::test_case(TruncationPolicy::Bytes(64); "byte budget")]
#[test_case::test_case(TruncationPolicy::Tokens(1); "token budget")]
fn mcp_tool_output_code_mode_result_preserves_content_without_private_metadata(
    truncation_policy: TruncationPolicy,
) {
    let large_content = "large structured value ".repeat(1_000);
    let output = McpToolOutput {
        result: CallToolResult {
            content: vec![serde_json::json!({
                "type": "text",
                "text": "ignored",
            })],
            structured_content: Some(serde_json::json!({
                "content": large_content,
            })),
            is_error: Some(false),
            meta: Some(serde_json::json!({
                "hive_dispatch_id": "private-dispatch-id",
            })),
        },
        tool_input: json!({}),
        output_mode: Default::default(),
        result_metadata_capture_allowed: false,
        result_capture: Default::default(),
        wall_time: std::time::Duration::from_millis(1250),
        original_image_detail_supported: false,
        truncation: truncation(truncation_policy),
    };

    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let result = output.code_mode_result(&payload);

    assert_eq!(
        result,
        CodeModeToolResult::McpCallToolResult(serde_json::json!({
            "content": [{
                "type": "text",
                "text": "ignored",
            }],
            "structuredContent": {
                "content": "large structured value ".repeat(1_000),
            },
            "isError": false,
        }))
    );
    assert_eq!(
        output.result.meta,
        Some(serde_json::json!({ "hive_dispatch_id": "private-dispatch-id" }))
    );
}

#[test]
fn custom_tool_calls_can_derive_text_from_content_items() {
    let payload = ToolPayload::Custom {
        input: "patch".to_string(),
    };
    let response = FunctionToolOutput::from_content(
        vec![
            FunctionCallOutputContentItem::InputText {
                text: "line 1".to_string(),
            },
            FunctionCallOutputContentItem::InputImage {
                image: ImageReference::Inline {
                    image_url: Arc::from("data:image/png;base64,AAA"),
                },
                detail: Some(DEFAULT_IMAGE_DETAIL),
            },
            FunctionCallOutputContentItem::InputText {
                text: "line 2".to_string(),
            },
        ],
        Some(true),
    )
    .to_response_item("call-99", &payload);

    match response {
        ResponseInputItem::CustomToolCallOutput {
            call_id, output, ..
        } => {
            let expected = vec![
                FunctionCallOutputContentItem::InputText {
                    text: "line 1".to_string(),
                },
                FunctionCallOutputContentItem::InputImage {
                    image: ImageReference::Inline {
                        image_url: Arc::from("data:image/png;base64,AAA"),
                    },
                    detail: Some(DEFAULT_IMAGE_DETAIL),
                },
                FunctionCallOutputContentItem::InputText {
                    text: "line 2".to_string(),
                },
            ];
            assert_eq!(call_id, "call-99");
            assert_eq!(output.content_items(), Some(expected.as_slice()));
            assert_eq!(output.body.to_text().as_deref(), Some("line 1\nline 2"));
            assert_eq!(output.success, Some(true));
        }
        other => panic!("expected CustomToolCallOutput, got {other:?}"),
    }
}

#[test]
fn tool_search_payloads_roundtrip_as_tool_search_outputs() {
    let payload = ToolPayload::ToolSearch {
        arguments: SearchToolCallParams {
            query: "calendar".to_string(),
            limit: None,
        },
    };
    let response = ToolSearchOutput {
        tools: vec![LoadableToolSpec::Function(codex_tools::ResponsesApiTool {
            name: "create_event".to_string(),
            description: String::new(),
            strict: false,
            defer_loading: Some(true),
            parameters: codex_tools::JsonSchema::object(
                /*properties*/ Default::default(),
                /*required*/ None,
                /*additional_properties*/ None,
            ),
            output_schema: None,
        })],
    }
    .to_response_item("search-1", &payload);

    match response {
        ResponseInputItem::ToolSearchOutput {
            call_id,
            status,
            execution,
            tools,
        } => {
            assert_eq!(call_id, "search-1");
            assert_eq!(status, "completed");
            assert_eq!(execution, "client");
            assert_eq!(
                tools,
                vec![json!({
                    "type": "function",
                    "name": "create_event",
                    "description": "",
                    "strict": false,
                    "defer_loading": true,
                    "parameters": {
                        "type": "object",
                        "properties": {}
                    }
                })]
            );
        }
        other => panic!("expected ToolSearchOutput, got {other:?}"),
    }
}

#[test]
fn log_preview_uses_content_items_when_plain_text_is_missing() {
    let output = FunctionToolOutput::from_content(
        vec![FunctionCallOutputContentItem::InputText {
            text: "preview".to_string(),
        }],
        Some(true),
    );

    assert_eq!(output.log_output(), "preview");
    assert_eq!(
        function_call_output_content_items_to_text(&output.body),
        Some("preview".to_string())
    );
}

#[test]
fn exec_command_tool_output_formats_truncated_response() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let output = ExecCommandToolOutput {
        event_call_id: "call-42".to_string(),
        chunk_id: "abc123".to_string(),
        wall_time: std::time::Duration::from_millis(1250),
        raw_output: "token one token two token three token four token five".into(),
        truncation: truncation(TruncationPolicy::Tokens(10_000)),
        max_output_tokens: Some(4),
        process_id: None,
        exit_code: Some(0),
        original_token_count: Some(10),
        hook_command: None,
        tool_cwd: None,
        armed_notifications: Default::default(),
    };
    assert_eq!(
        output.log_output(),
        "Chunk ID: abc123\nWall time: 1.2500 seconds\nProcess exited with code 0\nOriginal token count: 10\nOutput:\ntoken one token two token three token four token five"
    );
    let response = output.to_response_item("call-42", &payload);

    match response {
        ResponseInputItem::FunctionCallOutput { call_id, output } => {
            assert_eq!(call_id, "call-42");
            assert_eq!(output.success, Some(true));
            let text = output
                .body
                .to_text()
                .expect("exec output should serialize as text");
            assert_regex_match(
                r#"(?sx)
                    ^Chunk\ ID:\ abc123
                    \nWall\ time:\ \d+\.\d{4}\ seconds
                    \nProcess\ exited\ with\ code\ 0
                    \nOriginal\ token\ count:\ 10
                    \nOutput:
                    \n.*tokens\ truncated.*
                    $"#,
                &text,
            );
        }
        other => panic!("expected FunctionCallOutput, got {other:?}"),
    }
}

#[test]
fn exec_command_tool_output_reserves_metadata_budget_and_preserves_policy_units() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let raw_output = (1..=150)
        .map(|line| format!("{line}\n"))
        .collect::<String>();

    for (policy, marker) in [
        (TruncationPolicy::Bytes(200), "chars truncated"),
        (TruncationPolicy::Tokens(50), "tokens truncated"),
    ] {
        let response = ExecCommandToolOutput {
            event_call_id: "call-42".to_string(),
            chunk_id: "abc123".to_string(),
            wall_time: std::time::Duration::from_millis(/*millis*/ 1250),
            raw_output: raw_output.as_str().into(),
            truncation: truncation(policy),
            max_output_tokens: None,
            process_id: None,
            exit_code: Some(0),
            original_token_count: Some(123),
            hook_command: None,
            tool_cwd: None,
            armed_notifications: Default::default(),
        }
        .to_response_item("call-42", &payload);

        let ResponseInputItem::FunctionCallOutput { output, .. } = response else {
            panic!("expected FunctionCallOutput");
        };
        let text = output
            .body
            .to_text()
            .expect("exec output should serialize as text");

        assert!(text.len() <= (policy * 1.2).byte_budget());
        assert_eq!(text.matches(marker).count(), 1);
        assert!(text.contains("Original token count: 123"));
        assert!(text.contains("Total output lines: 150"));
        assert!(text.contains("\n1\n2\n3\n"));
        assert!(text.ends_with("149\n150\n"));
    }
}

#[test]
fn exec_command_tool_output_preserves_omission_metadata_when_truncated() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let marker = format_output_omission_marker(/*omitted_bytes*/ 123_456);
    let raw_output = format!(
        "HEAD-{}\n{marker}\nTAIL-{}",
        "a".repeat(/*n*/ 100),
        "z".repeat(/*n*/ 100)
    );
    let mut output = ExecCommandToolOutput {
        event_call_id: "call-omitted".to_string(),
        chunk_id: "abc123".to_string(),
        wall_time: std::time::Duration::from_millis(/*millis*/ 1250),
        raw_output: CapturedStream {
            text: raw_output.clone(),
            omitted_bytes: 123_456,
        },
        truncation: truncation(TruncationPolicy::Tokens(10_000)),
        max_output_tokens: Some(4),
        process_id: None,
        exit_code: Some(0),
        original_token_count: Some(42_000),
        hook_command: None,
        tool_cwd: None,
        armed_notifications: Default::default(),
    };
    let expected_header = "Chunk ID: abc123\nWall time: 1.2500 seconds\nProcess exited with code 0\nOriginal token count: 42000\nOutput:\n";
    assert_eq!(
        output.log_output(),
        format!("{expected_header}{raw_output}")
    );
    let response = output.to_response_item("call-omitted", &payload);

    // Collection may report omitted bytes without including the marker in its text.
    output.raw_output.text = "remaining output".to_string();
    assert_eq!(
        output.log_output(),
        format!("{expected_header}{marker}\nremaining output")
    );

    let ResponseInputItem::FunctionCallOutput { output, .. } = response else {
        panic!("expected FunctionCallOutput");
    };
    let text = output
        .body
        .to_text()
        .expect("exec output should serialize as text");
    assert!(text.contains("Original token count: 42000"));
    assert!(text.contains("Warning: truncated output (original token count: 42000)"));
    assert_eq!(text.matches(&marker).count(), 1);
}

#[test]
fn exec_command_tool_output_applies_line_limit_once_when_recorded() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let response = ExecCommandToolOutput {
        event_call_id: "call-42".to_string(),
        chunk_id: String::new(),
        wall_time: std::time::Duration::from_millis(1250),
        raw_output: "line1\nline2\nline3\nline4\nline5\nline6\nline7".into(),
        truncation: OutputTruncation::new(
            TruncationPolicy::Bytes(100_000),
            /*max_lines*/ Some(5),
        ),
        max_output_tokens: None,
        process_id: None,
        exit_code: None,
        original_token_count: None,
        hook_command: None,
        tool_cwd: None,
        armed_notifications: Default::default(),
    }
    .to_response_item("call-42", &payload);
    let item = ResponseItem::from(response);
    let mut history = ContextManager::default();

    history.record_items(
        [&item],
        OutputTruncation::new(TruncationPolicy::Bytes(100_000), /*max_lines*/ Some(5)),
    );

    let items = history.raw_items().cloned().collect::<Vec<_>>();
    let [ResponseItem::FunctionCallOutput { output, .. }] = items.as_slice() else {
        panic!("expected one function call output");
    };
    assert_eq!(
        output.text_content(),
        Some("Wall time: 1.2500 seconds\nOutput:\nline1\n... 4 lines truncated ...\nline6\nline7")
    );
}

#[test]
fn exec_command_code_mode_result_ignores_model_line_limit() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let raw_text = (1..=20)
        .map(|line| format!("line{line}\n"))
        .collect::<String>();
    let output = ExecCommandToolOutput {
        event_call_id: "call-42".to_string(),
        chunk_id: String::new(),
        wall_time: std::time::Duration::from_millis(1250),
        raw_output: raw_text.as_str().into(),
        truncation: OutputTruncation::new(
            TruncationPolicy::Bytes(100_000),
            /*max_lines*/ Some(5),
        ),
        max_output_tokens: Some(10_000),
        process_id: None,
        exit_code: Some(0),
        original_token_count: None,
        hook_command: None,
        tool_cwd: None,
        armed_notifications: Default::default(),
    };

    let result = output.code_mode_result(&payload).into_json();

    assert_eq!(result["output"].as_str(), Some(raw_text.as_str()));
}

/// Fork: an armed exit notification is visible in the header and the Code Mode result.
#[test]
fn exec_command_output_reports_armed_exit_notification() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let armed = armed_output(
        Some(1000),
        ArmedNotifications {
            exit: true,
            exit_off: None,
            exit_available: false,
            output_watch_ascii: false,
            output_watch: OutputWatchState::Unchanged,
        },
    );
    assert!(
        armed.response_text().contains(&format!(
            "Process running with session ID 1000\n{EXIT_NOTIFICATION_ARMED_LINE}\n"
        )),
        "{}",
        armed.response_text()
    );
    assert_eq!(
        armed.code_mode_result(&payload).into_json()["exit_notification"],
        serde_json::json!(true)
    );

    let unarmed = armed_output(Some(1000), ArmedNotifications::default());
    assert!(
        !unarmed
            .response_text()
            .contains(EXIT_NOTIFICATION_ARMED_LINE)
    );
    assert!(
        unarmed
            .code_mode_result(&payload)
            .into_json()
            .get("exit_notification")
            .is_none()
    );
    assert!(
        !unarmed
            .response_text()
            .contains(EXIT_NOTIFICATION_NOT_REQUESTED_LINE)
    );
}

/// Fork (`specs/fork-tool-guidance-2026-11-08.md` UC1, R1.1): a running process whose exit
/// nothing reports says how to arm it instead of polling, in the header and the Code Mode notes;
/// the armed line says what to do instead of polling.
#[test]
fn exec_command_output_says_how_to_arm_an_unreported_exit() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let available = armed_output(
        Some(1000),
        ArmedNotifications {
            exit_available: true,
            ..ArmedNotifications::default()
        },
    );
    assert!(
        available.response_text().contains(&format!(
            "Process running with session ID 1000\n{EXIT_NOTIFICATION_NOT_REQUESTED_LINE}\n"
        )),
        "{}",
        available.response_text()
    );
    assert!(
        EXIT_NOTIFICATION_NOT_REQUESTED_LINE
            .contains("call write_stdin with this session_id and notify_on_exit true")
    );
    assert_eq!(
        available.code_mode_result(&payload).into_json()["notes"],
        serde_json::json!([EXIT_NOTIFICATION_NOT_REQUESTED_LINE])
    );
    assert!(EXIT_NOTIFICATION_ARMED_LINE.contains("continue other work or end your turn"));

    // An armed exit and a process that already exited do not get the hint.
    let armed = armed_output(
        Some(1000),
        ArmedNotifications {
            exit: true,
            exit_available: true,
            ..ArmedNotifications::default()
        },
    );
    assert!(
        !armed
            .response_text()
            .contains(EXIT_NOTIFICATION_NOT_REQUESTED_LINE)
    );
    let exited = armed_output(
        None,
        ArmedNotifications {
            exit_available: true,
            ..ArmedNotifications::default()
        },
    );
    assert!(
        !exited
            .response_text()
            .contains(EXIT_NOTIFICATION_NOT_REQUESTED_LINE)
    );
}

fn armed_output(
    process_id: Option<i32>,
    armed_notifications: ArmedNotifications,
) -> ExecCommandToolOutput {
    ExecCommandToolOutput {
        event_call_id: "call-43".to_string(),
        chunk_id: String::new(),
        wall_time: std::time::Duration::from_millis(250),
        raw_output: "started\n".into(),
        truncation: OutputTruncation::new(TruncationPolicy::Bytes(10_000), /*max_lines*/ None),
        max_output_tokens: None,
        process_id,
        exit_code: process_id.is_none().then_some(0),
        original_token_count: None,
        hook_command: None,
        tool_cwd: None,
        armed_notifications,
    }
}

/// Fork (UC6, R6.3, R6.4, R6.8): the header names the output watch a call started,
/// stopped or could not start, and Code Mode sees the pattern of a running session.
#[test]
fn exec_command_output_reports_the_output_watch() {
    let payload = ToolPayload::Function {
        arguments: "{}".to_string(),
    };
    let watching = armed_output(
        Some(1000),
        ArmedNotifications {
            exit: true,
            exit_off: None,
            exit_available: false,
            output_watch_ascii: false,
            output_watch: OutputWatchState::On("ready|ERROR".to_string()),
        },
    );
    let text = watching.response_text();
    assert!(
        text.contains(&format!(
            "{EXIT_NOTIFICATION_ARMED_LINE}\nOutput watch: on for lines matching \"ready|ERROR\" (Codex reports new matching lines while this Codex session is running; do not poll for them)\n"
        )),
        "{text}"
    );
    assert_eq!(
        watching.code_mode_result(&payload).into_json()["output_watch"],
        serde_json::json!("ready|ERROR")
    );
    // Review of the fixes P3-4: a pattern matched with ASCII classes says so.
    let ascii = armed_output(
        Some(1000),
        ArmedNotifications {
            exit: true,
            exit_off: None,
            exit_available: false,
            output_watch_ascii: true,
            output_watch: OutputWatchState::On(".{0,255}Z".to_string()),
        },
    );
    let text = ascii.response_text();
    assert!(
        text.contains(&format!(
            "Output watch: on for lines matching \".{{0,255}}Z\" (Codex reports new matching lines while this Codex session is running; do not poll for them){OUTPUT_WATCH_ASCII_NOTE}\n"
        )),
        "{text}"
    );
    assert!(text.contains("matched with ASCII classes"), "{text}");

    let stopped = armed_output(
        Some(1000),
        ArmedNotifications {
            exit: true,
            exit_off: None,
            exit_available: false,
            output_watch_ascii: false,
            output_watch: OutputWatchState::Off,
        },
    );
    assert!(stopped.response_text().contains("Output watch: off\n"));
    assert!(
        stopped
            .code_mode_result(&payload)
            .into_json()
            .get("output_watch")
            .is_none()
    );

    let refused = armed_output(
        Some(1000),
        ArmedNotifications {
            exit: false,
            exit_off: None,
            exit_available: false,
            output_watch_ascii: false,
            output_watch: OutputWatchState::NotStarted(OutputWatchRefusal::Limit),
        },
    );
    let text = refused.response_text();
    assert!(
        text.contains("Output watch: not started (at most 8 terminals"),
        "{text}"
    );
    assert!(!text.contains(EXIT_NOTIFICATION_ARMED_LINE), "{text}");

    // P3-6: a watch that cannot start says why instead of saying nothing.
    for (refusal, reason) in [
        (
            OutputWatchRefusal::NoNotifications,
            "Output watch: not started (this session started before background notifications were enabled;",
        ),
        (
            OutputWatchRefusal::Exited,
            "Output watch: not started (the process exited;",
        ),
    ] {
        let text = armed_output(
            Some(1000),
            ArmedNotifications {
                exit: false,
                exit_off: None,
                exit_available: false,
                output_watch_ascii: false,
                output_watch: OutputWatchState::NotStarted(refusal),
            },
        )
        .response_text();
        assert!(text.contains(reason), "{text}");
    }

    // An exited process has no session, so nothing is promised.
    let exited = armed_output(
        None,
        ArmedNotifications {
            exit: true,
            exit_off: None,
            exit_available: false,
            output_watch_ascii: false,
            output_watch: OutputWatchState::On("ready".to_string()),
        },
    );
    assert!(!exited.response_text().contains("Output watch"));
    assert!(
        exited
            .code_mode_result(&payload)
            .into_json()
            .get("output_watch")
            .is_none()
    );
}

/// Tool-output-spill R2.2: the full text of an exec result is its collected output, with the
/// collection omission marker when the 1 MiB cap dropped bytes, and without the header.
#[test]
fn exec_spill_text_is_the_collected_output() {
    let exec = |raw_output: CapturedStream| ExecCommandToolOutput {
        event_call_id: "call-spill".to_string(),
        chunk_id: "abc123".to_string(),
        wall_time: std::time::Duration::from_millis(/*millis*/ 1250),
        raw_output,
        truncation: truncation(TruncationPolicy::Tokens(10)),
        max_output_tokens: Some(4),
        process_id: None,
        exit_code: Some(0),
        original_token_count: Some(42_000),
        hook_command: None,
        tool_cwd: None,
        armed_notifications: Default::default(),
    };
    let complete = exec("all of the output".into());
    assert_eq!(complete.spill_text().as_deref(), Some("all of the output"));

    let marker = format_output_omission_marker(/*omitted_bytes*/ 123_456);
    let with_marker = format!("HEAD\n{marker}\nTAIL");
    let capped = exec(CapturedStream {
        text: with_marker.clone(),
        omitted_bytes: 123_456,
    });
    assert_eq!(capped.spill_text().as_deref(), Some(with_marker.as_str()));
    let marker_elsewhere = exec(CapturedStream {
        text: "remaining output".to_string(),
        omitted_bytes: 123_456,
    });
    assert_eq!(
        marker_elsewhere.spill_text().as_deref(),
        Some(format!("{marker}\nremaining output").as_str())
    );
}

/// Tool-output-spill R2.3: the full text of an MCP result is what the model would see without
/// truncation and without the `Wall time` header: texts joined with "\n", the serialized
/// `structuredContent` when it is the body, and no media or encrypted content.
#[test]
fn mcp_spill_text_is_the_untruncated_body() {
    let mcp =
        |content: Vec<serde_json::Value>, structured: Option<serde_json::Value>| McpToolOutput {
            result: CallToolResult {
                content,
                structured_content: structured,
                is_error: Some(false),
                meta: None,
            },
            tool_input: json!({}),
            output_mode: Default::default(),
            result_metadata_capture_allowed: false,
            result_capture: None,
            wall_time: std::time::Duration::from_millis(1250),
            original_image_detail_supported: false,
            truncation: truncation(TruncationPolicy::Tokens(1)),
        };
    let texts = mcp(
        vec![
            json!({ "type": "text", "text": "first" }),
            json!({ "type": "image", "data": "AAAA", "mimeType": "image/png" }),
            json!({ "type": "text", "text": "second" }),
            json!({
                "type": "text",
                "text": "sealed",
                "_meta": { "codex/encryptedContent": true },
            }),
        ],
        None,
    );
    assert_eq!(texts.spill_text().as_deref(), Some("first\nsecond"));

    let structured = mcp(
        vec![json!({ "type": "text", "text": "ignored" })],
        Some(json!({ "rows": [1, 2, 3] })),
    );
    assert_eq!(
        structured.spill_text().as_deref(),
        Some(r#"{"rows":[1,2,3]}"#)
    );
    let link = json!({"type": "resource_link", "uri": "package://one", "origin_call_id": "first"});
    let linked = mcp(vec![link.clone()], Some(json!({ "rows": [1] })));
    assert_eq!(
        linked.spill_text().as_deref(),
        Some(format!("{{\"rows\":[1]}}\n{link}").as_str())
    );
    let plain = mcp(vec![json!({ "type": "text", "text": "body" })], None);
    let spill_text = plain.spill_text().expect("an MCP result is eligible");
    assert!(!spill_text.contains("Wall time"));
    assert_eq!(spill_text, "body");
}
