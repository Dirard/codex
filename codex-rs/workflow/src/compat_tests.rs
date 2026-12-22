use super::*;
use crate::key::call_key;
use pretty_assertions::assert_eq;
use serde_json::json;

fn roles() -> Vec<String> {
    ["default", "explorer", "reviewer", "worker"]
        .map(str::to_string)
        .to_vec()
}

fn options(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(options) => options,
        other => panic!("options must be an object: {other}"),
    }
}

/// The options after normalization and the removed Claude model, or the error.
fn normalize(value: Value) -> Result<(Value, Option<String>), String> {
    let mut options = options(value);
    let model = normalize_options(&mut options, |model| model == "claude-local", &roles())?;
    Ok((Value::Object(options), model))
}

/// R2.1: Claude agent types and role names become `agent_type`; other options stay.
#[test]
fn agent_types_become_roles() {
    for (given, expected) in [
        (json!({ "agentType": "general-purpose" }), json!({})),
        (
            json!({ "agentType": "Explore", "label": "l" }),
            json!({ "agent_type": "explorer", "label": "l" }),
        ),
        (
            json!({ "agentType": "Plan" }),
            json!({ "agent_type": "explorer" }),
        ),
        (
            json!({ "agentType": "reviewer" }),
            json!({ "agent_type": "reviewer" }),
        ),
        (
            json!({ "agentType": "Explore", "agent_type": "explorer" }),
            json!({ "agent_type": "explorer" }),
        ),
        (
            json!({ "agentType": "worker", "agent_type": null }),
            json!({ "agent_type": "worker" }),
        ),
        (json!({ "agentType": null }), json!({})),
        // `agent_type` alone is checked when the agent starts, as before.
        (
            json!({ "agent_type": "no-such-role" }),
            json!({ "agent_type": "no-such-role" }),
        ),
    ] {
        assert_eq!(normalize(given.clone()), Ok((expected, None)), "{given}");
    }

    let unknown = normalize(json!({ "agentType": "code-reviewer" })).unwrap_err();
    assert_eq!(
        unknown,
        "agentType \"code-reviewer\" is unknown; use \"general-purpose\", \"Explore\", \"Plan\" or a role: default, explorer, reviewer, worker"
    );
    for conflict in [
        json!({ "agentType": "Explore", "agent_type": "worker" }),
        json!({ "agentType": "general-purpose", "agent_type": "worker" }),
    ] {
        let error = normalize(conflict.clone()).unwrap_err();
        assert!(
            error.contains("name different agents"),
            "{conflict}: {error}"
        );
    }
    let error = normalize(json!({ "agentType": 7 })).unwrap_err();
    assert_eq!(error, "agentType must be a string, not 7");
}

/// R2.1: a role configured under the name of a Claude type is that role.
#[test]
fn configured_roles_win_over_claude_types() {
    let mut options = options(json!({ "agentType": "Plan" }));
    let roles = ["Plan".to_string()];
    assert_eq!(normalize_options(&mut options, |_| false, &roles), Ok(None));
    assert_eq!(Value::Object(options), json!({ "agent_type": "Plan" }));
}

/// R2.2: Claude model names are removed unless the catalog has them; other names stay.
#[test]
fn claude_models_are_dropped() {
    for model in [
        "opus",
        "sonnet",
        "haiku",
        "fable",
        "inherit",
        "default",
        "best",
        "opusplan",
        "opus[1m]",
        "claude-opus-4-5",
        "claude-sonnet-4-5-20250929[1m]",
    ] {
        assert_eq!(
            normalize(json!({ "model": model, "effort": "max" })),
            Ok((json!({ "effort": "max" }), Some(model.to_string()))),
            "{model}"
        );
    }
    for model in ["gpt-5.5", "claude-local", "Opus", "my-claude-model"] {
        assert_eq!(
            normalize(json!({ "model": model })),
            Ok((json!({ "model": model }), None)),
            "{model}"
        );
    }
}

/// R2.8: calls that mean the same agent have the same key, whatever names they use.
#[test]
fn normalized_calls_share_their_keys() {
    let key = |value: Value| {
        let mut options = options(value);
        normalize_options(&mut options, |_| false, &roles()).expect("options");
        call_key("task", &options)
    };
    assert_eq!(
        key(json!({ "agentType": "Explore" })),
        key(json!({ "agent_type": "explorer" }))
    );
    assert_ne!(key(json!({ "agentType": "Explore" })), key(json!({})));
    assert_eq!(
        key(json!({ "model": "opus", "effort": "high" })),
        key(json!({ "effort": "high" }))
    );
    assert_ne!(
        key(json!({ "model": "gpt-5.5" })),
        key(json!({ "model": "opus" }))
    );
}
