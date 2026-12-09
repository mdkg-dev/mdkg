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
//! string or a duplicate rule id, allow entry or fixture path.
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

use toml_edit::{DocumentMut, Item, Table};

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
    fn needle(&self) -> String {
        if self.case_insensitive {
            self.pattern.chars().map(fold_char).collect()
        } else {
            self.pattern.clone()
        }
    }

    /// The byte spans in `text.original` where the rule matches. Every
    /// occurrence is tried, overlapping ones too: one the word edges reject
    /// doesn't hide the next.
    pub(crate) fn spans_in(&self, text: &Folded<'_>) -> Vec<(usize, usize)> {
        let needle = self.needle();
        if needle.is_empty() {
            return Vec::new();
        }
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
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(found) = hay[from..].find(needle.as_str()) {
            let (h_start, h_end) = (from + found, from + found + needle.len());
            let (start, end) = if self.case_insensitive {
                (text.to_orig(h_start), text.to_orig(h_end))
            } else {
                (h_start, h_end)
            };
            let open =
                self.kind == Kind::Substring || !first || left_boundary_at(text.original, start);
            let close = self.kind != Kind::Exact || !last || right_boundary_at(text.original, end);
            if open && close {
                out.push((start, end));
            }
            from = h_start + hay[h_start..].chars().next().map_or(1, char::len_utf8);
        }
        out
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

/// Parses and validates the rules file's text.
pub fn parse(text: &str) -> Result<Rules, String> {
    let doc: DocumentMut = text.parse().map_err(|e| format!("not TOML: {e}"))?;
    for (key, _) in doc.as_table().iter() {
        if !SECTIONS.contains(&key) {
            return Err(format!(
                "unknown key {key:?} (expected [[rule]], [[allow]], [[binary_fixture]])"
            ));
        }
    }
    let mut rules = Vec::new();
    let mut ids = BTreeSet::new();
    for (n, table) in tables(&doc, "rule")?.into_iter().enumerate() {
        let at = format!("[[rule]] #{}", n + 1);
        exact_keys(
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
                "{at}: id {id:?} must be lowercase letters, digits, '.', '_' or '-'"
            ));
        }
        if !ids.insert(id.clone()) {
            return Err(format!("{at}: duplicate rule id {id:?}"));
        }
        let kind = match string(table, &at, "kind")?.as_str() {
            "exact" => Kind::Exact,
            "prefix" => Kind::Prefix,
            "substring" => Kind::Substring,
            other => {
                return Err(format!(
                    "{at} ({id}): kind {other:?} is not \"exact\", \"prefix\" or \"substring\""
                ));
            }
        };
        let pattern = string(table, &at, "pattern")?;
        if pattern.contains(['\n', '\r']) {
            return Err(format!("{at} ({id}): a pattern is one line"));
        }
        rules.push(Rule {
            id,
            kind,
            pattern,
            case_insensitive: boolean(table, &at, "case_insensitive")?,
            normalize_escapes: boolean(table, &at, "normalize_escapes")?,
        });
    }
    if rules.is_empty() {
        return Err("no [[rule]] entries".into());
    }
    let mut allows = Vec::new();
    let mut seen = BTreeSet::new();
    for (n, table) in tables(&doc, "allow")?.into_iter().enumerate() {
        let at = format!("[[allow]] #{}", n + 1);
        exact_keys(table, &at, &["path", "text", "reason", "owner"])?;
        let allow = Allow {
            path: relative(table, &at)?,
            text: string(table, &at, "text")?,
            reason: string(table, &at, "reason")?,
            owner: string(table, &at, "owner")?,
        };
        if !seen.insert((allow.path.clone(), allow.text.clone())) {
            return Err(format!("{at}: duplicate allow entry for {}", allow.path));
        }
        allows.push(allow);
    }
    let mut fixtures = BTreeMap::new();
    for (n, table) in tables(&doc, "binary_fixture")?.into_iter().enumerate() {
        let at = format!("[[binary_fixture]] #{}", n + 1);
        exact_keys(table, &at, &["path", "sha256", "reason"])?;
        let path = relative(table, &at)?;
        let sha = string(table, &at, "sha256")?;
        if !is_hex(&sha, 64) {
            return Err(format!(
                "{at} ({path}): sha256 must be 64 lowercase hex digits"
            ));
        }
        string(table, &at, "reason")?;
        if fixtures.insert(path.clone(), sha).is_some() {
            return Err(format!("{at}: duplicate binary fixture {path}"));
        }
    }
    Ok(Rules {
        rules,
        allows,
        fixtures,
    })
}

/// Whether `s` is exactly `len` lowercase hex digits.
pub(crate) fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn tables<'a>(doc: &'a DocumentMut, key: &str) -> Result<Vec<&'a Table>, String> {
    match doc.get(key) {
        None => Ok(Vec::new()),
        Some(Item::ArrayOfTables(array)) => Ok(array.iter().collect()),
        Some(_) => Err(format!("{key} must be an array of tables ([[{key}]])")),
    }
}

fn exact_keys(table: &Table, at: &str, keys: &[&str]) -> Result<(), String> {
    for (key, _) in table.iter() {
        if !keys.contains(&key) {
            return Err(format!("{at}: unknown field {key:?}"));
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
        return Err(format!("{at}: path {path:?} isn't a plain relative path"));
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
        {
            let folded = Folded::new(text);
            if self.rules.iter().any(|r| !r.spans_in(&folded).is_empty()) {
                return true;
            }
        }
        let escape_rules: Vec<(usize, &Rule)> = self
            .rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.normalize_escapes)
            .collect();
        if escape_rules.is_empty() {
            return false;
        }
        {
            let (joined, offsets) = normalized(text);
            let view = views::View::new(joined, offsets);
            if escape_rules
                .iter()
                .any(|&(_, r)| view.spans(r).next().is_some())
            {
                return true;
            }
        }
        {
            let view = views::collapsed(text);
            if escape_rules
                .iter()
                .any(|&(_, r)| view.spans(r).next().is_some())
            {
                return true;
            }
        }
        !encoded::scan_encoded(text, &line_starts(text), &escape_rules).is_empty()
    }

    /// Sanitizes `surface` so a failure message never discloses text matching
    /// any private rule (e.g. a flagged directory or file name).
    fn sanitize_surface(&self, surface: &str) -> String {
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
