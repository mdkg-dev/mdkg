//! `xtask export-check --receipt <file> [--rules <file>] <dir>`: the
//! public-export content policy over a wave's receipted export.
//!
//! A wave's receipt check runs on the host, from the worktree at the
//! exported head, with `{export}` and `{receipt}`. The public export holds
//! no pin map, so the policy can't judge its pinned binaries alone; the
//! private checkout at that head can. This binds the two before the scan:
//! the receipt names this checkout's HEAD (so worktree-relative `--rules`
//! is read as a bounded regular blob from that verified commit), and
//! `<dir>` is the tree it hashed. During the initial digest walk, the exact
//! hashed regular files and the pre-pass directory inventory are
//! materialized into a private `0700` snapshot via descriptor-relative
//! directory creation and exclusive file opens (one component at a time, so
//! valid trees exceeding `PATH_MAX` succeed), and the scan runs over that
//! snapshot, never reopening `<dir>` in between. Receipt v1
//! (`mdkg.export.receipt.v1`) is format-frozen and hashes regular files
//! only, so empty directory names are absent from its digest even though
//! the private scanner evaluates them as policy inputs; after the scan,
//! `<dir>`'s root identity, its full directory inventory, its regular-file
//! digest, and this checkout's HEAD are all verified again before any scan
//! result is surfaced. Any post-scan mutation (including adding, removing,
//! or renaming an empty directory) or unavailability exits `17`
//! (`CHANGED`). Pre-scan refusals exit as `check --ci-env`'s do
//! ([`super::exit`], 10-19); a policy finding is a gate failure (exit 1).
//!
//! Like `--ci-env`, designed against mistakes, not a hostile candidate.

use std::ffi::OsStr;
use std::io::{self, Write as _};
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use mdkg_api::export_receipt::{self, Digested, Kind, NEVER, Tree};
use rustix::fs::{Mode, OFlags};

use super::{Env, exit, outer_head, read_receipt, refused, same_root, stop};
use crate::check::Failure;
use crate::leaks::{self, LeakError, Rules};

/// `export-check --receipt`'s arguments.
#[derive(Debug)]
pub struct Args<'a> {
    /// The export folder the receipt hashed.
    pub dir: &'a Path,
    /// The wave's receipt for it.
    pub receipt: &'a Path,
}

/// What a passing run checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// The receipt's head, this checkout's HEAD.
    pub head: String,
    /// The export's digest, the receipt's.
    pub digested: Digested,
}

/// Verifies the receipt against this checkout (`root`) and `args.dir`,
/// runs `scan` over a private `0700` snapshot of the exact receipt-verified
/// bytes and pre-pass directory inventory, then verifies `<dir>`'s identity,
/// directory inventory, digest, and `root`'s HEAD are unchanged before
/// surfacing any scan finding. `env` reads the machine profile's walk limits.
pub fn run(
    root: &Path,
    args: &Args<'_>,
    env: Env<'_>,
    scan: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<Checked, Failure> {
    run_with_head(root, args, env, |_, dir| scan(dir))
}

/// Like [`run`], also passing the verified commit id `head` to `scan` so
/// callers can load HEAD-bound rules only after receipt and HEAD checks
/// succeed.
pub fn run_with_head(
    root: &Path,
    args: &Args<'_>,
    env: Env<'_>,
    scan: impl FnOnce(&str, &Path) -> Result<(), String>,
) -> Result<Checked, Failure> {
    let receipt = read_receipt(Some(args.receipt))?;
    outer_head(root, receipt.head())?;
    let limits = mdkg_api::host::export_receipt_limits(env)
        .map_err(|e| stop(exit::NOT_CI, format!("the machine profile: {e}")))?;
    let tree = export_receipt::open(args.dir, &limits, None, NEVER).map_err(refused)?;
    let root_id = tree
        .root_id()
        .map_err(|e| stop(exit::CHANGED, format!("{}: {e}", args.dir.display())))?;
    same_root(args.dir, root_id)?;

    let before_folders = folder_inventory(&tree);
    let snapshot = crate::env::PrivateTmp::in_temp_dir()
        .map_err(|e| stop(exit::WRITE, format!("create verified export snapshot: {e}")))?;
    let mut writer = SnapshotWriter::new(snapshot.dir_fd());
    materialize_folders(&before_folders, &mut writer).map_err(|e| {
        stop(
            exit::WRITE,
            format!("materialize verified export snapshot: {e}"),
        )
    })?;
    let before = tree
        .digest_each(
            &mut |file| writer.write_file(file.path, file.executable, file.bytes),
            NEVER,
        )
        .map_err(refused)?;
    drop(writer);
    if before.hex != receipt.tree_digest() {
        return Err(stop(
            exit::DIGEST,
            format!(
                "{}'s digest is {}, the receipt's {}",
                args.dir.display(),
                before.hex,
                receipt.tree_digest()
            ),
        ));
    }

    let scan_result = scan(receipt.head(), &snapshot.path).map_err(Failure::Gate);
    drop(snapshot);

    let changed = |what: String| {
        stop(
            exit::CHANGED,
            format!("{} changed during its check: {what}", args.dir.display()),
        )
    };
    same_root(args.dir, root_id)
        .map_err(|_| changed("it is no longer the folder checked".into()))?;
    let after_tree =
        export_receipt::open(args.dir, &limits, None, NEVER).map_err(|e| changed(e.to_string()))?;
    let after_root_id = after_tree.root_id().map_err(|e| changed(e.to_string()))?;
    if after_root_id != root_id {
        return Err(changed("it is no longer the folder checked".into()));
    }
    let after_folders = folder_inventory(&after_tree);
    if after_folders != before_folders {
        return Err(changed(format!(
            "its directory inventory changed ({} folders, was {})",
            after_folders.len(),
            before_folders.len()
        )));
    }
    let after = after_tree
        .digest_each(&mut |_| Ok(()), NEVER)
        .map_err(|e| changed(e.to_string()))?;
    if after != before {
        return Err(changed(format!(
            "its digest is now {} ({} files), was {} ({} files)",
            after.hex, after.files, before.hex, before.files
        )));
    }
    outer_head(root, receipt.head()).map_err(|e| {
        stop(
            exit::CHANGED,
            format!("checkout changed during export-check: {}", e.message()),
        )
    })?;

    scan_result?;
    Ok(Checked {
        head: receipt.head().to_owned(),
        digested: before,
    })
}

/// Loads `--rules` for a verified `(root, head)` in receipt mode:
/// - a path inside `root` is read as a bounded regular blob directly from
///   commit `head` (never following working-tree symlinks or opening FIFOs);
/// - a path outside `root` is opened via [`leaks::load`] (bounded
///   `O_NOFOLLOW | O_NONBLOCK | O_NOCTTY` regular-file open).
pub fn load_rules(root: &Path, head: &str, path: &Path) -> Result<Rules, LeakError> {
    match classify_rules_path(root, path) {
        RulesTarget::Inside(rel) => {
            let bytes = mdkg_git::children::without_spawn(|| -> io::Result<Option<Vec<u8>>> {
                let repo = mdkg_git::source::SourceRepo::at_checkout_root(root)?;
                repo.read_regular_file(head, &rel, leaks::MAX_RULES_BYTES as u64)
            })
            .map_err(|e| LeakError::Rules(format!("{rel} at {head}: {e}")))?
            .map_err(|e| LeakError::Rules(format!("{rel} at {head}: {e}")))?
            .ok_or_else(|| LeakError::Rules(format!("{rel} at {head}: not a regular file")))?;
            leaks::parse_bytes(&rel, &bytes).map(|(rules, _)| rules)
        }
        RulesTarget::InvalidInside => Err(LeakError::Rules(format!(
            "{}: not a regular file at {head}",
            path.display()
        ))),
        RulesTarget::Outside => leaks::load(path).map(|(rules, _)| rules),
    }
}

enum RulesTarget {
    Inside(String),
    InvalidInside,
    Outside,
}

fn classify_rules_path(root: &Path, path: &Path) -> RulesTarget {
    let Ok(root_canon) = root.canonicalize() else {
        return RulesTarget::Outside;
    };
    let trailing_slash = path.as_os_str().as_bytes().ends_with(b"/");
    if path.is_relative() {
        let Ok(cwd_canon) = std::env::current_dir().and_then(|d| d.canonicalize()) else {
            return RulesTarget::Outside;
        };
        let mut cur = cwd_canon;
        let mut seen_normal = false;
        let mut has_inner_parent = false;
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !seen_normal {
                        cur.pop();
                    } else {
                        has_inner_parent = true;
                        cur.push("..");
                    }
                }
                Component::Normal(part) => {
                    seen_normal = true;
                    cur.push(part);
                }
                Component::RootDir | Component::Prefix(_) => return RulesTarget::Outside,
            }
        }
        let Ok(rel) = cur.strip_prefix(&root_canon) else {
            return RulesTarget::Outside;
        };
        if trailing_slash || has_inner_parent {
            return RulesTarget::InvalidInside;
        }
        return rel_to_git_path(rel);
    }

    // Absolute path: walk prefixes shortest-to-longest so a symlink inside the
    // worktree cannot escape `root_canon` before the worktree boundary matches.
    let components: Vec<Component<'_>> = path
        .components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect();
    let mut prefix = PathBuf::new();
    for (idx, component) in components.iter().enumerate() {
        prefix.push(component.as_os_str());
        let is_final = idx + 1 == components.len();
        if is_final {
            // Do not canonicalize the final component (which may be a symlink
            // pointing into `root`); only match if the final path itself is `root`.
            if prefix == root_canon || prefix == root {
                return RulesTarget::InvalidInside;
            }
            break;
        }
        let matched_root = prefix == root_canon
            || prefix == root
            || prefix.canonicalize().is_ok_and(|canon| canon == root_canon);
        if matched_root {
            if trailing_slash {
                return RulesTarget::InvalidInside;
            }
            let tail = &components[idx + 1..];
            let mut rel = PathBuf::new();
            for part in tail {
                match part {
                    Component::Normal(seg) => rel.push(seg),
                    _ => return RulesTarget::InvalidInside,
                }
            }
            return rel_to_git_path(&rel);
        }
    }
    RulesTarget::Outside
}

fn rel_to_git_path(rel: &Path) -> RulesTarget {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => {
                let Some(text) = seg.to_str() else {
                    return RulesTarget::InvalidInside;
                };
                parts.push(text);
            }
            _ => return RulesTarget::InvalidInside,
        }
    }
    if parts.is_empty() {
        RulesTarget::InvalidInside
    } else {
        RulesTarget::Inside(parts.join("/"))
    }
}

const SNAPSHOT_FILE: OFlags = OFlags::WRONLY
    .union(OFlags::CREATE)
    .union(OFlags::EXCL)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn folder_inventory(tree: &Tree) -> Vec<Vec<u8>> {
    tree.paths()
        .filter(|&(_, kind)| kind == Kind::Folder)
        .map(|(path, _)| path.to_vec())
        .collect()
}

fn materialize_folders(folders: &[Vec<u8>], writer: &mut SnapshotWriter<'_>) -> io::Result<()> {
    for path in folders {
        writer.create_folder(path)?;
    }
    Ok(())
}

/// Writes snapshot directories and files one path component at a time relative
/// to the open snapshot root descriptor, avoiding `PATH_MAX` failures on deep
/// receipt-valid trees and never following symlinks.
struct SnapshotWriter<'a> {
    root: BorrowedFd<'a>,
    held: Vec<(Vec<u8>, OwnedFd)>,
}

impl<'a> SnapshotWriter<'a> {
    fn new(root: BorrowedFd<'a>) -> Self {
        Self {
            root,
            held: Vec::new(),
        }
    }

    fn parent_fd(&mut self, dir_parts: &[&[u8]]) -> io::Result<BorrowedFd<'_>> {
        let common = self
            .held
            .iter()
            .zip(dir_parts.iter())
            .take_while(|((held_seg, _), seg)| held_seg.as_slice() == **seg)
            .count();
        self.held.truncate(common);
        for seg in &dir_parts[common..] {
            let parent = self.held.last().map_or(self.root, |(_, fd)| fd.as_fd());
            let fd =
                rustix::fs::openat(parent, OsStr::from_bytes(seg), super::FOLDER, Mode::empty())?;
            self.held.push((seg.to_vec(), fd));
        }
        Ok(self.held.last().map_or(self.root, |(_, fd)| fd.as_fd()))
    }

    fn create_folder(&mut self, path: &[u8]) -> io::Result<()> {
        let (parents, leaf) = split_entry_path(path)?;
        let parent = self.parent_fd(&parents)?;
        rustix::fs::mkdirat(parent, OsStr::from_bytes(leaf), Mode::RWXU)?;
        Ok(())
    }

    fn write_file(&mut self, path: &[u8], executable: bool, bytes: &[u8]) -> io::Result<()> {
        let (parents, leaf) = split_entry_path(path)?;
        let parent = self.parent_fd(&parents)?;
        let mode = if executable {
            Mode::RWXU
        } else {
            Mode::RUSR | Mode::WUSR
        };
        let fd = rustix::fs::openat(parent, OsStr::from_bytes(leaf), SNAPSHOT_FILE, mode)?;
        std::fs::File::from(fd).write_all(bytes)
    }
}

fn split_entry_path(rel: &[u8]) -> io::Result<(Vec<&[u8]>, &[u8])> {
    if rel.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "export entry path is empty",
        ));
    }
    let mut parts = Vec::new();
    for segment in rel.split(|&b| b == b'/') {
        if segment.is_empty() || segment == b"." || segment == b".." || segment.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "export entry path is not a plain relative path",
            ));
        }
        parts.push(segment);
    }
    let Some(leaf) = parts.pop() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "export entry path is empty",
        ));
    };
    Ok((parts, leaf))
}
