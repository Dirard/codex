use super::*;
use pretty_assertions::assert_eq;
use serde_json::json;

fn output_item(item: serde_json::Value) -> ResponseItem {
    serde_json::from_value(item).expect("valid response item")
}

fn assistant_output(text: &str, phase: Option<&str>) -> ResponseItem {
    output_item(json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": text}],
        "phase": phase,
    }))
}

/// Fork: once a local compaction response calls a tool, only a non-commentary assistant
/// message after the last call is a summary; a preamble before the call never is.
#[test]
fn tool_call_without_summary_requires_final_message_after_last_call() {
    let call = output_item(json!({
        "type": "function_call",
        "name": "lookup",
        "arguments": "{}",
        "call_id": "call-1",
    }));
    let summary = assistant_output("SUMMARY", /*phase*/ None);
    let final_summary = assistant_output("SUMMARY", Some("final_answer"));
    let preamble = assistant_output("Let me check the config first.", Some("commentary"));
    let untagged_preamble = assistant_output("Let me check the config first.", /*phase*/ None);
    let empty = assistant_output("  ", /*phase*/ None);
    for (name, output, expected) in [
        ("summary only", vec![summary.clone()], false),
        (
            "commentary only keeps upstream",
            vec![preamble.clone()],
            false,
        ),
        ("empty response keeps upstream", Vec::new(), false),
        ("tool call only", vec![call.clone()], true),
        (
            "commentary preamble",
            vec![preamble.clone(), call.clone()],
            true,
        ),
        (
            "untagged preamble",
            vec![untagged_preamble, call.clone()],
            true,
        ),
        ("empty message after call", vec![call.clone(), empty], true),
        (
            "commentary after call",
            vec![call.clone(), preamble.clone()],
            true,
        ),
        (
            "commentary after summary",
            vec![call.clone(), final_summary.clone(), preamble.clone()],
            true,
        ),
        ("summary after call", vec![call.clone(), summary], false),
        (
            "preamble, call, then final summary",
            vec![preamble, call, final_summary],
            false,
        ),
    ] {
        assert_eq!(tool_call_without_summary(&output), expected, "{name}");
    }
}

/// `specs/fork-tool-guidance-2026-11-08.md` UC4, R4.4: local compaction requests carry the
/// step's tools, so the bundled compaction prompt forbids calling them before the reminder is
/// ever needed; its opening line, which snapshots recognize, stays the same.
#[test]
fn bundled_compaction_prompt_forbids_tool_calls() {
    let prompt = crate::compact::SUMMARIZATION_PROMPT;
    assert!(
        prompt.starts_with("You are performing a CONTEXT CHECKPOINT COMPACTION."),
        "{prompt}"
    );
    assert!(
        prompt
            .trim_end()
            .ends_with("Do not call tools: reply with the summary as plain text."),
        "{prompt}"
    );
}

/// Compaction-continuation R3.4: with the feature a response without visible text is no summary
/// either; without it the response is installed as upstream does.
#[test]
fn a_response_without_text_is_no_summary() {
    let reasoning = output_item(json!({"type": "reasoning", "summary": []}));
    let blank = assistant_output("  ", /*phase*/ None);
    let summary = assistant_output("SUMMARY", /*phase*/ None);
    for output in [Vec::new(), vec![reasoning.clone()], vec![blank]] {
        assert_eq!(
            MissingSummary::of_response(&output, /*reject_empty*/ true),
            Some(MissingSummary::NoText),
            "{output:?}"
        );
        assert_eq!(
            MissingSummary::of_response(&output, /*reject_empty*/ false),
            None,
            "{output:?}"
        );
    }
    assert_eq!(
        MissingSummary::of_response(&[reasoning, summary], /*reject_empty*/ true),
        None
    );
}

/// Compaction-continuation R3.2, R3.3: the prefix tells a summary from a message of the user,
/// also in sessions saved with upstream's prefix.
#[test]
fn both_summary_prefixes_are_recognized() {
    use codex_prompts::LEGACY_SUMMARY_PREFIX;
    use codex_prompts::SUMMARY_PREFIX;

    assert_ne!(SUMMARY_PREFIX, LEGACY_SUMMARY_PREFIX);
    for prefix in [SUMMARY_PREFIX, LEGACY_SUMMARY_PREFIX] {
        let is_summary = crate::compact::is_summary_message;
        assert!(is_summary(&format!("{prefix}\nBuilt.")), "{prefix}");
        assert!(!is_summary(prefix), "{prefix}");
        assert!(!is_summary(&format!("> {prefix}\nBuilt.")), "{prefix}");
    }
}
