//! Plain JSON Schemas in `agent({ schema })`: a strict copy for the provider and the answer
//! back in the author's terms (`specs/claude-workflows-on-codex-2026-12-21.md`, UC2,
//! R2.5–R2.7).

use std::collections::BTreeSet;

use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::schema::check_agent_schema;
use crate::schema::check_strict_compatible;
use crate::schema::is_checked_keyword;
use crate::schema::validate_value;

/// Keywords that only describe a schema; strict structured output refuses them.
const ANNOTATIONS: &[&str] = &[
    "default",
    "examples",
    "$schema",
    "$id",
    "$comment",
    "deprecated",
    "readOnly",
    "writeOnly",
];
/// Strict structured output refuses it, [`validate_value`] checks it.
const UNIQUE_ITEMS: &str = "uniqueItems";

/// How the schema of a call reaches its agent.
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedSchema {
    /// The strict schema for the provider's structured output; `None` puts the author's schema
    /// in the task.
    pub native: Option<Value>,
    /// Keywords the answer is not checked against, sorted; none for a native schema, which the
    /// provider enforces.
    pub unchecked: Vec<String>,
}

/// R2.5, R2.6: check the author's schema and derive the strict one. A strict schema stays as
/// it is. Otherwise a copy closes its objects, asks for optional properties as nullable ones,
/// gives a bare `const` its type and loses its annotations; a schema that is still not strict
/// goes in the task.
pub fn prepare(schema: &Value) -> Result<PreparedSchema, String> {
    check_agent_schema(schema)?;
    if check_strict_compatible(schema).is_ok() {
        return Ok(PreparedSchema {
            native: Some(schema.clone()),
            unchecked: Vec::new(),
        });
    }
    let copy = strict_copy(schema);
    if check_strict_compatible(&copy).is_ok() {
        return Ok(PreparedSchema {
            native: Some(copy),
            unchecked: Vec::new(),
        });
    }
    let mut unchecked = BTreeSet::new();
    collect_unchecked(schema, &mut unchecked);
    Ok(PreparedSchema {
        native: None,
        unchecked: unchecked.into_iter().collect(),
    })
}

/// R2.7: undo the nullable properties of the strict copy: `null` in a property that is
/// optional and does not allow it is left out. A value under `anyOf` is restored by the first
/// variant it then matches. The result is still to be validated.
pub fn restore(schema: &Value, value: Value) -> Value {
    let Value::Object(node) = schema else {
        return value;
    };
    let value = match node.get("anyOf") {
        Some(Value::Array(variants)) => variants
            .iter()
            .map(|variant| (variant, restore(variant, value.clone())))
            .find(|(variant, restored)| validate_value(variant, restored).is_ok())
            .map_or(value, |(_, restored)| restored),
        _ => value,
    };
    match value {
        Value::Object(object) => Value::Object(restore_object(node, object)),
        Value::Array(items) => match node.get("items") {
            Some(item_schema) => Value::Array(
                items
                    .into_iter()
                    .map(|item| restore(item_schema, item))
                    .collect(),
            ),
            None => Value::Array(items),
        },
        scalar => scalar,
    }
}

fn restore_object(node: &Map<String, Value>, object: Map<String, Value>) -> Map<String, Value> {
    let required = names(node.get("required"));
    let property = |name: &str| node.get("properties").and_then(|all| all.get(name));
    object
        .into_iter()
        .filter_map(|(name, value)| match property(&name) {
            Some(schema)
                if value.is_null()
                    && !required.contains(&name.as_str())
                    && validate_value(schema, &Value::Null).is_err() =>
            {
                None
            }
            Some(schema) => Some((name, restore(schema, value))),
            None => {
                let value = match node.get("additionalProperties") {
                    Some(schema) => restore(schema, value),
                    None => value,
                };
                Some((name, value))
            }
        })
        .collect()
}

fn strict_copy(schema: &Value) -> Value {
    let Value::Object(node) = schema else {
        return schema.clone();
    };
    let mut copy = Map::new();
    for (keyword, value) in node {
        let value = match (keyword.as_str(), value) {
            (UNIQUE_ITEMS | "required", _) => continue,
            (keyword, _) if ANNOTATIONS.contains(&keyword) => continue,
            ("items", items) => strict_copy(items),
            ("anyOf", Value::Array(variants)) => variants.iter().map(strict_copy).collect(),
            (_, value) => value.clone(),
        };
        copy.insert(keyword.clone(), value);
    }
    if !node.contains_key("type")
        && let Some(kind) = node.get("const").and_then(scalar_type)
    {
        copy.insert("type".to_string(), Value::from(kind));
    }
    if let Some(Value::Object(properties)) = node.get("properties") {
        let required = names(node.get("required"));
        let strict: Map<String, Value> = properties
            .iter()
            .map(|(name, property)| {
                let property = strict_copy(property);
                let property = if required.contains(&name.as_str()) {
                    property
                } else {
                    json!({ "anyOf": [property, { "type": "null" }] })
                };
                (name.clone(), property)
            })
            .collect();
        copy.insert("required".to_string(), strict.keys().cloned().collect());
        // An object that lists no property is open, and closing it would leave only `{}`.
        if !strict.is_empty() {
            copy.entry("additionalProperties")
                .or_insert(Value::Bool(false));
        }
        copy.insert("properties".to_string(), Value::Object(strict));
    }
    Value::Object(copy)
}

/// The JSON Schema type of a scalar.
fn scalar_type(value: &Value) -> Option<&'static str> {
    match value {
        Value::Null => Some("null"),
        Value::Bool(_) => Some("boolean"),
        Value::Number(number) if number.is_f64() => Some("number"),
        Value::Number(_) => Some("integer"),
        Value::String(_) => Some("string"),
        Value::Array(_) | Value::Object(_) => None,
    }
}

fn collect_unchecked(schema: &Value, unchecked: &mut BTreeSet<String>) {
    let Value::Object(node) = schema else {
        return;
    };
    for (keyword, value) in node {
        match (keyword.as_str(), value) {
            ("properties", Value::Object(properties)) => {
                for property in properties.values() {
                    collect_unchecked(property, unchecked);
                }
            }
            ("anyOf", Value::Array(variants)) => {
                for variant in variants {
                    collect_unchecked(variant, unchecked);
                }
            }
            // A list of schemas by position, which later drafts call `prefixItems`.
            ("items", Value::Array(_)) => {
                unchecked.insert("items (a list)".to_string());
            }
            ("items" | "additionalProperties", subschema) => {
                collect_unchecked(subschema, unchecked);
            }
            (keyword, _)
                if keyword != UNIQUE_ITEMS
                    && !ANNOTATIONS.contains(&keyword)
                    && !is_checked_keyword(keyword) =>
            {
                unchecked.insert(keyword.to_string());
            }
            _ => {}
        }
    }
}

fn names(value: Option<&Value>) -> Vec<&str> {
    match value {
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
#[path = "schema_compat_tests.rs"]
mod tests;
