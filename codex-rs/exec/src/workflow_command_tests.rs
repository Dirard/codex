use super::*;
use clap::Parser;
use pretty_assertions::assert_eq;

/// R4.7: the status of the run decides, not the signal.
#[test]
fn exit_code_follows_the_status_of_the_run() {
    use WorkflowRunStatus::*;
    for (status, written, signalled, expected) in [
        (Some(Completed), true, false, 0),
        (Some(Completed), true, true, 0),
        (Some(Completed), false, false, 1),
        (Some(Completed), false, true, 1),
        (Some(Failed), false, false, 1),
        (Some(Cancelled), false, false, 1),
        (Some(Interrupted), false, false, 1),
        (Some(Running), false, false, 1),
        // The app-server stopped and the journal is gone.
        (None, false, false, 1),
        (Some(Failed), false, true, 130),
        (Some(Cancelled), false, true, 130),
        (Some(Interrupted), false, true, 130),
        (Some(Running), false, true, 130),
        (None, false, true, 130),
    ] {
        assert_eq!(
            exit_code(status, written, signalled),
            expected,
            "{status:?}, written: {written}, signalled: {signalled}"
        );
    }
}

fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(["codex-exec"].iter().chain(args))
}

/// R4.1: the two forms of the command.
#[test]
fn a_script_or_a_run_to_resume_is_required() {
    for args in [
        &["workflow", "a.js"][..],
        &["workflow", "a.js", "--args", "-5", "--budget-tokens", "10"],
        &["workflow", "--resume", "wf-00000001"],
        &["workflow", "--resume", "wf-00000001", "a.js", "--args=@b"],
        &["-s", "read-only", "-o", "out", "workflow", "a.js"],
    ] {
        assert!(parse(args).is_ok(), "{args:?}");
    }
    for args in [
        &["workflow"][..],
        &["workflow", "a.js", "b.js"],
        &["workflow", "a.js", "--budget-tokens", "0"],
        &["workflow", "a.js", "--budget-tokens", "many"],
    ] {
        assert!(parse(args).is_err(), "{args:?}");
    }
}

/// The help names the options of the command, which tells a Codex with it from one without
/// it, and not the options it refuses.
#[test]
fn help_shows_only_supported_options() {
    let help = parse(&["workflow", "--help"])
        .expect_err("help")
        .to_string();
    for shown in [
        "--budget-tokens",
        "--resume",
        "--args",
        "--output-last-message",
        "written only by a completed run",
    ] {
        assert!(help.contains(shown), "{shown}: {help}");
    }
    for hidden in [
        "--json",
        "--output-schema",
        "--ephemeral",
        "--worktree",
        "--cloud",
        "--remote",
        "--cyber-access-program",
    ] {
        assert!(
            !help
                .lines()
                .any(|line| line.trim_start().starts_with(hidden)),
            "{hidden}: {help}"
        );
    }
}

/// R4.1, R4.5: refused flags are named together, after the output file was emptied.
#[test]
fn refused_flags_are_named_after_the_output_was_claimed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let output = dir.path().join("out.json");
    std::fs::write(&output, "old result").expect("write");
    let mut cli = parse(&[
        "--image",
        "a.png",
        "--ephemeral",
        "--no-read-memories",
        "do it",
        "workflow",
        "missing.js",
        "--json",
        "-o",
        output.to_str().expect("path"),
    ])
    .expect("parse");
    let error = fork_prepare(&mut cli).expect_err("refused").to_string();
    assert_eq!(
        error,
        "`codex exec workflow` does not support --json, --image, --ephemeral, --no-read-memories, a prompt before `workflow`"
    );
    assert_eq!(std::fs::read_to_string(&output).expect("read"), "");
}

fn journal_event(event: serde_json::Value) -> JournalEvent {
    serde_json::from_value(event).expect("event")
}

/// R4.6: one entry for each record of the journal.
#[test]
fn every_journal_record_becomes_one_entry() {
    let mut printer = JournalPrinter::new(Path::new("unused"));
    let tokens = serde_json::json!({ "charged": 12345, "cached": 7 });
    let lines: Vec<Option<String>> = [
        serde_json::json!({ "kind": "phase", "title": "Find" }),
        serde_json::json!({ "kind": "log", "message": "a\nb" }),
        serde_json::json!({ "kind": "agent_started", "call": 1, "key": "k", "ordinal": 0, "label": "find:a.py", "phase": null, "thread_id": "t", "agent_path": "p" }),
        serde_json::json!({ "kind": "agent_finished", "call": 1, "key": "k", "ordinal": 0, "label": "find:a.py", "ok": true, "value": 1, "reason": null, "tokens": tokens }),
        serde_json::json!({ "kind": "agent_finished", "call": 2, "key": "k", "ordinal": 0, "ok": false, "value": null, "reason": "schema_invalid", "tokens": tokens }),
        serde_json::json!({ "kind": "agent_finished", "call": 3, "key": "k", "ordinal": 0, "ok": true, "value": 1, "reason": null, "tokens": tokens, "cached": true }),
        serde_json::json!({ "kind": "workflow_started", "call": 4, "name": "inner", "path": "/w/inner.js", "script_sha256": "s", "args_sha256": "a" }),
        serde_json::json!({ "kind": "workflow_finished", "call": 4, "name": "inner", "ok": false, "error": "Error: x" }),
    ]
    .into_iter()
    .map(|event| printer.line(journal_event(event)))
    .collect();
    assert_eq!(
        lines,
        [
            "phase: Find",
            "log: a\nb",
            "agent 1 [find:a.py] started",
            "agent 1 [find:a.py] done, 12345 tokens",
            "agent 2 null: schema_invalid",
            "agent 3 done, answered from the journal of the resumed run",
            "nested workflow inner started: /w/inner.js",
            "nested workflow inner failed: Error: x",
        ]
        .map(|line| Some(line.to_string()))
    );
    assert!(!printer.finished);
    let end = serde_json::json!({ "kind": "run_finished", "status": "completed", "result_bytes": 1, "tokens": tokens, "error": null });
    assert_eq!(printer.line(journal_event(end)), None);
    assert!(printer.finished);
}
