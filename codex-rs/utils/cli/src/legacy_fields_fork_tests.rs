use std::collections::BTreeSet;

use crate::CliConfigOverrides;

fn legacy_keys(overrides: &[&str]) -> Result<BTreeSet<String>, String> {
    CliConfigOverrides {
        raw_overrides: overrides.iter().map(|entry| (*entry).to_string()).collect(),
    }
    .legacy_keys()
}

#[test]
fn fork_feature_and_table_keys_are_accepted() {
    let keys = legacy_keys(&[
        "features.workflows=true",
        "features.builtin_workflows=false",
        "features.output_styles=true",
        "features.exec_exit_notifications.exec_wait_timeout_ms=1000",
        "features.agent_worktree_isolation={enabled=true, default_isolation='worktree'}",
        "features.explorer_profile.model='gpt-test'",
        "features.scheduled_wakeups.max_wakeups=3",
        "features.tool_output_spill.max_age_days=2",
        "features.multi_agent_v2.message_delivery='queue'",
        "profiles.dev.features.tool_output_spill.enabled=false",
        "workflows.max_active_runs=2",
        "workflows={require_approval=true, ultra_mode='off'}",
        "output_truncation.max_lines=10",
        "output_style='concise'",
        "model_instructions_placement='developer'",
        "model_auto_compact_turn_token_limit=1000",
    ])
    .expect("fork keys are accepted");
    pretty_assertions::assert_eq!(
        keys,
        [
            "features.agent_worktree_isolation.default_isolation",
            "features.agent_worktree_isolation.enabled",
            "features.builtin_workflows",
            "features.exec_exit_notifications.exec_wait_timeout_ms",
            "features.explorer_profile.model",
            "features.multi_agent_v2.message_delivery",
            "features.output_styles",
            "features.scheduled_wakeups.max_wakeups",
            "features.tool_output_spill.max_age_days",
            "features.workflows",
            "model_auto_compact_turn_token_limit",
            "model_instructions_placement",
            "output_style",
            "output_truncation.max_lines",
            "profiles.*.features.tool_output_spill.enabled",
            "workflows.max_active_runs",
            "workflows.require_approval",
            "workflows.ultra_mode",
        ]
        .map(String::from)
        .into_iter()
        .collect::<BTreeSet<_>>()
    );
}

#[test]
fn unknown_keys_under_fork_tables_stay_rejected() {
    for entry in [
        "workflows.future_limit=1",
        "features.tool_output_spill.future=1",
        "output_truncation={max_bytes=1, future=2}",
    ] {
        let error = legacy_keys(&[entry]).expect_err(entry);
        assert!(
            error.contains("unknown configuration field"),
            "{entry}: {error}"
        );
    }
}
