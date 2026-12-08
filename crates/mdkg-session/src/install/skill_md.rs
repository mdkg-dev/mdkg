//! A skill's SKILL.md as each harness reads it.
//!
//! The canonical skill in `.mdkg/skills/<name>/SKILL.md` says what it means
//! once, in mdkg's frontmatter grammar; each mirror gets that file in its
//! harness's own words:
//!
//! - `invocation: explicit` (the default is `auto`) becomes Claude's
//!   `disable-model-invocation: true` in `.claude/skills`. Codex and
//!   OpenCode have no such key, so in `.agents/skills` it's a documented
//!   no-op: the line is left out.
//! - `x-claude.<field>`, `x-codex.<field>` and `x-opencode.<field>` reach
//!   only their own harness's mirror, as `<field>` with each `_` written
//!   `-` (`x-claude.allowed_tools` becomes `allowed-tools`). A harness key
//!   with more than one field isn't projected anywhere.
//! - A mirror never gets a key twice: a key kept as written stands, and
//!   of two harness keys that write one key, the first in the file is
//!   written. When `invocation` and `x-claude.disable_model_invocation`
//!   are both set, either one saying explicit makes Claude's mirror
//!   explicit. `skills validate` refuses both cases ([`conflicts`]).
//! - A hyphenated Agent Skills key (`disable-model-invocation`,
//!   `allowed-tools`) is read as its canonical form: the first as
//!   `invocation`, any other as `x-claude.<field>`, so it lands in Claude's
//!   mirror as written.
//!
//! `.claude/skills` is Claude's mirror and `.agents/skills` is Codex's and
//! OpenCode's. When one mirror folder is a link to the other, the joined
//! mirror's one SKILL.md carries every harness's keys. Everything else in
//! the file, the body included, is kept byte for byte, and a file with
//! nothing to project mirrors unchanged.
//!
//! A mirrored file keeps its exec bit only when the skill's `scripts`
//! list declares it (`scripts: [scripts/check.sh]`).
//!
//! A body line `<!-- mdkg:include <node>#<section> -->` (outside a code
//! fence) is an include: every mirror gets, in its place, that section of
//! the node as the graph has it when the mirrors are written ([`fill`]),
//! and the canonical skill keeps the marker. A rule is then stated once,
//! in its node, and a skill quotes it without a copy that drifts. The node
//! is an id or a unique id prefix of a node with no status or an
//! `accepted` one; the section is a heading's text. A marker that doesn't
//! resolve stays as written, and `skills validate` reports it.

#[path = "skill_md_yaml.rs"]
pub mod yaml;

use std::path::{Path, PathBuf};

use mdkg_format::frontmatter::Lexical;

use crate::Harness;

/// The harnesses whose keys a projection carries, each with its prefix.
const HARNESS_KEYS: [(Harness, &str); 3] = [
    (Harness::Claude, "x-claude."),
    (Harness::Codex, "x-codex."),
    (Harness::OpenCode, "x-opencode."),
];

/// Whether a line is a frontmatter delimiter, by the frontmatter parser's
/// own rule: `---` with any whitespace around it.
fn delimiter(line: &str) -> bool {
    Lexical::Js.trim(line.trim_end_matches(['\r', '\n'])) == "---"
}

/// The frontmatter lines of `text`, each with its line break, and where
/// the closing `---` line starts: `None` when the file has no frontmatter.
/// Indented `---` lines inside a literal or folded YAML block scalar never
/// terminate the frontmatter early.
fn header(text: &str) -> Option<(Vec<&str>, usize)> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next()?;
    if !delimiter(first) {
        return None;
    }
    let mut at = first.len();
    let mut out = Vec::new();
    let mut in_block_scalar = false;
    let mut block_indent: Option<usize> = None;
    for line in lines {
        let body = line.trim_end_matches(['\r', '\n']);
        if in_block_scalar {
            if body.trim_matches([' ', '\t']).is_empty() {
                at += line.len();
                out.push(line);
                continue;
            }
            if body.starts_with(' ') {
                let spaces = body.bytes().take_while(|&b| b == b' ').count();
                if block_indent.is_some_and(|ind| spaces < ind) && body[spaces..].starts_with('#') {
                    in_block_scalar = false;
                    block_indent = None;
                } else {
                    block_indent.get_or_insert(spaces);
                    at += line.len();
                    out.push(line);
                    continue;
                }
            } else {
                in_block_scalar = false;
                block_indent = None;
            }
        }
        if delimiter(line) {
            return Some((out, at));
        }
        if let Some((_, value, _)) = split(line)
            && let Some(explicit_indent) = yaml::block_scalar_indent(value)
        {
            in_block_scalar = true;
            block_indent = explicit_indent;
        }
        at += line.len();
        out.push(line);
    }
    None
}

/// Exclusive end index of the frontmatter field starting at `lines[start]`
/// (including any continuation lines of a block scalar, column-0 or indented
/// block sequence, or indented block mapping owned by that key).
fn field_end(lines: &[&str], start: usize) -> usize {
    let Some((_, value, _)) = split(lines[start]) else {
        return start + 1;
    };
    if let Some(explicit_indent) = yaml::block_scalar_indent(value) {
        let mut end = start + 1;
        let mut indent = explicit_indent;
        while end < lines.len() {
            let body = lines[end].trim_end_matches(['\r', '\n']);
            if body.trim_matches([' ', '\t']).is_empty() {
                end += 1;
                continue;
            }
            if !body.starts_with(' ') {
                break;
            }
            let spaces = body.bytes().take_while(|&b| b == b' ').count();
            if indent.is_some_and(|ind| spaces < ind) && body[spaces..].starts_with('#') {
                break;
            }
            indent.get_or_insert(spaces);
            end += 1;
        }
        return end;
    }
    if yaml::strip_line_comment(value).is_empty() {
        // Mirror `consume_block_sequence`: probe past blank/comment lines for
        // a block sequence (including column-0 `- item` lists) and consume all
        // items at that sequence indent plus any intervening blank/comment
        // lines, leaving trailing blank/comment lines before the next key alone.
        let mut probe = start + 1;
        while probe < lines.len() {
            let body = lines[probe].trim_end_matches(['\r', '\n']);
            let t = body.trim_matches([' ', '\t']);
            if t.is_empty() || t.starts_with('#') {
                probe += 1;
            } else {
                break;
            }
        }
        if let Some((seq_indent, _)) = lines
            .get(probe)
            .and_then(|l| yaml::block_seq_item(l.trim_end_matches(['\r', '\n'])))
        {
            let mut cur = probe;
            let mut last_content = start + 1;
            while cur < lines.len() {
                let body = lines[cur].trim_end_matches(['\r', '\n']);
                let t = body.trim_matches([' ', '\t']);
                if t.is_empty() || t.starts_with('#') {
                    cur += 1;
                    continue;
                }
                match yaml::block_seq_item(body) {
                    Some((indent, _)) if indent == seq_indent => {
                        cur += 1;
                        last_content = cur;
                    }
                    _ => break,
                }
            }
            return last_content;
        }
        // Otherwise consume indented block mapping/continuation lines, keeping
        // `#` comments and blanks between indented lines with the field while
        // leaving trailing comments/blanks before the next key untouched.
        let mut end = start + 1;
        let mut last_content = start + 1;
        while end < lines.len() {
            let body = lines[end].trim_end_matches(['\r', '\n']);
            let t = body.trim_matches([' ', '\t']);
            if t.is_empty() || t.starts_with('#') {
                end += 1;
                continue;
            }
            if !body.starts_with([' ', '\t']) {
                break;
            }
            end += 1;
            last_content = end;
        }
        return last_content;
    }
    start + 1
}

/// A top-level frontmatter line's key, value and line break. Indented lines
/// (such as block scalar content or mistyped top-level keys) and lines without
/// YAML whitespace after `:` are left untouched so `canonical` never rewrites
/// or masks them.
fn split(line: &str) -> Option<(&str, &str, &str)> {
    let body = line.trim_end_matches(['\r', '\n']);
    if body.starts_with([' ', '\t']) {
        return None;
    }
    let eol = &line[body.len()..];
    let colon = body.find(':')?;
    let after = &body[colon + 1..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    Some((
        body[..colon].trim_end_matches([' ', '\t']),
        after.trim(),
        eol,
    ))
}

/// A hyphenated Agent Skills key: lowercase words joined by `-`, never an
/// mdkg extension key.
fn hyphenated(key: &str) -> bool {
    !key.starts_with("x-")
        && key.contains('-')
        && key.starts_with(|c: char| c.is_ascii_lowercase())
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !key.contains("--")
        && !key.ends_with('-')
}

/// What a hyphenated key and its value read as.
fn translate(key: &str, value: &str) -> (String, String) {
    match (key, decoded_value(value).as_str()) {
        ("disable-model-invocation", "true") => ("invocation".into(), "explicit".into()),
        ("disable-model-invocation", "false") => ("invocation".into(), "auto".into()),
        _ => (format!("x-claude.{}", key.replace('-', "_")), value.into()),
    }
}

/// A hyphenated key as the reader took it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Translated {
    /// The key as written.
    pub from: String,
    /// The key it reads as.
    pub to: String,
    /// The file also sets `to`, so this line is left out rather than read
    /// as a second `to`.
    pub dropped: bool,
}

/// A SKILL.md's text with each hyphenated Agent Skills key read as its
/// canonical form, and what each one became. Text with no such key comes
/// back as written. A translation never makes a key the file already has:
/// `disable-model-invocation` beside `invocation` reads as Claude's own
/// `x-claude.disable_model_invocation`, and a key whose form the file
/// already sets is left out.
pub fn canonical(text: &str) -> (String, Vec<Translated>) {
    let Some((lines, _)) = header(text) else {
        return (text.to_string(), Vec::new());
    };
    let mut keys: std::collections::HashSet<String> = lines
        .iter()
        .filter_map(|l| split(l))
        .map(|(k, _, _)| k.to_string())
        .collect();
    let mut renamed = Vec::new();
    let mut out = String::with_capacity(text.len());
    let first = text.split_inclusive('\n').next().unwrap_or_default();
    out.push_str(first);
    let mut i = 0;
    while i < lines.len() {
        let end = field_end(&lines, i);
        match split(lines[i]) {
            Some((key, value, eol)) if hyphenated(key) => {
                let (mut to, mut read) = translate(key, value);
                if to == "invocation" && keys.contains("invocation") {
                    to = CLAUDE_INVOCATION.to_string();
                    read = value.to_string();
                }
                let dropped = !keys.insert(to.clone());
                if !dropped {
                    if read.is_empty() {
                        out.push_str(&format!("{to}:{eol}"));
                    } else {
                        out.push_str(&format!("{to}: {read}{eol}"));
                    }
                    for cont in &lines[i + 1..end] {
                        out.push_str(cont);
                    }
                }
                renamed.push(Translated {
                    from: key.to_string(),
                    to,
                    dropped,
                });
            }
            _ => {
                for l in &lines[i..end] {
                    out.push_str(l);
                }
            }
        }
        i = end;
    }
    let rest = first.len() + lines.iter().map(|l| l.len()).sum::<usize>();
    out.push_str(&text[rest..]);
    if renamed.is_empty() {
        return (text.to_string(), renamed);
    }
    (out, renamed)
}

/// Whether a key is one a mirror carries for some harness: an
/// `x-<harness>.<field>` key with one field.
pub fn projected_key(key: &str) -> bool {
    HARNESS_KEYS
        .iter()
        .any(|(_, prefix)| key.strip_prefix(prefix).is_some_and(|f| !f.contains('.')))
}

/// Whether a key names a harness (`x-claude.`, `x-codex.`, `x-opencode.`).
pub fn harness_key(key: &str) -> bool {
    HARNESS_KEYS.iter().any(|(_, p)| key.starts_with(p))
}

/// Claude's own key for `invocation`, as an `x-claude` key.
const CLAUDE_INVOCATION: &str = "x-claude.disable_model_invocation";

/// A value without one pair of matching quotes around it, so `"true"`
/// and `'true'` read as `true`.
fn bare(value: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = value.strip_prefix(q).and_then(|v| v.strip_suffix(q)) {
            return inner;
        }
    }
    value
}

/// Decodes a YAML frontmatter scalar (stripping inline comments and quotes),
/// falling back to stripping one pair of outer quotes if the scalar isn't
/// valid YAML.
fn decoded_value(value: &str) -> String {
    yaml::decode_scalar(value).unwrap_or_else(|_| bare(value).to_string())
}

/// Decoded scalar value of `key` from parsed frontmatter when available (which
/// also handles multi-line folded/literal block scalars), falling back to
/// decoding the raw single-line value.
fn resolved_field_value(
    parsed: Option<&yaml::ParsedSkill>,
    raw: Option<&str>,
    key: &str,
) -> Option<String> {
    if let Some(v) = parsed.and_then(|p| p.get(key)) {
        match v {
            yaml::SkillValue::String(s) => return Some(s.clone()),
            yaml::SkillValue::Bool(b) => return Some(b.to_string()),
            _ => {}
        }
    }
    raw.map(decoded_value)
}

/// What one frontmatter line becomes in a mirror.
enum Line {
    /// Not projected: kept as written.
    Keep,
    /// Projected away: this mirror gets nothing for it.
    Drop,
    /// Projected: this mirror gets `key: value`.
    Write(String, String),
}

/// What each frontmatter line becomes in the mirror for `harnesses`, in
/// order. A projected key never
/// repeats a key the mirror already has: a key kept as written comes
/// first, then the first projected key in file order. `invocation:
/// explicit` always wins over Claude's own key, and either one saying
/// explicit makes Claude's mirror explicit. Multi-line block scalars and
/// block sequences inherit their owning key's projection decision as a whole.
fn plan(lines: &[&str], parsed: Option<&yaml::ParsedSkill>, harnesses: &[Harness]) -> Vec<Line> {
    let has = |h: Harness| harnesses.contains(&h);
    let fields: Vec<Option<(&str, &str, &str)>> = lines.iter().map(|l| split(l)).collect();
    let value_of = |want: &str| {
        fields
            .iter()
            .flatten()
            .find(|(k, _, _)| *k == want)
            .map(|(_, v, _)| *v)
    };
    let invocation = resolved_field_value(parsed, value_of("invocation"), "invocation");
    let claude_own = resolved_field_value(parsed, value_of(CLAUDE_INVOCATION), CLAUDE_INVOCATION);
    let explicit =
        invocation.as_deref() == Some("explicit") || claude_own.as_deref() == Some("true");
    let kept: std::collections::HashSet<&str> = fields
        .iter()
        .flatten()
        .map(|(k, _, _)| *k)
        .filter(|k| *k != "invocation" && !harness_key(k))
        .collect();
    let mut written: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0;
    while i < lines.len() {
        let end = field_end(lines, i);
        let Some((key, value, _)) = fields[i] else {
            out.push(Line::Keep);
            i += 1;
            continue;
        };
        if key == "invocation" || key == CLAUDE_INVOCATION {
            // One line for both, where the first of them was, and only in
            // Claude's mirror: true when either says explicit, Claude's own
            // value when there's no `invocation`, else none (auto).
            let to = "disable-model-invocation";
            let projected = if explicit {
                Some("true")
            } else if invocation.is_none() {
                Some(value)
            } else {
                None
            };
            let keep_cont = matches!(
                projected,
                Some(v) if !explicit && yaml::is_block_scalar_header(v) && has(Harness::Claude)
            );
            match projected {
                Some(v) if has(Harness::Claude) && written.insert(to.to_string()) => {
                    out.push(Line::Write(to.into(), v.into()));
                    for _ in i + 1..end {
                        out.push(if keep_cont { Line::Keep } else { Line::Drop });
                    }
                }
                _ => {
                    for _ in i..end {
                        out.push(Line::Drop);
                    }
                }
            }
            i = end;
            continue;
        }
        let Some((h, f)) = HARNESS_KEYS
            .iter()
            .find_map(|(h, p)| key.strip_prefix(p).map(|f| (*h, f)))
        else {
            for _ in i..end {
                out.push(Line::Keep);
            }
            i = end;
            continue;
        };
        let to = f.replace('_', "-");
        if has(h) && !f.contains('.') && !kept.contains(to.as_str()) && written.insert(to.clone()) {
            out.push(Line::Write(to, value.into()));
            for _ in i + 1..end {
                out.push(Line::Keep);
            }
        } else {
            for _ in i..end {
                out.push(Line::Drop);
            }
        }
        i = end;
    }
    out
}

/// SKILL.md's bytes as the mirror for `harnesses` gets them. Bytes that
/// aren't UTF-8 text with a frontmatter, or that have nothing to project,
/// come back unchanged.
pub fn project(bytes: &[u8], harnesses: &[Harness]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return bytes.to_vec();
    };
    let (text, _) = canonical(text);
    let Some((lines, close)) = header(&text) else {
        return bytes.to_vec();
    };
    let parsed = yaml::parse_frontmatter(&text).ok();
    let mut changed = false;
    let first = text.split_inclusive('\n').next().unwrap_or_default();
    let mut out = String::with_capacity(text.len());
    out.push_str(first);
    for (line, what) in lines.iter().zip(plan(&lines, parsed.as_ref(), harnesses)) {
        match what {
            Line::Keep => out.push_str(line),
            Line::Drop => changed = true,
            Line::Write(key, value) => {
                changed = true;
                let eol = split(line).map_or("\n", |(_, _, eol)| eol);
                if value.is_empty() {
                    out.push_str(&format!("{key}:{eol}"));
                } else {
                    out.push_str(&format!("{key}: {value}{eol}"));
                }
            }
        }
    }
    if !changed && text.as_bytes() == bytes {
        return bytes.to_vec();
    }
    out.push_str(&text[close..]);
    out.into_bytes()
}

/// What makes a SKILL.md's projection ambiguous, one message each:
/// `invocation` and Claude's own key disagreeing, and two keys the mirror
/// for any of `mirrors` (each a set of harnesses) would write as one key.
/// The projection settles both (explicit wins, the first key is written),
/// but `skills validate` refuses them so the author chooses.
pub fn conflicts(text: &str, mirrors: &[Vec<Harness>]) -> Vec<String> {
    let (text, _) = canonical(text);
    let Some((lines, _)) = header(&text) else {
        return Vec::new();
    };
    let fields: Vec<(&str, &str)> = lines
        .iter()
        .filter_map(|l| split(l))
        .map(|(k, v, _)| (k, v))
        .collect();
    let parsed = yaml::parse_frontmatter(&text).ok();
    let mut out = Vec::new();
    let value_of = |want: &str| fields.iter().find(|(k, _)| *k == want).map(|(_, v)| *v);
    let inv_decoded = resolved_field_value(parsed.as_ref(), value_of("invocation"), "invocation");
    let own_decoded = resolved_field_value(
        parsed.as_ref(),
        value_of(CLAUDE_INVOCATION),
        CLAUDE_INVOCATION,
    );
    if let Some(own) = own_decoded.as_deref()
        && !matches!(own, "true" | "false")
    {
        out.push(format!("`{CLAUDE_INVOCATION}` must be true or false"));
    }
    if let (Some(inv), Some(own)) = (inv_decoded.as_deref(), own_decoded.as_deref())
        && (inv == "explicit") != (own == "true")
    {
        out.push(format!(
            "`invocation: {}` and `{CLAUDE_INVOCATION}: {}` disagree",
            value_of("invocation").unwrap_or(inv),
            value_of(CLAUDE_INVOCATION).unwrap_or(own)
        ));
    }
    for harnesses in mirrors {
        // Each key this mirror has, and the source keys that write it.
        let mut by: Vec<(String, Vec<&str>)> = Vec::new();
        for &(key, _) in &fields {
            if key == "invocation" || key == CLAUDE_INVOCATION {
                continue;
            }
            let to = match HARNESS_KEYS
                .iter()
                .find_map(|(h, p)| key.strip_prefix(p).map(|f| (*h, f)))
            {
                Some((h, f)) if harnesses.contains(&h) && !f.contains('.') => f.replace('_', "-"),
                Some(_) => continue,
                None => key.to_string(),
            };
            match by.iter_mut().find(|(k, _)| *k == to) {
                Some((_, from)) => from.push(key),
                None => by.push((to, vec![key])),
            }
        }
        for (to, from) in by.into_iter().filter(|(_, f)| f.len() > 1) {
            let names: Vec<String> = from.iter().map(|k| format!("`{k}`")).collect();
            let message = format!("{} all write `{to}` in one mirror", names.join(", "));
            let message = if from.len() == 2 {
                message.replace(" all write", " both write")
            } else {
                message
            };
            if !out.contains(&message) {
                out.push(message);
            }
        }
    }
    out
}

/// Where the skills a mirror is written from come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// This repository's own `.mdkg/skills`: its files in the checkout,
    /// the settle branch's commit of them, or its graph ref's copy.
    Own,
    /// Skills from another repository or graph.
    Other,
}

/// The files a SKILL.md's `scripts` list declares, relative to the skill,
/// with `/` between folders. Only a list declares: a single value isn't
/// one (`skills validate` refuses it), so it declares nothing.
pub fn declared_scripts(bytes: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let (text, _) = canonical(text);
    let Ok(parsed) = yaml::parse_frontmatter_lenient(&text) else {
        return Vec::new();
    };
    let items = match parsed.get("scripts") {
        Some(yaml::SkillValue::List(items)) => items,
        _ => return Vec::new(),
    };
    items
        .iter()
        .map(|s| s.trim().trim_start_matches("./").to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A mirrored file's mode. A file of this repository's own skills keeps
/// the canonical file's mode, exec bits included, so a sync over mirrors
/// that match their sources leaves `git status` clean. A file of skills
/// from elsewhere ([`Origin::Other`]) loses its exec bits unless the
/// skill's `scripts` list (`declared`) names it. `None` (no mode to read)
/// stays `None`.
pub fn mirrored_mode(
    mode: Option<u32>,
    file: &Path,
    declared: &[String],
    origin: Origin,
) -> Option<u32> {
    let name: Vec<String> = file
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if origin == Origin::Own || declared.contains(&name.join("/")) {
        mode
    } else {
        mode.map(|m| m & !0o111)
    }
}

/// The harnesses that read the mirror `mirror` (relative to `root`):
/// Claude's `.claude/skills`, Codex's and OpenCode's `.agents/skills`, and
/// every harness when the two are one folder joined by a link (or for a
/// mirror folder that's neither).
pub fn mirror_harnesses(root: &Path, mirror: &str) -> Vec<Harness> {
    let real = |m: &str| std::fs::canonicalize(root.join(m)).ok();
    let joined = matches!(
        (real(".claude/skills"), real(".agents/skills")),
        (Some(a), Some(b)) if a == b
    );
    let mirror = mirror.trim_start_matches("./").trim_end_matches('/');
    match mirror {
        _ if joined => Harness::ALL.to_vec(),
        ".claude/skills" => vec![Harness::Claude],
        ".agents/skills" => vec![Harness::Codex, Harness::OpenCode],
        _ => Harness::ALL.to_vec(),
    }
}

/// One include marker in a SKILL.md body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Include {
    /// Its 1-based line in the file.
    pub line: usize,
    /// The node, as written: an id or a unique id prefix.
    pub node: String,
    /// The section's heading text, as written.
    pub section: String,
}

/// Why an include isn't filled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unfilled {
    /// The graph can't be read; the reason.
    Graph(String),
    /// No node has this id or id prefix.
    Missing,
    /// More than one node has this id prefix; their ids.
    Ambiguous(Vec<String>),
    /// The node's status isn't `accepted`; the status.
    NotAccepted(String),
    /// The node has no heading with this text.
    NoSection,
}

impl std::fmt::Display for Unfilled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unfilled::Graph(why) => write!(f, "the graph can't be read: {why}"),
            Unfilled::Missing => f.write_str("no node has that id"),
            Unfilled::Ambiguous(ids) => {
                write!(f, "it names more than one node: {}", ids.join(", "))
            }
            Unfilled::NotAccepted(status) => {
                write!(
                    f,
                    "the node is {status}, and only an accepted node is quoted"
                )
            }
            Unfilled::NoSection => f.write_str("the node has no heading with that text"),
        }
    }
}

/// The marker a line is, trimmed: `<!-- mdkg:include <node>#<section> -->`.
fn marker(line: &str) -> Option<(&str, &str)> {
    let inner = line
        .trim()
        .strip_prefix("<!--")?
        .strip_suffix("-->")?
        .trim()
        .strip_prefix("mdkg:include")?;
    // The keyword stands alone: `mdkg:included` isn't a marker.
    if !inner.starts_with(char::is_whitespace) {
        return None;
    }
    let (node, section) = inner.trim().split_once('#')?;
    let (node, section) = (node.trim(), section.trim());
    (!node.is_empty() && !node.contains(char::is_whitespace) && !section.is_empty())
        .then_some((node, section))
}

/// Whether `line` opens or closes a code fence, tracking the open one in
/// `fence` (its character and length); true for a line inside a fence or
/// one that opens or closes it.
fn fenced(line: &str, fence: &mut Option<(char, usize)>) -> bool {
    let text = line.trim_end_matches(['\r', '\n']);
    let indent = text.len() - text.trim_start_matches(' ').len();
    let rest = &text[indent..];
    let run = |c: char| rest.chars().take_while(|&x| x == c).count();
    if indent <= 3 {
        for c in ['`', '~'] {
            let n = run(c);
            if n >= 3 {
                match *fence {
                    None => {
                        *fence = Some((c, n));
                        return true;
                    }
                    Some((open, len)) if open == c && n >= len && rest[n..].trim().is_empty() => {
                        *fence = None;
                        return true;
                    }
                    _ => {}
                }
            }
        }
    }
    fence.is_some()
}

/// Where the body starts: after the frontmatter's closing line, or 0.
fn body_start(text: &str) -> usize {
    match header(text) {
        Some((_, close)) => {
            close
                + text[close..]
                    .split_inclusive('\n')
                    .next()
                    .map_or(0, str::len)
        }
        None => 0,
    }
}

/// The include markers of a SKILL.md's body, outside code fences.
pub fn includes(text: &str) -> Vec<Include> {
    let start = body_start(text);
    let skipped = text[..start].split_inclusive('\n').count();
    let mut fence = None;
    text[start..]
        .split_inclusive('\n')
        .enumerate()
        .filter_map(|(i, line)| {
            if fenced(line, &mut fence) {
                return None;
            }
            let (node, section) = marker(line)?;
            Some(Include {
                line: skipped + i + 1,
                node: node.to_string(),
                section: section.to_string(),
            })
        })
        .collect()
}

/// A graph that includes are filled from, its index read once and only
/// when a skill has an include.
#[derive(Debug)]
pub struct Graph {
    root: PathBuf,
    /// The commit whose graph this is, read from git objects; `None` for
    /// the files under `root`.
    commit: Option<String>,
    index: Option<Result<mdkg_graph::index::Index, String>>,
}

/// The largest node file an include reads from git objects.
const MAX_NODE_BYTES: u64 = 16 * 1024 * 1024;

impl Graph {
    /// The graph whose `.mdkg` is under `root` (a checkout, or in ref
    /// mode the graph cache).
    pub fn at(root: &Path) -> Graph {
        Graph {
            root: root.to_path_buf(),
            commit: None,
            index: None,
        }
    }

    /// The repository-root graph committed at `commit` (a full id) in the
    /// repository `repo` is in, read from git objects with no checkout:
    /// the graph whose committed skills a task worktree projects.
    pub fn committed(repo: &Path, commit: &str) -> Graph {
        Graph {
            root: repo.to_path_buf(),
            commit: Some(commit.to_string()),
            index: None,
        }
    }

    fn index(&mut self) -> Result<&mdkg_graph::index::Index, Unfilled> {
        let root = &self.root;
        let commit = self.commit.as_deref();
        let index = self.index.get_or_insert_with(|| {
            match commit {
                Some(c) => mdkg_graph::committed::build(root, c),
                None => mdkg_graph::config::load(root)
                    .and_then(|config| mdkg_graph::index::build(root, &config)),
            }
            .map_err(|e| e.diagnostic.message.clone())
        });
        index.as_ref().map_err(|why| Unfilled::Graph(why.clone()))
    }

    /// Every node of the graph.
    pub fn index_nodes(&mut self) -> Result<&[mdkg_graph::index::IndexNode], Unfilled> {
        Ok(&self.index()?.nodes)
    }

    /// The node `handle` names by id, as `show` resolves one: a full id or
    /// ref, a 0.6.0 or legacy id, or a unique id prefix; never a title.
    pub fn node(&mut self, handle: &str) -> Result<&mdkg_graph::index::IndexNode, Unfilled> {
        use mdkg_graph::resolve::Resolution;
        let index = self.index()?;
        match mdkg_index::resolve::resolve_id(index, handle, None) {
            Resolution::Ok(qid) => index.get(&qid).ok_or(Unfilled::Missing),
            Resolution::Missing(_) => Err(Unfilled::Missing),
            Resolution::Ambiguous(qids) => Err(Unfilled::Ambiguous(
                qids.iter()
                    .map(|q| index.get(q).map_or_else(|| q.clone(), |n| n.id.clone()))
                    .collect(),
            )),
        }
    }

    /// The text of `include`'s section (see `section_text`).
    pub fn section(&mut self, include: &Include) -> Result<String, Unfilled> {
        let root = self.root.clone();
        let commit = self.commit.clone();
        let node = self.node(&include.node)?;
        if let Some(status) = node.status.as_deref().filter(|s| *s != "accepted") {
            return Err(Unfilled::NotAccepted(status.to_string()));
        }
        let path = node.path.clone();
        let cant = |e: std::io::Error| Unfilled::Graph(format!("{path}: {e}"));
        let text = match commit {
            Some(c) => {
                let found = mdkg_git::ObjectReader::open(&root)
                    .and_then(|mut r| r.contents(&format!("{c}:{path}"), MAX_NODE_BYTES))
                    .map_err(cant)?;
                let Some((_, bytes)) = found else {
                    return Err(Unfilled::Graph(format!("{path}: not in {c}")));
                };
                String::from_utf8(bytes)
                    .map_err(|_| Unfilled::Graph(format!("{path}: not UTF-8")))?
            }
            None => std::fs::read_to_string(root.join(&path)).map_err(cant)?,
        };
        section_text(&text, &include.section).ok_or(Unfilled::NoSection)
    }
}

/// The text of the section `title` names in a node file, without its
/// heading: every line up to the next heading of its level or above, ATX or
/// setext, blank lines at either end left out. None when no heading outside
/// a fence has that text.
fn section_text(text: &str, title: &str) -> Option<String> {
    let body: Vec<&str> = text[body_start(text)..].split_inclusive('\n').collect();
    let mut fence = None;
    let inside: Vec<bool> = body.iter().map(|l| fenced(l, &mut fence)).collect();
    let mut level = None;
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < body.len() {
        // A heading and how many lines it takes: an ATX heading one, a
        // setext heading two (its text and its underline).
        let (found, width) = if inside[i] {
            (None, 1)
        } else if let Some(h) = heading(body[i]) {
            (Some(h), 1)
        } else if let Some(n) = setext(&body, &inside, i) {
            (Some((n, body[i].trim())), 2)
        } else {
            (None, 1)
        };
        match (level, found) {
            (None, Some((n, found))) if found.eq_ignore_ascii_case(title) => {
                level = Some(n);
            }
            (Some(open), Some((n, _))) if n <= open => break,
            (Some(_), _) => out.extend(&body[i..i + width]),
            _ => {}
        }
        i += width;
    }
    level?;
    let blank = |l: &&str| l.trim().is_empty();
    let first = out.iter().position(|l| !blank(l)).unwrap_or(out.len());
    let last = out.iter().rposition(|l| !blank(l)).map_or(first, |i| i + 1);
    let mut section = out[first..last].concat();
    if !section.is_empty() && !section.ends_with('\n') {
        section.push('\n');
    }
    Some(section)
}

/// An ATX heading's level and text.
fn heading(line: &str) -> Option<(usize, &str)> {
    let text = line.trim_end_matches(['\r', '\n']);
    let indent = text.len() - text.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &text[indent..];
    let n = rest.chars().take_while(|&c| c == '#').count();
    if !(1..=6).contains(&n) {
        return None;
    }
    let after = &rest[n..];
    if !after.is_empty() && !after.starts_with([' ', '\t']) {
        return None;
    }
    Some((n, after.trim().trim_end_matches('#').trim_end()))
}

/// The level of a setext heading whose text is `body[i]`: 1 when the next
/// line is a `=` underline, 2 for a `-` one. Its text is one paragraph line
/// after a blank line, a heading, a fence or the start, outside fences, and
/// not a list item or quote (after those a `---` is a thematic break).
fn setext(body: &[&str], inside: &[bool], i: usize) -> Option<usize> {
    let next = body.get(i + 1)?;
    if inside[i] || inside[i + 1] {
        return None;
    }
    let indent = |l: &str| l.len() - l.trim_start_matches(' ').len();
    let line = body[i].trim_end_matches(['\r', '\n']);
    let text = line.trim_start();
    let digits = text.chars().take_while(char::is_ascii_digit).count();
    let item = text.starts_with('>')
        || (text.starts_with(['-', '*', '+'])
            && (text.len() == 1 || text[1..].starts_with([' ', '\t'])))
        || (digits > 0
            && text[digits..].starts_with(['.', ')'])
            && (text[digits + 1..].is_empty() || text[digits + 1..].starts_with([' ', '\t'])));
    if text.is_empty() || indent(line) > 3 || heading(line).is_some() || item {
        return None;
    }
    if i > 0 && !inside[i - 1] && !body[i - 1].trim().is_empty() && heading(body[i - 1]).is_none() {
        return None;
    }
    let under = next.trim_end_matches(['\r', '\n']);
    let mark = under.trim();
    if indent(under) > 3 || mark.is_empty() {
        return None;
    }
    if mark.chars().all(|c| c == '=') {
        Some(1)
    } else if mark.chars().all(|c| c == '-') {
        Some(2)
    } else {
        None
    }
}

/// The text a reader of a SKILL.md sees: code fences and HTML comments
/// (include markers among them) blanked out, line for line.
pub fn prose(text: &str) -> String {
    let mut fence = None;
    let mut out = String::with_capacity(text.len());
    let mut comment = false;
    for line in text.split_inclusive('\n') {
        if !comment && fenced(line, &mut fence) {
            out.push('\n');
            continue;
        }
        let mut rest = line;
        loop {
            if comment {
                match rest.find("-->") {
                    Some(at) => {
                        rest = &rest[at + 3..];
                        comment = false;
                    }
                    None => break,
                }
            } else {
                match rest.find("<!--") {
                    Some(at) => {
                        out.push_str(&rest[..at]);
                        out.push(' ');
                        rest = &rest[at + 4..];
                        comment = true;
                    }
                    None => {
                        out.push_str(rest);
                        break;
                    }
                }
            }
        }
        if comment && line.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// SKILL.md's bytes with each include that resolves replaced by its
/// section's text, and the includes that don't, each with why; a marker
/// that doesn't resolve stays as written. Bytes that aren't UTF-8, or have
/// no include, come back unchanged.
pub fn fill(bytes: &[u8], graph: &mut Graph) -> (Vec<u8>, Vec<(Include, Unfilled)>) {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return (bytes.to_vec(), Vec::new());
    };
    let found = includes(text);
    if found.is_empty() {
        return (bytes.to_vec(), Vec::new());
    }
    let mut unfilled = Vec::new();
    let mut out = String::with_capacity(text.len());
    let mut next = found.into_iter().peekable();
    for (i, line) in text.split_inclusive('\n').enumerate() {
        match next.next_if(|inc| inc.line == i + 1) {
            Some(inc) => match graph.section(&inc) {
                Ok(section) => out.push_str(&section),
                Err(why) => {
                    out.push_str(line);
                    unfilled.push((inc, why));
                }
            },
            None => out.push_str(line),
        }
    }
    (out.into_bytes(), unfilled)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A marker is a whole line, in the body, outside a fence, with the
    /// keyword standing alone and both a node and a section.
    #[test]
    fn include_markers_are_whole_body_lines_outside_fences() {
        let text = "---\nname: s\ndescription: <!-- mdkg:include rule-1#A -->\n---\n\
                    <!-- mdkg:include rule-0190a1b2#Requirements -->\n\
                    \t<!--mdkg:include  dec-0190#Two words  -->\r\n\
                    <!-- mdkg:included rule-0190a1b2#A -->\n\
                    <!-- mdkg:include rule-0190a1b2 -->\n\
                    <!-- mdkg:include #A -->\n\
                    text <!-- mdkg:include rule-0190a1b2#A -->\n\
                    ~~~~\n<!-- mdkg:include rule-0190a1b2#A -->\n~~~\n~~~~\n\
                    <!-- mdkg:include rule-0190a1b2#Last -->";
        let found = includes(text);
        let found: Vec<(usize, &str, &str)> = found
            .iter()
            .map(|i| (i.line, i.node.as_str(), i.section.as_str()))
            .collect();
        // The `~~~` on line 13 is shorter than the fence, so it doesn't
        // close it; line 14 does.
        assert_eq!(
            found,
            [
                (5, "rule-0190a1b2", "Requirements"),
                (6, "dec-0190", "Two words"),
                (15, "rule-0190a1b2", "Last"),
            ]
        );
    }

    #[test]
    fn headings_are_atx_with_up_to_three_spaces() {
        assert_eq!(heading("# Requirements\n"), Some((1, "Requirements")));
        assert_eq!(heading("   ## Detail ##\r\n"), Some((2, "Detail")));
        assert_eq!(heading("    # code\n"), None);
        assert_eq!(heading("#hashtag\n"), None);
        assert_eq!(heading("####### seven\n"), None);
    }

    /// A section runs to the next heading of its level or above, ATX or
    /// setext; a `---` after a list item or inside a paragraph isn't one.
    #[test]
    fn sections_end_at_atx_or_setext_headings() {
        let node = "---\nid: rule-1\n---\n# Requirements\n\n- R1: one\n---\n\n\
                    Detail\n------\n\nnested\n\nNext part\n=========\nafter\n";
        assert_eq!(
            section_text(node, "requirements").as_deref(),
            Some("- R1: one\n---\n\nDetail\n------\n\nnested\n")
        );
        assert_eq!(section_text(node, "Detail").as_deref(), Some("nested\n"));
        assert_eq!(section_text(node, "Next part").as_deref(), Some("after\n"));
        let setext = "Requirements\n============\n\n- R1\n\n```\nnot\n===\n```\nOther\n=====\n";
        assert_eq!(
            section_text(setext, "Requirements").as_deref(),
            Some("- R1\n\n```\nnot\n===\n```\n")
        );
        // A paragraph's second line over `---` isn't taken for a heading.
        let para = "# A\n\nline one\nline two\n---\nmore\n";
        assert_eq!(
            section_text(para, "A").as_deref(),
            Some("line one\nline two\n---\nmore\n")
        );
        assert_eq!(section_text(para, "missing"), None);
    }

    /// Prose leaves out fenced code and HTML comments, keeping line count.
    #[test]
    fn prose_blanks_fences_and_comments() {
        let text = "a rule-1 <!-- rule-2 --> b\n```\nrule-3\n```\n<!-- one\nrule-4\n-->c\n";
        let out = prose(text);
        assert_eq!(out.lines().count(), text.lines().count());
        assert!(out.contains("rule-1") && out.contains("b") && out.contains("c"));
        for hidden in ["rule-2", "rule-3", "rule-4"] {
            assert!(!out.contains(hidden), "{out:?}");
        }
    }

    const SOURCE: &str = "---\nname: s\ndescription: d\ninvocation: explicit\n\
                          x-claude.allowed_tools: Read, Grep\nx-codex.short_description: S\n\
                          x-opencode.license: MIT\nx-import.source: up\n---\n\nBody: x-claude.not_a_key: 1\n";

    fn projected(h: &[Harness]) -> String {
        String::from_utf8(project(SOURCE.as_bytes(), h)).expect("utf8")
    }

    #[test]
    fn each_mirror_gets_its_own_harness_keys() {
        assert_eq!(
            projected(&[Harness::Claude]),
            "---\nname: s\ndescription: d\ndisable-model-invocation: true\n\
             allowed-tools: Read, Grep\nx-import.source: up\n---\n\nBody: x-claude.not_a_key: 1\n"
        );
        assert_eq!(
            projected(&[Harness::Codex, Harness::OpenCode]),
            "---\nname: s\ndescription: d\nshort-description: S\nlicense: MIT\n\
             x-import.source: up\n---\n\nBody: x-claude.not_a_key: 1\n"
        );
        let joined = projected(&Harness::ALL);
        for line in [
            "disable-model-invocation: true",
            "allowed-tools: Read, Grep",
            "short-description: S",
            "license: MIT",
        ] {
            assert!(joined.contains(line), "{line}: {joined}");
        }
    }

    #[test]
    fn a_file_with_nothing_to_project_is_unchanged() {
        let plain = b"---\nname: s\ndescription: \"q\"\r\n---\r\nbody\n";
        assert_eq!(project(plain, &[Harness::Claude]), plain);
        let none = b"no frontmatter\ninvocation: explicit\n";
        assert_eq!(project(none, &[Harness::Claude]), none);
        assert_eq!(project(&[0xff, 0xfe], &[Harness::Claude]), [0xff, 0xfe]);
        let auto = "---\nname: s\ninvocation: auto\n---\n";
        assert_eq!(
            project(auto.as_bytes(), &[Harness::Claude]),
            b"---\nname: s\n---\n"
        );
    }

    #[test]
    fn hyphenated_agent_skills_keys_read_canonically_and_project_back() {
        let pstack = "---\nname: p\ndescription: d\ndisable-model-invocation: true\n\
                      allowed-tools: Bash(git:*)\nuser-invocable: false\n---\nbody\n";
        let (text, renamed) = canonical(pstack);
        assert_eq!(
            text,
            "---\nname: p\ndescription: d\ninvocation: explicit\n\
             x-claude.allowed_tools: Bash(git:*)\nx-claude.user_invocable: false\n---\nbody\n"
        );
        let pairs: Vec<(&str, &str, bool)> = renamed
            .iter()
            .map(|t| (t.from.as_str(), t.to.as_str(), t.dropped))
            .collect();
        assert_eq!(
            pairs,
            [
                ("disable-model-invocation", "invocation", false),
                ("allowed-tools", "x-claude.allowed_tools", false),
                ("user-invocable", "x-claude.user_invocable", false),
            ]
        );
        // A translation never makes a key the file already has.
        let both = "---\nname: p\ninvocation: auto\ndisable-model-invocation: true\n\
                    x-claude.allowed_tools: Read\nallowed-tools: Bash\n---\n";
        let (text, renamed) = canonical(both);
        assert_eq!(
            text,
            "---\nname: p\ninvocation: auto\nx-claude.disable_model_invocation: true\n\
             x-claude.allowed_tools: Read\n---\n"
        );
        assert!(mdkg_format::frontmatter::parse(&text, "SKILL.md").is_ok());
        assert_eq!(
            renamed.iter().map(|t| t.dropped).collect::<Vec<_>>(),
            [false, true]
        );
        // So the disagreement is a conflict, not a parse error.
        assert_eq!(conflicts(both, &[vec![Harness::Claude]]).len(), 1);
        assert!(mdkg_format::frontmatter::parse(&text, "SKILL.md").is_ok());
        assert_eq!(
            String::from_utf8(project(pstack.as_bytes(), &[Harness::Claude])).expect("utf8"),
            pstack
        );
        assert_eq!(
            String::from_utf8(project(pstack.as_bytes(), &[Harness::Codex])).expect("utf8"),
            "---\nname: p\ndescription: d\n---\nbody\n"
        );
    }

    #[test]
    fn own_skills_keep_the_canonical_mode() {
        let none: [String; 0] = [];
        for m in [0o755, 0o775, 0o700, 0o644, 0o664, 0o444] {
            let at = mirrored_mode(Some(m), Path::new("scripts/x.sh"), &none, Origin::Own);
            assert_eq!(at, Some(m), "{m:o}");
        }
        assert_eq!(
            mirrored_mode(None, Path::new("x"), &none, Origin::Own),
            None
        );
    }

    #[test]
    fn other_skills_keep_exec_bits_only_on_declared_scripts() {
        let md = b"---\nname: s\nscripts: [scripts/check.sh, ./run]\n---\n";
        let declared = declared_scripts(md);
        assert_eq!(declared, ["scripts/check.sh", "run"]);
        let at = |p: &str, m: u32| mirrored_mode(Some(m), Path::new(p), &declared, Origin::Other);
        assert_eq!(at("scripts/check.sh", 0o755), Some(0o755));
        assert_eq!(at("run", 0o775), Some(0o775));
        assert_eq!(at("scripts/other.sh", 0o755), Some(0o644));
        assert_eq!(at("scripts/other.sh", 0o775), Some(0o664));
        // Declared but not executable stays as it is.
        assert_eq!(at("run", 0o644), Some(0o644));
        assert_eq!(
            mirrored_mode(None, Path::new("x"), &declared, Origin::Other),
            None
        );
        assert!(declared_scripts(b"---\nname: s\n---\n").is_empty());
        // A single value isn't a list, so it declares nothing.
        let scalar = declared_scripts(b"---\nname: s\nscripts: scripts/check.sh\n---\n");
        assert!(scalar.is_empty(), "{scalar:?}");
        assert_eq!(
            mirrored_mode(
                Some(0o755),
                Path::new("scripts/check.sh"),
                &scalar,
                Origin::Other
            ),
            Some(0o644)
        );
    }

    fn claude(text: &str) -> String {
        String::from_utf8(project(text.as_bytes(), &[Harness::Claude])).expect("utf8")
    }

    #[test]
    fn explicit_invocation_always_wins_and_a_disagreement_is_refused() {
        for (source, conflict) in [
            (
                "invocation: explicit\nx-claude.disable_model_invocation: false\n",
                true,
            ),
            (
                "x-claude.disable_model_invocation: false\ninvocation: explicit\n",
                true,
            ),
            (
                "invocation: auto\nx-claude.disable_model_invocation: true\n",
                true,
            ),
            (
                "invocation: explicit\nx-claude.disable_model_invocation: true\n",
                false,
            ),
        ] {
            let text = format!("---\nname: s\n{source}---\nbody\n");
            assert_eq!(
                claude(&text),
                "---\nname: s\ndisable-model-invocation: true\n---\nbody\n",
                "{source}"
            );
            let found = conflicts(&text, &[vec![Harness::Claude]]);
            assert_eq!(found.len(), usize::from(conflict), "{source}: {found:?}");
            if conflict {
                assert!(found[0].contains("disagree"), "{found:?}");
            }
            // Codex and OpenCode get nothing for either key.
            assert_eq!(
                String::from_utf8(project(text.as_bytes(), &[Harness::Codex])).expect("utf8"),
                "---\nname: s\n---\nbody\n"
            );
        }
        // Agreeing on auto: no line at all; Claude's key alone passes through.
        let auto =
            "---\nname: s\ninvocation: auto\nx-claude.disable_model_invocation: false\n---\n";
        assert_eq!(claude(auto), "---\nname: s\n---\n");
        let own = "---\nname: s\nx-claude.disable_model_invocation: false\n---\n";
        assert_eq!(
            claude(own),
            "---\nname: s\ndisable-model-invocation: false\n---\n"
        );
        // A quoted value reads as the bare word; any other value is refused.
        let quoted =
            "---\nname: s\ninvocation: auto\nx-claude.disable_model_invocation: \"true\"\n---\n";
        assert_eq!(
            claude(quoted),
            "---\nname: s\ndisable-model-invocation: true\n---\n"
        );
        assert_eq!(conflicts(quoted, &[vec![Harness::Claude]]).len(), 1);
        let yes = "---\nname: s\nx-claude.disable_model_invocation: yes\n---\n";
        assert_eq!(
            conflicts(yes, &[vec![Harness::Claude]]),
            ["`x-claude.disable_model_invocation` must be true or false"]
        );
    }

    #[test]
    fn a_mirror_folder_is_known_however_it_is_spelled() {
        let root = Path::new("/nonexistent-root");
        for m in [".claude/skills", "./.claude/skills", ".claude/skills/"] {
            assert_eq!(mirror_harnesses(root, m), [Harness::Claude], "{m}");
        }
        assert_eq!(
            mirror_harnesses(root, "./.agents/skills/"),
            [Harness::Codex, Harness::OpenCode]
        );
    }

    #[test]
    fn a_mirror_never_gets_a_key_twice_and_a_collision_is_refused() {
        let text = "---\nname: s\nx-claude.name: other\nx-codex.license: A\n\
                    x-opencode.license: B\nx-claude.license: C\n---\n";
        let agents = String::from_utf8(project(
            text.as_bytes(),
            &[Harness::Codex, Harness::OpenCode],
        ))
        .expect("utf8");
        assert_eq!(agents, "---\nname: s\nlicense: A\n---\n");
        assert_eq!(claude(text), "---\nname: s\nlicense: C\n---\n");
        let joined = String::from_utf8(project(text.as_bytes(), &Harness::ALL)).expect("utf8");
        assert_eq!(joined, "---\nname: s\nlicense: A\n---\n");

        let split = [
            vec![Harness::Claude],
            vec![Harness::Codex, Harness::OpenCode],
        ];
        assert_eq!(
            conflicts(text, &split),
            [
                "`name`, `x-claude.name` both write `name` in one mirror",
                "`x-codex.license`, `x-opencode.license` both write `license` in one mirror",
            ]
        );
        assert_eq!(
            conflicts(text, &[Harness::ALL.to_vec()])[1],
            "`x-codex.license`, `x-opencode.license`, `x-claude.license` all write `license` \
             in one mirror"
        );
        // One harness key per mirror is no collision.
        let apart = "---\nname: s\nx-claude.license: C\nx-codex.license: A\n---\n";
        assert!(conflicts(apart, &split).is_empty());
    }

    #[test]
    fn padded_delimiters_are_frontmatter_as_the_parser_reads_them() {
        let padded = "  ---  \nname: s\ndescription: d\ninvocation: explicit\n\
                      x-codex.short_description: S\nallowed-tools: Read\n\t---\r\nbody\n";
        assert_eq!(
            String::from_utf8(project(padded.as_bytes(), &[Harness::Claude])).expect("utf8"),
            "  ---  \nname: s\ndescription: d\ndisable-model-invocation: true\n\
             allowed-tools: Read\n\t---\r\nbody\n"
        );
        assert_eq!(
            String::from_utf8(project(padded.as_bytes(), &[Harness::Codex])).expect("utf8"),
            "  ---  \nname: s\ndescription: d\nshort-description: S\n\t---\r\nbody\n"
        );
        let (text, renamed) = canonical(padded);
        assert_eq!(renamed.len(), 1, "{renamed:?}");
        assert!(mdkg_format::frontmatter::parse(&text, "SKILL.md").is_ok());
    }

    #[test]
    fn declared_scripts_decodes_quoted_commas_and_escapes() {
        let skill = "---\nname: s\ndescription: d\nscripts: [\"scripts/tool,one.sh\", \"scripts/it\\\"s.sh\"]\n---\nbody\n";
        let declared = declared_scripts(skill.as_bytes());
        assert_eq!(declared, vec!["scripts/tool,one.sh", "scripts/it\"s.sh"]);
        assert_eq!(
            mirrored_mode(
                Some(0o755),
                Path::new("scripts/tool,one.sh"),
                &declared,
                Origin::Other
            ),
            Some(0o755)
        );
        assert_eq!(
            mirrored_mode(
                Some(0o755),
                Path::new("scripts/it\"s.sh"),
                &declared,
                Origin::Other
            ),
            Some(0o755)
        );
        assert_eq!(
            mirrored_mode(
                Some(0o755),
                Path::new("scripts/other.sh"),
                &declared,
                Origin::Other
            ),
            Some(0o644)
        );
    }

    #[test]
    fn invocation_with_inline_comment_projects_and_checks_conflicts() {
        let skill = concat!(
            "---\n",
            "name: s\n",
            "description: d\n",
            "invocation: explicit # manual only\n",
            "---\n",
            "body\n",
        );
        assert_eq!(
            claude(skill),
            "---\nname: s\ndescription: d\ndisable-model-invocation: true\n---\nbody\n"
        );
        let codex = String::from_utf8(project(skill.as_bytes(), &[Harness::Codex])).expect("utf8");
        assert_eq!(codex, "---\nname: s\ndescription: d\n---\nbody\n");
        let agreeing = concat!(
            "---\n",
            "name: s\n",
            "description: d\n",
            "invocation: explicit # manual only\n",
            "x-claude.disable_model_invocation: true # matches\n",
            "---\n",
        );
        assert!(conflicts(agreeing, &[vec![Harness::Claude]]).is_empty());
        let disagreeing = concat!(
            "---\n",
            "name: s\n",
            "description: d\n",
            "invocation: explicit # manual only\n",
            "x-claude.disable_model_invocation: false # mismatch\n",
            "---\n",
        );
        assert_eq!(conflicts(disagreeing, &[vec![Harness::Claude]]).len(), 1);
    }

    #[test]
    fn multiline_harness_block_scalar_and_indented_dashes_project_cleanly() {
        let skill = concat!(
            "---\n",
            "name: s\n",
            "description: |\n",
            "  ---\n",
            "  still description\n",
            "x-claude.notes: |\n",
            "  claude line 1\n",
            "  ---\n",
            "  claude line 2\n",
            "x-claude.allowed_tools: Read\n",
            "---\n",
            "body\n",
        );
        let codex = String::from_utf8(project(skill.as_bytes(), &[Harness::Codex])).expect("utf8");
        assert_eq!(
            codex,
            concat!(
                "---\n",
                "name: s\n",
                "description: |\n",
                "  ---\n",
                "  still description\n",
                "---\n",
                "body\n",
            )
        );
        assert_eq!(
            claude(skill),
            concat!(
                "---\n",
                "name: s\n",
                "description: |\n",
                "  ---\n",
                "  still description\n",
                "notes: |\n",
                "  claude line 1\n",
                "  ---\n",
                "  claude line 2\n",
                "allowed-tools: Read\n",
                "---\n",
                "body\n",
            )
        );
    }

    #[test]
    fn yaml_flow_map_validation_non_string_scalars_and_valid_yaml_edge_cases() {
        // M4: malformed flow mappings and invalid escapes rejected.
        for bad in [
            "---\nname: s\ndescription: d\nx-ex.opt: {limit: 3,,}\n---\n",
            "---\nname: s\ndescription: d\nx-ex.opt: {,limit: 3}\n---\n",
            "---\nname: s\ndescription: d\nx-ex.opt: {label: \"bad\\q\"}\n---\n",
        ] {
            assert!(yaml::parse_frontmatter(bad).is_err(), "must fail: {bad}");
        }
        let ok_map =
            "---\nname: s\ndescription: d\nx-ex.opt: {limit: 3, nested: [\"a\", \"b\"],}\n---\n";
        assert!(yaml::parse_frontmatter(ok_map).is_ok());

        // M5: unquoted non-string YAML scalars are not String; quoted ones are.
        let non_strings = concat!(
            "---\n",
            "name: 42\n",
            "description: null\n",
            "version: 3.14\n",
            "x-ex.tilde: ~\n",
            "x-ex.flag: true\n",
            "x-ex.qnum: \"42\"\n",
            "x-ex.qnull: \"null\"\n",
            "x-ex.semver: 0.7.8\n",
            "---\n",
        );
        let parsed = yaml::parse_frontmatter(non_strings).expect("valid yaml");
        assert!(matches!(
            parsed.get("name"),
            Some(yaml::SkillValue::Number(_))
        ));
        assert!(matches!(
            parsed.get("description"),
            Some(yaml::SkillValue::Null)
        ));
        assert!(matches!(
            parsed.get("version"),
            Some(yaml::SkillValue::Number(_))
        ));
        assert!(matches!(
            parsed.get("x-ex.tilde"),
            Some(yaml::SkillValue::Null)
        ));
        assert!(matches!(
            parsed.get("x-ex.flag"),
            Some(yaml::SkillValue::Bool(true))
        ));
        assert_eq!(parsed.get("x-ex.qnum").and_then(|v| v.as_str()), Some("42"));
        assert_eq!(
            parsed.get("x-ex.qnull").and_then(|v| v.as_str()),
            Some("null")
        );
        assert_eq!(
            parsed.get("x-ex.semver").and_then(|v| v.as_str()),
            Some("0.7.8")
        );

        // M6a: block scalar followed by less-indented `# comment` line.
        let with_comment = concat!(
            "---\n",
            "name: s\n",
            "description: >-\n",
            "    First line\n",
            "    second line\n",
            "  # less-indented comment ends block scalar\n",
            "tags: [don't, skip]\n",
            "scripts: [scripts/tool.sh,]\n",
            "---\n",
            "body\n",
        );
        let parsed = yaml::parse_frontmatter(with_comment).expect("valid YAML edge cases");
        assert_eq!(
            parsed.get("description").and_then(|v| v.as_str()),
            Some("First line second line")
        );
        // M6b: apostrophe inside unquoted flow-list scalar.
        assert_eq!(
            parsed.get("tags").and_then(|v| v.as_list()),
            Some(&["don't".to_string(), "skip".to_string()][..])
        );
        // M6c: trailing comma in flow list and declared_scripts.
        assert_eq!(
            parsed.get("scripts").and_then(|v| v.as_list()),
            Some(&["scripts/tool.sh".to_string()][..])
        );
        assert_eq!(
            declared_scripts(with_comment.as_bytes()),
            vec!["scripts/tool.sh"]
        );

        // m1: MAX_FRONTMATTER_LIST_ITEMS enforced on quoted flow-list items too.
        let over = mdkg_format::frontmatter::MAX_FRONTMATTER_LIST_ITEMS + 1;
        let quoted_items = vec!["\"a\""; over].join(", ");
        let raw_list = format!("[{quoted_items}]");
        assert!(yaml::parse_flow_list(&raw_list).is_err());
    }

    #[test]
    fn column_zero_and_commented_block_lists_and_explicit_indent_scalars_project_cleanly() {
        // M2: column-0 block list under a Claude-only key and `#` comments inside
        // an indented block list are dropped as a whole in Codex/OpenCode mirrors.
        let skill = concat!(
            "---\n",
            "name: s\n",
            "description: d\n",
            "x-claude.allowed_tools:\n",
            "- Read\n",
            "- Edit\n",
            "x-claude.extra_list:\n",
            "  - One\n",
            "  # comment inside list\n",
            "  - Two\n",
            "# top-level comment kept\n",
            "x-claude.prompt: |2\n",
            "    indented body\n",
            " # 1-space comment ends |2 block scalar\n",
            "tags: [\"mdkg\"]\n",
            "---\n",
            "body\n",
        );
        let codex = String::from_utf8(project(skill.as_bytes(), &[Harness::Codex])).expect("utf8");
        assert_eq!(
            codex,
            concat!(
                "---\n",
                "name: s\n",
                "description: d\n",
                "# top-level comment kept\n",
                " # 1-space comment ends |2 block scalar\n",
                "tags: [\"mdkg\"]\n",
                "---\n",
                "body\n",
            )
        );
        assert!(
            yaml::parse_frontmatter(&codex).is_ok(),
            "projected codex mirror must remain valid YAML: {codex}"
        );
        assert_eq!(
            claude(skill),
            concat!(
                "---\n",
                "name: s\n",
                "description: d\n",
                "allowed-tools:\n",
                "- Read\n",
                "- Edit\n",
                "extra-list:\n",
                "  - One\n",
                "  # comment inside list\n",
                "  - Two\n",
                "# top-level comment kept\n",
                "prompt: |2\n",
                "    indented body\n",
                " # 1-space comment ends |2 block scalar\n",
                "tags: [\"mdkg\"]\n",
                "---\n",
                "body\n",
            )
        );
    }
}
