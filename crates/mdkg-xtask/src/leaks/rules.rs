//! The private leak rules (`scripts/export-private-rules.toml`), read with
//! `toml_edit` and matched with plain string search: no regular
//! expressions.
//!
//! The file holds three arrays of tables, and nothing else:
//!
//! - `[[rule]]`: `id` (unique; lowercase letters, digits, `.`, `_`, `-`),
//!   `kind` (`"exact"` or `"prefix"`), `pattern`, `case_insensitive` and
//!   `normalize_escapes`.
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
//! the match isn't one, and likewise for its last character and the one
//! after. `prefix` checks the start only. `case_insensitive` folds ASCII
//! case. `normalize_escapes` also searches a view of the text with split-string seams removed and a view with whitespace seams
//! collapsed to a single space.

use std::collections::{BTreeMap, BTreeSet};

use toml_edit::{DocumentMut, Item, Table};

mod views;
pub use views::normalized;

/// How a rule's pattern matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The whole pattern, not continuing a word at either end.
    Exact,
    /// The pattern, not continuing a word at its start.
    Prefix,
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

impl Rule {
    fn needle(&self) -> String {
        if self.case_insensitive {
            self.pattern.to_ascii_lowercase()
        } else {
            self.pattern.clone()
        }
    }

    /// The byte spans in `hay` (ASCII-lowercased already when the rule
    /// folds case) where the rule matches. Every occurrence is tried,
    /// overlapping ones too: one the word edges reject doesn't hide the
    /// next.
    pub(crate) fn spans(&self, hay: &str) -> Vec<(usize, usize)> {
        let needle = self.needle();
        let bytes = hay.as_bytes();
        let word = |b: u8| b.is_ascii_alphanumeric();
        let first = needle.as_bytes().first().copied().is_some_and(word);
        let last = needle.as_bytes().last().copied().is_some_and(word);
        let mut out = Vec::new();
        if needle.is_empty() {
            return out;
        }
        let mut from = 0;
        while let Some(found) = hay[from..].find(needle.as_str()) {
            let (start, end) = (from + found, from + found + needle.len());
            let open = !first || start == 0 || !word(bytes[start - 1]);
            let close =
                self.kind == Kind::Prefix || !last || end == bytes.len() || !word(bytes[end]);
            if open && close {
                out.push((start, end));
            }
            // On to the next character after this occurrence's start.
            from = start + hay[start..].chars().next().map_or(1, char::len_utf8);
        }
        out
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
            other => {
                return Err(format!(
                    "{at} ({id}): kind {other:?} is neither \"exact\" nor \"prefix\""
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

impl Rules {
    /// Every match in `text` that no exception allows. `surface` names
    /// where it was found; `path` is the file's path for the exceptions
    /// (none apply when it's `None`: an entry name or an MCP answer).
    pub fn scan(&self, surface: &str, path: Option<&str>, text: &str) -> Vec<Finding> {
        let lower = text.to_ascii_lowercase();
        let views = self.rules.iter().any(|r| r.normalize_escapes).then(|| {
            let (joined, offsets) = normalized(text);
            [views::View::new(joined, offsets), views::collapsed(text)]
        });
        let bytes = text.as_bytes();
        let breaks = bytes.iter().enumerate().filter_map(|(index, &byte)| {
            let newline = byte == b'\n' || (byte == b'\r' && bytes.get(index + 1) != Some(&b'\n'));
            newline.then_some(index + 1)
        });
        let lines: Vec<_> = std::iter::once(0).chain(breaks).collect();
        let mut allows: Vec<_> = self
            .allows
            .iter()
            .filter(|allow| path == Some(allow.path.as_str()))
            .map(|allow| (allow.text.as_str(), None, BTreeSet::new()))
            .collect();
        let mut found = BTreeSet::new();
        for rule in &self.rules {
            let hay = if rule.case_insensitive { &lower } else { text };
            let mut hits: BTreeSet<_> = rule.spans(hay).into_iter().collect();
            if rule.normalize_escapes
                && let Some(views) = &views
            {
                for view in views {
                    hits.extend(view.spans(rule));
                }
            }
            for (start, end) in hits {
                let first = lines.partition_point(|&offset| offset <= start);
                let last = lines.partition_point(|&offset| offset < end);
                let covering = (first..=last)
                    .map(|number| {
                        let offset = lines[number - 1];
                        let line = &text[offset..lines.get(number).copied().unwrap_or(text.len())];
                        let line = line.trim_end_matches(['\r', '\n']);
                        allows
                            .iter()
                            .position(|(allowed, bound, used)| {
                                (*allowed == line || *allowed == line.trim())
                                    && bound.is_none_or(|bound| bound == number)
                                    && !used.contains(rule.id.as_str())
                            })
                            .map(|index| (index, number))
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(covering) = covering
                    && covering
                        .iter()
                        .map(|&(index, _)| index)
                        .collect::<BTreeSet<_>>()
                        .len()
                        == covering.len()
                {
                    // One line occurrence can contain hits from different rules.
                    for (index, number) in covering {
                        allows[index].1 = Some(number);
                        allows[index].2.insert(rule.id.as_str());
                    }
                    continue;
                }
                found.insert(Finding {
                    surface: surface.to_owned(),
                    line: first,
                    rule: rule.id.clone(),
                });
            }
        }
        found.into_iter().collect()
    }
}
