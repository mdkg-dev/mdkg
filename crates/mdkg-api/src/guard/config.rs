//! Guard configuration, check names and report types.

use super::{private_error, repository_file, scan};
use mdkg_format::glob::Glob;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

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

    pub(super) fn load_with(top: &Path, confined: bool) -> Result<Config, GraphError> {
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

    pub(super) fn parse(text: &str) -> Result<Self, GraphError> {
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

    pub(super) fn layout(&self) -> scan::Layout<'_> {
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
pub(super) fn bad_baseline(rel: &str, wrong: Vec<Violation>) -> GraphError {
    let message = wrong
        .into_iter()
        .map(|v| v.message)
        .collect::<Vec<_>>()
        .join("; ");
    invalid_baseline(rel, message)
}

pub(super) fn invalid_baseline(rel: &str, message: String) -> GraphError {
    GraphError::new(
        ErrorKind::Usage,
        Diagnostic::error(Code::GuardConfigInvalid, message).at(rel.to_string(), None),
    )
}

pub(super) fn invalid(message: String) -> GraphError {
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

/// `--base`'s reading of the branch: the trusted main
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
