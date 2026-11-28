//! Claude Code's hook input and output (2.1.309; the corpus golden is
//! 2.1.331's, which has no MultiEdit tool: its rule stays for older builds).
//!
//! - `start`, from SessionStart and UserPromptSubmit: stdout is added to the
//!   turn's context.
//! - `stop`, from Stop: `{"decision": "block", "reason": …}` keeps Claude
//!   going once. Its input's `stop_hook_active` says this stop follows a
//!   block.
//! - `wait`, from an async Stop hook with `asyncRewake`: exit 2 wakes the
//!   session, with stderr as what it's told.
//! - `edit`, from PreToolUse on Edit, Write, MultiEdit and NotebookEdit:
//!   `permissionDecision: deny` refuses the call.

use mdkg_session::Harness;
use serde_json::{Value, json};

use super::{Event, HarnessEvent, Input, Outcome, Rendered, StartProvenance, Unsupported};

/// The tools that write a file, and the input field naming it.
const EDIT_TOOLS: &[(&str, &str)] = &[
    ("Edit", "file_path"),
    ("Write", "file_path"),
    ("MultiEdit", "file_path"),
    ("NotebookEdit", "notebook_path"),
];

pub(super) fn parse(event: Event, v: &Value) -> Result<Input, String> {
    read(event, v, false)
}

/// [`parse`] as mdkg read Claude's input before KHOOKMAP: no field is
/// required, and a Stop whose `stop_hook_active` isn't `true` reads as a
/// first stop.
pub(super) fn parse_as_before(event: Event, v: &Value) -> Result<Input, String> {
    read(event, v, true)
}

fn read(event: Event, v: &Value, as_before: bool) -> Result<Input, String> {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    if !as_before {
        required(event, v)?;
    }
    let harness_event = event.observation().and_then(|event| {
        HarnessEvent::parse(Harness::Claude, event, v.get("hook_event_name")?.as_str()?)
    });
    let tool = text("tool_name");
    let known = tool
        .as_deref()
        .is_some_and(|t| t == "Bash" || EDIT_TOOLS.iter().any(|(name, _)| *name == t));
    // A tool that writes a file must name it: one whose input can't be
    // read is an error, never an edit that writes nothing.
    let paths = match tool
        .as_deref()
        .and_then(|t| EDIT_TOOLS.iter().find(|(name, _)| *name == t))
    {
        Some((name, field)) => match v.get("tool_input").and_then(|i| i.get(*field)) {
            Some(Value::String(p)) if !p.is_empty() => vec![p.clone()],
            _ => return Err(format!("{name}'s input names no {field}")),
        },
        None => Vec::new(),
    };
    Ok(Input {
        cwd: text("cwd").map(Into::into),
        session: text("session_id"),
        turn: None,
        harness_event,
        start_provenance: (harness_event == Some(HarnessEvent::SessionStart)).then(|| {
            StartProvenance::parse(
                v.get("source").and_then(Value::as_str),
                v.get("agent_id").and_then(Value::as_str),
            )
        }),
        // The strict parse has already refused a Stop whose field isn't a
        // boolean; read as before, anything but `true` is a first stop.
        stop_active: v.get("stop_hook_active").and_then(Value::as_bool) == Some(true),
        tool_unknown: event == Event::Edit && !known,
        command: (tool.as_deref() == Some("Bash"))
            .then(|| v.pointer("/tool_input/command").and_then(Value::as_str))
            .flatten()
            .map(String::from),
        tool,
        paths,
    })
}

/// The fields 2.1.331 sends with every event the strict parse reads, so a
/// renamed or missing one is refused, never read as an empty value: a Stop
/// without `stop_hook_active` would be read as a first stop, and block
/// again. Diagnostics name the field, never its contents.
fn required(event: Event, v: &Value) -> Result<(), String> {
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Claude hook requires a nonempty {k} string"))
    };
    text("session_id")?;
    text("cwd")?;
    let name = text("hook_event_name")?;
    if event == Event::Start && name == "SessionStart" {
        text("source")?;
    }
    if event == Event::Stop && !v.get("stop_hook_active").is_some_and(Value::is_boolean) {
        return Err("Claude Stop requires a stop_hook_active boolean".into());
    }
    if event == Event::Edit && text("tool_name")? == "Bash" {
        v.pointer("/tool_input/command")
            .and_then(Value::as_str)
            .ok_or("Claude Bash requires tool_input.command as a string")?;
    }
    Ok(())
}

pub(super) fn render(event: Event, o: &Outcome) -> Result<Rendered, Unsupported> {
    Ok(match (event, o) {
        (Event::Start, Outcome::Context(line)) => Rendered {
            stdout: format!("{line}\n"),
            ..Rendered::default()
        },
        (Event::Stop, Outcome::Block(reason)) => Rendered {
            stdout: format!("{}\n", json!({"decision": "block", "reason": reason})),
            ..Rendered::default()
        },
        (Event::Wait, Outcome::Wake(line)) => Rendered {
            stderr: format!("{line}\n"),
            exit: 2,
            ..Rendered::default()
        },
        (Event::Edit, Outcome::Deny(why)) => Rendered {
            stdout: format!(
                "{}\n",
                json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": why,
                }})
            ),
            ..Rendered::default()
        },
        (_, Outcome::Silent) => Rendered::default(),
        _ => {
            return Err(Unsupported {
                legacy: Rendered::default(),
            });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_provenance_is_whitelisted_and_only_belongs_to_session_start() {
        let raw =
            json!({"hook_event_name":"SessionStart", "source":"resume", "agent_id":"agent_01-ABC"});
        let input = parse_as_before(Event::Start, &raw).expect("start");
        assert_eq!(input.harness_event, Some(HarnessEvent::SessionStart));
        assert_eq!(
            input.start_provenance,
            Some(StartProvenance::parse(Some("resume"), Some("agent_01-ABC")))
        );
        for (event, name) in [
            (Event::Start, "UserPromptSubmit"),
            (Event::Stop, "Stop"),
            (Event::Start, "unrecognized"),
            (Event::Stop, "SessionStart"),
        ] {
            let input = parse_as_before(
                event,
                &json!({"hook_event_name":name, "source":"fork", "agent_id":"agent1"}),
            )
            .expect("parse");
            assert!(input.start_provenance.is_none());
        }
        let input = parse_as_before(Event::Start, &json!({"hook_event_name":"SessionStart", "source":"startup\nfree text", "agent_id":"do something"})).expect("parse");
        assert_eq!(input.start_provenance, Some(StartProvenance::default()));
        let input = parse_as_before(Event::Start, &json!({"source":"startup"})).expect("no event");
        assert!(input.harness_event.is_none());
        assert!(input.start_provenance.is_none());
    }

    #[test]
    fn an_edit_names_its_file_and_a_read_names_none() {
        let edit = parse_as_before(
            Event::Edit,
            &json!({"session_id": "s1", "cwd": "/w", "tool_name": "Edit",
                    "tool_input": {"file_path": "/w/src/lib.rs", "old_string": "a"}}),
        )
        .expect("parse");
        assert_eq!(edit.paths, ["/w/src/lib.rs"]);
        assert_eq!(edit.session.as_deref(), Some("s1"));
        assert_eq!(edit.cwd.as_deref(), Some(std::path::Path::new("/w")));
        let nb = parse_as_before(
            Event::Edit,
            &json!({"tool_name": "NotebookEdit", "tool_input": {"notebook_path": "n.ipynb"}}),
        )
        .expect("parse");
        assert_eq!(nb.paths, ["n.ipynb"]);
        let read = parse_as_before(
            Event::Edit,
            &json!({"tool_name": "Read", "tool_input": {"file_path": "/w/x"}}),
        )
        .expect("parse");
        assert!(read.paths.is_empty());
    }

    #[test]
    fn an_edit_naming_no_file_is_an_error() {
        for v in [
            json!({"tool_name": "Write", "tool_input": {"content": "x"}}),
            json!({"tool_name": "Edit", "tool_input": {"file_path": 7}}),
            json!({"tool_name": "Edit"}),
        ] {
            assert!(parse_as_before(Event::Edit, &v).is_err(), "{v}");
        }
    }

    #[test]
    fn stop_hook_active_is_read() {
        assert!(
            parse_as_before(Event::Stop, &json!({"stop_hook_active": true}))
                .expect("parse")
                .stop_active
        );
        assert!(
            !parse_as_before(Event::Stop, &json!({}))
                .expect("parse")
                .stop_active
        );
        let stop = |active: Value| {
            json!({"session_id": "s", "cwd": "/w", "hook_event_name": "Stop",
                   "stop_hook_active": active})
        };
        for active in [true, false] {
            assert_eq!(
                parse(Event::Stop, &stop(json!(active)))
                    .expect("parse")
                    .stop_active,
                active
            );
        }
    }

    /// KHOOKMAP F5: each field 2.1.331 sends is required by the strict
    /// parse, and a Stop's `stop_hook_active` must be a boolean; read as
    /// before, none is.
    #[test]
    fn the_strict_parse_refuses_a_missing_contract_field_and_today_reads_it() {
        let base = |event_name: &str| json!({"session_id": "s", "cwd": "/w", "hook_event_name": event_name});
        let mut start = base("SessionStart");
        start["source"] = json!("startup");
        let mut stop = base("Stop");
        stop["stop_hook_active"] = json!(false);
        let mut bash = base("PreToolUse");
        bash["tool_name"] = json!("Bash");
        bash["tool_input"] = json!({"command": "ls"});
        let mut read = base("PreToolUse");
        read["tool_name"] = json!("Read");
        read["tool_input"] = json!({"file_path": "/w/x"});
        let cases = [
            (
                Event::Start,
                base("UserPromptSubmit"),
                &["session_id", "cwd", "hook_event_name"][..],
            ),
            (
                Event::Start,
                start,
                &["session_id", "cwd", "hook_event_name", "source"],
            ),
            (
                Event::Stop,
                stop,
                &["session_id", "cwd", "hook_event_name", "stop_hook_active"],
            ),
            (
                Event::Edit,
                bash,
                &[
                    "session_id",
                    "cwd",
                    "hook_event_name",
                    "tool_name",
                    "tool_input",
                ],
            ),
            (
                Event::Edit,
                read,
                &["session_id", "cwd", "hook_event_name", "tool_name"],
            ),
        ];
        for (event, v, required) in cases {
            parse(event, &v).expect("the whole payload");
            for key in required {
                let mut missing = v.clone();
                missing.as_object_mut().expect("object").remove(*key);
                let err = parse(event, &missing).expect_err(key);
                let named = if *key == "tool_input" {
                    "tool_input.command"
                } else {
                    key
                };
                assert!(err.contains(named), "{key}: {err}");
                parse_as_before(event, &missing).expect("read as before");
            }
        }
        for active in [json!("true"), json!(1), json!(null)] {
            let mut v = base("Stop");
            v["stop_hook_active"] = active.clone();
            assert!(parse(Event::Stop, &v).is_err(), "{active}");
            assert!(
                !parse_as_before(Event::Stop, &v)
                    .expect("as before")
                    .stop_active
            );
        }
    }

    /// 2.1.331 has no MultiEdit tool, so the corpus has no capture of it;
    /// older builds' MultiEdit keeps its rule (R6 as amended by root).
    #[test]
    fn a_multiedit_names_its_file_and_one_naming_none_is_refused() {
        let multi = parse(
            Event::Edit,
            &json!({"session_id": "s1", "cwd": "/w", "hook_event_name": "PreToolUse",
                    "tool_name": "MultiEdit", "tool_input": {"file_path": "/w/a.rs",
                    "edits": [{"old_string": "a", "new_string": "b"}]}}),
        )
        .expect("parse");
        assert_eq!(multi.paths, ["/w/a.rs"]);
        assert!(!multi.tool_unknown);
        for v in [
            json!({"tool_name": "MultiEdit", "tool_input": {"edits": []}}),
            json!({"tool_name": "MultiEdit", "tool_input": {"file_path": ""}}),
        ] {
            assert!(parse_as_before(Event::Edit, &v).is_err(), "{v}");
            let mut v = v;
            v["session_id"] = json!("s1");
            v["cwd"] = json!("/w");
            v["hook_event_name"] = json!("PreToolUse");
            assert!(parse(Event::Edit, &v).is_err(), "{v}");
        }
    }

    #[test]
    fn a_stop_naming_no_event_is_refused() {
        for v in [
            json!({"stop_hook_active": true}),
            json!({}),
            json!({"hook_event_name": 7}),
        ] {
            assert!(parse(Event::Stop, &v).is_err(), "{v}");
        }
        // Read as before, a start keeps reading without one (the legacy
        // `start` alias).
        assert!(parse_as_before(Event::Start, &json!({})).is_ok());
    }

    #[test]
    fn each_outcome_renders_as_claude_reads_it() {
        let ctx =
            render(Event::Start, &Outcome::Context("You have mdkg mail".into())).expect("rendered");
        assert_eq!(ctx.stdout, "You have mdkg mail\n");
        assert_eq!(ctx.exit, 0);
        let block = render(Event::Stop, &Outcome::Block("why".into())).expect("rendered");
        let v: Value = serde_json::from_str(&block.stdout).expect("json");
        assert_eq!(v, json!({"decision": "block", "reason": "why"}));
        let wake = render(Event::Wait, &Outcome::Wake("mail".into())).expect("rendered");
        assert_eq!((wake.exit, wake.stderr.as_str()), (2, "mail\n"));
        let deny = render(Event::Edit, &Outcome::Deny("claim it".into())).expect("rendered");
        let v: Value = serde_json::from_str(&deny.stdout).expect("json");
        assert_eq!(v["hookSpecificOutput"]["permissionDecision"], "deny");
        assert_eq!(
            v["hookSpecificOutput"]["permissionDecisionReason"],
            "claim it"
        );
        assert_eq!(
            render(Event::Stop, &Outcome::Silent),
            Ok(Rendered::default())
        );
    }
}
