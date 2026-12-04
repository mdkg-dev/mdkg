//! The guard's ratchets: each compares what the code has with a baseline
//! file, and each baseline only shrinks. A site, module or command the
//! baseline doesn't allow fails, and so does an entry the code no longer
//! needs: whoever removes a site lowers its count.

use std::collections::{BTreeMap, BTreeSet};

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

/// Forbidden direct CLI production API families beyond the 5 zero-baseline
/// kernel crates: `(family, crate_name, forbidden_subpaths)`. A trailing
/// `::*` matches members of a module. A module itself is never a value.
pub const FORBIDDEN_CLI_API_FAMILIES: &[(&str, &str, &[&str])] = &[
    (
        "git",
        "mdkg_git",
        &[
            "history::*",
            "fresh_reads",
            "discover::*",
            "command",
            "common_command",
            "bare_command",
            "network_command",
            "config_command",
            "user_config_command",
            "status::*",
            "working::*",
            "committed::*",
            "Budget",
            "Conversion",
            "Layout",
            "Limit",
            "Refusal",
            "Place",
            "Tracked",
            "tracked",
            "walk::*",
            "hand_edits::*",
            "config::*",
            "probe::probe_graph_ref",
        ],
    ),
    (
        "launcher",
        "mdkg_run",
        &[
            "supervise::*",
            "receiver::*",
            "hooks::*",
            "profile::*",
            "fault::*",
            "builds::*",
            "auth::*",
            "env::*",
            "policy::*",
            "identity::*",
            "CliMail",
            "agents::up::*",
            "install::hook_files::*",
            "turn::*",
            "watch::*",
            "mail::*",
        ],
    ),
    (
        "session",
        "mdkg_session",
        &[
            "approval::*",
            "caller::*",
            "hooks::*",
            "orchestration::authority",
            "orchestration::config_authority",
            "projection::Projections",
            "seam::live::*",
            "state::run_dir",
        ],
    ),
    (
        "serve",
        "mdkg_serve",
        &[
            "listen::*",
            "state::*",
            "boot::*",
            "limits::*",
            "http::*",
            "router::*",
            "random::*",
            "tail::*",
        ],
    ),
];

/// An explicit import in the glob's scope takes precedence over its member.
fn glob_binds(glob: &scan::Use, name: &str, imports: &[scan::Use]) -> bool {
    !imports.iter().any(|u| {
        u.scope == glob.scope
            && u.name.as_deref() == Some(name)
            && !matches!(u.path.as_slice(), [head] if head == name)
    })
}

/// Resolve a use-tree path through its parent imports. Keep distinct bindings
/// when separate scopes in one source file use the same local name.
fn resolved_paths(
    path: &[String],
    krate: &str,
    imports: &[scan::Use],
    forbidden: &[String],
    visiting: &mut Vec<String>,
) -> Vec<String> {
    let Some((head, tail)) = path.split_first() else {
        return Vec::new();
    };
    if head == krate {
        return vec![path.join("::")];
    }
    if visiting.contains(head) {
        return Vec::new();
    }
    visiting.push(head.clone());
    let mut resolved = Vec::new();
    // Only the children of configured ancestors can come from a parent glob.
    let glob_child = forbidden
        .iter()
        .any(|p| p.split("::").skip(1).any(|part| part == head));
    for import in imports.iter().filter(|u| match &u.name {
        Some(name) => name == head,
        None => glob_child && glob_binds(u, head, imports),
    }) {
        for mut prefix in resolved_paths(&import.path, krate, imports, forbidden, visiting) {
            if import.name.is_none() {
                prefix.push_str("::");
                prefix.push_str(head);
                if !forbidden.iter().any(|full| within(full, &prefix)) {
                    continue;
                }
            }
            for part in tail {
                prefix.push_str("::");
                prefix.push_str(part);
            }
            resolved.push(prefix);
        }
    }
    visiting.pop();
    resolved.sort_unstable();
    resolved.dedup();
    resolved
}

/// Whether this identifier can refer to a local import (bare or `self::name`).
fn local_path_head(text: &[u8], at: usize, len: usize) -> bool {
    let before = text[..at].strip_suffix(b"r#").unwrap_or(&text[..at]);
    if before.last().is_some_and(|&c| scan::path_ident(c))
        || text.get(at + len).is_some_and(|&c| scan::path_ident(c))
    {
        return false;
    }
    let prefix = before.trim_ascii_end();
    if let Some(module) = prefix.strip_suffix(b"::") {
        return module
            .trim_ascii_end()
            .rsplit(|&c| !scan::path_ident(c))
            .next()
            == Some(b"self");
    }
    !prefix.ends_with(b".")
}

/// Read the remaining segments of a qualified path at a use site. Keep the
/// complete API name so replacing a permitted adapter call with a different
/// entry point requires a new row, even if both calls are in the same family.
fn site_path(code: &[u8], mut at: usize, root: &str) -> String {
    let mut api = root.to_owned();
    loop {
        at = scan::space(code, at);
        if !code[at..].starts_with(b"::") {
            break;
        }
        let mut start = scan::space(code, at + 2);
        if code[start..].starts_with(b"r#") {
            start += 2;
        }
        let len = code[start..]
            .iter()
            .take_while(|&&c| scan::path_ident(c))
            .count();
        if len == 0 {
            // A turbofish applies to this API, just as a direct invocation does.
            if code.get(start) == Some(&b'<') {
                at = scan::matching(code, start, b'<', b'>');
                continue;
            }
            break;
        }
        api.push_str("::");
        api.push_str(&String::from_utf8_lossy(&code[start..start + len]));
        at = start + len;
    }
    if code.get(at) == Some(&b'(') {
        api.push_str("()");
    }
    api
}

fn within(path: &str, module: &str) -> bool {
    path == module
        || path
            .strip_prefix(module)
            .is_some_and(|tail| tail.starts_with("::") || tail == "()")
}

const REEXPORT: &str = " (re-export)";

/// Production references per file and fully resolved API, with their source
/// lines. Report forbidden re-exports at the declaration, where the API is
/// still identifiable before another CLI module imports it under a local path.
pub fn forbidden_cli_api_modules(product: &BTreeMap<String, Vec<u8>>) -> Vec<(String, usize)> {
    let mut found = Vec::new();
    for (rel, text) in product
        .iter()
        .filter(|(rel, _)| rel.starts_with("crates/mdkg-cli/src/"))
    {
        let (code, imports) = scan::code_and_imports(text);
        for &(family, krate, subpaths) in FORBIDDEN_CLI_API_FAMILIES {
            if !text.windows(krate.len()).any(|w| w == krate.as_bytes()) {
                continue;
            }
            let forbidden: Vec<_> = subpaths
                .iter()
                .map(|sub| format!("{krate}::{}", sub.trim_end_matches("::*")))
                .collect();
            let mut bindings = BTreeSet::from([(krate.to_owned(), krate.to_owned())]);
            for import in &imports {
                for path in
                    resolved_paths(&import.path, krate, &imports, &forbidden, &mut Vec::new())
                {
                    if import.reexport
                        && import.name.as_deref() != Some("_")
                        && forbidden
                            .iter()
                            .any(|full| within(&path, full) || within(full, &path))
                    {
                        let glob = if import.name.is_none() { "::*" } else { "" };
                        found.push((
                            format!("{rel}#{family}/{path}{glob}{REEXPORT}"),
                            import.line,
                        ));
                    }
                    if let Some(name) = &import.name {
                        if name != "_" {
                            bindings.insert((name.clone(), path));
                        }
                    } else {
                        // A glob of a parent exposes the next configured segment.
                        let prefix = format!("{path}::");
                        for full in &forbidden {
                            if let Some(tail) = full.strip_prefix(&prefix) {
                                let child = tail.split("::").next().unwrap_or(tail);
                                if glob_binds(import, child, &imports) {
                                    bindings.insert((child.to_owned(), format!("{prefix}{child}")));
                                }
                            } else if !import.reexport && within(&path, full) {
                                // Its exported leaf names cannot be resolved lexically.
                                // Require named imports to measure each use.
                                found.push((format!("{rel}#{family}/{path}::*"), import.line));
                                break;
                            }
                        }
                    }
                }
            }
            for (name, root) in bindings {
                for at in scan::find(&code, &name, false) {
                    if name != krate && !local_path_head(&code, at, name.len()) {
                        continue;
                    }
                    let path = site_path(&code, at + name.len(), &root);
                    let Some(api) = path.strip_prefix(krate).and_then(|s| s.strip_prefix("::"))
                    else {
                        continue;
                    };
                    if subpaths.iter().any(|sub| match sub.strip_suffix('*') {
                        Some(prefix) => api.starts_with(prefix),
                        None => within(api, sub),
                    }) {
                        let line = code[..at].iter().filter(|&&c| c == b'\n').count() + 1;
                        found.push((format!("{rel}#{family}/{api}"), line));
                    }
                }
            }
        }
    }
    found
}

/// Every API row has exactly the number of sites recorded for that API.
pub fn thin_cli_apis(
    name: &str,
    found: &[(String, usize)],
    listed: &BTreeMap<String, usize>,
) -> Vec<Violation> {
    let mut sites: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (key, line) in found {
        sites.entry(key).or_default().push(*line);
    }
    let keys: BTreeSet<_> = sites
        .keys()
        .copied()
        .chain(
            listed
                .keys()
                .filter(|k| k.contains('#'))
                .map(String::as_str),
        )
        .collect();
    let mut wrong = Vec::new();
    for key in keys {
        let lines = sites.get(key).map_or(&[][..], Vec::as_slice);
        let allowed = listed.get(key).copied().unwrap_or(0);
        let (line, message) = if key.ends_with(REEXPORT) {
            (
                lines.first(),
                format!(
                    "{key}: keep this import private so the guard can count each API reference"
                ),
            )
        } else if key.ends_with("::*") {
            (
                lines.first(),
                format!("{key}: use named imports so the guard can count each API reference"),
            )
        } else if lines.len() != allowed {
            (
                lines.get(allowed),
                format!(
                    "{key}: measured {} site(s), baseline allows {allowed}",
                    lines.len()
                ),
            )
        } else {
            continue;
        };
        wrong.push(Violation {
            rule: name.to_owned(),
            path: key.split_once('#').map(|(file, _)| file.to_owned()),
            line: line.copied(),
            entry: Some(key.to_owned()),
            message,
        });
    }
    wrong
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

#[cfg(test)]
mod tests {
    use super::*;

    const HOOK: &str = "crates/mdkg-cli/src/hook/mod.rs";
    const HOST: &str = "crates/mdkg-cli/src/doctor/host.rs";

    fn measure(files: &[(&str, &str)]) -> Vec<(String, usize)> {
        let product = files
            .iter()
            .map(|&(file, src)| (file.to_owned(), scan::strip_tests(&scan::mask(src)).0))
            .collect();
        forbidden_cli_api_modules(&product)
    }

    #[test]
    fn cli_api_reexport_fails_at_the_exporting_module() {
        let found = measure(&[
            (HOOK, "// adapter\npub(crate) use mdkg_git::working;"),
            (
                HOST,
                "use crate::hook::working; fn f() { working::files(); }",
            ),
        ]);
        let issues = thin_cli_apis("cli", &found, &BTreeMap::new());
        assert_eq!(issues.len(), 1, "{issues:?}");
        assert_eq!(issues[0].path.as_deref(), Some(HOOK));
        assert_eq!(issues[0].line, Some(2));
        assert!(issues[0].message.contains("mdkg_git::working"));
    }

    #[test]
    fn cli_api_forbidden_reexports_cannot_be_baselined() {
        for (src, line) in [
            ("pub use mdkg_git;", 1),
            ("pub(super) use mdkg_session::orchestration;", 1),
            ("pub(in crate::hook) use mdkg_run::agents;", 1),
            ("use mdkg_git as g;\npub(crate) use g::working;", 2),
            ("pub(crate) use mdkg_git::*;", 1),
            ("pub use mdkg_git::working::*;", 1),
            (
                "use mdkg_git::*;\npub(crate) use self::working as adapter;",
                2,
            ),
            (
                "extern crate mdkg_git as r#as;\npub(crate) use r#as::working;",
                2,
            ),
            ("pub use mdkg_git::working::files as ls;", 1),
            ("pub(crate)\nextern crate mdkg_git as g;", 2),
            ("pub(crate) extern crate ::mdkg_git as g;", 1),
            ("pub extern crate mdkg_git;", 1),
            ("extern crate r#mdkg_git as r#g;\npub use g::working;", 2),
            ("pub use mdkg_git::{probe::probe_graph_ref as probe};", 1),
        ] {
            let found = measure(&[(HOOK, src)]);
            assert_eq!(found.len(), 1, "{src}: {found:?}");
            let baseline = BTreeMap::from([(found[0].0.clone(), 1)]);
            let issues = thin_cli_apis("cli", &found, &baseline);
            assert_eq!(issues.len(), 1, "{src}: {issues:?}");
            assert_eq!(issues[0].line, Some(line), "{src}");
            assert!(issues[0].message.contains("re-export"), "{src}");
        }
    }

    #[test]
    fn cli_api_private_extern_crate_aliases_count_at_each_call() {
        let src = "extern /* gap */ crate\nmdkg_git as g;\nuse g::working;\n\
                   fn f() {\n g::working::files();\n working::files();\n}";
        let found = measure(&[(HOST, src)]);
        let api = format!("{HOST}#git/working::files()");
        assert_eq!(found, [(api.clone(), 5), (api.clone(), 6)]);
        assert_eq!(thin_cli_apis("cli", &found, &BTreeMap::new()).len(), 1);
        assert!(thin_cli_apis("cli", &found, &BTreeMap::from([(api, 2)])).is_empty());
    }

    #[test]
    fn cli_api_extern_aliases_can_be_self_qualified() {
        for alias in ["g", "dépôt", "r#as"] {
            let src = format!(
                "extern crate mdkg_git as {alias};\nfn f() {{ self::{alias}::working::files(); {alias}::working::files(); other::{alias}::working::files(); }}"
            );
            let api = format!("{HOST}#git/working::files()");
            assert_eq!(
                measure(&[(HOST, &src)]),
                [(api.clone(), 2), (api, 2)],
                "{src}"
            );
        }
    }

    #[test]
    fn cli_api_explicit_import_shadows_a_parent_glob_in_its_scope() {
        let local = "use mdkg_git::*; use crate::local::working;
                     pub(crate) use self::working as adapter; fn f() { working::files(); }";
        assert!(measure(&[(HOOK, local)]).is_empty());
        let sibling = "use mdkg_git::*; mod other { use crate::local::working; }
                       pub(crate) use self::working as adapter;";
        assert_eq!(measure(&[(HOOK, sibling)]).len(), 1);
    }

    #[test]
    fn cli_api_raw_keyword_alias_counts_only_its_raw_spelling() {
        let src = "extern crate mdkg_git as g; use g::working::files as r#type;
                   type Marker = (); fn f() { r#type(); }";
        assert_eq!(
            measure(&[(HOST, src)]),
            [(format!("{HOST}#git/working::files()"), 2)]
        );
    }

    #[test]
    fn cli_api_unrelated_and_anonymous_imports_are_allowed() {
        let found = measure(&[(
            HOOK,
            "
            pub(crate) use mdkg_git::other_allowed_mod;
            pub use mdkg_run::agents_extra;
            pub use mdkg_git::working as _;
            pub(crate) extern crate mdkg_git as _;
            use mdkg_git::working;
            extern crate mdkg_git as g;
        ",
        )]);
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn cli_api_counts_resolve_imports_and_pin_each_adapter_api() {
        let src = r#"
            use mdkg_git as git;
            use git::{working as w, committed};
            use mdkg_session::orchestration as o;
            use o::authority as check;
            use mdkg_run::{receiver, turn::TurnReport};
            fn f() {
                w::files(); git::working::files(); committed::verify();
                check(); o::authority(); mdkg_run::watch::prepare();
                for receiver in receivers { receiver.process(); }
            }
            #[cfg(test)] fn t() { git::working::files(); }
        "#;
        for file in ["run", "schema", "auth"] {
            let path = format!("crates/mdkg-cli/src/{file}.rs");
            let key = |api: &str| format!("{path}#{api}");
            let measure = |src: &str| {
                forbidden_cli_api_modules(&BTreeMap::from([(
                    path.clone(),
                    scan::strip_tests(&scan::mask(src)).0,
                )]))
            };
            let baseline = BTreeMap::from([
                (key("git/working::files()"), 2),
                (key("git/committed::verify()"), 1),
                (key("session/orchestration::authority()"), 2),
                (key("launcher/watch::prepare()"), 1),
            ]);
            assert!(thin_cli_apis("cli", &measure(src), &baseline).is_empty());
            for (before, after, n) in [
                ("w::files();", "w::files(); w::files();", 1),
                ("w::files(); git::working::files();", "", 1),
                ("mdkg_run::watch::prepare();", "mdkg_run::turn::run();", 2),
            ] {
                let issues = thin_cli_apis("cli", &measure(&src.replace(before, after)), &baseline);
                assert_eq!(issues.len(), n, "{issues:?}");
            }
        }
    }
}
