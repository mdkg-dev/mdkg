//! Which hooks config defines, read once per change of the config files
//! the read depends on (HOOKCACHE): every git command mdkg builds switches
//! each of them off by name ([`crate::switch_off_hooks`]).

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Mutex;
use std::time::SystemTime;

pub use crate::config_files::EnvOverlay;
use crate::{
    FileStamp, config_env, config_files, failure, file_stamp, hardened, is_device, racy, run,
    stamps_of,
};

/// The names of the hooks config defines for the git folder `git_dir`
/// (common dir `common`), in any scope: one `git config --name-only
/// --show-origin --get-regexp` run in `git_dir` over the hook, include
/// and plain keys ([`listed_keys`]: key names and the files they came
/// from, never a value or a subsection that could hold a URL), and, only
/// when config includes another file, a second read of the include keys'
/// paths ([`INCLUDE_KEYS`]).
///
/// The answer is kept for this process, until [`crate::fresh_reads`], per
/// git folder and config environment (a digest of the variables naming
/// the config files), and used again only while every file it depends on
/// stamps as it did: the repository's and the worktree's config, the
/// global and system ones ([`crate::config_files`], [`system_config`]),
/// every other file a key came from, each include's target, and HEAD when
/// an `includeIf` could test it (none is kept when the refs are in
/// reftable, whose HEAD is a stub that never changes). Files git would read are stamped before
/// the read, so one deleted during it reads as changed; files the read
/// found are stamped after it. Nothing is kept when any stamp is racy
/// ([`crate::racy`]: changed too close to the read), or when anything no
/// stamp sees could change the answer: an unknown system config, a file
/// that can't be stamped (a link), a relative `$HOME` or
/// `$XDG_CONFIG_HOME`, a key from neither a file nor the command line, or
/// an include whose target can't be named. An error is read again each
/// time.
pub(crate) fn config_hooks(git_dir: &Path, common: &Path) -> io::Result<Vec<OsString>> {
    let overlay = EnvOverlay::default();
    if let Ok(list) = HOOKS.lock()
        && let Some(kept) = list.iter().find(|k| {
            k.deps.git_dir == git_dir && k.deps.common == common && k.deps.stamps_hold(&overlay)
        })
    {
        return Ok(kept.hooks.clone());
    }
    let begun = Begun::now(git_dir, common, &overlay);
    let out = read_config(
        git_dir,
        common,
        &overlay,
        &[
            "--name-only",
            "--show-origin",
            "-z",
            "--get-regexp",
            &listed_keys(HOOK_KEYS),
        ],
    )?;
    // 1 is "none set"; anything else unread fails closed.
    match out.status.code() {
        Some(0) => {}
        Some(1) => return Ok(Vec::new()),
        _ => {
            return Err(failure(format!(
                "can't read which hooks config defines: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    let listing = hook_listing(git_dir, &out.stdout);
    let deps = begun.finish(listing.files, listing.includes);
    if let Ok(mut list) = HOOKS.lock() {
        list.retain(|k| !(k.deps.git_dir == git_dir && k.deps.common == common));
        if let Ok(deps) = deps {
            list.push(KeptHooks {
                deps,
                hooks: listing.names.clone(),
            });
        }
    }
    Ok(listing.names)
}

/// The config files a value read from git depends on, stamped: the
/// repository's and the worktree's config, the global and system ones
/// ([`crate::config_files`], [`system_config`]), every other file a key
/// came from, each include's target, and HEAD when an `includeIf` could
/// test it, under the config environment the read ran in (a digest of
/// the variables naming the config files, [`crate::config_env`]). Files
/// git would read are stamped before the read, so one deleted during it
/// reads as changed; files the read found are stamped after it. There is
/// none when any stamp is racy ([`crate::racy`]: changed too close to the
/// read), or when anything no stamp sees could change the answer: an
/// unknown system config, a file that can't be stamped (a link), a
/// relative `$HOME` or `$XDG_CONFIG_HOME`, a key from neither a file nor
/// the command line, or an include whose target can't be named. Only
/// stamps and a digest are kept, never a config value.
pub struct ConfigDeps {
    git_dir: PathBuf,
    common: PathBuf,
    env: gix::ObjectId,
    stamps: Vec<(PathBuf, FileStamp)>,
}

/// Names the git folder and how many files, never a path's stamp.
impl std::fmt::Debug for ConfigDeps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigDeps")
            .field("git_dir", &self.git_dir)
            .field("files", &self.stamps.len())
            .finish_non_exhaustive()
    }
}

/// Why [`read_with_deps`] kept no dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unkept {
    /// A file changed too close to the read ([`crate::racy`]): a later
    /// read may keep them.
    Racy,
    /// Something no stamp sees could change the answer, or git didn't say
    /// which files it read: no later read under this config keeps them.
    Unseen,
}

impl ConfigDeps {
    /// Whether a value read under these dependencies still holds for the
    /// worktree `dir`: it is still in the git folder (and common dir) they
    /// were read for, not another repository's at the same path, under
    /// the same config environment (`overlay`), and every file stamps as
    /// it did.
    pub fn unchanged(&self, dir: &Path, overlay: &EnvOverlay) -> bool {
        crate::checkout_for(dir).is_ok_and(|c| c.git_dir == self.git_dir && c.common == self.common)
            && self.stamps_hold(overlay)
    }

    /// The same config environment under `overlay`, and every file
    /// stamping as it did.
    fn stamps_hold(&self, overlay: &EnvOverlay) -> bool {
        config_env(false, overlay) == self.env
            && self
                .stamps
                .iter()
                .all(|(path, stamp)| file_stamp(path).as_ref() == Some(stamp))
    }
}

/// `read`, a value read from git in the worktree `dir` is in under
/// `overlay` (applied to its command with [`EnvOverlay::apply`]), with the
/// config files it depends on ([`ConfigDeps`]), or why none may be kept
/// ([`Unkept`]). Costs one `git config --name-only --show-origin` listing
/// of key names (no value; [`listed_keys`]) beside the read, a second read
/// of the include keys' paths only when config includes a file, and, once
/// per config environment, `git var GIT_CONFIG_SYSTEM`; none of them when
/// a file git would read can't be stamped (a link). A listing git refuses
/// keeps nothing; `read`'s own error is returned.
pub fn read_with_deps<T>(
    dir: &Path,
    overlay: &EnvOverlay,
    read: impl FnOnce() -> io::Result<T>,
) -> io::Result<(T, Result<ConfigDeps, Unkept>)> {
    let checkout = crate::checkout_for(dir)?;
    let (git_dir, common) = (&checkout.git_dir, &checkout.common);
    let begun = Begun::now(git_dir, common, overlay);
    let value = read()?;
    if begun.before.is_none() {
        return Ok((value, Err(Unkept::Unseen)));
    }
    let listed = read_config(
        git_dir,
        common,
        overlay,
        &[
            "--name-only",
            "--show-origin",
            "-z",
            "--get-regexp",
            &listed_keys(NO_KEYS),
        ],
    );
    let deps = match listed.as_ref().map(|o| o.status.code()) {
        Ok(Some(0)) => {
            let listing = hook_listing(git_dir, &listed?.stdout);
            begun.finish(listing.files, listing.includes)
        }
        // No key anywhere: the files git would read, all stamped before.
        Ok(Some(1)) => begun.finish(Some(Vec::new()), false),
        _ => Err(Unkept::Unseen),
    };
    Ok((value, deps))
}

/// A read whose dependencies are being taken: the config environment,
/// when it started, and the stamps of the files git would read, taken
/// before it.
struct Begun<'a> {
    git_dir: &'a Path,
    common: &'a Path,
    overlay: &'a EnvOverlay,
    env: gix::ObjectId,
    start: SystemTime,
    before: Option<Vec<(PathBuf, FileStamp)>>,
}

impl<'a> Begun<'a> {
    fn now(git_dir: &'a Path, common: &'a Path, overlay: &'a EnvOverlay) -> Self {
        let env = config_env(false, overlay);
        let start = SystemTime::now();
        // The system file's path is asked of git only once the others stamp.
        let before = config_files(git_dir, git_dir, common, overlay).and_then(|mut files| {
            files.sort();
            files.dedup();
            let mut stamps = stamps_of(files)?;
            if let Some(system) = system_config(git_dir, &env, overlay)?
                && !stamps.iter().any(|(p, _)| *p == system)
            {
                stamps.push((system.clone(), file_stamp(&system)?));
                stamps.sort_by(|a, b| a.0.cmp(&b.0));
            }
            Some(stamps)
        });
        Begun {
            git_dir,
            common,
            overlay,
            env,
            start,
            before,
        }
    }

    /// The dependencies, given the files a listing's keys came from
    /// (`None`: one no stamp sees) and whether a key includes a file.
    fn finish(self, files: Option<Vec<PathBuf>>, includes: bool) -> Result<ConfigDeps, Unkept> {
        let Begun {
            git_dir,
            common,
            overlay,
            env,
            start,
            before,
        } = self;
        let mut found = files;
        if includes && found.is_some() {
            // Only the include keys' values, which name files.
            let targets = read_config(
                git_dir,
                common,
                overlay,
                &["--show-origin", "-z", "--get-regexp", INCLUDE_KEYS],
            )
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| include_files(git_dir, common, overlay, &o.stdout));
            found = found.zip(targets).map(|(mut f, t)| {
                f.extend(t);
                f
            });
        }
        let (mut stamps, mut found) = before.zip(found).ok_or(Unkept::Unseen)?;
        found.retain(|f| !is_device(f) && !stamps.iter().any(|(p, _)| p == f));
        found.sort();
        found.dedup();
        stamps.extend(stamps_of(found).ok_or(Unkept::Unseen)?);
        if stamps.iter().any(|(_, stamp)| racy(stamp, start)) {
            return Err(Unkept::Racy);
        }
        Ok(ConfigDeps {
            git_dir: git_dir.to_path_buf(),
            common: common.to_path_buf(),
            env,
            stamps,
        })
    }
}

/// A `git config` read run in `git_dir` under `overlay`, hardened as
/// every command is.
fn read_config(
    git_dir: &Path,
    common: &Path,
    overlay: &EnvOverlay,
    args: &[&str],
) -> io::Result<Output> {
    let mut c = hardened(git_dir);
    overlay.apply_to(&mut c);
    c.env("GIT_COMMON_DIR", common)
        .arg("--git-dir")
        .arg(git_dir)
        .arg("config")
        .args(args);
    let out = run(c, None)?;
    #[cfg(test)]
    tests::READ.with(|r| r.borrow_mut().push(out.stdout.clone()));
    Ok(out)
}

/// A kept [`config_hooks`] answer: what it depends on, and the hook names.
struct KeptHooks {
    deps: ConfigDeps,
    hooks: Vec<OsString>,
}

static HOOKS: Mutex<Vec<KeptHooks>> = Mutex::new(Vec::new());

/// The config keys that include another file, for `git config
/// --get-regexp`: `include.path` and `includeIf.<condition>.path`.
const INCLUDE_KEYS: &str = r"^include(if\..*)?\.path$";

/// A key no config holds (every key has a section and a name, so a dot),
/// for a listing that wants only the files git read ([`read_with_deps`]).
const NO_KEYS: &str = r"^[^.]*$";

/// The keys with no subsection (`<section>.<name>`), for `git config
/// --get-regexp`. Their names can't hold a URL or anything else a
/// subsection can (`url.<base>.insteadOf`), and nearly every config file
/// has one, so listing them names the files git read without reading a
/// value or a subsection.
const PLAIN_KEYS: &str = r"^[^.]+\.[^.]+$";

/// The keys a `--name-only --show-origin --get-regexp` listing reads:
/// `wanted` (an extended regex) with the include and plain keys, so the
/// listing names every file git read and every include, and no
/// subsection beyond `wanted`'s.
pub(crate) fn listed_keys(wanted: &str) -> String {
    format!("{wanted}|{INCLUDE_KEYS}|{PLAIN_KEYS}")
}

/// Whether `key` (as git lists it) matches [`INCLUDE_KEYS`].
fn include_key(key: &[u8]) -> bool {
    key == b"include.path"
        || (key.starts_with(b"includeif.") && key.ends_with(b".path") && key.len() >= 15)
}

/// What a `git config --name-only --show-origin -z --get-regexp` listing
/// of [`listed_keys`] says.
struct HookListing {
    /// The names its hook keys define ([`hook_key_name`]), sorted and
    /// without repeats.
    names: Vec<OsString>,
    /// Each file a key came from; `None` when a key came from neither a
    /// file nor the command line, which no stamp sees.
    files: Option<Vec<PathBuf>>,
    /// Whether a key includes another file ([`INCLUDE_KEYS`]).
    includes: bool,
}

/// Reads a `git config --name-only --show-origin -z --get-regexp` listing
/// run in `git_dir`: origins and key names in turn, NUL-terminated.
fn hook_listing(git_dir: &Path, listed: &[u8]) -> HookListing {
    let mut names = Vec::new();
    let mut files = Some(Vec::new());
    let mut includes = false;
    let fields: Vec<&[u8]> = listed.split(|b| *b == 0).collect();
    for pair in fields.chunks_exact(2) {
        let (origin, key) = (pair[0], pair[1]);
        if let Some(name) = hook_key_name(key) {
            names.push(OsString::from_vec(name.to_vec()));
        }
        includes |= include_key(key);
        match origin.strip_prefix(b"file:") {
            Some(path) => {
                if let Some(list) = files.as_mut() {
                    list.push(git_dir.join(OsStr::from_bytes(path)));
                }
            }
            None if origin == b"command line:" => {}
            None => files = None,
        }
    }
    names.sort();
    names.dedup();
    HookListing {
        names,
        files,
        includes,
    }
}

/// The files the include keys in a `git config --show-origin -z
/// --get-regexp` listing ([`INCLUDE_KEYS`]) run in `git_dir` name, read or
/// not, as git would name them, with `git_dir`'s HEAD when an `includeIf`
/// could test the branch. `None` when one can't be named
/// ([`include_target`]), or for an `includeIf` when the refs of `common`
/// are in reftable: its HEAD file is a stub that a branch switch leaves
/// as it is.
fn include_files(
    git_dir: &Path,
    common: &Path,
    overlay: &EnvOverlay,
    listed: &[u8],
) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    let fields: Vec<&[u8]> = listed.split(|b| *b == 0).collect();
    for pair in fields.chunks_exact(2) {
        let (origin, entry) = (pair[0], pair[1]);
        let (key, value) = match entry.iter().position(|b| *b == b'\n') {
            Some(at) => (&entry[..at], Some(&entry[at + 1..])),
            None => (entry, None),
        };
        let source = match origin.strip_prefix(b"file:") {
            Some(path) => Some(git_dir.join(OsStr::from_bytes(path))),
            None if origin == b"command line:" => None,
            None => return None,
        };
        files.push(include_target(source.as_deref(), value?, overlay)?);
        if key.starts_with(b"includeif.") {
            if std::fs::symlink_metadata(common.join("reftable")).is_ok() {
                return None;
            }
            files.push(git_dir.join("HEAD"));
        }
    }
    Some(files)
}

/// The file an include's `path` value names, as git resolves it: `~/` from
/// `$HOME` (absolute, as [`crate::config_files`] requires), a relative
/// path from the folder of the file that holds it (`source`). `None` for
/// any other form (`~user/`, `%(prefix)/`), a relative path outside a
/// file, or an empty value.
fn include_target(source: Option<&Path>, value: &[u8], overlay: &EnvOverlay) -> Option<PathBuf> {
    if value.is_empty() || value.starts_with(b"%(") {
        return None;
    }
    if let Some(rest) = value.strip_prefix(b"~/") {
        let home = PathBuf::from(overlay.var("HOME")?);
        return home
            .is_absolute()
            .then(|| home.join(OsStr::from_bytes(rest)));
    }
    if value.starts_with(b"~") {
        return None;
    }
    let path = Path::new(OsStr::from_bytes(value));
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    Some(source?.parent()?.join(path))
}

/// The system config file git reads when the environment doesn't name
/// one: `Some(None)` when it names one ([`crate::config_files`] stamps
/// it) or `$GIT_CONFIG_NOSYSTEM` is true; else `git var GIT_CONFIG_SYSTEM`'s
/// answer (git 2.42 and later), asked once per process and config
/// environment (`env`, [`crate::config_env`]'s digest). `None` when git
/// doesn't say (an older git, or one that failed): then nothing read under
/// it is kept. Read under `overlay`.
pub(crate) fn system_config(
    cwd: &Path,
    env: &gix::ObjectId,
    overlay: &EnvOverlay,
) -> Option<Option<PathBuf>> {
    static KNOWN: Mutex<Vec<(gix::ObjectId, PathBuf)>> = Mutex::new(Vec::new());
    let var = |name: &str| overlay.var(name).filter(|v| !v.is_empty());
    let true_bool = |v: OsString| {
        let v = v.to_string_lossy().to_ascii_lowercase();
        matches!(v.as_str(), "true" | "yes" | "on") || v.parse::<i64>().is_ok_and(|n| n != 0)
    };
    if var("GIT_CONFIG_SYSTEM").is_some() || var("GIT_CONFIG_NOSYSTEM").is_some_and(true_bool) {
        return Some(None);
    }
    if let Ok(list) = KNOWN.lock()
        && let Some((_, path)) = list.iter().find(|(e, _)| e == env)
    {
        return Some(Some(path.clone()));
    }
    let mut c = hardened(cwd);
    overlay.apply_to(&mut c);
    c.args(["var", "GIT_CONFIG_SYSTEM"]);
    let out = run(c, None).ok().filter(|o| o.status.success())?;
    let path = String::from_utf8(out.stdout).ok()?;
    let path = path.trim_end_matches('\n');
    if path.is_empty() {
        return None;
    }
    let path = cwd.join(path);
    if let Ok(mut list) = KNOWN.lock() {
        list.push((*env, path.clone()));
    }
    Some(Some(path))
}

/// The config keys that define a hook, for `git config --name-only -z
/// --get-regexp`.
pub const HOOK_KEYS: &str = r"^hook\..*\.(command|event|enabled)$";

/// The hook names in `git config --name-only -z --get-regexp` output for
/// [`HOOK_KEYS`], sorted and without repeats.
pub fn hook_names(listed: &[u8]) -> Vec<OsString> {
    // Names as bytes: one that isn't UTF-8 is switched off all the same.
    let mut names: Vec<OsString> = listed
        .split(|b| *b == 0 || *b == b'\n')
        .filter_map(hook_key_name)
        .map(|name| OsString::from_vec(name.to_vec()))
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The hook a config key that matches [`HOOK_KEYS`] defines: the name
/// between `hook.` and the last dot, of a key ending `.command`, `.event`
/// or `.enabled`. `None` for any other key.
fn hook_key_name(key: &[u8]) -> Option<&[u8]> {
    let rest = key.strip_prefix(b"hook.")?;
    let dot = rest.iter().rposition(|b| *b == b'.')?;
    matches!(&rest[dot + 1..], b"command" | b"event" | b"enabled").then_some(&rest[..dot])
}

/// Forgets every hooks answer, for [`crate::fresh_reads`].
pub(crate) fn forget_answers() {
    if let Ok(mut list) = HOOKS.lock() {
        list.clear();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    thread_local! {
        /// What each config read on this thread printed.
        pub(crate) static READ: std::cell::RefCell<Vec<Vec<u8>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn fields(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (origin, entry) in entries {
            out.extend_from_slice(origin.as_bytes());
            out.push(0);
            out.extend_from_slice(entry.as_bytes());
            out.push(0);
        }
        out
    }

    /// A `--name-only` listing gives the names its hook keys define, the
    /// files its keys came from, and whether a key includes another file;
    /// no files when a key comes from something no stamp sees.
    #[test]
    fn a_hooks_listing_names_its_hooks_and_the_files_keys_came_from() {
        let git_dir = Path::new("/r/.git");
        let listing = |entries: &[(&str, &str)]| hook_listing(git_dir, &fields(entries));
        let read = listing(&[
            ("file:/r/.git/config", "hook.x.command"),
            ("file:/r/.git/config", "hook.Y.z.event"),
            ("file:/r/.git/config", "hook.Q.enabled"),
            ("file:/r/.git/config", "hook.command"),
            ("file:/r/.git/config", "hooks.x.command"),
            ("file:/r/.git/config", "hook.w.run"),
            ("command line:", "core.hookspath"),
            ("file:/r/.git/sub/inc.cfg", "hook.x.event"),
            ("file:rel.cfg", "a.b"),
        ]);
        assert_eq!(read.names, ["Q", "Y.z", "x"]);
        assert!(!read.includes);
        assert_eq!(
            read.files.expect("every file named"),
            [
                "/r/.git/config",
                "/r/.git/config",
                "/r/.git/config",
                "/r/.git/config",
                "/r/.git/config",
                "/r/.git/config",
                "/r/.git/sub/inc.cfg",
                "/r/.git/rel.cfg",
            ]
            .map(PathBuf::from)
        );
        for key in [
            "include.path",
            "includeif.onbranch:main.path",
            "includeif..path",
        ] {
            assert!(listing(&[("file:/r/.git/config", key)]).includes, "{key}");
        }
        for key in ["includeif.path", "include.paths", "xinclude.path"] {
            assert!(!listing(&[("file:/r/.git/config", key)]).includes, "{key}");
        }
        // Names are still read from a listing whose files can't all be named.
        let read = listing(&[
            ("standard input:", "a.b"),
            ("file:/r/.git/config", "hook.late.command"),
        ]);
        assert_eq!((read.names, read.files), (vec!["late".into()], None));
    }

    /// The include keys' paths name their targets as git resolves them,
    /// with HEAD for an `includeIf`; none when one can't be named.
    #[test]
    fn include_keys_name_their_targets_or_nothing_is_kept() {
        let git_dir = Path::new("/r/.git");
        let files = |entries: &[(&str, &str)]| {
            include_files(git_dir, git_dir, &EnvOverlay::default(), &fields(entries))
        };
        let mut named = files(&[
            ("file:/r/.git/config", "include.path\nsub/inc.cfg"),
            ("file:rel.cfg", "includeif.onbranch:main.path\n/abs/b.cfg"),
            ("file:/r/.git/sub/inc.cfg", "include.path\n../more.cfg"),
        ])
        .expect("every target named");
        named.sort();
        assert_eq!(
            named,
            [
                "/abs/b.cfg",
                "/r/.git/HEAD",
                "/r/.git/sub/../more.cfg",
                "/r/.git/sub/inc.cfg",
            ]
            .map(PathBuf::from)
        );
        if let Some(home) = std::env::var_os("HOME").filter(|h| Path::new(h).is_absolute()) {
            let named = files(&[("file:/r/.git/config", "include.path\n~/x.cfg")]);
            assert_eq!(named, Some(vec![PathBuf::from(home).join("x.cfg")]));
        }
        for entries in [
            &[("file:/r/.git/config", "include.path\n%(prefix)/x.cfg")][..],
            &[("file:/r/.git/config", "include.path\n~bob/x.cfg")],
            &[("file:/r/.git/config", "include.path")],
            &[("file:/r/.git/config", "include.path\n")],
            &[("command line:", "include.path\nrelative.cfg")],
            &[("blob:HEAD:.gitconfig", "include.path\n/abs.cfg")],
        ] {
            assert!(files(entries).is_none(), "{entries:?}");
        }
    }

    /// GITIDENT: a value read with its dependencies holds while every
    /// config file it depends on (an include's target created later
    /// included) stamps as it did and the config environment is the same;
    /// none is taken from a file changed too close to the read, and the
    /// read's own error is returned. Everything runs under an overlay
    /// naming a scratch HOME and global file: no user's config is read.
    #[test]
    fn a_value_read_with_its_dependencies_holds_until_one_changes() {
        let scratch = std::env::temp_dir().join(format!(
            "mdkg-config-deps-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join("home")).unwrap();
        let scratch = std::fs::canonicalize(&scratch).unwrap();
        let repo = scratch.join("repo");
        let global = scratch.join("global.cfg");
        std::fs::write(&global, "[user]\n\tname = A\n").unwrap();
        let init = std::process::Command::new(&crate::git_program().0)
            .env_clear()
            .env("PATH", &crate::git_program().1)
            .env("HOME", scratch.join("home"))
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["init", "-q"])
            .arg(&repo)
            .status()
            .unwrap();
        assert!(init.success());
        let overlay = EnvOverlay::default()
            .set("HOME", scratch.join("home"))
            .remove("XDG_CONFIG_HOME")
            .set("GIT_CONFIG_GLOBAL", &global)
            .set("GIT_CONFIG_NOSYSTEM", "1")
            .remove("GIT_CONFIG_SYSTEM");
        let settle = || std::thread::sleep(Duration::from_millis(150));
        let deps = || {
            let (value, deps) = read_with_deps(&repo, &overlay, || Ok(7)).unwrap();
            assert_eq!(value, 7);
            deps
        };
        settle();
        let held = deps().expect("kept");
        assert!(held.unchanged(&repo, &overlay));
        assert!(
            !held.unchanged(
                &repo,
                &overlay.clone().set("GIT_CONFIG_GLOBAL", "/dev/null")
            ),
            "another config environment"
        );
        // Another repository's folder (F9): its files stamp as they did.
        let other = scratch.join("other");
        std::fs::create_dir_all(other.join("home")).unwrap();
        let git = |args: &[&str], at: &Path| {
            let ok = std::process::Command::new(&crate::git_program().0)
                .env_clear()
                .env("PATH", &crate::git_program().1)
                .env("HOME", scratch.join("home"))
                .env("GIT_CONFIG_GLOBAL", &global)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .arg("-C")
                .arg(at)
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "{args:?}");
        };
        git(&["init", "-q", "other"], &scratch);
        assert!(!held.unchanged(&other, &overlay), "another repository");
        std::fs::write(&global, "[user]\n\tname = B\n").unwrap();
        assert!(!held.unchanged(&repo, &overlay), "the global file changed");
        // An include whose target doesn't exist yet.
        let config = repo.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[include]\n\tpath = later.cfg\n");
        std::fs::write(&config, text).unwrap();
        settle();
        let held = deps().expect("kept");
        std::fs::write(repo.join(".git/later.cfg"), "[user]\n\tname = C\n").unwrap();
        assert!(
            !held.unchanged(&repo, &overlay),
            "the include's target appeared"
        );
        // Racy: changed just now.
        assert_eq!(
            deps().unwrap_err(),
            Unkept::Racy,
            "a file changed too close to the read"
        );
        // A linked global file no stamp sees: nothing is asked of git but
        // the read (F8).
        let linked = scratch.join("linked.cfg");
        std::os::unix::fs::symlink(&global, &linked).unwrap();
        settle();
        let runs = crate::git_runs();
        let unseen = read_with_deps(
            &repo,
            &overlay.clone().set("GIT_CONFIG_GLOBAL", &linked),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(unseen.1.unwrap_err(), Unkept::Unseen);
        assert_eq!(crate::git_runs() - runs, 0, "no listing for a link");
        // An include no stamp sees, found by the listing.
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str("[include]\n\tpath = ~nobody/x.cfg\n");
        std::fs::write(&config, text).unwrap();
        settle();
        assert_eq!(deps().unwrap_err(), Unkept::Unseen, "an include of ~user/");
        let refused = read_with_deps(&repo, &overlay, || -> io::Result<()> {
            Err(io::Error::other("the read failed"))
        });
        assert_eq!(refused.unwrap_err().to_string(), "the read failed");
        std::fs::remove_dir_all(&scratch).ok();
    }

    /// Git's racy-clean rule: a stamp is racy unless both its times are
    /// older than the read's start by the timestamp's granularity.
    #[test]
    fn a_stamp_changed_close_to_the_read_is_racy() {
        let start = SystemTime::UNIX_EPOCH + Duration::new(1_000, 500_000_000);
        let stamp = |m: (i64, i64), c: (i64, i64)| Some((1, 1, 10, m.0, m.1, c.0, c.1));
        let old = (999, 100);
        assert!(!racy(&None, start), "a missing file");
        assert!(!racy(&stamp(old, old), start));
        // Nanosecond timestamps: within 50 ms of the start, or after it.
        assert!(!racy(&stamp(old, (1_000, 449_999_999)), start));
        assert!(racy(&stamp(old, (1_000, 450_000_000)), start));
        assert!(
            racy(&stamp((1_000, 500_000_000), old), start),
            "the same tick"
        );
        assert!(racy(&stamp((1_001, 1), old), start), "after it");
        // Whole-second timestamps: within the two seconds before.
        assert!(!racy(&stamp((998, 0), (998, 0)), start));
        assert!(racy(&stamp((999, 0), (998, 0)), start));
        assert!(racy(&stamp((998, 0), (1_000, 0)), start));
    }
}
