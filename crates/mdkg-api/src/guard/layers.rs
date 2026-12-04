//! Check the workspace graph described by Cargo's version 1 metadata.
//! Ranks constrain direction and the allowlist constrains specific edges.
//! Two rules are opt-in, in `[rules]`: `below_only = true` refuses an edge
//! between crates of the same rank, listed or not, so each layer depends
//! only on the layers below it; `top_targets = [..]` names the only crates
//! the top rank's crates may depend on. An `[[exception]]` edge, temporary
//! and owned, is the one way past either.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_graph::GraphError;
use serde::Deserialize;
use toml_edit::{DocumentMut, Item, TableLike};

use super::baseline::{Entry, Ownership};
use super::{Check, Violation};

type Edge = (String, String);

/// The fields the layer check needs from `cargo metadata --no-deps --format-version 1`.
#[derive(Debug, Deserialize)]
pub struct CargoMetadata {
    version: u32,
    workspace_root: PathBuf,
    workspace_members: BTreeSet<String>,
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    id: String,
    name: String,
    manifest_path: PathBuf,
    dependencies: Vec<Dependency>,
    #[serde(default)]
    targets: Vec<Target>,
}

#[derive(Debug, Deserialize)]
struct Target {
    kind: Vec<String>,
    src_path: PathBuf,
}

#[derive(Debug, Deserialize)]
struct Dependency {
    // Cargo gives the package name here even when its dependency key is renamed.
    name: String,
    path: Option<PathBuf>,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DepKind {
    Normal,
    Build,
    Dev,
}

impl DepKind {
    fn parse(kind: Option<&str>) -> Result<Self, GraphError> {
        match kind {
            None | Some("normal") => Ok(Self::Normal),
            Some("build") => Ok(Self::Build),
            Some("dev") => Ok(Self::Dev),
            Some(other) => Err(invalid_metadata(format!(
                "unknown Cargo dependency kind {other}"
            ))),
        }
    }
}

#[derive(Default)]
pub(super) struct Policy {
    ranks: BTreeMap<String, i64>,
    allowed: BTreeSet<Edge>,
    allowed_build: BTreeSet<Edge>,
    allowed_dev: BTreeSet<Edge>,
    exceptions: BTreeSet<(DepKind, Edge)>,
    rules: Rules,
}

/// `[rules]`: the opt-in rules, both off by default.
#[derive(Default)]
struct Rules {
    /// Refuse same-rank edges, even listed ones.
    below_only: bool,
    /// The only crates the top rank's crates may depend on.
    top_targets: Option<BTreeSet<String>>,
}

impl Rules {
    fn parse(doc: &DocumentMut, ranks: &BTreeMap<String, i64>) -> Result<Self, String> {
        let Some(item) = doc.get("rules") else {
            return Ok(Self::default());
        };
        let table = item.as_table_like().ok_or("expected [rules]")?;
        let mut rules = Self::default();
        for (key, value) in table.iter() {
            match key {
                "below_only" => {
                    rules.below_only = value
                        .as_bool()
                        .ok_or("rules.below_only needs true or false")?;
                }
                "top_targets" => {
                    let wrong =
                        || "rules.top_targets needs a list of ranked crate names".to_owned();
                    let mut names = BTreeSet::new();
                    for name in value.as_array().ok_or_else(wrong)? {
                        let name = name.as_str().filter(|n| ranks.contains_key(*n));
                        names.insert(name.ok_or_else(wrong)?.to_owned());
                    }
                    rules.top_targets = Some(names);
                }
                _ => {
                    return Err(format!(
                        "rules.{key} isn't a rule: they are below_only and top_targets"
                    ));
                }
            }
        }
        Ok(rules)
    }

    /// What `self` loosens against `base`'s rules.
    fn growth(&self, base: &Self) -> Vec<String> {
        let mut grown = Vec::new();
        if base.below_only && !self.below_only {
            grown.push("rule below_only".to_owned());
        }
        match (&self.top_targets, &base.top_targets) {
            (None, Some(_)) => grown.push("rule top_targets".to_owned()),
            (Some(now), Some(was)) => grown.extend(
                now.difference(was)
                    .map(|name| format!("rule top_targets {name}")),
            ),
            _ => {}
        }
        grown
    }
}

impl Policy {
    pub(super) fn parse(doc: &DocumentMut, ownership: &mut Ownership<'_>) -> Result<Self, String> {
        let ranks: BTreeMap<_, _> = table(doc.as_table(), "rank")
            .ok_or("missing [rank]")?
            .iter()
            .map(|(name, value)| {
                value
                    .as_integer()
                    .filter(|rank| *rank >= 0)
                    .map(|rank| (name.to_owned(), rank))
                    .ok_or_else(|| format!("{name} needs a nonnegative integer rank"))
            })
            .collect::<Result<_, _>>()?;
        let edge = |from: &str, to: &str| {
            if ranks.contains_key(from) && ranks.contains_key(to) {
                Ok((from.to_owned(), to.to_owned()))
            } else {
                Err(format!("{from} -> {to} needs a rank for both crates"))
            }
        };

        let mut allowed = BTreeSet::new();
        let mut allowed_build = BTreeSet::new();
        let mut allowed_dev = BTreeSet::new();
        if let Some(value) = doc.get("allow") {
            for (from, row) in value.as_table_like().ok_or("expected [allow]")?.iter() {
                let source = Entry::Row(format!("allow.{from}"));
                let parse_kind = |targets: &Item,
                                  kind: DepKind,
                                  dest: &mut BTreeSet<Edge>,
                                  ownership: &mut Ownership<'_>|
                 -> Result<(), String> {
                    let key = match kind {
                        DepKind::Normal => "targets",
                        DepKind::Build => "build_targets",
                        DepKind::Dev => "dev_targets",
                    };
                    let targets = targets
                        .as_array()
                        .ok_or_else(|| format!("{from} needs an array for {key}"))?;
                    for target in targets {
                        // A string inherits the source row's lifecycle. An owned
                        // target can expire independently without changing its edge.
                        let make_entry = |to: &str| match kind {
                            DepKind::Normal => Entry::Edge(from.to_owned(), to.to_owned()),
                            DepKind::Build => Entry::Row(format!("{from} -> {to} (build)")),
                            DepKind::Dev => Entry::Row(format!("{from} -> {to} (dev)")),
                        };
                        let to = if let Some(row) = target.as_inline_table() {
                            let to = row
                                .get("to")
                                .and_then(|v| v.as_str())
                                .ok_or_else(|| format!("allow.{from}: owned target needs to"))?;
                            ownership.check(make_entry(to), row)?;
                            to
                        } else {
                            let to = target.as_str().ok_or_else(|| {
                                format!("allow.{from} needs a target name or an owned target")
                            })?;
                            ownership.inherit(make_entry(to), &source);
                            to
                        };
                        if !dest.insert(edge(from, to)?) {
                            return Err(format!("duplicate {key} edge {from} -> {to}"));
                        }
                    }
                    Ok(())
                };
                if ownership.historical() && row.is_array() {
                    parse_kind(row, DepKind::Normal, &mut allowed, ownership)?;
                    continue;
                }
                let row = row
                    .as_table_like()
                    .ok_or_else(|| format!("{source} needs a table of targets and ownership"))?;
                if let Some((unknown, _)) = row.iter().find(|(k, _)| {
                    !matches!(
                        *k,
                        "targets"
                            | "build_targets"
                            | "dev_targets"
                            | "owner"
                            | "expires"
                            | "permanent"
                    )
                }) {
                    return Err(format!(
                        "{source} has unknown key `{unknown}` (expected targets, build_targets, dev_targets, and ownership)"
                    ));
                }
                ownership.check(source.clone(), row)?;
                if let Some(targets) = row.get("targets") {
                    parse_kind(targets, DepKind::Normal, &mut allowed, ownership)?;
                }
                if let Some(targets) = row.get("build_targets") {
                    parse_kind(targets, DepKind::Build, &mut allowed_build, ownership)?;
                }
                if let Some(targets) = row.get("dev_targets") {
                    parse_kind(targets, DepKind::Dev, &mut allowed_dev, ownership)?;
                }
            }
        }

        let mut exceptions = BTreeSet::new();
        if let Some(value) = doc.get("exception") {
            for row in value.as_array_of_tables().ok_or("expected [[exception]]")? {
                let from = row
                    .get("from")
                    .and_then(Item::as_str)
                    .ok_or("missing exception from")?;
                let to = row
                    .get("to")
                    .and_then(Item::as_str)
                    .ok_or("missing exception to")?;
                let kind = match row.get("kind") {
                    None => DepKind::Normal,
                    Some(value) => DepKind::parse(Some(
                        value.as_str().ok_or("expected exception kind string")?,
                    ))
                    .map_err(|_| "expected normal, build or dev exception kind")?,
                };
                let (allow, entry) = match kind {
                    DepKind::Normal => (&allowed, Entry::Edge(from.to_owned(), to.to_owned())),
                    DepKind::Build => (
                        &allowed_build,
                        Entry::Row(format!("{from} -> {to} (build)")),
                    ),
                    DepKind::Dev => (&allowed_dev, Entry::Row(format!("{from} -> {to} (dev)"))),
                };
                ownership.check(entry, row)?;
                let edge = edge(from, to)?;
                if allow.contains(&edge) || !exceptions.insert((kind, edge)) {
                    return Err(format!("duplicate edge {from} -> {to}"));
                }
            }
        }
        let rules = Rules::parse(doc, &ranks)?;
        Ok(Self {
            ranks,
            allowed,
            allowed_build,
            allowed_dev,
            exceptions,
            rules,
        })
    }

    /// Why the opt-in rules refuse the edge, when they do.
    fn refused(&self, (from, to): &Edge) -> Option<String> {
        let (Some(rank), Some(to_rank)) = (self.ranks.get(from), self.ranks.get(to)) else {
            return None;
        };
        let top = self.ranks.values().max();
        if self.rules.below_only && rank == to_rank {
            return Some(format!(
                "{from} -> {to} stays at rank {rank}: layers.toml's rules.below_only takes \
                 edges to lower ranks only"
            ));
        }
        match &self.rules.top_targets {
            Some(targets) if Some(rank) == top && !targets.contains(to) => Some(format!(
                "{from} -> {to} leaves the top rank {rank} for a crate rules.top_targets \
                 doesn't name ({})",
                targets.iter().cloned().collect::<Vec<_>>().join(", ")
            )),
            _ => None,
        }
    }

    pub(super) fn growth(&self, base: &Self) -> Vec<String> {
        // A rank change can make an already-listed upward edge permissible.
        let downward = |policy: &Self, (from, to): &Edge| policy.ranks[to] <= policy.ranks[from];
        let mut grown: Vec<_> = self
            .ranks
            .keys()
            .filter(|name| !base.ranks.contains_key(*name))
            .map(|name| format!("rank {name}"))
            .collect();
        grown.extend(
            self.allowed
                .iter()
                .filter(|edge| {
                    !base.allowed.contains(*edge) || (downward(self, edge) && !downward(base, edge))
                })
                .map(|(from, to)| format!("allowed edge {from} -> {to}")),
        );
        grown.extend(
            self.allowed_build
                .iter()
                .filter(|edge| {
                    !base.allowed_build.contains(*edge)
                        || (downward(self, edge) && !downward(base, edge))
                })
                .map(|(from, to)| format!("allowed build edge {from} -> {to}")),
        );
        grown.extend(
            self.allowed_dev
                .iter()
                .filter(|edge| {
                    !base.allowed_dev.contains(*edge)
                        || (downward(self, edge) && !downward(base, edge))
                })
                .map(|(from, to)| format!("allowed dev edge {from} -> {to}")),
        );
        grown.extend(
            self.exceptions
                .difference(&base.exceptions)
                .map(|(kind, (from, to))| match kind {
                    DepKind::Normal => format!("exception {from} -> {to}"),
                    DepKind::Build => format!("build exception {from} -> {to}"),
                    DepKind::Dev => format!("dev exception {from} -> {to}"),
                }),
        );
        grown.extend(self.rules.growth(&base.rules));
        grown
    }
}

impl CargoMetadata {
    pub(super) fn member_paths(
        &self,
        top: &Path,
        names: &[&str],
    ) -> Result<Vec<PathBuf>, GraphError> {
        let members = self.members(top)?;
        names
            .iter()
            .map(|name| {
                let dir = members
                    .iter()
                    .find(|(_, package)| package.name == *name)
                    .map(|(dir, _)| *dir)
                    .ok_or_else(|| invalid_metadata(format!("unknown workspace package {name}")))?;
                Ok(dir
                    .strip_prefix(&self.workspace_root)
                    .expect("workspace member")
                    .to_owned())
            })
            .collect()
    }

    fn members(&self, top: &Path) -> Result<BTreeMap<&Path, &Package>, GraphError> {
        let root = &self.workspace_root;
        if self.version != 1 {
            return Err(invalid_metadata("expected Cargo metadata format version 1"));
        }
        if !root.is_absolute() || (top != root && !top.canonicalize().is_ok_and(|top| top == *root))
        {
            return Err(invalid_metadata(format!(
                "Cargo metadata is for {}, expected {}",
                root.display(),
                top.display()
            )));
        }

        let mut members = BTreeMap::new();
        let mut member_ids = self.workspace_members.clone();
        for package in &self.packages {
            if !self.workspace_members.contains(&package.id) {
                continue;
            }
            let Some(dir) = package
                .manifest_path
                .parent()
                .filter(|dir| dir.starts_with(root))
            else {
                return Err(invalid_metadata(format!(
                    "Cargo metadata for {} has a manifest outside its workspace",
                    package.name
                )));
            };
            if !member_ids.remove(&package.id) || members.insert(dir, package).is_some() {
                return Err(invalid_metadata(format!(
                    "Cargo metadata repeats workspace member {}",
                    package.name
                )));
            }
        }
        if !member_ids.is_empty() {
            return Err(invalid_metadata(
                "Cargo metadata is missing workspace packages",
            ));
        }
        Ok(members)
    }

    /// The workspace members' target entry points, along with their owning
    /// package directories. Build scripts, examples and benches are the
    /// extra targets the file-size check includes.
    pub(super) fn source_targets(
        &self,
        top: &Path,
        packages: Option<&[PathBuf]>,
        extra: bool,
    ) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
        let invalid =
            || std::io::Error::other("invalid workspace package or target in Cargo metadata");
        let mut members = self.members(top).map_err(|_| invalid())?;
        if let Some(packages) = packages {
            members = packages
                .iter()
                .map(|rel| {
                    let (dir, member) = members
                        .get_key_value(self.workspace_root.join(rel).as_path())
                        .ok_or_else(invalid)?;
                    Ok((*dir, *member))
                })
                .collect::<Result<_, std::io::Error>>()?;
        }
        let mut sources = Vec::new();
        for (dir, package) in members {
            if package.targets.is_empty() {
                return Err(invalid());
            }
            let rel_dir = dir
                .strip_prefix(&self.workspace_root)
                .map_err(|_| invalid())?;
            super::repository_file(top, &rel_dir.join("Cargo.toml"))?;
            for target in &package.targets {
                if target.kind.iter().any(|kind| kind == "test") {
                    continue;
                }
                let is_extra = target
                    .kind
                    .iter()
                    .any(|kind| matches!(kind.as_str(), "custom-build" | "bench" | "example"));
                if extra == is_extra {
                    let rel = target
                        .src_path
                        .strip_prefix(&self.workspace_root)
                        .map_err(|_| invalid())?;
                    sources.push((rel_dir.to_path_buf(), super::repository_file(top, rel)?));
                }
            }
        }
        Ok(sources)
    }

    /// Each workspace member's directory under `top`, sorted deepest first so
    /// a nested member matches before an enclosing workspace root package.
    pub(super) fn member_dirs(&self, top: &Path) -> std::io::Result<Vec<PathBuf>> {
        let invalid = || std::io::Error::other("invalid workspace package in Cargo metadata");
        let members = self.members(top).map_err(|_| invalid())?;
        let mut dirs: Vec<PathBuf> = members
            .keys()
            .map(|dir| {
                let rel = dir
                    .strip_prefix(&self.workspace_root)
                    .map_err(|_| invalid())?;
                Ok(top.join(rel))
            })
            .collect::<Result<_, std::io::Error>>()?;
        dirs.sort_by(|a, b| {
            b.components()
                .count()
                .cmp(&a.components().count())
                .then_with(|| a.cmp(b))
        });
        Ok(dirs)
    }
}

pub(super) fn check(
    top: &Path,
    policy: &Policy,
    metadata: &CargoMetadata,
) -> Result<Vec<Violation>, GraphError> {
    let root = &metadata.workspace_root;
    let members = metadata.members(top)?;

    let names: BTreeSet<&str> = members.values().map(|p| p.name.as_str()).collect();
    let mut found = Vec::new();
    let mut used_normal = BTreeSet::new();
    let mut used_build = BTreeSet::new();
    let mut used_dev = BTreeSet::new();
    let mut used_exceptions = BTreeSet::new();
    let mut reported_upward = BTreeSet::new();
    for package in members.values() {
        let from = &package.name;
        let path = Some(relative_manifest(root, &package.manifest_path));
        if !policy.ranks.contains_key(from) {
            found.push(violation(
                path.clone(),
                None,
                format!("{from} has no layer rank"),
            ));
        }

        let mut targets = BTreeSet::new();
        for dep in &package.dependencies {
            let kind = DepKind::parse(dep.kind.as_deref())?;
            if let Some(dir) = dep.path.as_deref() {
                if let Some(target) = members.get(dir) {
                    targets.insert((kind, target.name.as_str()));
                    continue;
                }
                if dir.starts_with(root) {
                    found.push(violation(
                        path.clone(),
                        None,
                        format!(
                            "{from} -> {} names an unlisted package at {}",
                            dep.name,
                            relative_manifest(root, &dir.join("Cargo.toml"))
                        ),
                    ));
                    continue;
                }
            }
            // A registry or Git declaration can also name a workspace crate.
            if names.contains(dep.name.as_str()) {
                targets.insert((kind, dep.name.as_str()));
            }
        }

        for (kind, to) in targets {
            let edge = (from.clone(), to.to_owned());
            if policy.exceptions.contains(&(kind, edge.clone())) {
                used_exceptions.insert((kind, edge));
                continue;
            }
            let entry = Some(format!("{from} -> {to}"));
            let refused = policy.refused(&edge);
            if let Some((from_rank, to_rank)) = policy.ranks.get(from).zip(policy.ranks.get(to))
                && to_rank > from_rank
            {
                reported_upward.insert(edge);
                found.push(violation(
                    path.clone(),
                    entry,
                    format!("{from} -> {to} goes upward (rank {from_rank} -> {to_rank})"),
                ));
            } else if let Some(message) = refused {
                match kind {
                    DepKind::Normal => {
                        used_normal.insert(edge);
                    }
                    DepKind::Build => {
                        used_build.insert(edge);
                    }
                    DepKind::Dev => {
                        used_dev.insert(edge);
                    }
                }
                found.push(violation(path.clone(), entry, message));
            } else {
                match kind {
                    DepKind::Normal => {
                        if policy.allowed.contains(&edge) {
                            used_normal.insert(edge);
                        } else if policy.allowed_dev.contains(&edge) {
                            found.push(violation(
                                path.clone(),
                                entry,
                                format!(
                                    "{from} -> {to} is dev-only in layers.toml and cannot be used \
                                     as a normal dependency"
                                ),
                            ));
                        } else if policy.allowed_build.contains(&edge) {
                            found.push(violation(
                                path.clone(),
                                entry,
                                format!(
                                    "{from} -> {to} is build-only in layers.toml and cannot be \
                                     used as a normal dependency"
                                ),
                            ));
                        } else {
                            found.push(violation(
                                path.clone(),
                                entry,
                                format!("{from} -> {to} is not listed in layers.toml"),
                            ));
                        }
                    }
                    DepKind::Build => {
                        if policy.allowed_build.contains(&edge) {
                            used_build.insert(edge);
                        } else {
                            found.push(violation(
                                path.clone(),
                                entry,
                                format!(
                                    "{from} -> {to} is a build dependency and is not listed in \
                                     build_targets in layers.toml"
                                ),
                            ));
                        }
                    }
                    DepKind::Dev => {
                        if policy.allowed_dev.contains(&edge) {
                            used_dev.insert(edge);
                        } else {
                            found.push(violation(
                                path.clone(),
                                entry,
                                format!(
                                    "{from} -> {to} is a dev dependency and is not listed in \
                                     dev_targets in layers.toml"
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }
    for (allowed, used, label) in [
        (&policy.allowed, &used_normal, "allowed"),
        (&policy.allowed_build, &used_build, "build"),
        (&policy.allowed_dev, &used_dev, "dev"),
    ] {
        for edge in allowed.difference(used) {
            if reported_upward.contains(edge) {
                continue;
            }
            let entry = format!("{} -> {}", edge.0, edge.1);
            let message = match policy.refused(edge) {
                Some(message) => format!("{message}; remove it from [allow]"),
                None => format!("remove the unused {label} edge {entry} from [allow]"),
            };
            found.push(violation(None, Some(entry), message));
        }
    }
    for (_, (from, to)) in policy.exceptions.difference(&used_exceptions) {
        let edge = format!("{from} -> {to}");
        let message = format!("remove the unused exception {edge} from layers.toml");
        found.push(violation(None, Some(edge), message));
    }
    Ok(found)
}

fn relative_manifest(root: &Path, manifest: &Path) -> String {
    manifest
        .strip_prefix(root)
        .unwrap_or(manifest)
        .display()
        .to_string()
}

fn invalid_metadata(message: impl Into<String>) -> GraphError {
    GraphError::usage(Code::UsageInvalidArguments, message)
}

fn table<'a>(table: &'a dyn TableLike, key: &str) -> Option<&'a dyn TableLike> {
    table.get(key).and_then(Item::as_table_like)
}

fn violation(path: Option<String>, entry: Option<String>, message: String) -> Violation {
    Violation {
        rule: Check::Layers.baseline().into(),
        path,
        line: None,
        entry,
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::baseline::{Baseline, Rules};
    use serde_json::json;

    fn metadata(top: &Path, deps: &[(&str, &str, Option<&str>)]) -> CargoMetadata {
        let pkg = |name: &str| {
            let list: Vec<_> = deps
                .iter()
                .filter(|(from, _, _)| *from == name)
                .map(|(_, to, kind)| {
                    json!({
                        "name": to,
                        "path": top.join("crates").join(to),
                        "kind": kind,
                    })
                })
                .collect();
            json!({
                "id": format!("path+file://{name}"),
                "name": name,
                "manifest_path": top.join("crates").join(name).join("Cargo.toml"),
                "dependencies": list,
                "targets": [{"kind": ["lib"], "src_path": top.join("crates").join(name).join("src/lib.rs")}],
            })
        };
        serde_json::from_value(json!({
            "version": 1,
            "workspace_root": top,
            "workspace_members": ["path+file://lower", "path+file://mid", "path+file://top"],
            "packages": [pkg("lower"), pkg("mid"), pkg("top")],
        }))
        .expect("metadata")
    }

    fn policy(text: &str) -> Policy {
        let (baseline, expired) = Baseline::parse(
            Check::Layers,
            "guard/layers.toml",
            text,
            Some("2026-12-02"),
            None,
        )
        .expect("policy");
        assert!(expired.is_empty());
        match baseline.rules {
            Rules::Layers(policy) => policy,
            _ => unreachable!(),
        }
    }

    #[test]
    fn existing_normal_edge_does_not_approve_new_build_or_dev_allowances() {
        let base = "[rank]\nlower = 0\ntop = 1\n[allow.top]\ntargets = [\"lower\"]\npermanent = \"fixture\"\n";
        for kind in ["build", "dev"] {
            let expanded = policy(&format!("{base}{kind}_targets = [\"lower\"]"));
            assert_eq!(
                expanded.growth(&policy(base)),
                [format!("allowed {kind} edge top -> lower")]
            );
            assert!(expanded.growth(&expanded).is_empty());
        }
    }

    #[test]
    fn unused_allow_edge_and_dev_promotion_both_fail() {
        let top = PathBuf::from("/workspace");
        let pol = policy(
            r#"
[rank]
lower = 0
mid = 1
top = 2

[allow.mid]
targets = ["lower"]
permanent = "mid uses lower"

[allow.top]
targets = ["mid"]
build_targets = ["lower"]
dev_targets = ["lower"]
permanent = "top uses mid normally and lower in build/dev"
"#,
        );

        let clean = metadata(
            &top,
            &[
                ("mid", "lower", None),
                ("top", "mid", None),
                ("top", "lower", Some("build")),
                ("top", "lower", Some("dev")),
            ],
        );
        assert!(check(&top, &pol, &clean).unwrap().is_empty());

        // Negative fixture 1: stale unused [allow] edge fails.
        let stale = metadata(
            &top,
            &[
                ("top", "mid", None),
                ("top", "lower", Some("build")),
                ("top", "lower", Some("dev")),
            ],
        );
        let stale_found = check(&top, &pol, &stale).unwrap();
        assert_eq!(stale_found.len(), 1, "{stale_found:?}");
        assert_eq!(stale_found[0].entry.as_deref(), Some("mid -> lower"));
        assert!(stale_found[0].message.contains("unused allowed edge"));

        // Negative fixture 2: dev-only edge promoted to normal fails.
        let promoted = metadata(
            &top,
            &[
                ("mid", "lower", None),
                ("top", "mid", None),
                ("top", "lower", None),
                ("top", "lower", Some("build")),
                ("top", "lower", Some("dev")),
            ],
        );
        let promoted_found = check(&top, &pol, &promoted).unwrap();
        assert_eq!(promoted_found.len(), 1, "{promoted_found:?}");
        assert_eq!(promoted_found[0].entry.as_deref(), Some("top -> lower"));
        assert!(promoted_found[0].message.contains("dev-only"));
    }
}
