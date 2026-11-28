//! The shape of a turn policy: `agents.defaults` and
//! `agents.<name>.policy` in `.mdkg/config.json` (docs/agents.md). Its
//! fields, each field's kinds (the ones this release runs, and the ones
//! planned for later), each kind's settings and their value types.
//!
//! This module is the policy's one shape authority. The kernel's `config
//! set` refuses a policy of the wrong shape with [`check`]. What a value
//! means, and whether a launcher runs it, is the launcher's
//! (`mdkg_run::policy`): it checks the shape with [`check_fields`], reads
//! the checked values with [`kind`] and [`number`], and refuses only what
//! it alone can judge (an `env.allow` name it never passes, a later kind)
//! when `agents up` reads the policy.

use serde_json::{Map, Value};

use crate::error::RunError;

/// The code a bad policy is refused with.
pub const CODE_POLICY: &str = "usage.invalid_arguments";

/// The policy's fields.
const FIELDS: &[&str] = &[
    "auth",
    "env",
    "trigger",
    "shape",
    "session",
    "loop_guard",
    "concurrency",
    "timeout",
    "retry",
    "budget",
];

/// The later kinds the design names for each field.
fn planned(field: &str) -> &'static [&'static str] {
    match field {
        "trigger" => &["schedule", "claim", "file-change"],
        "shape" => &["until-done", "per-message"],
        "session" => &["fresh-each-turn", "resume-until"],
        "loop_guard" => &["per-thread-budget"],
        "concurrency" => &["per-role", "per-harness"],
        "timeout" => &["per-role"],
        "retry" => &["escalate"],
        "budget" => &["tokens", "cost"],
        _ => &[],
    }
}

pub fn bad(field: &str, what: impl std::fmt::Display) -> RunError {
    RunError::usage(CODE_POLICY, format!("policy {field}: {what}"))
        .with_hint("see the turn policy in docs/agents.md for the policy object's fields")
}

/// A field's kind, and its settings when written as an object.
type Kind<'a> = (&'a str, Option<&'a Map<String, Value>>);

/// A field's kind and settings: `"mail"` or `{"kind": "mail", …}`.
fn kind_of<'a>(field: &str, v: &'a Value) -> Result<Kind<'a>, RunError> {
    match v {
        Value::String(s) => Ok((s.as_str(), None)),
        Value::Object(o) => match o.get("kind") {
            Some(Value::String(k)) => Ok((k.as_str(), Some(o))),
            _ => Err(bad(field, "an object needs a string `kind`")),
        },
        _ => Err(bad(field, "must be a string or an object with a `kind`")),
    }
}

/// Settings a 0.7.0 kind doesn't take are refused, so a typo isn't
/// silently ignored.
fn only(field: &str, o: Option<&Map<String, Value>>, keys: &[&str]) -> Result<(), RunError> {
    if let Some(k) = o.and_then(|o| {
        o.keys()
            .find(|k| *k != "kind" && !keys.contains(&k.as_str()))
    }) {
        return Err(bad(field, format!("no setting {k:?}")));
    }
    Ok(())
}

fn count(field: &str, v: &Value) -> Result<usize, RunError> {
    v.as_u64()
        .filter(|n| *n > 0)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| bad(field, "must be a whole number above 0"))
}

/// Whether a configured `env.allow` entry is well formed: a variable name
/// (`[A-Za-z_][A-Za-z0-9_]*`), or such a name followed by one `*`. Never a
/// `NAME=value`: config holds names only.
fn valid_entry(entry: &str) -> bool {
    let name = entry.strip_suffix('*').unwrap_or(entry);
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A [`check_fields`]-checked field's kind and settings: `"mail"`, or
/// `{"kind": "mail", …}` with its settings; `("", None)` for a value with
/// no kind (a bool or a number, where the field takes one).
pub fn kind(v: &Value) -> Kind<'_> {
    match v {
        Value::String(s) => (s.as_str(), None),
        Value::Object(o) => (o.get("kind").and_then(Value::as_str).unwrap_or(""), Some(o)),
        _ => ("", None),
    }
}

/// A [`check_fields`]-checked whole number (above 0).
pub fn number(v: &Value) -> usize {
    v.as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or_default()
}

/// An agent's policy sections in a parsed `.mdkg/config.json`, by shape:
/// `agents.defaults`, then `agents.<name>.policy`, each an object (or
/// absent) whose fields have the shape [`check_fields`] judges.
pub fn check(config: &Value, name: &str) -> Result<(), RunError> {
    let agents = config.get("agents");
    if let Some(d) = section(agents.and_then(|a| a.get("defaults")), "agents.defaults")? {
        check_fields(d)?;
    }
    if let Some(a) = section(agents.and_then(|a| a.get(name)), &format!("agents.{name}"))?
        && let Some(own) = section(a.get("policy"), &format!("agents.{name}.policy"))?
    {
        check_fields(own)?;
    }
    Ok(())
}

/// A config section: absent or `null`, or an object.
pub fn section<'a>(
    v: Option<&'a Value>,
    what: &str,
) -> Result<Option<&'a Map<String, Value>>, RunError> {
    match v {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(o)) => Ok(Some(o)),
        Some(_) => Err(bad(what, "must be an object")),
    }
}

/// A kind this release doesn't run must be one planned for later.
fn known_later(field: &str, kind: &str) -> Result<(), RunError> {
    if planned(field).contains(&kind) {
        Ok(())
    } else {
        Err(bad(field, format!("unknown kind {kind:?}")))
    }
}

/// A field written as a kind: one of `runs` with only its settings, or a
/// later kind.
fn kinds<'a>(field: &str, v: &'a Value, runs: &[(&str, &[&str])]) -> Result<Kind<'a>, RunError> {
    let (kind, s) = kind_of(field, v)?;
    match runs.iter().find(|(k, _)| *k == kind) {
        Some((_, keys)) => only(field, s, keys)?,
        None => known_later(field, kind)?,
    }
    Ok((kind, s))
}

/// A setting that, when present, is a whole number above 0.
fn count_at(what: &str, s: Option<&Map<String, Value>>, key: &str) -> Result<(), RunError> {
    match s.and_then(|s| s.get(key)) {
        Some(v) => count(what, v).map(drop),
        None => Ok(()),
    }
}

/// The policy fields `o` sets, by shape: each a known field, and each value
/// `null` (the default) or one its field takes, with only its kind's
/// settings, each of the type it takes.
pub fn check_fields(o: &Map<String, Value>) -> Result<(), RunError> {
    if let Some(k) = o.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        return Err(bad(k, "no such field"));
    }
    for (field, v) in o {
        let field = field.as_str();
        if v.is_null() {
            continue;
        }
        match field {
            "trigger" => {
                kinds(field, v, &[("mail", &[]), ("manual", &[])])?;
            }
            "shape" => match kinds(field, v, &[("batch", &["max"]), ("digest", &["budget"])])? {
                ("batch", s) => count_at("shape.max", s, "max")?,
                ("digest", s) => count_at("shape.budget", s, "budget")?,
                _ => {}
            },
            "session" => {
                kinds(field, v, &[("fresh-per-task", &[]), ("resume", &[])])?;
            }
            "loop_guard" => match v {
                Value::Bool(_) => {}
                Value::String(s) if s == "off" || s == "on" => {}
                Value::Object(o) if !o.contains_key("kind") || o["kind"] == "on" => {
                    only(field, Some(o), &["turns", "window_secs"])?;
                    count_at("loop_guard.turns", Some(o), "turns")?;
                    count_at("loop_guard.window_secs", Some(o), "window_secs")?;
                }
                _ => {
                    let (kind, _) = kind_of(field, v)?;
                    known_later(field, kind)?;
                }
            },
            "concurrency" | "timeout" => match v {
                Value::Number(_) => count(field, v).map(drop)?,
                _ => {
                    let (kind, _) = kind_of(field, v)?;
                    known_later(field, kind)?;
                }
            },
            "auth" => check_auth(v)?,
            "env" => check_env(v)?,
            "retry" => {
                let backoff = ("backoff", &["delays_secs", "every_secs"][..]);
                if let ("backoff", s) = kinds(field, v, &[("none", &[]), backoff])? {
                    check_backoff(s)?;
                }
            }
            _ => {
                let (kind, _) = kind_of(field, v)?;
                if kind != "none" {
                    known_later(field, kind)?;
                }
            }
        }
    }
    Ok(())
}

/// `retry: backoff`'s settings: `delays_secs`, a list of seconds, and
/// `every_secs`.
fn check_backoff(o: Option<&Map<String, Value>>) -> Result<(), RunError> {
    let Some(o) = o else {
        return Ok(());
    };
    match o.get("delays_secs") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for v in items {
                count("retry.delays_secs", v)?;
            }
        }
        Some(_) => return Err(bad("retry.delays_secs", "must be a list of seconds")),
    }
    match o.get("every_secs") {
        None | Some(Value::Null) => Ok(()),
        Some(v) => count("retry.every_secs", v).map(drop),
    }
}

fn check_auth(v: &Value) -> Result<(), RunError> {
    let field = "auth";
    let Value::Object(o) = v else {
        return Err(bad(
            field,
            "must be an object: {\"prefer\": \"subscription\", \"api_key_fallback\": false}",
        ));
    };
    if let Some(k) = o
        .keys()
        .find(|k| *k != "prefer" && *k != "api_key_fallback")
    {
        return Err(bad(field, format!("no setting {k:?}")));
    }
    match o.get("prefer") {
        None | Some(Value::Null) => {}
        Some(Value::String(p)) if p == "subscription" => {}
        Some(p) => {
            return Err(bad(
                field,
                format!("prefer {p} isn't one 0.7.0 runs; it takes \"subscription\""),
            ));
        }
    }
    match o.get("api_key_fallback") {
        None | Some(Value::Null | Value::Bool(_)) => Ok(()),
        Some(_) => Err(bad(field, "api_key_fallback must be true or false")),
    }
}

/// `env`: an object with `allow`, a list of variable names or name
/// prefixes, and `inherit`, true or false.
fn check_env(v: &Value) -> Result<(), RunError> {
    const SHAPE: &str =
        "must be an object: {\"allow\": [\"NAME\", \"PREFIX_*\"], \"inherit\": false}";
    let Value::Object(o) = v else {
        return Err(bad("env", SHAPE));
    };
    if let Some(k) = o.keys().find(|k| *k != "allow" && *k != "inherit") {
        return Err(bad("env", format!("no setting {k:?}")));
    }
    match o.get("allow") {
        None | Some(Value::Null) => {}
        Some(Value::Array(names)) => {
            // A malformed entry isn't quoted back: it may be a
            // `NAME=value` with a secret in it.
            if !names.iter().all(|n| n.as_str().is_some_and(valid_entry)) {
                return Err(bad(
                    "env.allow",
                    "each entry must be a variable name, or a name prefix ending in `*`; names only, never values",
                ));
            }
        }
        Some(_) => return Err(bad("env.allow", "must be a list of variable names")),
    }
    match o.get("inherit") {
        None | Some(Value::Null | Value::Bool(_)) => Ok(()),
        Some(_) => Err(bad("env.inherit", "must be true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn env_allow_entries_are_names_or_name_prefixes() {
        for e in ["GITHUB_TOKEN", "_X", "MY_TOOL_*", "A1"] {
            assert!(valid_entry(e), "{e}");
        }
        for e in ["", "*", "1A", "A=B", "A B", "A**", "A*B", "-X"] {
            assert!(!valid_entry(e), "{e}");
        }
    }

    /// The shape judges types, names and kinds, never what a name means
    /// to a launcher: a provider key in `env.allow` is a well-formed name.
    #[test]
    fn the_shape_refuses_bad_types_names_and_kinds_but_not_a_launcher_only_name() {
        let shaped = |policy: Value| check(&json!({"agents": {"a": {"policy": policy}}}), "a");
        for ok in [
            json!({}),
            json!({"env": {"allow": ["ANTHROPIC_API_KEY", mdkg_git::TRUSTED_WORKTREE_ENV, "TOOL_*"]}}),
            json!({"trigger": "schedule", "shape": {"kind": "digest", "budget": 9}}),
            json!({"loop_guard": {"turns": 3}, "timeout": 60, "concurrency": "per-role"}),
            json!({"retry": {"kind": "backoff", "delays_secs": [1], "every_secs": 5}}),
            json!({"budget": "none", "auth": {"api_key_fallback": true}, "session": null}),
        ] {
            assert!(shaped(ok.clone()).is_ok(), "{ok}");
        }
        for bad in [
            json!({"bogus": 1}),
            json!({"trigger": "sometimes"}),
            json!({"trigger": {"kind": "mail", "extra": 1}}),
            json!({"shape": {"kind": "batch", "max": 0}}),
            json!({"loop_guard": 3}),
            json!({"timeout": -1}),
            json!({"retry": {"kind": "none", "every_secs": 5}}),
            json!({"retry": {"kind": "backoff", "delays_secs": 5}}),
            json!({"auth": {"prefer": "key"}}),
            json!({"env": {"inherit": "yes"}}),
            json!({"env": {"allow": ["A=B"]}}),
            json!({"budget": "weekly"}),
            json!([]),
        ] {
            assert!(shaped(bad.clone()).is_err(), "{bad}");
        }
        assert!(check(&json!({"agents": {"defaults": []}}), "a").is_err());
        assert!(check(&json!({"agents": {"a": 1}}), "a").is_err());
    }
}
