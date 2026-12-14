//! The private leak rules (`scripts/export-private-rules.toml`), read with
//! `toml_edit` and matched with plain string search: no regular
//! expressions.
//!
//! The file holds three arrays of tables, and nothing else:
//!
//! - `[[rule]]`: `id` (unique; lowercase letters, digits, `.`, `_`, `-`),
//!   `kind` (`"exact"`, `"prefix"` or `"substring"`), `pattern`,
//!   `case_insensitive` and `normalize_escapes`.
//! - `[[allow]]`: `path`, `text`, `reason` and `owner`. A match is allowed
//!   only in the file at exactly `path`, with one original line occurrence
//!   per exception. Every spanned line needs an exception matching its
//!   full or trimmed text.
//! - `[[binary_fixture]]`: `path`, `sha256` (lowercase hex) and `reason`.
//!   The file at exactly `path` is checked by its hash instead of its
//!   text; any other file that isn't UTF-8 fails the scan.
//!
//! Every field is required, an unknown one is refused, and so is an empty
//! string or a duplicate rule id, allow entry or fixture path. No error
//! quotes the file: a table is named as `[[rule]] #N` (or `[[allow]]`,
//! `[[binary_fixture]]`) with its line and column, an unknown key or field
//! by its position, and a TOML syntax error by its position alone. An id
//! that spells any rule's pattern is refused too: in any case, with or
//! without separators or the pattern's punctuation, in any view the
//! scanner reads, word edges ignored. Binary findings name a private rule
//! as `#N` instead of its id.
//!
//! Matching: `exact` finds `pattern` where it doesn't continue a word: if
//! its first character is an ASCII letter or digit, the character before
//! the match isn't one (or forms a camelCase word edge), and likewise for
//! its last character and the one after. `prefix` checks the start only;
//! `substring` matches anywhere regardless of surrounding word characters.
//! `case_insensitive` folds ASCII case plus Kelvin sign (`\u{212a}`), long s
//! (`\u{17f}`), and dotted/dotless I (`\u{130}`, `\u{131}`).
//! `normalize_escapes` also searches split-string normalized views, percent
//! and backslash escape decodings, hex runs, and single-line or wrapped
//! Base64 payloads.

use std::collections::{BTreeMap, BTreeSet};

use toml_edit::{Document, Item, Table};

mod encoded;
mod views;
pub use views::normalized;

/// How a rule's pattern matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The whole pattern, not continuing a word at either end.
    Exact,
    /// The pattern, not continuing a word at its start.
    Prefix,
    /// The pattern anywhere, without word-edge checks.
    Substring,
}

/// One `[[rule]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub id: String,
    pub kind: Kind,
    /// As written; [`Rule::needle`] is what's searched for.
    pub pattern: String,
    pub case_insensitive: bool,
    pub normalize_escapes: bool,
}

fn fold_char(c: char) -> char {
    match c {
        '\u{212a}' => 'k',
        '\u{17f}' => 's',
        '\u{130}' | '\u{131}' => 'i',
        other => other.to_ascii_lowercase(),
    }
}

/// Pre-folded data for fast `str::find` matching across all rules (built once
/// per file or normalized view).
pub(crate) struct Folded<'a> {
    original: &'a str,
    folded: std::borrow::Cow<'a, str>,
    /// Sparse `(folded_end_byte, cumulative_orig_minus_folded)` entries recorded
    /// only for characters whose UTF-8 byte length changes under [`fold_char`].
    /// Empty for ASCII and ordinary UTF-8 files without those four characters.
    deltas: std::borrow::Cow<'a, [(usize, usize)]>,
}

impl<'a> Folded<'a> {
    pub(crate) fn new(original: &'a str) -> Self {
        let (folded, deltas) = build_folded(original);
        Self {
            original,
            folded: std::borrow::Cow::Owned(folded),
            deltas: std::borrow::Cow::Owned(deltas),
        }
    }

    pub(crate) fn borrowed(
        original: &'a str,
        folded: &'a str,
        deltas: &'a [(usize, usize)],
    ) -> Self {
        Self {
            original,
            folded: std::borrow::Cow::Borrowed(folded),
            deltas: std::borrow::Cow::Borrowed(deltas),
        }
    }

    fn to_orig(&self, folded_byte: usize) -> usize {
        if self.deltas.is_empty() {
            return folded_byte;
        }
        let idx = self.deltas.partition_point(|&(pos, _)| pos <= folded_byte);
        let delta = idx.checked_sub(1).map_or(0, |i| self.deltas[i].1);
        folded_byte + delta
    }
}

pub(super) fn build_folded(original: &str) -> (String, Vec<(usize, usize)>) {
    if original.is_ascii() {
        return (original.to_ascii_lowercase(), Vec::new());
    }
    let mut folded = String::with_capacity(original.len());
    let mut deltas = Vec::new();
    let mut delta = 0usize;
    for c in original.chars() {
        let fc = fold_char(c);
        folded.push(fc);
        let diff = c.len_utf8() - fc.len_utf8();
        if diff != 0 {
            delta += diff;
            deltas.push((folded.len(), delta));
        }
    }
    (folded, deltas)
}

fn left_boundary_at(orig: &str, start: usize) -> bool {
    let Some(prev) = orig[..start].chars().next_back() else {
        return true;
    };
    if !prev.is_ascii_alphanumeric() {
        return true;
    }
    let mut rest = orig[start..].chars();
    let Some(curr) = rest.next() else {
        return false;
    };
    curr.is_ascii_uppercase()
        && (prev.is_ascii_lowercase()
            || (prev.is_ascii_uppercase() && rest.next().is_some_and(|c| c.is_ascii_lowercase())))
}

fn right_boundary_at(orig: &str, end: usize) -> bool {
    let mut rest = orig[end..].chars();
    let Some(next) = rest.next() else {
        return true;
    };
    if !next.is_ascii_alphanumeric() {
        return true;
    }
    let Some(last) = orig[..end].chars().next_back() else {
        return false;
    };
    next.is_ascii_uppercase()
        && (last.is_ascii_lowercase()
            || (last.is_ascii_uppercase() && rest.next().is_some_and(|c| c.is_ascii_lowercase())))
}

fn left_boundary_chars(orig: &[char], start: usize) -> bool {
    let Some(&prev) = start.checked_sub(1).and_then(|i| orig.get(i)) else {
        return true;
    };
    !prev.is_ascii_alphanumeric()
        || (orig[start].is_ascii_uppercase()
            && (prev.is_ascii_lowercase()
                || (prev.is_ascii_uppercase()
                    && orig.get(start + 1).is_some_and(char::is_ascii_lowercase))))
}

fn right_boundary_chars(orig: &[char], end: usize) -> bool {
    let Some(&next) = orig.get(end) else {
        return true;
    };
    !next.is_ascii_alphanumeric()
        || (next.is_ascii_uppercase()
            && (orig[end - 1].is_ascii_lowercase()
                || (orig[end - 1].is_ascii_uppercase()
                    && orig.get(end + 1).is_some_and(char::is_ascii_lowercase))))
}

impl Rule {
    pub(super) fn needle(&self) -> String {
        if self.case_insensitive {
            self.pattern.chars().map(fold_char).collect()
        } else {
            self.pattern.clone()
        }
    }

    /// Marks UTF-8 bytes that can start this prepared needle, including folded
    /// spellings. A binary run without any of these bytes cannot match.
    pub(super) fn mark_start_bytes(&self, needle: &str, starts: &mut [bool; 256]) {
        let Some(&first) = needle.as_bytes().first() else {
            return;
        };
        starts[usize::from(first)] = true;
        if self.case_insensitive {
            starts[usize::from(first.to_ascii_uppercase())] = true;
            for ch in ['\u{212a}', '\u{17f}', '\u{130}', '\u{131}'] {
                if needle.starts_with(fold_char(ch)) {
                    starts[usize::from(ch.encode_utf8(&mut [0; 4]).as_bytes()[0])] = true;
                }
            }
        }
    }

    /// The byte spans in `text.original` where the rule matches. Every
    /// occurrence is tried, overlapping ones too: one the word edges reject
    /// doesn't hide the next.
    pub(crate) fn spans_in(&self, text: &Folded<'_>) -> Vec<(usize, usize)> {
        self.matching_spans(text, &self.needle()).collect()
    }

    pub(super) fn matches_in(&self, text: &Folded<'_>, needle: &str) -> bool {
        self.matching_spans(text, needle).next().is_some()
    }

    /// Lazily, the spans of `needle` (this rule's [`Rule::needle`]) in
    /// `text.original` that pass the rule's word edges.
    pub(super) fn matching_spans<'a>(
        &'a self,
        text: &'a Folded<'_>,
        needle: &'a str,
    ) -> impl Iterator<Item = (usize, usize)> + 'a {
        let first = needle
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
        let last = needle
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric());
        let hay = if self.case_insensitive {
            text.folded.as_ref()
        } else {
            text.original
        };
        let mut from = 0;
        std::iter::from_fn(move || {
            if needle.is_empty() {
                return None;
            }
            while let Some(found) = hay[from..].find(needle) {
                let (h_start, h_end) = (from + found, from + found + needle.len());
                from = h_start + hay[h_start..].chars().next().map_or(1, char::len_utf8);
                let (start, end) = if self.case_insensitive {
                    (text.to_orig(h_start), text.to_orig(h_end))
                } else {
                    (h_start, h_end)
                };
                let open = self.kind == Kind::Substring
                    || !first
                    || left_boundary_at(text.original, start);
                let close =
                    self.kind != Kind::Exact || !last || right_boundary_at(text.original, end);
                if open && close {
                    return Some((start, end));
                }
            }
            None
        })
    }

    /// Whether the rule matches anywhere in `chars`, allowing separator-derived
    /// `token_start`/`token_end` edges (used by Base64 segment alignment).
    pub(super) fn matches_chars(
        &self,
        chars: &[char],
        token_start: &impl Fn(usize) -> bool,
        token_end: &impl Fn(usize) -> bool,
    ) -> bool {
        let needle_chars: Vec<char> = self.needle().chars().collect();
        let nlen = needle_chars.len();
        if nlen == 0 || chars.len() < nlen {
            return false;
        }
        let first = needle_chars[0].is_ascii_alphanumeric();
        let last = needle_chars[nlen - 1].is_ascii_alphanumeric();
        for start in 0..=chars.len() - nlen {
            let matched = if self.case_insensitive {
                chars[start..start + nlen]
                    .iter()
                    .copied()
                    .map(fold_char)
                    .eq(needle_chars.iter().copied())
            } else {
                chars[start..start + nlen] == needle_chars[..]
            };
            if !matched {
                continue;
            }
            let end = start + nlen;
            let open = self.kind == Kind::Substring
                || !first
                || token_start(start)
                || left_boundary_chars(chars, start);
            let close = self.kind != Kind::Exact
                || !last
                || token_end(end)
                || right_boundary_chars(chars, end);
            if open && close {
                return true;
            }
        }
        false
    }
}

/// One `[[allow]]`: an exact exception, with why and who owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allow {
    pub path: String,
    pub text: String,
    pub reason: String,
    pub owner: String,
}

/// The parsed rules file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    pub rules: Vec<Rule>,
    pub allows: Vec<Allow>,
    /// Pinned binary fixtures: path to lowercase hex SHA-256.
    pub fixtures: BTreeMap<String, String>,
}

/// One match no exception allows. It names the rule, the surface (a path,
/// an entry name or an MCP answer) and the line, never the matched text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub surface: String,
    pub line: usize,
    pub rule: String,
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}: rule {}", self.surface, self.line, self.rule)
    }
}

const SECTIONS: [&str; 3] = ["rule", "allow", "binary_fixture"];

/// 1-based `(line, column)` for a byte offset in `text`, without quoting `text`.
fn line_col(text: &str, byte_offset: usize) -> (usize, usize) {
    let mut end = byte_offset.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut line = 1usize;
    let mut col = 1usize;
    let mut chars = text[..end].chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            line += 1;
            col = 1;
        } else if c == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Parses and validates the rules file's text. Refusal messages report safe
/// location and schema metadata only, never raw TOML lines or input values.
pub fn parse(text: &str) -> Result<Rules, String> {
    // The parser's own message quotes the offending line, which may hold a
    // pattern: give only where it is.
    let doc = Document::parse(text).map_err(|e| match e.span() {
        Some(span) => format!("not TOML at {}", position(text, span.start)),
        None => "not TOML".to_owned(),
    })?;
    // No error quotes the file: a key, an id, a kind, a pattern or a path
    // may repeat private text. Each names its place by index and position.
    for (key, _) in doc.as_table().iter() {
        if !SECTIONS.contains(&key) {
            return Err(format!(
                "unknown key at {} (expected [[rule]], [[allow]], [[binary_fixture]])",
                key_place(text, doc.as_table(), key)
            ));
        }
    }
    let mut rules = Vec::new();
    let mut places = Vec::new();
    let mut ids = BTreeMap::new();
    for (n, table) in tables(&doc, "rule")?.into_iter().enumerate() {
        let at = place(text, "rule", n, table);
        exact_keys(
            text,
            table,
            &at,
            &[
                "id",
                "kind",
                "pattern",
                "case_insensitive",
                "normalize_escapes",
            ],
        )?;
        let id = string(table, &at, "id")?;
        if !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
        {
            return Err(format!(
                "{at}: id must be lowercase letters, digits, '.', '_' or '-'"
            ));
        }
        if let Some(first) = ids.insert(id.clone(), n) {
            return Err(format!(
                "{at}: duplicate rule id (the id of [[rule]] #{})",
                first + 1
            ));
        }
        let kind = match string(table, &at, "kind")?.as_str() {
            "exact" => Kind::Exact,
            "prefix" => Kind::Prefix,
            "substring" => Kind::Substring,
            _ => {
                return Err(format!(
                    "{at}: kind is not \"exact\", \"prefix\" or \"substring\""
                ));
            }
        };
        let pattern = string(table, &at, "pattern")?;
        if pattern.contains(['\n', '\r']) {
            return Err(format!("{at}: a pattern is one line"));
        }
        rules.push(Rule {
            id,
            kind,
            pattern,
            case_insensitive: boolean(table, &at, "case_insensitive")?,
            normalize_escapes: boolean(table, &at, "normalize_escapes")?,
        });
        places.push(at);
    }
    if rules.is_empty() {
        return Err("no [[rule]] entries".into());
    }
    if let Some((n, m)) = id_revealing_a_needle(&rules) {
        return Err(format!(
            "{}: its id contains the pattern of {}; give it an id that contains \
             no rule's pattern",
            places[n], places[m]
        ));
    }
    let mut allows = Vec::new();
    let mut seen = BTreeMap::new();
    for (n, table) in tables(&doc, "allow")?.into_iter().enumerate() {
        let at = place(text, "allow", n, table);
        exact_keys(text, table, &at, &["path", "text", "reason", "owner"])?;
        let allow = Allow {
            path: relative(table, &at)?,
            text: string(table, &at, "text")?,
            reason: string(table, &at, "reason")?,
            owner: string(table, &at, "owner")?,
        };
        if let Some(first) = seen.insert((allow.path.clone(), allow.text.clone()), n) {
            return Err(format!(
                "{at}: duplicate allow entry (the path and text of [[allow]] #{})",
                first + 1
            ));
        }
        allows.push(allow);
    }
    let mut fixtures = BTreeMap::new();
    let mut fixture_at = BTreeMap::new();
    for (n, table) in tables(&doc, "binary_fixture")?.into_iter().enumerate() {
        let at = place(text, "binary_fixture", n, table);
        exact_keys(text, table, &at, &["path", "sha256", "reason"])?;
        let path = relative(table, &at)?;
        let sha = string(table, &at, "sha256")?;
        if !is_hex(&sha, 64) {
            return Err(format!("{at}: sha256 must be 64 lowercase hex digits"));
        }
        string(table, &at, "reason")?;
        if let Some(first) = fixture_at.insert(path.clone(), n) {
            return Err(format!(
                "{at}: duplicate binary fixture (the path of [[binary_fixture]] #{})",
                first + 1
            ));
        }
        fixtures.insert(path, sha);
    }
    Ok(Rules {
        rules,
        allows,
        fixtures,
    })
}

/// `[[<section>]] #N (line L, column C)` for the `n`th table (from 0).
fn place(text: &str, section: &str, n: usize, table: &Table) -> String {
    match table.span() {
        Some(span) => format!("[[{section}]] #{} ({})", n + 1, position(text, span.start)),
        None => format!("[[{section}]] #{}", n + 1),
    }
}

/// Where `key` of `table` is written, as `line L, column C`, without the
/// key itself.
fn key_place(text: &str, table: &Table, key: &str) -> String {
    match table.key(key).and_then(toml_edit::Key::span) {
        Some(span) => position(text, span.start),
        None => "position unknown".to_owned(),
    }
}

/// `line L, column C` (from 1) of byte `at` in `text`.
fn position(text: &str, at: usize) -> String {
    let (line, column) = line_col(text, at);
    format!("line {line}, column {column}")
}

/// The first rule `n` whose id spells rule `m`'s pattern, as `(n, m)`.
/// Stricter than the scanner on purpose: every rule is tried as a
/// case-blind substring, through every view the scanner reads (escapes
/// included, whatever the rule's own flags), both as written and with its
/// punctuation and spaces taken out, against the id both as written and
/// with its separators taken out. So no case, separator or word edge hides
/// a pattern in an id.
fn id_revealing_a_needle(rules: &[Rule]) -> Option<(usize, usize)> {
    fn squash(s: &str) -> String {
        s.chars().filter(|c| c.is_alphanumeric()).collect()
    }
    let mut origin = Vec::new();
    let mut loose = Vec::new();
    for (m, rule) in rules.iter().enumerate() {
        for pattern in [rule.pattern.clone(), squash(&rule.pattern)] {
            if pattern.is_empty() {
                continue;
            }
            origin.push(m);
            loose.push(Rule {
                id: String::new(),
                kind: Kind::Substring,
                pattern,
                case_insensitive: true,
                normalize_escapes: true,
            });
        }
    }
    let loose = Rules {
        rules: loose,
        allows: Vec::new(),
        fixtures: BTreeMap::new(),
    };
    rules.iter().enumerate().find_map(|(n, rule)| {
        [rule.id.clone(), squash(&rule.id)]
            .iter()
            .find_map(|id| loose.matching_rule(id))
            .map(|k| (n, origin[k]))
    })
}

/// Whether `s` is exactly `len` lowercase hex digits.
pub(crate) fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn tables<'a>(doc: &'a Document<&str>, key: &str) -> Result<Vec<&'a Table>, String> {
    match doc.as_table().get(key) {
        None => Ok(Vec::new()),
        Some(Item::ArrayOfTables(array)) => Ok(array.iter().collect()),
        Some(_) => Err(format!("{key} must be an array of tables ([[{key}]])")),
    }
}

fn exact_keys(text: &str, table: &Table, at: &str, keys: &[&str]) -> Result<(), String> {
    for (key, _) in table.iter() {
        if !keys.contains(&key) {
            return Err(format!(
                "{at}: an unknown field ({}); expected {}",
                key_place(text, table, key),
                keys.join(", ")
            ));
        }
    }
    for key in keys {
        if !table.contains_key(key) {
            return Err(format!("{at}: missing field {key:?}"));
        }
    }
    Ok(())
}

fn string(table: &Table, at: &str, key: &str) -> Result<String, String> {
    let value = table
        .get(key)
        .and_then(Item::as_str)
        .ok_or_else(|| format!("{at}: {key} must be a string"))?;
    if value.trim().is_empty() {
        return Err(format!("{at}: {key} is empty"));
    }
    Ok(value.to_owned())
}

fn boolean(table: &Table, at: &str, key: &str) -> Result<bool, String> {
    table
        .get(key)
        .and_then(Item::as_bool)
        .ok_or_else(|| format!("{at}: {key} must be true or false"))
}

/// A path from the tree's root, with `/`: no leading `/`, no `.` or `..`
/// or empty component.
fn relative(table: &Table, at: &str) -> Result<String, String> {
    let path = string(table, at, "path")?;
    if path
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(format!("{at}: path isn't a plain relative path"));
    }
    Ok(path)
}

const REDACTED: &str = "[redacted]";
const SURFACE_SUFFIXES: [&str; 3] = [" (entry name)", " (tar header)", " (binary)"];

type AllowSlot<'a> = (usize, &'a str, Option<usize>, BTreeSet<&'a str>);

/// Byte offset where each line of `text` starts: the one line splitter for
/// leak line numbers, shared by direct and encoded matching so both number
/// lines alike. A line ends after `\n`, after `\r\n` or after a bare `\r`;
/// the text after the last break (possibly empty) is the final line.
pub(super) fn line_starts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let breaks = bytes.iter().enumerate().filter_map(|(index, &byte)| {
        let newline = byte == b'\n' || (byte == b'\r' && bytes.get(index + 1) != Some(&b'\n'));
        newline.then_some(index + 1)
    });
    std::iter::once(0).chain(breaks).collect()
}

/// The lines of `text` at `starts` (from [`line_starts`]), each without a
/// trailing `\n`; a `\r` ending the line (before `\n` or bare) stays.
pub(super) fn line_texts<'a>(text: &'a str, starts: &[usize]) -> Vec<&'a str> {
    starts
        .iter()
        .enumerate()
        .map(|(number, &start)| {
            let end = starts.get(number + 1).copied().unwrap_or(text.len());
            let line = &text[start..end];
            line.strip_suffix('\n').unwrap_or(line)
        })
        .collect()
}

fn try_allow_lines<'a>(
    allows: &mut [AllowSlot<'a>],
    used_allows: &mut [bool],
    text: &str,
    lines: &[usize],
    rule_id: &'a str,
    first: usize,
    last: usize,
) -> bool {
    if allows.is_empty() || first == 0 || last < first || last > lines.len() {
        return false;
    }
    let covering = (first..=last)
        .map(|number| {
            let offset = lines[number - 1];
            let line = &text[offset..lines.get(number).copied().unwrap_or(text.len())];
            let line = line.trim_end_matches(['\r', '\n']);
            allows
                .iter()
                .position(|(_, allowed, bound, used)| {
                    (*allowed == line || *allowed == line.trim())
                        && bound.is_none_or(|bound| bound == number)
                        && !used.contains(rule_id)
                })
                .map(|index| (index, number))
        })
        .collect::<Option<Vec<_>>>();
    let Some(covering) = covering else {
        return false;
    };
    if covering
        .iter()
        .map(|&(index, _)| index)
        .collect::<BTreeSet<_>>()
        .len()
        != covering.len()
    {
        return false;
    }
    // One line occurrence can contain hits from different rules.
    for (index, number) in covering {
        allows[index].2 = Some(number);
        allows[index].3.insert(rule_id);
        if let Some(slot) = used_allows.get_mut(allows[index].0) {
            *slot = true;
        }
    }
    true
}

impl Rules {
    /// Whether any rule matches `text` across direct, normalized, collapsed,
    /// or encoded views.
    fn matches_any(&self, text: &str) -> bool {
        self.matching_rule(text).is_some()
    }

    /// The index of a rule matching `text` across direct, normalized,
    /// collapsed, or encoded views, if any does.
    fn matching_rule(&self, text: &str) -> Option<usize> {
        {
            let folded = Folded::new(text);
            if let Some(index) = self
                .rules
                .iter()
                .position(|r| r.matches_in(&folded, &r.needle()))
            {
                return Some(index);
            }
        }
        let escape_rules: Vec<(usize, &Rule)> = self
            .rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.normalize_escapes)
            .collect();
        if escape_rules.is_empty() {
            return None;
        }
        {
            let (joined, offsets) = normalized(text);
            let view = views::View::new(joined, offsets);
            if let Some(&(index, _)) = escape_rules
                .iter()
                .find(|&&(_, r)| view.spans(r).next().is_some())
            {
                return Some(index);
            }
        }
        {
            let view = views::collapsed(text);
            if let Some(&(index, _)) = escape_rules
                .iter()
                .find(|&&(_, r)| view.spans(r).next().is_some())
            {
                return Some(index);
            }
        }
        encoded::scan_encoded(text, &line_starts(text), &escape_rules)
            .into_iter()
            .map(|(_, _, index)| index)
            .min()
    }

    /// Sanitizes `surface` so a failure message never discloses text matching
    /// any private rule (e.g. a flagged directory or file name).
    pub(super) fn sanitize_surface(&self, surface: &str) -> String {
        let (base, suffix) = SURFACE_SUFFIXES
            .iter()
            .find_map(|&tag| surface.strip_suffix(tag).map(|head| (head, tag)))
            .unwrap_or((surface, ""));
        if !self.matches_any(base) {
            return surface.to_owned();
        }
        let sanitized = base
            .split('/')
            .map(|seg| if self.matches_any(seg) { REDACTED } else { seg })
            .collect::<Vec<_>>()
            .join("/");
        let safe_base = if self.matches_any(&sanitized) {
            REDACTED.to_owned()
        } else {
            sanitized
        };
        format!("{safe_base}{suffix}")
    }

    /// Every match in `text` that no exception allows. `surface` names
    /// where it was found; `path` is the file's path for the exceptions
    /// (none apply when it's `None`: an entry name or an MCP answer).
    pub fn scan(&self, surface: &str, path: Option<&str>, text: &str) -> Vec<Finding> {
        let mut used_allows = vec![false; self.allows.len()];
        self.scan_tracking(surface, path, text, &mut used_allows)
    }

    /// [`Rules::scan`], recording in `used_allows` (indexed like `self.allows`)
    /// each exception that excused a match.
    pub fn scan_tracking(
        &self,
        surface: &str,
        path: Option<&str>,
        text: &str,
        used_allows: &mut [bool],
    ) -> Vec<Finding> {
        let escape_rules: Vec<(usize, &Rule)> = self
            .rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.normalize_escapes)
            .collect();
        let mut per_rule_hits: Vec<BTreeSet<(usize, usize)>> =
            vec![BTreeSet::new(); self.rules.len()];

        // Process direct, joined, and collapsed views one at a time so at most
        // one folded buffer is resident per file.
        {
            let folded = Folded::new(text);
            for (rule_idx, rule) in self.rules.iter().enumerate() {
                per_rule_hits[rule_idx].extend(rule.spans_in(&folded));
            }
        }
        if !escape_rules.is_empty() {
            {
                let (joined, offsets) = normalized(text);
                let view = views::View::new(joined, offsets);
                for &(rule_idx, rule) in &escape_rules {
                    per_rule_hits[rule_idx].extend(view.spans(rule));
                }
            }
            {
                let view = views::collapsed(text);
                for &(rule_idx, rule) in &escape_rules {
                    per_rule_hits[rule_idx].extend(view.spans(rule));
                }
            }
        }

        let lines = line_starts(text);
        let mut allows: Vec<AllowSlot<'_>> = self
            .allows
            .iter()
            .enumerate()
            .filter(|(_, allow)| path == Some(allow.path.as_str()))
            .map(|(global_idx, allow)| (global_idx, allow.text.as_str(), None, BTreeSet::new()))
            .collect();

        let mut raw_found: BTreeSet<(usize, usize)> = BTreeSet::new();
        for (rule_idx, hits) in per_rule_hits.into_iter().enumerate() {
            let rule_id = self.rules[rule_idx].id.as_str();
            for (start, end) in hits {
                let first = lines.partition_point(|&offset| offset <= start);
                let last = lines.partition_point(|&offset| offset < end);
                if !try_allow_lines(&mut allows, used_allows, text, &lines, rule_id, first, last) {
                    raw_found.insert((first, rule_idx));
                }
            }
        }
        for (first, last, rule_idx) in encoded::scan_encoded(text, &lines, &escape_rules) {
            let rule_id = self.rules[rule_idx].id.as_str();
            if !try_allow_lines(&mut allows, used_allows, text, &lines, rule_id, first, last) {
                raw_found.insert((first, rule_idx));
            }
        }

        if raw_found.is_empty() {
            return Vec::new();
        }
        let safe_surface = self.sanitize_surface(surface);
        let mut findings: Vec<Finding> = raw_found
            .into_iter()
            .map(|(line, rule_idx)| Finding {
                surface: safe_surface.clone(),
                line,
                rule: self.rules[rule_idx].id.clone(),
            })
            .collect();
        findings.sort();
        findings
    }
}
