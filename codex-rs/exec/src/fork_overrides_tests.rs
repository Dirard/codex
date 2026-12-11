use codex_core::config::WorkflowApproval;
use pretty_assertions::assert_eq;

use super::exec_workflow_approval;

#[test]
fn exec_runs_auto_approved_workflows_without_asking() {
    let mut require_approval = WorkflowApproval::Auto;
    let mut overrides = Vec::new();
    exec_workflow_approval(&mut require_approval, &mut overrides);
    assert_eq!(require_approval, WorkflowApproval::Never);
    assert_eq!(
        overrides,
        vec![(
            "workflows.require_approval".to_string(),
            codex_config::TomlValue::String("never".to_string()),
        )]
    );
}

#[test]
fn exec_keeps_explicit_workflow_approval_settings() {
    for setting in [WorkflowApproval::Always, WorkflowApproval::Never] {
        let mut require_approval = setting;
        let mut overrides = Vec::new();
        exec_workflow_approval(&mut require_approval, &mut overrides);
        assert_eq!(require_approval, setting);
        assert!(overrides.is_empty());
    }
}
