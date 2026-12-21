use super::*;
use codex_workflow::Journal;
use codex_workflow::JournalRecord;
use pretty_assertions::assert_eq;

fn charge(charged: u64) -> TokenCharge {
    TokenCharge { charged, cached: 0 }
}

fn limits(hard_budget_threshold: Option<u64>) -> RunLimits {
    RunLimits {
        max_concurrent_agents: 4,
        max_agents_per_run: 10,
        capacity_wait_ms: 0,
        budget_tokens: Some(1_000),
        notification_max_tokens: 2_000,
        max_heap_bytes: 0,
        budget_mode: if hard_budget_threshold.is_some() {
            WorkflowBudgetMode::Hard
        } else {
            WorkflowBudgetMode::Soft
        },
        hard_budget_threshold,
        structured_output: WorkflowStructuredOutput::Auto,
    }
}

/// A running run whose calls 1..=`agents` started agents.
fn test_run(
    agents: u64,
    hard_budget_threshold: Option<u64>,
    journal: Journal,
    ephemeral_files: Option<(String, String)>,
    resume: Option<JournalCache>,
) -> WorkflowRun {
    let mut tracker = RunTracker::new(
        "wf-0000abcd".to_string(),
        "budget".to_string(),
        String::new(),
        &[],
        Some(1_000),
        1,
    );
    for seq in 1..=agents {
        tracker.agent_queued(seq, None, None);
        tracker.agent_started(seq, format!("/root/wf_{seq}"), format!("t-{seq}"));
    }
    WorkflowRun::from_parts(RunParts {
        id: "wf-0000abcd".to_string(),
        meta: WorkflowMeta {
            name: "budget".to_string(),
            description: String::new(),
            phases: Vec::new(),
            args: None,
        },
        limits: limits(hard_budget_threshold),
        parent_turn_id: "turn".to_string(),
        tracker,
        updates: broadcast::channel(16).0,
        journal,
        ephemeral_files,
        resume,
        result_json: None,
        restored: false,
        notify_parent: true,
    })
}

fn budget_used(run: &WorkflowRun) -> u64 {
    run.budget_json()["used"].as_u64().expect("used")
}

/// R5.1, R5.4 (review finding 2): a response the live hook reports after the call settled
/// from the agent's total, as on a timeout, cancellation or hard budget while the hook was
/// running, is not counted again: the budget the script and the hard threshold see and the
/// snapshot agree.
#[test]
fn a_late_live_charge_is_not_counted_twice() {
    let run = test_run(1, None, Journal::in_memory(), None, None);
    run.charge_live(1, charge(100));
    // The call settles from a total that already holds the next response of 50 ...
    let total = run.settle_call_tokens(1, charge(150));
    assert_eq!(total, charge(150));
    // ... and the hook, which took the call's sink earlier, reports that response now.
    run.charge_live(1, charge(50));
    run.update(|tracker| tracker.agent_finished(1, true, None, total));
    run.charge_live(1, charge(50));
    let snapshot = run.snapshot(/*include_agents*/ true);
    assert_eq!(snapshot.charged_tokens, 150);
    assert_eq!(snapshot.agent_list[0].tokens, charge(150));
    assert_eq!(budget_used(&run), 150);
}

/// R5.4 (review finding 7): agents that cross the hard threshold at the same time cancel
/// the run's hard budget once and log it once.
#[test]
fn the_hard_budget_is_logged_once() {
    let run = test_run(8, Some(100), Journal::in_memory(), None, None);
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for seq in 1..=8 {
            let run = &run;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                run.charge_live(seq, charge(60));
            });
        }
    });
    assert!(run.hard_budget().is_cancelled());
    let logged = run
        .snapshot(/*include_agents*/ false)
        .logs_tail
        .iter()
        .filter(|line| line.contains("above its hard budget of 100"))
        .count();
    assert_eq!(logged, 1);
    assert_eq!(budget_used(&run), 480);
}

/// R6.3, R6.6 (review finding 6): a finished run drops the answers of the run it resumed,
/// and only an ephemeral run keeps its script and args in memory; a persistent run reads
/// them from its directory when `resume_from` needs them.
#[tokio::test]
async fn finished_runs_keep_no_resume_answers_and_persistent_files_stay_on_disk() {
    let records: Vec<JournalRecord> = [
        r#"{"seq":1,"kind":"agent_finished","call":1,"key":"a","ordinal":0,"ok":true,"value":"x","reason":null,"tokens":{"charged":0,"cached":0}}"#,
        r#"{"seq":2,"kind":"agent_finished","call":2,"key":"b","ordinal":0,"ok":true,"value":"y","reason":null,"tokens":{"charged":0,"cached":0}}"#,
    ]
    .iter()
    .map(|line| serde_json::from_str(line).expect("record"))
    .collect();
    let cache = JournalCache::from_records("wf-00000001", &records);
    let run = test_run(
        0,
        None,
        Journal::in_memory(),
        Some(("script".to_string(), "{\"a\":1}".to_string())),
        Some(cache),
    );
    let (answer, from) = run
        .take_cached("a", 0, /*legacy*/ false)
        .expect("cached answer");
    assert_eq!((answer.value, from.as_str()), (json!("x"), "wf-00000001"));
    run.release_finished_state();
    assert!(run.take_cached("b", 0, /*legacy*/ true).is_none());
    assert_eq!(
        run.script_and_args().await,
        Ok(("script".to_string(), "{\"a\":1}".to_string()))
    );

    let home = tempfile::tempdir().expect("tempdir");
    let dir = home.path().join("wf-0000abcd");
    let journal = Journal::create(&dir, "on disk", "[1]").expect("journal");
    let run = test_run(0, None, journal, None, None);
    assert_eq!(
        run.script_and_args().await,
        Ok(("on disk".to_string(), "[1]".to_string()))
    );
}

/// `specs/claude-workflows-on-codex-2026-12-21.md` R3.1, R3.2: the end of a call that started
/// an agent closes the source journal to every call but those of legacy scripts.
#[test]
fn a_live_end_closes_the_journal_to_claude_calls() {
    let records: Vec<JournalRecord> = ["a", "b", "c"]
        .iter()
        .zip(1..)
        .map(|(key, seq)| JournalRecord {
            seq,
            event: JournalEvent::AgentFinished {
                call: Some(seq),
                key: (*key).to_string(),
                ordinal: 0,
                label: None,
                phase: None,
                ok: true,
                value: Some(json!(key)),
                reason: None,
                tokens: TokenCharge::default(),
                cached: false,
                worktree: None,
                worktree_details: None,
            },
        })
        .collect();
    let cache = JournalCache::from_records("wf-00000001", &records);
    let run = test_run(0, None, Journal::in_memory(), None, Some(cache));
    assert!(run.take_cached("a", 0, /*legacy*/ false).is_some());
    run.mark_live_ended();
    assert!(run.take_cached("b", 0, /*legacy*/ false).is_none());
    assert!(run.take_cached("c", 0, /*legacy*/ true).is_some());
    let resume = run.snapshot(/*include_agents*/ false).resume;
    assert_eq!(resume.map(|resume| resume.served), Some(2));
}

/// `specs/claude-workflows-on-codex-2026-12-21.md` R2.2, R2.4, R2.7: a remark about an option
/// is logged once per run.
#[test]
fn remarks_are_logged_once() {
    let run = test_run(0, None, Journal::in_memory(), None, None);
    for line in ["one", "two", "one"] {
        run.log_once(line.to_string());
    }
    assert_eq!(
        run.snapshot(/*include_agents*/ false).logs_tail,
        vec!["one".to_string(), "two".to_string()]
    );
    assert_eq!(run.journal_records().expect("records").len(), 2);
}

/// `specs/claude-workflows-on-codex-2026-12-21.md` UC4.1: the end of a run started without a
/// parent notification queues none, so it cannot start a turn; the run is finished all the same.
#[tokio::test]
async fn a_run_without_notification_leaves_the_parent_idle() {
    let (session, _turn) = crate::session::tests::make_session_and_context().await;
    let session = Arc::new(session);
    let mut run = test_run(0, None, Journal::in_memory(), None, None);
    run.notify_parent = false;
    let run = Arc::new(run);
    finish_run(&session, &run, RunStatus::Completed, /*error*/ None).await;
    run.wait_finished().await;
    assert_eq!(run.status(), RunStatus::Completed);
    assert!(!session.input_queue.has_background_notifications().await);
    assert!(session.active_turn.lock().await.is_none());
}
