//! The affected plan: what the planner (`mdkg_affected`, in process)
//! selects for a change, checked before any of it runs, and the cargo
//! commands it becomes. No mdkg executable starts: [`select`] calls the
//! planner with its rules from the graph authority's committed config,
//! read as the kernel reads it, and [`report`] reads its answer as the
//! plan this runner checks.
//!
//! The plan is refused when the planner failed, when it names a package
//! or target that isn't a plain name (so nothing it says can become a
//! cargo option), when a target falls outside its package selection or a
//! package has no target, when a target's grouped cargo arguments differ
//! from the ones its scopes give, and for Go (this runner handles Rust).
//! A selected suite this runner doesn't run (platform, quint, release,
//! scripts) leaves the run incomplete: exit 3 after the local checks pass.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use mdkg_affected::AffectedData;
use mdkg_api::GraphError;
use serde::Deserialize;
use serde_json::Value;

/// The tests `base..head` needs in the checkout at `root`: the planner's
/// answer, in process. `strict` requires verified revisions and metadata
/// before a test-target plan (what `check --affected` always asks for).
/// `main` names the main branch (default: `mdkg.mainRef`, else `main`).
/// The programs the planner starts (`git`, `cargo`, `go`) are found on
/// `path`, as every child of `check` finds its programs.
pub fn select(
    root: &Path,
    base: &str,
    head: &str,
    main: Option<&str>,
    strict: bool,
    path: &OsStr,
) -> Result<AffectedData, GraphError> {
    // The rules come from the graph authority's committed config.
    let rules = |top: &Path| {
        mdkg_session::orchestration::authority(top)
            .map(|authority| authority.config.to_string())
            .map_err(|e| format!("{}: {}", e.code, e.message))
    };
    let tools = mdkg_affected::Tools::on_path(path);
    mdkg_affected::decide(root, base, head, main, strict, &tools, rules).map_err(|error| {
        if strict && error.diagnostic.hint.is_none() {
            error.with_hint("Fetch complete base/head commits locally, fix the committed config or offline metadata, and retry.")
        } else {
            error
        }
    })
}

/// The planner's answer as the plan this runner checks: the same fields,
/// read through the checks below.
pub fn report(data: &AffectedData) -> Result<Report, Refusal> {
    let data = serde_json::to_value(data)
        .and_then(serde_json::from_value)
        .map_err(|e| format!("affected returned a plan this runner can't read: {e}"))?;
    Ok(Report {
        ok: Value::Bool(true),
        data: Some(data),
    })
}

/// The planner's report: `ok` and its data.
#[derive(Debug, Deserialize)]
pub struct Report {
    #[serde(default)]
    pub ok: Value,
    pub data: Option<Data>,
}

/// The part of the plan this runner reads.
#[derive(Debug, Deserialize)]
pub struct Data {
    pub mode: String,
    #[serde(default)]
    pub reasons: Value,
    #[serde(default)]
    pub selected: Option<Selected>,
    #[serde(default)]
    pub paths: Vec<PathSelects>,
    #[serde(default)]
    pub warnings: Vec<Value>,
    #[serde(default)]
    pub main: Option<Value>,
    #[serde(default)]
    pub from_main: Vec<Value>,
    #[serde(default)]
    pub head: Option<Commit>,
    #[serde(default)]
    pub base: Option<Commit>,
}

#[derive(Debug, Deserialize)]
pub struct Commit {
    #[serde(default)]
    pub sha: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PathSelects {
    #[serde(default)]
    pub selects: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Selected {
    #[serde(default)]
    pub rust: Option<Vec<Value>>,
    #[serde(default)]
    pub rust_targets: Option<Vec<Target>>,
    #[serde(default)]
    pub go: Value,
    #[serde(default)]
    pub suites: Option<Vec<Value>>,
}

#[derive(Debug, Deserialize)]
pub struct Target {
    pub package: String,
    pub kind: String,
    #[serde(default)]
    pub name: Option<Value>,
    pub cargo_args: Vec<String>,
}

/// A checked plan.
#[derive(Debug)]
pub enum Plan {
    /// Every check runs, as with no `--affected`.
    Full,
    Selective(Selection),
}

/// What a selective plan runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// The packages, in the plan's order.
    pub packages: Vec<String>,
    pub suites: Vec<String>,
    /// Each target scope: package, kind (`bin`, `lib`, `package`, `test`)
    /// and name (empty for a lib or a whole package), sorted.
    scopes: BTreeSet<(String, String, String)>,
    /// The packages selected whole.
    whole_packages: BTreeSet<String>,
    /// Whether doctests run too (a whole package, or a plan without
    /// targets, which selects whole packages).
    whole: bool,
}

/// A plan this runner refuses, with the reason.
pub type Refusal = String;

/// A plain cargo name: never an option, never a path.
fn valid_name(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

impl Report {
    /// The plan's data, when the planner succeeded.
    pub fn data(&self) -> Result<&Data, Refusal> {
        match (&self.ok, &self.data) {
            (Value::Bool(true), Some(data)) => Ok(data),
            _ => Err("affected failed; fix its diagnostic and retry before treating the selection as verified".into()),
        }
    }
}

impl Data {
    /// Checks the plan and says what it runs.
    pub fn plan(&self) -> Result<Plan, Refusal> {
        match self.mode.as_str() {
            "full" => return Ok(Plan::Full),
            "selective" => {}
            _ => return Err("affected returned an unknown mode".into()),
        }
        let selected = self
            .selected
            .as_ref()
            .ok_or("affected returned no selection")?;
        let packages: Vec<String> = selected
            .rust
            .as_ref()
            .ok_or("invalid affected Rust packages")?
            .iter()
            .map(|p| match p {
                Value::String(s) if valid_name(s) => Ok(s.clone()),
                _ => Err("invalid affected Rust packages".to_owned()),
            })
            .collect::<Result<_, _>>()?;
        let suites: Vec<String> = selected
            .suites
            .as_ref()
            .ok_or("invalid affected suites")?
            .iter()
            .map(|s| match s {
                Value::String(s) if !s.is_empty() => Ok(s.clone()),
                _ => Err("invalid affected suites".to_owned()),
            })
            .collect::<Result<_, _>>()?;
        if suites.iter().any(|s| s == "lint") && packages.is_empty() {
            return Err(
                "incomplete affected verification: lint suite has no selected packages".into(),
            );
        }
        if truthy(&selected.go) {
            return Err(
                "this repository's selective runner handles Rust; run the full check for Go".into(),
            );
        }
        let package_set: BTreeSet<String> = packages.iter().cloned().collect();
        let mut base_args = vec!["test".to_owned()];
        for package in &packages {
            base_args.extend(["-p".to_owned(), package.clone()]);
        }
        // A plan with no targets selects whole packages, as cargo's default
        // test run does.
        let mut selection = Selection {
            packages,
            suites,
            scopes: BTreeSet::new(),
            whole_packages: package_set.clone(),
            whole: true,
        };
        if let Some(targets) = &selected.rust_targets {
            let mut covered = BTreeSet::new();
            let mut filters: BTreeSet<Vec<String>> = BTreeSet::new();
            for target in targets {
                if !package_set.contains(&target.package) {
                    return Err("affected target is outside its package selection".into());
                }
                covered.insert(target.package.clone());
                match target.kind.as_str() {
                    kind @ ("test" | "bin") => {
                        let name = match &target.name {
                            Some(Value::String(name)) if valid_name(name) => name.clone(),
                            _ => return Err("affected target has no name".into()),
                        };
                        filters.insert(vec![format!("--{kind}"), name.clone()]);
                        selection
                            .scopes
                            .insert((target.package.clone(), kind.to_owned(), name));
                    }
                    "lib" => {
                        filters.insert(vec!["--lib".to_owned()]);
                        selection.scopes.insert((
                            target.package.clone(),
                            "lib".into(),
                            String::new(),
                        ));
                    }
                    "package" => {
                        selection.scopes.insert((
                            target.package.clone(),
                            "package".into(),
                            String::new(),
                        ));
                    }
                    _ => return Err("affected returned an unknown target kind".into()),
                }
            }
            if covered != package_set {
                return Err("affected target plan does not cover its packages".into());
            }
            selection.whole_packages = targets
                .iter()
                .filter(|t| t.kind == "package")
                .map(|t| t.package.clone())
                .collect();
            selection.whole = !selection.whole_packages.is_empty();
            let mut grouped = base_args;
            if !selection.whole {
                grouped.extend(filters.into_iter().flatten());
            }
            if targets.iter().any(|t| t.cargo_args != grouped) {
                return Err("invalid affected Cargo argument set".into());
            }
        }
        Ok(Plan::Selective(selection))
    }

    /// The base commit the guard compares against.
    pub fn base_sha(&self) -> Result<&str, Refusal> {
        self.base
            .as_ref()
            .and_then(|b| b.sha.as_deref())
            .filter(|sha| is_sha(sha))
            .ok_or_else(|| "affected did not resolve a base commit for the guard".into())
    }

    /// The commit the plan was made at.
    pub fn head_sha(&self) -> Result<&str, Refusal> {
        self.head
            .as_ref()
            .and_then(|h| h.sha.as_deref())
            .filter(|sha| is_sha(sha))
            .ok_or_else(|| "affected did not name its head commit".into())
    }

    /// The lines the plan's mode prints (stderr), and for a selective
    /// plan its suites.
    pub fn notes(&self, plan: &Plan) -> Vec<String> {
        let mut out: Vec<String> = self
            .warnings
            .iter()
            .map(|w| format!("affected fallback: {w}"))
            .collect();
        if let Some(main @ Value::Object(_)) = &self.main {
            let summary = serde_json::json!({
                "rev": main.get("rev"),
                "sha": main.get("sha"),
                "from_main": self.from_main.len(),
                "detail": main.get("detail"),
            });
            out.push(format!("affected main: {summary}"));
        }
        match plan {
            Plan::Full => out.push(format!("affected: full {}", self.reasons)),
            Plan::Selective(selection) => {
                out.push(format!("affected suites: {}", selection.suites.join(", ")));
                if selection.suites.iter().any(|s| s == "platform") {
                    out.push("platform suite also requires Ubuntu CI".into());
                }
            }
        }
        out
    }

    /// The selected suites this runner doesn't run, sorted: a full plan
    /// needs every one of them.
    pub fn incomplete_suites(&self) -> Vec<String> {
        let mut suites: BTreeSet<String> = self
            .selected
            .as_ref()
            .and_then(|s| s.suites.as_ref())
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect();
        if self.mode == "full" {
            suites.extend(["platform", "quint", "release", "scripts"].map(String::from));
        }
        for path in &self.paths {
            suites.extend(
                path.selects
                    .iter()
                    .filter_map(|s| s.strip_prefix("suite:").map(str::to_owned)),
            );
        }
        suites.remove("lint");
        suites.remove("workflows");
        suites.into_iter().collect()
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Selection {
    fn with_packages(&self, mut args: Vec<String>) -> Vec<String> {
        for package in &self.packages {
            args.extend(["-p".to_owned(), package.clone()]);
        }
        args
    }

    pub fn clippy_packages(&self) -> Vec<String> {
        self.with_packages(Vec::new())
    }

    /// The selected packages' lint, if any are selected.
    pub fn clippy(&self) -> Option<Vec<String>> {
        if self.packages.is_empty() {
            return None;
        }
        let mut args = self.with_packages(vec!["clippy".into()]);
        args.extend(["--all-targets", "--quiet", "--", "-D", "warnings"].map(String::from));
        Some(args)
    }

    /// The nextest build that comes before the test lock.
    pub fn build(&self) -> Option<Vec<String>> {
        if self.packages.is_empty() {
            return None;
        }
        let mut args = self.with_packages(vec!["nextest".into(), "run".into()]);
        args.push("--no-run".into());
        Some(args)
    }

    /// The test commands, as cargo's arguments. nextest runs each target
    /// scope as a filter qualified by its package (a test or bin is its
    /// binary id, a lib its package's lib kind, a whole package every
    /// target of it), so a scope never selects a same-named target of
    /// another selected package; with every package whole there is no
    /// filter. nextest runs no doctests, so a plan with a whole package
    /// also runs `cargo test --doc` over every selected package (a
    /// package without a lib fails `--doc` alone).
    pub fn tests(&self, threads: Option<&str>) -> Vec<Vec<String>> {
        if self.packages.is_empty() {
            return Vec::new();
        }
        let mut nextest = self.with_packages(vec!["nextest".into(), "run".into()]);
        let all: BTreeSet<String> = self.packages.iter().cloned().collect();
        if self.whole_packages != all {
            nextest.extend(["-E".to_owned(), nextest_filter(&self.scopes)]);
        }
        if let Some(threads) = threads {
            nextest.push(format!("--test-threads={threads}"));
        }
        nextest.push("--no-tests=pass".into());
        let mut commands = vec![nextest];
        if self.whole {
            commands.push(self.with_packages(vec!["test".into(), "--doc".into()]));
        }
        commands
    }
}

/// Qualify each target by package so same-named binaries stay distinct.
pub(crate) fn nextest_filter(scopes: &BTreeSet<(String, String, String)>) -> String {
    let expression: Vec<String> = scopes
        .iter()
        .map(|(package, kind, name)| match kind.as_str() {
            "package" => format!("package(={package})"),
            "lib" => format!("(package(={package}) & kind(lib))"),
            "bin" => format!("binary_id(={package}::bin/{name})"),
            _ => format!("binary_id(={package}::{name})"),
        })
        .collect();
    expression.join(" or ")
}

#[cfg(test)]
mod tests;
