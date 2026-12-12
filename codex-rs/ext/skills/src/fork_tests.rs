use std::sync::Arc;
use std::sync::OnceLock;

use codex_extension_api::ExtensionData;
use codex_protocol::protocol::SkillScope;
use codex_utils_path_uri::PathUri;
use pretty_assertions::assert_eq;

use super::ShowWorkflowSkill;
use super::show_workflow_skill;
use crate::catalog::SkillAuthority;
use crate::catalog::SkillCatalog;
use crate::catalog::SkillCatalogEntry;
use crate::catalog::SkillPackageId;
use crate::catalog::SkillResourceId;
use crate::catalog::SkillSourceKind;
use crate::step_state::HostReads;

/// A host skill as discovery returns it: system skills are explicit-only (R3.1).
fn host_skill(name: &str, scope: SkillScope) -> SkillCatalogEntry {
    let path = format!("/home/user/.codex/skills/{scope:?}/{name}/SKILL.md");
    let mut entry = SkillCatalogEntry::new(
        SkillPackageId(path.clone()),
        SkillAuthority::new(SkillSourceKind::Host, "host"),
        name,
        format!("{name} skill"),
        SkillResourceId::new(path),
    )
    .with_prompt_scope(scope);
    entry.prompt_visible = scope != SkillScope::System;
    entry
}

fn catalog() -> SkillCatalog {
    SkillCatalog {
        is_partial: false,
        entries: vec![
            host_skill(codex_skills::WORKFLOW_SKILL_NAME, SkillScope::Repo),
            host_skill(codex_skills::SETTINGS_SKILL_NAME, SkillScope::System),
            host_skill(codex_skills::WORKFLOW_SKILL_NAME, SkillScope::System),
            host_skill(codex_skills::WORKFLOW_SKILL_NAME, SkillScope::User),
        ],
        warnings: Vec::new(),
    }
}

fn host_reads() -> HostReads {
    HostReads {
        runtime: Arc::new(crate::HostSkillsRead {
            file_system: Arc::clone(&codex_exec_server::LOCAL_FS),
            sandbox: codex_exec_server::FileSystemSandboxContext::from_permission_profile(
                codex_protocol::models::PermissionProfile::read_only(),
                PathUri::parse("file:///skills").expect("path URI"),
            ),
            on_invocation: Box::new(|_| Box::pin(async {})),
        }),
        snapshot: None,
        settings: OnceLock::new(),
        workflow_skill: OnceLock::new(),
    }
}

/// (scope, visible to the model) of every entry, in catalog order.
fn visibility(catalog: &SkillCatalog) -> Vec<(Option<SkillScope>, bool)> {
    catalog
        .entries
        .iter()
        .map(|entry| (entry.prompt_scope(), entry.is_model_visible()))
        .collect()
}

/// R3.3, R3.5: without the step marker nothing changes and no id is recorded; with it only
/// the bundled system entry becomes visible, its id is recorded for `skills.read`, and the
/// repository and user skills of the same name and the settings skill keep their visibility.
#[test]
fn marker_shows_only_the_bundled_system_entry() {
    let reads = host_reads();
    let mut unmarked = catalog();
    show_workflow_skill(&ExtensionData::new("step"), &mut unmarked, Some(&reads));
    assert_eq!(visibility(&unmarked), visibility(&catalog()));
    assert_eq!(reads.workflow_skill.get(), None);

    let step_store = ExtensionData::new("step");
    step_store.insert(ShowWorkflowSkill);
    let mut marked = catalog();
    show_workflow_skill(&step_store, &mut marked, Some(&reads));
    assert_eq!(
        visibility(&marked),
        vec![
            (Some(SkillScope::Repo), true),
            (Some(SkillScope::System), false),
            (Some(SkillScope::System), true),
            (Some(SkillScope::User), true),
        ]
    );
    assert_eq!(reads.workflow_skill.get(), Some(&marked.entries[2].id));
    assert_eq!(reads.settings.get(), None);

    // A step without host reads still lists the skill.
    let mut without_reads = catalog();
    show_workflow_skill(&step_store, &mut without_reads, /*reads*/ None);
    assert!(without_reads.entries[2].is_model_visible());
}

/// R3.3, R3.7: a skill the user disabled with `[[skills.config]]` stays out of the catalog.
#[test]
fn user_disabled_workflow_skill_stays_hidden() {
    let step_store = ExtensionData::new("step");
    step_store.insert(ShowWorkflowSkill);
    let mut disabled = catalog();
    disabled.entries[2].enabled = false;
    show_workflow_skill(&step_store, &mut disabled, /*reads*/ None);
    assert!(!disabled.entries[2].is_model_visible());
}
