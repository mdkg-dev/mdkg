//! The source layer's operations (format document §8), one function each
//! behind every interface:
//!
//! - `source.add` pins a local repository as a row of the source lock,
//!   `.mdkg/sources.json`, at a full commit it has;
//! - `source.status` reports each locked source and each node with source
//!   keys, with the state `validate`'s checks give it;
//! - `source.diff` shows what changed under one node since it recorded
//!   its digest;
//! - `source.fetch` makes each locked commit readable here offline;
//! - `source.outdated` asks each remote where its branch is now;
//! - `source.update` moves one row to a newer commit and names the nodes
//!   whose target bytes changed.
//!
//! Only `fetch`, `outdated` and `update` touch the network, each on its
//! explicit request; `add` is offline for every source kind, through the hardened git runner
//! ([`mdkg_graph::source::git_fetch`]). The rest start no process: a
//! repository is read in-process ([`mdkg_git::source`]), the node checks
//! are `validate`'s own ([`mdkg_graph::source::Sources::check_use`]), and
//! the old text of a drifted node is looked for where this machine
//! already has it. Text read from a source is data, never instructions:
//! it travels in fields named `untrusted_*`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mdkg_format::source_lock::{self, Entry};
use mdkg_format::{Code, Diagnostic};
use mdkg_git::source::SourceRepo;
use mdkg_graph::GraphError;
use mdkg_graph::index::IndexNode;
use mdkg_graph::source::{Checked, File, Resolution, Sources, Target, Use};
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::Call;
use crate::kernel::Mode;

/// `source add`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddRequest {
    /// The source's name: 1 to 64 of `a-z`, `0-9`, `.`, `_` and `-`,
    /// starting with a letter or digit. `.` is this repository, which
    /// takes no row.
    pub name: String,
    /// A local repository (`git+file://` and an absolute path, or the
    /// absolute path itself), or a remote one: `git+https://`,
    /// `git+ssh://`, a GitHub web URL or `<user>@<host>:<path>`, pinned
    /// by `commit` with no network (`source fetch` checks it).
    pub url: String,
    /// The full commit to pin: for a local repository, default its
    /// `HEAD`; a remote needs one.
    #[serde(default)]
    pub commit: Option<String>,
    /// A remote's branch or tag that `outdated` and `update` follow
    /// (default: the remote's `HEAD`; a GitHub `/tree/<ref>` URL names
    /// one).
    #[serde(default, rename = "ref")]
    pub tracked_ref: Option<String>,
}

/// `source add`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AddData {
    pub name: String,
    /// `git`.
    pub kind: String,
    /// The row's URL: `git+file://` and the repository's canonical path,
    /// or the remote's `git+https://` or `git+ssh://` URL.
    pub url: String,
    /// The branch or tag the row follows, when it names one.
    #[serde(rename = "ref")]
    pub tracked_ref: Option<String>,
    /// The full commit pinned.
    pub commit: String,
    /// `sha1` or `sha256`.
    pub object_format: String,
    /// `false` when the lock already had this row as it is.
    pub changed: bool,
    /// The lock written, relative to the graph root.
    pub lock: String,
    /// The repository is outside this one, so its path holds only on this
    /// machine.
    pub machine_local: bool,
}

/// `source status`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusRequest {
    /// Only this source (`.` for this repository) and the nodes naming it.
    #[serde(default)]
    pub name: Option<String>,
}

/// `source status`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct StatusData {
    /// The lock's rows, by name.
    pub sources: Vec<SourceRow>,
    /// Each node with source keys, by qid.
    pub nodes: Vec<NodeSource>,
    /// How many nodes are in each state.
    pub states: BTreeMap<String, usize>,
}

/// One row of the source lock.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SourceRow {
    pub name: String,
    pub kind: String,
    pub url: String,
    pub commit: String,
    /// The branch or tag the row follows, when it names one.
    #[serde(rename = "ref")]
    pub tracked_ref: Option<String>,
    /// The repository is on this machine, where the URL says.
    pub present: bool,
    /// The locked commit is in this machine's source cache, so it reads
    /// with no network (after `source fetch`).
    pub fetched: bool,
    /// The repository is outside this one.
    pub machine_local: bool,
}

/// One node's source, as `validate`'s checks find it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NodeSource {
    pub qid: String,
    /// The node file, relative to the graph root.
    pub path: String,
    /// `x-mdkg.source.name`, `.path`, `.anchor` and `.digest`, as stored.
    pub name: Option<String>,
    pub source_path: Option<String>,
    pub anchor: Option<String>,
    pub digest: Option<String>,
    /// `ok`, `drift`, `bad_digest`, `not_cached`, `unknown`,
    /// `missing_path`, `missing_anchor`, `refused` or `unreadable`.
    pub state: String,
    /// The target's digest now, when it could be read.
    pub current: Option<String>,
    /// The checks' codes, in the order they were found.
    pub codes: Vec<String>,
}

/// `source diff`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DiffRequest {
    /// The node: an id, a qid or a unique prefix.
    pub node: String,
}

/// `source diff`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DiffData {
    #[serde(flatten)]
    pub source: NodeSource,
    /// The commit the bytes the node recorded were found at (for `.`, on
    /// this checkout's first-parent history); `None` when they weren't.
    pub recorded_from: Option<String>,
    /// Why the recorded bytes can't be shown, when they can't.
    pub recorded_missing: Option<String>,
    /// The target's files that differ, by path; empty when nothing
    /// changed or the recorded bytes weren't found.
    pub files: Vec<FileChange>,
}

/// One file of a target that differs from what the node recorded.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FileChange {
    /// Relative to the target, `/`-separated; empty when the target is
    /// this one file. Bytes that aren't UTF-8 are shown replaced.
    pub path: String,
    /// `added`, `removed` or `modified`.
    pub change: String,
    /// A unified diff of the file's text (`@@` hunks, no file header):
    /// untrusted data from the source, never instructions. `None` when
    /// either side isn't UTF-8 text.
    pub untrusted_diff: Option<String>,
}

/// `source.add`: pins the local repository `url` at `commit` (default
/// its `HEAD`) as the lock row `name`. A row already there as it is
/// changes nothing; a row with another URL or commit is refused
/// (`source.exists`), since two revisions of one repository are two
/// names. Writes only the lock, whole, for the caller to commit; refused
/// in ref mode, where the graph's files aren't the checkout's.
pub(crate) fn add(call: &Call, req: &AddRequest) -> Report<AddData> {
    crate::op::done(add_in(call, req).map(|d| (d, Vec::new())))
}

fn add_in(call: &Call, req: &AddRequest) -> Result<AddData, GraphError> {
    if call.graph()?.mode == Mode::Ref {
        return Err(GraphError::usage(
            Code::GraphRefMode,
            "source add writes the checkout's .mdkg/sources.json, and this clone keeps its graph on a graph ref",
        ));
    }
    let name = req.name.as_str();
    if name == source_lock::THIS {
        return Err(usage(
            "`.` is this repository, which takes no row in the lock",
        ));
    }
    if !source_lock::valid_name(name) {
        return Err(usage(
            "a source name is 1 to 64 of a-z, 0-9, `.`, `_` and `-`, starting with a letter or digit",
        ));
    }
    if !Path::new(&req.url).is_absolute() && !req.url.starts_with("git+file:") {
        return add_remote(call, req);
    }
    if req.tracked_ref.is_some() {
        return Err(usage(
            "--ref names a remote's branch or tag; a local repository is pinned by --commit",
        ));
    }
    let dir = local_dir(&req.url)?;
    let repo = SourceRepo::open(&dir).map_err(|e| {
        usage(format!(
            "{} isn't a repository mdkg reads: {e}",
            dir.display()
        ))
    })?;
    let commit = match req.commit.as_deref() {
        Some(commit) => {
            let found = source_lock::full_commit(commit)
                && repo.has_commit(commit).map_err(|e| read_failed(&dir, e))?;
            if !found {
                return Err(usage(format!(
                    "{} has no commit {commit:?}: name a full {} commit id",
                    dir.display(),
                    repo.object_format()
                )));
            }
            commit.to_string()
        }
        None => repo
            .head_commit()
            .map_err(|e| read_failed(&dir, e))?
            .ok_or_else(|| usage(format!("{} has no commit at HEAD yet", dir.display())))?,
    };
    let url = format!("git+file://{}", dir.display());
    let root = call.files()?;
    let mut lock = mdkg_graph::source::read_lock(root)?;
    let changed = match lock.get(name) {
        Some(row) if row.url == url && row.commit == commit => false,
        Some(row) => {
            return Err(GraphError::usage(
                Code::SourceExists,
                format!(
                    "the lock already pins {name} to {} at {}",
                    row.url, row.commit
                ),
            )
            .at(source_lock::PATH, None)
            .with_hint("name the new revision as a new source"));
        }
        None => {
            lock.set(name, Entry::git(url.clone(), commit.clone()))
                .map_err(|e| usage(e.to_string()))?;
            write_lock(root, &lock.to_bytes())?;
            true
        }
    };
    let top = canonical(call.top());
    Ok(AddData {
        name: name.to_string(),
        kind: "git".into(),
        url,
        tracked_ref: None,
        commit,
        object_format: repo.object_format().into(),
        changed,
        lock: source_lock::PATH.into(),
        machine_local: !dir.starts_with(&top),
    })
}

/// `source add` of a remote: the URL normalised and the row pinned to
/// the full commit `--commit` names, with no network. `add` is offline
/// for every source kind (DECISION of 2026-11-16): `source fetch` checks
/// the commit when it runs, and fails when the remote lacks it.
fn add_remote(call: &Call, req: &AddRequest) -> Result<AddData, GraphError> {
    let name = req.name.as_str();
    let (url, from_url) = source_lock::normalise_url(&req.url).map_err(|e| usage(e.to_string()))?;
    let tracked = req.tracked_ref.clone().or(from_url);
    if let Some(r) = tracked.as_deref()
        && !source_lock::valid_ref(r)
    {
        return Err(usage(format!(
            "{r:?} isn't a branch or tag name, such as main or refs/tags/v1"
        )));
    }
    let Some(commit) = req.commit.clone() else {
        return Err(usage(
            "a remote source is pinned by --commit <full commit>, with no network; then `source fetch` checks it",
        ));
    };
    if !source_lock::full_commit(&commit) {
        return Err(usage(format!(
            "{commit:?} isn't a full commit: 40 or 64 lowercase hex"
        )));
    }
    let root = call.files()?;
    let mut lock = mdkg_graph::source::read_lock(root)?;
    let existing = lock.get(name).cloned();
    let mut entry = Entry::git(url.clone(), commit.clone());
    entry.set_ref(tracked.as_deref());
    let changed = match existing {
        Some(row) if row == entry => false,
        Some(row) => return Err(exists(name, &row)),
        None => {
            lock.set(name, entry).map_err(|e| usage(e.to_string()))?;
            write_lock(root, &lock.to_bytes())?;
            true
        }
    };
    Ok(AddData {
        name: name.to_string(),
        kind: "git".into(),
        url,
        tracked_ref: tracked,
        object_format: if commit.len() == 64 { "sha256" } else { "sha1" }.into(),
        commit,
        changed,
        lock: source_lock::PATH.into(),
        machine_local: false,
    })
}

fn exists(name: &str, row: &Entry) -> GraphError {
    GraphError::usage(
        Code::SourceExists,
        format!(
            "the lock already pins {name} to {} at {}",
            row.url, row.commit
        ),
    )
    .at(source_lock::PATH, None)
    .with_hint("name the new revision as a new source, or move this one with `source update`")
}

/// Replaces the lock at the graph root `root` with `bytes`, whole or not
/// at all. A lock over [`source_lock::MAX_BYTES`] is refused before
/// anything is written, since no reader would take it. The bytes go to a
/// temporary file this call creates (a new name, created exclusively and
/// never through a link, so nothing planted there is written through),
/// synced, then renamed over the lock; a failure removes only that file.
fn write_lock(root: &Path, bytes: &[u8]) -> Result<(), GraphError> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    if bytes.len() as u64 > source_lock::MAX_BYTES {
        return Err(GraphError::usage(
            Code::ConfigInvalid,
            format!(
                "the lock would be {} bytes, over the {} a reader takes; nothing was written",
                bytes.len(),
                source_lock::MAX_BYTES
            ),
        )
        .at(source_lock::PATH, None));
    }
    let lock = root.join(source_lock::PATH);
    let dir = lock.parent().unwrap_or(root);
    let tmp = dir.join(format!(
        ".sources.json.{}-{}.partial",
        std::process::id(),
        mdkg_format::Uuid7::now()
    ));
    let mut created = false;
    let written = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .mode(0o644)
            .open(&tmp)?;
        created = true;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &lock)?;
        mdkg_format::fs::sync_dir(dir)
    })();
    if written.is_err() && created {
        std::fs::remove_file(&tmp).ok();
    }
    written.map_err(|e| {
        GraphError::failure(
            Code::IoWriteFailed,
            format!("can't write {}: {e}", source_lock::PATH),
        )
    })
}

/// The canonical folder a local source names: `git+file://` and an
/// absolute path, or the absolute path.
fn local_dir(url: &str) -> Result<PathBuf, GraphError> {
    let path = if url.starts_with("git+file:") {
        source_lock::file_url_path(url).ok_or_else(|| {
            usage("a git+file:// URL names an absolute path with plain parts, and no host")
        })?
    } else if Path::new(url).is_absolute() {
        url
    } else {
        return Err(usage(
            "a local source is a git+file:// URL or an absolute path",
        ));
    };
    std::fs::canonicalize(path).map_err(|e| usage(format!("{path}: {e}")))
}

/// `source.status`: each locked source (whether its repository is here)
/// and each node with source keys, in the state `validate`'s checks give
/// it, read from this repository's files and the source cache only.
pub(crate) fn status(call: &Call, req: &StatusRequest) -> Report<StatusData> {
    crate::op::done(status_in(call, req).map(|d| (d, Vec::new())))
}

fn status_in(call: &Call, req: &StatusRequest) -> Result<StatusData, GraphError> {
    let root = call.files()?;
    let config = mdkg_graph::config::load(root)?;
    let lock = mdkg_graph::source::read_lock(root)?;
    let only = req.name.as_deref();
    if let Some(name) = only
        && name != source_lock::THIS
        && lock.get(name).is_none()
    {
        return Err(GraphError::usage(
            Code::SourceUnknown,
            format!("source {name:?} isn't in {}", source_lock::PATH),
        ));
    }
    let top = canonical(call.top());
    let rows: Vec<(String, Entry)> = lock
        .sources
        .iter()
        .filter(|(name, _)| only.is_none_or(|o| o == name.as_str()))
        .map(|(name, row)| (name.clone(), row.clone()))
        .collect();
    let index = mdkg_graph::index::build(root, &config)?;
    let opened = Sources::with_lock(lock, call.top(), config.source_limits)
        .map_err(|e| e.diagnostic.message.clone());
    let sources = rows
        .into_iter()
        .map(|(name, row)| source_row(name, &row, opened.as_ref().ok(), &top))
        .collect();
    let mut nodes: Vec<NodeSource> = Vec::new();
    for node in &index.nodes {
        let Some(keys) = mdkg_format::source::read(&node.extensions) else {
            continue;
        };
        if only.is_some_and(|o| keys.name.as_deref() != Some(o)) {
            continue;
        }
        nodes.push(inspect(opened.as_ref(), node, keys).0);
    }
    nodes.sort_by(|a, b| a.qid.cmp(&b.qid));
    let mut states = BTreeMap::new();
    for n in &nodes {
        *states.entry(n.state.clone()).or_insert(0) += 1;
    }
    Ok(StatusData {
        sources,
        nodes,
        states,
    })
}

/// A lock row as `status` reports it.
fn source_row(name: String, row: &Entry, sources: Option<&Sources>, top: &Path) -> SourceRow {
    SourceRow {
        name,
        kind: row.kind.as_str().into(),
        url: row.url.clone(),
        commit: row.commit.clone(),
        tracked_ref: row.tracked_ref().map(String::from),
        present: row
            .file_path()
            .is_some_and(|dir| std::fs::symlink_metadata(dir).is_ok()),
        fetched: sources.is_some_and(|s| s.fetched(row)),
        machine_local: row
            .file_path()
            .is_some_and(|dir| !Path::new(dir).starts_with(top)),
    }
}

/// `source fetch`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FetchRequest {
    /// Only this source (default: every row of the lock).
    #[serde(default)]
    pub name: Option<String>,
}

/// `source fetch`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FetchData {
    /// The rows fetched, by name.
    pub sources: Vec<FetchedRow>,
}

/// One row `source fetch` made readable here.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FetchedRow {
    pub name: String,
    pub url: String,
    /// The locked commit, now in this machine's source cache.
    pub commit: String,
    /// `false` when the cache already had it, so nothing was fetched.
    pub fetched: bool,
}

/// `source outdated`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutdatedRequest {
    /// Only this source (default: every row of the lock).
    #[serde(default)]
    pub name: Option<String>,
}

/// `source outdated`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OutdatedData {
    /// Each row, by name.
    pub sources: Vec<OutdatedRow>,
    /// How many rows the remote has moved on from.
    pub outdated: usize,
}

/// Where one row's remote is now.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct OutdatedRow {
    pub name: String,
    pub url: String,
    /// The branch or tag followed: the row's `ref`, else `HEAD`.
    #[serde(rename = "ref")]
    pub tracked_ref: String,
    /// The locked commit.
    pub commit: String,
    /// The commit the remote's ref is at now; `None` when it has no such
    /// ref.
    pub remote: Option<String>,
    /// The remote's ref is at another commit than the lock's.
    pub outdated: bool,
}

/// `source update`'s request.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequest {
    /// The source to move.
    pub name: String,
    /// A full commit, or a branch or tag (default: the row's `ref`, else
    /// the remote's `HEAD`).
    #[serde(default)]
    pub to: Option<String>,
}

/// `source update`'s result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UpdateData {
    pub name: String,
    pub url: String,
    /// The commit the row was pinned to.
    pub from: String,
    /// The commit it's pinned to now.
    pub commit: String,
    /// `false` when the row was already there, and nothing was written.
    pub changed: bool,
    /// The lock written, relative to the graph root.
    pub lock: String,
    /// Each node naming this source, with its target's digest at either
    /// commit, by qid.
    pub nodes: Vec<UpdatedNode>,
    /// How many of them now drift: their target's bytes changed.
    pub drifted: usize,
}

/// One node naming an updated source.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct UpdatedNode {
    pub qid: String,
    /// The node file, relative to the graph root.
    pub path: String,
    /// `x-mdkg.source.path`.
    pub source_path: Option<String>,
    /// The target's digest at the old commit, and at the new one, when
    /// each could be read.
    pub before: Option<String>,
    pub after: Option<String>,
    /// The target's bytes differ between the two commits; `false` when
    /// `before` couldn't be read (the old commit isn't here), so unknown.
    pub changed: bool,
}

/// The rows a fetch or outdated request names: every one, or one.
fn rows_named(
    lock: &source_lock::Lock,
    name: Option<&str>,
) -> Result<Vec<(String, Entry)>, GraphError> {
    if let Some(name) = name
        && lock.get(name).is_none()
    {
        return Err(GraphError::usage(
            Code::SourceUnknown,
            format!("source {name:?} isn't in {}", source_lock::PATH),
        ));
    }
    Ok(lock
        .sources
        .iter()
        .filter(|(n, _)| name.is_none_or(|o| o == n.as_str()))
        .map(|(n, row)| (n.clone(), row.clone()))
        .collect())
}

/// `source.fetch`: makes each locked commit (or one source's) readable
/// on this machine with no network, by fetching it into the source cache
/// shared by every worktree. A commit the cache has already isn't fetched
/// again. Network only here, on this explicit request, through the
/// hardened runner. Writes no graph file.
pub(crate) fn fetch(call: &Call, req: &FetchRequest) -> Report<FetchData> {
    crate::op::done(fetch_in(call, req).map(|d| (d, Vec::new())))
}

fn fetch_in(call: &Call, req: &FetchRequest) -> Result<FetchData, GraphError> {
    let root = call.files()?;
    let config = mdkg_graph::config::load(root)?;
    let lock = mdkg_graph::source::read_lock(root)?;
    let rows = rows_named(&lock, req.name.as_deref())?;
    let sources = Sources::with_lock(lock, call.top(), config.source_limits)?;
    let mut out = Vec::with_capacity(rows.len());
    for (name, row) in rows {
        let fetched = sources
            .fetch_locked(&row)
            .map_err(|e| e.with_hint(format!("source {name}")))?;
        out.push(FetchedRow {
            name,
            url: row.url.clone(),
            commit: row.commit.clone(),
            fetched,
        });
    }
    Ok(FetchData { sources: out })
}

/// `source.outdated`: where each row's remote branch or tag (or one
/// source's) is now, against the lock, asked over the network with
/// nothing fetched and no graph file written.
pub(crate) fn outdated(call: &Call, req: &OutdatedRequest) -> Report<OutdatedData> {
    crate::op::done(outdated_in(call, req).map(|d| (d, Vec::new())))
}

fn outdated_in(call: &Call, req: &OutdatedRequest) -> Result<OutdatedData, GraphError> {
    let root = call.files()?;
    let config = mdkg_graph::config::load(root)?;
    let lock = mdkg_graph::source::read_lock(root)?;
    let rows = rows_named(&lock, req.name.as_deref())?;
    let sources = Sources::with_lock(lock, call.top(), config.source_limits)?;
    let mut out = Vec::with_capacity(rows.len());
    for (name, row) in rows {
        let remote = sources
            .remote_commit(&row)
            .map_err(|e| e.with_hint(format!("source {name}")))?;
        out.push(OutdatedRow {
            name,
            url: row.url.clone(),
            tracked_ref: row.tracked_ref().unwrap_or("HEAD").to_string(),
            outdated: remote.as_deref().is_some_and(|r| r != row.commit),
            remote,
            commit: row.commit.clone(),
        });
    }
    let outdated = out.iter().filter(|r| r.outdated).count();
    Ok(OutdatedData {
        sources: out,
        outdated,
    })
}

/// `source.update`: fetches `to` (a full commit, or a branch or tag;
/// default the row's `ref`, else `HEAD`) for one source and pins the row
/// to its commit, keeping the row's URL and `ref`. Each node naming the
/// source is reported with its target's digest at the old and the new
/// commit: exactly those whose bytes changed now drift, since a node's
/// recorded digest is untouched. Writes only the lock, for the caller to
/// commit; refused in ref mode, as `add` is.
pub(crate) fn update(call: &Call, req: &UpdateRequest) -> Report<UpdateData> {
    crate::op::done(update_in(call, req).map(|d| (d, Vec::new())))
}

fn update_in(call: &Call, req: &UpdateRequest) -> Result<UpdateData, GraphError> {
    if call.graph()?.mode == Mode::Ref {
        return Err(GraphError::usage(
            Code::GraphRefMode,
            "source update writes the checkout's .mdkg/sources.json, and this clone keeps its graph on a graph ref",
        ));
    }
    let name = req.name.as_str();
    let root = call.files()?;
    let config = mdkg_graph::config::load(root)?;
    let mut lock = mdkg_graph::source::read_lock(root)?;
    let Some(row) = lock.get(name).cloned() else {
        return Err(GraphError::usage(
            Code::SourceUnknown,
            format!("source {name:?} isn't in {}", source_lock::PATH),
        ));
    };
    let sources = Sources::with_lock(lock.clone(), call.top(), config.source_limits)?;
    let commit = sources.fetch_rev(&row, req.to.as_deref())?;
    // The old commit, to compare against: already here for a source that
    // was read, fetched otherwise, best effort. A remote that no longer
    // has it (a force-push) still lets the row move; its nodes' `before`
    // is unknown.
    if !sources.fetched(&row) && row.file_path().is_none() {
        sources.fetch_locked(&row).ok();
    }
    let index = mdkg_graph::index::build(root, &config)?;
    let mut nodes = Vec::new();
    for node in &index.nodes {
        let Some(keys) = mdkg_format::source::read(&node.extensions) else {
            continue;
        };
        if keys.name.as_deref() != Some(name) {
            continue;
        }
        let read = |at: &str| {
            keys.path
                .as_deref()
                .map(|path| sources.read_at(&row, at, path))
        };
        let digest = |r: Option<Result<Resolution, GraphError>>| match r {
            Some(Ok(Resolution::Found(t))) => Some(t.digest.to_string()),
            _ => None,
        };
        let before = digest(read(&row.commit));
        // A target the new commit holds over sources.limits would never
        // read: the row isn't moved to it.
        let after = match read(&commit) {
            Some(Err(e)) if e.diagnostic.code == Code::SourceTooLarge => {
                return Err(e.with_hint(format!(
                    "{} names {name}:{}; the row stays at {}",
                    node.qid,
                    keys.path.as_deref().unwrap_or_default(),
                    row.commit
                )));
            }
            r => digest(r),
        };
        nodes.push(UpdatedNode {
            qid: node.qid.clone(),
            path: node.path.clone(),
            source_path: keys.path.clone(),
            // Unknown when the old bytes can't be read here: never counted
            // as a change.
            changed: before.is_some() && before != after,
            before,
            after,
        });
    }
    let changed = commit != row.commit;
    if changed {
        let moved = Entry {
            commit: commit.clone(),
            ..row.clone()
        };
        lock.set(name, moved).map_err(|e| usage(e.to_string()))?;
        write_lock(root, &lock.to_bytes())?;
    }
    nodes.sort_by(|a, b| a.qid.cmp(&b.qid));
    let drifted = nodes.iter().filter(|n| n.changed).count();
    Ok(UpdateData {
        name: name.to_string(),
        url: row.url.clone(),
        from: row.commit.clone(),
        commit,
        changed,
        lock: source_lock::PATH.into(),
        nodes,
        drifted,
    })
}

/// `source.diff`: the node's source state, and each file of its target
/// that differs from the bytes its digest records, as a unified diff. For
/// `.` the recorded bytes are looked for on this checkout's first-parent
/// history, within `sources.limits.max_history` commits; a node whose
/// recorded bytes aren't found says why, and lists no files.
pub(crate) fn diff(call: &Call, req: &DiffRequest) -> Report<DiffData> {
    crate::op::done(diff_in(call, req).map(|d| (d, Vec::new())))
}

fn diff_in(call: &Call, req: &DiffRequest) -> Result<DiffData, GraphError> {
    use mdkg_graph::resolve::Resolution as Handle;
    use mdkg_index::resolve::{handle_error, resolve_handle};
    let root = call.files()?;
    let config = mdkg_graph::config::load(root)?;
    let index = mdkg_graph::index::build(root, &config)?;
    let id = req.node.as_str();
    let node = match resolve_handle(&index, id, None) {
        Handle::Ok(qid) => index.get(&qid),
        other => return Err(handle_error(&index, "node", id, &other, None)),
    }
    .ok_or_else(crate::leases::repo::no_node_matches)?;
    let Some(keys) = mdkg_format::source::read(&node.extensions) else {
        return Err(usage(format!("{} has no source keys", node.qid)));
    };
    let opened = Sources::open(root, call.top(), config.source_limits)
        .map_err(|e| e.diagnostic.message.clone());
    let (source, current) = inspect(opened.as_ref(), node, keys);
    let mut data = DiffData {
        source,
        recorded_from: None,
        recorded_missing: None,
        files: Vec::new(),
    };
    if data.source.state != "drift" {
        return Ok(data);
    }
    let (Some(current), Ok(sources)) = (current, opened.as_ref()) else {
        return Ok(data);
    };
    let recorded = data.source.digest.clone().unwrap_or_default();
    match recorded_target(sources, &data.source, &recorded)? {
        Some((target, commit)) => {
            data.recorded_from = Some(commit);
            data.files = changes(&target.files, &current.files);
        }
        None if data.source.name.as_deref() == Some(source_lock::THIS) => {
            data.recorded_missing = Some(format!(
                "no commit within sources.limits.max_history of this checkout's HEAD holds the bytes {recorded} names"
            ));
        }
        None => {
            data.recorded_missing = Some(format!(
                "the bytes {recorded} names aren't kept on this machine for a locked source"
            ));
        }
    }
    Ok(data)
}

/// The bytes a drifted node recorded, where this machine has them, and
/// where they were found: for `.`, the newest version on this checkout's
/// first-parent history with the recorded digest.
fn recorded_target(
    sources: &Sources,
    node: &NodeSource,
    recorded: &str,
) -> Result<Option<(Target, String)>, GraphError> {
    let (Some(name), Some(path)) = (node.name.as_deref(), node.source_path.as_deref()) else {
        return Ok(None);
    };
    let Some(recorded) = mdkg_format::hash::Digest::parse(recorded) else {
        return Ok(None);
    };
    if name != source_lock::THIS {
        return Ok(None);
    }
    Ok(sources
        .recorded_version(path, &recorded)?
        .and_then(|t| t.commit.clone().map(|c| (t, c))))
}

/// The files that differ between `old` and `new`, each sorted by path.
fn changes(old: &[File], new: &[File]) -> Vec<FileChange> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        let order = match (old.get(i), new.get(j)) {
            (Some(a), Some(b)) => a.path.cmp(&b.path),
            (Some(_), None) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Greater,
        };
        let (before, after, change) = match order {
            std::cmp::Ordering::Less => {
                i += 1;
                (Some(&old[i - 1]), None, "removed")
            }
            std::cmp::Ordering::Greater => {
                j += 1;
                (None, Some(&new[j - 1]), "added")
            }
            std::cmp::Ordering::Equal => {
                i += 1;
                j += 1;
                let (a, b) = (&old[i - 1], &new[j - 1]);
                if a.bytes == b.bytes && a.mode == b.mode {
                    continue;
                }
                (Some(a), Some(b), "modified")
            }
        };
        fn text(f: Option<&File>) -> Option<&str> {
            match f {
                None => Some(""),
                Some(f) => std::str::from_utf8(&f.bytes).ok(),
            }
        }
        let shown = before
            .or(after)
            .map(|f| f.path.as_slice())
            .unwrap_or_default();
        out.push(FileChange {
            path: String::from_utf8_lossy(shown).into_owned(),
            change: change.into(),
            untrusted_diff: match (text(before), text(after)) {
                (Some(a), Some(b)) => Some(mdkg_git::source::unified_diff(a, b)),
                _ => None,
            },
        });
    }
    out
}

/// One node's source as `validate` checks it, and the target read.
fn inspect(
    sources: Result<&Sources, &String>,
    node: &IndexNode,
    keys: mdkg_format::source::Source,
) -> (NodeSource, Option<Target>) {
    let mut out = NodeSource {
        qid: node.qid.clone(),
        path: node.path.clone(),
        name: keys.name.clone(),
        source_path: keys.path.clone(),
        anchor: keys.anchor.clone(),
        digest: keys.digest.clone(),
        state: String::new(),
        current: None,
        codes: Vec::new(),
    };
    if let Some((code, _)) = mdkg_format::source::refusal(&node.node_type, node.status.as_deref()) {
        out.state = "refused".into();
        out.codes.push(code.as_str().into());
        return (out, None);
    }
    let Ok(sources) = sources else {
        out.state = "unreadable".into();
        out.codes.push(Code::IoReadFailed.as_str().into());
        return (out, None);
    };
    let Checked {
        errors,
        warnings,
        target,
    } = sources.check_use(&Use {
        path: node.path.clone(),
        qid: node.qid.clone(),
        source: keys,
    });
    out.codes = errors
        .iter()
        .chain(&warnings)
        .map(|d: &Diagnostic| d.code.as_str().to_string())
        .collect();
    out.current = target.as_ref().map(|t| t.digest.to_string());
    out.state = state_of(&out.codes).into();
    (out, target)
}

/// A node's state from its checks' codes: the first of these it has, by
/// how much it stops the node being read, else `ok`.
fn state_of(codes: &[String]) -> &'static str {
    const ORDER: &[(Code, &str)] = &[
        (Code::SourceUnknown, "unknown"),
        (Code::SourceMissingPath, "missing_path"),
        (Code::IoReadFailed, "unreadable"),
        (Code::SourceTooLarge, "too_large"),
        (Code::SourceNotCached, "not_cached"),
        (Code::SourceMissingAnchor, "missing_anchor"),
        (Code::SourceBadDigest, "bad_digest"),
        (Code::SourceDrift, "drift"),
    ];
    ORDER
        .iter()
        .find(|(code, _)| codes.iter().any(|c| c == code.as_str()))
        .map_or("ok", |(_, state)| state)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn usage(message: impl Into<String>) -> GraphError {
    GraphError::usage(Code::UsageInvalidArguments, message)
}

fn read_failed(dir: &Path, e: std::io::Error) -> GraphError {
    GraphError::failure(Code::IoReadFailed, format!("{}: {e}", dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, bytes: &str) -> File {
        File {
            path: path.as_bytes().to_vec(),
            mode: mdkg_format::source_digest::Mode::Regular,
            bytes: bytes.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_state_is_the_first_code_that_stops_the_read() {
        let codes = |c: &[Code]| c.iter().map(|c| c.as_str().to_string()).collect::<Vec<_>>();
        assert_eq!(state_of(&[]), "ok");
        assert_eq!(state_of(&codes(&[Code::SourceDrift])), "drift");
        assert_eq!(
            state_of(&codes(&[Code::SourceBadDigest, Code::SourceUnknown])),
            "unknown"
        );
        assert_eq!(
            state_of(&codes(&[Code::SourceDrift, Code::SourceMissingAnchor])),
            "missing_anchor"
        );
        assert_eq!(state_of(&codes(&[Code::SourceMachineLocal])), "ok");
    }

    #[test]
    fn changes_pair_files_by_path() {
        let old = [
            file("a.md", "one\n"),
            file("b.md", "same\n"),
            file("c.md", "gone\n"),
        ];
        let new = [
            file("a.md", "two\n"),
            file("b.md", "same\n"),
            file("d.md", "new\n"),
        ];
        let got: Vec<(String, String)> = changes(&old, &new)
            .into_iter()
            .map(|c| (c.path, c.change))
            .collect();
        assert_eq!(
            got,
            [
                ("a.md".to_string(), "modified".to_string()),
                ("c.md".into(), "removed".into()),
                ("d.md".into(), "added".into()),
            ]
        );
        let one = changes(&[file("", "x\n")], &[file("", "y\n")]);
        assert_eq!(
            one[0].untrusted_diff.as_deref(),
            Some("@@ -1,1 +1,1 @@\n-x\n+y\n")
        );
        let binary = changes(
            &[file("", "x\n")],
            &[File {
                bytes: vec![0xff, 0xfe],
                ..file("", "")
            }],
        );
        assert_eq!(binary[0].untrusted_diff, None);
    }
}
