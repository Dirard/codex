//! Saved workflow scripts: `workflow(name, args)` in a script and the `workflow` tool's `name`
//! (UC12, R12.1–R12.4), with the built-in scripts of the binary as the last source while
//! `builtin_workflows` is enabled (`specs/builtin-workflows-2026-11-07.md`, UC1), and script
//! files named by path (`specs/claude-workflows-on-codex-2026-12-21.md`, UC1, R1.9, R1.10).

use std::path::PathBuf;

use codex_config::ConfigLayerSource;
use codex_utils_path_uri::PathUri;
use codex_workflow::JournalEvent;
use codex_workflow::MAX_SCRIPT_BYTES;
use codex_workflow::ParsedScript;
use codex_workflow::SavedScript;
use codex_workflow::ScriptOrigin;
use codex_workflow::build_nested_source;
use codex_workflow::check_args_size;
use codex_workflow::find_saved_script;
use codex_workflow::parse_script;
use codex_workflow::read_text_file;
use codex_workflow::sha256_hex;
use codex_workflow::validate_args;
use serde::Deserialize;
use serde_json::Value as JsonValue;
use serde_json::json;

use super::run::WorkflowRun;
use super::run::renamed_note;
use crate::config::Config;
use crate::session::step_context::StepContext;

/// R12.1: folders searched for `<name>.js`: `workflows` of every enabled project `.codex`
/// folder, nearest to the working directory first, then `$CODEX_HOME/workflows`. Layers of
/// untrusted projects are disabled and skipped, so their scripts never load.
pub(super) fn saved_script_dirs(config: &Config) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = config
        .config_layer_stack
        .layers_high_to_low()
        .filter_map(|layer| match &layer.name {
            ConfigLayerSource::Project { dot_codex_folder } => {
                Some(dot_codex_folder.as_path().join("workflows"))
            }
            _ => None,
        })
        .collect();
    dirs.push(config.codex_home.as_path().join("workflows"));
    dirs
}

/// UC12, R12.3, R12.4: find a saved script for the `workflow` tool's `name`; with
/// `builtin_workflows` the built-in scripts are the last source (builtin-workflows R1.1–R1.4).
pub(super) fn load_saved_script(config: &Config, name: &str) -> Result<SavedScript, String> {
    find_saved_script(&saved_script_dirs(config), name, builtins_enabled(config))
}

/// Dialects R1.9, R1.10: read the script file at `path`, relative to the working directory of
/// the thread's local environment. Codex opens the file itself, outside the sandbox, so the
/// permissions of the step must allow reading both the path and the file it leads to: an agent
/// could have put a symbolic link there.
pub(super) fn read_script_file(
    step_context: &StepContext,
    path: &str,
) -> Result<(PathBuf, String), String> {
    let environment = step_context
        .environments
        .local()
        .ok_or("script files are read only in a thread with a local environment")?;
    let cwd = environment
        .cwd()
        .to_abs_path()
        .map_err(|error| format!("the working directory is not a local path: {error}"))?;
    let path = cwd.join(path);
    let sandbox = environment.sandbox_context(
        step_context
            .turn
            .granted_permissions(&environment.selection.environment_id),
    );
    let policy = sandbox.permissions.file_system_sandbox_policy();
    let context = sandbox.policy_context();
    let can_read = policy.read_path_matcher(&context);
    let denied = || {
        format!(
            "the permissions of this thread do not allow reading {}",
            path.display()
        )
    };
    if !can_read(&PathUri::from_abs_path(&path)) {
        return Err(denied());
    }
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("{} cannot be read: {error}", path.display()))?;
    if !can_read(&PathUri::from_abs_path(&resolved)) {
        return Err(denied());
    }
    let source = read_text_file(resolved.as_path(), MAX_SCRIPT_BYTES)?;
    Ok((path.into_path_buf(), source))
}

/// Builtin-workflows R1.3: built-in scripts exist only with their feature.
pub(super) fn builtins_enabled(config: &Config) -> bool {
    config
        .features
        .enabled(codex_features::Feature::BuiltinWorkflows)
}

/// Builtin-workflows R1.5, R1.7: the origin of a saved script as the run log and the start
/// result name it: `built-in`, or the path and the built-in it replaces.
pub(super) fn origin_text(saved: &SavedScript) -> String {
    match &saved.origin {
        ScriptOrigin::File(path) if saved.replaces_builtin => {
            format!("{}; replaces the built-in {}", path.display(), saved.name)
        }
        origin => origin.to_string(),
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WorkflowCall {
    Load {
        call: u64,
        /// A saved script; exactly one of `name` and `script_path` is given.
        #[serde(default)]
        name: Option<String>,
        /// Dialects R1.9: `workflow({ scriptPath })`.
        #[serde(default)]
        script_path: Option<String>,
        args_json: String,
    },
    Finished {
        call: u64,
        name: String,
        ok: bool,
        error: Option<String>,
    },
}

/// UC12: serve the `__wf_workflow` host call of a run's cell. `load` finds, checks and
/// compiles a saved script or a script file into the function the prelude runs in the same
/// cell (R12.1); a failed lookup or check comes back as an error the prelude throws (R12.4).
/// `finished` records the nested run's outcome.
pub(super) fn handle_workflow_call(
    step_context: &StepContext,
    run: &WorkflowRun,
    input: Option<JsonValue>,
) -> Result<JsonValue, String> {
    let call: WorkflowCall = serde_json::from_value(input.unwrap_or(JsonValue::Null))
        .map_err(|error| format!("invalid workflow() call: {error}"))?;
    match call {
        WorkflowCall::Load {
            call,
            name,
            script_path,
            args_json,
        } => {
            let (target, script) = match (name, script_path) {
                (Some(name), None) => (format!("{name:?}"), load_named(step_context, &name)),
                (None, Some(path)) => (
                    json!({ "scriptPath": path }).to_string(),
                    load_file(step_context, &path),
                ),
                _ => return Err("invalid workflow() call: pass a name or a path".to_string()),
            };
            Ok(
                match script.and_then(|script| start_nested(run, call, script, &args_json)) {
                    Ok(loaded) => loaded,
                    Err(message) => {
                        run.log_line(&format!("workflow({target}) failed to load: {message}"));
                        json!({ "ok": false, "error": "load", "message": format!("workflow({target}): {message}") })
                    }
                },
            )
        }
        WorkflowCall::Finished {
            call,
            name,
            ok,
            error,
        } => {
            // The log and the journal show the same error, with the author's file names.
            let error = error.map(|error| codex_workflow::display_error(&error));
            if let Some(error) = &error {
                run.log_line(&format!("workflow {name} failed: {error}"));
            } else {
                run.log_line(&format!("workflow {name} finished"));
            }
            run.journal(JournalEvent::WorkflowFinished {
                call,
                name,
                ok,
                error,
            });
            Ok(json!({}))
        }
    }
}

/// A script a nested call found, statically checked.
struct NestedScript {
    /// The name the nested run is logged under: the requested one, or `meta.name` of a file.
    name: String,
    saved: SavedScript,
    parsed: ParsedScript,
}

fn load_named(step_context: &StepContext, name: &str) -> Result<NestedScript, String> {
    let saved = load_saved_script(&step_context.turn.config, name)?;
    let parsed = parse_script(&saved.source)
        .map_err(|error| format!("saved script {}: {error}", saved.origin))?;
    Ok(NestedScript {
        name: name.to_string(),
        saved,
        parsed,
    })
}

fn load_file(step_context: &StepContext, path: &str) -> Result<NestedScript, String> {
    let (path, source) = read_script_file(step_context, path)?;
    let parsed =
        parse_script(&source).map_err(|error| format!("script {}: {error}", path.display()))?;
    let name = parsed.meta.name.clone();
    Ok(NestedScript {
        saved: SavedScript {
            name: name.clone(),
            origin: ScriptOrigin::File(path),
            source,
            replaces_builtin: false,
        },
        name,
        parsed,
    })
}

fn start_nested(
    run: &WorkflowRun,
    call: u64,
    script: NestedScript,
    args_json: &str,
) -> Result<JsonValue, String> {
    let NestedScript {
        name,
        saved,
        parsed,
    } = script;
    check_args_size(args_json).map_err(|error| error.to_string())?;
    // Builtin-workflows R3.3: args that do not match `meta.args` start no nested agent.
    validate_args(&parsed.meta, args_json)?;
    // Builtin-workflows R1.7: a built-in script journals `built-in:<name>` as its path.
    run.journal(JournalEvent::WorkflowStarted {
        call,
        name: name.clone(),
        path: saved.origin.journal_path(),
        script_sha256: sha256_hex(saved.source.as_bytes()),
        args_sha256: sha256_hex(args_json.as_bytes()),
    });
    // Dialects R1.11: a built-in script does not announce its dialect.
    let dialect = if parsed.legacy && !matches!(saved.origin, ScriptOrigin::Builtin { .. }) {
        "; legacy dialect"
    } else {
        ""
    };
    run.log_line(&format!(
        "workflow {name} started ({}){dialect}",
        origin_text(&saved)
    ));
    if name == parsed.meta.name
        && let Some(note) = renamed_note(&parsed)
    {
        run.log_line(&note);
    }
    Ok(json!({
        "ok": true,
        "name": name,
        "source": build_nested_source(&parsed.body, &name),
        "args_json": args_json,
        "legacy": parsed.legacy,
    }))
}
