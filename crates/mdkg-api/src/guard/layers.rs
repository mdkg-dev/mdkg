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
}

#[derive(Default)]
pub(super) struct Policy {
    ranks: BTreeMap<String, i64>,
    allowed: BTreeSet<Edge>,
    exceptions: BTreeSet<Edge>,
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
        if let Some(value) = doc.get("allow") {
            for (from, row) in value.as_table_like().ok_or("expected [allow]")?.iter() {
                let source = Entry::Row(format!("allow.{from}"));
                let targets = if ownership.historical() && row.is_array() {
                    Some(row)
                } else {
                    let row = row.as_table_like().ok_or_else(|| {
                        format!("{source} needs a table of targets and ownership")
                    })?;
                    ownership.check(source.clone(), row)?;
                    row.get("targets")
                };
                let Some(targets) = targets else { continue };
                let targets = targets
                    .as_array()
                    .ok_or_else(|| format!("{from} needs an array of targets"))?;
                for target in targets {
                    // A string inherits the source row's lifecycle. An owned
                    // target can expire independently without changing its edge.
                    let to = if let Some(row) = target.as_inline_table() {
                        let to = row
                            .get("to")
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| format!("allow.{from}: owned target needs to"))?;
                        ownership.check(Entry::Edge(from.to_owned(), to.to_owned()), row)?;
                        to
                    } else {
                        let to = target.as_str().ok_or_else(|| {
                            format!("allow.{from} needs a target name or an owned target")
                        })?;
                        ownership.inherit(Entry::Edge(from.to_owned(), to.to_owned()), &source);
                        to
                    };
                    if !allowed.insert(edge(from, to)?) {
                        return Err(format!("duplicate allowed edge {from} -> {to}"));
                    }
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
                ownership.check(Entry::Edge(from.to_owned(), to.to_owned()), row)?;
                let edge = edge(from, to)?;
                if allowed.contains(&edge) || !exceptions.insert(edge) {
                    return Err(format!("duplicate edge {from} -> {to}"));
                }
            }
        }
        let rules = Rules::parse(doc, &ranks)?;
        Ok(Self {
            ranks,
            allowed,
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
            self.exceptions
                .difference(&base.exceptions)
                .map(|(from, to)| format!("exception {from} -> {to}")),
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
}

pub(super) fn check(
    top: &Path,
    policy: &Policy,
    metadata: &CargoMetadata,
) -> Result<Vec<Violation>, GraphError> {
    let mut exceptions = policy.exceptions.clone();
    let root = &metadata.workspace_root;
    let members = metadata.members(top)?;

    let names: BTreeSet<&str> = members.values().map(|p| p.name.as_str()).collect();
    let mut found = Vec::new();
    let mut used = BTreeSet::new();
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
            if let Some(dir) = dep.path.as_deref() {
                if let Some(target) = members.get(dir) {
                    targets.insert(target.name.as_str());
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
                targets.insert(dep.name.as_str());
            }
        }

        for to in targets {
            let edge = (from.clone(), to.to_owned());
            if exceptions.remove(&edge) {
                continue;
            }
            let entry = Some(format!("{from} -> {to}"));
            let refused = policy.refused(&edge);
            used.insert(edge.clone());
            if let Some((from_rank, to_rank)) = policy.ranks.get(from).zip(policy.ranks.get(to))
                && to_rank > from_rank
            {
                found.push(violation(
                    path.clone(),
                    entry,
                    format!("{from} -> {to} goes upward (rank {from_rank} -> {to_rank})"),
                ));
            } else if let Some(message) = refused {
                found.push(violation(path.clone(), entry, message));
            } else if !policy.allowed.contains(&edge) {
                found.push(violation(
                    path.clone(),
                    entry,
                    format!("{from} -> {to} is not listed in layers.toml"),
                ));
            }
        }
    }
    // A listed edge the rules refuse fails even while nothing uses it.
    for edge in policy.allowed.difference(&used) {
        if let Some(message) = policy.refused(edge) {
            let entry = format!("{} -> {}", edge.0, edge.1);
            let message = format!("{message}; remove it from [allow]");
            found.push(violation(None, Some(entry), message));
        }
    }
    for (from, to) in exceptions {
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
