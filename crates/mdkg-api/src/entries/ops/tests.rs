use super::*;

/// `entry fix --path` reaches the op as `paths`, each Git name literal: a
/// comma, a glob or a tab is part of it, never a separator.
#[test]
fn a_fix_s_paths_reach_the_op_literally() {
    let paths = ["a,b.rs", "src/*.rs", "t\tab.rs"];
    let a: OpRequest = serde_json::from_value(json!({
        "node": "n", "entry": "F1", "sha": "c1", "path": paths,
    }))
    .expect("request");
    let obj = object_of("fix", &a);
    assert_eq!(obj["paths"], json!(paths));
    assert!(Op::from_object(&obj).is_ok());
}

#[test]
fn an_op_request_builds_only_the_fields_it_was_given() {
    let a: OpRequest = serde_json::from_value(json!({
        "node": "n", "entry": "V1", "range": "a1..b2", "verdict": "clean",
    }))
    .expect("request");
    let obj = object_of("review.complete", &a);
    assert_eq!(
        Value::Object(obj.clone()),
        json!({"op": "review.complete", "round": "V1", "range": "a1..b2", "verdict": "clean"})
    );
    assert!(Op::from_object(&obj).is_ok());
    // The CLI's names for the renamed lists, and a flag as text.
    let a: OpRequest = serde_json::from_value(json!({
        "node": "n", "ref": ["a"], "commit": "c1", "blocking": "true", "reason": "why",
    }))
    .expect("request");
    let obj = object_of("add", &a);
    assert_eq!(obj["refs"], json!(["a"]));
    assert_eq!(obj["commits"], json!(["c1"]));
    assert_eq!(obj["blocking"], json!(true));
    assert_eq!(obj["text"], json!("why"));
    assert!(serde_json::from_value::<OpRequest>(json!({"node": "n", "bogus": 1})).is_err());
}

#[test]
fn a_list_request_takes_its_flags_as_text_or_values() {
    let a: ListRequest =
        serde_json::from_value(json!({"node": "t", "blocking": "false"})).expect("one");
    assert_eq!(a.node, ["t"]);
    assert_eq!(a.blocking, Some(false));
    let a: ListRequest =
        serde_json::from_value(json!({"node": ["a", "b"], "all": "true"})).expect("several");
    assert_eq!(a.node, ["a", "b"]);
    assert!(a.all);
    let a: ListRequest = serde_json::from_value(json!({})).expect("none");
    assert_eq!(a.blocking, None);
    assert!(serde_json::from_value::<ListRequest>(json!({"blocking": "maybe"})).is_err());
}

/// A refused request value is named by its kind, never echoed, since a
/// refusal reaches the caller's output and logs and a value may be a
/// credential.
#[test]
fn a_refused_request_value_is_never_echoed() {
    let secret = concat!("sk-", "live-", "0123456789abcdef");
    let refusals = [
        json!({"node": [{"token": secret}]}),
        json!({"node": {"token": secret}}),
        json!({"blocking": secret}),
        json!({"blocking": {"token": secret}}),
        json!({"all": secret}),
        json!({"all": [secret]}),
    ];
    for body in refusals {
        let e = serde_json::from_value::<ListRequest>(body.clone())
            .expect_err("refused")
            .to_string();
        assert!(!e.contains(secret), "{body}: {e}");
    }
    let e = serde_json::from_value::<OpRequest>(
        json!({"node": "n", "ref": [7, secret, {"k": secret}]}),
    )
    .expect_err("refused")
    .to_string();
    assert!(!e.contains(secret), "{e}");
    assert!(e.contains("a number in the list isn't a string"), "{e}");
}

#[test]
fn every_op_command_names_an_op_the_ledger_parses() {
    for (name, op) in OP_COMMANDS {
        assert!(
            entries::op::op_fields(op).is_some(),
            "{name}: {op} isn't a ledger op"
        );
    }
    assert_eq!(OP_COMMANDS.len(), 22);
}
