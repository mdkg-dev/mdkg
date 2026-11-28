//! An operation's JSON arguments as its declared [`Arg`]s take them: the
//! keys it takes and needs, and the value shapes, for every interface that
//! takes a JSON object (an MCP tool call, an HTTP request's body or
//! query). One implementation, so a check fixed here holds on each.

use mdkg_ops::registry::Arg;
use serde_json::{Map, Value};

/// A JSON number that is a whole number, such as 3 or 3.0 (some clients
/// send every number as a double), exactly: integers are read as integers,
/// and only a real double goes through f64.
pub fn whole(value: &Value) -> Option<i128> {
    value
        .as_i64()
        .map(i128::from)
        .or_else(|| value.as_u64().map(i128::from))
        .or_else(|| {
            // `fract()` of a non-finite number is NaN, so this refuses it.
            value
                .as_f64()
                .filter(|n| n.fract() == 0.0)
                .map(|n| n as i128)
        })
}

/// A string, or an array of strings, as a list.
pub fn strings(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(items) => items.iter().map(|i| i.as_str().map(String::from)).collect(),
        _ => None,
    }
}

/// Refuses a key `args` doesn't take, and a missing `required` one. `name`
/// is the tool's or the operation's, for the message, which names the
/// argument, never its value.
pub fn check_keys(
    name: &str,
    args: &[Arg],
    required: &[&str],
    given: &Map<String, Value>,
) -> Result<(), String> {
    // An unknown key isn't echoed: a model can put anything there.
    if given
        .keys()
        .any(|k| !args.iter().any(|a| a.key() == k.as_str()))
    {
        let known: Vec<&str> = args.iter().map(|a| a.key()).collect();
        return Err(format!(
            "{name} got an argument it doesn't take; it takes {}",
            known.join(", ")
        ));
    }
    for key in required {
        if !given.contains_key(*key) {
            return Err(format!("{name} needs `{key}`"));
        }
    }
    Ok(())
}

/// A JSON number as an [`Arg::Integer`] takes it: a whole number in
/// i64's range. A double of 2^63 or more is out of range even when it
/// rounded onto i64::MIN (serde_json reads an integer below i64::MIN as a
/// double).
pub fn integer(value: &Value) -> Option<i64> {
    whole(value)
        .filter(|n| !value.is_f64() || n.unsigned_abs() < 1 << 63)
        .and_then(|n| i64::try_from(n).ok())
}

/// Checks each given value against its declared [`Arg`], in `args`
/// order: its type, an integer's range and a count's least. The first
/// refusal's message names the argument, never its value, which may
/// contain secrets. Keys are [`check_keys`]'.
pub fn check_values(args: &[Arg], given: &Map<String, Value>) -> Result<(), String> {
    for arg in args {
        let Some(value) = given.get(arg.key()) else {
            continue;
        };
        let wrong = || format!("`{}` has the wrong type", arg.key());
        let typed = match *arg {
            Arg::Positional(_) | Arg::Text(..) => value.is_string(),
            Arg::Positionals(_) | Arg::Repeated(..) | Arg::List(..) => strings(value).is_some(),
            Arg::Data(..) => true,
            Arg::Integer(..) => integer(value).is_some(),
            Arg::Count(key, _, min) => {
                let n = whole(value).ok_or_else(wrong)?;
                if n < i128::from(min) {
                    return Err(format!("`{key}` must be at least {min}"));
                }
                true
            }
            Arg::Flag(..) => value.is_boolean(),
        };
        if !typed {
            return Err(wrong());
        }
    }
    Ok(())
}
