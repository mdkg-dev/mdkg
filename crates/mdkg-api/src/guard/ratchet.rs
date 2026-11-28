//! The guard's ratchets: each compares what the code has with a baseline
//! file, and each baseline only shrinks. A site, module or command the
//! baseline doesn't allow fails, and so does an entry the code no longer
//! needs: whoever removes a site lowers its count.

use std::collections::BTreeMap;

use super::Violation;
use super::scan::{self, Site};

/// An allowlist's entries ([`allowlist`]): each file's site count by
/// function.
pub type Allowlist = BTreeMap<String, BTreeMap<String, usize>>;

/// The entries of the allowlist `name` (its file name), from its text.
/// Each `[[site]]` names a file, a reason, and `functions = {
/// name = count }` with every count above zero; a file is listed once.
/// A host reads its own allowlists' rows through this, and compares them
/// with its sites through [`compare`].
pub fn allowlist(name: &str, doc: &toml_edit::DocumentMut) -> Result<Allowlist, Vec<Violation>> {
    let mut out = BTreeMap::new();
    let mut wrong = Vec::new();
    // No `[[site]]` at all: the list has shrunk to empty.
    let sites = match doc.get("site") {
        None => return Ok(out),
        Some(s) => s.as_array_of_tables().ok_or_else(|| {
            vec![baseline(
                name,
                format!("{name}: `site` must be [[site]] entries"),
            )]
        })?,
    };
    for t in sites {
        let Some(file) = t.get("file").and_then(|v| v.as_str()).map(str::to_string) else {
            wrong.push(baseline(name, format!("{name}: a [[site]] names no file")));
            continue;
        };
        if t.get("reason")
            .and_then(|v| v.as_str())
            .is_none_or(|v| v.trim().is_empty())
        {
            wrong.push(baseline(name, format!("{name}: {file} needs a reason")));
        }
        let Some(table) = t.get("functions").and_then(|v| v.as_inline_table()) else {
            wrong.push(baseline(
                name,
                format!("{name}: {file} needs `functions = {{ name = count }}`"),
            ));
            continue;
        };
        let mut counts = BTreeMap::new();
        for (f, v) in table.iter() {
            match v.as_integer().map(usize::try_from) {
                Some(Ok(n)) if n > 0 => {
                    counts.insert(f.to_string(), n);
                }
                Some(Ok(_)) => wrong.push(baseline(
                    name,
                    format!("{name}: {file}'s {f} has count 0: remove it"),
                )),
                _ => wrong.push(baseline(
                    name,
                    format!("{name}: {file}'s {f} needs a count above 0"),
                )),
            }
        }
        if counts.is_empty() {
            wrong.push(baseline(name, format!("{name}: {file} lists no functions")));
        }
        if out.insert(file.clone(), counts).is_some() {
            wrong.push(baseline(name, format!("{name}: {file} is listed twice")));
        }
    }
    if wrong.is_empty() {
        Ok(out)
    } else {
        Err(wrong)
    }
}

/// A violation of the baseline file `name` itself.
fn baseline(name: &str, message: String) -> Violation {
    Violation {
        rule: name.to_string(),
        path: None,
        line: None,
        entry: None,
        message,
    }
}

/// The differences between `found` and `allowed`, the allowlist `name`.
pub fn compare(
    name: &str,
    found: &BTreeMap<String, Vec<Site>>,
    allowed: &Allowlist,
) -> Vec<Violation> {
    let at = |file: &str, line: Option<usize>, entry: Option<String>, message: String| Violation {
        rule: name.to_string(),
        path: Some(file.to_string()),
        line,
        entry,
        message,
    };
    let mut wrong = Vec::new();
    for (file, list) in found {
        let Some(allow) = allowed.get(file) else {
            wrong.push(at(
                file,
                list.first().map(|(l, _)| *l),
                None,
                format!(
                    "{file} has {} site(s) at {list:?} and isn't in {name}: avoid it, or add an \
                     entry with a reason and an owner",
                    list.len()
                ),
            ));
            continue;
        };
        let mut by_fn: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (line, f) in list {
            by_fn.entry(f).or_default().push(*line);
        }
        for (f, lines) in &by_fn {
            match allow.get(*f) {
                None => wrong.push(at(
                    file,
                    lines.first().copied(),
                    None,
                    format!(
                        "{file}: {f} has {} site(s) at lines {lines:?}, and {name} lists none \
                         there: avoid it, or add it to the entry's functions (and its reason)",
                        lines.len()
                    ),
                )),
                Some(&n) if lines.len() > n => wrong.push(at(
                    file,
                    lines.get(n).copied(),
                    Some(format!("{f} = {n}")),
                    format!(
                        "{file}: {f} has {} site(s) at lines {lines:?}, more than the {n} {name} \
                         allows",
                        lines.len()
                    ),
                )),
                Some(&n) if lines.len() < n => wrong.push(at(
                    file,
                    lines.first().copied(),
                    Some(format!("{f} = {n}")),
                    format!(
                        "{file}: {f} has {} site(s), fewer than {name}'s {n}: lower its count \
                         (the list only shrinks)",
                        lines.len()
                    ),
                )),
                Some(_) => {}
            }
        }
        for (f, n) in allow {
            if !by_fn.contains_key(f.as_str()) {
                wrong.push(at(
                    file,
                    None,
                    Some(format!("{f} = {n}")),
                    format!("{file}: {f} has no sites left: remove it from {name}"),
                ));
            }
        }
    }
    for file in allowed.keys() {
        if !found.contains_key(file) {
            wrong.push(at(
                file,
                None,
                Some(file.clone()),
                format!("{file} has no sites left: remove its entry from {name}"),
            ));
        }
    }
    wrong
}

/// A timer baseline entry's mark on its service's reconcile pass: the
/// function holding the one timed wait the service runs to recover what
/// its events missed. The entry names the service separately from the owner
/// task responsible for retiring the exception.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reconcile {
    pub file: String,
    pub function: String,
    pub service: String,
}

/// The reconcile marks in the allowlist `name` (its file name), from its
/// text: a `[[site]]`'s `reconcile = "<function>"`, naming one of the
/// entry's functions whose count is 1. `allowed` is the list as
/// [`allowlist`] read it.
pub(super) fn reconcile_marks(
    name: &str,
    doc: &toml_edit::DocumentMut,
    allowed: &Allowlist,
    historical: bool,
) -> Result<Vec<Reconcile>, Vec<Violation>> {
    let mut out = Vec::new();
    let mut wrong = Vec::new();
    let sites = doc.get("site").and_then(|s| s.as_array_of_tables());
    for t in sites.iter().flat_map(|s| s.iter()) {
        let Some(mark) = t.get("reconcile") else {
            continue;
        };
        let file = t.get("file").and_then(|v| v.as_str()).unwrap_or_default();
        let Some(function) = mark.as_str() else {
            wrong.push(baseline(
                name,
                format!("{name}: {file}'s `reconcile` must name one of its functions"),
            ));
            continue;
        };
        let service = t.get(if historical && !t.contains_key("service") {
            "owner"
        } else {
            "service"
        });
        let Some(service) = service
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        else {
            wrong.push(baseline(
                name,
                format!("{name}: {file}'s `reconcile` needs a service"),
            ));
            continue;
        };
        match allowed.get(file).and_then(|f| f.get(function)) {
            Some(1) => out.push(Reconcile {
                file: file.to_string(),
                function: function.to_string(),
                service: service.to_string(),
            }),
            Some(n) => wrong.push(baseline(
                name,
                format!(
                    "{name}: {file}'s reconcile pass {function} has {n} sites; a reconcile \
                     pass is one timed wait"
                ),
            )),
            None => wrong.push(baseline(
                name,
                format!(
                    "{name}: {file}'s `reconcile` names {function}, which its functions don't list"
                ),
            )),
        }
    }
    if wrong.is_empty() {
        Ok(out)
    } else {
        Err(wrong)
    }
}

/// The services in `marks` (the allowlist `name`'s) with more than one
/// reconcile pass: each runs one. Every mark past a service's first fails,
/// at its file.
pub fn one_reconcile_pass(name: &str, marks: &[Reconcile]) -> Vec<Violation> {
    let mut by_service: BTreeMap<&str, Vec<&Reconcile>> = BTreeMap::new();
    for m in marks {
        by_service.entry(&m.service).or_default().push(m);
    }
    let mut wrong = Vec::new();
    for (service, list) in by_service {
        let first = list[0];
        for m in &list[1..] {
            wrong.push(Violation {
                rule: name.to_string(),
                path: Some(m.file.clone()),
                line: None,
                entry: Some(format!("reconcile = {}", m.function)),
                message: format!(
                    "{}: {} is marked as {service}'s reconcile pass, and {} in {} already is: a \
                     service has one reconcile pass, so wake this one on an event",
                    m.file, m.function, first.function, first.file
                ),
            });
        }
    }
    wrong
}

/// The crates whose calls are op logic when the CLI makes them: the
/// store, the graph and the coordinator.
pub const KERNEL_CRATES: &[&str] = &[
    "mdkg_coord",
    "mdkg_coord_sqlite",
    "mdkg_graph",
    "mdkg_index",
    "mdkg_log",
];

/// The CLI's product files whose code names a kernel crate, `use` items
/// included, each with the first line (1-based) that names one.
pub fn op_logic_modules(product: &BTreeMap<String, Vec<u8>>) -> Vec<(String, usize)> {
    product
        .iter()
        .filter(|(rel, _)| rel.starts_with("crates/mdkg-cli/src/"))
        .filter_map(|(rel, text)| {
            let first = KERNEL_CRATES
                .iter()
                .filter_map(|c| scan::find(text, c, false).first().copied())
                .min()?;
            let line = text[..first].iter().filter(|&&c| c == b'\n').count() + 1;
            Some((rel.clone(), line))
        })
        .collect()
}

/// A list baseline's entries: one a line, `#` comments and blank lines
/// left out, each without the lifetime after it ([`list_rows`]).
pub fn listed(text: &str) -> Vec<&str> {
    list_rows(text).map(|(entry, _)| entry).collect()
}

/// A list baseline's rows: each line's entry (its first word) and the
/// rest of the line, the entry's lifetime: `{ owner = "<task id>",
/// expires = YYYY-MM-DD }` or `{ permanent = "<reason>" }`, an inline
/// TOML table that may end in a `#` comment. `#` comments and blank lines
/// are left out.
pub fn list_rows(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| match l.split_once(char::is_whitespace) {
            Some((entry, rest)) => (entry, rest.trim_start()),
            None => (l, ""),
        })
}

/// The differences between the CLI's op-logic modules ([`op_logic_modules`])
/// and the list `name`. A module it doesn't list fails at the line naming
/// a kernel crate; an entry no module needs names the entry, with no line.
pub fn thin_cli(name: &str, found: &[(String, usize)], listed: &[&str]) -> Vec<Violation> {
    let at = |file: &str, line: Option<usize>, entry: Option<String>, message: String| Violation {
        rule: name.to_string(),
        path: Some(file.to_string()),
        line,
        entry,
        message,
    };
    let mut wrong = Vec::new();
    for (f, line) in found {
        if !listed.contains(&f.as_str()) {
            wrong.push(at(
                f,
                Some(*line),
                None,
                format!(
                    "{f}:{line} calls into the store, graph or coordinator crates and isn't in \
                     {name}: put the logic in mdkg-api and call it through the library"
                ),
            ));
        }
    }
    for l in listed {
        if !found.iter().any(|(f, _)| f == l) {
            wrong.push(at(
                l,
                None,
                Some((*l).to_string()),
                format!("{l} holds no op logic now: take it out of {name} (the list only shrinks)"),
            ));
        }
    }
    wrong
}

/// A budget baseline's ceilings: each command's most processes, by its
/// label.
pub type Budgets = BTreeMap<String, usize>;

/// The ceilings of the budget baseline `name`, from its text. Each
/// `[[budget]]` names a command (a label for one measured call), its
/// ceiling, and a reason; a command is listed once.
pub(super) fn budgets(name: &str, doc: &toml_edit::DocumentMut) -> Result<Budgets, Vec<Violation>> {
    let mut out = BTreeMap::new();
    let entries = match doc.get("budget") {
        None => return Ok(out),
        Some(s) => s.as_array_of_tables().ok_or_else(|| {
            vec![baseline(
                name,
                format!("{name}: `budget` must be [[budget]] entries"),
            )]
        })?,
    };
    let mut wrong = Vec::new();
    for t in entries {
        let Some(command) = t
            .get("command")
            .and_then(|v| v.as_str())
            .map(str::to_string)
        else {
            wrong.push(baseline(
                name,
                format!("{name}: a [[budget]] names no command"),
            ));
            continue;
        };
        if t.get("reason")
            .and_then(|v| v.as_str())
            .is_none_or(|v| v.trim().is_empty())
        {
            wrong.push(baseline(name, format!("{name}: {command} needs a reason")));
        }
        let Some(Ok(ceiling)) = t
            .get("ceiling")
            .and_then(|v| v.as_integer())
            .map(usize::try_from)
        else {
            wrong.push(baseline(
                name,
                format!("{name}: {command} needs a ceiling of 0 or more"),
            ));
            continue;
        };
        if out.insert(command.clone(), ceiling).is_some() {
            wrong.push(baseline(name, format!("{name}: {command} is listed twice")));
        }
    }
    if wrong.is_empty() {
        Ok(out)
    } else {
        Err(wrong)
    }
}

/// The differences between `measured` (each command's count) and the
/// budget baseline `name`'s ceilings: a count over its ceiling, a command
/// with no ceiling, and a ceiling nothing measured. Ceilings, never exact
/// counts: a count may drop below its ceiling.
pub fn over_budget(
    name: &str,
    measured: &BTreeMap<String, usize>,
    ceilings: &Budgets,
) -> Vec<Violation> {
    let at = |command: &str, entry: Option<String>, message: String| Violation {
        rule: name.to_string(),
        path: None,
        line: None,
        entry,
        message: format!("{command}: {message}"),
    };
    let mut wrong = Vec::new();
    for (command, &count) in measured {
        match ceilings.get(command) {
            None => wrong.push(at(
                command,
                None,
                format!(
                    "measured {count}, and {name} has no ceiling for it: add one with a reason"
                ),
            )),
            Some(&ceiling) if count > ceiling => wrong.push(at(
                command,
                Some(format!("{command} = {ceiling}")),
                format!("{count} > {ceiling}, its ceiling in {name}"),
            )),
            Some(_) => {}
        }
    }
    for (command, ceiling) in ceilings {
        if !measured.contains_key(command) {
            wrong.push(at(
                command,
                Some(format!("{command} = {ceiling}")),
                format!("not measured: measure it, or remove its ceiling from {name}"),
            ));
        }
    }
    wrong
}
