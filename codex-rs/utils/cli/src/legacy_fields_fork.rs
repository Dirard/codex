//! Fork: `-c`/`--config` keys of the fork's own features and config tables.
//!
//! Upstream #65357 deprecated `-c` and limits it to the frozen vocabulary in
//! `legacy_fields.rs`: keys that existed when the flag was deprecated. The fork's
//! keys below predate that freeze and fork users set them with `-c` (for example
//! `codex exec -c features.workflows=true`), so `-c` keeps accepting them. Keys
//! upstream added after the freeze stay rejected, as upstream intends, and new
//! fork keys should not be added here: they belong in `config.toml` or a flag.

/// Space-separated fork field names under the config path `path`, in the format
/// of `legacy_fields::fields`.
pub(crate) fn fields(path: &str) -> &'static str {
    match path {
        "" => {
            "model_auto_compact_turn_token_limit model_instructions_placement output_style \
             output_truncation workflows"
        }
        "features" | "profiles.*.features" => {
            "agent_worktree_isolation builtin_workflows exec_exit_notifications explorer_profile \
             output_styles scheduled_wakeups tool_output_spill workflows"
        }
        "features.agent_worktree_isolation" | "profiles.*.features.agent_worktree_isolation" => {
            "base cleanup cleanup_keep_count cleanup_max_idle_hours default_isolation enabled"
        }
        "features.exec_exit_notifications" | "profiles.*.features.exec_exit_notifications" => {
            "enabled exec_wait_timeout_ms output_watch_first_match_ms output_watch_quiet_ms"
        }
        "features.explorer_profile" | "profiles.*.features.explorer_profile" => {
            "enabled max_result_tokens model reasoning_effort"
        }
        "features.multi_agent_v2" | "profiles.*.features.multi_agent_v2" => "message_delivery",
        "features.scheduled_wakeups" | "profiles.*.features.scheduled_wakeups" => {
            "enabled exec_wait_timeout_ms max_delay_seconds max_duration_minutes max_wakeups \
             min_delay_seconds"
        }
        "features.tool_output_spill" | "profiles.*.features.tool_output_spill" => {
            "enabled max_age_days max_file_bytes max_thread_bytes max_total_bytes"
        }
        "output_truncation" => "max_bytes max_lines mcp_max_lines",
        "workflows" => {
            "budget_hard_overshoot budget_mode capacity_wait_ms default_budget_tokens \
             exec_wait_timeout_ms max_active_runs max_agents_per_run max_concurrent_agents \
             max_heap_bytes notification_max_tokens require_approval structured_output ultra_mode"
        }
        _ => "",
    }
}

#[cfg(test)]
#[path = "legacy_fields_fork_tests.rs"]
mod tests;
