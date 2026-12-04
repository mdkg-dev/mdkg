//! `node edit` and `node save` (edd-01a18867, "Editing a node body"): in
//! ref mode the graph's files live in the read-only cache, so a node body
//! is edited through a writable copy outside `.git` and published through
//! the write path. One implementation, the `node.edit` and `node.save`
//! registry handlers (Host class: they read and write files by path, so
//! there's no serve route and no MCP tool).
//!
//! - **Where.** `dir`, else `<worktree>/.mdkg-edit/<graph path>`; never
//!   the launcher's turn scratch, which is under `.git` (Opus #6237).
//!   A `dir` with `..` is refused. One inside the worktree (by spelling,
//!   or an outside one by its real path) is reached from it without
//!   following a link, never under `.git` or `.mdkg`, and `node edit`
//!   makes it when missing; a missing one anywhere else is refused with a
//!   `mkdir -p` hint (S10); `node save` never makes one. The repository's
//!   git folders and another worktree's `.git`, `.mdkg` or top are refused
//!   too. A copy folder that is the node's own folder in any worktree is
//!   refused, `dir` or the default. The copy is recorded by real path.
//! - **Held folders** (Terra #6377, #6455). The copy's folder is reached
//!   by opening each folder relative to the one before, without following
//!   a link, and every read, write, rename and removal of the copy is made
//!   relative to that held folder. A link anywhere is refused
//!   (`graph.edit_path_unsafe`), and a folder swapped for a link after it
//!   was opened changes nothing: the held handle still names the original.
//! - **A trusted record, not a sidecar** (Terra #6455). The preimage lives
//!   in an mdkg-private record under the common git folder
//!   (`mdkg/graph/edits/`), never beside the copy, so nothing in a checkout
//!   can redirect or rewrite it. It also records the blob mdkg wrote to the
//!   copy. The copy is written first and the record second: a crash
//!   between them leaves a copy that no longer matches the record, which is
//!   kept with the old preimage, and its save is refused as stale (it
//!   fails closed).
//! - **Never overwritten.** A rerun refreshes a copy still holding what
//!   mdkg wrote, keeps a modified one (`graph.edit_copy_kept`), and
//!   `discard` starts over.
//! - **The exclusion.** `mdkg install` writes `/.mdkg-edit/` to the common
//!   `info/exclude`; `node edit` adds it only when missing and writable,
//!   and otherwise warns, naming the exposure.
//! - **Save.** `node save` refuses a copy whose preimage is no longer the
//!   graph's blob (`graph.write_stale`), then publishes under the node's
//!   lease (prepare, record, publish) and removes the copy. Content passed
//!   directly (`content`) carries its expected preimage, or uses the record
//!   of the actor's `node edit`; with neither it's refused.
//! - **A graph kept as the checkout's files.** The same commands and
//!   envelopes: the copy, record and lease are as above, and the preimage
//!   is the blob of the node's file as read through its held folder. A
//!   save replaces that file in place, under the node's lease, when it
//!   still holds the preimage: exclusive temporary file, no link followed,
//!   synced, renamed, folder synced. It then releases the lease it or
//!   `node edit` took, as a publish ends it; a failed release is a warning.
//!   There are no receipts to replay: a retry finds its content already in
//!   the file and succeeds with nothing written. In the shared graph
//!   checkout the save is also committed, under the graph writer's lock,
//!   since a changed file there would freeze every graph writer.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use mdkg_coord::{Changes, Command, Mode, Outcome, Source};
use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Digest};
use mdkg_graph::{GraphError, IndexNode};
use rustix::fs::{AtFlags, FileType, OFlags};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::CallerEnv;
use crate::leases::graph::{RefMode, git, graph_error, graph_warning};
use crate::leases::inputs::Inputs;
use crate::leases::model::{covering_lease, refusal};
use crate::leases::repo::{Repo, require_writable};
use crate::record::edits::{atomic_write, commit_and_record, refuse_linked_folders};
use crate::record::publish::{
    Effects, Publish, RequestIds, Wrote, prepare_record_publish, published_request,
};
use crate::store::{git_error, store_error};
use crate::{Call, GraphRef, Report};

/// A test's fault hook in a write: an injected failure, in debug builds.
type Fault<'a> = &'a dyn Fn(&str) -> Result<(), GraphError>;

/// The default copy folder in a worktree.
pub const EDIT_DIR: &str = ".mdkg-edit";
/// The line the common `info/exclude` holds for it.
pub const EXCLUDE_LINE: &str = "/.mdkg-edit/";

/// What `node edit` did.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Edited {
    /// The writable copy.
    copy: PathBuf,
    /// The preimage blob the copy is based on (pass it to a content save),
    /// `None` for a kept copy mdkg has no record of.
    preimage: Option<String>,
    /// A modified copy was kept.
    kept: bool,
    /// The node's lease.
    lease: String,
}

/// What `node save` published.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Saved {
    /// The published commit, `None` when the copy changed nothing or the
    /// graph is the checkout's files (except the shared graph checkout,
    /// where a save is committed).
    commit: Option<String>,
    /// On a graph kept as the checkout's files, the node's file was
    /// replaced.
    written: bool,
}

fn unsafe_path(at: &Path) -> GraphError {
    // What's in the way, as far as a look without following says.
    let what = match fs::symlink_metadata(at) {
        Ok(m) if m.file_type().is_symlink() => "is a link",
        Ok(m) if !m.is_dir() => "is a file, not a folder",
        _ => "is a link or not a folder",
    };
    graph_error(
        "graph.edit_path_unsafe",
        format!(
            "{} {what}, so the node's copy can't go there",
            at.display()
        ),
    )
    .with_hint(format!(
        "move {} aside, or pass another `--dir <folder>` (without `--dir` the copy goes under `{EDIT_DIR}/`)",
        at.display()
    ))
}

fn io(e: io::Error) -> GraphError {
    GraphError::failure(Code::IoWriteFailed, e.to_string())
}

/// A folder held open: every operation on its entries is relative to the
/// handle, so the path it was reached by is never resolved again.
#[derive(Debug)]
struct Dir {
    fd: OwnedFd,
    shown: PathBuf,
}

const DIR_FLAGS: OFlags = OFlags::DIRECTORY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::RDONLY)
    .union(OFlags::CLOEXEC);

impl Dir {
    /// Opens `path` itself as a folder, refusing a link there.
    fn open(path: &Path) -> Result<Self, GraphError> {
        Self::open_if_there(path)?.ok_or_else(|| io(rustix::io::Errno::NOENT.into()))
    }

    /// [`Dir::open`], `None` when nothing is at `path`.
    fn open_if_there(path: &Path) -> Result<Option<Self>, GraphError> {
        match rustix::fs::open(path, DIR_FLAGS, rustix::fs::Mode::empty()) {
            Ok(fd) => Ok(Some(Self {
                fd,
                shown: path.to_path_buf(),
            })),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => Err(unsafe_path(path)),
            Err(e) => Err(io(e.into())),
        }
    }

    /// The child folder `name`, created when missing, never through a link.
    fn child(&self, name: &str) -> Result<Self, GraphError> {
        match rustix::fs::mkdirat(&self.fd, name, rustix::fs::Mode::from_raw_mode(0o755)) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(e) => return Err(io(e.into())),
        }
        self.existing(name)
    }

    /// The child folder `name`, which must be there, never through a link.
    fn existing(&self, name: &str) -> Result<Self, GraphError> {
        let shown = self.shown.join(name);
        match rustix::fs::openat(&self.fd, name, DIR_FLAGS, rustix::fs::Mode::empty()) {
            Ok(fd) => Ok(Self { fd, shown }),
            Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => Err(unsafe_path(&shown)),
            Err(e) => Err(io(e.into())),
        }
    }

    /// A regular file's bytes, `None` when absent; a link or anything but
    /// a regular file is refused.
    fn read(&self, name: &str) -> Result<Option<Vec<u8>>, GraphError> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = match rustix::fs::openat(&self.fd, name, flags, rustix::fs::Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(rustix::io::Errno::LOOP) => return Err(unsafe_path(&self.shown.join(name))),
            Err(e) => return Err(io(e.into())),
        };
        let stat = rustix::fs::fstat(&fd).map_err(|e| io(e.into()))?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return Err(unsafe_path(&self.shown.join(name)));
        }
        let mut bytes = Vec::new();
        fs::File::from(fd).read_to_end(&mut bytes).map_err(io)?;
        Ok(Some(bytes))
    }

    /// Replaces `name` whole: a new private temporary file in this folder
    /// (exclusive, no-follow), synced, renamed over it, the folder synced.
    fn write(&self, name: &str, bytes: &[u8]) -> Result<(), GraphError> {
        let tmp = format!(".mdkg-edit-{}.tmp", mdkg_format::Uuid7::now());
        self.replace(name, &tmp, bytes, false, None)
    }

    /// [`Dir::write`] through the temporary name `tmp`. With `keep_mode`
    /// (a node's file), the file keeps the permissions of the regular file
    /// it replaces (a link there is replaced, never followed), and the
    /// temporary is private until it has them; otherwise (a copy) it's
    /// private, as `node edit` makes it. `staged` names the fault step
    /// between the synced temporary file and the rename, with the call's
    /// fault hook, so a test can stop there as a crash would.
    fn replace(
        &self,
        name: &str,
        tmp: &str,
        bytes: &[u8],
        keep_mode: bool,
        staged: Option<(&str, Fault<'_>)>,
    ) -> Result<(), GraphError> {
        let kept = keep_mode
            .then(|| rustix::fs::statat(&self.fd, name, AtFlags::SYMLINK_NOFOLLOW).ok())
            .flatten()
            .filter(|st| FileType::from_raw_mode(st.st_mode) == FileType::RegularFile)
            .map(|st| rustix::fs::Mode::from_raw_mode(st.st_mode & 0o777));
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = rustix::fs::openat(&self.fd, tmp, flags, rustix::fs::Mode::from_raw_mode(0o600))
            .map_err(|e| io(e.into()))?;
        let result = (|| -> Result<(), GraphError> {
            let mut f = fs::File::from(fd);
            f.write_all(bytes).map_err(io)?;
            f.sync_all().map_err(io)?;
            if let Some(mode) = kept {
                rustix::fs::fchmod(&f, mode).map_err(|e| io(e.into()))?;
            }
            if let Some((step, fault)) = staged {
                fault(step)?;
            }
            rustix::fs::renameat(&self.fd, tmp, &self.fd, name).map_err(|e| io(e.into()))?;
            if let Some((_, fault)) = staged {
                fault(RENAMED)?;
            }
            mdkg_format::fs::fsync_dir_fd(&self.fd).map_err(io)?;
            Ok(())
        })();
        if result.is_err() {
            rustix::fs::unlinkat(&self.fd, tmp, AtFlags::empty()).ok();
        }
        result
    }

    fn remove(&self, name: &str) {
        rustix::fs::unlinkat(&self.fd, name, AtFlags::empty()).ok();
    }
}

/// Where a node is edited: the checkout git runs in (whose clone's
/// `info/exclude` keeps the copy out of commits), the common git folder
/// (the edit records), and ref mode's graph ref, `None` for a graph kept
/// as the checkout's files.
struct Place<'r> {
    checkout: PathBuf,
    common: PathBuf,
    mode: Option<&'r RefMode>,
}

fn place(repo: &Repo) -> Result<Place<'_>, GraphError> {
    Ok(match repo.mode.as_deref() {
        Some(mode) => Place {
            checkout: mode.checkout.clone(),
            common: mode.graph.common.clone(),
            mode: Some(mode),
        },
        None => Place {
            checkout: repo.top.clone(),
            common: git::common_dir(&repo.top).map_err(git_error)?,
            mode: None,
        },
    })
}

/// `graph_path`'s folders and file name, each a plain name.
fn plain_parts(graph_path: &str) -> Result<Vec<&str>, GraphError> {
    Path::new(graph_path)
        .components()
        .map(|c| match c {
            Component::Normal(p) => p.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<&str>>>()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| {
            graph_error(
                "graph.edit_path_unsafe",
                format!("{graph_path} isn't a plain graph path"),
            )
        })
}

/// A checkout node file's held folder and name: the write path's guard
/// first (no linked folder on the way, RC1 audit SEC3), then each folder
/// opened relative to the last from the graph root, never through a link,
/// so the file read for the preimage is the one replaced.
fn node_dir(repo: &Repo, graph_path: &str) -> Result<(Dir, String), GraphError> {
    refuse_linked_folders(&repo.root, graph_path)?;
    let parts = plain_parts(graph_path)?;
    let mut at = Dir::open(&repo.root)?;
    for part in &parts[..parts.len() - 1] {
        at = at.existing(part)?;
    }
    Ok((at, parts[parts.len() - 1].to_owned()))
}

/// The copy's held folder and file name: under `--dir` (see
/// [`given_dir`]), else under the worktree's `.mdkg-edit/`, each folder
/// opened relative to the last. With `create` (`node edit`), a missing
/// `--dir` inside the checkout is made; `node save` never makes one. A
/// copy folder that is the node's own folder, under `--dir` or the
/// default, is refused (S10 F3: a save removes its copy).
fn copy_dir(
    repo: &Repo,
    (dir, create): (Option<&Path>, bool),
    graph_path: &str,
) -> Result<(Dir, String), GraphError> {
    let parts = plain_parts(graph_path)?;
    let mut at = match dir {
        Some(d) => given_dir(repo, d, create)?,
        None => Dir::open(&repo.top)?.child(EDIT_DIR)?,
    };
    for part in &parts[..parts.len() - 1] {
        at = at.child(part)?;
    }
    not_the_node_s_folder(repo, dir, &at, graph_path)?;
    Ok((at, parts[parts.len() - 1].to_owned()))
}

/// The refusal of a `--dir` under `.git` or `.mdkg`, or the checkout
/// itself.
fn protected(dir: &Path) -> GraphError {
    GraphError::usage(
        Code::UsageInvalidArguments,
        format!(
            "{} is the checkout itself or inside its `.git` or `.mdkg`, so the node's copy can't go there",
            dir.display()
        ),
    )
    .with_hint(format!(
        "leave out `--dir` (the copy goes under `{EDIT_DIR}/`), or pass another folder in the checkout or an existing one outside it"
    ))
}

/// `rel`'s names, each plain and none `.git` or `.mdkg` (any case);
/// `None` when it names the checkout itself or anything else.
fn checkout_parts(rel: &Path) -> Option<Vec<&str>> {
    rel.components()
        .map(|c| match c {
            Component::Normal(p) => p
                .to_str()
                .filter(|p| !p.eq_ignore_ascii_case(".git") && !p.eq_ignore_ascii_case(".mdkg")),
            _ => None,
        })
        .collect::<Option<Vec<&str>>>()
        .filter(|p| !p.is_empty())
}

/// The `--dir` folder held open (S10). A `..` anywhere in it is refused,
/// so the path walked is the path reported. Inside the checkout's
/// worktree, existing or not, it's reached from the worktree by plain
/// names, each folder opened (or, with `create`, made) relative to the
/// last and never through a link, so a link or a file on the way is
/// refused (`graph.edit_path_unsafe`), and no folder named `.git` or
/// `.mdkg` (any case) may be on the way, nor the worktree itself (the
/// copy would be under its `.mdkg/`). Outside the worktree an existing
/// folder is still accepted, but by its real path: one whose links lead
/// back into the checkout is walked as a checkout folder, so it can't
/// land under `.git` or `.mdkg`; a missing one is refused (exit 3),
/// nothing made. Every git folder of the repository, and another
/// worktree's `.git`, `.mdkg` or top, is refused wherever it is. The held
/// folder shows the real path, so the record names one folder whichever
/// folder a save runs from.
fn given_dir(repo: &Repo, dir: &Path, create: bool) -> Result<Dir, GraphError> {
    let word = mdkg_format::shell::hint_word;
    if dir.components().any(|c| c == Component::ParentDir) {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!("{} has a `..` in it", dir.display()),
        )
        .with_hint("pass the folder's path without `..`"));
    }
    let full = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir().map_err(io)?.join(dir)
    };
    let full: PathBuf = full
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    let walk = |parts: Vec<&str>, create: bool| -> Result<Dir, GraphError> {
        let mut at = Dir::open(&repo.top)?;
        for part in parts {
            at = if create {
                at.child(part)?
            } else {
                at.existing(part)?
            };
        }
        Ok(at)
    };
    let top = fs::canonicalize(&repo.top).map_err(io)?;
    let (mut at, real) = if let Ok(rel) = full.strip_prefix(&repo.top) {
        let parts = checkout_parts(rel).ok_or_else(|| protected(dir))?;
        let real = parts.iter().fold(top.clone(), |p, n| p.join(n));
        (walk(parts, create)?, real)
    } else {
        // Outside by its spelling: it must be there (a link at its end
        // refused), and is then taken by its real path.
        if Dir::open_if_there(&full)?.is_none() {
            return Err(GraphError::not_found(
                Code::UsageInvalidArguments,
                format!(
                    "the folder {} for the copy doesn't exist, and mdkg makes one only inside the checkout {}",
                    dir.display(),
                    repo.top.display()
                ),
            )
            .with_hint(format!(
                "make it with `mkdir -p {}`, pass a folder inside the checkout, or leave out `--dir` (the copy goes under `{EDIT_DIR}/`)",
                word(&dir.to_string_lossy())
            )));
        }
        let real = fs::canonicalize(&full).map_err(io)?;
        match real.strip_prefix(&top) {
            Ok(rel) => (
                walk(checkout_parts(rel).ok_or_else(|| protected(dir))?, false)?,
                real,
            ),
            Err(_) => {
                not_another_checkout_s(repo, dir, &real)?;
                (Dir::open(&real)?, real)
            }
        }
    };
    // The real path, so the record names one folder wherever a save
    // runs from (S10 advisory A3).
    at.shown = real;
    Ok(at)
}

/// Refuses an outside folder that is in the repository's git common
/// folder (every worktree's git folder is under it), or in another
/// worktree's `.git` or `.mdkg` or that worktree itself (S10 advisory A1,
/// A2). `real` is a real path.
fn not_another_checkout_s(repo: &Repo, dir: &Path, real: &Path) -> Result<(), GraphError> {
    let common = git::common_dir(&repo.top).map_err(git_error)?;
    let common = fs::canonicalize(&common).map_err(io)?;
    if real.starts_with(&common) {
        return Err(protected(dir));
    }
    for top in mdkg_git::worktrees(&repo.top).map_err(io)? {
        let top = fs::canonicalize(&top).unwrap_or(top);
        if let Ok(rel) = real.strip_prefix(&top)
            && checkout_parts(rel).is_none()
        {
            return Err(protected(dir));
        }
    }
    Ok(())
}

/// Refuses a copy folder that is the node's own folder (one file system
/// entry, however it was reached): the copy would be the node's file.
fn not_the_node_s_folder(
    repo: &Repo,
    dir: Option<&Path>,
    at: &Dir,
    graph_path: &str,
) -> Result<(), GraphError> {
    let folder = Path::new(graph_path).parent().unwrap_or(Path::new(""));
    // This graph's node folder, and the same folder in every worktree of
    // the repository (S10 advisory A1): a sibling's live node is never a
    // copy either.
    let below = repo.root.strip_prefix(&repo.top).unwrap_or(Path::new(""));
    let mut folders = vec![repo.root.join(folder)];
    folders.extend(
        mdkg_git::worktrees(&repo.top)
            .map_err(io)?
            .into_iter()
            .map(|top| top.join(below).join(folder)),
    );
    let copy = rustix::fs::fstat(&at.fd).map_err(|e| io(e.into()))?;
    let same = folders.iter().any(|f| {
        rustix::fs::stat(f).is_ok_and(|n| (n.st_dev, n.st_ino) == (copy.st_dev, copy.st_ino))
    });
    if !same {
        return Ok(());
    }
    let (with, hint) = match dir {
        Some(d) => (
            format!("with `--dir {}`", d.display()),
            format!(
                "leave out `--dir` (the copy goes under `{EDIT_DIR}/`), or pass a folder that isn't the graph's root"
            ),
        ),
        None => (
            format!("under `{EDIT_DIR}/`"),
            "pass `--dir <folder>` outside the graph's root".to_owned(),
        ),
    };
    Err(GraphError::usage(
        Code::UsageInvalidArguments,
        format!("{with} the copy would be the node's own file {graph_path}"),
    )
    .with_hint(hint))
}

/// The blob id of `bytes`, as git would store it: computed in-process
/// where [`mdkg_git::plumbing::answer`] can, else by git.
fn blob_of(checkout: &Path, bytes: &[u8]) -> Result<String, GraphError> {
    const ARGS: [&str; 3] = ["hash-object", "--no-filters", "--stdin"];
    let common = git::common_dir(checkout).map_err(git_error)?;
    if let Some(out) = mdkg_git::plumbing::answer(&common, &ARGS, Some(bytes)).map_err(git_error)?
        && out.success()
    {
        return Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned());
    }
    let out = git::command(checkout)
        .args(ARGS)
        .run(Some(bytes))
        .map_err(git_error)?;
    if !out.status.success() {
        return Err(GraphError::failure(
            Code::IoGitFailed,
            "git hash-object failed",
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The graph's blob for `path` at the cache's commit, `None` when absent.
fn graph_blob(mode: &RefMode, path: &str) -> Result<Option<String>, GraphError> {
    let spec = format!("{}:{path}", mode.commit());
    let out = mode
        .git_output(&["rev-parse", "--verify", "--quiet", &spec], None)
        .map_err(git_error)?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()))
}

/// The trusted record of an actor's `node edit` of a node.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    node: String,
    path: String,
    actor: String,
    /// Where the copy is.
    copy: String,
    /// The graph blob the copy is based on.
    preimage: String,
    /// The blob mdkg last wrote to the copy.
    written: String,
    /// The lease `node edit` took for this edit, when it took one rather
    /// than renewing one held before: on a graph kept as the checkout's
    /// files, a save that writes the node ends it, as a publish ends it in
    /// ref mode.
    lease: Option<String>,
}

fn record_path(place: &Place, node: &str, actor: &str) -> PathBuf {
    let key = Digest::of_bytes(format!("{node}\0{actor}").as_bytes()).to_string();
    let key = key.trim_start_matches("sha256:");
    place
        .common
        .join("mdkg/graph/edits")
        .join(format!("{}.json", &key[..32]))
}

fn load_record(place: &Place, node: &str, actor: &str) -> Option<Record> {
    let bytes = fs::read(record_path(place, node, actor)).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    let s = |k: &str| v.get(k)?.as_str().map(str::to_owned);
    let r = Record {
        node: s("node")?,
        path: s("path")?,
        actor: s("actor")?,
        copy: s("copy")?,
        preimage: s("preimage")?,
        written: s("written")?,
        lease: s("lease"),
    };
    (r.node == node && r.actor == actor).then_some(r)
}

fn save_record(place: &Place, r: &Record) -> Result<(), GraphError> {
    let path = record_path(place, &r.node, &r.actor);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io)?;
    }
    let v = json!({"v": 1, "node": r.node, "path": r.path, "actor": r.actor,
        "copy": r.copy, "preimage": r.preimage, "written": r.written, "lease": r.lease});
    atomic_write(&path, &serde_json::to_vec_pretty(&v).unwrap_or_default()).map_err(io)
}

fn drop_record(place: &Place, node: &str, actor: &str) {
    fs::remove_file(record_path(place, node, actor)).ok();
}

/// The commit an earlier `node save` of `node` under `request_id`
/// published, if any: the request's marker in the graph's history, on a
/// save of this node.
fn earlier_save(
    mode: &RefMode,
    request_id: &str,
    node: &str,
) -> Result<Option<String>, GraphError> {
    let Some(commit) = published_request(mode, request_id)? else {
        return Ok(None);
    };
    let subject = mode.subject(&commit).map_err(git_error)?;
    Ok(subject
        .starts_with(&format!("mdkg: save {node} ["))
        .then_some(commit))
}

/// A replay of `request_id`, which an earlier save published at `commit`
/// (R41): read-only, it returns that receipt and touches no lease, record
/// or copy (orchestrator's closing rule on Terra #16828). The receipt
/// stands only when it published these very bytes; otherwise the id was
/// reused for a different save, refused with nothing applied (Terra
/// #10293).
fn replayed(
    mode: &RefMode,
    request_id: &str,
    node: &IndexNode,
    commit: String,
    bytes: &[u8],
) -> Result<Saved, GraphError> {
    let spec = format!("{commit}:{}", node.path);
    let published = mode
        .git_output(&["rev-parse", "--verify", "--quiet", &spec], None)
        .map_err(git_error)?;
    let same = published.status.success()
        && String::from_utf8_lossy(&published.stdout).trim() == blob_of(&mode.checkout, bytes)?;
    if !same {
        return Err(graph_error(
            "graph.request_reused",
            format!(
                "request {request_id} already published a different save of {}",
                node.id
            ),
        )
        .with_hint("your copy is kept: save it with a new request id"));
    }
    Ok(Saved {
        commit: Some(commit),
        written: false,
    })
}

/// Adds `/.mdkg-edit/` to the common `info/exclude` when it's missing and
/// the file can be written; otherwise a warning naming the exposure
/// (install provisions it).
fn exclude(place: &Place) -> Option<Diagnostic> {
    // The one writer install and init use: git decides whether the rule
    // is effective, the file keeps its mode, and a read-only file is left
    // alone (with the warning below) rather than replaced (Terra #16445).
    let added = crate::setup::exclude(&place.checkout, &place.common, EXCLUDE_LINE).map(drop);
    added.err().map(|e| {
        graph_warning(
            "graph.edit_unexcluded",
            format!(
                "couldn't add {EXCLUDE_LINE} to the clone's info/exclude ({}): without it, and \
                 without hooks:git's pre-commit guard, `git add -A` can put the copy in a code \
                 commit",
                e.diagnostic.message
            ),
        )
        .with_hint(format!(
            "run `{} install` once outside the sandbox; the copy still works",
            BIN
        ))
    })
}

/// The node lease a command holds, whether this run acquired it
/// (`fresh`) rather than renewing one held before it started, and the
/// broader claim's scope when it is one covering the node rather than the
/// node's own lease.
struct Taken {
    id: String,
    fresh: bool,
    broader: Option<String>,
}

/// Takes (or renews) the actor's exclusive lease on the node's file. A
/// lease taken fresh is released again when the command then fails or a
/// save commits nothing ([`settle_lease`]), so neither leaves one behind
/// (e2e N2, Terra #16757); a lease held before is never released. One
/// another session than the caller's (`session`) holds is never renewed
/// nor written under: refused with `coord.held_by_session` (LEASESESSION).
fn lease(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    session: Option<&str>,
    node: &IndexNode,
    now: u64,
) -> Result<Taken, GraphError> {
    let leaf = repo.leaf(&node.path)?;
    let key = repo.node_key(&leaf, &node.qid);
    let state = store.coordinator().map_err(store_error)?;
    if let Some(l) = covering_lease(&state, actor, &leaf).filter(|l| l.deadline > now) {
        let id = l.id.clone();
        let broader = (l.scope != leaf).then(|| l.scope.to_string());
        crate::leases::engine::execute_for_session(
            store,
            Command::Heartbeat {
                owner: actor.into(),
                lease: id.clone(),
                now,
            },
            session,
        )?;
        return Ok(Taken {
            id: id.to_string(),
            fresh: false,
            broader,
        });
    }
    let claim = Command::Claim {
        owner: actor.into(),
        scope: leaf,
        mode: Mode::Exclusive,
        now,
        request: None,
        node: Some(key),
        branch: None,
    };
    match crate::leases::cap::claim_within_cap(repo, store, claim)? {
        Outcome::Lease { lease } => Ok(Taken {
            id: lease.to_string(),
            fresh: true,
            broader: None,
        }),
        Outcome::Refused { error } => Err(refusal(&error)),
        other => Err(GraphError::failure(
            Code::CoordStoreFailed,
            format!("unexpected outcome {other:?}"),
        )),
    }
}

/// The fault step before an edit's lease is released, so a test fails
/// the release as a store write would.
const RELEASE: &str = "node_release";

/// Releases the actor's lease `id`.
fn release(
    store: &mut Store,
    actor: &str,
    id: &str,
    now: u64,
    fault: Fault<'_>,
) -> Result<(), GraphError> {
    fault(RELEASE)?;
    store
        .execute(&Command::Release {
            owner: actor.into(),
            lease: mdkg_coord::LeaseId(id.to_owned()),
            now,
        })
        .map(drop)
        .map_err(store_error)
}

/// `result`, after releasing the lease when this run acquired it and
/// leaves nothing to hold it for: on any failure, and on a success that
/// doesn't keep it (`kept` false: an unchanged copy, or a retry replaying
/// an earlier save's receipt). A lease that existed before the command
/// started (`node edit`'s, a claim, a broader claim) is never released, on
/// any path (orchestrator decision on Terra #16768). A release that fails
/// is reported: added to the failure's hint, or as a warning on success.
fn settle_lease<T>(
    repo: &Repo,
    store: &mut Store,
    actor: &str,
    taken: &Taken,
    result: Result<(T, bool), GraphError>,
    env: &CallerEnv,
    fx: &mut Effects<'_>,
) -> Result<T, GraphError> {
    let release_it = taken.fresh && !matches!(result, Ok((_, true)));
    let failed = if release_it {
        release(store, actor, &taken.id, (fx.clock)(), fx.fault).err()
    } else {
        None
    };
    // With an authority configured, `release <id>` goes to it and can't
    // reach this worktree's lease (Terra #16828): that lease ends when it
    // expires.
    let remote =
        failed.is_some() && matches!(crate::leases::authority::find(repo, env), Ok(Some(_)));
    let kept = |e: &GraphError| {
        let how = if remote {
            "it ends when it expires, since `release` by id goes to the configured authority"
                .to_owned()
        } else {
            format!(
                "run `{} release {} --as={}`",
                BIN,
                taken.id,
                // One word to paste, quoted when the actor holds a space
                // or a shell metacharacter (Terra #16828).
                mdkg_format::shell::posix_word(
                    actor,
                    Some("._-@:+/,="),
                    mdkg_format::shell::Apostrophe::Backslash,
                )
            )
        };
        format!(
            "its lease {} may still be held ({}): {how}",
            taken.id, e.diagnostic.message
        )
    };
    match (result, failed) {
        (Ok((v, _)), None) => Ok(v),
        (Ok((v, _)), Some(e)) => {
            fx.notices.push(Diagnostic::warning(
                Code::CoordStoreFailed,
                format!("the node is saved, but {}", kept(&e)),
            ));
            Ok(v)
        }
        (Err(err), None) => Err(err),
        (Err(mut err), Some(e)) => {
            let hint = match err.diagnostic.hint.take() {
                Some(h) => format!("{h}; and {}", kept(&e)),
                None => kept(&e),
            };
            Err(err.with_hint(hint))
        }
    }
}

/// A local work node (kept under `.git/mdkg/work`, off the graph ref)
/// isn't edited through a copy: refused before any lease, naming its file.
fn not_local_work(node: &IndexNode) -> Result<(), GraphError> {
    if !mdkg_graph::store_work::is_store_path(&node.path) {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::UsageInvalidArguments,
        format!(
            "{} is local work, not on the graph ref: node edit and node save are for nodes \
             on the graph ref",
            node.id
        ),
    )
    .with_hint(format!(
        "edit its file in place: {} (`{} claim {}` first to hold it)",
        node.path, BIN, node.id
    )))
}

/// A checkout node file's bytes, read through its held folder.
fn node_bytes(held: &Dir, name: &str, node: &IndexNode) -> Result<Vec<u8>, GraphError> {
    held.read(name)?.ok_or_else(|| {
        GraphError::not_found(
            Code::UsageInvalidArguments,
            format!("{}'s file {} is gone", node.id, node.path),
        )
    })
}

/// `node edit`: the node's lease, and a writable copy of the graph's
/// bytes outside `.git`. Everything that can refuse is checked before the
/// lease is taken.
fn edit_node(
    repo: &Repo,
    actor: &str,
    node: &IndexNode,
    (dir, discard): (Option<&Path>, bool),
    env: &CallerEnv,
    fx: &mut Effects<'_>,
) -> Result<Edited, GraphError> {
    let place = place(repo)?;
    not_local_work(node)?;
    let path = node.path.clone();
    let (held, name) = copy_dir(repo, (dir, true), &path)?;
    // Ref mode reads the cache mdkg owns; a checkout's node file is read
    // through its held folder, a link there refused.
    let bytes = match place.mode {
        Some(_) => fs::read(repo.root.join(&path)).map_err(io)?,
        None => {
            let (at, file) = node_dir(repo, &path)?;
            node_bytes(&at, &file, node)?
        }
    };
    let preimage = blob_of(&place.checkout, &bytes)?;
    let mut store = open_store(repo, fx)?;
    repo.observe(&mut store, (fx.clock)())?;
    let taken = lease(
        repo,
        &mut store,
        actor,
        fx.session.as_deref(),
        node,
        (fx.clock)(),
    )?;
    // Success keeps the lease for the save (`true`).
    let result = edit_copy(
        &place,
        actor,
        node,
        (dir, discard),
        (held, name),
        (bytes, preimage),
        (&taken, &mut fx.notices),
    )
    .map(|e| (e, true));
    settle_lease(repo, &mut store, actor, &taken, result, env, fx)
}

/// The coordinator store, with the call's lease length; an upgrade its
/// open made is a notice.
fn open_store(repo: &Repo, fx: &mut Effects<'_>) -> Result<Store, GraphError> {
    let store = repo.store_with_ttl(fx.lease_ttl_ms)?;
    fx.notices.extend(crate::store::upgrade_notices(&store));
    Ok(store)
}

/// `node edit`'s copy, under the lease `edit` took; its warnings go to
/// `notices`.
fn edit_copy(
    place: &Place,
    actor: &str,
    node: &IndexNode,
    (dir, discard): (Option<&Path>, bool),
    (held, name): (Dir, String),
    (bytes, preimage): (Vec<u8>, String),
    (taken, notices): (&Taken, &mut Vec<Diagnostic>),
) -> Result<Edited, GraphError> {
    let path = node.path.clone();
    let copy = held.shown.join(&name);
    let shown = copy.display().to_string();
    let lease = taken.id.clone();
    if dir.is_none()
        && let Some(warning) = exclude(place)
    {
        notices.push(warning);
    }
    let record = load_record(place, &node.id, actor).filter(|r| r.path == path && r.copy == shown);
    // The lease this edit took, or the one an earlier `node edit` of this
    // copy took and this run renewed.
    let edit_lease = if taken.fresh {
        Some(lease.clone())
    } else {
        record
            .as_ref()
            .and_then(|r| r.lease.clone())
            .filter(|l| *l == lease)
    };
    if !discard && let Some(existing) = held.read(&name)? {
        let as_written = match &record {
            Some(r) => blob_of(&place.checkout, &existing)? == r.written,
            None => false,
        };
        if !as_written {
            notices.push(
                graph_warning(
                    "graph.edit_copy_kept",
                    format!("kept your unsaved copy of {} at {shown}", node.id),
                )
                .with_hint(format!(
                    "save it with `{} node save`, or start over with `{} node edit --discard`",
                    BIN, BIN
                )),
            );
            // A kept copy's record names the lease that now holds it.
            if let Some(r) = record.as_ref().filter(|r| r.lease != edit_lease) {
                save_record(
                    place,
                    &Record {
                        lease: edit_lease,
                        ..r.clone()
                    },
                )?;
            }
            return Ok(Edited {
                copy,
                preimage: record.map(|r| r.preimage),
                kept: true,
                lease,
            });
        }
    }
    // The copy first, then the record: a crash between leaves a copy the
    // record doesn't describe, kept with the old preimage (fails closed).
    held.write(&name, &bytes)?;
    save_record(
        place,
        &Record {
            node: node.id.clone(),
            path,
            actor: actor.to_owned(),
            copy: shown,
            preimage: preimage.clone(),
            written: preimage.clone(),
            lease: edit_lease,
        },
    )?;
    Ok(Edited {
        copy,
        preimage: Some(preimage),
        kept: false,
        lease,
    })
}

/// `node save`: publishes the copy, or `content` (MCP's `node_save`) with
/// its `expected` preimage, under the node's lease. Refused as stale when
/// the graph's blob isn't the preimage. The copy and record are removed
/// once published.
fn save_node(
    repo: &Repo,
    actor: &str,
    node: &IndexNode,
    (request_id, dir): (&str, Option<&Path>),
    content: Option<(&[u8], Option<&str>)>,
    env: &CallerEnv,
    fx: &mut Effects<'_>,
) -> Result<Saved, GraphError> {
    let place = place(repo)?;
    not_local_work(node)?;
    if place.mode.is_none() {
        require_writable(&repo.top, false)?;
    }
    let path = node.path.clone();
    let record = load_record(&place, &node.id, actor).filter(|r| r.path == path);
    let (held, name) = copy_dir(repo, (dir, false), &path)?;
    let shown = held.shown.join(&name).display().to_string();
    // `discard`: the whole `node edit --discard` for this copy (its root,
    // actor, node and `--dir`), for a stale refusal's hint.
    let (bytes, preimage, discard) = match content {
        Some((bytes, expected)) => {
            let preimage = expected
                .map(str::to_owned)
                .or_else(|| record.as_ref().map(|r| r.preimage.clone()))
                .ok_or_else(|| {
                    GraphError::usage(
                        Code::UsageInvalidArguments,
                        "content to save needs the preimage it was based on",
                    )
                    .with_hint("pass the preimage `node edit` printed, or run `node edit` first")
                })?;
            (bytes.to_vec(), preimage, None)
        }
        None => {
            let r = record.as_ref().filter(|r| r.copy == shown);
            let copy = held.read(&name)?;
            // A retry of a save that already published (its copy and
            // record are gone, or only the copy after a crash between the
            // two): its receipt, never an error (Terra #11543). A record
            // for a copy somewhere else (another `--dir`) is another edit:
            // it's left alone, and this save is refused as "no copy" so the
            // caller finds it (Terra #11611). A graph kept as the
            // checkout's files has no receipts to replay.
            let other_copy = record.is_some() && r.is_none();
            if let Some(mode) = place.mode
                && !other_copy
                && (r.is_none() || copy.is_none())
                && let Some(commit) = earlier_save(mode, request_id, &node.id)?
            {
                // Read-only, like every replay: a record left here is
                // `node edit`'s to settle.
                return Ok(Saved {
                    commit: Some(commit),
                    written: false,
                });
            }
            // Nothing to act on: exit 3, as for any missing thing (e2e B16).
            // The hint's command runs as shown, from anywhere: this save's
            // graph and actor, the node, and the `--dir` it looked in, each
            // value attached so one starting with `-` stays a value (Terra
            // #15584, #15805).
            let word = mdkg_format::shell::hint_word;
            let again = format!(
                "{} --root={} --as={} node edit {}{}",
                BIN,
                // In ref mode the checkout, not the graph cache under
                // .git (e2e N1). `--dir` stays as given: an edit record
                // keeps the folder as typed, so a save retried with the
                // same `--dir` finds the copy (review of e1045284).
                word(
                    &if repo.mode.is_some() {
                        &repo.top
                    } else {
                        &repo.root
                    }
                    .to_string_lossy()
                ),
                word(actor),
                word(&node.id),
                dir.map(|d| format!(" --dir={}", word(&d.to_string_lossy())))
                    .unwrap_or_default()
            );
            let r = r.ok_or_else(|| {
                GraphError::not_found(
                    Code::UsageInvalidArguments,
                    format!(
                        "there's no copy of {} from your `node edit` to save",
                        node.id
                    ),
                )
                .with_hint(format!("run `{again}` first"))
            })?;
            let bytes = copy.ok_or_else(|| {
                GraphError::not_found(
                    Code::UsageInvalidArguments,
                    format!("the copy of {} is gone", node.id),
                )
                .with_hint(format!("run `{again}` again"))
            })?;
            (
                bytes,
                r.preimage.clone(),
                Some(format!("{again} --discard")),
            )
        }
    };
    let from_copy = discard.is_some();
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| GraphError::usage(Code::UsageInvalidArguments, "the node isn't UTF-8"))?;
    let parsed = mdkg_format::frontmatter::parse(text, &path)
        .map_err(|e| GraphError::from_format(&e, &repo.root))?;
    if parsed
        .frontmatter
        .get("id")
        .and_then(mdkg_format::frontmatter::Value::as_str)
        != Some(node.id.as_str())
    {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "the copy's id isn't the node's: an id never changes",
        ));
    }
    // A node claimed in the actor's running turn is saved in its next
    // turn, which starts fresh on it; the copy is kept.
    {
        let state = open_store(repo, fx)?.coordinator().map_err(store_error)?;
        crate::leases::turn::refuse_in_turn(&state, actor, &repo.leaf(&path)?, (fx.clock)())?;
    }
    let check_task = || {
        if parsed
            .frontmatter
            .get("type")
            .and_then(mdkg_format::Value::as_str)
            == Some("task")
            && (place.mode.is_some()
                || mdkg_graph::config::load(&repo.root)?.format
                    == mdkg_format::node::FormatVersion::V07)
        {
            mdkg_graph::validate::check_task_fields(
                &parsed.frontmatter,
                &parsed.body,
                text,
                &path,
            )?;
        }
        Ok(())
    };
    let Some(mode) = place.mode else {
        let lint = check_task();
        return save_checkout(
            repo,
            &place,
            actor,
            node,
            (held, name, shown),
            record,
            (bytes, preimage, lint),
            discard,
            env,
            fx,
        );
    };
    // A replay of a save already published takes no lease (R41).
    if let Some(commit) = earlier_save(mode, request_id, &node.id)? {
        return replayed(mode, request_id, node, commit, &bytes);
    }
    let mut store = open_store(repo, fx)?;
    repo.observe(&mut store, (fx.clock)())?;
    let taken = lease(
        repo,
        &mut store,
        actor,
        fx.session.as_deref(),
        node,
        (fx.clock)(),
    )?;
    let lease = taken.id.clone();
    let clock = fx.clock;
    // Published or refused under the lease, and whether the publish
    // committed it; [`settle_lease`] releases what's left (e2e N2, Terra
    // #16757).
    let result = (|| -> Result<(Saved, bool), GraphError> {
        let leaf = repo.leaf(&path)?;
        let digest = Digest::of_bytes(&bytes).to_string();
        let graph = mode.graph.name.clone();
        let wrote = prepare_record_publish(
            mode,
            &mut store,
            (request_id, "save", actor),
            |w, _| {
                // Judged at the session's base, under the lock.
                if graph_blob(mode, &path)?.as_deref() != Some(preimage.as_str()) {
                    return Err(stale(node, discard.as_deref(), &shown));
                }
                if mdkg_git::blob_id(&bytes, &preimage).as_deref() != Some(&preimage) {
                    check_task()?;
                }
                w.write(&path, &bytes)?;
                Ok((
                    Publish {
                        message: format!("save {}", node.id),
                        leases: vec![lease.clone()],
                        allowed: vec![leaf.clone()],
                        trailers: Vec::new(),
                    },
                    (),
                ))
            },
            |store, prepared| {
                // Publishing commits the lease, and committing a broader
                // claim would end it for everything under it: a lease this
                // command didn't take is never committed, so the save is
                // refused with nothing published (orchestrator, Terra
                // #16840).
                if let Some(scope) = &taken.broader {
                    return Err(broader_claim(&node.id, scope, from_copy));
                }
                let changes = Changes::from([(leaf.clone(), Some(digest.clone()))]);
                match store
                    .execute(&Command::Commit {
                        owner: actor.into(),
                        lease: mdkg_coord::LeaseId(lease.clone()),
                        changes,
                        source: Some(Source {
                            commit: prepared.commit.clone(),
                            branch: graph.clone(),
                        }),
                        now: clock(),
                        landed: false,
                    })
                    .map_err(store_error)?
                {
                    Outcome::Committed { .. } => Ok(()),
                    Outcome::Refused { error } => Err(refusal(&error)
                        .with_hint("the graph changed under your lease: re-read and retry")),
                    other => Err(GraphError::failure(
                        Code::CoordStoreFailed,
                        format!("unexpected outcome {other:?}"),
                    )),
                }
            },
            fx,
        )?;
        // Published by a save between the check above and the lock: a
        // replay all the same, touching no record or copy; a lease this
        // run took is released.
        let written = match wrote {
            Wrote::Already(w) => {
                return replayed(mode, request_id, node, w.receipt.commit, &bytes)
                    .map(|s| (s, false));
            }
            Wrote::Done(_, written) => written,
        };
        // The copy goes when it's what was saved, or still what mdkg wrote.
        // Best effort: the save is published, so a failure here keeps the copy
        // and still returns the receipt (Terra #11611).
        let unmodified = match (&record, held.read(&name).ok().flatten()) {
            (Some(r), Some(now)) => {
                r.copy == shown && blob_of(&mode.checkout, &now).is_ok_and(|b| b == r.written)
            }
            _ => false,
        };
        if from_copy || unmodified {
            held.remove(&name);
        }
        drop_record(&place, &node.id, actor);
        // Only a publish of this save commits its lease (`true`): an
        // unchanged copy writes nothing, so a lease this run took for it is
        // released.
        let commit = written.map(|w| w.receipt.commit);
        let committed = commit.is_some();
        Ok((
            Saved {
                commit,
                written: false,
            },
            committed,
        ))
    })();
    settle_lease(repo, &mut store, actor, &taken, result, env, fx)
}

/// A save under the actor's broader claim (`scope`), refused: committing
/// it would end that whole claim. `from_copy`: the save was of a copy.
fn broader_claim(node: &str, scope: &str, from_copy: bool) -> GraphError {
    GraphError::usage(
        Code::UsageInvalidArguments,
        format!(
            "{node} is covered by your claim on {scope}: publishing it would commit, and so \
             end, that whole claim"
        ),
    )
    .with_hint(format!(
        "{}: release {scope} (or let it end), then save again; or claim the node's file alone \
         instead of its folder",
        if from_copy {
            "your copy is kept"
        } else {
            "nothing was saved, so keep the content you passed"
        }
    ))
}

/// The save of `node` is stale: the graph changed it since the preimage.
/// `discard` is the whole `node edit --discard` of a copy save.
fn stale(node: &IndexNode, discard: Option<&str>, shown: &str) -> GraphError {
    graph_error(
        "graph.write_stale",
        format!("the graph changed {} since `node edit`", node.id),
    )
    // `--discard` overwrites the copy, so the edits are moved out of it
    // first (e2e UX).
    .with_hint(if let Some(discard) = discard {
        format!(
            "your copy {} is kept: move your edits out of it first, since `{discard}` replaces \
             it with the graph's version; then run that, re-apply them and save again",
            crate::shown::shown_path(shown)
        )
    } else {
        "re-read the node, merge your change into it, and save it with the new preimage".to_string()
    })
}

/// `node save` on a graph kept as the checkout's files. Under the node's
/// lease, the node's file is replaced in place when it still holds the
/// preimage, else refused as stale: a temporary file made exclusively in
/// the file's held folder, never through a link, synced, renamed over it,
/// and the folder synced ([`Dir::replace`]). The copy and record then go
/// as in ref mode. A file that already holds the content is a retry of the
/// save that wrote it: nothing is written, and it succeeds, as ref mode's
/// receipt does (its folder is synced again first). Once the node holds the
/// edit, the lease this run took, or the one `node edit` took for this
/// edit, is released, as a publish ends it in ref mode; a lease held before
/// either is kept. A release that fails is a
/// warning, never a failed save ([`settle_lease`]).
///
/// In the shared graph checkout (`.worktrees/graph`), a file left changed
/// would freeze every graph writer of the repository, so the save is
/// committed there too, under the graph writer's lock its dispatch holds:
/// one commit of the node's file on the graph branch, recorded as the
/// node lease's changeset, as a publish records it in ref mode (and, as
/// there, a broader claim is refused before anything is written). A commit
/// that fails before it's made puts the file back, so the checkout is
/// never left dirty; a made commit keeps the lease.
#[allow(clippy::too_many_arguments)]
fn save_checkout(
    repo: &Repo,
    place: &Place,
    actor: &str,
    node: &IndexNode,
    (held, name, shown): (Dir, String, String),
    record: Option<Record>,
    (bytes, preimage, lint): (Vec<u8>, String, Result<(), GraphError>),
    discard: Option<String>,
    env: &CallerEnv,
    fx: &mut Effects<'_>,
) -> Result<Saved, GraphError> {
    let (at, file) = node_dir(repo, &node.path)?;
    let shared = mdkg_session::install::worktree::is_graph_checkout(&repo.top)
        .map_err(mdkg_session::RunError::into_graph_error)?;
    let mut store = open_store(repo, fx)?;
    repo.observe(&mut store, (fx.clock)())?;
    let mut taken = lease(
        repo,
        &mut store,
        actor,
        fx.session.as_deref(),
        node,
        (fx.clock)(),
    )?;
    let (fault, clock) = (fx.fault, fx.clock);
    // A commit was made: its changeset holds the lease now, or the lease
    // stays to protect a commit the coordinator didn't record.
    let mut made = false;
    let result = (|| -> Result<(Saved, bool), GraphError> {
        if shared && let Some(scope) = &taken.broader {
            return Err(broader_claim(&node.id, scope, discard.is_some()));
        }
        // Judged under the lease and the graph's write lock (held from
        // dispatch for every graph write).
        let old = node_bytes(&at, &file, node)?;
        let current = blob_of(&place.checkout, &old)?;
        let new = blob_of(&place.checkout, &bytes)?;
        if current != preimage && current != new {
            return Err(stale(node, discard.as_deref(), &shown));
        }
        let written = current != new;
        let mut commit = None;
        if written {
            lint?;
            // The write path's temporary name, which `new` sweeps once a
            // crash leaves one behind.
            let tmp = || format!(".mdkg-write-{file}-{}.tmp", mdkg_format::Uuid7::now());
            // In the shared graph checkout, a write that fails after its
            // rename landed (the folder sync) puts the old bytes back too:
            // a changed file there would freeze every graph writer.
            let put_back = |e: GraphError| -> GraphError {
                let landed = node_bytes(&at, &file, node).map_or(true, |now| now != old);
                if !landed {
                    return e;
                }
                match at.replace(&file, &tmp(), &old, true, None) {
                    Ok(()) => e,
                    Err(restore) => GraphError::failure(
                        Code::IoWriteFailed,
                        format!(
                            "{}; putting {} back failed: {}",
                            e.diagnostic.message, node.path, restore.diagnostic.message
                        ),
                    ),
                }
            };
            // A crash from the rename to the commit would leave the file
            // changed in the shared graph checkout: the journal lets the
            // next graph writer put it back. It goes when the save ends.
            let _journal = if shared {
                let path = repo.root.join(&node.path);
                mdkg_session::install::worktree::journal_graph_write(
                    &repo.top,
                    &[mdkg_session::install::worktree::JournalChange {
                        path: &path,
                        old: Some(old.as_slice()),
                        new: Some(bytes.as_slice()),
                    }],
                )
                .map_err(mdkg_session::RunError::into_graph_error)?
            } else {
                None
            };
            at.replace(&file, &tmp(), &bytes, true, Some((STAGED, fault)))
                .map_err(|e| if shared { put_back(e) } else { e })?;
            if shared {
                let leaf = repo.leaf(&node.path)?;
                let recorded = fault(WRITTEN).map_err(|e| (e, false)).and_then(|()| {
                    commit_and_record(
                        repo,
                        &mut store,
                        actor,
                        &[(taken.id.clone(), leaf)],
                        &[],
                        &format!("save {}", node.id),
                        clock(),
                        None,
                        None,
                    )
                });
                match recorded {
                    Ok(r) => {
                        made = true;
                        commit = Some(r.commit);
                    }
                    Err((e, true)) => {
                        made = true;
                        return Err(e.with_hint(format!(
                            "the save is committed on the graph branch, but the coordinator \
                             didn't record it; your lease {} is kept so the commit stays \
                             protected: release it once the graph lands (`{} release {}`)",
                            taken.id, BIN, taken.id
                        )));
                    }
                    // Never left changed: the graph checkout would freeze
                    // every writer.
                    Err((e, false)) => return Err(put_back(e)),
                }
            }
        } else {
            // A retry may follow a run whose rename landed but whose folder
            // sync failed or never ran: synced here, before the copy and
            // record (the edit's only other trace) go.
            mdkg_format::fs::fsync_dir_fd(&at.fd).map_err(io)?;
        }
        // As in ref mode: the copy goes when it's what was saved, or still
        // what mdkg wrote; best effort, since the node is saved.
        let unmodified = match (&record, held.read(&name).ok().flatten()) {
            (Some(r), Some(now)) => {
                r.copy == shown && blob_of(&place.checkout, &now).is_ok_and(|b| b == r.written)
            }
            _ => false,
        };
        if discard.is_some() || unmodified {
            held.remove(&name);
        }
        drop_record(place, &node.id, actor);
        // The file now holds `new`: this save changed the node when that
        // isn't the preimage, written now or by the run this retries.
        Ok((Saved { commit, written }, new != preimage))
    })();
    // `node edit`'s lease ends once the node holds the edit, even when a
    // run that crashed after its rename wrote it; an unchanged node keeps
    // it, as in ref mode. A lease this run took is released either way,
    // unless a commit was made under it.
    let from_edit = record.as_ref().and_then(|r| r.lease.as_deref()) == Some(taken.id.as_str());
    if made {
        taken.fresh = false;
    } else if from_edit && matches!(&result, Ok((_, true))) {
        taken.fresh = true;
    }
    let result = result.map(|(saved, _)| (saved, false));
    settle_lease(repo, &mut store, actor, &taken, result, env, fx)
}

/// The fault step between a checkout node's
/// synced temporary file and its rename, so a test stops there as a crash
/// would.
const STAGED: &str = "node_staged";

/// The fault step between a save's rename in the shared graph checkout
/// and its commit, so a test fails the commit before it's made.
const WRITTEN: &str = "node_written";

/// The fault step between a checkout node's rename and its folder sync.
const RENAMED: &str = "node_renamed";

/// The most a node's content may hold, as a node file.
pub const MAX_CONTENT: usize = 16 * 1024 * 1024;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EditRequest {
    /// The node: an id, a legacy id, a unique prefix or a title.
    pub id: String,
    /// The folder to put the copy under, as given; else the worktree's
    /// `.mdkg-edit/`.
    #[serde(default)]
    pub dir: Option<String>,
    /// Start over from the graph's bytes, replacing an unsaved copy.
    #[serde(default)]
    pub discard: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SaveRequest {
    /// The node: an id, a legacy id, a unique prefix or a title.
    pub id: String,
    /// The folder `node edit` put the copy under, as given.
    #[serde(default)]
    pub dir: Option<String>,
    /// The node's new content, instead of the copy.
    #[serde(default)]
    pub content: Option<String>,
    /// With `content`: the graph blob it was based on (as `node edit`
    /// gave it); else the record of the actor's `node edit`.
    #[serde(default)]
    pub preimage: Option<String>,
    /// A retry passes the same id and gets the original receipt; one is
    /// minted otherwise.
    #[serde(default)]
    pub request_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct EditData {
    /// The node's id.
    pub node: String,
    /// Its graph path.
    pub path: String,
    /// The writable copy.
    pub copy: String,
    /// The graph blob the copy is based on; pass it to `node save --stdin
    /// --preimage`. Absent for a kept copy mdkg has no record of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preimage: Option<String>,
    /// An unsaved copy from an earlier `node edit` was kept.
    pub kept: bool,
    /// The node's lease.
    pub lease: String,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SaveData {
    /// The node's id.
    pub node: String,
    /// Its graph path.
    pub path: String,
    /// The request id; a retry with it returns this receipt.
    pub request_id: String,
    /// The published commit; absent when the content changed nothing, and
    /// on a graph kept as the checkout's files, except in its shared graph
    /// checkout, where the save is committed on the graph branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// On a graph kept as the checkout's files: the node's file was
    /// replaced (absent when the content changed nothing, and in ref mode).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub written: bool,
}

/// The `node.edit` operation, the registry's handler: the node's lease,
/// and a writable copy of its bytes outside `.git`. A linked host runs it
/// through its call ([`Call::run`] or [`Call::run_as`]), under the
/// registry's guard: admission, the actor check, the read-only switch and
/// the call's record attribution.
pub(crate) fn edit_op(call: &Call, req: &EditRequest) -> Report<EditData> {
    let mut notices = Vec::new();
    let result = (|| -> Result<Report<EditData>, GraphError> {
        let (lease, repo, actor) = begin(call, "node edit")?;
        let node = node_of(&repo, &req.id, &mut notices)?;
        let fault = |step: &str| call.fault(step);
        let clock = || lease.clock.now_ms;
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: lease.clock.lease_ttl_ms,
            requests: RequestIds::default(),
            clock: &clock,
            session: lease.env.session.clone(),
        };
        let edited = edit_node(
            &repo,
            &actor,
            &node,
            (req.dir.as_deref().map(Path::new), req.discard),
            &lease.env,
            &mut fx,
        );
        notices.append(&mut fx.notices);
        let edited = edited?;
        Ok(Report::ok(EditData {
            node: node.id.clone(),
            path: node.path.clone(),
            copy: edited.copy.display().to_string(),
            preimage: edited.preimage,
            kept: edited.kept,
            lease: edited.lease,
        }))
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report
}

/// The `node.save` operation, the registry's handler: the copy, or
/// `content`, published (or, on a graph kept as the checkout's files,
/// written) under the node's lease, run as [`edit_op`] is.
pub(crate) fn save_op(call: &Call, req: &SaveRequest) -> Report<SaveData> {
    let mut notices = Vec::new();
    let result = (|| -> Result<Report<SaveData>, GraphError> {
        if req.content.as_ref().is_some_and(|c| c.len() > MAX_CONTENT) {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "the node's content is over 16 MiB",
            ));
        }
        let (lease, repo, actor) = begin(call, "node save")?;
        // In the shared graph checkout the save is committed, under the
        // graph writer's lock from before the first graph read (the config
        // and the node) to the commit: the CLI's dispatch already holds
        // it, and this call takes it otherwise.
        let _writer = match repo.mode {
            None => mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
                .map_err(mdkg_session::RunError::into_graph_error)?,
            Some(_) => None,
        };
        let node = node_of(&repo, &req.id, &mut notices)?;
        let request = req
            .request_id
            .clone()
            .unwrap_or_else(|| mdkg_format::Uuid7::now().to_string());
        let fault = |step: &str| call.fault(step);
        let clock = || lease.clock.now_ms;
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: lease.clock.lease_ttl_ms,
            requests: RequestIds::default(),
            clock: &clock,
            session: lease.env.session.clone(),
        };
        let saved = save_node(
            &repo,
            &actor,
            &node,
            (&request, req.dir.as_deref().map(Path::new)),
            req.content
                .as_deref()
                .map(|c| (c.as_bytes(), req.preimage.as_deref())),
            &lease.env,
            &mut fx,
        );
        notices.append(&mut fx.notices);
        let saved = saved?;
        Ok(Report::ok(SaveData {
            node: node.id.clone(),
            path: node.path.clone(),
            request_id: request,
            commit: saved.commit,
            written: saved.written,
        }))
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report
}

/// The call's lease inputs, repository and actor, with no graph file read
/// yet; a read-only graph is refused before anything is read, locked or
/// written.
fn begin(call: &Call, command: &str) -> Result<(Inputs, Repo, String), GraphError> {
    if call.read_only() {
        return Err(GraphError::usage(
            Code::StoreReadOnly,
            format!("{command} takes the node's lease, and the graph is open read-only; nothing was written"),
        )
        .with_hint(format!("run {command} on a graph opened for writes")));
    }
    let lease = Inputs::of(call)?;
    if let Some(error) = &lease.local_store_failure {
        return Err(error.clone());
    }
    let repo = lease.repo(call.root())?;
    let actor = repo.actor(lease.actor.clone());
    Ok((lease, repo, actor))
}

/// The node `handle` names in the graph's config and index; the
/// resolution's notes go to `notices`.
fn node_of(
    repo: &Repo,
    handle: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<IndexNode, GraphError> {
    let config = mdkg_graph::config::load(&repo.root)?;
    let index = mdkg_graph::index::build(&repo.root, &config)?;
    let (node, notes) = crate::entries::env::noted_node(&index, handle, "id")?;
    notices.extend(notes);
    Ok(node.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `e` carries `code`: as its registered code, or named in its
    /// message while the registry lacks it ([`graph_error`]).
    fn has_code(e: &GraphError, code: &str) -> bool {
        e.diagnostic.code.as_str() == code || e.diagnostic.message.contains(code)
    }

    /// `f` with a test's write effects: the clock, the default lease
    /// length, and a store write failing at the step `fail`.
    fn with_fx<R>(fail: Option<&'static str>, f: impl FnOnce(&mut Effects<'_>) -> R) -> R {
        let fault = move |step: &str| {
            if Some(step) == fail {
                return Err(GraphError::failure(
                    Code::CoordStoreFailed,
                    "a store write failed (injected)",
                ));
            }
            Ok(())
        };
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: mdkg_coord_sqlite::DEFAULT_TTL_MS,
            requests: RequestIds::default(),
            clock: &mdkg_format::time::now_ms,
            session: None,
        };
        f(&mut fx)
    }

    fn edit(
        repo: &Repo,
        actor: &str,
        node: &IndexNode,
        dir: Option<&Path>,
        discard: bool,
    ) -> Result<Edited, GraphError> {
        with_fx(None, |fx| {
            edit_node(repo, actor, node, (dir, discard), &CallerEnv::default(), fx)
        })
    }

    fn save(
        repo: &Repo,
        actor: &str,
        node: &IndexNode,
        request_id: &str,
        fail: Option<&'static str>,
    ) -> Result<Saved, GraphError> {
        with_fx(fail, |fx| {
            save_node(
                repo,
                actor,
                node,
                (request_id, None),
                None,
                &CallerEnv::default(),
                fx,
            )
        })
    }

    fn node_for(repo: &Repo, handle: &str) -> Result<IndexNode, GraphError> {
        let config = mdkg_graph::config::load(&repo.root)?;
        let index = mdkg_graph::index::build(&repo.root, &config)?;
        Ok(crate::entries::env::noted_node(&index, handle, "id")?
            .0
            .clone())
    }

    fn store(repo: &Repo) -> Store {
        repo.store_with_ttl(mdkg_coord_sqlite::DEFAULT_TTL_MS)
            .expect("store")
    }

    /// Terra #16828: the actor in a recovery hint is one shell word; the
    /// hint's `--as=` keeps a leading `-` a value.
    fn tmp() -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mdkg-node-edit-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(&dir).expect("tmp");
        fs::canonicalize(&dir).expect("canonical")
    }

    /// Operations go through the held folder: a parent swapped for a link
    /// after it was opened doesn't redirect the write.
    #[test]
    fn a_parent_swapped_for_a_link_does_not_redirect_a_held_write() {
        let tmp = tmp();
        let elsewhere = tmp.join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("elsewhere");
        let held = Dir::open(&tmp).expect("open").child("a").expect("child");
        fs::rename(tmp.join("a"), tmp.join("a-moved")).expect("move");
        std::os::unix::fs::symlink(&elsewhere, tmp.join("a")).expect("swap");
        held.write("copy.md", b"notes").expect("write");
        assert_eq!(
            fs::read(tmp.join("a-moved/copy.md")).expect("held"),
            b"notes"
        );
        assert!(fs::read_dir(&elsewhere).expect("dir").next().is_none());
        // Reached again by path, the link is refused.
        let e = Dir::open(&tmp).expect("open").child("a").expect_err("link");
        assert!(has_code(&e, "graph.edit_path_unsafe"), "{e:?}");
        fs::remove_dir_all(&tmp).ok();
    }

    /// A copy that's a link is refused, never read or written through.
    #[test]
    fn a_linked_copy_is_refused() {
        let tmp = tmp();
        fs::write(tmp.join("target"), b"secret").expect("target");
        std::os::unix::fs::symlink(tmp.join("target"), tmp.join("copy.md")).expect("link");
        let held = Dir::open(&tmp).expect("open");
        assert!(held.read("copy.md").is_err());
        held.write("copy.md", b"mine")
            .expect("replaces the link itself");
        assert_eq!(fs::read(tmp.join("target")).expect("target"), b"secret");
        fs::remove_dir_all(&tmp).ok();
    }

    /// A temporary name that's already a link (planted where the write
    /// goes) is refused: nothing is written through it, and the file it
    /// would replace is as it was.
    #[test]
    fn a_temporary_name_that_is_a_link_is_never_written_through() {
        let tmp = tmp();
        fs::write(tmp.join("target"), b"secret").expect("target");
        fs::write(tmp.join("node.md"), b"old").expect("node");
        std::os::unix::fs::symlink(tmp.join("target"), tmp.join("t.tmp")).expect("link");
        let held = Dir::open(&tmp).expect("open");
        held.replace("node.md", "t.tmp", b"new", true, None)
            .expect_err("exclusive");
        assert_eq!(fs::read(tmp.join("target")).expect("target"), b"secret");
        assert_eq!(fs::read(tmp.join("node.md")).expect("node"), b"old");
        assert!(
            fs::symlink_metadata(tmp.join("t.tmp"))
                .expect("link")
                .is_symlink()
        );
        fs::remove_dir_all(&tmp).ok();
    }

    /// A replaced node file keeps its permissions; a new file is private,
    /// and so is a copy written over a read-only one (review of 695d25ad
    /// F3: the copy stays writable, as before).
    #[test]
    fn a_replaced_file_keeps_its_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tmp();
        fs::write(tmp.join("node.md"), b"old").expect("node");
        fs::set_permissions(tmp.join("node.md"), fs::Permissions::from_mode(0o644)).expect("mode");
        let held = Dir::open(&tmp).expect("open");
        held.replace("node.md", "t.tmp", b"new", true, None)
            .expect("replace");
        let mode = |n: &str| {
            fs::metadata(tmp.join(n))
                .expect("meta")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(fs::read(tmp.join("node.md")).expect("node"), b"new");
        assert_eq!(mode("node.md"), 0o644);
        held.write("fresh.md", b"x").expect("write");
        assert_eq!(mode("fresh.md"), 0o600);
        fs::set_permissions(tmp.join("fresh.md"), fs::Permissions::from_mode(0o444)).expect("ro");
        held.write("fresh.md", b"y").expect("write");
        assert_eq!(mode("fresh.md"), 0o600);
        assert!(!tmp.join("t.tmp").exists());
        fs::remove_dir_all(&tmp).ok();
    }

    /// A repository whose graph is the checkout's files, holding one task.
    struct Checkout(PathBuf);

    const TASK: &str = "task-01a18900-0000-7000-8000-0000000000c1";

    impl Checkout {
        fn new() -> Self {
            let c = Self(tmp());
            crate::test_git::init(&c.0, "trunk");
            c.git(&["config", "user.name", "Graph Test"]);
            c.git(&["config", "user.email", "graph@example.invalid"]);
            c.git(&["config", "mdkg.mainRef", "trunk"]);
            fs::create_dir_all(c.0.join(".mdkg/work")).expect("work");
            let config = json!({
                "schema_version": mdkg_graph::config::V07_SCHEMA_VERSION,
                "format_version": mdkg_graph::config::FORMAT_VERSION_07,
                "graph_id": "01a18900-0000-7000-8000-0000000000c0",
                "work": {"location": "git"},
            });
            fs::write(
                c.0.join(".mdkg/config.json"),
                serde_json::to_vec_pretty(&config).expect("json"),
            )
            .expect("config");
            fs::write(c.node(), c.body()).expect("node");
            c.git(&["add", "-A"]);
            c.git(&["commit", "-q", "-m", "graph"]);
            c
        }

        fn node(&self) -> PathBuf {
            self.0.join(format!(".mdkg/work/{TASK}.md"))
        }

        fn body(&self) -> String {
            format!(
                "---\nid: {TASK}\ntype: task\ntitle: A\nstatus: todo\ncreated: \
                 2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n\
                 # Requirements\n- R1: The editor shall save the requested revision.\n\
                 # Out of scope\nOther nodes.\n# Done when\nThe saved revision matches the copy.\n"
            )
        }

        fn git(&self, args: &[&str]) {
            let mut cmd = std::process::Command::new("git");
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("GIT_") {
                    cmd.env_remove(key);
                }
            }
            let out = cmd
                .current_dir(&self.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}");
        }

        fn active_leases(&self, repo: &Repo, actor: &str) -> usize {
            let state = store(repo).coordinator().expect("state");
            state
                .leases()
                .filter(|l| l.owner == actor && l.status == mdkg_coord::lease::Status::Active)
                .count()
        }
    }

    impl Drop for Checkout {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    /// R3: on a checkout graph, a release that fails after the node is
    /// written leaves the save a success (the warning names the lease); the
    /// file holds the new content and the lease is still there to release.
    #[test]
    fn a_failed_release_after_a_checkout_save_is_not_a_failed_save() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        assert!(repo.mode.is_none(), "a checkout graph");
        let task = node_for(&repo, TASK).expect("node");
        let edited = edit(&repo, "tester", &task, None, false).expect("edit");
        assert!(!edited.kept);
        assert_eq!(c.active_leases(&repo, "tester"), 1);
        let new = format!("{}\nNotes.\n", c.body());
        fs::write(&edited.copy, &new).expect("copy");
        let saved = save(&repo, "tester", &task, "r-1", Some(RELEASE)).expect("saved");
        assert!(saved.written && saved.commit.is_none(), "{saved:?}");
        assert_eq!(fs::read_to_string(c.node()).expect("node"), new);
        assert_eq!(c.active_leases(&repo, "tester"), 1, "the release failed");
        // Released by hand, as the warning says; then a release that works
        // ends the lease the next `node edit` takes.
        let mut held = store(&repo);
        release(
            &mut held,
            "tester",
            &edited.lease,
            mdkg_format::time::now_ms(),
            &|_| Ok(()),
        )
        .expect("release");
        drop(held);
        let edited = edit(&repo, "tester", &task, None, false).expect("edit");
        fs::write(&edited.copy, format!("{new}More.\n")).expect("copy");
        save(&repo, "tester", &task, "r-2", None).expect("saved");
        assert_eq!(c.active_leases(&repo, "tester"), 0);
    }

    /// e2e N2: a local work node (kept under `.git/mdkg/work`, off the
    /// graph) is refused by node edit and node save before any lease,
    /// naming its file. (Moved from the CLI's ref-mode tests.)
    #[test]
    fn local_work_is_refused_before_any_lease() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let mut task = node_for(&repo, TASK).expect("node");
        task.path =
            c.0.join(".git/mdkg/work/root/task-local.md")
                .display()
                .to_string();
        let e = edit(&repo, "tester", &task, None, false).expect_err("local");
        assert!(e.diagnostic.message.contains("local work"), "{e:?}");
        let hint = e.diagnostic.hint.as_deref().expect("hint");
        assert!(hint.contains(&task.path), "{hint}");
        let e = save(&repo, "tester", &task, "save-l", None).expect_err("local");
        assert!(e.diagnostic.message.contains("local work"), "{e:?}");
        assert_eq!(c.active_leases(&repo, "tester"), 0);
    }

    /// Terra #16757: a release that fails after a refused save is named in
    /// the refusal's hint, with the lease to release by hand; Terra #16828:
    /// an actor with a space is one quoted shell word there. (Moved from
    /// the CLI's ref-mode tests: the settle is the same in both modes.)
    #[test]
    fn a_failed_release_is_named_in_the_refusal() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let (stale, mine) = ("0".repeat(40), format!("{}\nMine.\n", c.body()));
        for (actor, word) in [("other", "--as=other`"), ("Pat Work", "--as='Pat Work'`")] {
            let e = with_fx(Some(RELEASE), |fx| {
                let content = Some((mine.as_bytes(), Some(stale.as_str())));
                let env = CallerEnv::default();
                save_node(&repo, actor, &task, ("save-f", None), content, &env, fx)
            })
            .expect_err("stale");
            assert!(has_code(&e, "graph.write_stale"), "{e:?}");
            let hint = e.diagnostic.hint.as_deref().expect("hint");
            assert!(hint.contains("may still be held"), "{hint}");
            assert!(hint.contains("release lease-"), "{hint}");
            assert!(hint.contains(word), "{hint}");
            assert_eq!(c.active_leases(&repo, actor), 1, "the release failed");
            // Released by hand, as the hint says, for the next actor.
            let held = store(&repo)
                .coordinator()
                .expect("state")
                .leases()
                .find(|l| l.owner == actor && l.status == mdkg_coord::lease::Status::Active)
                .expect("lease")
                .id
                .to_string();
            release(
                &mut store(&repo),
                actor,
                &held,
                mdkg_format::time::now_ms(),
                &|_| Ok(()),
            )
            .expect("release");
        }
        assert_eq!(fs::read_to_string(c.node()).expect("node"), c.body());
    }

    /// A node file swapped for a link after the graph read it is refused
    /// by both commands (`graph.edit_path_unsafe`), never read or written
    /// through, and leaves no lease.
    #[test]
    fn a_checkout_node_file_that_became_a_link_is_refused() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let edited = edit(&repo, "tester", &task, None, false).expect("edit");
        fs::write(&edited.copy, format!("{}\nMine.\n", c.body())).expect("copy");
        let mut held = store(&repo);
        release(
            &mut held,
            "tester",
            &edited.lease,
            mdkg_format::time::now_ms(),
            &|_| Ok(()),
        )
        .expect("release");
        drop(held);
        let outside = c.0.join("outside.md");
        fs::write(&outside, c.body()).expect("outside");
        fs::remove_file(c.node()).expect("rm");
        std::os::unix::fs::symlink(&outside, c.node()).expect("link");
        let e = save(&repo, "tester", &task, "l-1", None).expect_err("link");
        assert!(has_code(&e, "graph.edit_path_unsafe"), "{e:?}");
        let e = edit(&repo, "tester", &task, None, true).expect_err("link");
        assert!(has_code(&e, "graph.edit_path_unsafe"), "{e:?}");
        assert_eq!(fs::read_to_string(&outside).expect("outside"), c.body());
        assert!(fs::symlink_metadata(c.node()).expect("link").is_symlink());
        assert!(edited.copy.exists(), "the copy is kept");
        assert_eq!(c.active_leases(&repo, "tester"), 0);
    }

    /// Review of 695d25ad F2: a save that crashed after its rename (the
    /// node holds the edit, the copy and record are still there) is
    /// finished by its retry, which writes nothing, removes the copy and
    /// record, and ends the lease `node edit` took.
    #[test]
    fn a_retry_after_a_crash_past_the_rename_ends_the_edit_s_lease() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let edited = edit(&repo, "tester", &task, None, false).expect("edit");
        let new = format!("{}\nLanded.\n", c.body());
        fs::write(&edited.copy, &new).expect("copy");
        // As the crashed run left it: renamed into place, nothing else.
        fs::write(c.node(), &new).expect("landed");
        let saved = save(&repo, "tester", &task, "c-1", None).expect("retry");
        assert!(!saved.written, "{saved:?}");
        assert_eq!(fs::read_to_string(c.node()).expect("node"), new);
        assert!(!edited.copy.exists(), "the copy goes");
        assert!(load_record(&place(&repo).expect("place"), TASK, "tester").is_none());
        assert_eq!(c.active_leases(&repo, "tester"), 0, "the edit's lease ends");
        // Unchanged content keeps the edit's lease, as in ref mode.
        let edited = edit(&repo, "tester", &task, None, false).expect("edit");
        save(&repo, "tester", &task, "c-2", None).expect("unchanged");
        assert!(!edited.copy.exists());
        assert_eq!(c.active_leases(&repo, "tester"), 1, "kept");
    }

    fn call_on(root: &Path, options: crate::OpenOptions) -> Call {
        let kernel = crate::Kernel::new(crate::Options::default());
        let graph = kernel.open(root, options).expect("open");
        graph
            .call(crate::Caller {
                actor: Some("tester".into()),
                ..crate::Caller::this_process()
            })
            .expect("call")
    }

    /// `node edit` in its typed form ([`Call::run_as`] on the
    /// registry's handler), as a linked host runs it.
    fn typed_edit(call: &Call, req: EditRequest) -> Report<EditData> {
        let op = crate::registry::find("node.edit").expect("op");
        call.run_as(op.name, req)
    }

    /// `node save` in its typed form, as [`typed_edit`] runs.
    fn typed_save(call: &Call, req: SaveRequest) -> Report<SaveData> {
        let op = crate::registry::find("node.save").expect("op");
        call.run_as(op.name, req)
    }

    /// The registry's JSON run (what a JSON host reaches) and the typed
    /// form (what the CLI and a linked host run) edit and save alike: the
    /// same copy, preimage and lease, the same node file after the save,
    /// and the edit's lease ended by it.
    #[test]
    fn the_registry_run_and_the_public_functions_edit_and_save_alike() {
        let (json, typed) = (Checkout::new(), Checkout::new());
        let (json_call, typed_call) = (
            call_on(&json.0, crate::OpenOptions::default()),
            call_on(&typed.0, crate::OpenOptions::default()),
        );
        let run = |name: &str, body: Value| {
            let op = crate::registry::find(name).expect("op");
            assert!(op.handler.is_some(), "{name} has its handler");
            let report = json_call.run(op.name, &crate::Request { op: op.name, body });
            assert_eq!(report.failure, None, "{name}: {:?}", report.diagnostics);
            report.data.expect("data")
        };
        let by_json = run("node.edit", json!({ "id": TASK }));
        let by_typed = typed_edit(
            &typed_call,
            EditRequest {
                id: TASK.into(),
                dir: None,
                discard: false,
            },
        );
        assert_eq!(by_typed.failure, None, "{:?}", by_typed.diagnostics);
        let by_typed = serde_json::to_value(by_typed.data.expect("data")).expect("json");
        for key in ["node", "path", "preimage", "kept", "lease"] {
            assert_eq!(by_json[key], by_typed[key], "{key}");
        }
        let new = format!("{}\nNotes.\n", json.body());
        for (c, copy) in [(&json, &by_json["copy"]), (&typed, &by_typed["copy"])] {
            let copy = PathBuf::from(copy.as_str().expect("copy"));
            assert!(copy.starts_with(c.0.join(EDIT_DIR)), "{copy:?}");
            assert_eq!(fs::read_to_string(&copy).expect("copy"), c.body());
            fs::write(&copy, &new).expect("edited");
        }
        let by_json = run("node.save", json!({ "id": TASK, "request_id": "s-1" }));
        let by_typed = typed_save(
            &typed_call,
            SaveRequest {
                id: TASK.into(),
                dir: None,
                content: None,
                preimage: None,
                request_id: Some("s-1".into()),
            },
        );
        assert_eq!(by_typed.failure, None, "{:?}", by_typed.diagnostics);
        let by_typed = serde_json::to_value(by_typed.data.expect("data")).expect("json");
        assert_eq!(by_json, by_typed);
        assert_eq!(by_json["written"], true);
        for c in [&json, &typed] {
            assert_eq!(fs::read_to_string(c.node()).expect("node"), new);
            let repo = Repo::open(&c.0, None, None).expect("repo");
            assert_eq!(c.active_leases(&repo, "tester"), 0, "the edit's lease ends");
        }
        assert_eq!(by_json["request_id"], "s-1");
        // Content over a node file's cap is refused before anything is read.
        let refused = typed_save(
            &typed_call,
            SaveRequest {
                id: TASK.into(),
                dir: None,
                content: Some("x".repeat(MAX_CONTENT + 1)),
                preimage: Some("0".repeat(40)),
                request_id: None,
            },
        );
        assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);
        assert_eq!(fs::read_to_string(typed.node()).expect("node"), new);
    }

    /// A read-only graph refuses both before anything is read, locked or
    /// written, through the registry's run and the typed form: no
    /// copy, no record, no lease, the node and the store as they were.
    #[test]
    fn a_read_only_graph_refuses_node_edit_and_save() {
        let c = Checkout::new();
        let store = c.0.join(".git/mdkg/coord.sqlite");
        fs::create_dir_all(store.parent().expect("parent")).expect("dir");
        drop(Store::open(&store, 1000).expect("store"));
        // A held store, as a running service holds it: a read-only open
        // refuses a store nothing holds.
        let live = rusqlite::Connection::open(&store).expect("held");
        live.query_row("PRAGMA schema_version", [], |_| Ok(()))
            .expect("read");
        let bytes = fs::read(&store).expect("bytes");
        let call = call_on(&c.0, crate::OpenOptions::default().read_only(true));
        let edit_op = crate::registry::find("node.edit").expect("op");
        let save_op = crate::registry::find("node.save").expect("op");
        let reports = [
            call.run(
                edit_op.name,
                &crate::Request {
                    op: edit_op.name,
                    body: json!({ "id": TASK }),
                },
            )
            .diagnostics,
            call.run(
                save_op.name,
                &crate::Request {
                    op: save_op.name,
                    body: json!({ "id": TASK, "content": c.body(), "preimage": "0" }),
                },
            )
            .diagnostics,
            typed_edit(
                &call,
                EditRequest {
                    id: TASK.into(),
                    dir: None,
                    discard: false,
                },
            )
            .diagnostics,
            typed_save(
                &call,
                SaveRequest {
                    id: TASK.into(),
                    dir: None,
                    content: None,
                    preimage: None,
                    request_id: None,
                },
            )
            .diagnostics,
        ];
        for report in &reports {
            assert_eq!(report[0].code, Code::StoreReadOnly, "{report:?}");
        }
        assert!(!c.0.join(EDIT_DIR).exists(), "no copy");
        assert!(!c.0.join(".git/mdkg/graph/edits").exists(), "no record");
        assert_eq!(fs::read_to_string(c.node()).expect("node"), c.body());
        assert_eq!(
            fs::read(&store).expect("bytes"),
            bytes,
            "the store as it was"
        );
        drop(live);
    }

    /// A lease held before `node edit` (the actor's own claim) is never
    /// released by a checkout save; a stale save keeps the edit's lease
    /// and its copy.
    #[test]
    fn a_checkout_save_keeps_a_lease_held_before_and_on_a_stale_refusal() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let edited = edit(&repo, "tester", &task, None, false).expect("edit");
        fs::write(&edited.copy, format!("{}\nMine.\n", c.body())).expect("copy");
        // Someone changes the file under the edit.
        fs::write(c.node(), format!("{}\nTheirs.\n", c.body())).expect("theirs");
        let e = save(&repo, "tester", &task, "s-1", None).expect_err("stale");
        assert!(has_code(&e, "graph.write_stale"), "{e:?}");
        assert!(edited.copy.exists(), "the copy is kept");
        assert_eq!(
            c.active_leases(&repo, "tester"),
            1,
            "the edit's lease stays"
        );
        // Start over: the lease is now one this edit didn't take.
        let again = edit(&repo, "tester", &task, None, true).expect("discard");
        assert!(again.lease == edited.lease);
        fs::write(&again.copy, format!("{}\nTheirs.\nMine.\n", c.body())).expect("copy");
        save(&repo, "tester", &task, "s-2", None).expect("saved");
        assert_eq!(
            c.active_leases(&repo, "tester"),
            0,
            "the first edit took it"
        );
        // A claim made first is kept.
        let mut held = store(&repo);
        repo.observe(&mut held, mdkg_format::time::now_ms())
            .expect("observe");
        let taken = lease(
            &repo,
            &mut held,
            "tester",
            None,
            &task,
            mdkg_format::time::now_ms(),
        )
        .expect("claim");
        assert!(taken.fresh);
        drop(held);
        let edited = edit(&repo, "tester", &task, None, false).expect("edit");
        assert_eq!(edited.lease, taken.id);
        fs::write(&edited.copy, format!("{}\nThird.\n", c.body())).expect("copy");
        save(&repo, "tester", &task, "s-3", None).expect("saved");
        assert_eq!(c.active_leases(&repo, "tester"), 1, "the claim stays");
    }

    /// `node save` under `dir`, as [`save`] runs without one.
    fn save_in(
        repo: &Repo,
        node: &IndexNode,
        request_id: &str,
        dir: &Path,
    ) -> Result<Saved, GraphError> {
        with_fx(None, |fx| {
            save_node(
                repo,
                "tester",
                node,
                (request_id, Some(dir)),
                None,
                &CallerEnv::default(),
                fx,
            )
        })
    }

    /// S10 R1: a missing `--dir` inside the checkout is made, folder by
    /// folder, and the copy goes there; a save with the same `--dir`
    /// finds it and writes the node.
    #[test]
    fn a_missing_dir_inside_the_checkout_is_made() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let dir = c.0.join("notes/edits");
        assert!(!c.0.join("notes").exists());
        let edited = edit(&repo, "tester", &task, Some(&dir), false).expect("edit");
        assert!(edited.copy.starts_with(&dir), "{:?}", edited.copy);
        assert_eq!(fs::read_to_string(&edited.copy).expect("copy"), c.body());
        let new = format!("{}\nMade.\n", c.body());
        fs::write(&edited.copy, &new).expect("edited");
        let saved = save_in(&repo, &task, "d-1", &dir).expect("save");
        assert!(saved.written);
        assert_eq!(fs::read_to_string(c.node()).expect("node"), new);
        assert_eq!(c.active_leases(&repo, "tester"), 0);
    }

    /// S10 R1 and N1: a missing `--dir` outside the checkout, or one
    /// that `..` takes out of it, is refused (exit 3) with a hint naming
    /// the command that makes it, before any lease: nothing is made.
    #[test]
    fn a_missing_dir_outside_the_checkout_is_refused_with_a_hint() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let outside = tmp();
        let dir = outside.join("edits");
        let e = edit(&repo, "tester", &task, Some(&dir), false).expect_err("refused");
        assert_eq!(e.exit_code(), 3, "{dir:?}: {e:?}");
        assert!(e.diagnostic.message.contains("doesn't exist"), "{e:?}");
        let hint = e.diagnostic.hint.as_deref().expect("hint");
        assert!(
            hint.contains(&format!("`mkdir -p {}`", dir.display())),
            "{hint}"
        );
        assert!(hint.contains("leave out `--dir`"), "{hint}");
        assert!(fs::read_dir(&outside).expect("dir").next().is_none());
        assert_eq!(c.active_leases(&repo, "tester"), 0);
        fs::remove_dir_all(&outside).ok();
    }

    /// S10 review F2 and F4: a `--dir` under `.git` or `.mdkg` (any case),
    /// existing or not, or the checkout itself, is refused for edit and
    /// save before any lease, with a hint naming a permitted folder;
    /// nothing is made or written there.
    #[test]
    fn a_dir_under_git_or_mdkg_is_refused_existing_or_not() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        fs::create_dir_all(c.0.join(".git/x")).expect("git x");
        fs::create_dir_all(c.0.join(".mdkg/x")).expect("mdkg x");
        fs::create_dir_all(c.0.join("ok/.git")).expect("nested");
        let cases = [
            c.0.join(".git/x"),
            c.0.join(".mdkg/x"),
            c.0.join(".git/edits"),
            c.0.join(".GIT/edits"),
            c.0.join(".mdkg/edits"),
            c.0.join("ok/.git"),
            c.0.clone(),
        ];
        for dir in &cases {
            let e = edit(&repo, "tester", &task, Some(dir), false).expect_err("refused");
            assert_eq!(
                e.diagnostic.code,
                Code::UsageInvalidArguments,
                "{dir:?}: {e:?}"
            );
            let hint = e.diagnostic.hint.as_deref().expect("hint");
            assert!(hint.contains("leave out `--dir`"), "{hint}");
            assert!(!hint.contains("mkdir"), "{hint}");
            save_in(&repo, &task, "p-1", dir).expect_err("save refused");
        }
        for made in [
            ".git/x/.mdkg",
            ".mdkg/x/.mdkg",
            ".git/edits",
            ".mdkg/edits",
            "sub",
        ] {
            assert!(!c.0.join(made).exists(), "{made}");
        }
        assert_eq!(fs::read_to_string(c.node()).expect("node"), c.body());
        assert_eq!(c.active_leases(&repo, "tester"), 0);
    }

    /// S10 review F3: a `--dir` whose copy would be the live node's file
    /// (the graph root, reached however) is refused, so `--discard` then
    /// save can never record the node as its copy and unlink it.
    #[test]
    fn a_dir_that_makes_the_copy_the_node_itself_is_refused() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let outside = tmp();
        let up = outside.join("up");
        std::os::unix::fs::symlink(c.0.parent().expect("parent"), &up).expect("up");
        // Through an outside link to the checkout's parent: by its real
        // path, the checkout itself.
        let alias = up.join(c.0.file_name().expect("name"));
        for dir in [c.0.clone(), alias] {
            let e = edit(&repo, "tester", &task, Some(&dir), true).expect_err("refused");
            assert_eq!(
                e.diagnostic.code,
                Code::UsageInvalidArguments,
                "{dir:?}: {e:?}"
            );
            let hint = e.diagnostic.hint.as_deref().expect("hint");
            assert!(hint.contains("leave out `--dir`"), "{hint}");
            save_in(&repo, &task, "f3", &dir).expect_err("save refused");
            assert_eq!(
                fs::read_to_string(c.node()).expect("node"),
                c.body(),
                "{dir:?}"
            );
        }
        assert_eq!(c.active_leases(&repo, "tester"), 0);
        fs::remove_dir_all(&outside).ok();
    }

    /// S10 review F2: an existing `--dir` reached through a linked folder
    /// in the checkout is refused, never opened through the link, and a
    /// missing one behind a link or a file is refused naming what's in
    /// the way; nothing is made through the link.
    #[test]
    fn a_missing_dir_behind_a_link_or_a_file_is_refused() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let outside = tmp();
        fs::create_dir_all(outside.join("there")).expect("there");
        std::os::unix::fs::symlink(&outside, c.0.join("link")).expect("link");
        fs::write(c.0.join("file"), b"plain").expect("file");
        for (dir, what) in [
            (c.0.join("link/edits"), "is a link"),
            (c.0.join("link/there"), "is a link"),
            (c.0.join("file/edits"), "is a file"),
        ] {
            let e = edit(&repo, "tester", &task, Some(&dir), false).expect_err("refused");
            assert!(has_code(&e, "graph.edit_path_unsafe"), "{dir:?}: {e:?}");
            assert!(e.diagnostic.message.contains(what), "{e:?}");
            let hint = e.diagnostic.hint.as_deref().expect("hint");
            assert!(hint.contains("aside"), "{hint}");
        }
        assert!(!outside.join("edits").exists());
        assert!(
            fs::read_dir(outside.join("there"))
                .expect("dir")
                .next()
                .is_none()
        );
        assert_eq!(fs::read(c.0.join("file")).expect("file"), b"plain");
        assert_eq!(c.active_leases(&repo, "tester"), 0);
        fs::remove_dir_all(&outside).ok();
    }

    /// S10 F1's ruling: an existing folder outside the checkout keeps
    /// working for edit and save, as before.
    #[test]
    fn an_existing_dir_outside_the_checkout_still_works() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let outside = tmp();
        let edited = edit(&repo, "tester", &task, Some(&outside), false).expect("edit");
        assert!(edited.copy.starts_with(&outside), "{:?}", edited.copy);
        let new = format!("{}\nOutside.\n", c.body());
        fs::write(&edited.copy, &new).expect("edited");
        save_in(&repo, &task, "o-1", &outside).expect("save");
        assert_eq!(fs::read_to_string(c.node()).expect("node"), new);
        fs::remove_dir_all(&outside).ok();
    }

    /// S10 review F5: a `--dir` with `..` is refused outright, for edit
    /// and save, so the path walked is the path reported; nothing is made.
    #[test]
    fn a_dir_with_dot_dot_is_refused() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        fs::create_dir_all(c.0.join("notes")).expect("notes");
        for dir in [c.0.join("missing/../notes"), c.0.join("notes/../notes")] {
            let e = edit(&repo, "tester", &task, Some(&dir), false).expect_err("refused");
            assert_eq!(e.diagnostic.code, Code::UsageInvalidArguments, "{e:?}");
            assert!(e.diagnostic.message.contains("`..`"), "{e:?}");
            let hint = e.diagnostic.hint.as_deref().expect("hint");
            assert!(hint.contains("without `..`"), "{hint}");
            save_in(&repo, &task, "dd", &dir).expect_err("save refused");
        }
        assert!(!c.0.join("missing").exists());
        assert!(
            fs::read_dir(c.0.join("notes"))
                .expect("dir")
                .next()
                .is_none()
        );
        assert_eq!(c.active_leases(&repo, "tester"), 0);
    }

    /// S10 review F2: an existing outside folder whose link leads back
    /// into the checkout's `.git` or `.mdkg` is refused by its real path,
    /// never written there; one leading to a plain checkout folder is
    /// walked there and works.
    #[test]
    fn an_outside_link_into_git_or_mdkg_is_refused() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let outside = tmp();
        fs::create_dir_all(c.0.join(".git/x")).expect("git x");
        fs::create_dir_all(c.0.join(".mdkg/x")).expect("mdkg x");
        fs::create_dir_all(c.0.join("plain/x")).expect("plain x");
        std::os::unix::fs::symlink(c.0.join(".git"), outside.join("g")).expect("g");
        std::os::unix::fs::symlink(c.0.join(".mdkg"), outside.join("m")).expect("m");
        std::os::unix::fs::symlink(c.0.join("plain"), outside.join("p")).expect("p");
        for dir in [outside.join("g/x"), outside.join("m/x")] {
            let e = edit(&repo, "tester", &task, Some(&dir), false).expect_err("refused");
            assert_eq!(
                e.diagnostic.code,
                Code::UsageInvalidArguments,
                "{dir:?}: {e:?}"
            );
            save_in(&repo, &task, "g", &dir).expect_err("save refused");
        }
        assert!(!c.0.join(".git/x/.mdkg").exists());
        assert!(!c.0.join(".mdkg/x/.mdkg").exists());
        assert_eq!(c.active_leases(&repo, "tester"), 0);
        let dir = outside.join("p/x");
        let edited = edit(&repo, "tester", &task, Some(&dir), false).expect("edit");
        assert!(c.0.join("plain/x").join(&task.path).is_file());
        // Recorded and reported by its real path (S10 advisory A3).
        assert!(
            edited.copy.starts_with(c.0.join("plain/x")),
            "{:?}",
            edited.copy
        );
        fs::remove_dir_all(&outside).ok();
    }

    /// S10 review F3: the default `.mdkg-edit/` is checked too: a graph
    /// kept as files rooted there would have its copy be its live node,
    /// so edit (with `--discard`) and save are refused and the node stays.
    #[test]
    fn a_default_copy_that_is_the_node_itself_is_refused() {
        let c = Checkout::new();
        let nested = c.0.join(EDIT_DIR);
        fs::create_dir_all(&nested).expect("nested");
        let copy = |from: &Path, to: &Path| {
            fs::create_dir_all(to.parent().expect("parent")).expect("dir");
            fs::copy(from, to).expect("copy");
        };
        copy(
            &c.0.join(".mdkg/config.json"),
            &nested.join(".mdkg/config.json"),
        );
        copy(&c.node(), &nested.join(format!(".mdkg/work/{TASK}.md")));
        c.git(&["add", "-f", EDIT_DIR]);
        c.git(&["commit", "-q", "-m", "nested"]);
        let repo = Repo::open(&nested, None, None).expect("repo");
        assert_eq!(repo.root, nested);
        let task = node_for(&repo, TASK).expect("node");
        let live = nested.join(&task.path);
        let e = edit(&repo, "tester", &task, None, true).expect_err("refused");
        assert_eq!(e.diagnostic.code, Code::UsageInvalidArguments, "{e:?}");
        assert!(e.diagnostic.message.contains("node's own file"), "{e:?}");
        save(&repo, "tester", &task, "n-1", None).expect_err("save refused");
        // The same folder named by `--dir` is refused the same way.
        let e = edit(&repo, "tester", &task, Some(&nested), true).expect_err("refused");
        assert!(e.diagnostic.message.contains("node's own file"), "{e:?}");
        save_in(&repo, &task, "n-2", &nested).expect_err("save refused");
        assert_eq!(fs::read_to_string(&live).expect("live"), c.body());
        assert_eq!(c.active_leases(&repo, "tester"), 0);
    }

    /// S10 advisory A1 and A2: from a linked worktree, the main
    /// worktree's top, its `.git` (the common git folder, outside this
    /// worktree) and a git folder under it are refused for edit
    /// (`--discard` too) and save before any lease; the sibling's live node
    /// keeps its bytes and no copy folder appears.
    #[test]
    fn a_sibling_worktree_and_the_common_git_folder_are_refused() {
        let c = Checkout::new();
        let linked = tmp().join("linked");
        c.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &linked.to_string_lossy(),
        ]);
        let repo = Repo::open(&linked, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let mine = format!("{}\nUncommitted.\n", c.body());
        fs::write(c.node(), &mine).expect("sibling edit");
        let admin = fs::read_dir(c.0.join(".git/worktrees"))
            .expect("worktrees")
            .next()
            .expect("one")
            .expect("entry")
            .path();
        fs::create_dir_all(c.0.join(".git/x")).expect("git x");
        fs::create_dir_all(c.0.join(".mdkg/x")).expect("mdkg x");
        let before = fs::read_dir(c.0.join(".git")).expect("git").count();
        for dir in [
            c.0.clone(),
            c.0.join(".git"),
            c.0.join(".git/x"),
            admin.clone(),
            c.0.join(".mdkg/x"),
        ] {
            for discard in [false, true] {
                let e = edit(&repo, "tester", &task, Some(&dir), discard).expect_err("refused");
                assert_eq!(
                    e.diagnostic.code,
                    Code::UsageInvalidArguments,
                    "{dir:?}: {e:?}"
                );
                let hint = e.diagnostic.hint.as_deref().expect("hint");
                assert!(hint.contains("leave out `--dir`"), "{hint}");
            }
            save_in(&repo, &task, "w-1", &dir).expect_err("save refused");
        }
        assert_eq!(fs::read_to_string(c.node()).expect("sibling"), mine);
        assert_eq!(fs::read_dir(c.0.join(".git")).expect("git").count(), before);
        for made in [".git/x/.mdkg", ".mdkg/x/.mdkg", ".git/.mdkg"] {
            assert!(!c.0.join(made).exists(), "{made}");
        }
        assert!(!admin.join(".mdkg").exists());
        assert_eq!(c.active_leases(&repo, "tester"), 0);
        // This worktree's own default copy still works.
        edit(&repo, "tester", &task, None, false).expect("default edit");
        fs::remove_dir_all(linked.parent().expect("parent")).ok();
    }

    /// S10 advisory A1: with the graph rooted in a subfolder, `--dir`
    /// naming a sibling worktree's graph root would make the copy the
    /// sibling's live node; it's refused by device and inode, for edit
    /// with `--discard` and for save, and the sibling's bytes survive.
    #[test]
    fn a_sibling_worktree_s_node_folder_is_never_the_copy() {
        let c = Checkout::new();
        let sub = c.0.join("sub");
        let copy = |from: &Path, to: &Path| {
            fs::create_dir_all(to.parent().expect("parent")).expect("dir");
            fs::copy(from, to).expect("copy");
        };
        copy(
            &c.0.join(".mdkg/config.json"),
            &sub.join(".mdkg/config.json"),
        );
        copy(&c.node(), &sub.join(format!(".mdkg/work/{TASK}.md")));
        c.git(&["add", "-A"]);
        c.git(&["commit", "-q", "-m", "sub graph"]);
        let linked = tmp().join("linked");
        c.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            &linked.to_string_lossy(),
        ]);
        let repo = Repo::open(&linked.join("sub"), None, None).expect("repo");
        assert_eq!(repo.root, linked.join("sub"));
        let task = node_for(&repo, TASK).expect("node");
        let live = sub.join(&task.path);
        let mine = format!("{}\nUncommitted.\n", c.body());
        fs::write(&live, &mine).expect("sibling edit");
        let e = edit(&repo, "tester", &task, Some(&sub), true).expect_err("refused");
        assert_eq!(e.diagnostic.code, Code::UsageInvalidArguments, "{e:?}");
        assert!(e.diagnostic.message.contains("node's own file"), "{e:?}");
        save_in(&repo, &task, "s-1", &sub).expect_err("save refused");
        assert_eq!(fs::read_to_string(&live).expect("sibling"), mine);
        assert_eq!(c.active_leases(&repo, "tester"), 0);
        fs::remove_dir_all(linked.parent().expect("parent")).ok();
    }

    /// S10: `node save` never makes a missing `--dir`.
    #[test]
    fn save_never_makes_a_missing_dir() {
        let c = Checkout::new();
        let repo = Repo::open(&c.0, None, None).expect("repo");
        let task = node_for(&repo, TASK).expect("node");
        let dir = c.0.join("never");
        save_in(&repo, &task, "d-2", &dir).expect_err("no copy");
        assert!(!dir.exists());
    }
}
