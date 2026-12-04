//! `guard.check`: the repository's architecture rules, checked against its
//! baselines. `guard.toml` at the repository root names the checks to run
//! and the folder holding their baselines, one file per check. A linked
//! caller can run those checks with [`check_repository`]. Each
//! baseline only shrinks: a site, module or command it doesn't allow
//! fails, and so does an entry the code no longer needs. Allowances and
//! list rows need an owner task and a UTC expiry date, or a permanent
//! reason.
//! With `--base`, growth needs a `DECISION:` line naming its kind in one
//! of the branch's own commits, those neither the base nor the main ref
//! reaches (`guard/decision.rs`): a new or raised allowance (`count`), a
//! site moved between rows (`split`), an extended expiry or a dated
//! allowance made permanent (`expiry`), and a transferred ownership
//! (`owner`), and a new script path (`script-files`), each reported as
//! its kind. Growth a main commit the branch
//! builds on already has isn't the branch's. `--base` is for a branch
//! guarded from where it was cut or the main it last merged: over a range
//! that crosses other tasks' landings, approvals apply across the range.
//!
//! The checks, by name, with their baseline files:
//! - `spawn-allowlist` (`spawn-allowlist.toml`): where product code starts
//!   a process, by file and function ([`scan::SPAWN`]).
//! - `one-spawner` (`one-spawner.toml`): where product code starts a
//!   process itself ([`scan::RAW_SPAWN`]) outside the spawner files
//!   guard.toml's `spawner` names. Everything else starts processes
//!   through the spawner; the sites left are listed and only shrink.
//! - `timer-allowlist` (`timer-allowlist.toml`): where it waits on a timer
//!   ([`scan::TIMER`]). An entry may mark one of its functions as its
//!   service's reconcile pass (`reconcile = "<function>"` and
//!   `service = "<name>"`); a service has at most one.
//! - `cli-op-modules` (`cli-op-modules.txt`): the CLI modules that still
//!   call the store, graph or coordinator crates.
//! - `not-moved` ([`NOT_MOVED`], beside the kernel's op table, not in the
//!   baseline folder): the operations of the binary's merged table with no
//!   handler yet. The merged table's test (mdkg-cli's `registry`) reads
//!   the same file and checks the names against that table; the guard checks each row's lifetime and, with `--base`,
//!   that the list only shrinks.
//! - `process-table` (`process-table.toml`): where it reads the process
//!   table, running `ps` or `pgrep` or reading `/proc`, libproc or
//!   sysctl's process list ([`scan::PROCESS`]).
//! - `git-spawn-budgets` (`git-spawn-budgets.toml`): each measured
//!   command's most git processes. Its counts come from a measurement (the
//!   request's `measured` file); with none, only the baseline is read.
//! - `layers` (`layers.toml`): the permitted workspace crate dependencies,
//!   their ranks, and the temporary exceptions. The caller supplies Cargo
//!   metadata. Without it, only the baseline is read.
//! - `file-size` (`file-size.toml`): the most lines of code a product
//!   source file, build script, example or bench holds, and the oversized
//!   files allowed more, each held to its ceiling and, with `--base`, to
//!   its size at the base (or its rename's).
//! - `script-files` (`script-files.toml`): the exact set of tracked script
//!   paths. A new row requires a `script-files` decision when using `--base`.
//! - `clippy-lints` (`clippy-lints.toml`): report-only. It counts each
//!   listed clippy lint's warnings across the workspace, lints no gate
//!   denies yet, and reports the counts without failing on them. They
//!   come from the caller's `cargo clippy --message-format=json` output
//!   (the request's `clippy` file), deduplicated by span; with none, only
//!   the baseline is read.
//! - `negative-kill` (`negative-kill.txt`): a negative process id (a
//!   process group) passed to `kill` with no `--` before it, in every
//!   `.rs` file and script under the folders [`hygiene::ROOTS`] names,
//!   test code included (`guard/kill.rs`). The list names files allowed
//!   one.
//! - `interim` (`interim.toml`): temporary comments and constants that
//!   name a successor task. Each present marker has one dated row.
//! - `clippy-expect` (`clippy-expect.toml`): product lint expectations,
//!   paired by file and reason. Command expectations use the existing
//!   `spawn-allowlist.toml` row's `clippy` reasons. The same files hold
//!   individual call allowances for the target-scoped Clippy policy.
//! - `deny-exceptions` (`deny.toml` at the root): the offline dependency
//!   policy and its dated exceptions, ratcheted against the base.
//! - `test-hygiene` (`test-hygiene.txt`): test habits that fail on
//!   public CI's Linux: a commit with no identity in its file, an
//!   unguarded read of the repository's own `.mdkg`, GNU-only `env` use,
//!   in the same files and scripts (`guard/hygiene.rs`). The list names
//!   the files whose commits get an identity elsewhere.
//!
//! The four lists (`cli-op-modules`, `not-moved`, `negative-kill`,
//! `test-hygiene`) hold one entry a line,
//! followed on the same line by its lifetime as an inline TOML table:
//! `{ owner = "<task id>", expires = YYYY-MM-DD }`, or `{ permanent =
//! "<reason>" }`.
//!
//! The scans read product code: test code, `#[cfg(test)]` items and the
//! files guard.toml's `tests` globs match, isn't checked. Where a host
//! names its product folders in guard.toml's `scan_roots`, the scans read
//! exactly those, and a `scan-roots` result, first in the report, fails
//! each workspace target's source outside them (it needs the Cargo
//! metadata).
//!
//! Exit codes: 0 when there are no violations; 2 (`guard.violation`) when one
//! fails; 3 (`guard.config_missing`) with no guard.toml; 1
//! (`guard.config_invalid`, or a bad argument) when guard.toml, a baseline
//! file or the measurement can't be read; 4 when the sources can't be.

mod baseline;
mod decision;
mod deny;
mod expectations;
mod hygiene;
mod interim;
mod kill;
mod layers;
mod methods;
pub mod ratchet;
pub mod scan;
mod scripts;
mod size;

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use mdkg_format::glob::Glob;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Call;

use baseline::{Base, Baseline, Rules};
pub use layers::CargoMetadata;

/// Resolve a repository-relative path without following checkout-controlled
/// links. Guard callers canonicalize the trusted root first. The boundary
/// rule excludes concurrent filesystem swaps.
fn repository_path(top: &Path, rel: &Path) -> io::Result<PathBuf> {
    let mut path = top.to_path_buf();
    for part in rel.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name) => path.push(name),
            _ => return Err(io::ErrorKind::PermissionDenied.into()),
        }
        if fs::symlink_metadata(&path)?.is_symlink() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(path)
}

fn repository_file(top: &Path, rel: &Path) -> io::Result<PathBuf> {
    repository_path(top, rel)
        .and_then(|path| {
            if fs::metadata(&path)?.is_file() {
                Ok(path)
            } else {
                Err(io::ErrorKind::InvalidData.into())
            }
        })
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {}", rel.display(), e.kind())))
}

/// The guard's settings file, at the repository root.
pub const CONFIG: &str = "guard.toml";

/// The `not-moved` list, from the repository root: the operations of
/// the binary's merged table (the kernel's and the launcher's) with no
/// handler yet. Its one path, which the merged table's completeness test
/// (mdkg-cli's `registry`) reads too, so the two never read different
/// lists. It stays beside the kernel's table so `--base` reads the same
/// path at every base.
pub const NOT_MOVED: &str = "crates/mdkg-api/src/registry/not_moved.txt";

/// One guard check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    SpawnAllowlist,
    OneSpawner,
    TimerAllowlist,
    CliOpModules,
    NotMoved,
    ProcessTable,
    GitSpawnBudgets,
    Layers,
    FileSize,
    ScriptFiles,
    ClippyLints,
    NegativeKill,
    TestHygiene,
    Interim,
    ClippyExpect,
    DenyExceptions,
}

impl Check {
    /// Every check that can be listed in guard.toml.
    pub const ALL: [Check; 16] = [
        Check::SpawnAllowlist,
        Check::OneSpawner,
        Check::TimerAllowlist,
        Check::CliOpModules,
        Check::NotMoved,
        Check::ProcessTable,
        Check::GitSpawnBudgets,
        Check::Layers,
        Check::FileSize,
        Check::ScriptFiles,
        Check::ClippyLints,
        Check::NegativeKill,
        Check::TestHygiene,
        Check::Interim,
        Check::ClippyExpect,
        Check::DenyExceptions,
    ];

    /// The check's name in guard.toml and in the output.
    pub fn name(self) -> &'static str {
        match self {
            Check::SpawnAllowlist => "spawn-allowlist",
            Check::OneSpawner => "one-spawner",
            Check::TimerAllowlist => "timer-allowlist",
            Check::CliOpModules => "cli-op-modules",
            Check::NotMoved => "not-moved",
            Check::ProcessTable => "process-table",
            Check::GitSpawnBudgets => "git-spawn-budgets",
            Check::Layers => "layers",
            Check::FileSize => "file-size",
            Check::ScriptFiles => "script-files",
            Check::ClippyLints => "clippy-lints",
            Check::NegativeKill => "negative-kill",
            Check::TestHygiene => "test-hygiene",
            Check::Interim => "interim",
            Check::ClippyExpect => "clippy-expect",
            Check::DenyExceptions => "deny-exceptions",
        }
    }

    /// Its baseline's file name. `not-moved` stays at [`NOT_MOVED`] and
    /// `deny-exceptions` reads the root's `deny.toml`.
    pub fn baseline(self) -> &'static str {
        match self {
            Check::SpawnAllowlist => "spawn-allowlist.toml",
            Check::OneSpawner => "one-spawner.toml",
            Check::TimerAllowlist => "timer-allowlist.toml",
            Check::CliOpModules => "cli-op-modules.txt",
            Check::NotMoved => "not_moved.txt",
            Check::ProcessTable => "process-table.toml",
            Check::GitSpawnBudgets => "git-spawn-budgets.toml",
            Check::Layers => "layers.toml",
            Check::FileSize => "file-size.toml",
            Check::ScriptFiles => "script-files.toml",
            Check::ClippyLints => "clippy-lints.toml",
            Check::NegativeKill => "negative-kill.txt",
            Check::TestHygiene => "test-hygiene.txt",
            Check::Interim => "interim.toml",
            Check::ClippyExpect => "clippy-expect.toml",
            Check::DenyExceptions => "deny.toml",
        }
    }

    fn parse(name: &str) -> Option<Check> {
        Check::ALL.into_iter().find(|c| c.name() == name)
    }
}

/// The name of a result in a guard report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckName {
    /// The implicit check enabled by `scan_roots`.
    ScanRoots,
    /// A check listed in guard.toml's `checks`.
    Configured(Check),
}

impl CheckName {
    /// The name as written in the report.
    pub fn name(self) -> &'static str {
        match self {
            Self::ScanRoots => "scan-roots",
            Self::Configured(check) => check.name(),
        }
    }
}

/// The full list of checks for a loaded config, in report order.
pub fn expected_checks(config: &Config) -> impl Iterator<Item = CheckName> + '_ {
    config
        .scan_roots
        .as_ref()
        .map(|_| CheckName::ScanRoots)
        .into_iter()
        .chain(config.checks.iter().copied().map(CheckName::Configured))
}

/// guard.toml: the checks to run, the folder of their baselines, and the
/// path rules that mark test code.
#[derive(Debug, Clone)]
pub struct Config {
    /// The baseline folder, from the repository root, with `/`.
    pub baselines: String,
    pub checks: Vec<Check>,
    /// Cargo package directories to scan, relative to the repository root.
    /// Omitted for the conventional `crates/*` layout.
    pub packages: Option<Vec<PathBuf>>,
    /// `scan_roots`: the folders whose `.rs` files are the product code,
    /// from the repository root, each part a name or a one-part glob
    /// (`crates/*/src`, `apps/*/src-tauri/src`). The scans read exactly
    /// those, and the `scan-roots` result fails each workspace target's
    /// source outside them. Instead of `packages`.
    pub scan_roots: Option<Vec<String>>,
    /// `tests`: globs, from the repository root, of source files that are
    /// test code. The scans skip them, as they skip `#[cfg(test)]` items.
    pub tests: Vec<Glob>,
    /// `spawner`: globs, from the repository root, of the files that are
    /// the one spawner, where `one-spawner` allows a raw process start.
    pub spawner: Vec<Glob>,
}

impl Config {
    /// The guard.toml at `top`: `baselines = "<folder>"`, `checks = [..]`
    /// with optional `packages = ["<directory>", ..]` or `scan_roots =
    /// ["<folder>", ..]`, `tests = ["<glob>", ..]` and `spawner =
    /// ["<glob>", ..]`. Use `"."` for a package at the root. `one-spawner`
    /// needs `spawner`. A glob has
    /// `**` (any folders), `*` and `?` (within a name), as `affected`'s
    /// rules do.
    pub fn load(top: &Path) -> Result<Config, GraphError> {
        Self::load_with(top, false)
    }

    fn load_with(top: &Path, confined: bool) -> Result<Config, GraphError> {
        let path = top.join(CONFIG);
        let text = match repository_file(top, Path::new(CONFIG)).and_then(fs::read_to_string) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(GraphError::not_found(
                    Code::GuardConfigMissing,
                    format!("there is no {CONFIG} at {}", path.display()),
                )
                .with_hint(format!(
                    "write {CONFIG} there, naming `baselines` (a folder) and `checks`"
                )));
            }
            Err(e) => return Err(invalid(format!("{CONFIG} can't be read: {}", e.kind()))),
        };
        Self::parse(&text).map_err(|error| private_error(confined, CONFIG, error))
    }

    fn parse(text: &str) -> Result<Self, GraphError> {
        let doc: toml_edit::DocumentMut = text
            .parse()
            .map_err(|_| invalid(format!("{CONFIG} isn't valid TOML")))?;
        if let Some((key, _)) = doc.iter().find(|(k, _)| {
            !matches!(
                *k,
                "baselines" | "checks" | "packages" | "scan_roots" | "tests" | "spawner"
            )
        }) {
            return Err(invalid(format!(
                "{CONFIG} has `{key}`; it takes only `baselines`, `checks`, `packages`, \
                 `scan_roots`, `tests` and `spawner`"
            )));
        }
        let baselines = doc
            .get("baselines")
            .and_then(|v| v.as_str())
            .filter(|v| {
                !v.trim().is_empty()
                    && Path::new(v)
                        .components()
                        .all(|part| matches!(part, Component::CurDir | Component::Normal(_)))
            })
            .ok_or_else(|| invalid(format!("{CONFIG} needs `baselines`, a folder")))?
            .trim_end_matches('/')
            .to_string();
        let names = doc
            .get("checks")
            .and_then(|v| v.as_array())
            .ok_or_else(|| invalid(format!("{CONFIG} needs `checks`, a list of names")))?;
        let mut checks = Vec::new();
        for v in names.iter() {
            let name = v.as_str().unwrap_or_default();
            let check = Check::parse(name).ok_or_else(|| {
                invalid(format!(
                    "{CONFIG} names the check `{name}`, which isn't one: {}",
                    Check::ALL.map(Check::name).join(", ")
                ))
            })?;
            if !checks.contains(&check) {
                checks.push(check);
            }
        }
        let tests = globs(&doc, "tests")?;
        let spawner = globs(&doc, "spawner")?;
        if checks.contains(&Check::OneSpawner) && spawner.is_empty() {
            return Err(invalid(format!(
                "{CONFIG} enables `one-spawner` and names no `spawner` files"
            )));
        }
        let packages = package_paths(&doc)?;
        let scan_roots = scan_roots(&doc)?;
        if packages.is_some() && scan_roots.is_some() {
            return Err(invalid(format!(
                "{CONFIG} takes `packages` or `scan_roots`, not both"
            )));
        }
        Ok(Config {
            baselines,
            checks,
            packages,
            scan_roots,
            tests,
            spawner,
        })
    }

    fn layout(&self) -> scan::Layout<'_> {
        scan::Layout {
            packages: self.packages.as_deref(),
            roots: self.scan_roots.as_deref(),
        }
    }

    /// The baseline file of `check`, from the repository root.
    pub fn baseline(&self, check: Check) -> String {
        match check {
            Check::NotMoved => NOT_MOVED.to_owned(),
            Check::DenyExceptions => check.baseline().to_owned(),
            _ => format!("{}/{}", self.baselines, check.baseline()),
        }
    }
}

fn package_paths(doc: &toml_edit::DocumentMut) -> Result<Option<Vec<PathBuf>>, GraphError> {
    let Some(packages) = doc.get("packages") else {
        return Ok(None);
    };
    let wrong = || {
        invalid(format!(
            "{CONFIG}'s `packages` must list relative package directories"
        ))
    };
    let paths = packages
        .as_array()
        .ok_or_else(wrong)?
        .iter()
        .map(|value| {
            let text = value
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(wrong)?;
            let path = Path::new(text);
            if !path
                .components()
                .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
            {
                return Err(wrong());
            }
            Ok(path
                .components()
                .filter(|part| *part != Component::CurDir)
                .collect())
        })
        .collect::<Result<BTreeSet<PathBuf>, GraphError>>()?;
    Ok(Some(paths.into_iter().collect()))
}

/// guard.toml's `scan_roots`: folders from the root, `/`-separated, each
/// part a plain name or a glob within that one part (no `**`).
fn scan_roots(doc: &toml_edit::DocumentMut) -> Result<Option<Vec<String>>, GraphError> {
    let Some(roots) = doc.get("scan_roots") else {
        return Ok(None);
    };
    let wrong = || {
        invalid(format!(
            "{CONFIG}'s `scan_roots` must list folders from the root, each part a name or a \
             one-part glob"
        ))
    };
    let roots = roots.as_array().ok_or_else(wrong)?;
    let mut out = BTreeSet::new();
    for root in roots.iter() {
        let root = root.as_str().ok_or_else(wrong)?;
        let plain = root.split('/').all(|part| {
            !matches!(part, "" | "." | ".." | "**")
                && !part.contains('\\')
                && Glob::parse(part).is_ok()
        });
        if !plain {
            return Err(wrong());
        }
        out.insert(root.to_owned());
    }
    Ok(Some(out.into_iter().collect()))
}

/// guard.toml's list of path globs `key`, empty when it's absent.
fn globs(doc: &toml_edit::DocumentMut, key: &str) -> Result<Vec<Glob>, GraphError> {
    let Some(rules) = doc.get(key) else {
        return Ok(Vec::new());
    };
    let wrong = || invalid(format!("{CONFIG}'s `{key}` must be a list of path globs"));
    let rules = rules.as_array().ok_or_else(wrong)?;
    let mut out = Vec::new();
    for v in rules.iter() {
        let text = v.as_str().ok_or_else(wrong)?;
        out.push(Glob::parse(text).map_err(|e| invalid(format!("{CONFIG}'s `{key}`: {e}")))?);
    }
    Ok(out)
}

/// A baseline file that isn't well formed: a refusal (exit 1), like a bad
/// guard.toml, not a violation of the rule it holds.
fn bad_baseline(rel: &str, wrong: Vec<Violation>) -> GraphError {
    let message = wrong
        .into_iter()
        .map(|v| v.message)
        .collect::<Vec<_>>()
        .join("; ");
    invalid_baseline(rel, message)
}

fn invalid_baseline(rel: &str, message: String) -> GraphError {
    GraphError::new(
        ErrorKind::Usage,
        Diagnostic::error(Code::GuardConfigInvalid, message).at(rel.to_string(), None),
    )
}

fn invalid(message: String) -> GraphError {
    GraphError::new(
        ErrorKind::Usage,
        Diagnostic::error(Code::GuardConfigInvalid, message).at(CONFIG, None),
    )
}

/// What a check found wrong: the rule (the check's baseline), the file
/// and line it's at, and the baseline entry it exceeds, when there are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Violation {
    /// The baseline whose rule it breaks.
    pub rule: String,
    /// The source file, from the repository root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The first line over the baseline (1-based). None for an entry no
    /// code needs any more, which `entry` names, and for a measured count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    /// The baseline entry exceeded or no longer needed, as the baseline
    /// writes it (`function = count`, `command = ceiling`, a listed file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<String>,
    pub message: String,
}

/// One check's result.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CheckData {
    pub name: String,
    /// Its baseline file, from the repository root.
    pub baseline: String,
    /// `passed`, `failed`, or `not_measured` (a check needing measurements
    /// that was given none, whose baseline alone passed).
    pub status: String,
    pub violations: Vec<Violation>,
    /// Informational counts: `clippy-lints` warnings by lint and
    /// `script-files` paths by top folder (`.` for the repository root).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counts: BTreeMap<String, usize>,
}

/// What `guard` reports.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct GuardData {
    pub checks: Vec<CheckData>,
    /// Violations across every check.
    pub violations: usize,
    /// With `--base`: where its approvals and credit came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<BaseData>,
}

/// `--base`'s reading of the branch (GUARDDECISION): the trusted main
/// ref, the commits whose `DECISION:` lines approve growth and the kinds
/// they approve, and the main commits whose growth isn't the branch's.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct BaseData {
    /// The base commit.
    pub commit: String,
    /// The trusted main ref: `mdkg.mainRef`, else `main`.
    pub main_ref: String,
    /// Its commit. None when it names none: approvals then come from
    /// HEAD's first-parent commits since the base, and no commit is
    /// credited.
    pub main: Option<String>,
    /// The branch's own commits whose `DECISION:` lines approve growth.
    pub approving: Vec<String>,
    /// The kinds those lines approve: `owner`, `split`, `count`,
    /// `expiry`, `script-files`.
    pub approved: Vec<String>,
    /// The main commits the branch builds on (cut from or merged), whose
    /// growth passed guard on main.
    pub credited: Vec<String>,
}

/// `guard`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardRequest {
    /// A measurement for `git-spawn-budgets`: a JSON object of each
    /// command's count, a path relative to the caller's folder.
    #[serde(default)]
    pub measured: Option<String>,
    /// A file of Cargo version 1 metadata for the `layers` check, relative
    /// to the caller's folder.
    #[serde(default)]
    pub cargo_metadata: Option<String>,
    /// Compare baseline allowances against this commit or ref.
    #[serde(default)]
    pub base: Option<String>,
    /// `cargo clippy --message-format=json` output for the `clippy-lints`
    /// check, relative to the caller's folder.
    #[serde(default)]
    pub clippy: Option<String>,
}

/// The sources, read once for every check that scans them.
type Product = OnceCell<scan::Sources>;

#[derive(Default)]
struct Resources {
    product: Product,
    template_owners: OnceCell<BTreeSet<String>>,
}

#[derive(Default)]
struct Inputs<'a> {
    measured: Option<&'a BTreeMap<String, usize>>,
    cargo_metadata: Option<&'a CargoMetadata>,
    clippy: Option<&'a BTreeMap<String, usize>>,
    product_clippy: Option<(&'a str, &'a [PathBuf])>,
    confined: bool,
}

/// Check Cargo JSON output from the product Clippy profile against the
/// call allowances already checked by the baseline ratchet.
pub fn check_product_clippy(
    top: &Path,
    metadata: &CargoMetadata,
    messages: &str,
    scope: ClippyScope<'_>,
) -> Result<Vec<Violation>, GraphError> {
    let stale_roots = match scope {
        ClippyScope::Workspace => vec![PathBuf::new()],
        ClippyScope::Packages(names) => metadata.member_paths(top, names)?,
        ClippyScope::AdditionalFeatures => Vec::new(),
    };
    check_configured(
        top,
        Check::ClippyExpect,
        &Inputs {
            cargo_metadata: Some(metadata),
            product_clippy: Some((messages, &stale_roots)),
            confined: true,
            ..Inputs::default()
        },
    )
    .map(Option::unwrap_or_default)
}

/// The lint names configured by `clippy-lints` (`guard/clippy-lints.toml`),
/// or empty when `clippy-lints` is not enabled in `guard.toml`.
pub fn clippy_lint_names(top: &Path) -> Result<Vec<String>, GraphError> {
    let config = Config::load_with(top, true)?;
    if !config.checks.contains(&Check::ClippyLints) {
        return Ok(Vec::new());
    }
    let rel = config.baseline(Check::ClippyLints);
    let text = baseline_text(top, Check::ClippyLints, &rel)?;
    let (baseline, _) = Baseline::parse(Check::ClippyLints, &rel, &text, None, None)
        .map_err(|error| private_error(true, &rel, error))?;
    match baseline.rules {
        Rules::Lints(lints) => Ok(lints),
        _ => unreachable!("clippy-lints parses as lint names"),
    }
}

/// Measure `clippy-lints` from already-produced `cargo clippy --message-format=json`
/// output without invoking Clippy a second time. Returns `None` when
/// `clippy-lints` is not enabled in `guard.toml`.
pub fn check_clippy_lints(
    top: &Path,
    messages: &str,
) -> Result<Option<BTreeMap<String, usize>>, GraphError> {
    let lints = clippy_lint_names(top)?;
    if lints.is_empty() {
        return Ok(None);
    }
    measured_clippy_lints(&lints, messages).map(Some)
}

/// Count the lints enabled for this particular product Clippy invocation.
pub fn measured_clippy_lints(
    lints: &[String],
    messages: &str,
) -> Result<BTreeMap<String, usize>, GraphError> {
    let found = parse_clippy_messages(messages, "product Clippy output")?;
    Ok(listed_lint_counts(lints, &found))
}

fn listed_lint_counts(
    lints: &[String],
    found: &BTreeMap<String, usize>,
) -> BTreeMap<String, usize> {
    lints
        .iter()
        .map(|lint| (lint.clone(), found.get(lint).copied().unwrap_or(0)))
        .collect()
}

/// Targets compiled in a product Clippy pass. The primary passes also
/// require every active allowance in their selected members to be used.
#[derive(Debug)]
pub enum ClippyScope<'a> {
    /// All workspace members with default features.
    Workspace,
    /// These workspace package names with default features.
    Packages(&'a [&'a str]),
    /// An extra feature configuration that checks for new calls.
    AdditionalFeatures,
}

/// One check's violations at `top`, against the baselines guard.toml
/// names there; `measured` is `git-spawn-budgets`' measurement. `None`
/// when the check needs a measurement and has none: its baseline was
/// still read. A check guard.toml doesn't enable refuses, so a test that
/// runs a check through this fails when `mdkg guard` would skip it.
pub fn check(
    top: &Path,
    check: Check,
    measured: Option<&BTreeMap<String, usize>>,
) -> Result<Option<Vec<Violation>>, GraphError> {
    check_configured(
        top,
        check,
        &Inputs {
            measured,
            ..Inputs::default()
        },
    )
}

/// Run the configured layer check against the caller's parsed Cargo metadata.
pub fn check_layers(
    top: &Path,
    metadata: &CargoMetadata,
) -> Result<Option<Vec<Violation>>, GraphError> {
    check_configured(
        top,
        Check::Layers,
        &Inputs {
            cargo_metadata: Some(metadata),
            ..Inputs::default()
        },
    )
}

fn check_configured(
    top: &Path,
    check: Check,
    inputs: &Inputs<'_>,
) -> Result<Option<Vec<Violation>>, GraphError> {
    let config = Config::load(top)?;
    if !config.checks.contains(&check) {
        return Err(invalid(format!(
            "{CONFIG} doesn't enable `{}`, so `{BIN} guard` doesn't run it: add it to `checks`",
            check.name()
        )));
    }
    let now = mdkg_format::time::rfc3339(mdkg_format::time::now_ms());
    run_one(
        top,
        &config,
        check,
        &Resources::default(),
        inputs,
        &now[..10],
        None,
    )
    .map(|(found, _)| found)
}

/// The product sources, read once for every check that scans them.
fn product_sources<'p>(
    top: &Path,
    config: &Config,
    product: &'p Product,
    metadata: Option<&CargoMetadata>,
) -> Result<&'p scan::Sources, GraphError> {
    if let Some(p) = product.get() {
        return Ok(p);
    }
    let read = scan::sources_in(top, &config.tests, &config.layout(), metadata).map_err(|e| {
        GraphError::failure(
            Code::IoReadFailed,
            format!("the package sources can't be read: {e}"),
        )
    })?;
    Ok(product.get_or_init(|| read))
}

fn template_owner_ids(top: &Path) -> Result<BTreeSet<String>, GraphError> {
    let rel = mdkg_graph::config::CONFIG_PATH;
    match repository_file(top, Path::new(rel)) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(invalid(error.to_string())),
    }
    let mut config = mdkg_graph::config::load(top)?;
    // A host's guard reads owner documents from this checkout.
    config.store_work_dir = None;
    for workspace in config
        .workspaces
        .iter()
        .filter(|workspace| workspace.enabled)
    {
        let base = Path::new(&workspace.path).join(&workspace.mdkg_dir);
        for folder in mdkg_graph::discovery::DOC_FOLDERS {
            match repository_path(top, &base.join(folder)) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(_) => {
                    return Err(invalid(
                        "guard owner documents must be in the checkout".into(),
                    ));
                }
            }
        }
    }
    let index = mdkg_graph::index::build(top, &config)?;
    Ok(index
        .nodes
        .into_iter()
        .filter(|node| crate::leases::claim::has_template_body(&node.body))
        .map(|node| node.id)
        .collect())
}

/// A check's violations (None when it wasn't measured), and what a
/// report-only check counted.
type Measured = (Option<Vec<Violation>>, BTreeMap<String, usize>);

fn baseline_text(top: &Path, check: Check, rel: &str) -> Result<String, GraphError> {
    repository_file(top, Path::new(rel))
        .and_then(fs::read_to_string)
        .map_err(|e| {
            invalid(format!(
                "{CONFIG} enables `{}`, and its baseline {rel} can't be read: {}",
                check.name(),
                e.kind(),
            ))
        })
}

fn run_one(
    top: &Path,
    config: &Config,
    check: Check,
    resources: &Resources,
    inputs: &Inputs<'_>,
    today: &str,
    base: Option<&Base>,
) -> Result<Measured, GraphError> {
    let rel = config.baseline(check);
    let text = baseline_text(top, check, &rel)?;
    let spawn = if check == Check::ClippyExpect {
        let path = config.baseline(Check::SpawnAllowlist);
        let text = baseline_text(top, check, &path)?;
        Some((path, text))
    } else {
        None
    };
    let sources = || product_sources(top, config, &resources.product, inputs.cargo_metadata);
    let (baseline, mut violations) = Baseline::parse(
        check,
        &rel,
        &text,
        Some(today),
        spawn
            .as_ref()
            .map(|(path, text)| (path.as_str(), text.as_str())),
    )
    .map_err(|error| private_error(inputs.confined, &rel, error))?;
    if baseline.has_owners() {
        if resources.template_owners.get().is_none() {
            let ids = template_owner_ids(top).map_err(|error| {
                private_error(inputs.confined, mdkg_graph::config::CONFIG_PATH, error)
            })?;
            resources.template_owners.get_or_init(|| ids);
        }
        if let Some(ids) = resources.template_owners.get() {
            violations.extend(baseline.template_owners(check.baseline(), ids));
        }
    }
    if let Some(base) = base {
        violations.extend(base.growth(check, &baseline)?);
    }
    let name = check.baseline();
    let mut counts = BTreeMap::new();
    let found = match baseline.rules {
        Rules::Sites(policy) => {
            let kind = match check {
                Check::SpawnAllowlist => &scan::SPAWN,
                Check::OneSpawner => &scan::RAW_SPAWN,
                Check::TimerAllowlist => &scan::TIMER,
                Check::ProcessTable => &scan::PROCESS,
                _ => unreachable!("site baselines belong to source scans"),
            };
            let mut sites = scan::of(sources()?, kind);
            if check == Check::OneSpawner {
                sites.retain(|file, _| !config.spawner.iter().any(|g| g.matches(file)));
            }
            let mut found = ratchet::compare(name, &sites, &policy.allowed);
            found.extend(ratchet::one_reconcile_pass(name, &policy.marks));
            Some(found)
        }
        Rules::CliModules(modules) => {
            let sources = sources()?;
            let kernel_listed: Vec<_> = modules
                .keys()
                .filter(|key| !key.contains('#'))
                .map(String::as_str)
                .collect();
            let mut found = ratchet::thin_cli(
                name,
                &ratchet::op_logic_modules(&sources.code),
                &kernel_listed,
            );
            found.extend(ratchet::thin_cli_apis(
                name,
                &ratchet::forbidden_cli_api_modules(&sources.code),
                &modules,
            ));
            Some(found)
        }
        // The text checks read every source and script under their roots,
        // test code included, not the product sources.
        Rules::Modules(listed) if matches!(check, Check::NegativeKill | Check::TestHygiene) => {
            let scan = match check {
                Check::NegativeKill => kill::check,
                _ => hygiene::check,
            };
            Some(scan(top, name, &listed).map_err(|e| {
                GraphError::failure(
                    Code::IoReadFailed,
                    format!("the sources and scripts can't be read: {e}"),
                )
            })?)
        }
        // The merged table's test holds the names to it; here, only
        // their lifetimes and, with `--base`, their growth are checked.
        Rules::Modules(_) | Rules::Deny(_) => Some(Vec::new()),
        Rules::Lints(lints) => inputs.clippy.map(|found| {
            counts = listed_lint_counts(&lints, found);
            Vec::new()
        }),
        Rules::Budgets(ceilings) => inputs
            .measured
            .map(|measured| ratchet::over_budget(name, measured, &ceilings)),
        Rules::Sizes(sizes) => {
            // Scan roots name every folder a host's checks read, this one's too.
            let mut targets = match config.scan_roots {
                Some(_) => scan::Sources::default(),
                None => {
                    scan::other_targets_in(top, config.packages.as_deref(), inputs.cargo_metadata)
                        .map_err(|e| {
                        GraphError::failure(
                            Code::IoReadFailed,
                            format!("the crates' other targets can't be read: {e}"),
                        )
                    })?
                }
            };
            let product = sources()?;
            targets
                .code
                .retain(|file, _| !product.code.contains_key(file));
            let files = size::Files(vec![product, &targets]);
            let mut found = size::check(name, &files, &sizes);
            if let Some(base) = base {
                found.extend(base.sizes_grown(name, &sizes, &files)?);
            }
            Some(found)
        }
        Rules::Scripts(paths) => Some(scripts::check(
            top,
            &rel,
            &paths,
            base,
            inputs.confined,
            &mut counts,
        )?),
        Rules::Layers(policy) => inputs
            .cargo_metadata
            .map(|metadata| layers::check(top, &policy, metadata))
            .transpose()?,
        Rules::Interims(rows) => Some(rows.compare(name, sources()?)),
        Rules::Expectations(rows) => {
            let sources = sources()?;
            let mut found = rows.compare(name, sources);
            if let Some((messages, stale_roots)) = inputs.product_clippy {
                found.extend(
                    rows.calls
                        .measure(name, sources, messages, stale_roots, std::env::consts::OS)
                        .map_err(|message| invalid(format!("product Clippy output: {message}")))?,
                );
            }
            Some(found)
        }
    };
    let measured = found.is_some();
    violations.extend(found.into_iter().flatten());
    Ok((
        (measured || !violations.is_empty()).then_some(violations),
        counts,
    ))
}

/// `guard.check`.
pub(crate) fn guard(call: &Call, req: &GuardRequest) -> Report<GuardData> {
    run(
        &repository_top(call.top()),
        req,
        call.now_ms(),
        false,
        |path| call.caller_path(path),
    )
    .unwrap_or_else(crate::op::failed)
}

/// Check the repository rooted at `root` using its guard.toml and
/// baselines. Relative measurement paths are relative to `root`.
/// Source checks require current Cargo metadata supplied by the caller.
/// Base comparisons read a main checkout or a linked worktree in git's own
/// layout, and only what the source reader opens there
/// ([`mdkg_git::source::SourceRepo::confined`]).
/// The check runs in process and never opens a coordinator store.
pub fn check_repository(root: &Path, options: &GuardRequest) -> Report<GuardData> {
    crate::CallInputs::default().scope(|| {
        let result = (|| {
            let top = root.canonicalize().map_err(|e| {
                GraphError::failure(
                    Code::IoReadFailed,
                    format!("{}: {}", root.display(), e.kind()),
                )
            })?;
            run(&top, options, mdkg_format::time::now_ms(), true, |input| {
                let path = Path::new(input);
                let rel = if path.is_absolute() {
                    path.strip_prefix(&top)
                        .or_else(|_| path.strip_prefix(root))
                        .unwrap_or(path)
                } else {
                    path
                };
                repository_file(&top, rel).map_err(|e| {
                    GraphError::usage(
                        Code::UsageInvalidArguments,
                        format!("{}: {}", path.display(), e.kind()),
                    )
                })
            })
        })();
        result.unwrap_or_else(crate::op::failed)
    })
}

fn run(
    top: &Path,
    req: &GuardRequest,
    now_ms: u64,
    confined: bool,
    input_path: impl Fn(&str) -> Result<PathBuf, GraphError>,
) -> Result<Report<GuardData>, GraphError> {
    let config = Config::load_with(top, confined)?;
    scripts::require_enabled(top, &config, confined)?;
    let base = req
        .base
        .as_deref()
        .map(|revision| Base::open(top, revision, &config, confined))
        .transpose()?;
    let now = mdkg_format::time::rfc3339(now_ms);
    let measured = match &req.measured {
        Some(path) => Some(read_measured(&input_path(path)?)?),
        None => None,
    };
    let cargo_metadata = match &req.cargo_metadata {
        Some(path) => Some(read_cargo_metadata(&input_path(path)?)?),
        None => None,
    };
    let clippy = match &req.clippy {
        Some(path) => Some(read_clippy(&input_path(path)?)?),
        None => None,
    };
    let source_checks = config.checks.iter().any(|check| {
        matches!(
            check,
            Check::SpawnAllowlist
                | Check::OneSpawner
                | Check::TimerAllowlist
                | Check::CliOpModules
                | Check::ProcessTable
                | Check::FileSize
                | Check::Interim
                | Check::ClippyExpect
        )
    });
    if cargo_metadata.is_none() {
        let needed = if config.scan_roots.is_some() {
            Some("scan_roots require --cargo-metadata")
        } else {
            ((confined || config.packages.is_some()) && source_checks)
                .then_some("source checks require --cargo-metadata")
        };
        if let Some(message) = needed {
            return Err(GraphError::usage(Code::UsageInvalidArguments, message));
        }
    }
    let inputs = Inputs {
        measured: measured.as_ref(),
        cargo_metadata: cargo_metadata.as_ref(),
        clippy: clippy.as_ref(),
        product_clippy: None,
        confined,
    };
    let resources = Resources::default();
    let mut checks = Vec::new();
    let mut diagnostics = Vec::new();
    let mut total = 0;
    for check_name in expected_checks(&config) {
        let result = match check_name {
            CheckName::ScanRoots => {
                let roots = config.scan_roots.as_deref().expect("configured scan roots");
                let metadata = cargo_metadata.as_ref().expect("required Cargo metadata");
                let sources = product_sources(top, &config, &resources.product, Some(metadata))?;
                scan_roots_result(top, roots, metadata, sources)?
            }
            CheckName::Configured(check) => {
                let baseline = config.baseline(check);
                let (found, counts) = run_one(
                    top,
                    &config,
                    check,
                    &resources,
                    &inputs,
                    &now[..10],
                    base.as_ref(),
                )?;
                let status = match &found {
                    None => {
                        let input = match check {
                            Check::Layers => "Cargo metadata (--cargo-metadata)",
                            Check::ClippyLints => "clippy's JSON messages (--clippy)",
                            _ => "a measurement (--measured)",
                        };
                        diagnostics.push(
                            Diagnostic::new(
                                Code::GuardNotMeasured,
                                Severity::Info,
                                format!(
                                    "{} needs {input}; only {baseline} was checked",
                                    check.name()
                                ),
                            )
                            .at(baseline.clone(), None),
                        );
                        "not_measured"
                    }
                    Some(v) if v.is_empty() => "passed",
                    Some(_) => "failed",
                };
                CheckData {
                    name: check_name.name().to_owned(),
                    baseline,
                    status: status.to_owned(),
                    violations: found.unwrap_or_default(),
                    counts,
                }
            }
        };
        for v in &result.violations {
            let mut d = Diagnostic::error(Code::GuardViolation, v.message.clone());
            d = match &v.path {
                Some(path) => d.at(path.clone(), v.line),
                None => d.at(result.baseline.clone(), None),
            };
            diagnostics.push(d);
        }
        total += result.violations.len();
        checks.push(result);
    }
    let mut report = Report::ok(GuardData {
        checks,
        violations: total,
        base: base.as_ref().map(|base| base.data().clone()),
    });
    report.diagnostics = diagnostics;
    if total > 0 {
        report.failure = Some(ErrorKind::Validation);
    }
    Ok(report)
}

/// `scan-roots`: each workspace target's source (build scripts, examples
/// and benches aside) outside guard.toml's `scan_roots` fails, and so does
/// each `#[path]` of the product code whose file is outside them, or that
/// sits inside braces ([`scan::path_modules_outside`]), so code can't leave
/// the scans by sitting elsewhere. The scan reads text: an attribute a
/// macro assembles from tokens (`stringify!`, `concat!`) and a file
/// `include!` pulls in aren't seen.
fn scan_roots_result(
    top: &Path,
    roots: &[String],
    metadata: &CargoMetadata,
    sources: &scan::Sources,
) -> Result<CheckData, GraphError> {
    let unread = |e: io::Error| {
        GraphError::failure(
            Code::IoReadFailed,
            format!("the package sources can't be read: {e}"),
        )
    };
    let violation = |path: String, line: Option<usize>, message: String| Violation {
        rule: CONFIG.to_owned(),
        path: Some(path),
        line,
        entry: None,
        message,
    };
    let mut violations: Vec<Violation> = scan::outside_roots(top, roots, metadata)
        .map_err(unread)?
        .into_iter()
        .map(|file| {
            let message =
                format!("{file} is a workspace target's source outside {CONFIG}'s scan_roots");
            violation(file, None, message)
        })
        .collect();
    for (file, line, named) in
        scan::path_modules_outside(top, roots, metadata, sources).map_err(unread)?
    {
        let message = format!(
            "{file}:{line} loads the module {named:?} (#[path]) from outside {CONFIG}'s scan_roots"
        );
        violations.push(violation(file, Some(line), message));
    }
    Ok(CheckData {
        name: CheckName::ScanRoots.name().to_owned(),
        baseline: CONFIG.to_owned(),
        status: if violations.is_empty() {
            "passed"
        } else {
            "failed"
        }
        .to_owned(),
        violations,
        counts: BTreeMap::new(),
    })
}

fn private_error(private: bool, path: &str, error: GraphError) -> GraphError {
    if private {
        let diagnostic = Diagnostic::error(
            error.diagnostic.code,
            format!("{path}: invalid configuration"),
        )
        .at(path, None);
        GraphError::new(error.kind, diagnostic)
    } else {
        error
    }
}

/// Where guard.toml belongs for `folder`: the repository's top, the
/// nearest folder at or above it holding `.git` (a folder, or a worktree's
/// file), or `folder` itself outside any repository. A guard.toml in a
/// folder below the top isn't read. Read from the file system, with no git
/// process.
pub fn repository_top(folder: &Path) -> std::path::PathBuf {
    folder
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(folder)
        .to_path_buf()
}

/// A measurement file: a JSON object of each command's count.
fn read_measured(path: &Path) -> Result<BTreeMap<String, usize>, GraphError> {
    let text = fs::read_to_string(path).map_err(|e| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "the measurement {} can't be read: {}",
                path.display(),
                e.kind()
            ),
        )
    })?;
    serde_json::from_str(&text).map_err(|_| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "the measurement {} isn't a JSON object of counts",
                path.display()
            ),
        )
    })
}

/// Each lint's warnings in `cargo clippy --message-format=json` output,
/// counted once per primary span: a file built for several targets
/// (`--all-targets`) repeats its messages. A run that didn't finish
/// cleanly is refused.
fn read_clippy(path: &Path) -> Result<BTreeMap<String, usize>, GraphError> {
    let label = format!("the clippy messages {}", path.display());
    let text = fs::read_to_string(path).map_err(|e| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!("{label} can't be read: {}", e.kind()),
        )
    })?;
    parse_clippy_messages(&text, &label)
}

fn parse_clippy_messages(text: &str, source: &str) -> Result<BTreeMap<String, usize>, GraphError> {
    let bad = |message: String| {
        GraphError::usage(Code::UsageInvalidArguments, format!("{source} {message}"))
    };
    let mut seen = BTreeSet::new();
    let mut finished = false;
    for (n, line) in text
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|_| bad(format!("line {} isn't a JSON message", n + 1)))?;
        match value["reason"].as_str() {
            Some("build-finished") => {
                if value["success"] != true {
                    return Err(bad("are from a build that failed".to_owned()));
                }
                finished = true;
            }
            Some("compiler-message") => {
                let message = &value["message"];
                let Some(lint) = message["code"]["code"].as_str() else {
                    continue;
                };
                let spans = message["spans"].as_array().into_iter().flatten();
                let primary: Vec<_> = spans
                    .filter(|span| span["is_primary"] == true)
                    .map(|span| {
                        (
                            span["file_name"].to_string(),
                            span["line_start"].to_string(),
                            span["column_start"].to_string(),
                        )
                    })
                    .collect();
                seen.insert((lint.to_owned(), primary));
            }
            _ => {}
        }
    }
    if !finished {
        return Err(bad(
            "have no build-finished message: rerun clippy to its end".to_owned(),
        ));
    }
    let mut counts = BTreeMap::new();
    for (lint, _) in seen {
        *counts.entry(lint).or_insert(0) += 1;
    }
    Ok(counts)
}

fn read_cargo_metadata(path: &Path) -> Result<CargoMetadata, GraphError> {
    let data = fs::read(path).map_err(|e| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "the Cargo metadata {} can't be read: {}",
                path.display(),
                e.kind()
            ),
        )
    })?;
    serde_json::from_slice(&data).map_err(|_| {
        GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "the Cargo metadata {} is invalid JSON or has the wrong shape",
                path.display()
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_checks_include_scan_roots_only_when_configured() {
        let text = "baselines = \"guard\"\nchecks = [\"clippy-lints\", \"layers\"]\n";
        let configured = [
            CheckName::Configured(Check::ClippyLints),
            CheckName::Configured(Check::Layers),
        ];
        let config = Config::parse(text).expect("config without scan roots");
        assert_eq!(expected_checks(&config).collect::<Vec<_>>(), configured);

        let config = Config::parse(&format!("{text}scan_roots = [\"src\"]\n"))
            .expect("config with scan roots");
        assert_eq!(
            expected_checks(&config).collect::<Vec<_>>(),
            [CheckName::ScanRoots, configured[0], configured[1]],
        );
        assert_eq!(CheckName::ScanRoots.name(), "scan-roots");
    }

    #[test]
    fn runner_reports_the_expected_checks() {
        let dir = std::env::temp_dir().join(format!("mdkg-guard-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(dir.join("guard")).expect("baseline folder");
        let dir = dir.canonicalize().expect("fixture root");
        fs::write(dir.join("guard/clippy-lints.toml"), "lints = []\n").expect("lint baseline");
        fs::create_dir(dir.join("src")).expect("scan root");
        fs::write(
            dir.join("metadata.json"),
            serde_json::json!({
                "version": 1,
                "workspace_root": dir,
                "workspace_members": [],
                "packages": [],
            })
            .to_string(),
        )
        .expect("Cargo metadata fixture");

        let request = GuardRequest {
            cargo_metadata: Some("metadata.json".to_owned()),
            ..GuardRequest::default()
        };
        for scan_roots in ["", "scan_roots = [\"src\"]\n", "scan_roots = []\n"] {
            fs::write(
                dir.join(CONFIG),
                format!("baselines = \"guard\"\nchecks = [\"clippy-lints\"]\n{scan_roots}"),
            )
            .expect("guard config fixture");
            let config = Config::load(&dir).expect("loaded fixture config");
            let report = check_repository(&dir, &request);
            assert!(report.failure.is_none(), "{:?}", report.diagnostics);
            let data = report.data.expect("guard report");
            assert_eq!(
                data.checks
                    .iter()
                    .map(|check| check.name.as_str())
                    .collect::<Vec<_>>(),
                expected_checks(&config)
                    .map(CheckName::name)
                    .collect::<Vec<_>>(),
                "{scan_roots:?}",
            );
        }
        fs::remove_dir_all(dir).expect("remove fixture");
    }
}
