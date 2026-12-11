//! Fork: feature overrides that only `codex exec` applies
//! (`specs/explorer-and-questions-2026-10-25.md`).
//!
//! `exec_exit_notifications` keeps its configured value: with it enabled, exec waits for
//! background terminal notifications before it exits
//! (`specs/background-exec-notifications-2026-10-25.md`, R1.4, UC7).

use codex_core::config::WorkflowApproval;
use codex_utils_cli::CliConfigOverrides;

/// Parses the `-c` overrides of `codex exec`. The exec-only feature overrides come last,
/// so they win over the user's `-c` and `--enable` flags.
pub(crate) fn exec_cli_kv_overrides(
    config_overrides: CliConfigOverrides,
) -> Result<Vec<(String, codex_config::TomlValue)>, String> {
    let mut cli_kv_overrides = config_overrides.parse_overrides()?;
    // exec has no client that can answer questions, so Default mode never offers
    // `request_user_input` here (specs/explorer-and-questions-2026-10-25.md).
    cli_kv_overrides.push((
        "features.default_mode_request_user_input".to_string(),
        codex_config::TomlValue::Boolean(false),
    ));
    // Nor any other question tool: exec rejects `requestUserInput` and never sends the later
    // user message that would answer `request_user_input_async` (combined live run D2).
    cli_kv_overrides.push((
        "tools.experimental_request_user_input.enabled".to_string(),
        codex_config::TomlValue::Boolean(false),
    ));
    Ok(cli_kv_overrides)
}

/// Upstream #63515 made exec honor the configured approval policy and reject the approval
/// requests it receives. `workflows.require_approval = "auto"` asks unless that policy is
/// `never`, so in exec every workflow run would be asked about and declined, and
/// `codex exec review --workflow` could not run. exec has no one to ask, so there `auto`
/// starts runs without the question, as before #63515 when exec forced `never`
/// (specs/dynamic-workflow-2026-10-25.md UC7, builtin-workflows R10.1). An explicit
/// `always` still asks, so exec declines those runs.
pub(crate) fn exec_workflow_approval(
    require_approval: &mut WorkflowApproval,
    cli_kv_overrides: &mut Vec<(String, codex_config::TomlValue)>,
) {
    if *require_approval == WorkflowApproval::Auto {
        *require_approval = WorkflowApproval::Never;
        // The embedded app-server rebuilds thread configs from these overrides.
        cli_kv_overrides.push((
            "workflows.require_approval".to_string(),
            codex_config::TomlValue::String("never".to_string()),
        ));
    }
}

#[cfg(test)]
#[path = "fork_overrides_tests.rs"]
mod tests;
