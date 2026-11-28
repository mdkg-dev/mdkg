//! Pairs each product expectation with a dated or permanent guard row.

use std::collections::BTreeSet;

use toml_edit::{DocumentMut, TableLike};

use super::baseline::{Entry, Ownership};
use super::{Violation, methods, scan};

const LINT: &[u8] = b"clippy::disallowed_methods";
const SPAWN: &str = "Command::new:";

#[derive(Default)]
pub(super) struct Rows {
    expects: BTreeSet<(String, String)>,
    pub(super) calls: methods::Rows,
}

impl Rows {
    pub(super) fn parse(doc: &DocumentMut, ownership: &mut Ownership<'_>) -> Result<Self, String> {
        let mut out = Self::default();
        for (key, rows) in doc.iter() {
            if key == "call" {
                for row in rows.as_array_of_tables().ok_or("expected [[call]] rows")? {
                    out.read_calls(row, "sites", false, ownership)?;
                }
                continue;
            }
            if key != "expect" {
                return Err(format!("unexpected key {key}"));
            }
            for row in rows
                .as_array_of_tables()
                .ok_or("expected [[expect]] rows")?
            {
                let file = field(row, "file")?;
                let reason = field(row, "reason")?;
                if reason.starts_with(SPAWN) {
                    return Err(format!(
                        "{file}: command expectations belong in spawn-allowlist.toml"
                    ));
                }
                out.insert(file, reason, row, ownership)?;
            }
        }
        Ok(out)
    }

    pub(super) fn read_spawn(
        &mut self,
        doc: &DocumentMut,
        ownership: &mut Ownership<'_>,
    ) -> Result<(), String> {
        let Some(sites) = doc.get("site") else {
            return Ok(());
        };
        for row in sites.as_array_of_tables().ok_or("expected [[site]] rows")? {
            if row.get("clippy_calls").is_some() {
                self.read_calls(row, "clippy_calls", true, ownership)?;
            }
            let Some(reasons) = row.get("clippy") else {
                continue;
            };
            let file = field(row, "file")?;
            for reason in reasons
                .as_array()
                .ok_or("clippy must list expectation reasons")?
            {
                let reason = reason
                    .as_str()
                    .filter(|r| r.starts_with(SPAWN))
                    .ok_or("a spawn expectation reason must start with Command::new:")?;
                self.insert(file, reason, row, ownership)?;
            }
        }
        Ok(())
    }

    fn read_calls(
        &mut self,
        row: &dyn TableLike,
        key: &str,
        spawn: bool,
        ownership: &mut Ownership<'_>,
    ) -> Result<(), String> {
        let file = field(row, "file")?;
        let target_os = row
            .get("target_os")
            .map(|value| {
                value
                    .as_str()
                    .filter(|os| matches!(*os, "linux" | "macos"))
                    .ok_or_else(|| format!("{file}: target_os must name a supported OS"))
            })
            .transpose()?;
        let sites = row
            .get(key)
            .and_then(|item| item.as_array())
            .filter(|sites| !sites.is_empty())
            .ok_or_else(|| format!("{file}: {key} needs call sites"))?;
        for site in sites {
            let site = site.as_str().ok_or("expected a call site string")?;
            if methods::Rows::is_spawn(site) != spawn {
                return Err(format!(
                    "{file}: command call sites belong in spawn-allowlist.toml"
                ));
            }
            let entry = self.calls.insert(file, site, target_os)?;
            ownership.check(Entry::Row(entry), row)?;
        }
        Ok(())
    }

    fn insert(
        &mut self,
        file: &str,
        reason: &str,
        row: &dyn TableLike,
        ownership: &mut Ownership<'_>,
    ) -> Result<(), String> {
        if !self.expects.insert((file.to_owned(), reason.to_owned())) {
            return Err(format!("{file}: expectation {reason:?} is listed twice"));
        }
        ownership.check(Entry::Row(format!("{file}: {reason}")), row)
    }

    pub(super) fn growth(&self, base: &Self) -> Vec<String> {
        self.expects
            .difference(&base.expects)
            .map(|(file, reason)| format!("{file}: {reason}"))
            .chain(self.calls.growth(&base.calls))
            .collect()
    }

    pub(super) fn compare(&self, rule: &str, sources: &scan::Sources) -> Vec<Violation> {
        let mut found = self.calls.stale(rule, sources);
        let mut remaining = self
            .expects
            .iter()
            .map(|(file, reason)| (file.as_str(), reason.as_str()))
            .collect::<BTreeSet<_>>();
        for (file, code) in &sources.code {
            let Some(raw) = sources.raw.get(file) else {
                continue;
            };
            if !raw.contains("disallowed_methods") {
                continue;
            }
            for (offset, reason) in expectations(code, raw) {
                let line = 1 + code[..offset].iter().filter(|&&c| c == b'\n').count();
                let message = match reason {
                    Some(reason) if remaining.remove(&(file, reason)) => continue,
                    Some(reason) => format!("#[expect] reason {reason:?} has no guard row"),
                    None => "#[expect(clippy::disallowed_methods)] needs a reason".to_owned(),
                };
                found.push(violation(rule, file, Some(line), reason, message));
            }
        }
        found.extend(remaining.into_iter().map(|(file, reason)| {
            violation(
                rule,
                file,
                None,
                Some(reason),
                format!("guard row {reason:?} has no #[expect]"),
            )
        }));
        found
    }
}

fn field<'a>(row: &'a dyn TableLike, key: &str) -> Result<&'a str, String> {
    row.get(key)
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("expectation row needs {key}"))
}

fn violation(
    rule: &str,
    file: &str,
    line: Option<usize>,
    reason: Option<&str>,
    message: String,
) -> Violation {
    Violation {
        rule: rule.to_owned(),
        path: Some(file.to_owned()),
        line,
        entry: reason.map(str::to_owned),
        message,
    }
}

fn expectations<'a>(code: &[u8], raw: &'a str) -> Vec<(usize, Option<&'a str>)> {
    let mut out = Vec::new();
    for (offset, byte) in code.iter().enumerate() {
        if *byte != b'#' {
            continue;
        }
        let mut open = scan::space(code, offset + 1);
        if code.get(open) == Some(&b'!') {
            open = scan::space(code, open + 1);
        }
        if code.get(open) != Some(&b'[') {
            continue;
        }
        let attr = &code[..scan::matching(code, open, b'[', b']')];
        for at in scan::find(&attr[open + 1..], "expect", true) {
            let start = scan::space(attr, open + 1 + at + "expect".len());
            if attr.get(start) != Some(&b'(') {
                continue;
            }
            let end = scan::matching(attr, start, b'(', b')').saturating_sub(1);
            let args = &attr[start + 1..end];
            if !args.split(|&c| c == b',').any(|arg| {
                arg.iter()
                    .copied()
                    .filter(|c| !c.is_ascii_whitespace())
                    .eq(LINT.iter().copied())
            }) {
                continue;
            }
            let reason = scan::find(args, "reason", true)
                .into_iter()
                .find_map(|key| {
                    let eq = scan::space(args, key + "reason".len());
                    if args.get(eq) != Some(&b'=') {
                        return None;
                    }
                    let index = args[eq + 1..].iter().position(|&c| c == b'"')? + eq + 1;
                    let close = args[index + 1..].iter().position(|&c| c == b'"')? + index + 1;
                    raw.get(start + index + 2..start + close + 1)
                        .filter(|s| !s.trim().is_empty())
                });
            out.push((offset, reason));
        }
    }
    out
}
