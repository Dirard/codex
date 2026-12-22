use super::*;
use crate::schema::MAX_SCHEMA_BYTES;
use pretty_assertions::assert_eq;

/// An object schema with property `a` and the given `required`.
fn object_with(a: Value, required: Value) -> Value {
    json!({ "type": "object", "properties": { "a": a }, "required": required })
}

/// R2.6: a strict schema reaches the provider byte for byte.
#[test]
fn strict_schemas_stay_as_they_are() {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["b", "a"],
        "properties": {
            "b": { "type": "string", "pattern": "^x" },
            "a": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
        },
    });
    let prepared = prepare(&schema).expect("strict");
    assert_eq!(prepared.unchecked, Vec::<String>::new());
    assert_eq!(
        prepared.native.expect("native").to_string(),
        schema.to_string()
    );
}

/// R2.6: each row that has a strict form gets it, and the form passes the strict check.
#[test]
fn plain_schemas_get_a_strict_copy() {
    let string = json!({ "type": "string" });
    let closed = |a: Value| {
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": { "a": a },
            "required": ["a"],
        })
    };
    let nullable = |a: Value| json!({ "anyOf": [a, { "type": "null" }] });
    let annotated = json!({
        "type": "string", "description": "kept", "title": "kept", "default": "x",
        "examples": ["x"], "$id": "i", "$comment": "c", "deprecated": true,
        "readOnly": true, "writeOnly": false,
    });
    for (schema, expected) in [
        // No `additionalProperties`.
        (
            object_with(string.clone(), json!(["a"])),
            closed(string.clone()),
        ),
        // A property outside `required`, with and without the keyword.
        (
            object_with(string.clone(), json!([])),
            closed(nullable(string.clone())),
        ),
        (
            json!({ "type": "object", "properties": { "a": string } }),
            closed(nullable(string.clone())),
        ),
        (
            object_with(annotated, json!(["a"])),
            closed(json!({ "type": "string", "description": "kept", "title": "kept" })),
        ),
        (
            object_with(
                json!({ "type": "array", "items": { "type": "string" }, "uniqueItems": true }),
                json!(["a"]),
            ),
            closed(json!({ "type": "array", "items": { "type": "string" } })),
        ),
        (
            object_with(json!({ "type": "string", "format": "date" }), json!(["a"])),
            closed(json!({ "type": "string", "format": "date" })),
        ),
        // Providers refuse a `const` without its type.
        (
            object_with(json!({ "const": "x" }), json!(["a"])),
            closed(json!({ "const": "x", "type": "string" })),
        ),
        (
            object_with(json!({ "const": 3 }), json!([])),
            closed(nullable(json!({ "const": 3, "type": "integer" }))),
        ),
        // Objects under `items`, `anyOf` and a nullable type are closed too.
        (
            object_with(
                json!({ "type": "array", "items": object_with(string.clone(), json!([])) }),
                json!(["a"]),
            ),
            closed(json!({ "type": "array", "items": closed(nullable(string.clone())) })),
        ),
        (
            object_with(
                json!({ "anyOf": [object_with(string.clone(), json!(["a"])), string] }),
                json!(["a"]),
            ),
            closed(json!({ "anyOf": [closed(string.clone()), string] })),
        ),
        (
            object_with(
                json!({
                    "type": ["object", "null"], "properties": { "a": string },
                    "required": ["a"],
                }),
                json!(["a"]),
            ),
            closed(json!({
                "type": ["object", "null"], "additionalProperties": false,
                "properties": { "a": string }, "required": ["a"],
            })),
        ),
    ] {
        let prepared = prepare(&schema).unwrap_or_else(|error| panic!("{schema}: {error}"));
        assert_eq!(prepared.native, Some(expected), "{schema}");
        assert_eq!(prepared.unchecked, Vec::<String>::new(), "{schema}");
        check_strict_compatible(&prepared.native.expect("native"))
            .unwrap_or_else(|error| panic!("{schema}: {error}"));
    }
    // Names of properties are not keywords.
    let named = json!({
        "type": "object", "$schema": "s", "required": ["default"],
        "properties": { "default": { "type": "string" } },
    });
    let native = prepare(&named).expect("schema").native.expect("native");
    assert_eq!(
        native["properties"],
        json!({ "default": { "type": "string" } })
    );
    assert_eq!(native.get("$schema"), None);
}

/// R2.5–R2.7: what strict structured output cannot express goes in the task; only keywords
/// that nobody checks are named.
#[test]
fn other_schemas_go_in_the_task() {
    let string = json!({ "type": "string" });
    for (schema, unchecked) in [
        (json!({ "type": "object" }), vec![]),
        (json!({ "type": "object", "properties": {} }), vec![]),
        (
            json!({ "type": "object", "additionalProperties": { "type": "string" } }),
            vec![],
        ),
        (
            object_with(json!({ "type": "object" }), json!(["a"])),
            vec![],
        ),
        (
            json!({
                "type": "object", "properties": { "a": string }, "required": ["a"],
                "additionalProperties": true,
            }),
            vec![],
        ),
        (
            object_with(json!({ "type": "array" }), json!(["a"])),
            vec![],
        ),
        (object_with(json!({}), json!(["a"])), vec![]),
        // Providers refuse `anyOf` at the root, and a list has no scalar type to add.
        (
            json!({
                "type": "object", "properties": { "a": string }, "required": ["a"],
                "additionalProperties": false, "anyOf": [object_with(string.clone(), json!(["a"]))],
            }),
            vec![],
        ),
        (object_with(json!({ "const": ["x"] }), json!(["a"])), vec![]),
        // The provider would enforce `format`; the task only asks for it.
        (
            json!({
                "type": "object", "additionalProperties": { "type": "string", "format": "date" },
            }),
            vec!["format"],
        ),
        (object_with(json!(true), json!(["a"])), vec![]),
        (
            object_with(json!({ "enum": [], "anyOf": "x" }), json!(["a"])),
            vec![],
        ),
        (
            object_with(
                json!({ "type": "array", "items": [string, { "type": "integer" }] }),
                json!(["a"]),
            ),
            vec!["items (a list)"],
        ),
        (
            json!({
                "type": "object", "$defs": { "x": string },
                "properties": {
                    "a": { "$ref": "#/$defs/x" },
                    "b": { "type": "array", "items": { "oneOf": [string] } },
                    "c": { "anyOf": [{ "allOf": [string] }] },
                },
                "additionalProperties": { "not": string },
            }),
            vec!["$defs", "$ref", "allOf", "not", "oneOf"],
        ),
    ] {
        assert_eq!(
            prepare(&schema),
            Ok(PreparedSchema {
                native: None,
                unchecked: unchecked.into_iter().map(str::to_string).collect(),
            }),
            "{schema}"
        );
    }

    // Each optional level takes two levels of the strict copy.
    let nested = |levels: usize| {
        (0..levels).fold(string.clone(), |schema, _| object_with(schema, json!([])))
    };
    assert!(prepare(&nested(5)).expect("shallow").native.is_some());
    let deep = prepare(&nested(6)).expect("within the author's limit");
    assert_eq!((deep.native, deep.unchecked), (None, Vec::new()));
}

/// R2.5: the only schemas that are errors.
#[test]
fn unusable_schemas_are_errors() {
    let string = json!({ "type": "string" });
    let nested = (0..=10).fold(string.clone(), |schema, _| {
        object_with(schema, json!(["a"]))
    });
    let big = json!({ "type": "object", "description": "d".repeat(MAX_SCHEMA_BYTES) });
    for (schema, expected) in [
        (json!({ "type": "array", "items": string }), "root schema"),
        (json!({ "properties": { "a": string } }), "root schema"),
        (json!("text"), "JSON Schema object"),
        (
            object_with(string, json!(["b"])),
            "$: `required` names `b`, which is not in `properties`",
        ),
        (
            object_with(json!({ "type": "text" }), json!(["a"])),
            "$.a: unknown type `text`",
        ),
        (
            json!({ "type": "object", "additionalProperties": { "type": "any" } }),
            "$.*: unknown type `any`",
        ),
        (nested, "nested deeper than 10 levels"),
        (big, "the limit is 65536"),
    ] {
        let error = prepare(&schema).unwrap_err();
        assert!(error.contains(expected), "{expected}: {error}");
    }
    // `required` without `properties` names nothing that is missing.
    prepare(&json!({ "type": "object", "required": ["a"] })).expect("no properties");
}

/// R2.7: `null` leaves an optional property that does not allow it, wherever the object is,
/// and stays where the author allows or requires the property.
#[test]
fn nulls_of_the_strict_copy_are_removed() {
    let item = json!({
        "type": "object",
        "required": ["name"],
        "properties": {
            "name": { "type": "string" },
            "note": { "type": "string" },
            "line": { "type": ["integer", "null"] },
            "any": {},
        },
    });
    let given = json!({ "name": "n", "note": null, "line": null, "any": null });
    let kept = json!({ "name": "n", "line": null, "any": null });
    assert_eq!(restore(&item, given.clone()), kept);
    // A required property keeps its null, and validation reports it.
    let invalid = restore(&item, json!({ "name": null, "note": null }));
    assert_eq!(invalid, json!({ "name": null }));
    assert!(validate_value(&item, &invalid).is_err());

    let schema = json!({
        "type": "object",
        "properties": {
            "object": item,
            "list": { "type": "array", "items": item },
            "either": { "anyOf": [{ "type": "string" }, item] },
        },
        "additionalProperties": item,
    });
    let given = json!({
        "object": given, "list": [given], "either": given, "extra": given,
    });
    let restored = restore(&schema, given);
    assert_eq!(
        restored,
        json!({ "object": kept, "list": [kept], "either": kept, "extra": kept })
    );
    validate_value(&schema, &restored).expect("valid for the author");
    assert_eq!(
        restore(&schema, json!({ "object": null, "either": null })),
        json!({})
    );
}

/// R2.7: `uniqueItems` and a schema in `additionalProperties` are checked locally; keywords
/// outside the subset reject nothing.
#[test]
fn local_checks_cover_what_the_provider_does_not() {
    let unique = object_with(
        json!({ "type": "array", "uniqueItems": true }),
        json!(["a"]),
    );
    validate_value(&unique, &json!({ "a": [1, "1", { "x": 1, "y": 2 }] })).expect("unique");
    assert_eq!(
        validate_value(
            &unique,
            &json!({ "a": [{ "x": 1, "y": 2 }, 3, { "y": 2, "x": 1 }] })
        ),
        Err(vec!["$.a[2]: duplicate item".to_string()])
    );

    let dictionary = json!({ "type": "object", "additionalProperties": { "type": "string" } });
    validate_value(&dictionary, &json!({ "x": "1" })).expect("dictionary");
    assert_eq!(
        validate_value(&dictionary, &json!({ "x": "1", "y": 2 })),
        Err(vec!["$.y: expected string, got number".to_string()])
    );

    let foreign = json!({
        "type": "object",
        "properties": {
            "ref": { "$ref": "#/$defs/x" },
            "list": { "type": "array", "prefixItems": [{ "type": "string" }], "items": false },
        },
        "patternProperties": { "^x-": { "type": "string" } },
        "additionalProperties": false,
    });
    validate_value(&foreign, &json!({ "ref": 1, "list": ["a"], "x-1": "v" })).expect("unchecked");
}
