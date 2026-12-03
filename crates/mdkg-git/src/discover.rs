//! Where a folder's worktree and git folders are, found in-process as
//! `git rev-parse --path-format=absolute --git-dir --git-common-dir
//! --show-toplevel --show-object-format` finds them in the common case, so
//! opening a worktree starts no `git`.
//!
//! The layouts answered here: a worktree whose `.git` is a folder, or a
//! `gitdir:` file (a linked worktree, a submodule, a separate git folder),
//! with or without a `core.worktree` setting. That setting can point the
//! worktree somewhere else, so it's resolved exactly as git resolves it
//! ([`worktree`]): read from the repository's own config and, under
//! `extensions.worktreeConfig`, its per-worktree config, never from the
//! global config or the environment (git's command for this clears
//! `GIT_WORK_TREE` and the `-c` variables too); relative to the git
//! folder; the last value winning; every occurrence checked as git checks
//! it. A setting git can't use (an empty one, a folder that isn't there,
//! `core.bare` too, a value git can't read) is refused here, as git
//! refuses it; the worktree check then checks the answer as it checks
//! git's.
//!
//! Only config this understands fully is answered here (root ruling
//! TRUST-FALLBACK: when unsure, git decides). Anything else is left to
//! git, which answers as before: `None` sends the caller there. That
//! covers, with `core.worktree` applied, an include or `includeIf` in a
//! config file git reads for these keys (with none applied, included
//! files are read as before), an extension git doesn't know, a bare repository, a `core.bare`
//! setting with no `core.worktree`, an unknown repository format or object
//! format, a folder another user owns (git's `safe.directory`), and
//! `$GIT_CEILING_DIRECTORIES` or `$GIT_DISCOVERY_ACROSS_FILESYSTEM` set,
//! which git honours. Every answer still goes through the worktree check's
//! structural checks.

use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::{cell::RefCell, fs};

use crate::config::ReplayConfig;
use crate::{Checkout, WorktreeTrust, failure};

/// What [`locate`] finds: the git folder, common folder, top folder (all
/// canonical) and object format (`sha1`, `sha256`), or why git would find
/// no worktree there.
pub(crate) type Found = Result<(PathBuf, PathBuf, PathBuf, String), String>;

#[derive(Clone, Copy)]
enum ConfigRead<'a> {
    Process,
    Scoped,
    Replay {
        trust: &'a WorktreeTrust,
        snapshots: &'a ReplayConfig,
    },
}

thread_local! {
    static INCLUDE_HOME: RefCell<Option<Option<PathBuf>>> = const { RefCell::new(None) };
}

/// Use the caller's home for Git config includes during this request.
/// An absent home leaves home-relative includes unresolved.
pub fn with_include_home<T>(home: Option<&Path>, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<Option<PathBuf>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            INCLUDE_HOME.replace(self.0.take());
        }
    }
    let _restore = Restore(INCLUDE_HOME.replace(Some(home.map(Path::to_path_buf))));
    f()
}

/// What [`locate`] finds for the worktree `dir` is in, or `None` when git
/// should answer.
pub(crate) fn locate(dir: &Path) -> Option<Found> {
    // git honours these; its own test switch for ownership too. A
    // request answers from its caller's inputs, never this process's
    // environment ([`crate::with_discovery_overridden`]).
    if crate::discovery_overridden() {
        return None;
    }
    let start = fs::canonicalize(dir).ok()?;
    locate_in(&start, start.ancestors(), None, ConfigRead::Process)
}

/// Replay uses the caller's discovery inputs and bounded config snapshots.
pub(crate) fn locate_for_replay(
    dir: &Path,
    trust: &WorktreeTrust,
    snapshots: &ReplayConfig,
) -> Option<Found> {
    if crate::REQUEST_DISCOVERY.get().unwrap_or_default() {
        return None;
    }
    let start = fs::canonicalize(dir).ok()?;
    locate_in(
        &start,
        start.ancestors(),
        None,
        ConfigRead::Replay { trust, snapshots },
    )
}

/// Check that locating a directory and its reported top describes the same
/// checkout before applying the caller's pins and structural checks.
pub(crate) fn check_checkout(
    dir: &Path,
    trust: &WorktreeTrust,
    locate: impl Fn(&Path) -> io::Result<(PathBuf, PathBuf, PathBuf, String)>,
    common_worktree: impl FnOnce(&Path) -> Option<PathBuf>,
) -> io::Result<(PathBuf, Checkout)> {
    let found = locate(dir)?;
    let real = fs::canonicalize(dir);
    let (git_dir, _, top, _) = &found;
    if real.as_ref().ok() != Some(top) {
        let (again, _, again_top, _) = locate(top)?;
        if &again != git_dir || &again_top != top {
            return Err(failure(format!(
                "{}: git reads it as part of {} through {}, which that folder's own .git doesn't name",
                dir.display(),
                top.display(),
                git_dir.display()
            )));
        }
    }
    let real = real.unwrap_or_else(|_| dir.to_path_buf());
    let checkout = crate::validate_checkout(&real, trust, found, common_worktree)?;
    Ok((real, checkout))
}

/// Find the checkout containing `dir` if it leads to the given canonical
/// git common directory. This read never starts Git, including for a
/// layout it cannot resolve. A checkout that points to `common` but
/// needs Git to interpret its layout is refused. Discovery overrides and
/// home-relative includes only use inputs supplied in a request scope.
pub fn worktree_in_common(dir: &Path, common: &Path) -> std::io::Result<Option<PathBuf>> {
    let start = fs::canonicalize(dir)?;
    locate_in(&start, start.ancestors(), Some(common), ConfigRead::Scoped)
        .map(|found| found.map(|(_, _, top, _)| top).map_err(crate::failure))
        .transpose()
}

/// Look only at this named, canonical top. No ancestor discovery, Git
/// subprocess or environment override is involved.
pub(crate) fn at_top(top: &Path) -> Option<Found> {
    locate_in(top, std::iter::once(top), None, ConfigRead::Process)
}

fn locate_in<'a>(
    start: &Path,
    candidates: impl Iterator<Item = &'a Path>,
    expected_common: Option<&Path>,
    config: ConfigRead<'_>,
) -> Option<Found> {
    let device = fs::metadata(start).ok()?.dev();
    let uid = rustix::process::geteuid().as_raw();
    for top in candidates {
        // For a scoped lookup, still check which common dir a candidate
        // beyond the filesystem boundary leads to before refusing it.
        let same_device = fs::metadata(top).ok()?.dev() == device;
        if !same_device && expected_common.is_none() {
            return None;
        }
        // A folder that is itself a git folder (a bare repository, or the
        // inside of `.git`): git's own rules.
        if is_git_dir(top) || top.file_name().is_some_and(|n| n == ".git") {
            return None;
        }
        let entry = top.join(".git");
        let Ok(kind) = fs::symlink_metadata(&entry) else {
            continue;
        };
        let symlink = kind.file_type().is_symlink();
        let replay_link = symlink && matches!(config, ConfigRead::Replay { .. });
        if replay_link
            && let ConfigRead::Replay { trust, .. } = config
            && (trust.common.is_some() || trust.worktree.is_some())
        {
            return Some(Err("a pinned checkout cannot use a symlinked .git".into()));
        }
        let kind = if symlink && (expected_common.is_some() || replay_link) {
            let Ok(target) = fs::metadata(&entry) else {
                // Git continues the search when the link cannot be followed.
                continue;
            };
            if replay_link && !target.is_dir() {
                return None;
            }
            target.file_type()
        } else {
            kind.file_type()
        };
        let git_dir = if kind.is_dir() {
            entry
        } else if kind.is_file() {
            let text = crate::read_capped(&entry, 4096).ok()?;
            let text = String::from_utf8(text).ok()?;
            let named = text
                .trim_end_matches(['\n', '\r'])
                .strip_prefix("gitdir: ")?;
            top.join(named)
        } else if expected_common.is_some() {
            // A special file does not mark the end of the ancestor search.
            continue;
        } else {
            // A link or anything else: git's rules.
            return None;
        };
        let git_dir = fs::canonicalize(git_dir).ok()?;
        // Another user's worktree or git folder: git's `safe.directory`.
        let owned = |p: &Path| fs::metadata(p).is_ok_and(|m| m.uid() == uid);
        let owner_matches = owned(top) && owned(&git_dir);
        if !is_git_dir(&git_dir) {
            // Git keeps walking past a directory with incomplete metadata.
            if expected_common.is_some() && kind.is_dir() {
                continue;
            }
            return None;
        }
        if !owner_matches && expected_common.is_none() {
            return None;
        }
        let common = match crate::read_capped(&git_dir.join("commondir"), 4096) {
            Ok(text) => {
                let text = String::from_utf8(text).ok()?;
                fs::canonicalize(git_dir.join(text.trim_end_matches(['\n', '\r']))).ok()?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => git_dir.clone(),
            Err(_) => return None,
        };
        if expected_common.is_some_and(|expected| expected != common) {
            return None;
        }
        if let ConfigRead::Replay { trust, .. } = config {
            let mismatched = |pin: &Path, found: &Path| {
                !pin.is_absolute() || fs::canonicalize(pin).as_deref().unwrap_or(pin) != found
            };
            if (replay_link && git_dir != common)
                || trust
                    .common
                    .as_deref()
                    .is_some_and(|pin| mismatched(pin, &common))
                || trust
                    .worktree
                    .as_deref()
                    .is_some_and(|pin| mismatched(pin, top))
            {
                return Some(Err(
                    "checkout does not meet intent replay's worktree trust".into()
                ));
            }
        }
        let uncertain = || {
            expected_common.map(|_| {
                Err(format!(
                    "{} points to {} but its worktree cannot be resolved in process",
                    top.display(),
                    common.display()
                ))
            })
        };
        if !owner_matches
            || (expected_common.is_some()
                && (!same_device || symlink || crate::REQUEST_DISCOVERY.get().unwrap_or_default()))
        {
            return uncertain();
        }
        let has_common = git_dir.join("commondir").exists();
        let settings = match settings(&common, &git_dir, has_common, config) {
            Some(Ok(settings)) => settings,
            Some(Err(why)) => return Some(Err(why)),
            None => return uncertain(),
        };
        let top = match settings.worktree {
            None => top.to_path_buf(),
            Some(value) => match worktree(&git_dir, value) {
                Ok(top) => top,
                Err(why) => return Some(Err(why)),
            },
        };
        return Some(Ok((git_dir, common, top, settings.format)));
    }
    None
}

/// What git takes for a git folder: a `HEAD` file and `objects` and
/// `refs` folders (here or, for a linked worktree, through `commondir`).
fn is_git_dir(dir: &Path) -> bool {
    let has_dirs = |d: &Path| d.join("objects").is_dir() && d.join("refs").is_dir();
    dir.join("HEAD").is_file() && (has_dirs(dir) || dir.join("commondir").is_file())
}

/// The folder a `core.worktree` of `value` names for the git folder
/// `git_dir`, as git finds it: relative to the git folder (git changes
/// into it, so links resolve before `..`), `~` not expanded. One git
/// can't use, empty, missing or not a folder, is refused.
fn worktree(git_dir: &Path, value: String) -> Result<PathBuf, String> {
    if value.is_empty() {
        return Err("core.worktree is empty, so git finds no worktree".into());
    }
    let named = git_dir.join(&value);
    match fs::canonicalize(&named) {
        Ok(top) if top.is_dir() => Ok(top),
        Ok(_) => Err(format!("core.worktree names {value}, which isn't a folder")),
        Err(e) => Err(format!(
            "core.worktree names {value}, which git can't reach ({e})"
        )),
    }
}

/// What a git folder's own config says about the worktree.
struct Settings {
    /// The object format.
    format: String,
    /// The `core.worktree` git applies here, unresolved.
    worktree: Option<String>,
}

/// What a config file says about where its worktree is.
#[derive(Default)]
struct Topology {
    /// The last `core.worktree`.
    worktree: Option<String>,
    /// The last `core.bare`.
    bare: Option<bool>,
}

/// What the git folder's config says, when it's config this understands
/// fully; an error for config git refuses. `None` for anything this
/// leaves to git, which then decides (root ruling TRUST-FALLBACK: when
/// unsure, git answers, never a guess): with `core.worktree` applied, an
/// include or `includeIf` in a file git reads here; with none applied,
/// an included file that sets a key that could move the worktree or the
/// format, as before; with `core.worktree` applied, any extension but
/// `worktreeConfig` and `objectFormat`; an extension git doesn't know, or
/// `compatObjectFormat`, or a value of one
/// this doesn't read, a `core.bare` set with no `core.worktree` applied,
/// a per-worktree config that names the format, or a format this doesn't
/// know.
///
/// git reads `core.worktree` and `core.bare` from the common config, and
/// applies them only for the main worktree or a separate git folder;
/// under `extensions.worktreeConfig`, also from the git folder's
/// `config.worktree`, which wins, and then for a linked worktree too. It
/// refuses the whole config for any one value it can't read, applied or
/// not: a `core.bare` or `extensions.worktreeConfig` that isn't a
/// boolean, or a `core.worktree` with no value.
fn settings(
    common: &Path,
    git_dir: &Path,
    has_common: bool,
    config: ConfigRead<'_>,
) -> Option<Result<Settings, String>> {
    let mut version = 0u32;
    let mut format = "sha1".to_owned();
    let mut per_worktree = false;
    let mut shared = Topology::default();
    let mut own = Topology::default();
    // The first value git refuses.
    let mut invalid: Option<String> = None;
    // An extension git reads only in a version 1 repository.
    let mut v1_only = false;
    // An extension other than `worktreeConfig` and `objectFormat`.
    let mut other_extension = false;
    // Include directives, with the file each is in.
    let mut includes: Vec<(PathBuf, String)> = Vec::new();
    let common_file = common.join("config");
    let common_entries = match read_entries(&common_file, config, true)? {
        Ok(entries) => entries,
        Err(why) => return Some(Err(why)),
    };
    for (key, value) in common_entries {
        if is_include(&key) {
            includes.push((common_file.clone(), value.unwrap_or_default()));
            continue;
        }
        let value = value.as_deref();
        v1_only |= matches!(
            key.as_str(),
            "extensions.objectformat"
                | "extensions.compatobjectformat"
                | "extensions.noop-v1"
                | "extensions.refstorage"
                | "extensions.relativeworktrees"
        );
        match key.as_str() {
            "core.repositoryformatversion" => version = value?.parse().ok()?,
            // Every occurrence, exactly as git spells it (case matters):
            // anything else is git's to refuse (review V5 F9).
            "extensions.objectformat" => match value? {
                known @ ("sha1" | "sha256") => format = known.to_owned(),
                _ => return None,
            },
            "extensions.worktreeconfig" => match boolean(value) {
                Some(on) => per_worktree = on,
                None => {
                    invalid.get_or_insert_with(|| {
                        "extensions.worktreeConfig isn't a boolean git reads".into()
                    });
                }
            },
            key if key.starts_with("extensions.") => {
                other_extension = true;
                known_extension(key, value)?;
            }
            key => topology(&mut shared, &mut invalid, key, value),
        }
    }
    if version > 1 || (version == 0 && v1_only) || !matches!(format.as_str(), "sha1" | "sha256") {
        return None;
    }
    // The per-worktree config, read only under the extension, as git
    // reads it: the main worktree's is in the common folder, a linked
    // one's in its own. It may set anything but the format.
    let per_worktree_file = git_dir.join("config.worktree");
    if per_worktree && fs::symlink_metadata(&per_worktree_file).is_ok() {
        let worktree_entries = match read_entries(&per_worktree_file, config, false)? {
            Ok(entries) => entries,
            Err(why) => return Some(Err(why)),
        };
        for (key, value) in worktree_entries {
            if is_include(&key) {
                includes.push((per_worktree_file.clone(), value.unwrap_or_default()));
                continue;
            }
            format_key(&key)?;
            topology(&mut own, &mut invalid, &key, value.as_deref());
        }
    }
    if let Some(why) = invalid {
        return Some(Err(why));
    }
    let mut applied = Topology::default();
    // A `core.bare` true that git doesn't apply here: left to git when no
    // `core.worktree` applies, as before.
    let mut bare_elsewhere = false;
    if !has_common || per_worktree {
        applied = shared;
    } else {
        bare_elsewhere = shared.bare == Some(true);
    }
    if per_worktree {
        applied.worktree = own.worktree.or(applied.worktree);
        applied.bare = own.bare.or(applied.bare);
    }
    let Some(worktree) = applied.worktree else {
        // No `core.worktree`: a `core.bare` is git's, and the included
        // files are read as before.
        let mut budget = MAX_FILES;
        for (from, value) in &includes {
            if let Err(why) = included_moves_nothing(from, value, 1, &mut budget, config)? {
                return Some(Err(why));
            }
        }
        return (!bare_elsewhere && applied.bare != Some(true)).then_some(Ok(Settings {
            format,
            worktree: None,
        }));
    };
    // With `core.worktree` applied, an include could make git refuse the
    // config in ways this doesn't model (an `includeIf` condition, a
    // value git refuses there): git decides, as before (TRUST-FALLBACK).
    // Likewise any extension but `worktreeConfig` and `objectFormat`: the
    // in-process answer covers only that minimal allowlist.
    if !includes.is_empty() || other_extension {
        return None;
    }
    if applied.bare == Some(true) {
        return Some(Err(
            "core.bare and core.worktree are both set, so git finds no worktree".into(),
        ));
    }
    Some(Ok(Settings {
        format,
        worktree: Some(worktree),
    }))
}

/// Whether `key` is an include directive (`include.path`,
/// `includeIf.<condition>.path`).
fn is_include(key: &str) -> bool {
    key == "include.path" || (key.starts_with("includeif.") && key.ends_with(".path"))
}

/// `Some` for an extension git 2.50 knows, with a value this reads as
/// git does (the format and `worktreeConfig` are read by the caller), for
/// a config with no `core.worktree` applied; `None` for anything else,
/// `compatObjectFormat` included, which git decides. With `core.worktree`
/// applied, every extension but those two goes to git.
fn known_extension(key: &str, value: Option<&str>) -> Option<()> {
    let known = match key {
        "extensions.noop" | "extensions.noop-v1" | "extensions.partialclone" => value.is_some(),
        "extensions.preciousobjects" | "extensions.relativeworktrees" => boolean(value).is_some(),
        "extensions.refstorage" => matches!(value, Some("files" | "reftable")),
        _ => false,
    };
    known.then_some(())
}

/// Reads one entry's `core.worktree` or `core.bare` into `into`, checking
/// every occurrence as git does: the first value git refuses goes to
/// `invalid`.
fn topology(into: &mut Topology, invalid: &mut Option<String>, key: &str, value: Option<&str>) {
    match key {
        "core.worktree" => match value {
            Some(value) => into.worktree = Some(value.to_owned()),
            None => {
                invalid.get_or_insert_with(|| "core.worktree has no value".into());
            }
        },
        "core.bare" => match boolean(value) {
            Some(bare) => into.bare = Some(bare),
            None => {
                invalid.get_or_insert_with(|| "core.bare isn't a boolean git reads".into());
            }
        },
        _ => {}
    }
}

/// A config boolean as git reads one (`git_config_bool`): no value, or
/// `true`, `yes`, `on` (any case) is true; empty, `false`, `no`, `off` is
/// false; otherwise an integer as git reads one ([`int`]), true unless
/// 0. `None` for a value git refuses.
pub(crate) fn boolean(value: Option<&str>) -> Option<bool> {
    let Some(value) = value else {
        return Some(true);
    };
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" => Some(true),
        "false" | "no" | "off" | "" => Some(false),
        _ => int(value).map(|n| n != 0),
    }
}

/// An `int` as git's config reads one (`git_parse_signed` with `INT_MAX`):
/// `strtoimax` in base 0 (leading white space, a sign, `0x` for hex, a
/// leading `0` for octal), then an optional unit `k`, `m` or `g` (any
/// case, times 1024 each), in `int`'s range after the unit. `None` for
/// anything else.
fn int(value: &str) -> Option<i64> {
    let max = i64::from(i32::MAX);
    let rest = value.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, rest) = match rest.as_bytes().first() {
        Some(b'-') => (true, &rest[1..]),
        Some(b'+') => (false, &rest[1..]),
        _ => (false, rest),
    };
    let hex = (rest.starts_with("0x") || rest.starts_with("0X"))
        && rest[2..].starts_with(|c: char| c.is_ascii_hexdigit());
    let (radix, digits) = if hex {
        (16, &rest[2..])
    } else if rest.starts_with('0') {
        (8, rest)
    } else {
        (10, rest)
    };
    let len = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    if len == 0 {
        return None;
    }
    // strtoimax's range, then git's.
    let magnitude = i128::from_str_radix(&digits[..len], radix).ok()?;
    let parsed = if negative { -magnitude } else { magnitude };
    let parsed = i64::try_from(parsed).ok()?;
    let factor = match &digits[len..] {
        "" => 1,
        "k" | "K" => 1024,
        "m" | "M" => 1024 * 1024,
        "g" | "G" => 1024 * 1024 * 1024,
        _ => return None,
    };
    if (parsed < 0 && (-max - 1) / factor > parsed) || (parsed > 0 && max / factor < parsed) {
        return None;
    }
    Some(parsed * factor)
}

/// git's own limit on nested includes.
const MAX_DEPTH: usize = 10;

/// How many included files one discovery reads at most.
const MAX_FILES: usize = 32;

/// `Some` when the file an include written `value` in `from` names, and
/// the files it includes, set nothing that could change where the
/// worktree is or the format, whatever an `includeIf` condition says (the
/// reading with no `core.worktree` applied, unchanged from before): a
/// missing file sets nothing. `None`, which leaves the answer to git, for
/// one that sets `core.worktree`, a `core.bare` other than `false` or a
/// format key, or that can't be placed or read as git does.
fn included_moves_nothing(
    from: &Path,
    value: &str,
    depth: usize,
    budget: &mut usize,
    config: ConfigRead<'_>,
) -> Option<Result<(), String>> {
    if depth > MAX_DEPTH {
        return None;
    }
    *budget = budget.checked_sub(1)?;
    let path = include_path(from, value, matches!(config, ConfigRead::Process))?;
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(Ok(())),
        _ => {}
    }
    let entries = match read_entries(&path, config, false)? {
        Ok(entries) => entries,
        Err(why) => return Some(Err(why)),
    };
    for (key, value) in entries {
        if is_include(&key) {
            if let Err(why) = included_moves_nothing(
                &path,
                value.as_deref().unwrap_or_default(),
                depth + 1,
                budget,
                config,
            )? {
                return Some(Err(why));
            }
            continue;
        }
        format_key(&key)?;
        match key.as_str() {
            "core.worktree" => return None,
            "core.bare" if value.as_deref() != Some("false") => return None,
            _ => {}
        }
    }
    Some(Ok(()))
}

/// Where git looks for an include written `value` in the config file at
/// `from`: `~/` from the caller's home, a relative path from the including
/// file's folder. Legacy discovery outside a request can use process HOME.
pub(crate) fn include_path(from: &Path, value: &str, allow_process_home: bool) -> Option<PathBuf> {
    if value.is_empty() || value.starts_with("%(") {
        return None;
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return INCLUDE_HOME.with_borrow(|home| match home {
            Some(home) => home.as_ref().map(|home| home.join(rest)),
            None if allow_process_home => Some(PathBuf::from(std::env::var_os("HOME")?).join(rest)),
            None => None,
        });
    }
    if value.starts_with('~') {
        return None;
    }
    let named = Path::new(value);
    if named.is_absolute() {
        Some(named.to_path_buf())
    } else {
        Some(from.parent()?.join(named))
    }
}

/// `None` for a key outside the common config that names the repository's
/// format: git reads those from the common config alone, so one elsewhere
/// is left to git rather than guessed at.
fn format_key(key: &str) -> Option<()> {
    (key != "core.repositoryformatversion" && !key.starts_with("extensions.")).then_some(())
}

type ConfigEntries = Vec<(String, Option<String>)>;

/// The entries of the config file at `path`, keys lowercased as git lists
/// them and values `None` for a key with no `=`; includes not followed.
/// `None` for one that's missing, exceeds the cap, can't be read or parsed,
/// or has a non-UTF-8 value that discovery needs to interpret.
fn read_entries(
    path: &Path,
    config: ConfigRead<'_>,
    own_config: bool,
) -> Option<Result<ConfigEntries, String>> {
    let parsed;
    let snapshot;
    let listing = if let ConfigRead::Replay { snapshots, .. } = config {
        snapshot = match snapshots.read(path, own_config) {
            Ok(listing) => listing?,
            Err(e) => return Some(Err(e.to_string())),
        };
        snapshot.as_slice()
    } else {
        let cap = crate::KEPT_CONFIG_LIMIT;
        let bytes = crate::read_capped(path, cap + 1).ok()?;
        if bytes.len() as u64 > cap {
            return None;
        }
        parsed = crate::config::listing(&bytes).ok()?;
        parsed.as_slice()
    };
    let mut entries = Vec::new();
    for (key, value) in crate::config::entries(listing) {
        let affects_discovery = matches!(
            key,
            b"core.bare" | b"core.worktree" | b"core.repositoryformatversion" | b"include.path"
        ) || key.starts_with(b"extensions.")
            || (key.starts_with(b"includeif.") && key.ends_with(b".path"));
        if matches!(config, ConfigRead::Replay { .. }) && !affects_discovery {
            continue;
        }
        let key = std::str::from_utf8(key).ok()?.to_owned();
        let value = match value {
            Some(value) => Some(std::str::from_utf8(value).ok()?.to_owned()),
            None => None,
        };
        entries.push((key, value));
    }
    Some(Ok(entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    /// git's own answer, canonical.
    fn gits(dir: &Path) -> (PathBuf, PathBuf, PathBuf, String) {
        let out = git(
            dir,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
                "--show-toplevel",
                "--show-object-format",
            ],
        );
        let f: Vec<&str> = out.lines().collect();
        let c = |p: &str| fs::canonicalize(p).unwrap();
        (c(f[0]), c(f[1]), c(f[2]), f[3].to_owned())
    }

    fn scratch() -> Scratch {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mdkg-git-discover-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Scratch(fs::canonicalize(dir).unwrap())
    }

    fn commit(dir: &Path) {
        fs::create_dir_all(dir.join("sub/deeper")).unwrap();
        fs::write(dir.join("sub/deeper/a.md"), "a\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "-q", "-m", "one"]);
    }

    #[test]
    fn an_unresolved_checkout_of_the_expected_common_dir_is_refused() {
        let s = scratch();
        let top = s.0.join("main");
        let common = s.0.join("store");
        fs::create_dir(&top).unwrap();
        crate::test_git::init_with(
            &top,
            "main",
            &["--separate-git-dir", common.to_str().unwrap()],
        );
        let gitfile = top.join(".git");
        let moved = top.join("gitfile");
        fs::rename(&gitfile, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &gitfile).unwrap();

        assert!(worktree_in_common(&top, &common).is_err());
        assert!(worktree_in_common(&top, &s.0).unwrap().is_none());
    }

    #[test]
    fn placement_reads_home_relative_includes_only_with_a_caller_home() {
        let s = scratch();
        let top = s.0.join("main");
        let home = s.0.join("home");
        fs::create_dir(&top).unwrap();
        fs::create_dir(&home).unwrap();
        crate::test_git::init(&top, "main");
        git(&top, &["config", "include.path", "~/git-include"]);
        fs::write(home.join("git-include"), "[core]\n\tfilemode = false\n").unwrap();
        let common = top.join(".git");

        assert!(worktree_in_common(&top, &common).is_err());
        with_include_home(Some(&home), || {
            assert_eq!(
                worktree_in_common(&top, &common).unwrap(),
                Some(top.clone())
            );
            assert!(locate(&top).unwrap().is_ok());
            with_include_home(None, || {
                assert!(worktree_in_common(&top, &common).is_err());
                assert!(locate(&top).is_none());
            });
            crate::with_discovery_overridden(true, || {
                assert!(worktree_in_common(&top, &common).is_err());
            });
            assert_eq!(
                worktree_in_common(&top, &common).unwrap(),
                Some(top.clone())
            );
        });
        assert!(worktree_in_common(&top, &common).is_err());
    }

    #[test]
    fn finds_what_git_finds_in_the_plain_layouts() {
        let s = scratch();
        let main = s.0.join("main");
        fs::create_dir(&main).unwrap();
        crate::test_git::init(&main, "main");
        commit(&main);
        git(&main, &["worktree", "add", "-q", "../linked", "-b", "side"]);
        let separate = s.0.join("separate");
        fs::create_dir(&separate).unwrap();
        crate::test_git::init_with(
            &separate,
            "main",
            &["--separate-git-dir", "../separate.git"],
        );
        commit(&separate);
        let wide = s.0.join("wide");
        fs::create_dir(&wide).unwrap();
        crate::test_git::init_with(&wide, "main", &["--object-format=sha256"]);
        commit(&wide);
        for top in [&main, &s.0.join("linked"), &separate, &wide] {
            for dir in [top.clone(), top.join("sub"), top.join("sub/deeper")] {
                assert_eq!(locate(&dir), Some(Ok(gits(&dir))), "{}", dir.display());
            }
        }
    }

    /// Inside a request, the caller's answer decides whether discovery is
    /// left to git, never this process's environment.
    #[test]
    fn a_request_answers_discovery_from_its_inputs() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        assert!(locate(&repo).is_some());
        assert_eq!(
            crate::with_discovery_overridden(true, || locate(&repo)),
            None
        );
        crate::with_discovery_overridden(true, || {
            let inner = crate::with_discovery_overridden(false, || locate(&repo));
            assert!(inner.is_some(), "a nested request answers for itself");
            assert_eq!(locate(&repo), None, "and the outer one is restored");
        });
        assert!(locate(&repo).is_some(), "outside a request again");
    }

    #[test]
    fn leaves_the_unusual_layouts_to_git() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        // Inside the git folder.
        assert_eq!(locate(&repo.join(".git/refs")), None);
        // A bare repository.
        let bare = s.0.join("bare.git");
        crate::test_git::init_with(&bare, "main", &["--bare"]);
        assert_eq!(locate(&bare), None);
        // A bare setting with no `core.worktree`.
        git(&repo, &["config", "core.bare", "true"]);
        assert_eq!(locate(&repo), None);
        git(&repo, &["config", "--unset", "core.bare"]);
        assert!(locate(&repo).is_some());
        // No repository at all.
        assert_eq!(locate(&s.0), None);
    }

    #[test]
    fn reads_included_and_per_worktree_config_as_git_does() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        git(&repo, &["worktree", "add", "-q", "../linked", "-b", "side"]);
        let linked = s.0.join("linked");
        let config = repo.join(".git");
        // With no `core.worktree`, an include that's missing, or that sets
        // nothing that moves the worktree, whatever its condition: answered
        // here, as before. One that names the format, sets `core.bare` or
        // `core.worktree`, or loops: git's.
        fs::write(config.join("plain.cfg"), "[user]\n\tname = Someone\n").unwrap();
        fs::write(config.join("loop.cfg"), "[include]\n\tpath = loop.cfg\n").unwrap();
        for (key, file, here) in [
            ("include.path", "missing.cfg", true),
            ("include.path", "plain.cfg", true),
            ("includeIf.gitdir:/nowhere/.path", "plain.cfg", true),
            ("include.path", "loop.cfg", false),
        ] {
            set(&config.join("config"), key, file);
            for dir in [&repo, &linked] {
                let expected = here.then(|| Ok(gits(dir)));
                assert_eq!(locate(dir), expected, "{key} {file}");
            }
            unset(&config.join("config"), key);
        }
        for text in [
            "[extensions]\n\tobjectFormat = sha256\n",
            "[core]\n\tbare = true\n",
            "[core]\n\tworktree = ..\n",
        ] {
            fs::write(config.join("moves.cfg"), text).unwrap();
            git(
                &repo,
                &["config", "includeIf.gitdir:/nowhere/.path", "moves.cfg"],
            );
            assert_eq!(locate(&repo), None, "{text}");
            git(
                &repo,
                &["config", "--unset", "includeIf.gitdir:/nowhere/.path"],
            );
        }
        assert!(locate(&repo).is_some());
        // The per-worktree config: ordinary settings are read here; a
        // `core.bare` with no `core.worktree` is git's.
        git(&repo, &["config", "extensions.worktreeConfig", "true"]);
        git(
            &repo,
            &["config", "--worktree", "core.sparseCheckout", "true"],
        );
        git(&linked, &["config", "--worktree", "user.name", "Other"]);
        for dir in [&repo, &linked] {
            assert_eq!(locate(dir), Some(Ok(gits(dir))), "{}", dir.display());
        }
        git(&linked, &["config", "--worktree", "core.bare", "true"]);
        assert_eq!(locate(&linked), None);
        assert!(locate(&repo).is_some());
        git(
            &repo,
            &["config", "--worktree", "extensions.objectFormat", "sha1"],
        );
        assert_eq!(locate(&repo), None);
    }

    /// git's own answer for `dir`, canonical, or `None` where git finds no
    /// worktree (or names one that isn't there).
    fn git_answer(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf, String)> {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "rev-parse",
                "--path-format=absolute",
                "--git-dir",
                "--git-common-dir",
                "--show-toplevel",
                "--show-object-format",
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        if !out.status.success() {
            return None;
        }
        let out = String::from_utf8(out.stdout).unwrap();
        let f: Vec<&str> = out.lines().collect();
        let c = |p: &str| fs::canonicalize(p).ok().filter(|p| p.is_dir());
        Some((c(f[0])?, c(f[1])?, c(f[2])?, f[3].to_owned()))
    }

    /// The running git's version, as `(major, minor)`.
    fn git_version() -> (u32, u32) {
        static VERSION: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
        *VERSION.get_or_init(|| {
            let out = Command::new("git").arg("--version").output().unwrap();
            let text = String::from_utf8(out.stdout).unwrap();
            let mut parts = text
                .split_whitespace()
                .nth(2)
                .expect("git version x.y")
                .split('.')
                .map(|n| n.parse::<u32>().expect("git version number"));
            (parts.next().unwrap(), parts.next().unwrap())
        })
    }

    /// [`answers_as_git`] where the answer modelled is that of git
    /// `min` or later, since an older git answers otherwise (a newer
    /// extension it doesn't know, a fixed parse): below `min` the
    /// comparison is skipped, and says so.
    fn answers_as_git_since(min: (u32, u32), dir: &Path, why: &str) {
        let have = git_version();
        if have < min {
            eprintln!(
                "skipped {why:?}: git {}.{} predates {}.{}, whose answer is modelled",
                have.0, have.1, min.0, min.1
            );
            return;
        }
        answers_as_git(dir, why);
    }

    /// The in-process answer is git's: the same folders, or a refusal
    /// where git finds no worktree. Never left to git, and no git started
    /// by the trust check's callers either.
    fn answers_as_git(dir: &Path, why: &str) {
        let ours = locate(dir);
        let theirs = git_answer(dir);
        match (&ours, &theirs) {
            (Some(Ok(a)), Some(b)) => assert_eq!(a, b, "{why}: {}", dir.display()),
            (Some(Err(_)), None) => {}
            _ => panic!("{why}: {}: ours {ours:?}, git's {theirs:?}", dir.display()),
        }
        let runs = crate::git_runs();
        let top = crate::toplevel(dir);
        assert_eq!(
            top.ok(),
            theirs.as_ref().map(|t| t.2.clone()),
            "{why}: toplevel"
        );
        assert_eq!(crate::git_runs(), runs, "{why}: started git");
        // The trust check too, where the worktree named has a `.git` of
        // its own to compare (for a folder in no repository, finding none
        // is git's answer, as before).
        if theirs.as_ref().is_none_or(|t| t.2.join(".git").exists()) {
            crate::check_worktree_with_trust(dir, &crate::WorktreeTrust::default()).ok();
            assert_eq!(crate::git_runs(), runs, "{why}: the check started git");
        }
    }

    fn set(file: &Path, key: &str, value: &str) {
        let out = Command::new("git")
            .args(["config", "-f"])
            .arg(file)
            .args([key, value])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    fn unset(file: &Path, key: &str) {
        Command::new("git")
            .args(["config", "-f"])
            .arg(file)
            .args(["--unset-all", key])
            .output()
            .unwrap();
    }

    /// `core.worktree` in the repository's own config, resolved as git
    /// resolves it: relative to the git folder, links resolved, the last
    /// value winning, a folder elsewhere named too (the worktree check
    /// then refuses it, below).
    #[test]
    fn answers_core_worktree_as_git_does() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        let other = s.0.join("other");
        fs::create_dir_all(other.join("in")).unwrap();
        fs::create_dir(s.0.join("sp ace")).unwrap();
        std::os::unix::fs::symlink(&other, s.0.join("link")).unwrap();
        let config = repo.join(".git/config");
        let cases = [
            ("itself, absolute", repo.to_str().unwrap().to_owned()),
            ("itself, relative", "..".to_owned()),
            ("itself, trailing slash", "../".to_owned()),
            ("a folder inside", "../sub".to_owned()),
            ("the folder above", "../..".to_owned()),
            ("elsewhere, absolute", other.to_str().unwrap().to_owned()),
            ("elsewhere, relative", "../../other".to_owned()),
            (
                "through a link",
                s.0.join("link").to_str().unwrap().to_owned(),
            ),
            ("a space and slash", format!("{}/sp ace/", s.0.display())),
            ("dot-dot after a link", "../../link/in/..".to_owned()),
        ];
        for (why, value) in &cases {
            set(&config, "core.worktree", value);
            for dir in [repo.clone(), repo.join("sub/deeper")] {
                answers_as_git(&dir, why);
            }
            assert!(locate(&repo).unwrap().is_ok(), "{why}");
        }
        // The last one set wins.
        set(&config, "core.worktree", "../../other");
        git(&repo, &["config", "--add", "core.worktree", ".."]);
        answers_as_git(&repo, "last wins");
        assert_eq!(locate(&repo).unwrap().unwrap().2, repo);
        // `core.bare` false beside it, in any spelling git reads.
        for bare in ["false", "no", "off", "0", ""] {
            set(&config, "core.bare", bare);
            answers_as_git(&repo, bare);
        }
        unset(&config, "core.bare");
        unset(&config, "core.worktree");
    }

    /// Where git finds no worktree through `core.worktree`, this refuses,
    /// in-process, and never guesses.
    #[test]
    fn refuses_core_worktree_git_cant_use() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        fs::write(s.0.join("file"), "x").unwrap();
        let config = repo.join(".git/config");
        for (why, value) in [
            ("empty", ""),
            ("missing, relative", "../../nowhere"),
            ("missing, absolute", "/nowhere/at/all"),
            ("dot-dot through a missing folder", "../x/.."),
            ("home isn't expanded", "~/"),
            ("not a folder", "../../file"),
        ] {
            set(&config, "core.worktree", value);
            answers_as_git(&repo, why);
            assert!(matches!(locate(&repo), Some(Err(_))), "{why}");
        }
        set(&config, "core.worktree", "..");
        for (why, bare) in [("bare", "true"), ("bare, 1", "1"), ("junk", "junk")] {
            set(&config, "core.bare", bare);
            answers_as_git(&repo, why);
            assert!(matches!(locate(&repo), Some(Err(_))), "{why}");
        }
        unset(&config, "core.bare");
        // A key with no value.
        let text = fs::read_to_string(&config).unwrap();
        fs::write(&config, format!("{text}[core]\n\tbare\n")).unwrap();
        answers_as_git(&repo, "valueless bare");
        fs::write(&config, format!("{text}[core]\n\tworktree\n")).unwrap();
        assert!(matches!(locate(&repo), Some(Err(_))), "valueless worktree");
        assert_eq!(git_answer(&repo), None, "git refuses it too");
        fs::write(&config, text).unwrap();
        answers_as_git(&repo, "restored");
    }

    /// git reads `core.worktree` from the repository's own config files:
    /// not an included one, nor a per-worktree one without
    /// `extensions.worktreeConfig`, nor the common one for a linked
    /// worktree unless that's on.
    #[test]
    fn applies_core_worktree_only_where_git_does() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        git(&repo, &["worktree", "add", "-q", "../linked", "-b", "side"]);
        let linked = s.0.join("linked");
        let other = s.0.join("other");
        fs::create_dir(&other).unwrap();
        let common = repo.join(".git");
        let config = common.join("config");
        let main_own = common.join("config.worktree");
        let linked_own = common.join("worktrees/linked/config.worktree");
        let check = |why: &str| {
            for dir in [&repo, &linked] {
                answers_as_git(dir, why);
            }
        };
        set(&config, "core.worktree", "../../other");
        // The common one, for a linked worktree.
        check("common, linked");
        assert_eq!(locate(&linked).unwrap().unwrap().2, linked);
        unset(&config, "core.worktree");
        // Per-worktree configs without the extension.
        set(&main_own, "core.worktree", "../../other");
        set(&linked_own, "core.worktree", "../../../../other");
        check("per-worktree, extension off");
        set(&config, "extensions.worktreeConfig", "false");
        check("per-worktree, extension false");
        // With it: each worktree's own, relative to its git folder.
        set(&config, "extensions.worktreeConfig", "true");
        check("per-worktree, extension on");
        assert_eq!(locate(&linked).unwrap().unwrap().2, other);
        // The common one, for a linked worktree, under the extension:
        // relative to the linked worktree's git folder.
        fs::remove_file(&linked_own).unwrap();
        fs::remove_file(&main_own).unwrap();
        set(&config, "core.worktree", "../../../../other");
        check("common, linked, extension on");
        assert!(matches!(locate(&repo), Some(Err(_))));
        assert_eq!(locate(&linked).unwrap().unwrap().2, other);
        // The extension git can't read: git refuses.
        set(&config, "extensions.worktreeConfig", "junk");
        check("extension junk");
        assert!(matches!(locate(&linked), Some(Err(_))));
        unset(&config, "core.worktree");
        unset(&config, "extensions.worktreeConfig");
        check("plain again");
    }

    /// A submodule's git folder, under the superproject's, names its
    /// worktree with `core.worktree`: answered in-process, and trusted.
    #[test]
    fn answers_a_submodule_layout() {
        let s = scratch();
        let sup = s.0.join("super");
        fs::create_dir(&sup).unwrap();
        crate::test_git::init(&sup, "main");
        let sub = sup.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::create_dir(sup.join(".git/modules")).unwrap();
        git(
            &sub,
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--separate-git-dir",
                "../.git/modules/sub",
            ],
        );
        fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
        set(
            &sup.join(".git/modules/sub/config"),
            "core.worktree",
            "../../../sub",
        );
        commit(&sub);
        for dir in [sub.clone(), sub.join("sub/deeper")] {
            answers_as_git(&dir, "submodule");
        }
        let runs = crate::git_runs();
        let checked =
            crate::check_worktree_with_trust(&sub, &crate::WorktreeTrust::default()).unwrap();
        assert_eq!(checked.top, sub);
        assert_eq!(crate::git_runs(), runs);
    }

    /// A `core.worktree` that lends another checkout is still refused by
    /// the worktree check, with or without the pins, and with no git.
    #[test]
    fn the_trust_check_still_refuses_a_lent_checkout() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        let other = s.0.join("other");
        fs::create_dir(&other).unwrap();
        crate::test_git::init(&other, "main");
        commit(&other);
        let plain = s.0.join("plain");
        fs::create_dir(&plain).unwrap();
        let open = crate::WorktreeTrust::default();
        let pinned = crate::WorktreeTrust {
            common: Some(repo.join(".git")),
            worktree: Some(repo.clone()),
        };
        // Its own folder: trusted.
        set(&repo.join(".git/config"), "core.worktree", "..");
        for trust in [&open, &pinned] {
            let runs = crate::git_runs();
            let checked = crate::check_worktree_with_trust(&repo, trust).unwrap();
            assert_eq!(checked.top, repo);
            assert_eq!(crate::git_runs(), runs);
        }
        // Another checkout: refused from this one, with no git; from its
        // own folder it's that checkout, which the pins refuse.
        let config = repo.join(".git/config");
        set(&config, "core.worktree", other.to_str().unwrap());
        for trust in [&open, &pinned] {
            let runs = crate::git_runs();
            assert!(crate::check_worktree_with_trust(&repo, trust).is_err());
            assert_eq!(crate::git_runs(), runs);
        }
        assert_eq!(
            crate::check_worktree_with_trust(&other, &open).unwrap().top,
            other
        );
        assert!(crate::check_worktree_with_trust(&other, &pinned).is_err());
        // A folder in no repository: refused (finding no repository there
        // is git's answer, as before).
        set(&config, "core.worktree", plain.to_str().unwrap());
        for trust in [&open, &pinned] {
            assert!(crate::check_worktree_with_trust(&repo, trust).is_err());
        }
    }

    /// Every occurrence of a value git reads for the worktree is checked,
    /// as git checks it: one git refuses refuses the config even when a
    /// later one is valid (review V1 F1).
    #[test]
    fn checks_every_occurrence_as_git_does() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        let config = repo.join(".git/config");
        let base = fs::read_to_string(&config).unwrap();
        for (why, extra, refused) in [
            (
                "bare junk, then false",
                "[core]\n\tbare = junk\n\tbare = false\n\tworktree = ..\n",
                true,
            ),
            (
                "worktree with no value, then one",
                "[core]\n\tworktree\n\tworktree = ..\n",
                true,
            ),
            (
                "worktree empty, then one",
                "[core]\n\tworktree = \n\tworktree = ..\n",
                false,
            ),
            (
                "worktree missing, then one",
                "[core]\n\tworktree = /nowhere\n\tworktree = ..\n",
                false,
            ),
            (
                "extension junk, then true",
                "[extensions]\n\tworktreeConfig = junk\n\tworktreeConfig = true\n[core]\n\tworktree = ..\n",
                true,
            ),
            (
                "extension junk, no worktree",
                "[extensions]\n\tworktreeConfig = junk\n",
                true,
            ),
            ("bare junk, no worktree", "[core]\n\tbare = junk\n", true),
        ] {
            fs::write(&config, format!("{base}{extra}")).unwrap();
            answers_as_git(&repo, why);
            assert_eq!(matches!(locate(&repo), Some(Err(_))), refused, "{why}");
        }
        fs::write(&config, base).unwrap();
    }

    /// Booleans and integers read as git reads them: units, hex, octal,
    /// signs, white space and `int`'s range (review V1 F2).
    #[test]
    fn reads_booleans_as_git_does() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        let config = repo.join(".git/config");
        let base = fs::read_to_string(&config).unwrap();
        let values = [
            "true",
            "TRUE",
            "yes",
            "On",
            "false",
            "No",
            "off",
            "",
            "0",
            "1",
            "0k",
            "1k",
            "0x0",
            "0X1",
            "0x",
            "0xg",
            "010",
            "08",
            " 0",
            "+0",
            "-1",
            "0g",
            "0M",
            "0kb",
            "1.0",
            "0 ",
            "2147483647",
            "2147483648",
            "-2147483648",
            "-2147483649",
            "2097151k",
            "2097152k",
            "2047m",
            "2048m",
            "1g",
            "2g",
            "-2g",
            "-3g",
            "99999999999999999999",
            "junk",
        ];
        for value in values {
            let line = format!("\tbare = \"{value}\"\n\tworktree = ..\n");
            fs::write(&config, format!("{base}[core]\n{line}")).unwrap();
            answers_as_git(&repo, &format!("core.bare {value:?}"));
            let line = format!(
                "[core]\n\trepositoryFormatVersion = 1\n[extensions]\n\tworktreeConfig = \"{value}\"\n"
            );
            fs::write(&config, format!("{base}{line}")).unwrap();
            fs::write(
                repo.join(".git/config.worktree"),
                "[core]\n\tworktree = ..\n",
            )
            .unwrap();
            // `int`'s minimum is read since git 2.50 (git 8f282bdf, "parse:
            // fix off-by-one for minimum signed values"); 2.43 refuses it.
            let since = if ["-2147483648", "-2g"].contains(&value) {
                (2, 50)
            } else {
                (0, 0)
            };
            answers_as_git_since(
                since,
                &repo,
                &format!("extensions.worktreeConfig {value:?}"),
            );
            fs::remove_file(repo.join(".git/config.worktree")).unwrap();
        }
        fs::write(&config, base).unwrap();
    }

    /// With `core.worktree` set, any include directive in a config file
    /// git reads for it, and any extension git doesn't know, leaves the
    /// answer to git, which decides (root ruling TRUST-FALLBACK; review V3 F5 and F6): the
    /// answer is git's, through one git process, never a guess.
    #[test]
    fn includes_and_unknown_extensions_go_to_git() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        let gd = repo.join(".git");
        let config = gd.join("config");
        let base = fs::read_to_string(&config).unwrap();
        fs::write(
            gd.join("format.cfg"),
            "[extensions]\n\tobjectFormat = sha256\n",
        )
        .unwrap();
        fs::write(gd.join("junk.cfg"), "[core]\n\tbare = junk\n").unwrap();
        fs::write(gd.join("loop.cfg"), "[include]\n\tpath = loop.cfg\n").unwrap();
        fs::write(
            gd.join("remote.cfg"),
            "[remote \"o\"]\n\turl = https://example.invalid/r\n",
        )
        .unwrap();
        let inactive = "includeIf \"gitdir:/nowhere/\"";
        let cases = [
            format!("[{inactive}]\n\tpath = format.cfg\n"),
            "[include]\n\tpath = format.cfg\n".to_owned(),
            format!("[{inactive}]\n\tpath = junk.cfg\n"),
            "[include]\n\tpath = junk.cfg\n".to_owned(),
            "[include]\n\tpath = loop.cfg\n".to_owned(),
            format!("[{inactive}]\n\tpath = loop.cfg\n"),
            "[include]\n\tpath = missing.cfg\n".to_owned(),
            "[remote \"o\"]\n\turl = https://example.invalid/r\n\
             [includeIf \"hasconfig:remote.*.url:https://example.invalid/**\"]\n\
             \tpath = remote.cfg\n"
                .to_owned(),
            "[extensions]\n\tunknownExtension = true\n".to_owned(),
            "[extensions]\n\trefStorage = junk\n".to_owned(),
        ]
        .to_vec();
        let extensions = [
            "[extensions]\n\tunknownExtension = true\n",
            "[extensions]\n\trefStorage = junk\n",
        ];
        for worktree in ["", "[core]\n\tworktree = ..\n"] {
            let cases = if worktree.is_empty() {
                extensions.iter().map(|c| (*c).to_owned()).collect()
            } else {
                cases.clone()
            };
            for case in &cases {
                let why = format!("{worktree}{case}");
                fs::write(&config, format!("{base}{worktree}{case}")).unwrap();
                assert_eq!(locate(&repo), None, "{why}");
                let runs = crate::git_runs();
                let top = crate::toplevel(&repo).ok();
                assert!(crate::git_runs() > runs, "{why}: git didn't decide");
                assert_eq!(top, git_answer(&repo).map(|t| t.2), "{why}");
            }
        }
        // The per-worktree config's includes too, under the extension.
        fs::write(
            &config,
            format!("{base}[extensions]\n\tworktreeConfig = true\n"),
        )
        .unwrap();
        fs::write(
            gd.join("config.worktree"),
            "[core]\n\tworktree = ..\n[include]\n\tpath = missing.cfg\n",
        )
        .unwrap();
        assert_eq!(locate(&repo), None);
        // With `core.worktree` applied, the extension allowlist is
        // `worktreeConfig` and `objectFormat` alone (review V4): any other,
        // known to git or not, goes to git, which decides. Without one,
        // the extensions git knows are answered here.
        fs::remove_file(gd.join("config.worktree")).unwrap();
        // Without one, the answer is that of the git that knows each
        // extension: `refStorage` since 2.45, `relativeWorktrees` since
        // 2.48 (an older git refuses an extension it doesn't know).
        let v1 = "[core]\n\trepositoryFormatVersion = 1\n";
        for (since, case) in [
            (
                (0, 0),
                "[extensions]\n\tpreciousObjects = true\n".to_owned(),
            ),
            ((0, 0), "[extensions]\n\tpartialClone = origin\n".to_owned()),
            ((0, 0), "[extensions]\n\tnoop = x\n".to_owned()),
            (
                (2, 48),
                format!("{v1}[extensions]\n\trelativeWorktrees = true\n"),
            ),
            ((2, 45), format!("{v1}[extensions]\n\trefStorage = files\n")),
            ((0, 0), format!("{v1}[extensions]\n\tnoop-v1 = x\n")),
        ] {
            fs::write(&config, format!("{base}{case}")).unwrap();
            answers_as_git_since(since, &repo, &case);
            fs::write(&config, format!("{base}[core]\n\tworktree = ..\n{case}")).unwrap();
            assert_eq!(locate(&repo), None, "{case}");
            let runs = crate::git_runs();
            let top = crate::toplevel(&repo).ok();
            assert!(crate::git_runs() > runs, "{case}: git didn't decide");
            assert_eq!(top, git_answer(&repo).map(|t| t.2), "{case}");
        }
        // Review V4: `noop-v1` in a version 0 repository (F7), and a
        // `compatObjectFormat` (F8), whatever its value: git decides (it
        // refuses these), with or without `core.worktree`.
        for worktree in ["", "[core]\n\tworktree = ..\n"] {
            for case in [
                "[extensions]\n\tnoop-v1 = x\n".to_owned(),
                format!("{v1}[extensions]\n\tcompatObjectFormat = sha1\n"),
                format!("{v1}[extensions]\n\tcompatObjectFormat = sha256\n"),
                format!("{v1}[extensions]\n\tobjectFormat = sha1\n\tcompatObjectFormat = sha1\n"),
            ] {
                fs::write(&config, format!("{base}{worktree}{case}")).unwrap();
                assert_eq!(locate(&repo), None, "{worktree}{case}");
                let top = crate::toplevel(&repo).ok();
                assert_eq!(top, git_answer(&repo).map(|t| t.2), "{worktree}{case}");
            }
        }
        // Review V5 F9: every `objectFormat` occurrence, case-sensitive:
        // git refuses these, so git decides.
        for case in [
            format!("{v1}[extensions]\n\tobjectFormat = SHA1\n"),
            format!("{v1}[extensions]\n\tobjectFormat = junk\n\tobjectFormat = sha1\n"),
        ] {
            for worktree in ["", "[core]\n\tworktree = ..\n"] {
                fs::write(&config, format!("{base}{worktree}{case}")).unwrap();
                assert_eq!(locate(&repo), None, "{worktree}{case}");
                assert_eq!(git_answer(&repo), None, "{worktree}{case}: git refuses it");
                assert!(crate::toplevel(&repo).is_err(), "{worktree}{case}");
            }
        }
        // The allowlist itself is answered here, with `core.worktree`.
        for case in [
            format!("{v1}[extensions]\n\tobjectFormat = sha1\n"),
            "[extensions]\n\tworktreeConfig = true\n".to_owned(),
        ] {
            fs::write(&config, format!("{base}[core]\n\tworktree = ..\n{case}")).unwrap();
            answers_as_git(&repo, &case);
        }
        // A version 1 extension in a version 0 repository: git decides
        // (it refuses).
        for case in [
            "[extensions]\n\trelativeWorktrees = true\n",
            "[extensions]\n\tobjectFormat = sha1\n",
        ] {
            fs::write(&config, format!("{base}[core]\n\tworktree = ..\n{case}")).unwrap();
            assert_eq!(locate(&repo), None, "{case}");
        }
        fs::write(&config, base).unwrap();
    }

    /// The common config's values are checked for a linked worktree too,
    /// though git doesn't apply them there: git refuses one it can't read
    /// (review V2 F4).
    #[test]
    fn checks_the_common_config_for_a_linked_worktree() {
        let s = scratch();
        let repo = s.0.join("repo");
        fs::create_dir(&repo).unwrap();
        crate::test_git::init(&repo, "main");
        commit(&repo);
        git(&repo, &["worktree", "add", "-q", "../linked", "-b", "side"]);
        let linked = s.0.join("linked");
        let config = repo.join(".git/config");
        let base = fs::read_to_string(&config).unwrap();
        for extra in [
            "[core]\n\tworktree\n",
            "[core]\n\tworktree\n\tworktree = ..\n",
            "[core]\n\tbare = junk\n",
            "[core]\n\tbare = junk\n\tbare = false\n",
            "[extensions]\n\tworktreeConfig = junk\n",
            "[core]\n\tworktree = ..\n",
            "[core]\n\tbare = false\n",
        ] {
            fs::write(&config, format!("{base}{extra}")).unwrap();
            for dir in [&repo, &linked] {
                answers_as_git(dir, extra);
            }
        }
        fs::write(&config, base).unwrap();
    }
}
