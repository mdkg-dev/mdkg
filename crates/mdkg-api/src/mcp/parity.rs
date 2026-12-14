//! The wire parity check: every tool of a table is listed
//! as its contract says, and frames its results as its contract says. The
//! library's tests run it over its own table; the binary's run it over the
//! merged one, so the launcher's tools are held to it too.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use mdkg_ops::registry::OpSpec;
use serde_json::{Value, json};

use super::tools::{Tool, tool_result, tools};
use super::{Config, Host, PROGRESS_EVERY, Session, Sink};

/// A host that answers nothing: listing a session's tools runs none.
struct Unused;

impl Host for Unused {
    fn answer(&self, op: &'static OpSpec, _: Value, _: Option<Arc<AtomicBool>>) -> Value {
        json!({ "schema": op.output_schema, "ok": false, "data": null, "diagnostics": [] })
    }
}

/// A sink that keeps every message.
#[derive(Default)]
struct Kept(Mutex<Vec<Value>>);

impl Sink for Kept {
    fn send(&self, message: &Value) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(message.clone());
        true
    }
}

/// The `tools/list` a session over `ops` answers, as a client reads it.
fn listed(ops: &'static [OpSpec]) -> Vec<Value> {
    let config = Config {
        ops,
        actor: Some("lane-a".into()),
        no_actor: None,
        actor_note: None,
        no_mailbox: None,
        progress_every: PROGRESS_EVERY,
        timeout_cap: None,
    };
    let sink = Arc::new(Kept::default());
    let mut session = Session::new(config, Arc::new(Unused), Arc::clone(&sink) as Arc<dyn Sink>);
    session.handle(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
    session.close();
    let replies = sink.0.lock().unwrap_or_else(PoisonError::into_inner);
    replies
        .first()
        .and_then(|reply| reply["result"]["tools"].as_array())
        .cloned()
        .unwrap_or_default()
}

/// What's wrong with how `ops`' tools are listed and framed, each problem
/// naming its tool; empty when every one follows its contract: its five
/// hints with their values, its input schema's shape and required set, a
/// generated tool's output schema, and the notice ahead of a result that
/// can carry others' text.
#[doc(hidden)]
pub fn wire_parity(ops: &'static [OpSpec]) -> Vec<String> {
    let declared = tools(ops);
    let listed = listed(ops);
    let mut problems = Vec::new();
    let rows: usize = ops.iter().map(|op| op.mcp.len()).sum();
    if declared.len() != rows || listed.len() != rows {
        problems.push(format!(
            "{rows} tools declared, {} built and {} listed",
            declared.len(),
            listed.len()
        ));
    }
    for (tool, entry) in declared.iter().zip(&listed) {
        let mut wrong = |what: String| problems.push(format!("{}: {what}", tool.name));
        if entry["name"] != tool.name {
            wrong(format!("listed as {}", entry["name"]));
            continue;
        }
        listing(tool, entry, &mut wrong);
        framing(tool, &mut wrong);
    }
    problems
}

/// A tool's `tools/list` entry against its contract.
fn listing(tool: &Tool, entry: &Value, wrong: &mut dyn FnMut(String)) {
    let expect = |wrong: &mut dyn FnMut(String), what: &str, got: &Value, want: Value| {
        if *got != want {
            wrong(format!("{what} is {got}, not {want}"));
        }
    };
    expect(wrong, "title", &entry["title"], json!(tool.title));
    // The hints: all five, each the contract's.
    let hints = &entry["annotations"];
    let mut keys: Vec<&str> = hints
        .as_object()
        .map(|h| h.keys().map(String::as_str).collect())
        .unwrap_or_default();
    keys.sort_unstable();
    expect(
        wrong,
        "the hints",
        &json!(keys),
        json!([
            "destructiveHint",
            "idempotentHint",
            "openWorldHint",
            "readOnlyHint",
            "title"
        ]),
    );
    expect(wrong, "the title hint", &hints["title"], json!(tool.title));
    expect(
        wrong,
        "readOnlyHint",
        &hints["readOnlyHint"],
        json!(tool.read_only),
    );
    expect(
        wrong,
        "destructiveHint",
        &hints["destructiveHint"],
        json!(tool.destructive),
    );
    // The row's own semantics; `entry_update` alone shares its row with
    // one-op tools and takes any op, an add among them.
    expect(
        wrong,
        "idempotentHint",
        &hints["idempotentHint"],
        json!(tool.op.idempotent && tool.name != "entry_update"),
    );
    expect(
        wrong,
        "openWorldHint",
        &hints["openWorldHint"],
        json!(false),
    );
    if tool.read_only && tool.destructive {
        wrong("read-only and destructive".into());
    }
    // A read's tools are read-only. (A write row's tool may read only: a
    // mail read's shown mark is the caller's own.)
    if tool.op.kind == mdkg_ops::Kind::Read && !tool.read_only {
        wrong("a read's tool that isn't read-only".into());
    }
    // The input schema: an object that names every argument it requires
    // and refuses any other.
    let input = &entry["inputSchema"];
    expect(wrong, "the input type", &input["type"], json!("object"));
    expect(
        wrong,
        "additionalProperties",
        &input["additionalProperties"],
        json!(false),
    );
    let properties = input["properties"].as_object().cloned().unwrap_or_default();
    // A generated schema with nothing required may omit the list.
    let mut required: Vec<&str> = input["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    required.sort_unstable();
    for key in &required {
        if !properties.contains_key(*key) {
            wrong(format!("requires {key}, which it doesn't take"));
        }
    }
    if tool.op.mcp_schemas.is_none() {
        // A hand-written schema takes exactly the contract's arguments and
        // requires exactly what it requires.
        let mut listed_keys: Vec<&str> = properties.keys().map(String::as_str).collect();
        let mut declared_keys: Vec<&str> = tool.args.iter().map(|a| a.key()).collect();
        listed_keys.sort_unstable();
        declared_keys.sort_unstable();
        if listed_keys != declared_keys {
            wrong(format!("takes {listed_keys:?}, not {declared_keys:?}"));
        }
        let mut contract: Vec<&str> = tool.required.to_vec();
        contract.sort_unstable();
        if required != contract {
            wrong(format!("requires {required:?}, not {contract:?}"));
        }
        if entry.get("outputSchema").is_some() {
            wrong("a hand-written tool with an output schema".into());
        }
    } else {
        // A generated tool's reply declares its notice.
        let notice = &entry["outputSchema"]["properties"]["contentNotice"];
        if notice.is_null() != tool.notice.is_none() {
            wrong(format!("its output schema's notice is {notice}"));
        }
        if !tool.mail
            && let Some(declared) = tool.notice
            && *notice != json!({ "const": declared })
        {
            wrong(format!("its output schema's notice is {notice}"));
        }
    }
    // Every notice says first what to do.
    if tool
        .notice
        .is_some_and(|notice| !notice.starts_with("UNTRUSTED DATA: "))
    {
        wrong("a notice that doesn't start UNTRUSTED DATA".into());
    }
}

/// A tool's result framing against its contract: a result carrying other
/// people's text (mail from another agent, or anything a framed tool
/// returns) is labelled first; a generated tool's structured reply carries
/// the label too, and any other labelled reply is text only.
fn framing(tool: &Tool, wrong: &mut dyn FnMut(String)) {
    let envelope = json!({
        "schema": tool.op.output_schema,
        "ok": true,
        "data": { "messages": [{ "sender": "agent-q", "parts": [] }] },
        "diagnostics": [],
    });
    let result = tool_result(tool, envelope.clone());
    let content = result["content"].as_array().cloned().unwrap_or_default();
    let generated = tool.op.mcp_schemas.is_some();
    let label = content.first().and_then(|c| c["text"].as_str());
    if content.last().and_then(|c| c["text"].as_str()) != Some(envelope.to_string().as_str()) {
        wrong(format!(
            "its result doesn't end with the envelope: {result}"
        ));
    }
    if !(tool.mail || tool.notice.is_some()) {
        if content.len() != 1 || result["structuredContent"] != envelope {
            wrong(format!(
                "an unframed result isn't the bare envelope: {result}"
            ));
        }
        return;
    }
    let Some(label) = label.filter(|_| content.len() == 2) else {
        wrong(format!("a framed result isn't labelled: {result}"));
        return;
    };
    if !label.starts_with("UNTRUSTED DATA: ") {
        wrong(format!("its label doesn't start UNTRUSTED DATA: {label}"));
    }
    if tool.mail && !label.contains("\"agent-q\"") {
        wrong(format!("its mail label doesn't name the writer: {label}"));
    }
    if !tool.mail && Some(label) != tool.notice {
        wrong(format!("its label isn't its notice: {label}"));
    }
    if generated {
        let structured = &result["structuredContent"];
        let first = structured.as_object().and_then(|o| o.keys().next());
        if structured["contentNotice"] != label
            || first.map(String::as_str) != Some("contentNotice")
        {
            wrong(format!(
                "its structured reply doesn't lead with the label: {result}"
            ));
        }
    } else if result.get("structuredContent").is_some() {
        wrong(format!(
            "a labelled hand-written result has structuredContent: {result}"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A listing that drifts from its contract is caught: a hand-written
    /// schema that drops a required argument, and an `idempotentHint` that
    /// isn't the row's.
    #[test]
    fn a_listing_that_drifts_from_its_contract_is_reported() {
        let ops = crate::registry::OPS;
        let declared = tools(ops);
        let listed = listed(ops);
        let (tool, entry) = declared
            .iter()
            .zip(&listed)
            .find(|(t, _)| t.op.mcp_schemas.is_none() && !t.required.is_empty())
            .expect("a hand-written tool that requires an argument");
        let check = |entry: &Value| {
            let mut problems = Vec::new();
            listing(tool, entry, &mut |what| problems.push(what));
            problems
        };
        assert_eq!(check(entry), Vec::<String>::new());
        let mut dropped = entry.clone();
        dropped["inputSchema"]["required"] = json!([]);
        let problems = check(&dropped);
        assert!(
            problems.iter().any(|p| p.starts_with("requires [], not ")),
            "{}: {problems:?}",
            tool.name
        );
        let mut flipped = entry.clone();
        let hint = &mut flipped["annotations"]["idempotentHint"];
        *hint = json!(!hint.as_bool().expect("a boolean hint"));
        let problems = check(&flipped);
        assert!(
            problems.iter().any(|p| p.starts_with("idempotentHint is ")),
            "{}: {problems:?}",
            tool.name
        );
    }
}
