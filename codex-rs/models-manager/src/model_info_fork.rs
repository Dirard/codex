//! Fork: catalog texts name the fork's Code Mode catalog global.
//!
//! The fork renamed Code Mode's tool catalog global from `ALL_TOOLS` to `EXEC_TOOLS`
//! (`docs/fork/03-tools-mcp-code-mode.md`, F7): a global named `ALL_TOOLS` reads as the full
//! registry and invites loops over direct-only tools. Model catalogs, bundled or served by a
//! provider, still name `ALL_TOOLS` in their texts (for example "Filter `ALL_TOOLS` by name or
//! description" in the instructions templates since upstream 0.170), and a model that follows
//! them gets a `ReferenceError`. Every catalog text is therefore rewritten to `EXEC_TOOLS`.

use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelMessages;
use serde_json::Value as JsonValue;

/// The global upstream's catalog texts name.
const UPSTREAM_CATALOG_GLOBAL: &str = "ALL_TOOLS";
/// The global the fork's Code Mode runtime defines.
const FORK_CATALOG_GLOBAL: &str = "EXEC_TOOLS";

/// Rewrites `ALL_TOOLS` to `EXEC_TOOLS` in every text of `model`'s catalog messages. Runs
/// before user overrides, so a configured `base_instructions` is left as written.
pub(crate) fn name_exec_tools_global(model: &mut ModelInfo) {
    let Some(messages) = model.model_messages.as_ref() else {
        return;
    };
    let Ok(mut value) = serde_json::to_value(messages) else {
        return;
    };
    if !rename_in(&mut value) {
        return;
    }
    match serde_json::from_value::<ModelMessages>(value) {
        Ok(renamed) => model.model_messages = Some(renamed),
        Err(err) => tracing::warn!(
            model = %model.slug,
            "could not rename {UPSTREAM_CATALOG_GLOBAL} in the catalog messages: {err}"
        ),
    }
}

/// Renames the global in every string of `value`; returns whether anything changed.
fn rename_in(value: &mut JsonValue) -> bool {
    match value {
        JsonValue::String(text) if text.contains(UPSTREAM_CATALOG_GLOBAL) => {
            *text = text.replace(UPSTREAM_CATALOG_GLOBAL, FORK_CATALOG_GLOBAL);
            true
        }
        // Every string is visited: `any` would stop at the first rename.
        JsonValue::Array(items) => {
            let mut changed = false;
            for item in items {
                changed |= rename_in(item);
            }
            changed
        }
        JsonValue::Object(fields) => {
            let mut changed = false;
            for field in fields.values_mut() {
                changed |= rename_in(field);
            }
            changed
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "model_info_fork_tests.rs"]
mod tests;
