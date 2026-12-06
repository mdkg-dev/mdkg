//! Codex command hooks (0.164.0; the corpus golden is 0.169.0's). The shared core owns mail, leases, actor
//! resolution and reminder state; this module only reads and renders the wire.
//!
//! SessionStart and UserPromptSubmit both accept plain stdout context. Stop
//! blocks and PreToolUse denies with exit 2 and a stderr reason, so a login
//! shell's stdout cannot invalidate an exit-zero JSON decision. Codex reports
//! the patch for `apply_patch` as `tool_input.command`, including
//! when a matcher used the Edit or Write alias. Bash is a separate tool: shell
//! writes remain the shared stop audit's responsibility, not shell parsing here.
//!
//! References: https://learn.chatgpt.com/docs/hooks, and [`super::apply_patch`]
//! for the patch format. No hook fires on idle;
//! `wait` must not pretend to wake a Codex session.

use std::path::Path;

use mdkg_session::Harness;
use serde_json::Value;

use super::apply_patch::patch_paths;
use super::{AgentId, Event, HarnessEvent, Input, Outcome, Rendered, StartProvenance, Unsupported};

/// Codex's names for a shell tool in PreToolUse: `Bash` in 0.164's hook
/// docs; `shell` and `exec_command` are its tools' own names.
const SHELL_TOOLS: &[&str] = &["Bash", "shell", "exec_command", "local_shell"];

/// Required wire text. Diagnostics name fields, never their contents: prompts,
/// transcripts, assistant messages and patch bodies must not become context.
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or_else(|| format!("Codex hook requires a nonempty {key} string"))
}

/// Preserve only validated observation metadata in the shared input. A
/// SessionStart is an observation, not proof of the TUI's selected thread.
pub(super) fn parse(event: Event, v: &Value) -> Result<Input, String> {
    read(event, v, false)
}

/// [`parse`] as mdkg read Codex's input before the native hook formats moved
/// here: a Stop without `stop_hook_active` still reads, as a first stop.
pub(super) fn parse_as_before(event: Event, v: &Value) -> Result<Input, String> {
    read(event, v, true)
}

fn read(event: Event, v: &Value, as_before: bool) -> Result<Input, String> {
    let name = text(v, "hook_event_name")?;
    let matches = match event {
        Event::Start => matches!(name, "SessionStart" | "UserPromptSubmit"),
        Event::Stop => name == "Stop",
        Event::Edit => name == "PreToolUse",
        Event::Wait => false,
    };
    if !matches {
        return Err("Codex hook event does not match the mdkg event".into());
    }
    let harness_event = event
        .observation()
        .and_then(|event| HarnessEvent::parse(Harness::Codex, event, name));
    let source = if name == "SessionStart" {
        let source = text(v, "source")?;
        if !matches!(source, "startup" | "resume" | "clear" | "compact" | "fork") {
            return Err("Codex SessionStart source is unsupported".into());
        }
        Some(source)
    } else {
        None
    };
    let agent_id = match v.get("agent_id") {
        None | Some(Value::Null) => None,
        Some(_) => {
            let id = text(v, "agent_id")?;
            if AgentId::parse(id).is_none() {
                return Err("Codex agent_id is outside the supported grammar".into());
            }
            Some(id)
        }
    };
    let start_provenance = (harness_event == Some(HarnessEvent::SessionStart))
        .then(|| StartProvenance::parse(source, agent_id));
    let cwd = text(v, "cwd")?;
    if !Path::new(cwd).is_absolute() {
        return Err("Codex hook cwd must be an absolute local path".into());
    }
    let session = text(v, "session_id")?;
    let turn = match v.get("turn_id") {
        None | Some(Value::Null) => None,
        Some(_) => Some(text(v, "turn_id")?.to_string()),
    };
    // 0.169's Stop schema requires it: a Stop without it can't say whether
    // it already follows a block.
    let stop_active = match v.get("stop_hook_active") {
        None if event == Event::Stop && !as_before => {
            return Err("Codex Stop requires a stop_hook_active boolean".into());
        }
        None => false,
        Some(Value::Bool(active)) => *active,
        Some(_) => return Err("Codex stop_hook_active must be a boolean".into()),
    };
    let tool = if event == Event::Edit {
        Some(text(v, "tool_name")?.to_string())
    } else {
        None
    };
    let paths = if tool.as_deref() == Some("apply_patch") {
        let command = v
            .get("tool_input")
            .and_then(|input| input.get("command"))
            .and_then(Value::as_str)
            .ok_or("Codex apply_patch requires tool_input.command as a string")?;
        patch_paths(command)?
    } else {
        Vec::new()
    };
    let tool_unknown = tool
        .as_deref()
        .is_some_and(|t| t != "apply_patch" && !SHELL_TOOLS.contains(&t));
    // A shell tool's command, as text; an argv list is joined with spaces.
    let command = match tool.as_deref() {
        Some(t) if SHELL_TOOLS.contains(&t) => {
            match v.get("tool_input").and_then(|input| input.get("command")) {
                Some(Value::String(c)) => Some(c.clone()),
                Some(Value::Array(argv)) => Some(
                    argv.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            }
        }
        _ => None,
    };
    Ok(Input {
        cwd: Some(cwd.into()),
        session: Some(session.to_string()),
        turn,
        harness_event,
        start_provenance,
        stop_active,
        tool_unknown,
        command,
        tool,
        paths,
    })
}

/// The shared core checks any session binding first. An unbound Codex hook
/// maps through saved locations or the configured worktree pattern when
/// available. A plain session with no mapping uses the core's effective actor
/// for mail, without acquiring receiver authority. Identity errors still refuse.
pub(super) fn bound_actor<E: std::fmt::Display>(
    input: &Input,
    resolve: impl FnOnce(&Path) -> Result<Option<String>, E>,
) -> Result<Option<String>, String> {
    let cwd = input
        .cwd
        .as_deref()
        .ok_or("Codex hook has no cwd for actor resolution")?;
    resolve(cwd).map_err(|e| e.to_string())
}

pub(super) fn render(event: Event, outcome: &Outcome) -> Result<Rendered, Unsupported> {
    Ok(match (event, outcome) {
        (Event::Start, Outcome::Context(line)) => Rendered {
            stdout: format!("{line}\n"),
            ..Rendered::default()
        },
        (Event::Stop, Outcome::Block(reason)) | (Event::Edit, Outcome::Deny(reason)) => Rendered {
            stderr: format!("{reason}\n"),
            exit: 2,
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
    use serde_json::json;

    fn input(name: &str) -> Value {
        let mut value = json!({
            "hook_event_name": name,
            "cwd": std::env::temp_dir(),
            "session_id": "019b7fa0-0000-7000-8000-000000000001",
            "model": "gpt-6-astra",
            "permission_mode": "default",
            "transcript_path": "PRIVATE_TRANSCRIPT",
        });
        if name == "SessionStart" {
            value["source"] = json!("startup");
        } else {
            value["turn_id"] = json!("019b7fa0-0000-7000-8000-000000000002");
        }
        match name {
            "UserPromptSubmit" => value["prompt"] = json!("PRIVATE_PROMPT"),
            "Stop" => {
                value["stop_hook_active"] = json!(false);
                value["last_assistant_message"] = json!("PRIVATE_MESSAGE");
            }
            "PreToolUse" => value["tool_use_id"] = json!("call_1"),
            _ => {}
        }
        value
    }

    fn edit(patch: &str) -> Value {
        let mut v = input("PreToolUse");
        v["tool_name"] = json!("apply_patch");
        v["tool_input"] = json!({"command": patch});
        v
    }

    #[test]
    fn start_events_preserve_identity_without_prompt_or_transcript() {
        for name in ["SessionStart", "UserPromptSubmit"] {
            let mut v = input(name);
            if name == "SessionStart" {
                v.as_object_mut().expect("object").remove("turn_id");
            }
            let got = parse(Event::Start, &v).expect("parse");
            assert_eq!(got.cwd, Some(std::env::temp_dir()));
            assert_eq!(got.session.as_deref(), v["session_id"].as_str());
            assert_eq!(got.turn.as_deref(), v["turn_id"].as_str());
            assert!(got.paths.is_empty());
            assert!(!format!("{got:?}").contains("PRIVATE_"));
        }
    }

    #[test]
    fn provenance_distinguishes_start_events_and_keeps_every_known_source() {
        for source in ["startup", "resume", "clear", "compact", "fork"] {
            let mut v = input("SessionStart");
            v["source"] = json!(source);
            let got = parse(Event::Start, &v).expect("source");
            assert_eq!(got.harness_event, Some(HarnessEvent::SessionStart));
            assert_eq!(
                got.start_provenance,
                Some(StartProvenance::parse(Some(source), None))
            );
        }
        let mut v = input("UserPromptSubmit");
        v["source"] = json!("PRIVATE_UNRELATED_SOURCE");
        let got = parse(Event::Start, &v).expect("prompt");
        assert_eq!(got.harness_event, Some(HarnessEvent::UserPromptSubmit));
        assert_eq!(got.start_provenance, None);
    }

    #[test]
    fn provenance_keeps_optional_agent_id_only_on_session_start() {
        for (event, name, expected) in [
            (
                Event::Start,
                "SessionStart",
                Some(HarnessEvent::SessionStart),
            ),
            (
                Event::Start,
                "UserPromptSubmit",
                Some(HarnessEvent::UserPromptSubmit),
            ),
            (Event::Stop, "Stop", Some(HarnessEvent::Stop)),
            (Event::Edit, "PreToolUse", None),
        ] {
            let mut v = input(name);
            v["tool_name"] = json!("read_file");
            v["agent_type"] = json!("PRIVATE_AGENT_TYPE");
            v["agent_transcript_path"] = json!("PRIVATE_AGENT_TRANSCRIPT");
            let absent = parse(event, &v).expect("absent");
            assert!(
                absent
                    .start_provenance
                    .as_ref()
                    .is_none_or(|p| p.agent_id.is_none())
            );
            v["agent_id"] = Value::Null;
            assert_eq!(parse(event, &v).expect("null"), absent);
            let agent = "019b7fa0-0000-7000-8000-000000000003";
            v["agent_id"] = json!(agent);
            let got = parse(event, &v).expect("agent");
            assert_eq!(got.harness_event, expected);
            if name == "SessionStart" {
                assert_eq!(
                    got.start_provenance,
                    Some(StartProvenance::parse(Some("startup"), Some(agent)))
                );
            } else {
                assert_eq!(got.start_provenance, None);
            }
            assert!(!format!("{got:?}").contains("PRIVATE_"));
        }
    }

    #[test]
    fn invalid_start_source_is_not_reclassified_or_echoed() {
        let mut missing = input("SessionStart");
        missing.as_object_mut().expect("object").remove("source");
        assert!(parse(Event::Start, &missing).is_err());
        for wrong in [
            Value::Null,
            json!(17),
            json!({"private": "PRIVATE_SOURCE"}),
            json!(""),
            json!(" startup"),
            json!("resume\n"),
            json!("PRIVATE_UNKNOWN_SOURCE"),
        ] {
            let mut v = input("SessionStart");
            v["source"] = wrong;
            let err = parse(Event::Start, &v).expect_err("unknown source");
            assert!(!err.contains("PRIVATE_"));
        }
    }

    #[test]
    fn invalid_agent_id_is_not_treated_as_absent_or_echoed() {
        for wrong in [
            json!(17),
            json!(false),
            json!(["PRIVATE_AGENT"]),
            json!({"private": "PRIVATE_AGENT"}),
            json!(""),
            json!("   "),
            json!("PRIVATE_AGENT\n"),
            json!("PRIVATE_AGENT\0"),
            json!("PRIVATE_AGENT space"),
            json!("PRIVATE_AGENT:colon"),
            json!("é"),
            json!("x".repeat(129)),
        ] {
            for (event, name) in [(Event::Start, "SessionStart"), (Event::Stop, "Stop")] {
                let mut v = input(name);
                v["agent_id"] = wrong.clone();
                let err = parse(event, &v).expect_err("invalid agent id");
                assert!(!err.contains("PRIVATE_"));
            }
        }
    }

    #[test]
    fn malformed_metadata_is_not_silently_used_as_another_session() {
        for key in ["cwd", "session_id", "hook_event_name", "tool_name"] {
            for wrong in [Value::Null, json!(17), json!("")] {
                let mut v = edit("*** Begin Patch\n*** End Patch");
                v[key] = wrong;
                assert!(parse(Event::Edit, &v).is_err(), "{key}");
            }
        }
        let mut v = input("Stop");
        v["cwd"] = json!("relative");
        assert!(parse(Event::Stop, &v).is_err());
        let mut v = input("Stop");
        v["turn_id"] = json!({"bad": "PRIVATE_TURN"});
        let err = parse(Event::Stop, &v).expect_err("bad turn");
        assert!(!err.contains("PRIVATE_"));
        assert!(parse(Event::Edit, &input("Stop")).is_err());
        assert!(parse(Event::Start, &json!([])).is_err());
    }

    #[test]
    fn stop_active_is_typed_and_propagated() {
        for active in [false, true] {
            let mut v = input("Stop");
            v["stop_hook_active"] = json!(active);
            assert_eq!(parse(Event::Stop, &v).expect("parse").stop_active, active);
        }
        assert!(
            !parse(Event::Stop, &input("Stop"))
                .expect("parse")
                .stop_active
        );
        let mut v = input("Stop");
        v["stop_hook_active"] = json!("true");
        assert!(parse(Event::Stop, &v).is_err());
        // Missing on a Stop is refused, never read as a first stop.
        let mut v = input("Stop");
        v.as_object_mut()
            .expect("object")
            .remove("stop_hook_active");
        assert!(parse(Event::Stop, &v).is_err());
        // Other events don't carry it.
        assert!(parse(Event::Start, &input("UserPromptSubmit")).is_ok());
    }

    #[test]
    fn all_patch_operations_and_both_move_paths_are_checked_once() {
        let patch = "*** Begin Patch\n*** Add File: new.txt\n+new\n\
            *** Delete File: old.txt\n*** Update File: src/a.rs\n\
            *** Move to: dst/a.rs\n@@ function\n-old\n+new\n\
            *** Update File: src/a.rs\n@@\n+again\n*** End Patch";
        let got = parse(Event::Edit, &edit(patch)).expect("parse");
        assert_eq!(got.paths, ["new.txt", "old.txt", "src/a.rs", "dst/a.rs"]);
        assert_eq!(got.tool.as_deref(), Some("apply_patch"));
    }

    #[test]
    fn patch_command_must_be_a_string_in_the_real_wire_field() {
        for wrong in [
            json!(null),
            json!("patch"),
            json!({"patch": "x"}),
            json!({"command": ["x"]}),
        ] {
            let mut v = edit("");
            v["tool_input"] = wrong;
            assert!(parse(Event::Edit, &v).is_err());
        }
    }

    #[test]
    fn shell_invoked_patch_is_left_to_the_shared_stop_audit() {
        let mut v = input("PreToolUse");
        v["tool_name"] = json!("Bash");
        v["tool_input"] = json!({"command": "apply_patch <<'EOF'\n*** Begin Patch\n*** Delete File: a\n*** End Patch\nEOF"});
        assert!(parse(Event::Edit, &v).expect("Bash").paths.is_empty());
        v["tool_name"] = json!("read_file");
        v["tool_input"] = json!({"path": "a"});
        assert!(parse(Event::Edit, &v).expect("read").paths.is_empty());
    }

    #[test]
    fn start_context_works_for_both_start_hooks() {
        for name in ["SessionStart", "UserPromptSubmit"] {
            parse(Event::Start, &input(name)).expect("start");
            let got = render(
                Event::Start,
                &Outcome::Context("You have mdkg mail: #7".into()),
            )
            .expect("rendered");
            assert_eq!(got.stdout, "You have mdkg mail: #7\n");
            assert!(got.stderr.is_empty());
            assert_eq!(got.exit, 0);
        }
    }

    #[test]
    fn stop_block_preserves_combined_mail_and_audit_on_stderr() {
        let reason = "Mail from sender.\n\nClaim \"src/a.rs\" before stopping.";
        let got = render(Event::Stop, &Outcome::Block(reason.into())).expect("rendered");
        assert_eq!(got.stderr, format!("{reason}\n"));
        assert!(got.stdout.is_empty());
        assert_eq!(got.exit, 2);
    }

    #[test]
    fn edit_deny_exits_two_with_the_claim_command_on_stderr() {
        let reason = "Claim src/a.rs: `mdkg claim src/a.rs`";
        let got = render(Event::Edit, &Outcome::Deny(reason.into())).expect("rendered");
        assert_eq!(got.stderr, format!("{reason}\n"));
        assert!(got.stdout.is_empty());
        assert_eq!(got.exit, 2);
    }

    #[cfg(unix)]
    #[test]
    fn stdout_banner_cannot_turn_a_deny_or_block_into_an_exit_zero_json_error() {
        let reason = "Claim \"src/a.rs\": `mdkg claim src/a.rs`\nMail remains unread.";
        for (event, outcome) in [
            (Event::Edit, Outcome::Deny(reason.into())),
            (Event::Stop, Outcome::Block(reason.into())),
        ] {
            let got = render(event, &outcome).expect("rendered");
            // Simulate a login profile's stdout without reading real profiles.
            // Arguments are data: never interpolate a reason into shell code.
            let output = std::process::Command::new("/bin/sh")
                .env_clear()
                .args([
                    "-c",
                    "printf '%s\\n' 'login profile banner'; printf '%s' \"$1\"; printf '%s' \"$2\" >&2; exit \"$3\"",
                    "mdkg-codex-hook-test",
                ])
                .arg(&got.stdout)
                .arg(&got.stderr)
                .arg(got.exit.to_string())
                .output()
                .expect("shell output");
            assert!(serde_json::from_slice::<Value>(&output.stdout).is_err());
            // Codex's exit-2 contract uses stderr, not strict JSON on stdout.
            assert_eq!(output.status.code(), Some(2), "{event:?}");
            assert_eq!(output.stderr, format!("{reason}\n").as_bytes());
            assert_eq!(output.stdout, b"login profile banner\n");
        }
    }

    #[test]
    fn wait_and_unmatched_outcomes_render_nothing() {
        for event in [Event::Start, Event::Stop, Event::Edit, Event::Wait] {
            assert_eq!(render(event, &Outcome::Silent), Ok(Rendered::default()));
        }
        assert_eq!(
            render(Event::Wait, &Outcome::Wake("mail".into())),
            Err(Unsupported {
                legacy: Rendered::default()
            })
        );
        assert_eq!(
            render(Event::Edit, &Outcome::Block("mail".into())),
            Err(Unsupported {
                legacy: Rendered::default()
            })
        );
        assert!(parse(Event::Wait, &input("Stop")).is_err());
    }

    #[test]
    fn unbound_actor_never_falls_through_without_a_cwd() {
        assert!(
            bound_actor(&Input::default(), |_| Ok::<_, String>(Some(
                "unused".into()
            )))
            .is_err()
        );
    }
}
