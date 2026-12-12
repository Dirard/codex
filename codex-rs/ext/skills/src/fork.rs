//! Fork: the bundled `write-workflow-scripts` skill in the catalog of a step that exposes the
//! `workflow` tool (`specs/workflow-skill-2026-12-11.md`, UC3).
//!
//! The skill is installed explicit-only (`allow_implicit_invocation: false`): every session
//! shares `$CODEX_HOME/skills/.system`, whatever its features. Core marks a step whose final
//! tool plan exposes `workflow` with [`ShowWorkflowSkill`] (R3.2); the host catalog of that
//! step then lists the skill and `skills.read` opens it by name (R3.3). Built like the
//! upstream settings skill (`ShowSettingsSkill`).

use codex_extension_api::ExtensionData;
use codex_protocol::protocol::SkillScope;

use crate::catalog::SkillCatalog;
use crate::step_state::HostReads;

/// R3.2: this step exposes the `workflow` tool, so the bundled workflow skill is listed.
pub struct ShowWorkflowSkill;

/// R3.3: with [`ShowWorkflowSkill`] in the step store, the bundled system entry named
/// [`codex_skills::WORKFLOW_SKILL_NAME`] becomes visible in this step's copy of the host
/// catalog, and its id is recorded for `skills.read`. A user's disable still wins: visibility
/// is `enabled && prompt_visible`. Repository and user skills of the same name are untouched.
pub(crate) fn show_workflow_skill(
    step_store: &ExtensionData,
    catalog: &mut SkillCatalog,
    reads: Option<&HostReads>,
) {
    if step_store.get::<ShowWorkflowSkill>().is_none() {
        return;
    }
    let Some(skill) = catalog.entries.iter_mut().find(|skill| {
        skill.prompt_scope() == Some(SkillScope::System)
            && skill.name == codex_skills::WORKFLOW_SKILL_NAME
    }) else {
        return;
    };
    skill.prompt_visible = true;
    if let Some(reads) = reads {
        reads.workflow_skill.get_or_init(|| skill.id.clone());
    }
}

#[cfg(test)]
#[path = "fork_tests.rs"]
mod tests;
