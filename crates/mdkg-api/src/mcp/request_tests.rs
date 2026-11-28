//! Test the declared request shapes with the request decoder from the same
//! registry row. No operation runs and no graph is needed.

use mdkg_ops::Request;
use serde_json::{Map, Value, json};

use crate::op::{mcp_schema_and_decoder, schema_instance, schema_width};
use crate::registry::{OPS, find};

/// Check the assertions used by the generated input schemas. JSON Schema
/// annotations (including `default` and `format`) do not constrain a value.
fn accepts(schema: &Value, value: &Value, defs: &Map<String, Value>) -> bool {
    let Some(fields) = schema.as_object() else {
        return schema == &Value::Bool(true);
    };
    fields.iter().all(|(key, rule)| match key.as_str() {
        "$ref" => {
            let name = rule
                .as_str()
                .and_then(|reference| reference.strip_prefix("#/$defs/"))
                .expect("local definition");
            accepts(&defs[name], value, defs)
        }
        "type" => {
            let has_type = |kind| match kind {
                "null" => value.is_null(),
                "string" => value.is_string(),
                "integer" => value.is_i64() || value.is_u64(),
                "boolean" => value.is_boolean(),
                "object" => value.is_object(),
                "array" => value.is_array(),
                other => panic!("unsupported schema type {other}"),
            };
            if let Some(types) = rule.as_array() {
                types.iter().any(|ty| has_type(ty.as_str().expect("type")))
            } else {
                has_type(rule.as_str().expect("type"))
            }
        }
        "const" => value == rule,
        "enum" => rule.as_array().expect("enum").contains(value),
        "oneOf" => {
            rule.as_array()
                .expect("alternatives")
                .iter()
                .filter(|part| accepts(part, value, defs))
                .count()
                == 1
        }
        "anyOf" => rule
            .as_array()
            .expect("alternatives")
            .iter()
            .any(|part| accepts(part, value, defs)),
        "required" => value.as_object().is_none_or(|obj| {
            rule.as_array()
                .expect("required keys")
                .iter()
                .all(|key| obj.contains_key(key.as_str().expect("key")))
        }),
        "properties" => value.as_object().is_none_or(|obj| {
            obj.iter()
                .all(|(key, value)| rule.get(key).is_none_or(|s| accepts(s, value, defs)))
        }),
        "additionalProperties" => {
            rule == &Value::Bool(true)
                || value.as_object().is_none_or(|obj| {
                    assert_eq!(rule, &Value::Bool(false));
                    obj.keys()
                        .all(|key| fields["properties"].get(key).is_some())
                })
        }
        "minimum" => value
            .as_f64()
            .is_none_or(|v| v >= rule.as_f64().expect("minimum")),
        "minItems" => value
            .as_array()
            .is_none_or(|v| v.len() as u64 >= rule.as_u64().expect("minItems")),
        "items" => value
            .as_array()
            .is_none_or(|v| v.iter().all(|item| accepts(rule, item, defs))),
        "contains" => value
            .as_array()
            .is_none_or(|v| v.iter().any(|item| accepts(rule, item, defs))),
        "pattern" => {
            assert_eq!(rule, "[^,]", "unsupported pattern");
            value.as_str().is_none_or(|v| v.chars().any(|ch| ch != ','))
        }
        "$schema" | "$defs" | "title" | "description" | "format" | "default" => true,
        other => panic!("unsupported schema assertion {other}"),
    })
}

/// Give the instance builder each object form in turn, with its additional
/// required keys and property constraints. Check the samples against the
/// original schema, where the constraints from both levels still apply.
fn forms(schema: &Value) -> Vec<Value> {
    let Some(alternatives) = schema["oneOf"].as_array() else {
        return vec![schema.clone()];
    };
    alternatives
        .iter()
        .map(|part| {
            let mut form = schema.clone();
            form.as_object_mut()
                .expect("request schema")
                .remove("oneOf");
            let mut required = schema["required"].as_array().cloned().unwrap_or_default();
            for key in part["required"]
                .as_array()
                .expect("alternative required keys")
            {
                if !required.contains(key) {
                    required.push(key.clone());
                }
            }
            form["required"] = json!(required);
            if let Some(properties) = part["properties"].as_object() {
                for (key, constraint) in properties {
                    form["properties"][key]
                        .as_object_mut()
                        .expect("common property")
                        .extend(
                            constraint
                                .as_object()
                                .expect("property constraints")
                                .clone(),
                        );
                }
            }
            form
        })
        .collect()
}

#[test]
fn every_generated_tool_input_schema_accepts_only_decodable_field_shapes() {
    let mut checked = 0;
    let mut mismatches = Vec::new();
    for op in OPS.iter().filter(|op| op.mcp_schemas.is_some()) {
        checked += 1;
        let (schema, decode) = mcp_schema_and_decoder(op);
        let empty = Map::new();
        let defs = schema["$defs"].as_object().unwrap_or(&empty);
        let props = schema["properties"]
            .as_object()
            .expect("request properties");
        for (field, property) in props {
            if let Some(default) = property.get("default")
                && !accepts(property, default, defs)
            {
                mismatches.push(format!(
                    "{}.{field}: default {default} violates its field schema",
                    op.name
                ));
            }
        }
        let mut probe = |body| {
            let request = Request { op: op.name, body };
            if let Err(report) = decode(&request) {
                mismatches.push(format!(
                    "{} with {}: {}",
                    op.name, request.body, report.diagnostics[0].message
                ));
            }
        };
        for form in forms(&schema) {
            let required = schema_instance(&form, defs, false, 0, 0);
            assert!(
                accepts(&schema, &required, defs),
                "{} needs a valid required-only sample: {required}",
                op.name
            );
            probe(required.clone());
            for (field, property) in form["properties"].as_object().expect("form properties") {
                let rounds = schema_width(property).max(schema_width(&schema["$defs"]));
                let mut values = vec![Value::Null];
                if let Some(default) = property.get("default") {
                    values.push(default.clone());
                }
                for round in 0..rounds {
                    for full in [false, true] {
                        let value = schema_instance(property, defs, full, round, 0);
                        if !values.contains(&value) {
                            values.push(value);
                        }
                    }
                }
                for value in values {
                    let mut body = required.clone();
                    body[field] = value;
                    if accepts(&schema, &body, defs) {
                        probe(body);
                    }
                }
            }
        }
    }
    assert_eq!(checked, 49);
    mismatches.sort();
    mismatches.dedup();
    assert!(
        mismatches.is_empty(),
        "schema and decoder disagree:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn new_finding_attestation_requires_nonempty_commits() {
    let (schema, _) = mcp_schema_and_decoder(find("entry.attest").expect("attest row"));
    let defs = Map::new();
    let mut body = json!({"node": "task", "at": "head", "title": "Finding"});
    assert!(
        !accepts(&schema, &body, &defs),
        "new finding without commits"
    );
    body["commit"] = json!([]);
    assert!(
        !accepts(&schema, &body, &defs),
        "new finding with empty commits"
    );
    body["commit"] = json!(["fix"]);
    assert!(
        accepts(&schema, &body, &defs),
        "new finding with a fix commit"
    );
    let existing = json!({"node": "task", "at": "head", "entry": "F1"});
    assert!(
        accepts(&schema, &existing, &defs),
        "existing finding uses its recorded fix"
    );
}

#[test]
fn channel_members_schema_accepts_comma_separated_names_and_rejects_empty_lists() {
    for name in ["channel.create", "channel.join", "channel.leave"] {
        let (schema, _) = mcp_schema_and_decoder(find(name).expect("channel row"));
        let defs = Map::new();
        assert!(
            accepts(&schema, &json!({"name": "dev", "member": "a,b"}), &defs),
            "{name} accepts a comma string"
        );
        assert!(
            !accepts(&schema, &json!({"name": "dev", "member": []}), &defs),
            "{name} refuses an empty list"
        );
        assert!(
            accepts(&schema, &json!({"name": "dev"}), &defs),
            "{name} allows omitting member"
        );
    }
}
