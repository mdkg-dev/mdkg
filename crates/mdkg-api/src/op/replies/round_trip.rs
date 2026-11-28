//! The round-trip checks for the replies the CLI decodes and the requests
//! it builds, and the schema-driven instances they run on: one copy,
//! included by each crate whose operations the CLI runs (`mdkg-api`'s
//! `op/replies.rs`, `mdkg-run`'s `replies.rs`), so every table runs the
//! same checks.

use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

/// An instance of `schema`: every property (`full`) or only the required
/// ones, with alternatives and enum values picked by `round`.
pub(crate) fn instance(
    schema: &Value,
    defs: &Map<String, Value>,
    full: bool,
    round: usize,
    depth: usize,
) -> Value {
    let Some(schema) = schema.as_object() else {
        // `true`: anything.
        return json!("x");
    };
    // A recursive type ends where it may: past this depth, `null`.
    if depth > 48 {
        return Value::Null;
    }
    if let Some(r) = schema.get("$ref").and_then(Value::as_str) {
        let name = r.rsplit('/').next().unwrap_or_default();
        let target = defs
            .get(name)
            .unwrap_or_else(|| panic!("no definition {r}"));
        let mut out = instance(target, defs, full, round, depth + 1);
        // Properties beside the reference (an internally tagged enum's
        // variant that holds a struct: its tag) belong to it too.
        let mut rest = schema.clone();
        rest.remove("$ref");
        if rest.contains_key("properties")
            && let (Value::Object(out), Value::Object(rest)) = (
                &mut out,
                instance(&Value::Object(rest), defs, full, round, depth + 1),
            )
        {
            out.extend(rest);
        }
        return out;
    }
    if let Some(c) = schema.get("const") {
        return c.clone();
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array) {
        let values: Vec<&Value> = values.iter().filter(|v| !v.is_null() || !full).collect();
        if !values.is_empty() {
            return values[round % values.len()].clone();
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(alts) = schema.get(key).and_then(Value::as_array) {
            let alts: Vec<&Value> = alts
                .iter()
                .filter(|a| !full || a.get("type") != Some(&json!("null")))
                .collect();
            let alt = alts[round % alts.len()];
            let mut out = instance(alt, defs, full, round, depth + 1);
            // Properties beside the alternatives (an internally tagged or
            // flattened enum) belong to every one of them.
            let mut rest = schema.clone();
            rest.remove(key);
            if rest.contains_key("properties")
                && let (Value::Object(out), Value::Object(rest)) = (
                    &mut out,
                    instance(&Value::Object(rest), defs, full, round, depth + 1),
                )
            {
                out.extend(rest);
            }
            return out;
        }
    }
    if let Some(all) = schema.get("allOf").and_then(Value::as_array) {
        let mut out = Map::new();
        for part in all {
            if let Value::Object(o) = instance(part, defs, full, round, depth + 1) {
                out.extend(o);
            }
        }
        return Value::Object(out);
    }
    let types: Vec<&str> = match schema.get("type") {
        Some(Value::String(t)) => vec![t.as_str()],
        Some(Value::Array(ts)) => ts.iter().filter_map(Value::as_str).collect(),
        _ if schema.contains_key("properties") => vec!["object"],
        _ => return json!("x"),
    };
    let ty = if full {
        types
            .iter()
            .find(|t| **t != "null")
            .copied()
            .unwrap_or("null")
    } else if types.contains(&"null") {
        "null"
    } else {
        types[0]
    };
    match ty {
        "null" => Value::Null,
        "boolean" => json!(full),
        "integer" => {
            let min = schema.get("minimum").and_then(Value::as_i64).unwrap_or(0);
            json!(min.max(1))
        }
        "number" => json!(1.5),
        "string" => match schema.get("format").and_then(Value::as_str) {
            Some("date-time") => json!("2026-11-21T00:00:00Z"),
            _ => json!("x"),
        },
        "array" => {
            if let Some(prefix) = schema.get("prefixItems").and_then(Value::as_array) {
                return prefix
                    .iter()
                    .map(|s| instance(s, defs, full, round, depth + 1))
                    .collect();
            }
            // In a full instance, one item with every property and one with
            // only the required ones: a list item's own defaults count too.
            let least = schema.get("minItems").and_then(Value::as_u64).unwrap_or(0);
            let most = schema
                .get("maxItems")
                .and_then(Value::as_u64)
                .unwrap_or(u64::MAX);
            let n = if full { least.max(2).min(most) } else { least };
            let item = schema.get("items").cloned().unwrap_or(json!(true));
            let mut items: Vec<Value> = (0..n)
                .map(|k| instance(&item, defs, full && k % 2 == 0, round, depth + 1))
                .collect();
            // A set's two items may be the same value: it holds one.
            if schema.get("uniqueItems") == Some(&json!(true)) {
                let mut seen = Vec::new();
                items.retain(|v| {
                    !seen.contains(v) && {
                        seen.push(v.clone());
                        true
                    }
                });
            }
            Value::Array(items)
        }
        "object" => {
            let required: Vec<&str> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let mut out = Map::new();
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (name, prop) in props {
                    if full || required.contains(&name.as_str()) {
                        out.insert(name.clone(), instance(prop, defs, full, round, depth + 1));
                    }
                }
            }
            if full
                && out.is_empty()
                && let Some(extra) = schema.get("additionalProperties").filter(|e| e.is_object())
            {
                out.insert("k".into(), instance(extra, defs, true, round, depth + 1));
                out.insert("l".into(), instance(extra, defs, false, round, depth + 1));
            }
            Value::Object(out)
        }
        other => panic!("schema type {other}"),
    }
}

/// The most choices any one place in `schema` offers: its longest `enum`,
/// `oneOf` or `anyOf`. That many rounds take each of every place's.
pub(crate) fn widest(schema: &Value) -> usize {
    match schema {
        Value::Object(o) => o
            .iter()
            .map(|(k, v)| match (k.as_str(), v) {
                ("enum" | "oneOf" | "anyOf", Value::Array(a)) => a.len().max(widest(v)),
                _ => widest(v),
            })
            .max()
            .unwrap_or(1),
        Value::Array(a) => a.iter().map(widest).max().unwrap_or(1),
        _ => 1,
    }
}

/// `T`'s instances under the contract `settings` names, without
/// duplicates.
pub(crate) fn instances<T: JsonSchema>(settings: SchemaSettings) -> Vec<Value> {
    let schema = settings.into_generator().into_root_schema_for::<T>();
    let mut schema = serde_json::to_value(schema).expect("schema JSON");
    let defs = schema
        .as_object_mut()
        .and_then(|s| s.remove("$defs"))
        .and_then(|d| d.as_object().cloned())
        .unwrap_or_default();
    let rounds = widest(&schema).max(widest(&Value::Object(defs.clone())));
    let mut out: Vec<Value> = Vec::new();
    for round in 0..rounds {
        for full in [true, false] {
            let v = instance(&schema, &defs, full, round, 0);
            if !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out
}

/// `T`'s reply instances decode, and encode back to the same JSON.
pub(crate) fn reply<T: JsonSchema + Serialize + DeserializeOwned>(
    name: &str,
    wrong: &mut Vec<String>,
) {
    reply_as::<T, T>(name, wrong);
}

/// [`reply`] for a reply `T` whose JSON is `S`'s: one that flattens `S`
/// beside fields only its text printer reads.
pub(crate) fn reply_as<S: JsonSchema, T: Serialize + DeserializeOwned>(
    name: &str,
    wrong: &mut Vec<String>,
) {
    for v in instances::<S>(SchemaSettings::draft2020_12().for_serialize()) {
        match serde_json::from_value::<T>(v.clone()) {
            Ok(t) => {
                let back = serde_json::to_value(&t).expect("encode");
                if back != v {
                    wrong.push(format!("{name}: {v} came back as {back}"));
                }
            }
            Err(e) => wrong.push(format!("{name}: {v} doesn't decode: {e}")),
        }
    }
}

/// A request `T` the CLI builds encodes to a body that decodes to the
/// same request: decoded from each instance of its request schema, it
/// encodes to that instance (so no field it was given is lost), and that
/// body decodes and encodes the same again.
pub(crate) fn request<T: JsonSchema + Serialize + DeserializeOwned>(
    name: &str,
    wrong: &mut Vec<String>,
) {
    let mut decoded = 0;
    for v in instances::<T>(SchemaSettings::draft2020_12().for_deserialize()) {
        // An instance the request itself refuses (a pair of options it
        // takes only one of, say) isn't one the CLI builds.
        let Ok(req) = serde_json::from_value::<T>(v.clone()) else {
            continue;
        };
        decoded += 1;
        let body = serde_json::to_value(&req).expect("encode");
        if !covers(&body, &v) {
            wrong.push(format!("{name}: {v} encodes as {body}"));
        }
        match serde_json::from_value::<T>(body.clone()) {
            Ok(again) => {
                let back = serde_json::to_value(&again).expect("encode");
                if back != body {
                    wrong.push(format!("{name}: {body} came back as {back}"));
                }
            }
            Err(e) => wrong.push(format!("{name}: its own body {body} doesn't decode: {e}")),
        }
    }
    if decoded == 0 {
        wrong.push(format!("{name}: no instance of its schema decodes"));
    }
}

/// Whether `body` gives every value `given` does: a request's encoding
/// may spell out the defaults of what it wasn't given, but never drops or
/// changes what it was.
pub(crate) fn covers(body: &Value, given: &Value) -> bool {
    match (body, given) {
        (Value::Object(body), Value::Object(given)) => given
            .iter()
            .all(|(k, v)| body.get(k).is_some_and(|b| covers(b, v))),
        _ => body == given,
    }
}

/// `body` decodes as `T`, and `T` encodes to a body that decodes and
/// encodes the same again.
pub(crate) fn body_round_trips<T: Serialize + DeserializeOwned>(
    name: &str,
    given: Value,
    wrong: &mut Vec<String>,
) {
    let req: T = serde_json::from_value(given.clone()).expect("the instance decodes");
    let body = serde_json::to_value(&req).expect("encode");
    if !covers(&body, &given) {
        wrong.push(format!("{name}: {given} encodes as {body}"));
    }
    match serde_json::from_value::<T>(body.clone()) {
        Ok(again) if serde_json::to_value(&again).expect("encode") == body => {}
        Ok(_) => wrong.push(format!("{name}: {body} changed on its way back")),
        Err(e) => wrong.push(format!("{name}: its own body {body} doesn't decode: {e}")),
    }
}

#[allow(unused_macros)]
macro_rules! each {
    ($check:ident, $wrong:ident: $($ty:ty),+ $(,)?) => {
        $($check::<$ty>(stringify!($ty), &mut $wrong);)+
    };
}
