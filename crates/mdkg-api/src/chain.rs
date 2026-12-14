//! The coordinator store's record chain as records anyone can check:
//! `export --work` writes it as a bundle, `verify` checks a bundle or the
//! store against an anchor, and `anchor` commits the chain's head hash to
//! `.mdkg/anchors/<store-id>.json`. Message bodies stay in the store;
//! records carry their digests.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{ErrorKind, GraphError};
use mdkg_log::bundle::Anchor;
use mdkg_log::record::Record;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::store::store_error;

/// Where a graph keeps its anchors, relative to the graph root.
pub const ANCHOR_DIR: &str = ".mdkg/anchors";

/// What an operation here gives: its data and the diagnostics beside it.
pub type Done<T> = Result<(T, Vec<Diagnostic>), GraphError>;

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ExportData {
    /// The bundle written.
    pub path: String,
    /// The coordinator store's id.
    pub store: String,
    /// Records in the bundle.
    pub count: u64,
    /// The hash of its last record.
    pub head: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct VerifyData {
    /// What was checked: `bundle` or `store`.
    pub source: String,
    /// The coordinator store the chain belongs to.
    pub store: String,
    /// Records in the chain.
    pub count: u64,
    /// The hash of its last record.
    pub head: String,
    /// The seq of the anchored record the chain was checked against, or
    /// none when there was no anchor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchored: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AnchorData {
    /// The coordinator store's id.
    pub store: String,
    /// The chain's length when anchored.
    pub seq: u64,
    /// The hash of the record at `seq`.
    pub head: String,
    /// The anchor file, relative to the graph root.
    pub path: String,
    /// The anchor this one replaced, when there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<Previous>,
    /// The compaction this anchor wrote first: a `log.checkpoint` record
    /// summarizing the records since the last one. None when nothing came
    /// since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<CheckpointData>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CheckpointData {
    /// The `log.checkpoint` record's seq and hash.
    pub seq: u64,
    pub hash: String,
    /// The records it summarizes, by seq.
    pub from: u64,
    pub to: u64,
    /// At most 150 words, citing the first and last records' hashes.
    pub summary: String,
    /// Every distinct actor in the checkpoint range, sorted by name.
    pub actors: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Previous {
    pub seq: u64,
    pub head: String,
}

/// The anchor file for `store` under the graph `root`.
pub fn anchor_path(root: &Path, store: &str) -> PathBuf {
    root.join(ANCHOR_DIR).join(format!("{store}.json"))
}

/// The anchor file for `store`, relative to the graph root.
pub fn anchor_rel(store: &str) -> String {
    format!("{ANCHOR_DIR}/{store}.json")
}

/// A chain or anchor that doesn't verify (exit 2).
pub fn invalid(code: Code, message: impl Into<String>) -> GraphError {
    GraphError::new(ErrorKind::Validation, Diagnostic::error(code, message))
}

/// A store error about its chain as `log.broken`; the rest as usual.
pub fn chain_error(e: StoreError) -> GraphError {
    match e {
        StoreError::Log(why) => invalid(Code::LogBroken, why).with_hint(format!(
            "the store's record chain was changed outside mdkg; `{BIN} store snapshots` lists \
             copies taken before upgrades"
        )),
        other => store_error(other),
    }
}

/// The store's verified chain, read once: its id, its records with their
/// hashes, and their canonical texts.
pub type Chain = (String, Vec<(Record, String)>, Vec<String>);

pub fn verified_chain(store: &Store) -> Result<Chain, GraphError> {
    let (report, texts) = store.verified_log().map_err(chain_error)?;
    let chain = texts
        .iter()
        .map(|t| Record::parse(t))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| invalid(Code::LogBroken, e.to_string()))?;
    Ok((report.store, chain, texts))
}

/// Reads the anchor at `path`, if there is one.
pub fn read_anchor(path: &Path) -> Result<Option<Anchor>, GraphError> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(GraphError::failure(
                Code::IoReadFailed,
                format!("can't read {}: {e}", path.display()),
            ));
        }
    };
    Anchor::parse(&text)
        .map(Some)
        .map_err(|e| invalid(Code::LogBroken, format!("{}: {e}", path.display())))
}

/// Writes `text` to `path` whole or not at all: a temporary file beside
/// it, synced, then renamed over it.
pub fn write_whole(path: &Path, text: &str) -> Result<(), GraphError> {
    let fail = |e: std::io::Error| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("can't write {}: {e}", path.display()),
        )
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let partial = path.with_extension(format!("partial-{}", std::process::id()));
    let written = (|| {
        let mut file = std::fs::File::create(&partial)?;
        std::io::Write::write_all(&mut file, text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&partial, path)
    })();
    if let Err(e) = written {
        std::fs::remove_file(&partial).ok();
        return Err(fail(e));
    }
    Ok(())
}

/// `export`'s request: the CLI's flags.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExportRequest {
    /// Export the coordinator's record chain (the one thing `export`
    /// writes; without it there's nothing to export).
    #[serde(default)]
    pub work: bool,
    /// Where to write the bundle: a path, relative to the caller's folder
    /// (default: `mdkg-work-<store>-<seq>.jsonl` there).
    #[serde(default)]
    pub out: Option<String>,
    /// Replace the file if it exists.
    #[serde(default)]
    pub force: bool,
}

/// The `work.export` operation: the call's coordinator store's whole
/// record chain as a bundle ([`export`]), written in the caller's folder
/// unless `out` is absolute.
pub(crate) fn export_op(call: &crate::Call, req: &ExportRequest) -> crate::Report<ExportData> {
    let ran = (|| {
        if !req.work {
            return Err(
                GraphError::usage(Code::UsageInvalidArguments, "nothing to export")
                    .with_hint("pass --work to export the coordinator's record chain"),
            );
        }
        let store = call.graph()?.open_store()?.ok_or_else(|| {
            GraphError::not_found(
                Code::CoordStoreFailed,
                "this repository has no coordinator store yet: there's no record chain to \
                 export",
            )
        })?;
        let folder = call
            .caller()
            .and_then(|c| c.cwd.as_deref())
            .ok_or_else(|| {
                GraphError::usage(
                    Code::UsageInvalidArguments,
                    "the caller's folder isn't known, so the bundle has nowhere to go",
                )
                .with_hint("call from a process whose working folder can be read")
            })?;
        export(&store, folder, req.out.as_deref().map(Path::new), req.force)
    })();
    ran.map_or_else(crate::op::failed, crate::Report::ok)
}

/// `export --work`: `store`'s whole record chain as a bundle at `out`
/// (by default `mdkg-work-<store>-<seq>.jsonl`), in `folder` unless `out`
/// is absolute, refusing a file already there unless `force`.
pub fn export(
    store: &Store,
    folder: &Path,
    out: Option<&Path>,
    force: bool,
) -> Result<ExportData, GraphError> {
    // The bundle and its receipt come from the one read verified.
    let (id, chain, texts) = verified_chain(store)?;
    let bundle = mdkg_log::bundle::write_bundle(&id, &texts)
        .map_err(|e| invalid(Code::LogBroken, e.to_string()))?;
    let (count, head) = chain
        .last()
        .map(|(r, h)| (r.seq, h.clone()))
        .unwrap_or_default();
    // Reported as given (or by its bare default name), written in `folder`.
    let named = out.map_or_else(
        || PathBuf::from(format!("mdkg-work-{id}-{count}.jsonl")),
        Path::to_path_buf,
    );
    let path = folder.join(&named);
    if !force && std::fs::symlink_metadata(&path).is_ok() {
        return Err(GraphError::failure(
            Code::IoWriteFailed,
            format!("{} already exists", named.display()),
        )
        .with_hint("pass --force to replace it, or --out to name another file"));
    }
    write_whole(&path, &bundle)?;
    Ok(ExportData {
        path: named.display().to_string(),
        store: id,
        count,
        head,
    })
}

fn anchor_from(path: &Path) -> Result<Anchor, GraphError> {
    read_anchor(path)?.ok_or_else(|| {
        GraphError::not_found(
            Code::IoReadFailed,
            format!("no anchor at {}", path.display()),
        )
        .with_hint("check the --anchor path; `anchor` writes them in .mdkg/anchors")
    })
}

fn missing() -> Diagnostic {
    Diagnostic::warning(
        Code::LogAnchorMissing,
        "no anchor to check against: the chain itself verifies",
    )
    .with_hint(format!("`{BIN} anchor` writes one; commit it"))
}

/// `verify`'s request: the CLI's arguments.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerifyRequest {
    /// The bundle, a path relative to the caller's folder; without one,
    /// the store of the repository that holds the call's folder.
    #[serde(default)]
    pub bundle: Option<String>,
    /// The anchor to check against, a path relative to the caller's
    /// folder (default for the store: the graph's own).
    #[serde(default)]
    pub anchor: Option<String>,
}

/// The `work.verify` operation, in its folder ([`crate::Call::folder`]):
/// a bundle ([`verify_bundle`]), which needs no repository, or else the
/// store of the repository holding the folder ([`verify_store`]), against
/// the anchor the graph there keeps. Paths are the caller's
/// ([`crate::Call::caller_path`]).
pub(crate) fn verify_op(call: &crate::Call, req: &VerifyRequest) -> crate::Report<VerifyData> {
    let ran = (|| {
        let anchor = req
            .anchor
            .as_deref()
            .map(|a| call.caller_path(a))
            .transpose()?;
        if let Some(bundle) = &req.bundle {
            return verify_bundle(&call.caller_path(bundle)?, anchor.as_deref());
        }
        let path = call.folder_store_path()?;
        crate::store::unreachable_store(&path)?;
        let Some(chain) = Store::with_read_only_snapshot(&path, |store| Ok(verified_chain(store)))
            .map_err(|e| crate::kernel::store_error(e, call.folder()))?
            .transpose()?
        else {
            if path
                .try_exists()
                .map_err(|e| crate::store::store_error(e.into()))?
            {
                return Err(crate::store::uninitialized_error(&path));
            }
            return Err(GraphError::not_found(
                Code::CoordStoreFailed,
                "this repository has no coordinator store yet: there's no record chain to verify",
            ));
        };
        // Only the graph's own anchors need the committed graph files.
        match anchor {
            Some(anchor) => verify_store(chain, Anchors::File(&anchor)),
            None => {
                let (root, _lock) = anchors_root(call.folder())?;
                verify_store(chain, Anchors::Graph(&root))
            }
        }
    })();
    crate::op::done(ran)
}

/// The CLI holds the cache lock or a private copy of the committed tip
/// for the whole report. An unbound caller needs its own read lock.
fn anchors_root(
    folder: &Path,
) -> Result<(PathBuf, Option<mdkg_graph::refwrite::GraphLock>), GraphError> {
    let Some(top) = crate::config::ref_mode_root(folder)? else {
        return Ok((folder.to_path_buf(), None));
    };
    if let Some(mode) = crate::leases::graph::bound()
        && mode.checkout == top
    {
        return Ok((mode.root().to_path_buf(), None));
    }
    let common = mdkg_format::settings::git::discover(&top)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e))?
        .map(|repo| repo.common);
    match common.and_then(|c| mdkg_graph::cache::Cache::current_read_only(&c)) {
        Some(current) => Ok((current.cache.root().to_path_buf(), Some(current.lock))),
        None => Err(GraphError::usage(
            Code::ConfigMissing,
            format!(
                "{}'s graph cache isn't at the graph ref's tip, so its anchors can't be read",
                top.display()
            ),
        )
        .with_hint(format!(
            "`{BIN} status` brings the cache to the tip; then verify again"
        ))),
    }
}

/// `verify <bundle>`: a bundle file, against `anchor` if given. Needs no
/// repository.
fn verify_bundle(bundle: &Path, anchor: Option<&Path>) -> Done<VerifyData> {
    let text = std::fs::read_to_string(bundle).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            GraphError::not_found(
                Code::IoReadFailed,
                format!("no bundle at {}", bundle.display()),
            )
            .with_hint(format!("check the path; `{BIN} export --work` writes one"))
        } else {
            GraphError::failure(
                Code::IoReadFailed,
                format!("can't read {}: {e}", bundle.display()),
            )
        }
    })?;
    let anchor = anchor.map(anchor_from).transpose()?;
    let v = mdkg_log::bundle::verify_bundle(&text, anchor.as_ref()).map_err(|e| {
        let code = match e {
            mdkg_log::bundle::BundleError::Mismatch(ref m)
                if anchor.is_some() && m.contains("anchor") =>
            {
                Code::LogAnchorMismatch
            }
            _ => Code::LogBroken,
        };
        invalid(code, format!("{}: {e}", bundle.display()))
    })?;
    Ok((
        VerifyData {
            source: "bundle".into(),
            store: v.store,
            count: v.count,
            head: v.head,
            anchored: v.anchored,
        },
        anchor.is_none().then(missing).into_iter().collect(),
    ))
}

/// Where `verify` finds the anchor for a store's chain.
enum Anchors<'a> {
    /// The anchor file the caller named.
    File(&'a Path),
    /// The graph rooted here: the anchor it keeps for the store, if any.
    Graph(&'a Path),
}

/// Check the verified chain against the requested anchor or the one
/// the graph keeps for the store, if any.
fn verify_store((id, chain, _): Chain, anchors: Anchors<'_>) -> Done<VerifyData> {
    let anchor = match anchors {
        Anchors::File(p) => Some(anchor_from(p)?),
        Anchors::Graph(root) => read_anchor(&anchor_path(root, &id))?,
    };
    if let Some(a) = &anchor {
        a.check_chain(&id, &chain)
            .map_err(|e| invalid(Code::LogAnchorMismatch, e.to_string()))?;
    }
    let (count, head) = chain
        .last()
        .map(|(r, h)| (r.seq, h.clone()))
        .unwrap_or_default();
    Ok((
        VerifyData {
            source: "store".into(),
            store: id,
            count,
            head,
            anchored: anchor.as_ref().map(|a| a.seq),
        },
        anchor.is_none().then(missing).into_iter().collect(),
    ))
}

/// An anchor made and its checkpoint written, ready to be written to the
/// graph: `text` goes to `rel`, under the graph root.
#[derive(Debug)]
pub struct Prepared {
    /// The anchor file's text.
    pub text: String,
    /// The anchor file, relative to the graph root.
    pub rel: String,
    /// The chain's length when anchored: the request id a publish uses.
    pub seq: u64,
    /// The store's id.
    pub store: String,
    data: AnchorData,
    diagnostics: Vec<Diagnostic>,
}

impl Prepared {
    /// What `anchor` reports once the text is written.
    pub fn done(self) -> (AnchorData, Vec<Diagnostic>) {
        (self.data, self.diagnostics)
    }
}

/// Compacts `store`'s chain, read as `chain`, and makes its anchor for
/// the graph at `root`, dated `at_ms`. An anchor already there must name
/// a record the chain still holds, unless `force`: the chain was then
/// rewritten or restored, and the new anchor says so. Nothing is written
/// when that check fails.
pub fn prepare_anchor(
    root: &Path,
    store: &mut Store,
    chain: Chain,
    force: bool,
    at_ms: u64,
) -> Result<Prepared, GraphError> {
    let (id, chain, _) = chain;
    let previous = read_anchor(&anchor_path(root, &id))?;
    let mut diagnostics = Vec::new();
    if let Some(p) = &previous
        && let Err(e) = p.check_chain(&id, &chain)
    {
        if !force {
            return Err(invalid(Code::LogAnchorMismatch, e.to_string()).with_hint(format!(
                "if the store was restored on purpose, `{BIN} anchor --force` anchors the chain \
                 as it is now"
            )));
        }
        diagnostics.push(Diagnostic::warning(Code::LogAnchorMismatch, e.to_string()));
    }
    let checkpoint = store.checkpoint().map_err(chain_error)?;
    // Read after checkpointing: another writer may have appended records
    // between the initial verification and the checkpoint transaction.
    let actors = if let Some(c) = &checkpoint {
        let (_, records, _) = verified_chain(store)?;
        records
            .into_iter()
            .filter(|(r, _)| (c.from..=c.to).contains(&r.seq))
            .map(|(r, _)| r.actor)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };
    let (last, head) = store.log_head().map_err(chain_error)?;
    let anchor = Anchor::new(&id, last, &head, at_ms);
    let text = anchor
        .to_text()
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, e.to_string()))?;
    let rel = anchor_rel(&id);
    Ok(Prepared {
        text,
        rel: rel.clone(),
        seq: last,
        store: id.clone(),
        data: AnchorData {
            store: id,
            seq: last,
            head,
            path: rel,
            previous: previous.map(|p| Previous {
                seq: p.seq,
                head: p.head,
            }),
            checkpoint: checkpoint.map(|c| CheckpointData {
                seq: c.seq,
                hash: c.hash,
                from: c.from,
                to: c.to,
                summary: c.summary,
                actors,
            }),
        },
        diagnostics,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In graph-ref mode, `verify` reads the graph's own anchor from the
    /// graph cache, so it needs that cache at the graph ref's tip; an
    /// anchor the caller names is checked as it is, with no cache at all.
    #[test]
    fn a_named_anchor_needs_no_graph_cache_in_ref_mode() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-verify-anchor-{}", uuid::Uuid::now_v7()));
        // A checkout in graph-ref mode, written by hand: no git runs here.
        let git = dir.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::fs::create_dir_all(git.join("mdkg")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            git.join("config"),
            "[mdkg \"graph\"]\n\tref = refs/heads/mdkg-graph\n",
        )
        .unwrap();
        let mut store = Store::open(&git.join("mdkg/coord.sqlite"), 1000).unwrap();
        let chain = verified_chain(&store).unwrap();
        let prepared = prepare_anchor(&dir.join("elsewhere"), &mut store, chain, false, 0).unwrap();
        drop(store);
        let given = dir.join("given-anchor.json");
        std::fs::write(&given, &prepared.text).unwrap();

        let kernel = crate::Kernel::new(crate::Options::default());
        let folder = kernel.at(&dir, crate::OpenOptions::default()).unwrap();
        let call = folder
            .call(crate::Caller {
                actor: None,
                ..crate::Caller::this_process()
            })
            .unwrap();
        let op = crate::registry::find("work.verify").unwrap();
        let run = |body| call.run(op.name, &crate::Request { op: op.name, body });

        let own = run(serde_json::json!({}));
        assert!(own.data.is_none(), "{:?}", own.diagnostics);
        assert_eq!(own.diagnostics[0].code, Code::ConfigMissing);

        let named = run(serde_json::json!({ "anchor": given }));
        assert_eq!(named.failure, None, "{:?}", named.diagnostics);
        let data = named.data.unwrap();
        assert_eq!(data["source"], "store");
        assert_eq!(data["anchored"], prepared.seq);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
