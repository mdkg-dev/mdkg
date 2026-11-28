//! Typed Clippy call sites in Cargo's product targets.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{Violation, scan};

const CHECKOUT_WALKER: &str = "crates/mdkg-git/src/status/walk.rs";

#[derive(Default)]
pub(super) struct Rows(BTreeMap<String, BTreeMap<Site, usize>>);

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct Site {
    call: String,
    target_os: Option<String>,
}

impl Site {
    fn entry(&self, file: &str, n: usize) -> String {
        match &self.target_os {
            Some(os) => format!("{file}: {} (site {n}, target_os = {os})", self.call),
            None => format!("{file}: {} (site {n})", self.call),
        }
    }
}

fn family(method: &str) -> Option<&'static str> {
    match method {
        "std::env::var" | "std::env::var_os" | "std::env::vars" | "std::env::vars_os" => {
            Some("env")
        }
        "std::fs::read_dir"
        | "std::path::Path::read_dir"
        | "rustix::fs::Dir::read_from"
        | "rustix::fs::Dir::new"
        | "rustix::fs::Dir::read" => Some("directory"),
        "std::fs::File::lock"
        | "std::fs::File::try_lock"
        | "std::fs::File::lock_shared"
        | "std::fs::File::try_lock_shared"
        | "rustix::fs::flock" => Some("file-lock"),
        "std::process::Command::new" | "tokio::process::Command::new" => Some("spawn"),
        _ => None,
    }
}

impl Rows {
    pub(super) fn insert(
        &mut self,
        file: &str,
        site: &str,
        target_os: Option<&str>,
    ) -> Result<String, String> {
        let (method, rest) = site
            .split_once('|')
            .ok_or("call needs method|column|source")?;
        let (column, source) = rest
            .split_once('|')
            .ok_or("call needs method|column|source")?;
        if family(method).is_none()
            || !column
                .parse::<usize>()
                .is_ok_and(|n| n < source.chars().count())
        {
            return Err(format!("{file}: invalid call site {site:?}"));
        }
        let site = Site {
            call: site.to_owned(),
            target_os: target_os.map(str::to_owned),
        };
        let count = self
            .0
            .entry(file.into())
            .or_default()
            .entry(site.clone())
            .or_default();
        *count += 1;
        Ok(site.entry(file, *count))
    }

    pub(super) fn is_spawn(site: &str) -> bool {
        site.split_once('|')
            .is_some_and(|(method, _)| family(method) == Some("spawn"))
    }

    pub(super) fn growth(&self, base: &Self) -> Vec<String> {
        let mut added = Vec::new();
        for (file, sites) in &self.0 {
            for (site, count) in sites {
                let prior = base
                    .0
                    .get(file)
                    .and_then(|s| s.get(site))
                    .copied()
                    .unwrap_or(0);
                added.extend((prior + 1..=*count).map(|n| site.entry(file, n)));
            }
        }
        added
    }

    pub(super) fn stale(&self, rule: &str, sources: &scan::Sources) -> Vec<Violation> {
        let mut found = Vec::new();
        for (file, sites) in &self.0 {
            let mut offset = 0;
            let mut lines = BTreeMap::<_, Vec<_>>::new();
            for line in sources
                .raw
                .get(file)
                .into_iter()
                .flat_map(|raw| raw.split_inclusive('\n'))
            {
                lines
                    .entry(line.trim())
                    .or_default()
                    .push(offset + line.len() - line.trim_start().len());
                offset += line.len();
            }
            for (site, count) in sites {
                let (_, data) = site.call.split_once('|').expect("parsed call site");
                let (column, source) = data.split_once('|').expect("parsed call site");
                let column = column.parse().expect("parsed call column");
                let byte_column = source
                    .char_indices()
                    .nth(column)
                    .expect("parsed call column")
                    .0;
                let occurrences = lines
                    .get(source)
                    .into_iter()
                    .flatten()
                    .filter(|&&offset| {
                        !sources.code[file][offset + byte_column].is_ascii_whitespace()
                    })
                    .count();
                found.extend((occurrences + 1..=*count).map(|n| stale(rule, file, site, n)));
            }
        }
        found
    }

    pub(super) fn measure(
        &self,
        rule: &str,
        sources: &scan::Sources,
        messages: &str,
        stale_roots: &[PathBuf],
        target_os: &str,
    ) -> Result<Vec<Violation>, String> {
        let mut finished = false;
        let mut seen = BTreeSet::new();
        let mut counts = BTreeMap::<_, usize>::new();
        let mut violations = Vec::new();
        for (n, line) in messages.lines().enumerate() {
            let message: Value = serde_json::from_str(line)
                .map_err(|_| format!("line {} is not a Cargo JSON message", n + 1))?;
            if message["reason"] == "build-finished" {
                if message["success"] != true {
                    return Err("the Clippy build failed".to_owned());
                }
                finished = true;
            }
            let Some((method, primary)) = scoped_message(&message)? else {
                continue;
            };
            let mut span = primary;
            while span["expansion"]["span"].is_object() {
                span = &span["expansion"]["span"];
            }
            let (file, offset) = span_position(span)?;
            if family(method) == Some("directory") && file == CHECKOUT_WALKER {
                continue;
            }
            let Some(raw) = sources.raw.get(file) else {
                continue;
            };
            let code = &sources.code[file];
            let Some(prefix) = raw.get(..offset) else {
                return Err(format!("{file}: Clippy span is outside the source"));
            };
            if code.get(offset).is_none_or(u8::is_ascii_whitespace) {
                continue; // The shared scanner masked a test item.
            }
            let (original, original_offset) = span_position(primary)?;
            if !seen.insert((
                method.to_owned(),
                original.to_owned(),
                original_offset,
                file.to_owned(),
                offset,
            )) {
                continue;
            }
            let before = prefix.rsplit('\n').next().unwrap_or_default();
            let after = raw[offset..].lines().next().unwrap_or_default();
            let source = format!("{before}{after}");
            let column = before.trim_start().chars().count();
            let site = format!("{method}|{column}|{}", source.trim());
            let count = counts.entry((file.to_owned(), site.clone())).or_default();
            *count += 1;
            let allowed: usize = self
                .0
                .get(file)
                .into_iter()
                .flatten()
                .filter(|(row, _)| row.call == site && active(row, target_os))
                .map(|(_, count)| count)
                .sum();
            if *count > allowed {
                let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
                violations.push(violation(
                    rule,
                    file,
                    Some(line),
                    &site,
                    &format!("use of a disallowed method `{method}` has no guard row"),
                ));
            }
        }
        if !finished {
            return Err("Clippy output has no successful build-finished message".to_owned());
        }
        for (file, sites) in &self.0 {
            if !stale_roots
                .iter()
                .any(|root| Path::new(file).starts_with(root))
            {
                continue;
            }
            for (site, allowed) in sites.iter().filter(|(site, _)| active(site, target_os)) {
                let count = counts.get_mut(&(file.clone(), site.call.clone()));
                let matched = count.map_or(0, |count| {
                    let matched = (*count).min(*allowed);
                    *count -= matched;
                    matched
                });
                violations.extend((matched + 1..=*allowed).map(|n| stale(rule, file, site, n)));
            }
        }
        Ok(violations)
    }
}

fn active(site: &Site, target_os: &str) -> bool {
    site.target_os.as_deref().is_none_or(|os| os == target_os)
}

fn stale(rule: &str, file: &str, site: &Site, n: usize) -> Violation {
    violation(
        rule,
        file,
        None,
        &site.entry(file, n),
        "stale Clippy call allowance",
    )
}

fn scoped_message(message: &Value) -> Result<Option<(&str, &Value)>, String> {
    let diagnostic = &message["message"];
    if message["reason"] != "compiler-message"
        || diagnostic["code"]["code"] != "clippy::disallowed_methods"
    {
        return Ok(None);
    }
    let method = diagnostic["message"]
        .as_str()
        .and_then(|text| text.strip_prefix("use of a disallowed method `"))
        .and_then(|text| text.split('`').next())
        .ok_or("unrecognised Clippy disallowed-method diagnostic")?;
    let family =
        family(method).ok_or_else(|| format!("unrecognised disallowed method {method}"))?;
    let kind = message["target"]["kind"]
        .as_array()
        .ok_or("Cargo diagnostic has no target kind")?;
    let library = kind.iter().any(|kind| {
        matches!(
            kind.as_str(),
            Some("lib" | "rlib" | "dylib" | "cdylib" | "staticlib" | "proc-macro")
        )
    });
    if !(library || family != "env" && kind.iter().any(|kind| kind == "bin")) {
        return Ok(None);
    }
    let spans = diagnostic["spans"]
        .as_array()
        .ok_or("Clippy method diagnostic has no spans")?;
    let primary = spans
        .iter()
        .find(|span| span["is_primary"] == true)
        .ok_or("Clippy method diagnostic has no primary span")?;
    Ok(Some((method, primary)))
}

fn span_position(span: &Value) -> Result<(&str, usize), String> {
    let file = span["file_name"]
        .as_str()
        .ok_or("Clippy span has no file name")?;
    let offset = span["byte_start"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .ok_or("Clippy span has no byte offset")?;
    Ok((file, offset))
}

fn violation(rule: &str, file: &str, line: Option<usize>, site: &str, message: &str) -> Violation {
    Violation {
        rule: rule.to_owned(),
        path: Some(file.to_owned()),
        line,
        entry: Some(site.to_owned()),
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn product_clippy_only_accepts_the_scope_and_sites_in_the_ledger() {
        let raw = "    renamed(\"KEY\");\n    fs::read_dir(path);\n    spawn!();\n";
        let file = "crates/example/src/lib.rs";
        let mut sources = scan::Sources::default();
        sources.raw.insert(file.into(), raw.into());
        sources.code.insert(file.into(), scan::mask(raw));
        let diag = |kind: &str, method: &str, line: usize, offset: usize| {
            json!({
                "reason": "compiler-message", "target": {"kind": [kind]},
                "message": {
                    "code": {"code": "clippy::disallowed_methods"},
                    "message": format!("use of a disallowed method `{method}`"),
                    "spans": [{"file_name": file, "is_primary": true, "byte_start": offset,
                               "line_start": line}]
                }
            })
        };
        let dir = diag("bin", "std::fs::read_dir", 2, 24);
        let messages = [
            diag("bin", "std::env::var", 1, 4),
            diag("lib", "std::env::var", 1, 4),
            diag("test", "std::fs::read_dir", 2, 24),
            dir.clone(),
            dir,
            diag("custom-build", "std::process::Command::new", 3, 48),
            diag("bin", "std::process::Command::new", 3, 48),
            json!({"reason": "build-finished", "success": true}),
        ];
        let messages = messages.map(|message| message.to_string()).join("\n");
        let mut rows = Rows::default();
        rows.insert(file, "std::env::var|0|renamed(\"KEY\");", None)
            .unwrap();
        let roots = [PathBuf::from("crates/example")];
        let violations = rows
            .measure("clippy-expect", &sources, &messages, &roots, "macos")
            .unwrap();
        assert_eq!(
            violations.iter().map(|v| v.line).collect::<Vec<_>>(),
            [Some(2), Some(3)]
        );
        assert!(
            rows.measure("clippy-expect", &sources, "", &roots, "macos")
                .is_err()
        );
    }

    #[test]
    fn the_checkout_walker_owns_directory_reads_only() {
        let other = "crates/other/src/walk.rs";
        let raw = "entry();\n";
        let mut sources = scan::Sources::default();
        for file in [CHECKOUT_WALKER, other] {
            sources.raw.insert(file.into(), raw.into());
            sources.code.insert(file.into(), scan::mask(raw));
        }
        let diag = |file, method| {
            json!({
                "reason": "compiler-message", "target": {"kind": ["lib"]},
                "message": {"code": {"code": "clippy::disallowed_methods"},
                    "message": format!("use of a disallowed method `{method}`"),
                    "spans": [{"file_name": file, "is_primary": true, "byte_start": 0}]}
            })
        };
        let messages = [
            diag(CHECKOUT_WALKER, "rustix::fs::Dir::new"),
            diag(other, "rustix::fs::Dir::new"),
            diag(CHECKOUT_WALKER, "std::path::Path::read_dir"),
            diag(other, "std::path::Path::read_dir"),
            diag(CHECKOUT_WALKER, "std::env::var"),
            json!({"reason": "build-finished", "success": true}),
        ];
        let messages = messages.map(|message| message.to_string()).join("\n");
        let found = Rows::default()
            .measure("clippy-expect", &sources, &messages, &[], "macos")
            .unwrap();
        assert_eq!(
            found.iter().map(|v| v.path.as_deref()).collect::<Vec<_>>(),
            [Some(other), Some(other), Some(CHECKOUT_WALKER)]
        );
    }

    #[test]
    fn file_lock_allowances_count_typed_calls_under_one_expectation() {
        let file = "crates/example/src/lib.rs";
        let raw = concat!(
            "#[expect(clippy::disallowed_methods, reason = \"existing locks\")]\n",
            "fn lock_three_files() {\n",
            "    file.lock();\n",
            "    file.lock();\n",
            "    file.lock();\n",
            "}\n",
        );
        let mut sources = scan::Sources::default();
        sources.raw.insert(file.into(), raw.into());
        sources.code.insert(file.into(), scan::mask(raw));
        let diagnostics: Vec<_> =
            raw.match_indices(".lock()")
                .map(|(offset, _)| {
                    json!({
                "reason": "compiler-message", "target": {"kind": ["lib"]},
                "message": {
                    "code": {"code": "clippy::disallowed_methods"},
                    "message": "use of a disallowed method `std::fs::File::lock`",
                    "spans": [{"file_name": file, "is_primary": true, "byte_start": offset + 1}]
                }
            }).to_string()
                })
                .collect();
        let measure = |rows: &Rows, n: usize, roots: &[PathBuf], os: &str| {
            let finished = json!({"reason": "build-finished", "success": true}).to_string();
            let messages = [diagnostics[..n].join("\n"), finished].join("\n");
            rows.measure("clippy-expect", &sources, &messages, roots, os)
                .unwrap()
        };
        let site = "std::fs::File::lock|5|file.lock();";
        let mut rows = Rows::default();
        rows.insert(file, site, None).unwrap();
        rows.insert(file, site, None).unwrap();
        let roots = [PathBuf::from("crates/example")];
        assert!(measure(&rows, 2, &roots, "macos").is_empty());
        let extra = measure(&rows, 3, &roots, "macos");
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].line, Some(5));
        // The text stays the same after the receiver changes type. Only
        // the typed diagnostic can detect that the second row is stale.
        assert!(rows.stale("clippy-expect", &sources).is_empty());
        let missing = measure(&rows, 1, &roots, "macos");
        assert_eq!(missing.len(), 1);
        assert!(missing[0].message.contains("stale"));
        assert!(measure(&rows, 1, &[PathBuf::from("crates/other")], "macos").is_empty());
        rows.insert(file, site, Some("linux")).unwrap();
        assert!(measure(&rows, 2, &roots, "macos").is_empty());
        assert_eq!(measure(&rows, 2, &roots, "linux").len(), 1);
        assert!(measure(&rows, 3, &roots, "linux").is_empty());
    }
}
