//! The hooks' contract with the launcher: the hooks' folder ([`dir`]), a
//! turn's marker file ([`turn_file`]), and the start facts a launcher
//! publishes under the marker's lock ([`record_turn_context`]) and a hook
//! reads back while that lock is held ([`live_turn_context`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The hooks' folder under the repository's git common dir. It sits
/// beside the run folder, never in it, so no name here can clash with an
/// agent's turn folder.
pub fn dir(common: &Path) -> PathBuf {
    common.join("mdkg").join("hooks")
}

/// A name as a file name: what the id grammar allows, `%` for the rest.
pub fn file_part(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '%'
            }
        })
        .take(120)
        .collect()
}

pub fn turn_file(common: &Path, mark: &str) -> PathBuf {
    dir(common)
        .join("turns")
        .join(format!("{}.json", file_part(mark)))
}

/// Start facts recorded before a harness runs. Fresh Codex/OpenCode sessions
/// have no known id yet; that does not stop the launcher recording their
/// checkout baseline. These facts alone grant no hook actor match.
/// They are advisory observations, not authentication against a same-user agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnContext {
    pub actor: String,
    pub harness: crate::Harness,
    #[serde(default)]
    pub session: Option<String>,
    pub cwd: PathBuf,
    /// The HEAD commit before any attempt in this turn. None when there is
    /// no HEAD commit, or for the legacy known-session marker helper.
    #[serde(default)]
    pub starting_head: Option<String>,
}

/// Bound to one locked marker, unlike the actor's replaceable lease record.
/// This is an advisory process observation, not a same-user authentication key.
#[derive(Debug, Serialize, Deserialize)]
pub struct TurnProcess {
    pub pid: u32,
    pub started: String,
}

/// A launcher's turn, proved by a lock held for this one run. The kernel
/// releases it when the run ends even if cleanup cannot remove its file.
#[derive(Debug)]
pub struct TurnMark {
    path: PathBuf,
    held: std::fs::File,
    key: (u64, u64),
    /// The launcher's start time as the marker records it.
    launcher_started: String,
}

impl TurnMark {
    /// The launcher's start time as the marker records it; empty when it
    /// couldn't be read.
    pub fn launcher_started(&self) -> &str {
        &self.launcher_started
    }
}

type LaunchIdentity = (String, Option<String>);
static LOCAL_LAUNCHES: std::sync::Mutex<BTreeMap<(u64, u64), LaunchIdentity>> =
    std::sync::Mutex::new(BTreeMap::new());

fn turn_key(file: &std::fs::File) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

impl Drop for TurnMark {
    fn drop(&mut self) {
        if let Ok(mut launches) = LOCAL_LAUNCHES.lock() {
            launches.remove(&self.key);
        }
        let _ = std::fs::remove_file(&self.path);
        // A concurrent fork can retain this open file description until
        // exec. End this turn's proof now, not when its last handle closes.
        let _ = self.held.unlock();
    }
}

/// Records a known session for one run. Never replaces an existing marker:
/// its lock must refer to the same file a hook opens. A failed record only
/// leaves the hooks operating normally, without launcher exemptions.
pub fn record_turn(
    common: &Path,
    mark: &str,
    actor: &str,
    harness: crate::Harness,
    session: &str,
    cwd: &Path,
) -> Option<TurnMark> {
    if mark.is_empty() || session.is_empty() {
        return None;
    }
    record_turn_context(
        common,
        mark,
        &TurnContext {
            actor: actor.to_string(),
            harness,
            session: Some(session.to_string()),
            cwd: cwd.to_path_buf(),
            starting_head: None,
        },
    )
    .ok()
}

/// Publish one launch's start facts under its live lock. A failed write is
/// returned to the launcher before it starts the harness. Never replaces an
/// existing marker, whose readers must see the same lock and file.
pub fn record_turn_context(
    common: &Path,
    mark: &str,
    context: &TurnContext,
) -> std::io::Result<TurnMark> {
    if mark.is_empty() || context.session.as_deref() == Some("") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "a turn mark and any known session must be nonempty",
        ));
    }
    let path = turn_file(common, mark);
    std::fs::create_dir_all(path.parent().expect("turn folder"))?;
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let key = turn_key(&held)?;
    let pid = std::process::id();
    let mut mark = TurnMark {
        path,
        held,
        key,
        launcher_started: crate::host::started(pid).ok().flatten().unwrap_or_default(),
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "keeps the turn's liveness mark held"
    )]
    mark.held.lock()?;
    #[derive(Serialize)]
    struct RecordedTurn<'a> {
        #[serde(flatten)]
        context: &'a TurnContext,
        launcher_process: TurnProcess,
    }
    serde_json::to_writer(
        &mut mark.held,
        &RecordedTurn {
            context,
            launcher_process: TurnProcess {
                pid,
                started: mark.launcher_started.clone(),
            },
        },
    )?;
    mark.held.sync_all()?;
    LOCAL_LAUNCHES
        .lock()
        .map_err(|_| std::io::Error::other("the local launch record is unavailable"))?
        .insert(key, (context.actor.clone(), context.session.clone()));
    Ok(mark)
}

/// Start facts only while their individual launch still holds the lock.
/// An inherited environment variable or an unlocked leftover proves nothing.
/// Where this process retains the original launch, compare actor/session.
/// Other processes have no private copy: this is consistency, not authentication.
pub fn live_turn_context(common: &Path, mark: &str) -> Option<TurnContext> {
    let file = std::fs::File::open(turn_file(common, mark)).ok()?;
    let acquired = file.try_lock_shared();
    if !matches!(acquired, Err(std::fs::TryLockError::WouldBlock)) {
        return None;
    }
    let observed: TurnContext = serde_json::from_reader(&file).ok()?;
    let launches = LOCAL_LAUNCHES.lock().ok()?;
    if let Some((actor, session)) = launches.get(&turn_key(&file).ok()?)
        && (&observed.actor != actor || &observed.session != session)
    {
        return None;
    }
    Some(observed)
}

/// Whether this individual turn still holds its marker's lock. This says
/// nothing about which hook session it serves; use `mdkg_run::hooks::turn_actor` for that.
pub fn live_turn(common: &Path, mark: &str) -> bool {
    live_turn_context(common, mark).is_some()
}

/// Writes JSON whole, through a temporary file, or not at all.
pub fn write_json(file: &Path, v: &impl Serialize) -> std::io::Result<()> {
    let dir = file
        .parent()
        .ok_or_else(|| std::io::Error::other("no folder"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        std::process::id(),
        file.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default()
    ));
    std::fs::write(&tmp, serde_json::to_vec(v).map_err(std::io::Error::other)?)?;
    std::fs::rename(&tmp, file)
}

/// Runs `f` holding an exclusive OS lock on `lock`, so read-modify-write
/// cycles on one record never interleave across processes; the kernel
/// drops the lock however a holder ends.
pub fn locked<T>(lock: &Path, f: impl FnOnce() -> T) -> std::io::Result<T> {
    if let Some(dir) = lock.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes updates to a hook record"
    )]
    file.lock()?;
    let out = f();
    drop(file);
    Ok(out)
}

/// The GitHub protection cache's branch names, or none.
pub fn github_protected(common: &Path) -> Vec<String> {
    let file = dir(common).join("github-protection.json");
    let Ok(bytes) = mdkg_git::read_capped(&file, 1 << 20) else {
        return Vec::new();
    };
    serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| {
            v.get("branches")?.as_array().map(|a| {
                a.iter()
                    .filter_map(|b| b.as_str())
                    .filter(|b| !b.is_empty())
                    .map(String::from)
                    .collect()
            })
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "mdkg-hooks-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&d).expect("scratch");
        d
    }

    /// A turn's mark proves a launcher's turn only while it's recorded:
    /// gone once the turn ends, and never for a mark nobody recorded.
    #[test]
    fn a_turn_mark_is_live_only_while_its_turn_runs() {
        let common = scratch("turns");
        assert!(!live_turn(&common, "t-1"), "an inherited mark alone");
        let mark = record_turn(&common, "t-1", "a", crate::Harness::Claude, "s", &common)
            .expect("recorded");
        assert!(
            record_turn(&common, "t-1", "a", crate::Harness::Claude, "s", &common).is_none(),
            "a live marker is never replaced"
        );
        assert!(live_turn(&common, "t-1"));
        assert!(!live_turn(&common, "t-2"));
        drop(mark);
        assert!(!live_turn(&common, "t-1"), "over");
        std::fs::remove_dir_all(&common).ok();
    }

    #[test]
    fn legacy_turn_context_keeps_its_session_and_has_no_git_baseline() {
        let context: TurnContext = serde_json::from_value(serde_json::json!({
            "actor": "a", "harness": "claude", "session": "s", "cwd": "/w"
        }))
        .expect("older record");
        assert_eq!(context.session.as_deref(), Some("s"));
        assert_eq!(context.starting_head, None);
    }

    #[test]
    fn failed_marker_removal_does_not_leave_a_finished_turn_live() {
        let common = scratch("turn-removal");
        let mark = record_turn(&common, "t-1", "a", crate::Harness::Claude, "s", &common)
            .expect("recorded");
        // Move the directory so Drop's unlink of the original path fails.
        // The surviving file must cease proving liveness even though this
        // launcher process is still running.
        let inherited = mark.held.try_clone().expect("a fork can retain the handle");
        let moved = common.with_extension("moved");
        std::fs::rename(&common, &moved).expect("move");
        assert!(live_turn(&moved, "t-1"));
        drop(mark);
        assert!(turn_file(&moved, "t-1").is_file());
        assert!(
            !live_turn(&moved, "t-1"),
            "a finished turn's marker is stale"
        );
        drop(inherited);
        std::fs::remove_dir_all(&moved).ok();
    }
}
