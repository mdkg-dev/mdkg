//! Embeds what `mdkg --version` reports: the commit this binary was
//! built from, whether that worktree had uncommitted changes to tracked
//! files, and when it was built. A reinstall can then confirm which binary
//! it installed (orchestrator, 2026-10-22).
//!
//! Git is read as the CLI reads it (`hardened` in mdkg-coord-sqlite's
//! git.rs): read-only, found on the absolute entries of `$PATH`, with every
//! inherited `GIT_*` variable cleared, global and system config skipped,
//! `safe.directory` scoped to this canonical workspace root, and no hook,
//! fsmonitor, replace object, graft, commit-graph or attribute filter able
//! to run or steer it. Without git
//! (a source tree that isn't this workspace's checkout), each value is
//! "unknown"; so is git older than 2.31 (`--path-format`), and "dirty"
//! with git older than 2.41 (`--attr-source`). A crate `cargo package`
//! made (one from crates.io) has no git, but its `.cargo_vcs_info.json`
//! names the commit, and whether that tree was dirty.
//!
//! "Dirty" covers what builds the binary: `crates/`, the workspace manifest,
//! lock file and toolchain file.
//!
//! A shared `CARGO_TARGET_DIR` across checkouts: Cargo keys neither this
//! script's run nor a crate's fingerprint by where the checkout sits. A
//! compile that reuses another checkout's script output reports "unknown"
//! (by `MDKG_BUILD_ROOT`); a binary Cargo reuses whole from another
//! checkout reports that checkout's commit, which is the code it holds.
//! Build an install in a target folder of its own.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const EMPTY_TREE_SHA256: &str = "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321";

/// What "dirty" covers, relative to the workspace root.
const SOURCES: [&str; 4] = ["crates", "Cargo.toml", "Cargo.lock", "rust-toolchain.toml"];

pub(crate) fn main() {
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    let mut stdout = std::io::stdout().lock();
    emit(&dir, &version, |_| {}, &mut stdout);
}

pub(crate) fn emit(
    dir: &Path,
    version: &str,
    configure: impl FnMut(&mut Command),
    out: &mut impl Write,
) {
    let _ = writeln!(out, "cargo:rerun-if-changed=build.rs");
    let _ = writeln!(out, "cargo:rerun-if-changed=src");
    let _ = writeln!(out, "cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let (commit, dirty) = match where_git_is_with(dir, configure) {
        Some(repo) => {
            // Rebuilt when HEAD, its branch, the index or the sources move.
            for path in repo.watch() {
                let _ = writeln!(out, "cargo:rerun-if-changed={}", path.display());
            }
            (repo.commit, repo.dirty)
        }
        // A crate from crates.io has no git, but cargo recorded the commit
        // it was packaged from.
        None => vcs_info(dir, out),
    };
    let commit = commit.unwrap_or_else(|| "unknown".into());
    let dirty = match dirty {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    };
    let built = built();
    // A build without a FIDO2 backend (the Linux pip wheels, the musl
    // builds) says so, and where FIDO2 person keys are (decided 2026-11-03,
    // #17661). Whether it has one is mdkg-presence's resolved feature, not
    // this crate's (feature unification can turn it on without ours), so
    // both lines are emitted and `version.rs` picks by `mdkg_serve::FIDO2`.
    // `cargo install` on musl (Alpine) builds another musl binary, so the
    // advice names the platforms, not only the install methods.
    const NO_FIDO2: &str = "; no FIDO2 in this build: use a build for glibc Linux or macOS \
         (a gnu release archive, Homebrew, or cargo install there)";
    let line = |commit: &str, dirty: &str, fido2: &str| {
        format!(
            "{version} (commit {commit}{}, built {built}{fido2})",
            match dirty {
                "true" => ", dirty",
                "unknown" => ", dirty unknown",
                _ => "",
            }
        )
    };
    // The checkout this ran for, as rustc sees it: a compile in another
    // checkout that reuses this output reports "unknown".
    let _ = writeln!(
        out,
        "cargo:rustc-env=MDKG_BUILD_ROOT={}",
        dir.to_str().unwrap_or_default()
    );
    let _ = writeln!(out, "cargo:rustc-env=MDKG_BUILD_COMMIT={commit}");
    let _ = writeln!(out, "cargo:rustc-env=MDKG_BUILD_DIRTY={dirty}");
    let _ = writeln!(out, "cargo:rustc-env=MDKG_BUILD_DATE={built}");
    for (suffix, fido2) in [("", ""), ("_NO_FIDO2", NO_FIDO2)] {
        let _ = writeln!(
            out,
            "cargo:rustc-env=MDKG_BUILD_VERSION{suffix}={}",
            line(&commit, dirty, fido2)
        );
        let _ = writeln!(
            out,
            "cargo:rustc-env=MDKG_BUILD_VERSION_ELSEWHERE{suffix}={}",
            line("unknown", "unknown", fido2)
        );
    }
}

/// The worktree the crate is built in, as git places it.
pub(crate) struct Repo {
    pub(crate) git_dir: PathBuf,
    pub(crate) common: PathBuf,
    pub(crate) top: PathBuf,
    pub(crate) head_ref: Option<String>,
    pub(crate) commit: Option<String>,
    pub(crate) dirty: Option<bool>,
}

impl Repo {
    /// HEAD and every way its commit moves (a branch ref, loose or packed,
    /// and HEAD's log, which every move appends to), and the sources. Not
    /// the index: any `git status` refreshes it.
    fn watch(&self) -> Vec<PathBuf> {
        let mut paths = vec![
            self.git_dir.join("HEAD"),
            self.git_dir.join("logs").join("HEAD"),
            self.common.join("packed-refs"),
            self.common.join("refs").join("heads"),
        ];
        paths.extend(SOURCES.iter().map(|s| self.top.join(s)));
        if let Some(r) = &self.head_ref {
            paths.push(self.common.join(r));
        }
        // A path that doesn't exist reruns the script on every build.
        paths.retain(|p| p.exists());
        paths
    }
}

pub(crate) fn where_git_is_with(
    dir: &Path,
    mut configure: impl FnMut(&mut Command),
) -> Option<Repo> {
    // Only this workspace's own checkout: a packaged crate unpacked two
    // levels under an unrelated repository isn't at `crates/mdkg-cli` and
    // must fall back to `.cargo_vcs_info.json` without trusting that repo.
    let dir_canonical = dir.canonicalize().ok()?;
    let workspace = dir_canonical.parent()?.parent()?.to_path_buf();
    if dir_canonical != workspace.join("crates/mdkg-cli") {
        return None;
    }
    let top = git_path(
        &dir_canonical,
        &workspace,
        &["rev-parse", "--path-format=absolute", "--show-toplevel"],
        &mut configure,
    )?;
    // Only this workspace's own checkout: a source tree without .git inside
    // another repository (a dotfiles repo at ~) isn't that repository's
    // commit.
    if top.canonicalize().ok()? != workspace {
        return None;
    }
    let git_dir = git_path(
        &dir_canonical,
        &workspace,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
        &mut configure,
    )?;
    let common = git_path(
        &dir_canonical,
        &workspace,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &mut configure,
    )?;
    let format = git_text(
        &dir_canonical,
        &workspace,
        &["rev-parse", "--show-object-format"],
        None,
        &mut configure,
    )?;
    let empty_tree = match format.as_str() {
        "sha1" => EMPTY_TREE_SHA1,
        "sha256" => EMPTY_TREE_SHA256,
        _ => return None,
    };
    let commit = git_text(
        &dir_canonical,
        &workspace,
        &["rev-parse", "--verify", "-q", "HEAD"],
        None,
        &mut configure,
    )
    .filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_hexdigit()));
    let head_ref = git_text(
        &dir_canonical,
        &workspace,
        &["symbolic-ref", "-q", "HEAD"],
        None,
        &mut configure,
    )
    .filter(|r| r.starts_with("refs/heads/") && !r.contains(".."));
    // Tracked files only: a scratch file nobody added isn't a change to the
    // build's source.
    let dirty = commit.as_ref().and_then(|_| {
        git_bytes(
            &dir_canonical,
            &workspace,
            &[
                "status",
                "--porcelain",
                "--untracked-files=no",
                "--ignore-submodules=all",
                "--",
                // From the workspace root, not this crate's folder.
                ":(top)crates",
                ":(top)Cargo.toml",
                ":(top)Cargo.lock",
                ":(top)rust-toolchain.toml",
            ],
            Some(empty_tree),
            &mut configure,
        )
        .map(|out| !out.is_empty())
    });
    Some(Repo {
        git_dir,
        common,
        top,
        head_ref,
        commit,
        dirty,
    })
}

/// The commit `cargo package` recorded in `.cargo_vcs_info.json`, and
/// whether the tree was dirty. Cargo writes `"dirty": true` only for a
/// package made from a dirty tree, so a whole file without it is clean.
/// A file that's cut short, or whose values aren't what cargo writes,
/// names no commit.
fn vcs_info(dir: &Path, out: &mut impl Write) -> (Option<String>, Option<bool>) {
    let path = dir.join(".cargo_vcs_info.json");
    // Watched only when it's there: a missing path reruns this every build.
    if !path.is_file() {
        return (None, None);
    }
    let _ = writeln!(out, "cargo:rerun-if-changed={}", path.display());
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (None, None);
    };
    let text = text.trim();
    // A small file cargo writes, read without a JSON crate: it must be one
    // whole object (every brace outside a string closed, the last at the
    // end), its sha1 a string and its dirty, if any, a bare true or false.
    if !(text.starts_with('{') && balanced(text)) {
        return (None, None);
    }
    let Some(Token::Str(commit)) = value(text, "sha1").filter(
        |t| matches!(t, Token::Str(c) if c.len() >= 40 && c.bytes().all(|b| b.is_ascii_hexdigit())),
    ) else {
        return (None, None);
    };
    let dirty = match value(text, "dirty") {
        None if !text.contains("\"dirty\"") => false,
        Some(Token::Word(w)) if w == "true" => true,
        Some(Token::Word(w)) if w == "false" => false,
        _ => return (None, None),
    };
    (Some(commit), Some(dirty))
}

/// A JSON value as `vcs_info` reads one: a string, or a bare word.
#[derive(Debug, PartialEq)]
enum Token {
    Str(String),
    Word(String),
}

/// Whether every `{` and `}` outside strings pairs up, with the outermost
/// object closing at the very end.
fn balanced(text: &str) -> bool {
    let (mut depth, mut in_str, mut escaped) = (0i32, false, false);
    for (i, c) in text.char_indices() {
        if in_str {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 && i + 1 != text.len() {
                    return false;
                }
                if depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0 && !in_str
}

/// The value after `"key":`: a quoted string, or a bare word ended by `,`
/// or `}`.
fn value(text: &str, key: &str) -> Option<Token> {
    let at = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = text[at..].trim_start().strip_prefix(':')?.trim_start();
    if let Some(quoted) = rest.strip_prefix('"') {
        return Some(Token::Str(quoted[..quoted.find('"')?].to_string()));
    }
    let word: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect();
    let after = rest[word.len()..].trim_start();
    (!word.is_empty() && after.starts_with([',', '}'])).then_some(Token::Word(word))
}

/// git, found on the absolute entries of `$PATH`, and that `$PATH` cleaned
/// the same way for git's own children.
fn git_program() -> Option<(PathBuf, OsString)> {
    use std::os::unix::fs::PermissionsExt;
    let dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| {
            std::env::split_paths(&p)
                .filter(|d| d.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    let program = dirs.iter().map(|d| d.join("git")).find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })?;
    Some((program, std::env::join_paths(&dirs).ok()?))
}

/// The isolated git command for the canonical workspace root. A checkout
/// mounted into a build container can belong to a different UID.
pub(crate) fn git_command(
    dir: &Path,
    workspace: &Path,
    attr_source: Option<&str>,
) -> Option<Command> {
    // Git treats `*` and values ending in `/*` as wildcards; only exact
    // absolute workspace roots may be trusted.
    if !workspace.is_absolute() || workspace.file_name().is_some_and(|name| name == "*") {
        return None;
    }
    let mut safe_directory = OsString::from("safe.directory=");
    safe_directory.push(workspace);
    let (program, path) = git_program()?;
    let mut c = Command::new(program);
    c.env("PATH", path);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            c.env_remove(key);
        }
    }
    c.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_GRAFT_FILE", "/dev/null/none")
        .env("GIT_SHALLOW_FILE", "/dev/null/none")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "none")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .arg("--no-replace-objects")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.commitGraph=false",
            "-c",
            "core.attributesFile=/dev/null",
        ])
        .arg("-c")
        .arg(safe_directory);
    if let Some(tree) = attr_source {
        c.arg(format!("--attr-source={tree}"));
    }
    c.arg("-C")
        .arg(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    Some(c)
}

/// One read-only git command in `dir`: its raw stdout bytes, or `None` when
/// git isn't there or the command fails.
fn git_bytes(
    dir: &Path,
    workspace: &Path,
    args: &[&str],
    attr_source: Option<&str>,
    configure: &mut impl FnMut(&mut Command),
) -> Option<Vec<u8>> {
    let mut c = git_command(dir, workspace, attr_source)?;
    configure(&mut c);
    let out = c.args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(out.stdout)
}

/// One single-path `git rev-parse` output in `dir`, preserving raw Unix
/// bytes (including non-UTF-8 and embedded newlines).
fn git_path(
    dir: &Path,
    workspace: &Path,
    args: &[&str],
    configure: &mut impl FnMut(&mut Command),
) -> Option<PathBuf> {
    let mut bytes = git_bytes(dir, workspace, args, None, configure)?;
    if bytes.ends_with(b"\n") {
        bytes.pop();
    }
    if bytes.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

/// One read-only git command in `dir`: its trimmed UTF-8 output, or `None`
/// when git isn't there, the command fails, or the output isn't UTF-8.
fn git_text(
    dir: &Path,
    workspace: &Path,
    args: &[&str],
    attr_source: Option<&str>,
    configure: &mut impl FnMut(&mut Command),
) -> Option<String> {
    let bytes = git_bytes(dir, workspace, args, attr_source, configure)?;
    let text = String::from_utf8(bytes).ok()?;
    Some(text.trim_end_matches(['\n', '\r']).to_string())
}

/// When this was built, in UTC (RFC 3339): `$SOURCE_DATE_EPOCH` when set,
/// for a reproducible build, else now.
fn built() -> String {
    let epoch = std::env::var("SOURCE_DATE_EPOCH").ok();
    let parsed = epoch.as_deref().and_then(|s| s.trim().parse::<i64>().ok());
    if epoch.is_some() && parsed.is_none() {
        println!("cargo:warning=SOURCE_DATE_EPOCH isn't a number of seconds; using now");
    }
    let secs = parsed.unwrap_or_else(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0))
    });
    mdkg_format::time::rfc3339_seconds(i128::from(secs))
}
