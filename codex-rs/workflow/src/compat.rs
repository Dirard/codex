//! Claude Code names in the options of `agent()`: `agentType` and Claude model names become
//! Codex roles and models (`specs/claude-workflows-on-codex-2026-12-21.md`, UC2, R2.1, R2.2).

use serde_json::Map;
use serde_json::Value;

/// The read-only role that `Explore` and `Plan` stand for.
const EXPLORER_ROLE: &str = "explorer";

/// Model names of Claude Code besides `claude-*`; none of them names a Codex model.
const CLAUDE_MODELS: &[&str] = &[
    "opus", "sonnet", "haiku", "fable", "inherit", "default", "best", "opusplan",
];

/// UC2, R2.1, R2.2: rewrite the Claude names in `options` to Codex ones, in place. It runs
/// before the options are parsed and before [`crate::call_key`]: a key that ignored
/// `agentType` would let a resumed run take the answer of another agent (R2.8).
///
/// `agentType` becomes `agent_type`; a name that is neither one of `roles` nor a Claude type
/// is an error for a `TypeError`. A Claude `model` that `is_catalog_model` does not know is
/// removed and returned, so the caller can log which model the agent gets instead.
pub fn normalize_options(
    options: &mut Map<String, Value>,
    is_catalog_model: impl Fn(&str) -> bool,
    roles: &[String],
) -> Result<Option<String>, String> {
    normalize_agent_type(options, roles)?;
    let claude_model = options
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| is_claude_model(model) && !is_catalog_model(model))
        .map(str::to_string);
    if claude_model.is_some() {
        options.remove("model");
    }
    Ok(claude_model)
}

fn normalize_agent_type(options: &mut Map<String, Value>, roles: &[String]) -> Result<(), String> {
    let requested = match options.remove("agentType") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::String(requested)) => requested,
        Some(other) => return Err(format!("agentType must be a string, not {other}")),
    };
    // A configured role wins over a Claude type of the same name.
    let role = if roles.contains(&requested) {
        Some(requested.as_str())
    } else {
        match requested.as_str() {
            "general-purpose" => None,
            "Explore" | "Plan" => Some(EXPLORER_ROLE),
            _ => {
                return Err(format!(
                    "agentType {requested:?} is unknown; use \"general-purpose\", \"Explore\", \"Plan\" or a role: {}",
                    roles.join(", ")
                ));
            }
        }
    };
    if let Some(given) = options
        .remove("agent_type")
        .filter(|given| !given.is_null())
        && given.as_str() != Some(requested.as_str())
        && given.as_str() != role
    {
        return Err(format!(
            "agentType {requested:?} and agent_type {given} name different agents; pass one of them"
        ));
    }
    if let Some(role) = role {
        options.insert("agent_type".to_string(), Value::String(role.to_string()));
    }
    Ok(())
}

fn is_claude_model(model: &str) -> bool {
    // `[1m]` asks Claude Code for the long-context variant of a model.
    let name = model.strip_suffix("[1m]").unwrap_or(model);
    name.starts_with("claude-") || CLAUDE_MODELS.contains(&name)
}

#[cfg(test)]
#[path = "compat_tests.rs"]
mod tests;
