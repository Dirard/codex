//! Fork: `skills/list` and the bundled `write-workflow-scripts` skill
//! (`specs/workflow-skill-2026-12-11.md`, UC3, R3.4).

use codex_app_server_protocol::SkillMetadata;
use codex_app_server_protocol::SkillScope;
use codex_features::Feature;
use codex_features::Features;

/// R3.4: the bundled directory is shared by projects with different features, so a cwd whose
/// config turns workflows off does not list the workflow skill, the way `skills/list` drops the
/// settings skill without `config_tools`. Repository and user skills of the same name stay.
pub(super) fn retain_workflow_skill(features: &Features, skills: &mut Vec<SkillMetadata>) {
    if features.enabled(Feature::Workflows) {
        return;
    }
    skills.retain(|skill| {
        skill.scope != SkillScope::System || skill.name != codex_skills::WORKFLOW_SKILL_NAME
    });
}
