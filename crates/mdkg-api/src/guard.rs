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
mod checks;
mod config;
pub use checks::{
    ClippyScope, check, check_clippy_lints, check_layers, check_product_clippy, clippy_lint_names,
    measured_clippy_lints,
};
use checks::{product_sources, read_cargo_metadata, read_clippy, read_measured, run_one};
pub use config::{
    BaseData, CONFIG, Check, CheckData, CheckName, Config, GuardData, GuardRequest, NOT_MOVED,
    Violation, expected_checks,
};
use config::{bad_baseline, invalid, invalid_baseline};
pub use scripts::is_script;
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

use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_ops::Report;

use crate::Call;

use baseline::Base;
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

/// The sources, read once for every check that scans them.
type Product = OnceCell<scan::Sources>;

#[derive(Default)]
struct Resources {
    product: Product,
    template_owners: OnceCell<BTreeSet<String>>,
}

#[derive(Default)]
struct Inputs<'a> {
    excluded_scripts: Option<&'a BTreeSet<String>>,
    measured: Option<&'a BTreeMap<String, usize>>,
    cargo_metadata: Option<&'a CargoMetadata>,
    clippy: Option<&'a BTreeMap<String, usize>>,
    product_clippy: Option<(&'a str, &'a [PathBuf])>,
    confined: bool,
}

/// `guard.check`.
pub(crate) fn guard(call: &Call, req: &GuardRequest) -> Report<GuardData> {
    run(
        &repository_top(call.top()),
        req,
        call.now_ms(),
        false,
        None,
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
    check_linked(root, options, None)
}

/// Check a receipted export with the script rows excluded by its source
/// policy. Ordinary calls and comparisons against a base stay strict.
pub fn check_export_repository(
    root: &Path,
    options: &GuardRequest,
    excluded_scripts: &BTreeSet<String>,
) -> Report<GuardData> {
    check_linked(root, options, Some(excluded_scripts))
}

fn check_linked(
    root: &Path,
    options: &GuardRequest,
    excluded_scripts: Option<&BTreeSet<String>>,
) -> Report<GuardData> {
    crate::CallInputs::default().scope(|| {
        let result = (|| {
            let top = root.canonicalize().map_err(|e| {
                GraphError::failure(
                    Code::IoReadFailed,
                    format!("{}: {}", root.display(), e.kind()),
                )
            })?;
            run(
                &top,
                options,
                mdkg_format::time::now_ms(),
                true,
                excluded_scripts,
                |input| {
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
                },
            )
        })();
        result.unwrap_or_else(crate::op::failed)
    })
}

fn run(
    top: &Path,
    req: &GuardRequest,
    now_ms: u64,
    confined: bool,
    excluded_scripts: Option<&BTreeSet<String>>,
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
        excluded_scripts: if base.is_none() {
            excluded_scripts
        } else {
            None
        },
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
