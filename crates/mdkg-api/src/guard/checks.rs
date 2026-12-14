//! Run the configured checks and read their measurement inputs.

use super::baseline::{Baseline, Rules};
use super::*;
use mdkg_format::program::BIN;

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
pub(super) fn product_sources<'p>(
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
pub(super) type Measured = (Option<Vec<Violation>>, BTreeMap<String, usize>);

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

pub(super) fn run_one(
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
        Rules::Scripts(mut paths) => {
            if let Some(excluded) = inputs.excluded_scripts {
                paths.retain(|path| !excluded.contains(path));
            }
            Some(scripts::check(
                top,
                &rel,
                &paths,
                base,
                inputs.confined,
                &mut counts,
            )?)
        }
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

/// A measurement file: a JSON object of each command's count.
pub(super) fn read_measured(path: &Path) -> Result<BTreeMap<String, usize>, GraphError> {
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
pub(super) fn read_clippy(path: &Path) -> Result<BTreeMap<String, usize>, GraphError> {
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

pub(super) fn read_cargo_metadata(path: &Path) -> Result<CargoMetadata, GraphError> {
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
