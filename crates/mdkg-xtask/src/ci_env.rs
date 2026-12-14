//! `xtask check --ci-env <dir> --receipt <file>`: the CI-like run of a
//! receipted export.
//!
//! The integration wave exports a head into `<dir>` and writes its receipt.
//! This verifies the receipt against this checkout's HEAD and the tree, commits
//! the bytes it hashed into a fresh repository in `<dir>` (mdkg-git, no git
//! started), and only then runs `xtask check` there with a cleared
//! environment: CI's, with only the variables docs/releasing.md lists.
//!
//! Each refusal has its own exit code ([`exit`]) and starts no process.
//! A run that starts returns the child's 0, 1, 3 or 75 (the machine test
//! lock was busy), 1 for any other code (cargo's 101: the export's xtask
//! didn't build), and 128 + N for a child ended by signal N.
//!
//! The outer run never takes the machine test lock: the inner check takes
//! it for its tests. The child stays in the outer's process group, so a
//! group signal reaches both.
//!
//! Designed against mistakes, not a hostile candidate: this verifier is
//! built from the candidate's own checkout, so it holds "before the
//! export's build and tests run".

mod plan;
use plan::{Plan, Seed};
use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::os::fd::{AsFd as _, OwnedFd};
#[cfg(test)]
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

#[cfg(test)]
use mdkg_api::export_receipt::Limits;
use mdkg_api::export_receipt::{
    self, Digested, FileId, Kind, NEVER, Receipt, ReceiptError, Refusal,
};
use rustix::fs::{AtFlags, CWD, FileType, Mode, OFlags};

use crate::check::Failure;
use crate::env::{GIT_USER_EMAIL, GIT_USER_NAME};
use crate::machine::Flags;

/// The refusals' exit codes.
pub mod exit {
    /// No `--receipt`, or no file there.
    pub const NO_RECEIPT: u8 = 10;
    /// A receipt that is unreadable, a link or special file, too large or
    /// invalid.
    pub const INVALID: u8 = 11;
    /// A receipt of another schema.
    pub const SCHEMA: u8 = 12;
    /// The receipt's head isn't HEAD, or the checkout isn't exactly HEAD.
    pub const HEAD: u8 = 13;
    /// A link, `.git`, FIFO, socket, device, unreadable or ignored entry,
    /// no regular file, or `<dir>` itself a link. Also invalid script
    /// exclusion inputs (guard configuration, export policy or script
    /// baseline, including a baseline over 1 MiB) or failure to open
    /// the source repository, list its tree or read its objects while
    /// computing script exclusions.
    pub const TREE: u8 = 14;
    /// The tree's digest isn't the receipt's.
    pub const DIGEST: u8 = 15;
    /// A walk's budget ran out.
    pub const BUDGET: u8 = 16;
    /// The tree changed during the run.
    pub const CHANGED: u8 = 17;
    /// Not CI-like: the profile, lock or oracle moves under the new HOME,
    /// the oracle is missing, no absolute `RUSTUP_HOME`, a long `<dir>`,
    /// or the host cannot resolve `/tmp` for the fresh homes.
    pub const NOT_CI: u8 = 18;
    /// A write failed or no seed name was free.
    pub const WRITE: u8 = 19;
    /// The machine test lock was busy (the inner check's own code).
    pub const BUSY: u8 = 75;
}

/// The longest canonical `<dir>`: the tests' Unix sockets under it (such
/// as `.git/mdkg/local.sock`) must fit macOS's 104 bytes.
pub const MAX_DIR_BYTES: usize = 64;

/// The caches a fresh Cargo home links
/// (docs/releasing.md, "The CI-like local run").
const CARGO_CACHES: [&str; 5] = [
    "registry",
    "git",
    ".package-cache",
    ".package-cache-mutate",
    ".global-cache",
];
/// Of the caller's environment, these pass through when set.
const PASSED: [&str; 6] = [
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TERM",
    "RUST_TEST_THREADS",
];

/// `--ci-env`'s arguments.
#[derive(Debug)]
pub struct Args<'a> {
    pub dir: &'a Path,
    pub receipt: Option<&'a Path>,
    pub flags: &'a Flags,
}

/// The caller's environment, one variable at a time.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn stop(code: u8, message: impl Into<String>) -> Failure {
    Failure::Exit(code, message.into())
}

/// The CI-like run: see the module's docs. `root` is this checkout.
pub fn run(root: &Path, args: &Args<'_>, env: Env<'_>) -> Result<(), Failure> {
    // 1. The receipt, then HEAD, in process.
    let receipt = read_receipt(args.receipt)?;
    let seconds = outer_head(root, receipt.head())?;
    // 2. The child's environment, resolved and checked.
    let plan = Plan::resolve(args, env)?;
    // 3. The metadata pre-pass.
    let tree = export_receipt::open(args.dir, &plan.limits, None, NEVER).map_err(refused)?;
    held_names(&tree)?;
    let root_fd = rustix::fs::openat(CWD, &plan.dir, FOLDER, Mode::empty())
        .map_err(|e| stop(exit::CHANGED, format!("{}: {e}", plan.dir.display())))?;
    let root_id =
        FileId::of(&rustix::fs::fstat(&root_fd).map_err(|e| stop(exit::CHANGED, e.to_string()))?);
    same_root(&plan.dir, root_id)?;
    // 4-8. Init, digest, compare, ignores and the commit: no process.
    let mut claimed = Claimed(None);
    let (digested, own_git, commit) = mdkg_git::children::without_spawn(|| {
        export_commit(root, &plan, root_fd, tree, &receipt, seconds, &mut claimed)
    })
    .map_err(|e| stop(exit::WRITE, format!("the export's commit: {e}")))??;
    after_commit();
    // 9. The seed.
    let seed = Seed::new(&plan.seed, plan.cargo_home.as_deref()).map_err(|e| {
        stop(
            exit::WRITE,
            format!("the fresh homes under {}: {e}", plan.seed.display()),
        )
    })?;
    // 10. The final inventory: nothing but this run's .git has changed.
    same_root(&plan.dir, root_id)?;
    let again = export_receipt::open(&plan.dir, &plan.limits, Some(own_git), NEVER)
        .and_then(|tree| {
            tree.digest_each(
                &mut |_| {
                    final_file();
                    Ok(())
                },
                NEVER,
            )
        })
        .map_err(|e| {
            stop(
                exit::CHANGED,
                format!("the export changed before its run: {e}"),
            )
        })?;
    if again.hex != digested.hex || again.files != digested.files {
        return Err(stop(
            exit::CHANGED,
            format!(
                "the export changed before its run: its digest is now {} ({} files), was {} ({} files)",
                again.hex, again.files, digested.hex, digested.files
            ),
        ));
    }
    // The run starts on this run's own .git at exactly its commit.
    launch_check(&plan.dir, own_git, &commit)?;
    // 11. The run: from here `.git` stays, pass or fail.
    claimed.0 = None;
    println!(
        "ci-env: {} at {} ({} files, digest {}): running xtask check",
        plan.dir.display(),
        receipt.head(),
        digested.files,
        digested.hex
    );
    let outcome = run_child(&plan);
    drop(seed);
    outcome
}

const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The receipt, read once by descriptor (exits 10-12).
fn read_receipt(path: Option<&Path>) -> Result<Receipt, Failure> {
    let path = path.ok_or_else(|| {
        stop(
            exit::NO_RECEIPT,
            "--ci-env needs --receipt <file>: the export's wave receipt",
        )
    })?;
    let shown = path.display();
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = match rustix::fs::openat(CWD, path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT | rustix::io::Errno::NOTDIR) => {
            return Err(stop(exit::NO_RECEIPT, format!("no receipt at {shown}")));
        }
        Err(rustix::io::Errno::LOOP) => {
            return Err(stop(
                exit::INVALID,
                format!("the receipt {shown} is a link"),
            ));
        }
        Err(e) => {
            return Err(stop(
                exit::INVALID,
                format!("the receipt {shown} can't be read: {e}"),
            ));
        }
    };
    let stat = rustix::fs::fstat(&fd)
        .map_err(|e| stop(exit::INVALID, format!("the receipt {shown}: {e}")))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(stop(
            exit::INVALID,
            format!("the receipt {shown} isn't a regular file"),
        ));
    }
    let cap = export_receipt::MAX_RECEIPT_BYTES as u64;
    if u64::try_from(stat.st_size).unwrap_or(u64::MAX) > cap {
        return Err(stop(
            exit::INVALID,
            format!("the receipt {shown} is over {cap} bytes"),
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(cap + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            stop(
                exit::INVALID,
                format!("the receipt {shown} can't be read: {e}"),
            )
        })?;
    Receipt::parse(&bytes).map_err(|e| match e {
        ReceiptError::Unsupported(_) => stop(
            exit::SCHEMA,
            format!(
                "{shown}: unsupported receipt schema (expected {})",
                export_receipt::SCHEMA
            ),
        ),
        ReceiptError::Invalid(why) => stop(exit::INVALID, format!("{shown}: {why}")),
    })
}

/// This checkout is exactly its HEAD and HEAD is `want`; returns HEAD's
/// committer seconds (exit 13).
fn outer_head(root: &Path, want: &str) -> Result<i64, Failure> {
    let head = mdkg_git::committed::verify(root, None).map_err(|e| {
        stop(
            exit::HEAD,
            format!("this checkout isn't exactly its HEAD: {e}"),
        )
    })?;
    if head != want {
        return Err(stop(
            exit::HEAD,
            format!("the receipt is for {want}, but this checkout's HEAD is {head}"),
        ));
    }
    let read = mdkg_git::children::without_spawn(|| mdkg_git::plumbing::commit_head(root, &head));
    match read {
        Ok(Ok(Some(commit))) => Ok(commit.committer_seconds),
        Ok(Ok(None)) => Err(stop(exit::HEAD, format!("HEAD {head} isn't a commit"))),
        Ok(Err(e)) | Err(e) => Err(stop(exit::HEAD, format!("HEAD {head} can't be read: {e}"))),
    }
}

/// Every path's names are ones git holds and reads as the consumer does
/// (exit 14): none that git's `.git` protections refuse, and no
/// `.gitignore` in another case, which a case-folding volume would let
/// git read while this run skipped its rules.
fn held_names(tree: &export_receipt::Tree) -> Result<(), Failure> {
    for (path, _) in tree.paths() {
        for name in path.split(|b| *b == b'/') {
            let shown = || String::from_utf8_lossy(path).into_owned();
            if mdkg_git::commit::fresh::git_protected(name) {
                return Err(stop(
                    exit::TREE,
                    format!("{} names a path git refuses to hold", shown()),
                ));
            }
            if name != b".gitignore" && name.eq_ignore_ascii_case(b".gitignore") {
                return Err(stop(
                    exit::TREE,
                    format!(
                        "{} is a .gitignore in another case: name it .gitignore",
                        shown()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// A walk's refusal as its exit code.
fn refused(e: Refusal) -> Failure {
    let code = match &e {
        // This run passes NEVER; a cancel would be a caller's limit.
        Refusal::Budget(_) | Refusal::Cancelled { .. } => exit::BUDGET,
        Refusal::Changed { .. } => exit::CHANGED,
        Refusal::Visit { .. } => exit::WRITE,
        Refusal::Special { .. } | Refusal::NoFiles | Refusal::Io { .. } => exit::TREE,
    };
    stop(code, format!("the export: {e}"))
}

fn strip_trailing_slashes(dir: &Path) -> &OsStr {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = dir.as_os_str().as_bytes();
    let end = bytes.iter().rposition(|b| *b != b'/').map_or(0, |i| i + 1);
    if end == 0 && !bytes.is_empty() {
        OsStr::new("/")
    } else {
        OsStr::from_bytes(&bytes[..end])
    }
}

/// `<dir>` is still the folder held at step 3 (exit 17).
fn same_root(dir: &Path, held: FileId) -> Result<(), Failure> {
    let trimmed = strip_trailing_slashes(dir);
    match rustix::fs::statat(CWD, trimmed, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(now) if FileId::of(&now) == held => Ok(()),
        _ => Err(stop(
            exit::CHANGED,
            format!("{} is no longer the folder checked", dir.display()),
        )),
    }
}

/// The `.git` this run made, removed on a refusal only while it is still
/// that folder ([`mdkg_git::commit::fresh::Fresh::remove`]).
struct Claimed(Option<mdkg_git::commit::fresh::Fresh>);

impl Drop for Claimed {
    fn drop(&mut self) {
        if let Some(fresh) = self.0.take()
            && let Err(e) = fresh.remove()
        {
            eprintln!("warning: this run's .git couldn't be removed: {e}");
        }
    }
}

/// Steps 4-8: claims `<dir>/.git`, reads each file once (hashing it and
/// writing the same bytes as a blob), compares the digest, refuses an
/// ignored path and commits. Returns the digest, the `.git`'s identity
/// and the commit. `root_fd` closes once `.git` is made, so the walk
/// holds at most depth + 2 descriptors.
fn export_commit(
    root: &Path,
    plan: &Plan,
    root_fd: OwnedFd,
    tree: export_receipt::Tree,
    receipt: &Receipt,
    seconds: i64,
    claimed: &mut Claimed,
) -> Result<(Digested, FileId, String), Failure> {
    let fresh = mdkg_git::commit::fresh::init(&plan.dir, root_fd.as_fd()).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            stop(exit::TREE, e.to_string())
        } else {
            stop(exit::WRITE, format!("{}/.git: {e}", plan.dir.display()))
        }
    })?;
    drop(root_fd);
    let own_git = FileId::of(fresh.git_stat());
    let fresh = claimed.0.insert(fresh);
    let paths: Vec<(Vec<u8>, Kind)> = tree.paths().map(|(p, k)| (p.to_vec(), k)).collect();
    let mut ignores: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let baseline = crate::export::baseline_path(root)
        .map_err(|e| stop(exit::TREE, format!("source guard configuration: {e}")))?;
    let mut rows = Ok(None);
    let digested = tree
        .digest_each(
            &mut |file| {
                if file.path == b".gitignore" || file.path.ends_with(b"/.gitignore") {
                    ignores.push((file.path.to_vec(), file.bytes.to_vec()));
                }
                if baseline.as_ref().is_some_and(|p| p.as_bytes() == file.path) {
                    if file.bytes.len() as u64 > crate::export::MAX_REWRITE {
                        // A visitor error means a failed write. Keep this
                        // input refusal separate and finish hashing the tree.
                        rows = Err(stop(exit::TREE, "script baseline exceeds 1 MiB"));
                        return Ok(());
                    }
                    rows = Ok(Some(file.bytes.to_vec()));
                }
                fresh.add(file.path, file.executable, file.bytes, file.stat)
            },
            NEVER,
        )
        .map_err(refused)?;
    if digested.hex != receipt.tree_digest() {
        return Err(stop(
            exit::DIGEST,
            format!(
                "the export's digest is {} ({} files), but the receipt's is {}",
                digested.hex,
                digested.files,
                receipt.tree_digest()
            ),
        ));
    }
    let rows = rows?;
    let rules: Vec<(&[u8], &[u8])> = ignores
        .iter()
        .map(|(p, b)| (p.as_slice(), b.as_slice()))
        .collect();
    let listed = paths
        .iter()
        .map(|(p, k)| (p.as_slice(), *k == Kind::Folder));
    let found = fresh
        .first_ignored(&rules, listed)
        .map_err(|e| stop(exit::TREE, format!("the export's .gitignore files: {e}")))?;
    if let Some(path) = found {
        return Err(stop(
            exit::TREE,
            format!(
                "the export holds {}, which its .gitignore files ignore: a CI-like run commits exactly what git add -A would",
                String::from_utf8_lossy(path)
            ),
        ));
    }
    let ident = mdkg_git::plumbing::Ident {
        name: GIT_USER_NAME.into(),
        email: GIT_USER_EMAIL.into(),
        offset_minutes: 0,
        reflog_seconds: None,
    };
    let message = crate::export::ci_message(root, receipt.head(), rows.as_deref())
        .map_err(|e| stop(exit::TREE, format!("script exclusion inputs: {e}")))?;
    let commit = fresh
        .commit(&ident, seconds, &message)
        .map_err(|e| stop(exit::WRITE, format!("the export's commit: {e}")))?;
    Ok((digested, own_git, commit))
}

/// Just before the run (exit 17): `<dir>/.git` is still the folder this
/// run made, and the checkout is exactly its commit, committed and clean.
fn launch_check(dir: &Path, own_git: FileId, commit: &str) -> Result<(), Failure> {
    let changed = |what: String| {
        stop(
            exit::CHANGED,
            format!("the export changed before its run: {what}"),
        )
    };
    let git = dir.join(".git");
    let stat = rustix::fs::statat(CWD, &git, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|e| changed(format!("{}: {e}", git.display())))?;
    if FileId::of(&stat) != own_git {
        return Err(changed(format!("{} isn't this run's", git.display())));
    }
    mdkg_git::committed::verify(dir, Some(commit))
        .map_err(|e| changed(format!("it isn't exactly its commit {commit}: {e}")))?;
    Ok(())
}

/// The test seam between the commit (step 8) and the final inventory
/// (step 10).
#[cfg(test)]
type Hook = Box<dyn FnMut()>;

#[cfg(test)]
thread_local! {
    static AFTER_COMMIT: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_commit() {
    AFTER_COMMIT.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
}

#[cfg(not(test))]
fn after_commit() {}

#[cfg(test)]
thread_local! {
    static FINAL_FILE: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

/// The test seam in the final inventory, once per file: the descriptor
/// budget's hook.
#[cfg(test)]
fn final_file() {
    FINAL_FILE.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
}

#[cfg(not(test))]
fn final_file() {}

/// Step 11: `xtask check` in the export, through check.rs's one spawn
/// site, with exactly the planned environment.
fn run_child(plan: &Plan) -> Result<(), Failure> {
    use std::os::unix::process::ExitStatusExt as _;
    let mut child = crate::check::command(&plan.cargo);
    child
        .args([
            "run",
            "--quiet",
            "--locked",
            "-p",
            "mdkg-xtask",
            "--",
            "check",
        ])
        .current_dir(&plan.dir)
        .env_clear()
        .envs(&plan.env);
    let status = crate::check::status(child)
        .map_err(|e| stop(1, format!("the export's xtask check couldn't start: {e}")))?;
    let code = match (status.code(), status.signal()) {
        (Some(0), _) => {
            println!("ci-env: the CI-like run passed");
            return Ok(());
        }
        (Some(code @ (1 | 3 | 75)), _) => u8::try_from(code).unwrap_or(1),
        (Some(101), _) => {
            return Err(stop(
                1,
                "ci-env: the export's xtask didn't build (cargo exited 101)",
            ));
        }
        (Some(_), _) => 1,
        (None, Some(signal)) => 128u8.saturating_add(u8::try_from(signal).unwrap_or(127)),
        (None, None) => 1,
    };
    Err(stop(
        code,
        format!("ci-env: the export's xtask check exited with {status}"),
    ))
}

pub mod receipted;

#[cfg(test)]
mod tests;
