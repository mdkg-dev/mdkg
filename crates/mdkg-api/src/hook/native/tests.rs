//! The export's own contract (KHOOKMAP R3, R4): the typed results callers
//! tell apart, the byte limit, and diagnostics that never carry content.

use std::cell::Cell;
use std::path::Path;

use mdkg_session::Harness;
use serde_json::{Value, json};

use super::*;

const MARKER: &str = "PRIVATE_PAYLOAD_MARKER";

fn payload(harness: Harness, tool: &str) -> Value {
    match harness {
        Harness::Claude => json!({"session_id": "s", "cwd": "/w", "hook_event_name": "PreToolUse",
            "tool_name": tool, "tool_input": {"file_path": "/w/a", "command": "git status"}}),
        Harness::Codex => json!({"session_id": "s", "cwd": "/w", "hook_event_name": "PreToolUse",
            "turn_id": "t", "tool_name": tool, "tool_input": {"command": "git status"}}),
        Harness::OpenCode => json!({"sessionID": "s", "cwd": "/w", "tool": tool,
            "args": {"path": "a", "command": "git status"}}),
    }
}

#[test]
fn an_edit_with_a_tool_no_parse_knows_is_typed_not_just_empty() {
    for (harness, unknown, known) in [
        (Harness::Claude, "Read", ["Edit", "Bash"]),
        (
            Harness::Codex,
            "mcp__docs__search",
            ["Bash", "exec_command"],
        ),
        (Harness::OpenCode, "webfetch", ["write", "bash"]),
    ] {
        let got = parse_value(harness, Event::Edit, &payload(harness, unknown)).expect("parse");
        assert!(got.tool_unknown, "{harness:?} {unknown}");
        assert!(
            got.paths.is_empty(),
            "{harness:?}: today's caller still allows"
        );
        for tool in known {
            let got = parse_value(harness, Event::Edit, &payload(harness, tool)).expect("parse");
            assert!(!got.tool_unknown, "{harness:?} {tool}");
        }
    }
    // An edit naming no tool is unknown as today's callers read it (the
    // strict parse refuses it); a start or stop never is.
    let none = json!({"session_id": "s", "cwd": "/w", "hook_event_name": "PreToolUse"});
    assert!(parse_value(Harness::Claude, Event::Edit, &none).is_err());
    assert!(
        parse_value_as_before(Harness::Claude, Event::Edit, &none)
            .expect("parse")
            .tool_unknown
    );
    assert!(
        parse_value(Harness::OpenCode, Event::Edit, &json!({"cwd": "/w"}))
            .expect("parse")
            .tool_unknown
    );
    for harness in [Harness::Claude, Harness::OpenCode] {
        let start = parse_value(harness, Event::Start, &payload(harness, "Read")).expect("parse");
        assert!(!start.tool_unknown, "{harness:?}");
    }
    let codex_patch = json!({"session_id": "s", "cwd": "/w", "hook_event_name": "PreToolUse",
        "tool_name": "apply_patch", "tool_input": {"command": "*** Begin Patch\n*** Delete File: a\n*** End Patch"}});
    assert!(
        !parse_value(Harness::Codex, Event::Edit, &codex_patch)
            .expect("parse")
            .tool_unknown
    );
}

#[test]
fn a_pair_a_harness_has_no_response_for_is_unsupported_and_silence_is_empty() {
    let outcomes = [
        Outcome::Context("c".into()),
        Outcome::Block("b".into()),
        Outcome::Deny("d".into()),
        Outcome::Wake("w".into()),
    ];
    let events = [Event::Start, Event::Stop, Event::Wait, Event::Edit];
    for harness in Harness::ALL {
        for event in events {
            assert_eq!(
                render(harness, event, &Outcome::Silent),
                if harness == Harness::OpenCode {
                    Ok(Rendered {
                        stdout: "{}\n".into(),
                        ..Rendered::default()
                    })
                } else {
                    Ok(Rendered::default())
                },
                "{harness:?} {event:?}"
            );
            for outcome in &outcomes {
                let supported = matches!(
                    (harness, event, outcome),
                    (_, Event::Start, Outcome::Context(_))
                        | (_, Event::Stop, Outcome::Block(_))
                        | (_, Event::Edit, Outcome::Deny(_))
                        | (
                            Harness::Claude | Harness::OpenCode,
                            Event::Wait,
                            Outcome::Wake(_)
                        )
                );
                let got = render(harness, event, outcome);
                if supported {
                    let r = got.expect("a response");
                    assert!(!r.stdout.is_empty() || !r.stderr.is_empty());
                    continue;
                }
                let legacy = got.expect_err("unsupported").legacy;
                if harness == Harness::OpenCode {
                    // The JSON line it printed before, which its plugin rejects.
                    let v: Value = serde_json::from_str(legacy.stdout.trim()).expect("json");
                    assert_eq!(v.as_object().map(|o| o.len()), Some(1), "{v}");
                } else {
                    assert_eq!(
                        legacy,
                        Rendered::default(),
                        "{harness:?} {event:?} {outcome:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_payload_over_the_limit_is_refused_before_it_is_decoded() {
    let text = format!(r#"{{"cwd": "/w", "prompt": "{MARKER}"}}"#);
    let bytes = text.as_bytes();
    assert!(decode(bytes, bytes.len()).is_ok(), "at the limit");
    let over = decode(bytes, bytes.len() - 1).expect_err("over");
    assert!(over.contains("over"), "{over}");
    // Not JSON at all, and over the limit: the limit answers, so nothing
    // was decoded.
    let junk = format!("{MARKER} not json {}", "x".repeat(64));
    let err = parse(Harness::Codex, Event::Stop, junk.as_bytes(), 16).expect_err("over");
    assert!(err.contains("over 16 bytes"), "{err}");
    assert!(!err.contains(MARKER));
}

#[test]
fn undecodable_payloads_are_refused_without_their_content() {
    for bad in [
        format!(r#"{{"prompt": "{MARKER}"#).into_bytes(),
        format!(r#"{{"prompt": "{MARKER}" "x"}}"#).into_bytes(),
        MARKER.as_bytes().to_vec(),
        [b"{\"prompt\": \"".as_slice(), &[0xff, 0xfe], b"\"}"].concat(),
    ] {
        for harness in Harness::ALL {
            let err = parse(harness, Event::Start, &bad, 1 << 20).expect_err("refused");
            assert!(!err.contains(MARKER), "{err}");
            assert!(!err.contains("prompt"), "{err}");
        }
    }
}

#[test]
fn codex_binds_through_the_callers_resolver_by_the_inputs_folder() {
    let input = Input {
        cwd: Some("/w/tree".into()),
        ..Input::default()
    };
    let asked = Cell::new(None);
    let got = bound_actor(Harness::Codex, &input, |cwd: &Path| {
        asked.set(Some(cwd.to_path_buf()));
        Ok::<_, String>(Some("worker".into()))
    });
    assert_eq!(got, Ok(Some("worker".into())));
    assert_eq!(asked.take().as_deref(), Some(Path::new("/w/tree")));
    assert_eq!(
        bound_actor(Harness::Codex, &input, |_| Err("no identity")),
        Err("no identity".into())
    );
    assert!(bound_actor(Harness::Codex, &Input::default(), |_| Ok::<_, String>(None)).is_err());
    for harness in [Harness::Claude, Harness::OpenCode] {
        assert_eq!(
            bound_actor(harness, &input, |_| -> Result<_, String> {
                panic!("no binding of its own")
            }),
            Ok(None)
        );
    }
}

#[test]
fn a_stop_missing_a_contract_field_is_refused_but_read_as_before_for_todays_callers() {
    let claude = json!({"session_id": "s", "cwd": "/w", "stop_hook_active": true});
    let codex = json!({"session_id": "s", "cwd": "/w", "hook_event_name": "Stop", "turn_id": "t"});
    for (harness, payload, active) in [
        (Harness::Claude, &claude, true),
        (Harness::Codex, &codex, false),
    ] {
        assert!(
            parse_value(harness, Event::Stop, payload).is_err(),
            "{harness:?}"
        );
        let before = parse_value_as_before(harness, Event::Stop, payload).expect("as before");
        assert_eq!(before.stop_active, active, "{harness:?}");
    }
    // Anything else the parse refuses stays refused as before.
    let mut bad = codex.clone();
    bad["stop_hook_active"] = json!("true");
    assert!(parse_value_as_before(Harness::Codex, Event::Stop, &bad).is_err());
}
