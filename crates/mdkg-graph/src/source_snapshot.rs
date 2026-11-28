//! Source snapshots: when a fetched commit counts as here, and how a fetch
//! replaces nothing until it has finished.
//!
//! - **The manifest.** A commit a fetch brought reads from the cache
//!   repository only once the cache holds its manifest,
//!   `snapshots/<URL key>/<commit>.json`: one per URL and commit, so one
//!   per source and commit, naming the URL, the commit and the bytes the
//!   fetch added. It's written last, whole (a temporary file, renamed) and
//!   read-only: writing it is the switch. A commit object with no manifest
//!   (a fetch cut short) reads as not fetched, and the next fetch brings it
//!   again.
//! - **Staging.** A fetch runs into a new bare repository beside the cache
//!   repository, `repos/.<URL key>.git.<pid>-<id>.fetch`, which borrows the
//!   cache repository's objects (so only what it lacks is transferred).
//!   Only when git has finished, and the whole cache is within
//!   `sources.limits.max_cache_bytes`, are the staged packs moved into the
//!   cache repository (each whole, its index last), the commit pinned and
//!   the manifest written. A fetch over the bound is refused
//!   (`source.cache_full`) and its staging repository removed.
//! - **Interrupted**, at any point, the cache repository holds whole packs
//!   only, and every manifest is as it was: the old snapshot reads as
//!   before. A staging folder left by a process that's gone is removed by
//!   the next fetch.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::cache::{self, Placed};

/// The manifest's `format`.
const FORMAT: &str = "mdkg-source-snapshot";
/// The largest manifest read.
const MAX_MANIFEST_BYTES: u64 = 64 << 10;
/// A staging repository's name ends with this.
const STAGE_SUFFIX: &str = ".fetch";
/// A repository [`mdkg_git::source::ensure_bare`] is still making ends
/// with this.
const PARTIAL_SUFFIX: &str = ".partial";

/// The manifest of `commit` fetched from the URL whose key is `url_key`,
/// relative to the cache.
fn manifest_rel(url_key: &str, commit: &str) -> String {
    format!("snapshots/{url_key}/{commit}.json")
}

/// Whether the cache at `cache` holds the manifest of `commit` fetched
/// from `url` (its key `url_key`): read with no link followed, and checked
/// to name that URL and commit.
pub(crate) fn has(cache: &Path, url_key: &str, url: &str, commit: &str) -> bool {
    let rel = manifest_rel(url_key, commit);
    if cache::confined(cache, &rel).is_err() {
        return false;
    }
    let Ok(Some((bytes, _))) = cache::read_regular(&cache.join(&rel), MAX_MANIFEST_BYTES) else {
        return false;
    };
    let Ok(m) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    m["format"] == FORMAT && m["v"] == 1 && m["url"] == url && m["commit"] == commit
}

/// Writes the manifest of `commit` fetched from `url`, whole and
/// read-only: the switch that makes the commit read here. `bytes` is what
/// the fetch added to the cache.
pub(crate) fn write(
    cache: &Path,
    url_key: &str,
    url: &str,
    commit: &str,
    bytes: u64,
) -> cache::Result<()> {
    let manifest = json!({
        "format": FORMAT,
        "v": 1,
        "url": url,
        "commit": commit,
        "bytes": bytes,
    });
    let mut text = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    text.push(b'\n');
    let rel = manifest_rel(url_key, commit);
    cache::place(cache, &rel, &text, "100644", None, &mut |_: Placed| Ok(())).map(|_| ())
}

/// A staging repository: a bare repository of one fetch's own beside the
/// cache repository, removed when this is dropped.
pub(crate) struct Stage {
    dir: PathBuf,
}

impl Stage {
    /// Makes a staging repository in `repos` for the URL key `url_key`,
    /// in-process, borrowing the objects of `objects` (the cache
    /// repository's `objects` folder). `sha256` picks the object format.
    pub(crate) fn new(
        repos: &Path,
        url_key: &str,
        sha256: bool,
        objects: &Path,
    ) -> io::Result<Self> {
        let dir = repos.join(format!(
            ".{url_key}.git.{}-{}{STAGE_SUFFIX}",
            std::process::id(),
            mdkg_format::Uuid7::now()
        ));
        mdkg_git::source::ensure_bare(&dir, sha256)?;
        let stage = Self { dir };
        mdkg_git::source::borrow_objects(&stage.dir, objects)?;
        Ok(stage)
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// Removes, from `repos`, each staging repository (and each half-made
/// repository) whose process is gone: what an interrupted fetch left. One
/// a running process holds is kept, as is anything this can't name.
pub(crate) fn clear_stale(repos: &Path) {
    let Ok(dir) = std::fs::read_dir(repos) else {
        return;
    };
    for entry in dir.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name.starts_with('.')
            || !(name.ends_with(STAGE_SUFFIX) || name.ends_with(PARTIAL_SUFFIX))
        {
            continue;
        }
        let Some(pid) = owner(name) else {
            continue;
        };
        if !running(pid) && entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(entry.path()).ok();
        }
    }
}

/// The process id a staging or half-made repository's name carries: the
/// digits after its first `.git.`, up to a `-`.
fn owner(name: &str) -> Option<i32> {
    let (_, rest) = name.split_once(".git.")?;
    let (pid, _) = rest.split_once('-')?;
    pid.parse().ok()
}

/// Whether process `pid` is running (one of another user counts).
fn running(pid: i32) -> bool {
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return false;
    };
    !matches!(
        rustix::process::test_kill_process(pid),
        Err(rustix::io::Errno::SRCH)
    )
}

/// The bytes of every file under `dir`, no link followed; 0 when it isn't
/// there.
pub(crate) fn folder_bytes(dir: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    let mut todo = vec![dir.to_path_buf()];
    while let Some(at) = todo.pop() {
        let entries = match std::fs::read_dir(&at) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let meta = std::fs::symlink_metadata(entry.path())?;
            if meta.is_dir() {
                todo.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_staging_name_carries_its_process() {
        assert_eq!(owner(".abc.git.123-01a1.fetch"), Some(123));
        assert_eq!(owner("..abc.git.77-01a1.fetch.77-99.partial"), Some(77));
        assert_eq!(owner(".abc.git.x-1.fetch"), None);
        assert_eq!(owner("abc.git"), None);
        assert!(running(std::process::id() as i32));
    }
}
