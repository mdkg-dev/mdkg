//! Read commands: `list`, `show`, `search`, and `validate`'s text.

use mdkg_format::Code;
use serde_json::Value;

use crate::output::{self, Report, ValidateData};

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("-")
}

/// A node's line in `list`, `search` and the graph views: its id (and the
/// 0.6.0 id it had, when migrated), then status/priority and title. A full id
/// is 41 columns, so the line holds only what a reader needs to fit 80: no
/// type column when the id already starts with it (a 0.7.0 id always does),
/// no path (`show` has it), and no placeholder for a field `--fields` left
/// out. JSON keeps every field.
///
/// Node text is the repository's own, maybe hostile, so control, format
/// and bidirectional characters are escaped: no title, path or field can
/// move the cursor, set the terminal's title, or plant a link or a
/// clipboard write (OSC 8, OSC 52).
pub(crate) fn card(v: &Value) -> String {
    let id = str_field(v, "id");
    let mut shown_id = match v.get("ws").and_then(Value::as_str) {
        Some(ws) => format!("{ws}:{id}"),
        None => id.to_string(),
    };
    if let Some(legacy) = v.get("legacy_id").and_then(Value::as_str) {
        shown_id = format!("{shown_id} ({legacy})");
    }
    let mut columns = vec![shown_id];
    if let Some(t) = v.get("type").and_then(Value::as_str)
        && !id.starts_with(&format!("{t}-"))
    {
        columns.push(t.to_string());
    }
    let status = v
        .get("status")
        .map(|s| s.as_str().unwrap_or("-").to_string());
    let priority = v
        .get("priority")
        .map(|p| p.as_i64().map_or("-".to_string(), |p| format!("p{p}")));
    match (status, priority) {
        (Some(s), Some(p)) => columns.push(format!("{s}/{p}")),
        (Some(one), None) | (None, Some(one)) => columns.push(one),
        (None, None) => {}
    }
    if let Some(title) = v.get("title") {
        columns.push(title.as_str().unwrap_or("-").to_string());
    }
    output::shown_path(&columns.join(" | "))
}

/// A pointer node's read in `search` and `show`: its origin, state,
/// whether the worktree's target is `HEAD`'s, and the commit, path and
/// digest read. Unescaped: the caller escapes it as it prints it.
pub(crate) fn pointer_line(read: &Value) -> String {
    let mut line = format!(
        "origin: {}, state: {}, worktree_dirty: {}",
        str_field(read, "origin"),
        str_field(read, "state"),
        read.get("worktree_dirty")
            .and_then(Value::as_bool)
            .unwrap_or_default()
    );
    for key in ["commit", "path", "digest"] {
        if let Some(v) = read.get(key).and_then(Value::as_str) {
            line.push_str(&format!(", {key}: {v}"));
        }
    }
    line
}

fn print_cards(count: usize, nodes: &[Value], empty_note: &str) {
    eprintln!("count: {count}");
    if nodes.is_empty() {
        eprintln!("note: {empty_note}");
    }
    for node in nodes {
        println!("{}", card(node));
    }
}

/// `list`, run by its registry handler ([`mdkg_api::records::list`]).
pub(crate) fn run_list(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::records::ListRequest, mdkg_api::records::ListData>(
        op,
        matches,
        global,
        |d| {
            print_cards(d.count, &d.nodes, "no nodes matched current filters");
        },
    )
}

/// The text form of `show`: the card, then every other field, then the body,
/// each escaped as [`card`] says, the body keeping its lines and tabs.
pub(crate) fn show_text(v: &Value) -> String {
    let mut lines = vec![card(v)];
    if let Some(path) = v.get("path").and_then(Value::as_str) {
        lines.push(output::shown_path(&format!("path: {path}")));
    }
    let skip = [
        "id",
        "legacy_id",
        "ws",
        "type",
        "title",
        "status",
        "priority",
        "path",
        "body",
    ];
    if let Some(map) = v.as_object() {
        for (key, value) in map {
            if skip.contains(&key.as_str()) {
                continue;
            }
            match value {
                Value::Array(items) => lines.push(output::shown_path(&format!(
                    "{key}: {}",
                    items
                        .iter()
                        .map(|i| i.as_str().unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))),
                Value::Object(inner) => {
                    for (k, val) in inner {
                        // A nested record, such as a lease, prints its
                        // fields under its name, escaped, never as JSON.
                        if val.as_object().is_some_and(|o| !o.is_empty()) {
                            let mut fields = crate::entry::field_lines("  ", val);
                            if key == "coordination"
                                && k == "lease"
                                && let Some(until) = fields.iter_mut().find(|line| {
                                    line.strip_prefix("  until: ").is_some_and(
                                        mdkg_api::view::LeaseBrief::is_session_held_deadline,
                                    )
                                })
                            {
                                *until = format!("  until: {}", crate::coord::NO_LEASE_TERM);
                            }
                            let nested =
                                std::iter::once(output::shown_path(&format!("{k}:"))).chain(fields);
                            // Coordination records escape every non-ASCII character, as below.
                            if key == "coordination" {
                                lines.extend(nested.map(|l| crate::output::shown(&l)));
                            } else {
                                lines.extend(nested);
                            }
                            continue;
                        }
                        let text = match val {
                            Value::Array(items) => items
                                .iter()
                                .map(|i| i.as_str().map_or(i.to_string(), String::from))
                                .collect::<Vec<_>>()
                                .join(", "),
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        // Leases and changesets are other actors' text,
                        // maybe from an older store: escape hidden characters.
                        let text = if key == "coordination" {
                            crate::output::shown(&text)
                        } else {
                            text
                        };
                        lines.push(output::shown_path(&format!("{k}: {text}")));
                    }
                }
                Value::String(s) => lines.push(output::shown_path(&format!("{key}: {s}"))),
                other => lines.push(output::shown_path(&format!("{key}: {other}"))),
            }
        }
    }
    if let Some(body) = v.get("body").and_then(Value::as_str) {
        lines.push(String::new());
        lines.push(output::shown_body(body));
    }
    lines.join("\n")
}

/// `show`, run by its registry handler ([`mdkg_api::records::show`]).
pub(crate) fn run_show(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::records::ShowRequest, mdkg_api::records::ShowData>(
        op,
        matches,
        global,
        |d| {
            // A pointer node's read is a field like the rest, before the
            // body, so no body text can stand in for it.
            let mut node = d.node.clone();
            if let (Some(map), Some(read)) = (node.as_object_mut(), &d.pointer_read) {
                let line = pointer_line(&serde_json::json!(read));
                map.insert("pointer_read".into(), Value::String(line));
            }
            println!("{}", show_text(&node));
        },
    )
}

/// How text-mode `validate` prints warnings. JSON always carries them all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warnings {
    None,
    /// Each code that occurs once in full; each code that repeats as one
    /// line with its count and first location.
    Summary,
    All,
}

/// The warning lines text-mode `validate` prints, in first-seen order of
/// their codes, and whether any code was summarised.
fn warning_lines(warnings: &[&mdkg_format::Diagnostic]) -> (Vec<String>, bool) {
    let mut by_code: Vec<(Code, Vec<&mdkg_format::Diagnostic>)> = Vec::new();
    for d in warnings {
        match by_code.iter_mut().find(|(c, _)| *c == d.code) {
            Some((_, list)) => list.push(d),
            None => by_code.push((d.code, vec![d])),
        }
    }
    let mut lines = Vec::new();
    let mut summarised = false;
    for (code, list) in by_code {
        let first = list[0];
        if list.len() == 1 {
            // As `eprint_diagnostic` prints it: location, message and hint
            // escaped.
            lines.extend(crate::output::diagnostic_lines(first));
            continue;
        }
        summarised = true;
        let at = first.location().map_or(String::new(), |loc| {
            format!(", first at {}", crate::output::shown_path(&loc))
        });
        lines.push(format!(
            "warning {}: {} warnings{at}",
            code.as_str(),
            list.len()
        ));
    }
    (lines, summarised)
}

/// Whether text `validate` prints a run notice: always, except a warning
/// under `--quiet`, which hides warnings only.
fn notice_shown(shown: Warnings, notice: &mdkg_format::Diagnostic) -> bool {
    shown != Warnings::None || notice.severity != mdkg_format::Severity::Warning
}

/// `validate`, through the registry's dispatcher
/// ([`mdkg_api::validate::validate`]), printing its text as `shown` says.
/// `--json` prints the envelope every interface answers.
pub(crate) fn run_moved_validate(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    shown: Warnings,
) -> u8 {
    let json = global.json;
    let report =
        crate::dispatch::checked_report::<mdkg_api::validate::ValidateRequest>(op, matches, global);
    if json {
        return output::emit("validate", true, report, |_| {});
    }
    print_validate(crate::dispatch::typed(op, report), shown)
}

/// Text `validate`: errors, then the run's notices, then warnings as
/// `shown` says, then the verdict.
fn print_validate(report: Report<ValidateData>, shown: Warnings) -> u8 {
    let code = report.exit_code();
    if let Some(baseline) = report.data.as_ref().and_then(|d| d.baseline.as_ref()) {
        println!(
            "{}",
            serde_json::to_string_pretty(baseline).expect("baseline JSON")
        );
        return code;
    }
    let is_warning = |d: &&mdkg_format::Diagnostic| d.severity == mdkg_format::Severity::Warning;
    for d in report.diagnostics.iter().filter(|d| !is_warning(d)) {
        output::eprint_diagnostic(d);
    }
    // The report holds the files' errors and warnings first (as many as its
    // data counts), then notices about this run, such as graph.no_code_base
    // when --changed-only has no code base: text prints each notice in full,
    // as JSON carries it. --quiet hides warnings only: an info notice, such
    // as a recovered write's one-time receipt, still prints.
    let counted = report
        .data
        .as_ref()
        .map_or(report.diagnostics.len(), |d| d.errors + d.warnings)
        .min(report.diagnostics.len());
    let (files, run) = report.diagnostics.split_at(counted);
    // The report's non-warning notices printed with its errors above.
    for notice in run.iter().filter(is_warning) {
        if notice_shown(shown, notice) {
            output::eprint_diagnostic(notice);
        }
    }
    for notice in output::take_notices() {
        if notice_shown(shown, &notice) {
            output::eprint_diagnostic(&notice);
        }
    }
    let warnings: Vec<&mdkg_format::Diagnostic> = files.iter().filter(is_warning).collect();
    match shown {
        Warnings::None => {}
        Warnings::All => warnings.iter().for_each(|d| output::eprint_diagnostic(d)),
        Warnings::Summary => {
            let (lines, summarised) = warning_lines(&warnings);
            for line in lines {
                eprintln!("{line}");
            }
            if summarised {
                eprintln!(
                    "note: run `{} validate --warnings` to list every warning",
                    crate::BIN
                );
            }
        }
    }
    match &report.data {
        Some(d) if d.ready.is_some() => print_ready(
            d,
            report
                .diagnostics
                .iter()
                .any(|d| d.code == Code::GoalScopeEmpty),
        ),
        Some(d) if d.errors == 0 => println!("validation ok"),
        Some(d) => eprintln!("validation failed with {} error(s)", d.errors),
        None => {}
    }
    code
}

/// Text `validate --ready`'s verdict: the count of ready scope tasks, or
/// the ones that aren't, each with its problems.
fn print_ready(d: &ValidateData, empty_scope: bool) {
    let Some(r) = &d.ready else { return };
    for t in &r.not_ready {
        eprintln!("not ready: {} ({})", t.id, t.problems.join(", "));
    }
    if r.not_ready.is_empty() && d.errors == 0 {
        println!(
            "ready: {} of {} open scope task(s) in {} ({} done)",
            r.ready, r.tasks, r.goal, r.done
        );
    } else if empty_scope {
        eprintln!("not ready: goal {} has an empty scope", r.goal);
    } else if r.tasks > 0 {
        eprintln!(
            "not ready: {} of {} open scope task(s) in {}",
            r.not_ready.len(),
            r.tasks,
            r.goal
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_format::Diagnostic;

    /// Text `show` (and `next`, which shares it) prints a lease's fields
    /// under its name, escaped, never as JSON (e2e N7).
    #[test]
    fn show_text_prints_a_lease_as_fields() {
        let v = serde_json::json!({
            "id": "task-1", "type": "task", "title": "T", "status": "todo",
            "coordination": {
                "lease": {"id": "lease-1", "owner": "al\u{1b}[2Jice", "until": "2026-11-03T14:55:05Z"},
                "state": "review",
            },
        });
        let text = show_text(&v);
        let lines: Vec<&str> = text.lines().collect();
        let at = lines.iter().position(|l| *l == "lease:").expect(&text);
        assert_eq!(lines[at + 1], "  id: lease-1", "{text}");
        assert!(
            lines[at + 2].starts_with("  owner: al\\u{1b}[2Jice"),
            "{text}"
        );
        assert!(lines.contains(&"state: review"), "{text}");
        assert!(lines.contains(&"  until: 2026-11-03T14:55:05Z"), "{text}");
        assert!(!text.contains("{\""), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");
        // A pending branch with an invisible joiner shows it escaped.
        let v = serde_json::json!({
            "id": "task-1", "type": "task", "title": "T", "status": "todo",
            "coordination": {"pending": {"branch": "main\u{34f}", "version": "v1"}},
        });
        let text = show_text(&v);
        assert!(text.contains("  branch: main\\u{34f}"), "{text}");
        assert!(!text.contains('\u{34f}'), "{text}");
    }

    #[test]
    fn show_text_labels_a_session_lease_without_a_term() {
        let until = mdkg_format::time::rfc3339(mdkg_coord::lease::HELD_BY_SESSION);
        let v = serde_json::json!({
            "id": "task-1", "type": "task", "title": "T", "status": "todo",
            "coordination": {"lease": {"id": "lease-1", "owner": "alice", "until": until}},
        });
        let text = show_text(&v);
        assert!(text.contains("  until: no term (session-held)"), "{text}");
        assert!(!text.contains(&until), "{text}");
    }

    #[test]
    fn repeated_warning_codes_collapse_to_one_line() {
        let w = |code, path: &str| {
            Diagnostic::warning(code, "m")
                .at(path, Some(2))
                .with_hint("h")
        };
        let list = [
            w(Code::NodeHeadingMissing, "a.md"),
            w(Code::SkillMirrorMissing, "s"),
            w(Code::NodeHeadingMissing, "b.md"),
        ];
        let refs: Vec<&Diagnostic> = list.iter().collect();
        let (lines, summarised) = warning_lines(&refs);
        assert!(summarised);
        assert_eq!(
            lines,
            [
                "warning node.heading_missing: 2 warnings, first at a.md:2",
                "s:2: warning skill.mirror_missing: m",
                "  hint: h",
            ]
        );
        let (lines, summarised) = warning_lines(&refs[1..2]);
        assert!(!summarised);
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn quiet_hides_warning_notices_only() {
        let warning = Diagnostic::warning(Code::GraphNoCodeBase, "w");
        let info = Diagnostic::new(Code::GraphIntents, mdkg_format::Severity::Info, "i");
        assert!(!notice_shown(Warnings::None, &warning));
        assert!(notice_shown(Warnings::None, &info));
        assert!(notice_shown(Warnings::Summary, &warning));
    }
}
