//! Dated dependencies on work that will replace a temporary path.

use std::collections::{BTreeMap, BTreeSet};

use mdkg_format::NodeId;
use toml_edit::DocumentMut;

use super::baseline::{Entry, Ownership};
use super::{Violation, scan};

type Key = (String, String);

#[derive(Default)]
pub(super) struct Rows(BTreeMap<Key, String>);

impl Rows {
    pub(super) fn parse(doc: &DocumentMut, ownership: &mut Ownership<'_>) -> Result<Self, String> {
        let mut out = BTreeMap::new();
        for (key, rows) in doc.iter() {
            if key != "interim" {
                return Err(format!("unexpected key {key}"));
            }
            let rows = rows
                .as_array_of_tables()
                .ok_or("expected [[interim]] rows")?;
            for row in rows {
                let field = |key| {
                    row.get(key)
                        .and_then(|item| item.as_str())
                        .filter(|value| !value.is_empty())
                        .ok_or_else(|| format!("interim row needs {key}"))
                };
                let file = field("file")?;
                let marker = field("marker")?;
                let successor = field("successor")?;
                let (matched, id) = marker_at(marker).ok_or("invalid interim marker")?;
                if matched != marker
                    || !NodeId::parse(successor).is_ok_and(|id| id.node_type() == "task")
                    || !successor.starts_with(id)
                {
                    return Err(format!("{file}: marker must name its successor task"));
                }
                let key = (file.to_owned(), marker.to_owned());
                if out.insert(key, successor.to_owned()).is_some() {
                    return Err(format!("{file}: {marker} is listed twice"));
                }
                if row.contains_key("permanent") {
                    return Err(format!("{file}: {marker} needs owner and expires"));
                }
                ownership.check(Entry::Row(format!("{file}: {marker}")), row)?;
            }
        }
        Ok(Self(out))
    }

    pub(super) fn growth(&self, base: &Self) -> Vec<String> {
        self.0
            .iter()
            .filter(|(key, successor)| base.0.get(*key) != Some(*successor))
            .map(|((file, marker), _)| format!("{file}: {marker}"))
            .collect()
    }

    pub(super) fn compare(&self, rule: &str, sources: &scan::Sources) -> Vec<Violation> {
        let mut found = Vec::new();
        let mut remaining: BTreeSet<_> = self
            .0
            .keys()
            .map(|(f, m)| (f.as_str(), m.as_str()))
            .collect();
        for (file, raw) in &sources.raw {
            // Reuse the product scan. Only lex a second time when the
            // raw file could contain a complete marker.
            if !raw
                .match_indices("until ")
                .any(|(at, _)| marker_at(&raw[at..]).is_some())
            {
                continue;
            }
            let breaks: Vec<_> = raw.match_indices('\n').map(|(at, _)| at).collect();
            for (at, payload) in scan::interim_text(raw) {
                for (offset, _) in payload.match_indices("until ") {
                    if offset > 0 && payload.as_bytes()[offset - 1].is_ascii_alphanumeric() {
                        continue;
                    }
                    let Some((marker, _)) = marker_at(&payload[offset..]) else {
                        continue;
                    };
                    if !remaining.remove(&(file, marker)) {
                        found.push(violation(
                            rule,
                            file,
                            marker,
                            Some(1 + breaks.partition_point(|&end| end < at + offset)),
                            "unlisted interim marker",
                        ));
                    }
                }
            }
        }
        found.extend(remaining.into_iter().map(|(file, marker)| {
            violation(rule, file, marker, None, "listed interim marker is gone")
        }));
        found
    }
}

fn violation(
    rule: &str,
    file: &str,
    marker: &str,
    line: Option<usize>,
    message: &str,
) -> Violation {
    Violation {
        rule: rule.to_owned(),
        path: Some(file.to_owned()),
        line,
        entry: Some(marker.to_owned()),
        message: format!("{message}: {marker}"),
    }
}

/// The marker at the start of a comment or literal fragment, through its task.
fn marker_at(text: &str) -> Option<(&str, &str)> {
    let rest = text.strip_prefix("until ")?;
    let (id, named) = if rest.starts_with("task-") {
        (rest, false)
    } else {
        let (slice, id) = rest.split_once(" (")?;
        if slice.is_empty()
            || !slice
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
        {
            return None;
        }
        (id, true)
    };
    let suffix = id.strip_prefix("task-")?;
    let len = suffix
        .bytes()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == b'-')
        .count();
    let token = &suffix[..len];
    if !token.starts_with(|c: char| c.is_ascii_digit())
        || token.ends_with('-')
        || !token.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
    {
        return None;
    }
    let id_len = "task-".len() + len;
    if named && id.as_bytes().get(id_len) != Some(&b')') {
        return None;
    }
    let end = text.len() - id.len() + id_len + usize::from(named);
    Some((&text[..end], &id[..id_len]))
}
