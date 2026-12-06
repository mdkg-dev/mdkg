//! OpenCode's side: what mdkg's own plugin (`.mdkg/hooks/opencode/mdkg.js`,
//! OpenCode 2.1's plugin API) sends and reads back. The plugin passes
//! `{"cwd", "sessionID", "tool", "args"}` on stdin and reads one JSON line:
//! `{"context": …}` for the prompt hook, `{"block": …}` for a queued
//! reminder before the session goes idle, `{"wake": …}` to prompt an idle
//! session, `{"deny": …}` to throw from `execute.before`, or `{}`.
//!
//! OpenCode 2.1's own `apply_patch` reads the same format as Codex's, so a
//! patch's paths come from the one reader: strictly, but allowing an update
//! hunk with no change ([`patch_paths_allowing_empty_updates`]), or, for
//! today's router, by its file headers alone, as mdkg read OpenCode's patches
//! before the native hook formats moved here ([`patch_paths_as_before`]).

use mdkg_session::Harness;
use serde_json::{Value, json};

use super::apply_patch::{patch_paths_allowing_empty_updates, patch_paths_as_before};
use super::{
    Event, HarnessEvent, Input, OPENCODE_FILE_TOOLS as FILE_TOOLS,
    OPENCODE_PATCH_TOOLS as PATCH_TOOLS, OPENCODE_SHELL_TOOLS as SHELL_TOOLS, Outcome, Rendered,
    Unsupported,
};

pub(super) fn parse(event: Event, v: &Value) -> Result<Input, String> {
    read(event, v, false)
}

/// [`parse`] as mdkg read OpenCode's input before the native hook formats
/// moved here: a patch's paths are its file headers alone
/// ([`patch_paths_as_before`]).
pub(super) fn parse_as_before(event: Event, v: &Value) -> Result<Input, String> {
    read(event, v, true)
}

fn read(event: Event, v: &Value, as_before: bool) -> Result<Input, String> {
    let text = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    let tool = text("tool");
    let args = v.get("args");
    let arg = |k: &str| args.and_then(|a| a.get(k)).and_then(Value::as_str);
    // OpenCode 2.1's `write` takes `path` (spike); older tools `filePath`.
    // A tool that writes a file must name it, and a patch must name what it
    // writes: one whose input can't be read is an error, never an edit that
    // writes nothing.
    let paths = match tool.as_deref() {
        Some(t) if FILE_TOOLS.contains(&t) => {
            match arg("path")
                .or_else(|| arg("filePath"))
                .or_else(|| arg("file_path"))
            {
                Some(p) if !p.is_empty() => vec![p.to_string()],
                _ => return Err(format!("{t}'s input names no file")),
            }
        }
        Some(t) if PATCH_TOOLS.contains(&t) => {
            let paths = match arg("patchText")
                .or_else(|| arg("patch"))
                .or_else(|| arg("command"))
            {
                Some(patch) if as_before => patch_paths_as_before(patch),
                Some(patch) => patch_paths_allowing_empty_updates(patch)?,
                None => Vec::new(),
            };
            if paths.is_empty() {
                return Err(format!("{t}'s input names no file it writes"));
            }
            paths
        }
        _ => Vec::new(),
    };
    let tool_unknown = event == Event::Edit
        && !tool.as_deref().is_some_and(|t| {
            FILE_TOOLS.contains(&t) || PATCH_TOOLS.contains(&t) || SHELL_TOOLS.contains(&t)
        });
    Ok(Input {
        cwd: text("cwd").map(Into::into),
        session: text("sessionID"),
        turn: None,
        harness_event: event.observation().and_then(|event| {
            HarnessEvent::parse(
                Harness::OpenCode,
                event,
                v.get("hook_event_name")?.as_str()?,
            )
        }),
        start_provenance: None,
        stop_active: false,
        tool_unknown,
        command: tool
            .as_deref()
            .is_some_and(|t| SHELL_TOOLS.contains(&t))
            .then(|| arg("command"))
            .flatten()
            .map(String::from),
        tool,
        paths,
    })
}

/// One JSON line. The plugin reads `{}` on any event, and otherwise only
/// its event's field: `context` on start, `deny` on edit, `block` on stop,
/// `wake` on wait. Another pair is [`Unsupported`], carrying the line mdkg
/// printed for it before.
pub(super) fn render(event: Event, o: &Outcome) -> Result<Rendered, Unsupported> {
    let (v, read) = match o {
        Outcome::Silent => (json!({}), true),
        Outcome::Context(s) => (json!({"context": s}), event == Event::Start),
        Outcome::Block(s) => (json!({"block": s}), event == Event::Stop),
        Outcome::Deny(s) => (json!({"deny": s}), event == Event::Edit),
        Outcome::Wake(s) => (json!({"wake": s}), event == Event::Wait),
    };
    let line = Rendered {
        stdout: format!("{v}\n"),
        ..Rendered::default()
    };
    if read {
        Ok(line)
    } else {
        Err(Unsupported { legacy: line })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observations_name_only_the_plugins_matching_event() {
        for (event, name, expected) in [
            (Event::Start, "context", Some(HarnessEvent::Context)),
            (
                Event::Stop,
                "session.execution.succeeded",
                Some(HarnessEvent::SessionExecutionSucceeded),
            ),
            (Event::Start, "SessionStart", None),
            (Event::Stop, "context", None),
            (Event::Start, "context\nfree text", None),
        ] {
            let input = parse(
                event,
                &json!({"hook_event_name":name, "source":"startup", "agent_id":"agent-1"}),
            )
            .expect("parse");
            assert_eq!(input.harness_event, expected);
            assert!(input.start_provenance.is_none());
        }
    }

    #[test]
    fn edit_write_and_patch_name_their_files() {
        let write = parse(
            Event::Edit,
            &json!({"tool": "write", "args": {"path": "a.txt", "content": "hi"}}),
        )
        .expect("parse");
        assert_eq!(write.paths, ["a.txt"]);
        for bad in [
            json!({"tool": "write", "args": {"content": "hi"}}),
            json!({"tool": "apply_patch", "args": {"patchText": "no files"}}),
        ] {
            assert!(parse(Event::Edit, &bad).is_err(), "{bad}");
        }
        let edit = parse(
            Event::Edit,
            &json!({"cwd": "/w", "sessionID": "ses_1", "tool": "edit",
                    "args": {"filePath": "src/a.rs", "oldString": "x"}}),
        )
        .expect("parse");
        assert_eq!(edit.paths, ["src/a.rs"]);
        assert_eq!(edit.session.as_deref(), Some("ses_1"));
        let patch = parse(
            Event::Edit,
            &json!({"tool": "apply_patch", "args": {"patchText":
                "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** Add File: b.rs\n+z\n\
                 *** Update File: c.rs\n*** Move to: d.rs\n*** Update File: a.rs\n*** End Patch"}}),
        )
        .expect("parse");
        assert_eq!(patch.paths, ["a.rs", "b.rs", "c.rs", "d.rs"]);
        let read = parse(
            Event::Edit,
            &json!({"tool": "read", "args": {"filePath": "a"}}),
        )
        .expect("parse");
        assert!(read.paths.is_empty());
    }

    /// Read as before, an OpenCode patch names what the earlier reader named
    /// (its file headers, each path trimmed), and the strict reading keeps
    /// the format. Each case's `base` is the earlier reader's output, `Err`
    /// where its caller refused a patch naming no file.
    macro_rules! read_as_base {
        ($($name:ident: $patch:expr => base $base:expr, strict $strict:expr;)*) => {$(
            #[test]
            fn $name() {
                let v = json!({"cwd": "/w", "sessionID": "s", "tool": "apply_patch",
                               "args": {"patchText": $patch}});
                let base: Option<&[&str]> = $base;
                let strict: Option<&[&str]> = $strict;
                let paths = |r: Result<Input, String>| r.ok().map(|i| i.paths);
                let want = |p: Option<&[&str]>| p.map(|p| p.iter().map(|s| s.to_string()).collect());
                assert_eq!(paths(parse_as_before(Event::Edit, &v)), want(base), "as before");
                assert_eq!(paths(parse(Event::Edit, &v)), want(strict), "strict");
            }
        )*};
    }

    read_as_base! {
        a_patch_without_markers_reads_as_base:
            "*** Update File: a.rs\n@@\n-x\n+y\n"
            => base Some(&["a.rs"]), strict None;
        a_stray_line_in_an_add_hunk_reads_as_base:
            "*** Begin Patch\n*** Add File: b.rs\nhello\n*** End Patch"
            => base Some(&["b.rs"]), strict None;
        no_newline_at_end_of_file_in_an_update_reads_as_base:
            "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n\\ No newline at end of file\n*** End Patch"
            => base Some(&["a.rs"]), strict None;
        an_environment_id_line_reads_as_base:
            "*** Begin Patch\n*** Environment ID: local\n*** Add File: b.rs\n+z\n*** End Patch"
            => base Some(&["b.rs"]), strict None;
        a_move_after_a_chunk_reads_as_base:
            "*** Begin Patch\n*** Update File: a.rs\n@@\n-x\n+y\n*** Move to: c.rs\n*** End Patch"
            => base Some(&["a.rs", "c.rs"]), strict None;
        a_leading_space_path_is_trimmed_as_base:
            "*** Begin Patch\n*** Add File:  b.rs\n+z\n*** End Patch"
            => base Some(&["b.rs"]), strict Some(&[" b.rs"]);
        an_absolute_leading_space_path_stays_absolute_as_base:
            "*** Begin Patch\n*** Delete File:  /tmp/outside\n*** End Patch"
            => base Some(&["/tmp/outside"]), strict Some(&[" /tmp/outside"]);
        an_indented_header_is_refused_as_base:
            "*** Begin Patch\n  *** Add File: b.rs\n+z\n*** End Patch"
            => base None, strict Some(&["b.rs"]);
    }

    #[test]
    fn both_shell_tool_names_carry_their_command() {
        // 2.1 calls it `bash`, 2.2 `shell`; other tools carry none.
        for tool in ["bash", "shell"] {
            let input = parse(
                Event::Edit,
                &json!({"tool": tool, "args": {"command": "git push origin main"}}),
            )
            .expect("parse");
            assert_eq!(
                input.command.as_deref(),
                Some("git push origin main"),
                "{tool}"
            );
            assert!(input.paths.is_empty(), "{tool}");
        }
        for tool in ["read", "execute", "Shell"] {
            let input = parse(
                Event::Edit,
                &json!({"tool": tool, "args": {"command": "git push origin main"}}),
            )
            .expect("parse");
            assert_eq!(input.command, None, "{tool}");
        }
    }

    #[test]
    fn every_outcome_is_one_json_line() {
        for (o, key) in [
            (Outcome::Context("c".into()), "context"),
            (Outcome::Block("b".into()), "block"),
            (Outcome::Deny("d".into()), "deny"),
            (Outcome::Wake("w".into()), "wake"),
        ] {
            let got = render(Event::Start, &o);
            // Only `context` is start's; the rest keep their old line.
            assert_eq!(got.is_ok(), key == "context", "{key}");
            let r = got.unwrap_or_else(|u| u.legacy);
            assert_eq!(r.exit, 0);
            let v: Value = serde_json::from_str(r.stdout.trim()).expect("json");
            assert!(v[key].is_string(), "{v}");
        }
        assert_eq!(
            render(Event::Edit, &Outcome::Silent)
                .expect("rendered")
                .stdout,
            "{}\n"
        );
    }
}
