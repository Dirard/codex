use super::*;
use crate::ModelsManagerConfig;
use crate::model_info::with_config_overrides;
use pretty_assertions::assert_eq;

fn bundled_models() -> Vec<ModelInfo> {
    crate::bundled_models_response()
        .expect("bundled models.json should parse")
        .models
}

fn instructions(model: &ModelInfo) -> String {
    model
        .model_messages
        .as_ref()
        .and_then(|messages| messages.instructions_template.as_ref())
        .map(|template| template.as_str().to_owned())
        .unwrap_or_default()
}

#[test]
fn bundled_instructions_name_the_fork_catalog_global() {
    let models = bundled_models();
    assert!(
        models
            .iter()
            .any(|model| instructions(model).contains("`ALL_TOOLS`")),
        "the bundled catalog no longer names ALL_TOOLS; this rename may be obsolete"
    );
    for model in models {
        let slug = model.slug.clone();
        let resolved = with_config_overrides(model, &ModelsManagerConfig::default());
        let text = instructions(&resolved);
        assert!(!text.contains("ALL_TOOLS"), "{slug} still names ALL_TOOLS");
    }
}

#[test]
fn rewrites_every_catalog_text_and_keeps_the_rest() {
    let mut model = bundled_models().remove(0);
    let messages = model.model_messages.get_or_insert_default();
    messages.instructions_template = Some("Filter `ALL_TOOLS` by name. ALL_TOOLS again.".into());
    messages.content_filter_guidance = Some("No mention here.".into());
    name_exec_tools_global(&mut model);
    let messages = model.model_messages.expect("messages are kept");
    assert_eq!(
        (
            messages
                .instructions_template
                .map(|text| text.as_str().to_owned()),
            messages
                .content_filter_guidance
                .map(|text| text.as_str().to_owned()),
        ),
        (
            Some("Filter `EXEC_TOOLS` by name. EXEC_TOOLS again.".to_owned()),
            Some("No mention here.".to_owned()),
        )
    );
}

#[test]
fn configured_base_instructions_are_left_as_written() {
    let model = bundled_models().remove(0);
    let config = ModelsManagerConfig {
        base_instructions: Some("Use ALL_TOOLS as I say.".to_string()),
        ..Default::default()
    };
    let resolved = with_config_overrides(model, &config);
    assert_eq!(instructions(&resolved), "Use ALL_TOOLS as I say.");
}
