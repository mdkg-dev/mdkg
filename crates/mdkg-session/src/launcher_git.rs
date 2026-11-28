//! The launcher's git: hardened commands run in a repository's own git
//! folders (never found through a checkout's `.git`, which an agent can
//! repoint), bounded in time, and the reads built on them: a name's
//! commit, a ref's full name, the repository's worktrees and the object
//! format attributes are read in. Turns, worktree creation and the graph
//! checkout run their git through these.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::bounded::output_within;
use crate::error::RunError;

/// Whether `s` is a full object id (SHA-1 or SHA-256 hex).
pub fn full_hex(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The commit `base` names, with the full name it read (the ref, or
/// the commit): a full commit id, a fully qualified ref that exists
/// exactly, or a bare name read as a local branch, then a remote-tracking
/// one ([`full_ref`]). A git failure is an error, never a name that names
/// nothing.
pub fn named(repo: &Path, base: &str) -> Result<Option<(String, String)>, RunError> {
    let name = if full_hex(base) {
        base.to_string()
    } else {
        match full_ref(repo, base)? {
            Some(name) => name,
            None => return Ok(None),
        }
    };
    Ok(commit_of(repo, &name)?.map(|commit| (name, commit)))
}

/// git's answer to a yes-or-no lookup: exit 0 is yes, 1 is no, anything
/// else (or no git at all) is an error, never a no (review of 99cf4429).
pub fn lookup(repo: &Path, args: &[&str]) -> Result<Option<std::process::Output>, RunError> {
    let out = git_in(repo, args)?;
    match out.status.code() {
        Some(0) => Ok(Some(out)),
        Some(1) => Ok(None),
        _ => Err(RunError::failure(
            crate::error::CODE_IO,
            format!("git {} failed: {}", args.join(" "), git_err(&out.stderr)),
        )),
    }
}

/// A ref's full name: a full ref as is, if it exists exactly; a bare name
/// as `refs/heads/<x>` when that exists, then `refs/remotes/<x>` when that
/// does, so `origin/main` is the remote-tracking branch (edd
/// graph-ref-authority, "The base resolver"). Never a tag or another ref
/// spelled the same. `None` names nothing that exists.
pub fn full_ref(repo: &Path, name: &str) -> Result<Option<String>, RunError> {
    if name.is_empty() || name.starts_with('-') {
        return Ok(None);
    }
    let exists = |r: &str| -> Result<bool, RunError> {
        Ok(lookup(repo, &["show-ref", "--verify", "--quiet", r])?.is_some())
    };
    if name.starts_with("refs/") {
        return Ok(exists(name)?.then(|| name.to_string()));
    }
    for r in [format!("refs/heads/{name}"), format!("refs/remotes/{name}")] {
        if exists(&r)? {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

/// The commit a full commit id or an existing full ref names; `None` when
/// it names no commit here.
pub fn commit_of(repo: &Path, name: &str) -> Result<Option<String>, RunError> {
    let spec = format!("{name}^{{commit}}");
    let Some(out) = lookup(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &spec,
        ],
    )?
    else {
        return Ok(None);
    };
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(full_hex(&sha).then_some(sha))
}

/// A ref without `refs/heads/` or `refs/remotes/`, as people write it.
pub fn short_ref(name: &str) -> &str {
    name.strip_prefix("refs/heads/")
        .or_else(|| name.strip_prefix("refs/remotes/"))
        .unwrap_or(name)
}

/// Variables that would point git somewhere other than the folder it's
/// run in (a git hook exports some of them), or change what it reads.
pub const GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
];

/// Variables cleared for every launcher git command without refusing to
/// start over them: they change how paths, attributes and diffs are read
/// (lease-guard's list for the coordinator's git, 2026-10-21).
pub const GIT_ENV_CLEARED: &[&str] = &[
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
    "GIT_ATTR_SOURCE",
    "GIT_EXTERNAL_DIFF",
    "GIT_EXTERNAL_DIFF_TRUST_EXIT_CODE",
    "GIT_DIFF_OPTS",
    "GIT_QUARANTINE_PATH",
    "GIT_EXEC_PATH",
    // Tracing writes to stderr, which some checks read as a warning.
    "GIT_TRACE",
    "GIT_TRACE2",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
    "GIT_TRACE_PACKET",
    "GIT_TRACE_PACK_ACCESS",
    "GIT_TRACE_PERFORMANCE",
    "GIT_TRACE_SETUP",
    "GIT_TRACE_SHALLOW",
    "GIT_TRACE_CURL",
    "GIT_TRACE_REFS",
    "GIT_TRACE_FSMONITOR",
];

/// The empty tree's id in each object format.
pub const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

pub const EMPTY_TREE_SHA256: &str =
    "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

// The empty tree of the repository being worked on, which attributes are
// read from (`--attr-source`). It fails closed: git stops on an id of the
// wrong format, and a git too old for the option (before 2.40) refuses it,
// where `attr.tree` would be ignored without a word. Set from the trusted
// common dir before any git that reads attributes (each turn, and
// `--worktree`). Per thread: a turn runs its git on one thread, and two
// repositories handled at once (tests) can't switch it under each other.
thread_local! {
    static EMPTY_TREE: std::cell::Cell<&'static str> = const { std::cell::Cell::new(EMPTY_TREE_SHA1) };
}

/// Sets [`EMPTY_TREE`] for the repository whose common dir is `common`.
/// Fails closed: anything but a plain `sha1` or `sha256` refuses.
pub fn note_object_format(common: &Path) -> Result<(), RunError> {
    let out = git_base(common, common, &["rev-parse", "--show-object-format"])
        .and_then(|mut c| output_within(&mut c, GIT_LIMIT))
        .map_err(|e| RunError::io("can't run git", e))?;
    let tree = match String::from_utf8_lossy(&out.stdout).trim() {
        "sha1" if out.status.success() => EMPTY_TREE_SHA1,
        "sha256" if out.status.success() => EMPTY_TREE_SHA256,
        _ => {
            return Err(RunError::failure(
                crate::error::CODE_CWD_OUTSIDE,
                format!(
                    "can't tell the repository's object format (git 2.40 or later is \
                     needed): {}",
                    git_err(&out.stderr)
                ),
            ));
        }
    };
    EMPTY_TREE.with(|t| t.set(tree));
    Ok(())
}

/// git in the agent's folder, which the agent could write. The launcher
/// runs unsandboxed, so: no hooks (a repository's `core.hooksPath` can
/// point into the checkout), no fsmonitor, no history a worker could
/// rewrite under it (replace refs, grafts, a commit-graph), no transport,
/// and no attributes from the checkout (a worker's `.gitattributes` could
/// pick a filter or diff driver the user's config defines; git-lfs is
/// bypassed too, a v0.1 limitation); nothing inherited redirects it. Run on
/// the git folder `git_dir`, named outright.
pub fn git_command(git_dir: &Path, cwd: &Path, args: &[&str]) -> std::io::Result<Command> {
    let tree = EMPTY_TREE.with(std::cell::Cell::get);
    let attr = format!("--attr-source={tree}");
    let mut all = vec![attr.as_str(), "-c", "core.attributesFile=/dev/null"];
    all.extend_from_slice(args);
    let mut cmd = git_base(git_dir, cwd, &all)?;
    cmd.env("GIT_ATTR_NOSYSTEM", "1");
    Ok(cmd)
}

/// [`git_command`] without the attribute settings, which need the object
/// format this finds. git 2.54 and later runs the hooks config defines
/// (`hook.<name>.command`) whatever `core.hooksPath` says, so their names
/// are read for `git_dir` first, as this command will read its config, and
/// each is switched off, with every event's (audit, 2026-10-22). Fails
/// closed when they can't be read.
fn git_base(git_dir: &Path, cwd: &Path, args: &[&str]) -> std::io::Result<Command> {
    let mut read = git_plain(
        git_dir,
        cwd,
        &[
            "config",
            "--name-only",
            "-z",
            "--get-regexp",
            mdkg_git::HOOK_KEYS,
        ],
    );
    let out = output_within(&mut read, GIT_LIMIT)?;
    // 1 is "none set".
    let names = match out.status.code() {
        Some(0) => mdkg_git::hook_names(&out.stdout),
        Some(1) => Vec::new(),
        _ => {
            return Err(std::io::Error::other(format!(
                "can't read which hooks config defines: {}",
                git_err(&out.stderr)
            )));
        }
    };
    let mut cmd = git_plain(git_dir, cwd, args);
    mdkg_git::switch_off_hooks(&mut cmd, &names);
    Ok(cmd)
}

/// [`git_base`] without the hook switches. git is found on `$PATH`'s
/// absolute entries only and gets that `$PATH` (audit, 2026-10-22): a
/// relative entry would find a `git` in whatever folder the launcher runs
/// in.
pub fn git_plain(git_dir: &Path, cwd: &Path, args: &[&str]) -> Command {
    let (program, path) = mdkg_git::git_program();
    let mut dir = std::ffi::OsString::from("--git-dir=");
    dir.push(git_dir);
    let mut cmd = Command::new(program);
    cmd.env("PATH", path)
        .arg("--no-replace-objects")
        .arg("-C")
        .arg(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.commitGraph=false",
            // No transport at all, on any git: GIT_NO_LAZY_FETCH below is
            // only known from git 2.45.
            "-c",
            "protocol.allow=never",
        ])
        .arg(dir)
        .args(args);
    for var in GIT_ENV.iter().chain(GIT_ENV_CLEARED) {
        cmd.env_remove(var);
    }
    // No lazy fetch: a partial clone's promisor remote would run a command
    // from the repository's config when an object is missing.
    // Tracing off even where git's config turns it on (it writes to
    // stderr), and messages in English, which some checks read.
    cmd.env("GIT_TRACE2", "0")
        .env("GIT_TRACE2_PERF", "0")
        .env("GIT_TRACE2_EVENT", "0")
        .env("LC_ALL", "C");
    cmd.env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    cmd
}

/// How long one launcher git command may take.
pub const GIT_LIMIT: Duration = Duration::from_secs(120);

/// The most a worktree record (a `gitdir` file, a checkout's `.git` file)
/// may hold.
pub const RECORD_LIMIT: u64 = 4096;

/// A worktree record's bytes, read without blocking: a FIFO planted in its
/// place is refused at once rather than hanging the launcher, and so is a
/// record over [`RECORD_LIMIT`] (audit, 2026-10-22).
pub fn read_record(path: &Path) -> std::io::Result<Vec<u8>> {
    let bytes = mdkg_git::read_capped(path, RECORD_LIMIT + 1)?;
    if bytes.len() as u64 > RECORD_LIMIT {
        return Err(std::io::Error::other(format!(
            "{} is over {RECORD_LIMIT} bytes",
            path.display()
        )));
    }
    Ok(bytes)
}

/// The repository's worktrees as `git worktree list` gives them, read from
/// their records directly: git would stall on a FIFO planted as one
/// worktree's `gitdir` or `HEAD` until the time limit (audit, 2026-10-22).
#[derive(Debug)]
pub struct Worktrees {
    /// The main worktree's folder: the common dir without a last `.git`
    /// (a bare repository's is its git folder).
    pub main: PathBuf,
    /// Whether the repository is bare, so `main` is no checkout.
    pub bare: bool,
    /// Each linked worktree's git folder and the folder its `gitdir`
    /// record names (unresolved: it may be gone).
    pub linked: Vec<(PathBuf, PathBuf)>,
}

impl Worktrees {
    /// Every worktree's folder, the main one first.
    pub fn tops(&self) -> Vec<PathBuf> {
        std::iter::once(self.main.clone())
            .chain(self.linked.iter().map(|(_, top)| top.clone()))
            .collect()
    }
}

/// Lists the worktrees of the repository whose common dir is `common`.
/// Fails closed: a record that can't be read whole (a FIFO, a folder, one
/// too long) refuses, since a worktree left out would go unprotected.
pub fn list_worktrees(common: &Path) -> Result<Worktrees, RunError> {
    let refuse = |what: String| RunError::failure(crate::error::CODE_CWD_OUTSIDE, what);
    let common = fs::canonicalize(common).unwrap_or_else(|_| common.to_path_buf());
    let main = match common.parent() {
        Some(parent) if common.file_name().is_some_and(|n| n == ".git") => parent.to_path_buf(),
        _ => common.clone(),
    };
    let out = git_in(&common, &["config", "--type=bool", "--get", "core.bare"])?;
    // 1 is "not set".
    let bare = match out.status.code() {
        Some(0) => String::from_utf8_lossy(&out.stdout).trim() == "true",
        Some(1) => false,
        _ => {
            return Err(refuse(format!(
                "can't tell whether the repository is bare: {}",
                git_err(&out.stderr)
            )));
        }
    };
    let admins = common.join("worktrees");
    let entries = match fs::read_dir(&admins) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Worktrees {
                main,
                bare,
                linked: Vec::new(),
            });
        }
        Err(e) => return Err(refuse(format!("can't list {}: {e}", admins.display()))),
    };
    let mut linked = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| refuse(format!("can't list {}: {e}", admins.display())))?;
        let admin = entry.path();
        // As git: anything but a folder holding a `gitdir` record is no
        // worktree.
        if !fs::metadata(&admin).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let record = admin.join("gitdir");
        let bytes = match read_record(&record) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(refuse(format!(
                    "can't read the worktree record {}: {e}; nothing ran",
                    record.display()
                ))
                .with_hint("repair it with `git worktree repair <path>`, or remove the worktree"));
            }
        };
        // As git reads it: trailing space trimmed, a last `/.git` dropped,
        // and a relative path (worktree.useRelativePaths) taken from the
        // record's own folder. As bytes: a non-UTF-8 path stays itself.
        let text = bytes.trim_ascii_end();
        if text.is_empty() {
            continue;
        }
        let text = text.strip_suffix(b"/.git").unwrap_or(text);
        let top = {
            use std::os::unix::ffi::OsStrExt;
            admin.join(std::ffi::OsStr::from_bytes(text))
        };
        linked.push((admin, top));
    }
    linked.sort();
    Ok(Worktrees { main, bare, linked })
}

/// git in the repository folder `repo` itself (the common dir, or a
/// worktree's git folder), never found through a checkout's `.git`, which
/// an agent can repoint.
pub fn git_in(repo: &Path, args: &[&str]) -> Result<std::process::Output, RunError> {
    git_in_within(repo, args, GIT_LIMIT)
}

/// [`git_in`] with its own time limit.
pub fn git_in_within(
    repo: &Path,
    args: &[&str],
    limit: Duration,
) -> Result<std::process::Output, RunError> {
    git_command(repo, repo, args)
        .and_then(|mut c| output_within(&mut c, limit))
        .map_err(|e| RunError::io("can't run git", e))
}

/// git's error output, cleaned and cut to 400 characters for a message.
pub fn git_err(stderr: &[u8]) -> String {
    let all = crate::digest::clean(String::from_utf8_lossy(stderr).trim());
    match all.char_indices().nth(400) {
        Some((i, _)) => format!("{}…", &all[..i]),
        None => all,
    }
}
