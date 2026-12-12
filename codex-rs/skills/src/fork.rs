//! Fork: the bundled `write-workflow-scripts` skill (`specs/workflow-skill-2026-12-11.md`).
//!
//! - UC2: the skill package lives in `assets/samples/write-workflow-scripts/` and is installed
//!   with the other system skills.
//! - UC3: it is explicit-only by its `agents/openai.yaml`; the skills extension shows it in the
//!   catalog of a step that exposes the `workflow` tool, and `skills/list` hides it where
//!   workflows are off. Both find it by [`WORKFLOW_SKILL_NAME`].
//! - UC1: the `workflow` tool description names it in its pointer paragraph.

/// UC1, UC3: name of the bundled skill that teaches how to write and run workflow scripts.
pub const WORKFLOW_SKILL_NAME: &str = "write-workflow-scripts";

/// UC2.2 (R2.2.3): the text of a bundled system skill file, by its path under the bundled
/// directory, such as `write-workflow-scripts/references/examples.md`. Tests use it to run the
/// skill's example scripts on the engine.
pub fn system_skill_file(path: &str) -> Option<&'static str> {
    super::SYSTEM_SKILLS_DIR
        .get_file(path)
        .and_then(include_dir::File::contents_utf8)
}

#[cfg(test)]
#[path = "fork_tests.rs"]
mod tests;
