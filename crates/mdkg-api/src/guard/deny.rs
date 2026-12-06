//! Ratchet the offline cargo-deny policy and its dated exceptions.

use std::collections::{BTreeMap, BTreeSet};

use toml_edit::{Datetime, Decor, DocumentMut, InlineTable, TableLike, Value};

use super::baseline::{Entry, Ownership, normalized};

const CRATES_IO: &str = "https://github.com/rust-lang/crates.io-index";

#[derive(Default)]
pub(super) struct Policy {
    entries: BTreeSet<String>,
    levels: BTreeMap<String, LintLevel>,
}

// Ordered by how much policy each setting relaxes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LintLevel {
    Deny,
    Warn,
    Allow,
}

impl LintLevel {
    fn name(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Warn => "warn",
            Self::Allow => "allow",
        }
    }
}

impl Policy {
    fn settings(doc: &DocumentMut) -> Result<Self, String> {
        let mut policy = Self::default();
        let get = |section, field| doc.get(section).and_then(|item| item.get(field));
        if let Some(allowed) = get("licenses", "allow") {
            for license in allowed.as_array().ok_or("licenses.allow needs an array")? {
                let license = license
                    .as_str()
                    .ok_or("licenses.allow needs license strings")?;
                policy.entries.insert(format!("licenses.allow {license:?}"));
            }
        }
        // The defaults match cargo-deny's parser. Removing a stricter
        // explicit setting must count as growth as well.
        for (section, field, default) in [
            ("sources", "unknown-registry", LintLevel::Warn),
            ("sources", "unknown-git", LintLevel::Warn),
            ("bans", "wildcards", LintLevel::Allow),
            ("bans", "multiple-versions", LintLevel::Warn),
        ] {
            let level = match get(section, field) {
                None => default,
                Some(value) => match value.as_str() {
                    Some("deny") => LintLevel::Deny,
                    Some("warn") => LintLevel::Warn,
                    Some("allow") => LintLevel::Allow,
                    _ => return Err(format!("{section}.{field} needs deny, warn or allow")),
                },
            };
            policy.levels.insert(format!("{section}.{field}"), level);
        }
        for (section, field, weaker) in [
            ("graph", "all-features", false),
            ("bans", "allow-wildcard-paths", true),
        ] {
            let value = match get(section, field) {
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| format!("{section}.{field} needs a boolean"))?,
                None => false,
            };
            if value == weaker {
                policy
                    .entries
                    .insert(format!("{section}.{field} = {value}"));
            }
        }
        Ok(policy)
    }

    pub(super) fn growth(&self, base: &Self) -> Vec<String> {
        let mut grown: Vec<_> = self.entries.difference(&base.entries).cloned().collect();
        grown.extend(self.levels.iter().filter_map(|(field, level)| {
            let previous = base.levels.get(field)?;
            (level > previous).then(|| format!("{field} = {}", level.name()))
        }));
        grown
    }
}

pub(super) fn parse(doc: &DocumentMut, ownership: &mut Ownership<'_>) -> Result<Policy, String> {
    let mut policy = Policy::settings(doc)?;
    let mut check = |label: &str, mut row: Value, note: Option<&str>| {
        if let Some(table) = row.as_inline_table_mut() {
            table.remove("reason");
        }
        let entry = format!("{label} {}", normalized(row));
        if !policy.entries.insert(entry.clone()) {
            return Err(format!("{entry} is listed twice"));
        }
        let terms = note
            .and_then(|note| note.strip_prefix("exception:"))
            .unwrap_or_default()
            .split_whitespace()
            .collect::<Vec<_>>();
        let word_after = |key| terms.windows(2).find(|w| w[0] == key).map(|w| w[1]);
        let (Some(owner), Some(expires)) = (
            word_after("owner"),
            word_after("expires").and_then(|date| date.parse::<Datetime>().ok()),
        ) else {
            return Err(format!(
                "{label} needs an exception: owner <task id> expires <YYYY-MM-DD>"
            ));
        };
        let lifetime: InlineTable = [
            ("owner", Value::from(owner)),
            ("expires", Value::from(expires)),
        ]
        .into_iter()
        .collect();
        ownership.check(Entry::Row(entry), &lifetime)
    };

    if let Some(bans) = doc.get("bans").and_then(|item| item.as_table_like()) {
        if let Some(rows) = bans.get("deny") {
            for row in rows.as_array().into_iter().flat_map(|rows| rows.iter()) {
                if let Some(row) = row.as_inline_table()
                    && row
                        .get("wrappers")
                        .and_then(|v| v.as_array())
                        .is_some_and(|v| !v.is_empty())
                {
                    check(
                        "bans.deny wrappers",
                        Value::InlineTable(row.clone()),
                        row.get("reason").and_then(|v| v.as_str()),
                    )?;
                }
            }
            for row in rows
                .as_array_of_tables()
                .into_iter()
                .flat_map(|rows| rows.iter())
            {
                if row
                    .get("wrappers")
                    .and_then(|v| v.as_array())
                    .is_some_and(|v| !v.is_empty())
                {
                    check(
                        "bans.deny wrappers",
                        Value::InlineTable(row.clone().into_inline_table()),
                        row.get("reason").and_then(|v| v.as_str()),
                    )?;
                }
            }
        }
        check_rows(bans, "bans", &["allow", "skip", "skip-tree"], &mut check)?;
    }
    if let Some(licenses) = doc.get("licenses").and_then(|item| item.as_table_like()) {
        check_rows(licenses, "licenses", &["exceptions", "clarify"], &mut check)?;
        if let Some(private) = licenses
            .get("private")
            .and_then(|item| item.as_table_like())
        {
            if private.get("ignore").and_then(|v| v.as_bool()) == Some(true) {
                return Err("licenses.private.ignore bypasses checks for whole packages; use dated exceptions per package".into());
            }
            check_rows(private, "licenses.private", &["ignore-sources"], &mut check)?;
        }
    }
    if let Some(graph) = doc.get("graph").and_then(|item| item.as_table_like()) {
        check_rows(graph, "graph", &["exclude"], &mut check)?;
    }
    if let Some(sources) = doc.get("sources").and_then(|item| item.as_table_like()) {
        check_rows(
            sources,
            "sources",
            &["allow-git", "allow-registry", "private"],
            &mut check,
        )?;
        if let Some(orgs) = sources
            .get("allow-org")
            .and_then(|item| item.as_table_like())
        {
            check_rows(
                orgs,
                "sources.allow-org",
                &["github", "gitlab", "bitbucket"],
                &mut check,
            )?;
        }
    }
    Ok(policy)
}

fn check_rows(
    table: &dyn TableLike,
    section: &str,
    keys: &[&str],
    check: &mut impl FnMut(&str, Value, Option<&str>) -> Result<(), String>,
) -> Result<(), String> {
    for key in keys {
        let Some(rows) = table.get(key) else { continue };
        let label = format!("{section}.{key}");
        for row in rows.as_array().into_iter().flat_map(|rows| rows.iter()) {
            if label == "sources.allow-registry" && row.as_str() == Some(CRATES_IO) {
                continue;
            }
            check(&label, row.clone(), note(row.decor()))?;
        }
        for row in rows
            .as_array_of_tables()
            .into_iter()
            .flat_map(|rows| rows.iter())
        {
            check(
                &label,
                Value::InlineTable(row.clone().into_inline_table()),
                note(row.decor()),
            )?;
        }
    }
    Ok(())
}

/// Native rows without a reason field put the lifetime on the line above.
fn note(decor: &Decor) -> Option<&str> {
    decor
        .prefix()?
        .as_str()?
        .trim_end()
        .lines()
        .last()?
        .trim()
        .strip_prefix("# ")
}

#[cfg(test)]
mod tests {
    use super::super::{Check, baseline::Baseline};

    #[test]
    fn deny_exceptions_need_an_owner_and_current_expiry() {
        let cfg = |reason: &str| {
            format!(
                "[bans]\ndeny = [{{ crate = \"banned\", wrappers = [\"shim\"], reason = \"{reason}\" }}]"
            )
        };
        let owner = "task-0192f3a4-0000-7000-8000-00000000c127";
        let exceptions = |text: &str| {
            Baseline::parse(
                Check::DenyExceptions,
                "deny.toml",
                text,
                Some("2026-11-25"),
                None,
            )
        };
        let invalid = cfg("just this wrapper");
        assert!(
            exceptions(&invalid)
                .err()
                .expect("missing owner")
                .to_string()
                .contains("owner")
        );
        let expired = cfg(&format!("exception: owner {owner} expires 2026-11-24"));
        assert!(
            exceptions(&expired).unwrap().1[0]
                .message
                .contains("expired")
        );
        let current = cfg(&format!("exception: owner {owner} expires 2026-11-25"));
        assert!(exceptions(&current).unwrap().1.is_empty());
        let registry = "[sources]\nallow-git = [\"https://fixture.invalid/lib\"]";
        assert!(
            exceptions(registry)
                .err()
                .expect("missing owner")
                .to_string()
                .contains("owner")
        );
        let license = "[[licenses.exceptions]]\ncrate = \"old-licence\"\nallow = [\"MIT\"]\n";
        let license = format!("# exception: owner {owner} expires 2026-11-25\n{license}");
        assert!(exceptions(&license).unwrap().1.is_empty());
    }
}
