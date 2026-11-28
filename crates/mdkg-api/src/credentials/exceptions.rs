//! The credential gate's one exception list (docs/design/xcheck.md §4):
//! the places a file may hold a credential shape, each with why and for
//! how long. The repository keeps it in `guard/credential-allowlist.toml`
//! ([`FILE`]):
//!
//! ```toml
//! [[exception]]
//! path = "scripts/export-public.sh"    # relative to the checkout's top
//! permanent = "why, for good"          # or: owner, expires and reason
//!
//! [[exception]]
//! path = "crates/x/tests/t.rs"
//! value = ["AKIA", "IOSFODNN7EXAMPLE"] # one exact synthetic credential
//! permanent = "why"
//! ```
//!
//! An entry with no `value` excuses its whole file (a detector's own
//! patterns). One with a `value` (its fragments joined, so this file holds
//! none; one key, whole) excuses only its exact finding: where the file
//! holds that key as one whole match, never inside a larger one, and only
//! the findings of that key's own shape on its line. The file is read
//! whole with every such key blanked, so a second credential beside a
//! carried fixture, or one that spans lines from it, still fails
//! ([`super::findings::find_except`]; the recorded corpus,
//! tests/fixtures/credentials/gate-corpus.json, holds the cases).
//!
//! A dated entry names its owner task (`owner = "task-…"`), its expiry
//! (`expires = YYYY-MM-DD`) and a `reason`; one past its expiry fails. An
//! entry that excuses no finding in a file the gate read is stale, and
//! fails too, so the list can't outlive what it excuses; one whose file
//! isn't there (the public export leaves some out) is absent.
//!
//! No diagnostic quotes the list: a problem names its row (`exception 3`,
//! counting `[[exception]]` rows from 1) or the file's line, and a fixed
//! reason, so a credential pasted into the list is never printed.

use mdkg_format::{NodeId, node::is_calendar_date};
use toml_edit::{DocumentMut, Item};

/// Where the repository keeps its list, relative to the checkout's top.
pub const FILE: &str = "guard/credential-allowlist.toml";

/// The list, with which entries have excused a finding so far.
#[derive(Debug, Default)]
pub struct Exceptions {
    entries: Vec<Exception>,
}

#[derive(Debug)]
struct Exception {
    /// Its row, from 1.
    row: usize,
    path: String,
    /// The exact text it excuses; `None` excuses the whole file.
    value: Option<String>,
    used: bool,
}

/// Today's date, `YYYY-MM-DD` in UTC, which a dated entry's expiry is
/// compared with.
pub fn today() -> String {
    let mut now = mdkg_format::time::rfc3339(mdkg_format::time::now_ms());
    now.truncate(10);
    now
}

impl Exceptions {
    /// The list `text` holds, checked against `today` (`YYYY-MM-DD`), or
    /// every problem with it, one per line, each naming a row or a line of
    /// the file and never its text.
    pub fn parse(text: &str, today: &str) -> Result<Exceptions, String> {
        let doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| {
            let line = e
                .span()
                .map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            match line {
                Some(line) => format!("line {line}: not valid TOML"),
                None => "not valid TOML".to_owned(),
            }
        })?;
        let mut problems = Vec::new();
        if doc.iter().any(|(k, _)| k != "exception") {
            problems.push("only [[exception]] rows belong here".to_owned());
        }
        let rows = match doc.get("exception") {
            None => None,
            Some(Item::ArrayOfTables(rows)) => Some(rows),
            Some(_) => {
                problems.push("`exception` must be [[exception]] rows".to_owned());
                None
            }
        };
        let mut entries: Vec<Exception> = Vec::new();
        for (n, table) in rows.into_iter().flat_map(|r| r.iter()).enumerate() {
            let row = n + 1;
            match entry(table, today) {
                Ok((path, value)) => {
                    if entries.iter().any(|e| e.path == path && e.value == value) {
                        problems.push(format!("exception {row}: listed twice"));
                    }
                    entries.push(Exception {
                        row,
                        path,
                        value,
                        used: false,
                    });
                }
                Err(why) => problems.push(format!("exception {row}: {why}")),
            }
        }
        if problems.is_empty() {
            Ok(Exceptions { entries })
        } else {
            Err(problems.join("\n"))
        }
    }

    /// The findings in `text`, the whole of the file at `path`, that the
    /// entries don't excuse. A whole-file entry for it excuses them all,
    /// and counts as used when there are any. Else the exact values listed
    /// for it excuse only what [`super::findings::find_except`] says they
    /// account for, read on the whole text, never line by line; each that
    /// accounts for one counts as used.
    pub fn findings(&mut self, path: &str, text: &str) -> Vec<super::Finding> {
        let whole = self
            .entries
            .iter()
            .any(|e| e.path == path && e.value.is_none());
        if whole {
            let any = !super::find(text).is_empty();
            for entry in &mut self.entries {
                if entry.path == path && entry.value.is_none() {
                    entry.used |= any;
                }
            }
            return Vec::new();
        }
        let (rows, values): (Vec<usize>, Vec<&str>) = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.path == path)
            .filter_map(|(i, e)| e.value.as_deref().map(|v| (i, v)))
            .unzip();
        let (left, used) = super::findings::find_except(text, &values);
        for (row, used) in rows.into_iter().zip(used) {
            self.entries[row].used |= used;
        }
        left
    }

    /// Each entry that has excused nothing though its file was read
    /// (`read` says which were), by row only.
    pub fn stale(&self, read: impl Fn(&str) -> bool) -> Vec<String> {
        self.entries
            .iter()
            .filter(|e| !e.used && read(&e.path))
            .map(|e| format!("exception {}", e.row))
            .collect()
    }
}

/// One `[[exception]]` row, checked: its path and exact value, or a fixed
/// reason it's refused.
fn entry(row: &toml_edit::Table, today: &str) -> Result<(String, Option<String>), String> {
    const KEYS: &[&str] = &["path", "value", "owner", "expires", "reason", "permanent"];
    if row.iter().any(|(k, _)| !KEYS.contains(&k)) {
        return Err("an unknown key".into());
    }
    let text = |key: &str| {
        row.get(key)
            .map(|v| {
                v.as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| format!("`{key}` must be a nonempty string"))
            })
            .transpose()
    };
    let path = text("path")?.ok_or("needs a `path`")?;
    if path.starts_with('/')
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err("`path` must be relative to the checkout's top".into());
    }
    let value = match row.get("value") {
        None => None,
        Some(item) => {
            let parts = item
                .as_array()
                .map(|a| a.iter().map(|v| v.as_str()).collect::<Option<Vec<_>>>())
                .and_then(|parts| {
                    parts.filter(|p| !p.is_empty() && p.iter().all(|s| !s.is_empty()))
                })
                .ok_or("`value` must be an array of nonempty strings (the value's fragments)")?;
            let value = parts.concat();
            if !super::findings::whole_key(&value) {
                return Err(
                    "`value` must be one credential key, whole, as the gate reads it".into(),
                );
            }
            Some(value)
        }
    };
    let (owner, reason) = (text("owner")?, text("reason")?);
    let expires = row.get("expires");
    if text("permanent")?.is_some() {
        if owner.is_some() || expires.is_some() || reason.is_some() {
            return Err("either permanent = \"<reason>\", or owner, expires and reason".into());
        }
    } else {
        owner
            .filter(|id| NodeId::parse(id).is_ok_and(|id| id.node_type() == "task"))
            .ok_or("needs a full owner task id, expires and reason, or permanent")?;
        reason.ok_or("a dated entry needs a `reason`")?;
        let date = expires
            .and_then(Item::as_value)
            .and_then(|v| v.as_datetime())
            .filter(|d| d.time.is_none() && d.offset.is_none())
            .and_then(|d| d.date.map(|date| date.to_string()))
            .filter(|date| is_calendar_date(date))
            .ok_or("needs an expires date (YYYY-MM-DD)")?;
        if date.as_str() < today {
            return Err("past its expiry date".into());
        }
    }
    Ok((path, value))
}

#[cfg(test)]
mod tests;
