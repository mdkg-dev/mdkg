//! The `file-size` check: no product source file holds more than
//! `limit` lines of code, except the oversized files its baseline lists,
//! each with a ceiling, a reason and an owner. The files are product
//! code under the configured packages' `src` and their other non-test targets:
//! build scripts, examples and benches. A line of code is a line with
//! code on it once comments, string contents and test items are blanked
//! (clippy's `too_many_lines` counts a function's lines the same way), so
//! editing a comment never moves a count. A listed file may not grow past
//! its ceiling, nor, with `--base`, past its own size at the base commit,
//! or the size of the file it renames; one back within the limit, or
//! gone, leaves the list.

use std::collections::{BTreeMap, BTreeSet};

use toml_edit::DocumentMut;

use super::Violation;
use super::scan::Sources;

/// The files the check measures, from one or more [`Sources`], each file
/// in one of them.
pub(super) struct Files<'a>(pub(super) Vec<&'a Sources>);

impl Files<'_> {
    /// `file`'s code, masked and stripped of test items.
    pub(super) fn get(&self, file: &str) -> Option<&[u8]> {
        self.0
            .iter()
            .find_map(|s| s.code.get(file).map(Vec::as_slice))
    }

    fn code(&self) -> impl Iterator<Item = (&String, &Vec<u8>)> {
        self.0.iter().flat_map(|s| s.code.iter())
    }

    fn contains(&self, file: &str) -> bool {
        self.0.iter().any(|s| s.code.contains_key(file))
    }
}

/// Whether `after` is a rename of `before`, by git's default rename
/// threshold over lines of code: at least half of the larger file's lines
/// of code (as a multiset, trimmed) appear in both. Both are masked and
/// stripped of test items, as [`code_lines`] counts, so shared comments,
/// strings or tests alone never make a rename.
pub(super) fn renamed(before: &[u8], after: &[u8]) -> bool {
    let lines = |code: &[u8]| {
        let mut counts: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
        for line in code.split(|&c| c == b'\n').map(<[u8]>::trim_ascii) {
            if !line.is_empty() {
                *counts.entry(line.to_vec()).or_insert(0) += 1;
            }
        }
        counts
    };
    let (a, b) = (lines(before), lines(after));
    let total = |c: &BTreeMap<Vec<u8>, usize>| c.values().sum::<usize>();
    let keys: BTreeSet<&Vec<u8>> = a.keys().filter(|k| b.contains_key(*k)).collect();
    let shared: usize = keys.into_iter().map(|k| a[k].min(b[k])).sum();
    let larger = total(&a).max(total(&b));
    larger > 0 && shared * 2 >= larger
}

/// A file's lines of code: `code` is its text masked and stripped of
/// test items ([`super::scan::Sources`]' `code`).
pub(super) fn code_lines(code: &[u8]) -> usize {
    code.split(|&c| c == b'\n')
        .filter(|line| line.iter().any(|c| !c.is_ascii_whitespace()))
        .count()
}

/// `file-size.toml`'s rules: the limit, and each listed oversized file's
/// ceiling.
#[derive(Default)]
pub(super) struct Sizes {
    pub(super) limit: usize,
    pub(super) files: BTreeMap<String, usize>,
}

impl Sizes {
    /// `limit = <lines>` and `[[oversized]]` rows naming a `file`, its
    /// `lines` (its ceiling, above the limit) and a `reason`; a file is
    /// listed once. Ownership is checked by the caller.
    pub(super) fn parse(doc: &DocumentMut) -> Result<Self, String> {
        let limit = doc
            .get("limit")
            .and_then(|v| v.as_integer())
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or("needs `limit`, the most lines of code a file may hold")?;
        let mut files = BTreeMap::new();
        let rows = match doc.get("oversized") {
            None => return Ok(Self { limit, files }),
            Some(rows) => rows
                .as_array_of_tables()
                .ok_or("`oversized` must be [[oversized]] entries")?,
        };
        for row in rows {
            let file = row
                .get("file")
                .and_then(|v| v.as_str())
                .ok_or("an [[oversized]] names no file")?;
            if row
                .get("reason")
                .and_then(|v| v.as_str())
                .is_none_or(|v| v.trim().is_empty())
            {
                return Err(format!("{file} needs a reason"));
            }
            let lines = row
                .get("lines")
                .and_then(|v| v.as_integer())
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| format!("{file} needs `lines`, its ceiling"))?;
            if lines <= limit {
                return Err(format!(
                    "{file}'s ceiling {lines} is within the limit {limit}: remove its entry"
                ));
            }
            if files.insert(file.to_owned(), lines).is_some() {
                return Err(format!("{file} is listed twice"));
            }
        }
        Ok(Self { limit, files })
    }

    /// What grew against `base`: a higher limit, a higher ceiling, or a
    /// newly listed file, less the files `moved` (rows whose every field
    /// but `file` matches one the base listed and HEAD doesn't).
    pub(super) fn growth(&self, base: &Self, moved: &mut dyn FnMut(&str) -> bool) -> Vec<String> {
        let mut grown = Vec::new();
        if self.limit > base.limit {
            grown.push(format!("limit = {}", self.limit));
        }
        for (file, &lines) in &self.files {
            let grew = match base.files.get(file) {
                Some(&old) => lines > old,
                None => !moved(file),
            };
            if grew {
                grown.push(format!("{file} = {lines}"));
            }
        }
        grown
    }
}

/// The differences between the files' sizes and the baseline `name`'s
/// rules.
pub(super) fn check(name: &str, files: &Files<'_>, sizes: &Sizes) -> Vec<Violation> {
    let at = |file: &str, entry: Option<String>, message: String| Violation {
        rule: name.to_owned(),
        path: Some(file.to_owned()),
        line: None,
        entry,
        message,
    };
    let limit = sizes.limit;
    let mut wrong = Vec::new();
    for (file, text) in files.code() {
        let lines = code_lines(text);
        match sizes.files.get(file) {
            None if lines > limit => wrong.push(at(
                file,
                None,
                format!(
                    "{file} has {lines} lines of code, over the {limit} {name} allows: split it"
                ),
            )),
            Some(&ceiling) if lines > ceiling => wrong.push(at(
                file,
                Some(format!("{file} = {ceiling}")),
                format!(
                    "{file} has {lines} lines of code, more than its {ceiling} in {name}: an \
                     oversized file doesn't grow, so split it"
                ),
            )),
            Some(&ceiling) if lines <= limit => wrong.push(at(
                file,
                Some(format!("{file} = {ceiling}")),
                format!(
                    "{file} has {lines} lines of code, within the limit {limit}: remove its \
                     entry from {name} (the list only shrinks)"
                ),
            )),
            _ => {}
        }
    }
    for (file, ceiling) in &sizes.files {
        if !files.contains(file) {
            wrong.push(at(
                file,
                Some(format!("{file} = {ceiling}")),
                format!("{file} isn't a source file it measures now: remove its entry from {name}"),
            ));
        }
    }
    wrong
}
