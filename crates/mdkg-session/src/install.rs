//! What the installer shares with the kernel: folders opened by handle
//! ([`at`]), the SKILL.md projection and include filling ([`skill_md`]),
//! the graph's merge driver registration ([`merge_driver`]), the graph
//! checkout and its write lock, journal and sync ([`worktree`]) and the
//! repository's own git config ([`local_config`]); and the installer's
//! core, which `mdkg skills add` and `mdkg skills sync` run as `mdkg
//! install` does: a plan of files ([`Planned`]) and its report
//! ([`InstallReport`]), the checks and the apply ([`apply`]), the undo
//! record ([`record`]) and the lines install owns in `.gitignore` and
//! `info/exclude` ([`ignore`]), the skill mirrors ([`mirrors`]) and their
//! source ([`source`]), and the secret files never mirrored or written over
//! ([`secret`]). What only `mdkg install` writes (the MCP configs,
//! AGENTS.md and the hook files) is mdkg-run's, and plans through these.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{ErrorKind, RunError};
use apply::{check_destination, stage};

pub mod apply;
pub mod at;
pub mod ignore;
pub mod merge_driver;
pub mod mirrors;
pub mod record;
pub mod secret;
pub mod skill_md;
pub mod source;
#[cfg(any(test, feature = "__test-points"))]
pub mod test_points;
// The test support never reaches a product build: a release build that
// enables it (`--all-features`) stops here.
#[cfg(all(feature = "__test-points", not(debug_assertions)))]
compile_error!(
    "mdkg-session's __test-points feature is test support for mdkg-run's installer tests: never \
     enable it in a release build"
);
pub mod worktree;

/// `git config` with `scope` (`--file <path>`, or nothing for every scope
/// as `top` sees them); `None` when the key isn't set.
pub fn git_config_at(
    top: &Path,
    file: Option<&Path>,
    args: &[&str],
) -> Result<Option<String>, RunError> {
    let mut cmd = std::process::Command::new("git");
    cmd.arg("-C").arg(top).arg("config");
    if let Some(f) = file {
        cmd.arg("--file").arg(f);
    }
    // Tracked: a `git config` write must not outlive an mdkg stopped by a
    // signal.
    let out = mdkg_git::children::output(cmd.args(args))
        .map_err(|e| RunError::io("can't run git config", e))?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&out.stdout)
                .trim_end_matches(['\n', '\r'])
                .to_string(),
        )),
        // Not set (`--get`, `--unset`).
        Some(1) | Some(5) => Ok(None),
        _ => Err(RunError::failure(
            "install.git_hooks",
            format!("git config {} failed", args.join(" ")),
        )),
    }
}

/// `git config --file <common>/config <args>`: a `--get` of one key is
/// read in-process ([`mdkg_git::own_config_value`], no includes, as `git
/// config --file` reads). What that reader refuses and git reads (a file
/// over its size bound, a value that isn't UTF-8, a link) is asked of
/// git, as is every write: git has the only config writer.
pub fn local_config(top: &Path, common: &Path, args: &[&str]) -> Result<Option<String>, RunError> {
    if let ["--get", key] = args
        && let Ok(value) = mdkg_git::own_config_value(common, key)
    {
        return Ok(value);
    }
    git_config_at(top, Some(&common.join("config")), args)
}

/// A file the installer manages, and what it did (or, in a dry run, would
/// do) to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Change {
    /// Relative to the project root.
    pub path: String,
    pub action: Action,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Created,
    Updated,
    Unchanged,
    /// A mirrored skill file whose source is gone.
    Removed,
}

/// Couldn't merge into an existing file without risking the user's content.
pub const CODE_CONFLICT: &str = "install.unmergeable";

pub(crate) const CODE_READ: &str = "io.read_failed";

pub(crate) const CODE_WRITE: &str = "io.write_failed";

pub fn rel(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(crate) fn file_error(
    code: &str,
    root: &Path,
    path: &Path,
    what: &str,
    e: std::io::Error,
) -> RunError {
    let mut err = RunError::new(
        ErrorKind::Failure,
        code,
        format!("can't {what} {}: {e}", rel(root, path)),
    );
    err.path = Some(rel(root, path));
    err
}

pub fn unmergeable(root: &Path, path: &Path, why: &str) -> RunError {
    let mut e = RunError::failure(
        CODE_CONFLICT,
        format!("{} {why}, so nothing was installed", rel(root, path)),
    )
    .with_hint("fix the file by hand, or move it aside and run install again");
    e.path = Some(rel(root, path));
    e
}

/// What install will do to one file.
#[derive(Debug, Clone)]
pub enum Op {
    /// Leave it.
    Keep,
    /// Write these bytes, then set this mode (Unix permission bits), if any.
    Write(Vec<u8>, Option<u32>),
    Remove,
    /// A folder where a mirrored file now goes.
    RemoveDir,
}

#[derive(Debug, Clone)]
pub struct Planned {
    pub path: PathBuf,
    pub action: Action,
    pub op: Op,
    /// Where `path` led when install planned it (through a link at the
    /// end for a write, the name itself for a removal), and so where the
    /// file it read is: `apply` acts there and nowhere else (review of
    /// d0a0f84).
    pub at: at::Landing,
}

/// `path` relative to the root.
pub(crate) fn inside(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_path_buf()
}

pub fn tree(root: &Path) -> Result<at::Tree, RunError> {
    at::Tree::open(root).map_err(|e| file_error(CODE_READ, root, root, "resolve", e))
}

/// Where `path` leads now ([`at::Tree::locate`]). A path it won't follow
/// is refused in the checks' own words when they see the trouble too.
pub fn locate(root: &Path, path: &Path, follow: bool) -> Result<at::Landing, RunError> {
    let at = tree(root)?
        .locate(&inside(root, path), follow)
        .map_err(|e| {
            let canon = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            match check_destination(root, &canon, path, &[]) {
                Err(refusal) => refusal,
                Ok(()) => file_error(CODE_READ, root, path, "resolve", e),
            }
        });
    #[cfg(any(test, feature = "__test-points"))]
    test_points::fire("locate");
    at
}

/// The file at `at` (planned for `path`): its bytes and mode, `None` when
/// there's no file there.
pub(crate) fn read_at(
    root: &Path,
    path: &Path,
    at: &at::Landing,
) -> Result<Option<Content>, RunError> {
    tree(root)?
        .read(at)
        .map_err(|e| file_error(CODE_READ, root, path, "read", e))
}

/// The file's text and where it is, `None` if it doesn't exist. A file
/// that isn't UTF-8 can't be merged, so it's refused rather than treated as
/// empty.
pub fn read_text(root: &Path, path: &Path) -> Result<(Option<String>, at::Landing), RunError> {
    let at = locate(root, path, true)?;
    match read_at(root, path, &at)? {
        None => Ok((None, at)),
        Some((bytes, _)) => String::from_utf8(bytes)
            .map(|t| (Some(t), at))
            .map_err(|_| unmergeable(root, path, "isn't UTF-8 text")),
    }
}

/// Plans writing `text` to `path`, found at `at`.
pub fn plan_text(path: PathBuf, at: at::Landing, old: Option<&str>, text: String) -> Planned {
    let action = match old {
        None => Action::Created,
        Some(o) if o == text => Action::Unchanged,
        Some(_) => Action::Updated,
    };
    let op = if action == Action::Unchanged {
        Op::Keep
    } else {
        Op::Write(text.into_bytes(), None)
    };
    Planned {
        path,
        action,
        op,
        at,
    }
}

/// A JSON object file read from its landing.
pub(crate) type Object = (Option<String>, Map<String, Value>, at::Landing);

/// Reads a JSON object file, or an empty object if it doesn't exist.
pub fn read_object(root: &Path, path: &Path) -> Result<Object, RunError> {
    let (text, at) = read_text(root, path)?;
    let Some(text) = text else {
        return Ok((None, Map::new(), at));
    };
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(m)) => Ok((Some(text), m, at)),
        // JSONC comments, or not an object: don't guess.
        _ => Err(unmergeable(root, path, "isn't a plain JSON object")),
    }
}

pub fn pretty(v: &Value) -> String {
    let mut s = serde_json::to_string_pretty(v).unwrap_or_default();
    s.push('\n');
    s
}

/// Whether two names are one file: a symlink between them, or hard links.
pub fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(x), Ok(y)) = (fs::metadata(a), fs::metadata(b)) {
            return x.dev() == y.dev() && x.ino() == y.ino();
        }
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Every file under `dir`, relative to it, sorted; with `skip_git`, none
/// in a `.git` (a skill that's a clone or a submodule: its git files
/// aren't the skill's).
pub fn files_under(dir: &Path, skip_git: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            if skip_git && e.file_name().eq_ignore_ascii_case(".git") {
                continue;
            }
            let p = e.path();
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t) if t.is_file() => {
                    if let Ok(r) = p.strip_prefix(dir) {
                        out.push(r.to_path_buf());
                    }
                }
                _ => {}
            }
        }
    }
    out.sort();
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InstallReport {
    /// Every managed config file, and each skill file that changes.
    pub changes: Vec<Change>,
    /// Things the installer can't do for you.
    pub notes: Vec<String>,
}

/// Syncs `dir`'s entries to disk (Unix); a failure is an error.
pub fn sync_dir(root: &Path, dir: &Path) -> Result<(), RunError> {
    mdkg_format::fs::sync_dir_on_unix(dir).map_err(|e| file_error(CODE_WRITE, root, dir, "sync", e))
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A file's bytes and Unix mode.
pub(crate) type Content = (Vec<u8>, Option<u32>);

/// Writes `bytes` to `path` through a private file and a rename.
pub fn write_atomically(root: &Path, path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let dir = path.parent().unwrap_or(root);
    fs::create_dir_all(dir).map_err(|e| file_error(CODE_WRITE, root, dir, "create", e))?;
    let tmp = dir.join(format!(".mdkg-install-{}", uuid::Uuid::now_v7().simple()));
    stage(root, &tmp, path, bytes, Some(0o600))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        file_error(CODE_WRITE, root, path, "write", e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `--get` of the repository's own config is read in-process: no
    /// git child, the value git wrote, and none for an unset key
    /// (GITSPAWNS-SESSION).
    #[test]
    fn local_config_reads_a_key_in_process() {
        let top = std::env::temp_dir().join(format!("mdkg-local-config-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&top).expect("top");
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&top)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git")
            .success();
        assert!(ok);
        let top = std::fs::canonicalize(&top).expect("canonical");
        let common = top.join(".git");
        local_config(
            &top,
            &common,
            &["merge.mdkg-node.driver", "mdkg merge-driver"],
        )
        .expect("set");
        let before = mdkg_git::children::spawned_here();
        assert_eq!(
            local_config(&top, &common, &["--get", "merge.mdkg-node.driver"]).expect("get"),
            Some("mdkg merge-driver".into())
        );
        assert_eq!(
            local_config(&top, &common, &["--get", "core.hooksPath"]).expect("unset"),
            None
        );
        assert_eq!(mdkg_git::children::spawned_here(), before, "no git child");
        std::fs::remove_dir_all(&top).ok();
    }

    /// What the in-process reader refuses and git reads is git's answer:
    /// a value that isn't UTF-8, decoded lossily, and a config over the
    /// reader's 1 MiB bound (review 1 F3).
    #[test]
    fn local_config_asks_git_what_the_in_process_reader_refuses() {
        let top = std::env::temp_dir().join(format!("mdkg-local-config-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&top).expect("top");
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&top)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git")
            .success();
        assert!(ok);
        let top = std::fs::canonicalize(&top).expect("canonical");
        let common = top.join(".git");
        let config = common.join("config");
        let mut bytes = std::fs::read(&config).expect("config");
        bytes.extend_from_slice(b"[core]\n\thooksPath = /hooks/\xff\n");
        std::fs::write(&config, &bytes).expect("non-UTF-8 value");
        let get = || local_config(&top, &common, &["--get", "core.hooksPath"]).expect("get");
        assert_eq!(get(), Some("/hooks/\u{fffd}".into()));
        bytes.extend_from_slice(b"# ");
        bytes.extend(std::iter::repeat_n(b'x', 1 << 20));
        bytes.extend_from_slice(b"\n[merge \"mdkg-node\"]\n\tdriver = big\n");
        std::fs::write(&config, &bytes).expect("big config");
        assert_eq!(
            local_config(&top, &common, &["--get", "merge.mdkg-node.driver"]).expect("big"),
            Some("big".into())
        );
        std::fs::remove_dir_all(&top).ok();
    }
}
