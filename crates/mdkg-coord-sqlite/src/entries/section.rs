//! The ledger section a node file carries: rendering it, and the node
//! text with and without it.

use super::reqs::truncate;
use super::{Entry, Kind};
use serde_json::Value;

/// A node file's text as the gate compares it and a settle records its
/// revision: without its `status` and
/// `updated` front-matter lines and the ledger writer's own `# Ledger`
/// section, the rest byte for byte.
///
/// The section is stripped only when it is unmistakably the writer's:
/// exactly one `# Ledger` line at column 0 outside every fence, it the
/// file's last level-one heading, and every line after it the writer's
/// grammar ([`writer_section`]). Otherwise nothing is stripped and the
/// whole text compares: a false difference only costs a review, never a
/// pass.
///
/// What's stripped is only ever that grammar, so the scan's reading of
/// fences and headings only keeps false differences down and can't hide
/// text: a misread fence, or a heading it misses, at worst strips
/// writer-grammar lines or keeps the section. HTML comments aren't
/// tracked at all: a `# Ledger` inside one counts, so the text compares
/// whole (every misread falls toward comparing more).
pub fn node_revision_text(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let front = front_matter_len(bytes);
    for l in bytes[..front].split_inclusive(|b| *b == b'\n') {
        let b = bare_line(l);
        if b.starts_with(b"status:") || b.starts_with(b"updated:") {
            continue;
        }
        out.extend_from_slice(l);
    }
    let body: Vec<&[u8]> = bytes[front..].split_inclusive(|b| *b == b'\n').collect();
    for l in &body[..writer_cut(&body)] {
        out.extend_from_slice(l);
    }
    out
}

/// The front matter's length in bytes: from a first `---` line to the
/// next, both included, or to the end when none closes it; 0 without one.
fn front_matter_len(bytes: &[u8]) -> usize {
    let mut lines = bytes.split_inclusive(|b| *b == b'\n');
    let Some(first) = lines.next() else {
        return 0;
    };
    if bare_line(first) != b"---" {
        return 0;
    }
    let mut n = first.len();
    for l in lines {
        n += l.len();
        if bare_line(l) == b"---" {
            break;
        }
    }
    n
}

/// The index among a body's lines of the writer's own `# Ledger` heading,
/// where [`node_revision_text`] cuts, else the number of lines.
fn writer_cut(body: &[&[u8]]) -> usize {
    let mut fence: Option<(u8, usize)> = None;
    let mut candidates = Vec::new();
    let mut last_heading = None;
    let mut paragraph = false;
    for (i, l) in body.iter().enumerate() {
        let b = bare_line(l);
        let trimmed = b.trim_ascii_start();
        let indent = b.len() - trimmed.len();
        if let Some((c, n)) = fence {
            // A fence closes only on a run of its own character at least
            // as long, with nothing after it but spaces.
            if let Some((d, m)) = fence_run(trimmed)
                && d == c
                && m >= n
                && trimmed[m..].iter().all(|b| *b == b' ' || *b == b'\t')
            {
                fence = None;
            }
            paragraph = false;
            continue;
        }
        if indent <= 3
            && let Some(run) = fence_run(trimmed)
        {
            fence = Some(run);
            paragraph = false;
            continue;
        }
        let atx = indent <= 3
            && trimmed.first() == Some(&b'#')
            && matches!(trimmed.get(1), None | Some(b' ' | b'\t'));
        let setext = paragraph
            && indent <= 3
            && !trimmed.is_empty()
            && trimmed.trim_ascii_end().iter().all(|b| *b == b'=');
        if atx || setext {
            last_heading = Some(i);
        }
        if b == b"# Ledger" {
            candidates.push(i);
        }
        paragraph = !atx && !trimmed.is_empty();
    }
    match candidates.as_slice() {
        [one] if last_heading == Some(*one) && writer_section(&body[*one + 1..]) => *one,
        _ => body.len(),
    }
}

/// Whether the lines after a final `# Ledger` heading are the ledger writer's
/// own rendering, and nothing else: blank lines, then
/// `<!-- mdkg:ledger begin upto=<n> -->`, entry lines,
/// `<!-- mdkg:ledger end -->`, and blank lines to the end. An entry line is
/// `- <id> <rest>` for a question, decision, finding, issue or round (`Q`,
/// `D`, `F`, `I`, `V` and a number), `- R<n>
/// <state>` with an optional `@<sha>`, ` by <actor>` and `: <reason>`, or
/// `- … <n> more: <rest>`; none holds a comment marker. Anything else, an
/// appended requirement line included, keeps the section in the
/// comparison, which can only cost a review.
fn writer_section(lines: &[&[u8]]) -> bool {
    let text: Vec<&str> = match lines
        .iter()
        .map(|l| std::str::from_utf8(bare_line(l)))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(t) => t,
        Err(_) => return false,
    };
    let mut rest = text.iter().copied().skip_while(|l| l.trim().is_empty());
    let Some(begin) = rest.next() else {
        return false;
    };
    let upto = begin
        .strip_prefix("<!-- mdkg:ledger begin upto=")
        .and_then(|r| r.strip_suffix(" -->"));
    if !upto
        .is_some_and(|n| !n.is_empty() && n.len() <= 20 && n.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let number = |s: &str| {
        !s.is_empty()
            && s.len() <= 9
            && !s.starts_with('0')
            && s.bytes().all(|b| b.is_ascii_digit())
    };
    let entry = |l: &str| -> bool {
        if l.len() > 240 || l.contains("<!--") || l.contains("-->") {
            return false;
        }
        let Some(line) = l.strip_prefix("- ") else {
            return false;
        };
        if let Some(more) = line.strip_prefix("… ") {
            return more
                .split_once(" more: ")
                .is_some_and(|(n, _)| n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty());
        }
        let (id, after) = line.split_once(' ').unwrap_or((line, ""));
        let (letter, n) = id.split_at_checked(1).unwrap_or(("", ""));
        if !number(n) {
            return false;
        }
        match letter {
            "Q" | "D" | "F" | "I" | "V" => !after.is_empty(),
            "R" => {
                let state = after.split(['@', ' ', ':']).next().unwrap_or_default();
                matches!(state, "unverified" | "met" | "unmet" | "waived")
            }
            _ => false,
        }
    };
    let mut ended = false;
    for l in rest {
        if l.trim().is_empty() {
            continue;
        }
        if ended {
            return false;
        }
        if l == "<!-- mdkg:ledger end -->" {
            ended = true;
        } else if !entry(l) {
            return false;
        }
    }
    ended
}

/// A `# Ledger` line's cap, in bytes.
pub const LEDGER_LINE_MAX: usize = 240;

/// The `# Ledger` section's cap, in bytes, heading and markers included.
pub const LEDGER_SECTION_MAX: usize = 16 * 1024;

/// Who moved an entry into its current state, and the note that came
/// with it (a residual's or a waiver's reason), for its `# Ledger` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerBy {
    pub by: String,
    pub note: Option<String>,
}

/// The ledger writer's `# Ledger` section, exactly the grammar the
/// strip takes ([`writer_section`]): the heading, a blank line, the begin
/// marker with `upto`, one line per entry and per requirement, ordered by
/// kind letter and number, and the end marker. `requirements` are the
/// node's `# Requirements` ids; one without an entry reads `unverified`.
///
/// Titles, actors, paths and notes are untrusted: control characters,
/// newlines and comment markers are stripped, each line is cut to
/// [`LEDGER_LINE_MAX`] bytes, and the section to [`LEDGER_SECTION_MAX`],
/// ending in `- … <n> more: mdkg entry list <node>`. A line that wouldn't
/// be in the grammar (an id the store never allocates) is left out.
pub fn render_ledger_section(
    node_id: &str,
    upto: u64,
    entries: &[Entry],
    by: &std::collections::HashMap<String, LedgerBy>,
    requirements: &[String],
) -> String {
    render_section(node_id, upto, entries, by, requirements, |_| None)
}

pub(super) fn render_section(
    node_id: &str,
    upto: u64,
    entries: &[Entry],
    by: &std::collections::HashMap<String, LedgerBy>,
    requirements: &[String],
    historical: impl Fn(&Entry) -> Option<&'static str>,
) -> String {
    let mut lines: Vec<(char, u64, String)> = Vec::new();
    let number = |id: &str| -> Option<(char, u64)> {
        let letter = id.chars().next()?;
        let n = &id[letter.len_utf8()..];
        let ok = !n.is_empty()
            && n.len() <= 9
            && !n.starts_with('0')
            && n.bytes().all(|b| b.is_ascii_digit());
        Some((letter, n.parse().ok().filter(|_| ok)?))
    };
    let sha12 = |s: &str| ledger_text(&truncate(s, 12));
    for e in entries {
        let Some((letter, n)) = number(&e.id) else {
            continue;
        };
        if letter != e.kind.letter() {
            continue;
        }
        let who = by.get(&e.id);
        let mut line = format!("- {}", e.id);
        if e.kind == Kind::Req {
            if !matches!(e.state.as_str(), "unverified" | "met" | "unmet" | "waived") {
                continue;
            }
            let status = historical(e);
            if status == Some("stale") {
                line.push_str(" unverified (stale");
            }
            line.push(' ');
            line.push_str(&e.state);
            if e.state == "met"
                && let Some(sha) = e.verified_sha()
            {
                line.push('@');
                line.push_str(&sha12(sha));
            }
            if let Some(status) = status {
                if status == "retired" {
                    line.push_str(" (retired");
                }
                line.push(' ');
                line.push_str(&ledger_text(e.requirement_digest().unwrap_or("unbound")));
                line.push(')');
            }
        } else {
            if let Some(s) = e.severity.as_deref().filter(|s| !s.is_empty()) {
                line.push(' ');
                line.push_str(&ledger_text(s));
            }
            line.push(' ');
            line.push_str(&ledger_text(&e.state));
            if let Some(sha) = e.verified_sha().or_else(|| e.fix_sha()) {
                line.push('@');
                line.push_str(&sha12(sha));
            }
        }
        // A verification names its verifier, a re-verify's included.
        let verifier = e
            .data
            .get("verified")
            .and_then(|v| v.get("by"))
            .and_then(Value::as_str)
            .filter(|_| matches!(e.state.as_str(), "verified" | "met"));
        if let Some(name) = verifier
            .or_else(|| who.map(|w| w.by.as_str()))
            .filter(|n| !n.is_empty())
        {
            line.push_str(" by ");
            line.push_str(&ledger_text(name));
        }
        let reason = who
            .and_then(|w| w.note.as_deref())
            .filter(|_| matches!(e.state.as_str(), "residual" | "waived"));
        if e.kind == Kind::Req {
            if let Some(r) = reason {
                line.push_str(": ");
                line.push_str(&ledger_text(r));
            }
        } else {
            line.push_str(": ");
            line.push_str(&ledger_text(&e.title));
            let place = match (e.kind, e.data.get("anchor"), e.range()) {
                (Kind::Review, _, Some((base, head))) => {
                    Some(format!("{}..{}", sha12(&base), sha12(&head)))
                }
                (_, Some(a), _) => a.get("path").and_then(Value::as_str).map(|p| {
                    match a.get("line").and_then(Value::as_u64) {
                        Some(l) => format!("{}:{l}", ledger_text(p)),
                        None => ledger_text(p),
                    }
                }),
                _ => None,
            };
            if let Some(p) = place {
                line.push_str(&format!(" ({p})"));
            }
            if let Some(r) = reason {
                line.push_str("; reason: ");
                line.push_str(&ledger_text(r));
            }
        }
        lines.push((letter, n, truncate(&line, LEDGER_LINE_MAX)));
    }
    for id in requirements {
        let Some((letter, n)) = number(id) else {
            continue;
        };
        if letter == 'R' && !entries.iter().any(|e| e.kind == Kind::Req && e.id == *id) {
            lines.push((letter, n, format!("- {id} unverified")));
        }
    }
    lines.sort_by_key(|l| (l.0, l.1));
    lines.dedup_by(|a, b| (a.0, a.1) == (b.0, b.1));
    let begin = format!("# Ledger\n\n<!-- mdkg:ledger begin upto={upto} -->\n");
    let end = "<!-- mdkg:ledger end -->\n";
    let more = |n: usize| {
        truncate(
            &format!("- … {n} more: mdkg entry list {}", ledger_text(node_id)),
            LEDGER_LINE_MAX,
        )
    };
    let mut out = begin;
    // Room kept for the end marker and the longest `more` line.
    let room = LEDGER_SECTION_MAX - end.len() - LEDGER_LINE_MAX - 1;
    let total = lines.len();
    for (i, (_, _, line)) in lines.into_iter().enumerate() {
        if out.len() + line.len() + 1 > room {
            out.push_str(&more(total - i));
            out.push('\n');
            break;
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(end);
    out
}

/// Untrusted text for a `# Ledger` line: no control characters (newlines
/// included) and no comment markers, removed until none is left.
fn ledger_text(s: &str) -> String {
    let mut t: String = s.chars().filter(|c| !c.is_control()).collect();
    loop {
        let next = t.replace("<!--", "").replace("-->", "");
        if next == t {
            return t;
        }
        t = next;
    }
}

/// The node file `bytes` with the writer's `# Ledger` section, `section`
/// ([`render_ledger_section`]), at its end: a section of the writer's own
/// is replaced whole, else the section is appended after the last line.
/// `None` when the result wouldn't strip back to `bytes`'s text
/// ([`node_revision_text`]), as with an unclosed fence, another `# Ledger`
/// heading or no final newline: the section is display only, so then none
/// is written, and `done`'s own write can never fail its gate. The
/// section takes the file's line ending, from its first line, so a CRLF
/// file stays CRLF.
pub fn with_ledger_section(bytes: &[u8], section: &str) -> Option<Vec<u8>> {
    let front = front_matter_len(bytes);
    let body: Vec<&[u8]> = bytes[front..].split_inclusive(|b| *b == b'\n').collect();
    let kept = front
        + body[..writer_cut(&body)]
            .iter()
            .map(|l| l.len())
            .sum::<usize>();
    let mut out = bytes[..kept].to_vec();
    if !out.is_empty() && !out.ends_with(b"\n") {
        return None;
    }
    let crlf = bytes
        .split_inclusive(|b| *b == b'\n')
        .next()
        .is_some_and(|l| l.ends_with(b"\r\n"));
    if crlf {
        out.extend_from_slice(section.replace('\n', "\r\n").as_bytes());
    } else {
        out.extend_from_slice(section.as_bytes());
    }
    (node_revision_text(&out) == node_revision_text(bytes)).then_some(out)
}

/// The node file `bytes` without the writer's own `# Ledger` section, or
/// `None` when it has none: for a `done` that can't write a new section, so
/// an out-of-date one never stays in the body. It strips back to the same
/// text by construction, and that's checked.
pub fn without_ledger_section(bytes: &[u8]) -> Option<Vec<u8>> {
    let front = front_matter_len(bytes);
    let body: Vec<&[u8]> = bytes[front..].split_inclusive(|b| *b == b'\n').collect();
    let cut = writer_cut(&body);
    if cut == body.len() {
        return None;
    }
    let kept = front + body[..cut].iter().map(|l| l.len()).sum::<usize>();
    let out = bytes[..kept].to_vec();
    (node_revision_text(&out) == node_revision_text(bytes)).then_some(out)
}

/// A line without its line ending.
fn bare_line(l: &[u8]) -> &[u8] {
    let mut end = l.len();
    while end > 0 && matches!(l[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    &l[..end]
}

/// A fence's opening run, three or more backticks or tildes: its
/// character and length.
fn fence_run(t: &[u8]) -> Option<(u8, usize)> {
    let c = *t.first()?;
    if c != b'`' && c != b'~' {
        return None;
    }
    let n = t.iter().take_while(|b| **b == c).count();
    (n >= 3).then_some((c, n))
}
