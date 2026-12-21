//! Fork: `skills.read` and the bundled `write-workflow-scripts` skill
//! (`specs/workflow-skill-2026-12-11.md`, R3.3).

use codex_protocol::protocol::SkillScope;

use crate::catalog::SkillCatalogEntry;
use crate::step_state::SkillsStepState;

/// Upstream opens every enabled host skill by its exact name, listed or not. The bundled
/// workflow skill describes a tool that most steps do not have, so its name stays unavailable
/// until a step that exposes `workflow` records the entry (`crate::fork::show_workflow_skill`).
/// Repository and user skills of the same name are ordinary skills.
pub(super) fn hides_workflow_skill(step: &SkillsStepState, entry: &SkillCatalogEntry) -> bool {
    entry.prompt_scope() == Some(SkillScope::System)
        && entry.name == codex_skills::WORKFLOW_SKILL_NAME
        && step
            .host_reads
            .as_ref()
            .and_then(|reads| reads.workflow_skill.get())
            != Some(&entry.id)
}
