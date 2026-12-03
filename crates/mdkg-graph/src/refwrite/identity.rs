//! The committer identity graph commits are made as: the user's own git
//! configuration as `git var GIT_COMMITTER_IDENT` reads it, kept per the
//! config files it depends on (GITIDENT).

use std::path::{Path, PathBuf};

use super::{Error, RefWriter, Result, git_error, invalid, text};

/// Where git reads a relative `GIT_CONFIG_GLOBAL` from when run in this
/// process's folder: git moves to the worktree's top before it reads
/// config, and stays put outside a worktree. The folder's own worktree,
/// discovered with no pins: a pin (`MDKG_TRUSTED_WORKTREE`) names the
/// worktree mdkg writes, which needn't be the one the user runs in
/// (review of a5a90190).
fn relative_global_base() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_default();
    mdkg_git::checked_worktree_with_trust(&cwd, &mdkg_git::WorktreeTrust::default())
        .map_or(cwd, |checkout| checkout.top)
}

/// Whether an inherited `GIT_CONFIG_GLOBAL` names the user's global config:
/// an absolute path other than `/dev/null`.
fn global_config_honoured(path: &Path) -> bool {
    path.is_absolute() && path != Path::new("/dev/null")
}

/// Checks the same configured identity graph commits use, without opening a
/// writer, acquiring a lock or writing repository state. Setup callers can
/// refuse a missing identity before making any local changes.
pub fn check_commit_identity(repo: &Path) -> Result<()> {
    commit_identity(repo).map(|_| ())
}

/// The committer identity graph commits are made as: the user's own git
/// configuration, as `git var GIT_COMMITTER_IDENT` reads it, with
/// inherited overrides left out. A missing one is refused with the fix.
///
/// git resolves it. Its name and email are kept for this process with the
/// config files the read depended on ([`mdkg_git::read_with_deps`]) and
/// used again, dated now in-process ([`mdkg_git::plumbing::ident::Stamp`]),
/// while the folder is the same repository's and each file stamps as it
/// did: read again after any change. The dependencies are taken from the
/// second read in a process on, so a one-shot command pays only the one
/// `git var`; when none can be kept ([`mdkg_git::Unkept::Unseen`]: a
/// linked config file, an include no stamp sees, an older git), every
/// later read in the process is that one `git var` again. A
/// `GIT_COMMITTER_DATE`, or a `TZ` this process can't date in as git does,
/// makes git's answer the time's: then it's read each time, never kept.
pub fn commit_identity(repo: &Path) -> Result<mdkg_git::plumbing::Ident> {
    let global = std::env::var_os("GIT_CONFIG_GLOBAL")
        .map(PathBuf::from)
        .map(
            |path| match path.is_relative() && !path.as_os_str().is_empty() {
                true => relative_global_base().join(path),
                false => path,
            },
        );
    let honoured = global.clone().filter(|path| global_config_honoured(path));
    // The user's git configuration, not inherited overrides.
    let mut overlay = mdkg_git::EnvOverlay::default().without_system_config_override();
    for var in [
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "EMAIL",
        "GIT_CONFIG_GLOBAL",
    ] {
        overlay = overlay.remove(var);
    }
    if let Some(path) = &honoured {
        overlay = overlay.set("GIT_CONFIG_GLOBAL", path);
    }
    let failed = |why: &str| identity_error(why, global.as_deref(), honoured.is_some());
    let stamp = mdkg_git::plumbing::ident::Stamp::now();
    let keep =
        stamp.is_some() && std::env::var_os("GIT_COMMITTER_DATE").is_none_or(|d| d.is_empty());
    let mut before = None;
    if keep && let Ok(list) = KEPT_IDENTITY.lock() {
        let kept = list.iter().find(|k| k.repo == repo);
        if let (Some(kept), Some(stamp)) = (kept, stamp)
            && let Kept::Deps(deps) = &kept.deps
            && deps.unchanged(repo, &overlay)
        {
            return Ok(mdkg_git::plumbing::Ident {
                name: kept.name.clone(),
                email: kept.email.clone(),
                offset_minutes: stamp.offset_minutes,
                reflog_seconds: None,
            });
        }
        before = kept.map(|k| matches!(k.deps, Kept::Never));
    }
    // `git var` runs no hook: none needs switching off.
    let read = || {
        overlay
            .apply(mdkg_git::config_command(repo))
            .args([
                "-c",
                "user.useConfigOnly=true",
                "var",
                "GIT_COMMITTER_IDENT",
            ])
            .run(None)
    };
    // Taken from the second read on, unless none can be.
    let (out, deps) = match before {
        Some(false) => match mdkg_git::read_with_deps(repo, &overlay, read)? {
            (out, Ok(deps)) => (out, Kept::Deps(deps)),
            (out, Err(mdkg_git::Unkept::Racy)) => (out, Kept::NotYet),
            (out, Err(mdkg_git::Unkept::Unseen)) => (out, Kept::Never),
        },
        Some(true) => (read()?, Kept::Never),
        None => (read()?, Kept::NotYet),
    };
    if !out.status.success() {
        // git's last line says what's missing; the lines before it are
        // its own advice, which names `--global` even where that's not
        // the file read here.
        let stderr = String::from_utf8_lossy(&out.stderr);
        let why = stderr
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("git found none");
        return Err(failed(why));
    }
    let ident = text(&out.stdout)?.trim();
    let (name, rest) = ident
        .split_once(" <")
        .ok_or_else(|| failed("unparsable identity"))?;
    let (email, when) = rest
        .split_once('>')
        .ok_or_else(|| failed("unparsable identity"))?;
    if name.trim().is_empty() || email.trim().is_empty() {
        return Err(failed("empty name or email"));
    }
    // The time zone git dates a commit in: `+hhmm` after the time.
    let offset_minutes = when
        .split_whitespace()
        .nth(1)
        .and_then(|tz| {
            let (sign, digits) = match tz.split_at_checked(1)? {
                ("+", d) => (1, d),
                ("-", d) => (-1, d),
                _ => return None,
            };
            let hours: i32 = digits.get(..2)?.parse().ok()?;
            let minutes: i32 = digits.get(2..4)?.parse().ok()?;
            (digits.len() == 4).then_some(sign * (hours * 60 + minutes))
        })
        .ok_or_else(|| failed("unparsable identity"))?;
    if keep && let Ok(mut list) = KEPT_IDENTITY.lock() {
        list.retain(|k| k.repo != repo);
        list.push(KeptIdentity {
            repo: repo.to_path_buf(),
            deps,
            name: name.into(),
            email: email.into(),
        });
    }
    Ok(mdkg_git::plumbing::Ident {
        name: name.into(),
        email: email.into(),
        offset_minutes,
        reflog_seconds: None,
    })
}

/// A [`commit_identity`] read in this process: the name and email git
/// gave, and what they depend on.
struct KeptIdentity {
    repo: PathBuf,
    deps: Kept,
    name: String,
    email: String,
}

/// What a kept identity depends on.
enum Kept {
    /// Not taken yet (a first read), or racy: the next read takes them.
    NotYet,
    /// The config files it was read from.
    Deps(mdkg_git::ConfigDeps),
    /// None can be kept: every read is the one `git var`.
    Never,
}

static KEPT_IDENTITY: std::sync::Mutex<Vec<KeptIdentity>> = std::sync::Mutex::new(Vec::new());

/// [`Error::Identity`] with the fix for the global file the identity read
/// used: `--global` writes where `GIT_CONFIG_GLOBAL` points when it was
/// honoured, and an ignored one would take the hinted write away, so the
/// hint then names `$HOME`'s file outright.
fn identity_error(why: &str, global: Option<&Path>, honoured: bool) -> Error {
    let fix = match global {
        Some(path) if !honoured => format!(
            "set one with `git config --file ~/.gitconfig user.email <you@example.com>` and `user.name` (GIT_CONFIG_GLOBAL={} is ignored here)",
            path.display()
        ),
        Some(path) => format!(
            "set one with `git config --global user.email <you@example.com>` and `user.name` (it writes {})",
            path.display()
        ),
        None => {
            "set one with `git config --global user.email <you@example.com>` and `user.name`".into()
        }
    };
    Error::Identity(format!("{why}; {fix}"))
}

/// The identity a native graph-ref commit for `repo` is made as, resolved
/// without opening a writer, so a caller can refuse before any write.
/// Inline Git configuration is refused: it can change branch tracking,
/// which a native commit can't verify.
pub fn native_commit_identity(
    repo: &Path,
    config: &mdkg_git::plumbing::ident::CommitConfig,
) -> Result<mdkg_git::plumbing::Ident> {
    if config.has_inline_config {
        return Err(invalid(
            "cannot verify graph branch tracking with inline Git configuration",
        ));
    }
    mdkg_git::plumbing::ident::configured(repo, config).map_err(|e| Error::Identity(e.to_string()))
}

impl RefWriter {
    /// Configure a new native commit as well as its ref updates. Resolve the
    /// configured identity before doing any graph writes.
    pub fn for_call_write(
        self,
        files: &[PathBuf],
        config: &mdkg_git::plumbing::ident::CommitConfig,
    ) -> Result<Self> {
        let ident = native_commit_identity(&self.repo, config)?;
        self.identity.get_or_init(|| ident);
        Ok(self.for_call_replay(files))
    }

    pub(super) fn replay_ident(&self, commit: &str) -> Result<Option<mdkg_git::plumbing::Ident>> {
        if self.replay_config.is_none() {
            return Ok(None);
        }
        let raw = self.git(&["cat-file", "commit", commit], None)?;
        Ok(Some(mdkg_git::plumbing::prepared_commit_ident(
            &raw,
            commit.len(),
        )?))
    }

    pub(super) fn rebuild_commit(
        &self,
        tree: &str,
        parents: &[&str],
        message: &str,
        prepared: &[u8],
    ) -> Result<String> {
        if self.replay_config.is_some() {
            mdkg_git::plumbing::rebuild_prepared_commit(
                &self.common,
                tree,
                parents,
                message,
                prepared,
            )?
            .ok_or_else(|| invalid("the prepared commit can't be rebuilt in process"))
        } else {
            self.commit(tree, parents, message)
        }
    }

    /// The user's committer identity, read once from their own git config
    /// (global included) with hooks off. Never guessed from the host name.
    /// Inherited identity overrides (`GIT_AUTHOR_*`, `GIT_COMMITTER_*`,
    /// `EMAIL`) and an alternate system config are ignored.
    /// `GIT_CONFIG_NOSYSTEM=1` skips system config. `GIT_CONFIG_GLOBAL`
    /// is honoured when it names a file, since it is where Nix,
    /// home-manager and CI setups keep the user's global config; a
    /// `/dev/null` there (a hardened child's) is ignored, so the identity
    /// comes from `$HOME`'s config as it would without it. A relative
    /// path is read as the user's own `git` run in this process's folder
    /// reads it: from that worktree's top, or the folder itself outside
    /// one (reviews of 5fa1bd43 and f58c2058).
    fn identity(&self) -> Result<&mdkg_git::plumbing::Ident> {
        if let Some(found) = self.identity.get() {
            return Ok(found);
        }
        let found = commit_identity(&self.repo)?;
        Ok(self.identity.get_or_init(|| found))
    }

    pub(super) fn commit(&self, tree: &str, parents: &[&str], message: &str) -> Result<String> {
        let ident = self.identity()?.clone();
        if let Some(id) =
            mdkg_git::plumbing::commit_tree(&self.common, tree, parents, message, &ident)?
        {
            return Ok(id);
        }
        let mdkg_git::plumbing::Ident { name, email, .. } = ident;
        let mut args = vec!["commit-tree", "--no-gpg-sign", tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        let out = self
            .command(&args)
            .env("GIT_AUTHOR_NAME", &name)
            .env("GIT_AUTHOR_EMAIL", &email)
            .env("GIT_COMMITTER_NAME", &name)
            .env("GIT_COMMITTER_EMAIL", &email)
            .run(Some(message.as_bytes()))?;
        if !out.status.success() {
            return Err(git_error(&args, &out));
        }
        Ok(text(&out.stdout)?.trim().into())
    }
}
