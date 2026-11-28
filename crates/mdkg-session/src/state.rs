//! The launcher's per-agent folder and the plain records in it: where the
//! folder is ([`run_dir`], in the coordination plane at
//! `<git common dir>/mdkg/run/`, shared by every worktree and never
//! committed), how an agent's name becomes a file name there
//! ([`file_name`]), which names are agents' ([`check_name`]), the worktree
//! pin, the turn lease's holder record, and an agent's spec with the
//! reader of its saved state ([`load`], [`SavedSpec`]).

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::RunError;
use crate::{Harness, Role};

/// A worktree and its git folder, as the launcher found them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pinned {
    pub top: PathBuf,
    pub git_dir: PathBuf,
}

/// Agent names become file names and lease scopes, so they stay plain.
pub fn check_name(name: &str) -> Result<(), RunError> {
    let ok = !name.is_empty()
        // The coordinator's `run:<name>` takes at most 120 (round 6).
        && name.len() <= 120
        && name
            .chars()
            // Lowercase: M1's `run:<name>` lease scope takes only lowercase.
            .all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.' | ':')
            })
        && !name.starts_with('.')
        // No reserved name (`human:`, `role:`, `run:`, `mdkg:`, `graph:`, in
        // any case): `graph:` names an actor in another graph (the
        // cross-graph design, item 5, 2026-11-09).
        && mdkg_format::actor::check_actor(name).is_ok();
    if ok {
        Ok(())
    } else {
        // The same code as any other malformed name (a mailbox, a room, a
        // role): the orchestrator's D2, 2026-10-24. The rule goes in the
        // hint, and the name isn't quoted.
        Err(RunError::usage("msg.bad_id", "that isn't a valid agent name").with_hint(
            "an agent name is 1 to 120 of lowercase letters, digits, '-', '_', '.' and ':', and not human:*, role:*, run:*, mdkg:* or graph:* (which names an actor in another graph)",
        ))
    }
}

/// Receipt delivery must never wake the agent that just completed a turn.
/// The launcher actor remains a valid recipient; only the agent itself and
/// reserved/invalid actor names are refused.
pub fn check_reports_to(agent_name: &str, reports_to: &str) -> Result<(), RunError> {
    check_name(reports_to)?;
    if reports_to == agent_name {
        return Err(RunError::usage(
            "usage.invalid_arguments",
            "reports_to must name a different actor from the agent",
        )
        .with_hint("set reports_to to another actor in the agent definition"));
    }
    Ok(())
}

/// The launcher's folder in the coordination plane.
pub fn run_dir(repo: &Path) -> Result<PathBuf, RunError> {
    let common =
        mdkg_git::common_dir(repo).map_err(|e| RunError::io("can't find the git common dir", e))?;
    Ok(common.join("mdkg").join("run"))
}

/// An agent's name as a file name in the launcher's folders.
pub fn file_name(name: &str) -> String {
    // ':' is legal in names (codex:pr19) but awkward in paths.
    name.replace(':', "%3A")
}

/// The folder for one agent's turn files.
pub fn turns_dir(dir: &Path, name: &str) -> PathBuf {
    dir.join(file_name(name))
}

pub fn create_folder(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)
}

/// How an agent runs. Set on its first turn; later flags change it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSpec {
    /// The agent's actor id and mailbox.
    pub name: String,
    pub harness: Harness,
    pub role: Role,
    /// The folder the agent works in.
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort, checked against the selected harness's values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Cross-harness execution preset. This release supports auto only.
    #[serde(default = "default_mode")]
    pub mode: String,
    /// Harness-native overrides, replacing the preset where supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approvals: Option<String>,
    /// Recipient of deterministic turn receipts and decision questions.
    /// Its mail goes first: of the page a turn loads (`limit`, after mail
    /// set aside and paused threads), its oldest conversation is answered
    /// before older mail from others (dec-01a18ee0 item 14).
    #[serde(default = "default_reports_to")]
    pub reports_to: String,
    /// Extra allowed commands for a Claude worker, in Claude's rule syntax
    /// (`Bash(npm test *)`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// Branches besides `main` a worker may never move or commit to.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protect: Vec<String>,
    /// A commit or branch. For a reviewer, the one whose AGENTS.md gives
    /// the rules; for a worker, where a new worktree starts, before any
    /// dependency or `main_ref` (`crate::install::worktree::resolve_base`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// The worktree `cwd` is in and its git folder, pinned by the launcher
    /// the first time it runs the agent there (orchestrator, 2026-10-21).
    /// Every launcher git command for the agent names them, and a turn is
    /// refused when the checkout's `.git` no longer points there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<Pinned>,
}

pub fn default_mode() -> String {
    "auto".into()
}

pub fn default_reports_to() -> String {
    "orchestrator".into()
}

/// The spec in an agent's saved launcher state, read without the
/// launcher's other fields: what the kernel needs to compare a running
/// agent's role and `reports_to` with the graph ref's definition.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SavedSpec {
    pub spec: AgentSpec,
}

/// An agent's saved launcher state file in the launcher's folder: mdkg-run
/// writes its `AgentState` there.
pub fn state_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.json", file_name(name)))
}

/// Reads an agent's saved launcher state as `T`: mdkg-run's `AgentState`,
/// or a part of it such as [`SavedSpec`]. `None` when the agent has none.
pub fn load<T: serde::de::DeserializeOwned>(dir: &Path, name: &str) -> Result<Option<T>, RunError> {
    let path = state_path(dir, name);
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            RunError::failure(
                crate::error::CODE_IO,
                format!("{} isn't a launcher state file: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RunError::io("can't read the agent's state", e)),
    }
}

/// Who holds an agent's turn lease: the launcher process, so a later
/// launcher can tell a dead holder from a live one (orchestrator,
/// 2026-10-21). It lives in the launcher's folder, which no agent can write.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub holder: String,
    pub host: String,
    pub pid: u32,
    /// The process's start time as `ps` prints it, so a reused pid isn't
    /// mistaken for the holder.
    pub started: String,
    /// The boot the process ran in (`kern.bootsessionuuid` on macOS,
    /// `/proc/sys/kernel/random/boot_id` on Linux), so a holder from an
    /// earlier boot is known gone, and one from this boot is known to be
    /// on this machine even after its host name changed. Empty when it
    /// couldn't be read, and in an older build's record.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub boot_id: String,
}

/// How many turns showed a message to the agent without acking it
/// (friction 62): a failed turn acks nothing, so its mail comes again. The
/// prompt marks a repeat, and after mdkg-run's `SHOWS_MAX` shows the
/// message is set aside. Kept per agent in the launcher's folder and
/// written under the turn lease; a missing or unreadable record counts
/// nothing. A failed turn gives its shows back unless the failure was its
/// own (decided, dec-01a18ee0 item 8), but a launcher killed between
/// counting and that take-back leaves them standing: rare, and accepted
/// for 0.7.1 (review of c5e4782a).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shows {
    /// By message id.
    #[serde(default)]
    pub messages: std::collections::BTreeMap<String, Shown>,
}

/// One message's shows ([`Shows`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shown {
    /// Its sequence, so the oldest go first when the record is full.
    pub seq: u64,
    /// Turns that showed it and didn't ack it.
    pub shows: u32,
}

/// The most messages [`Shows`] keeps: the oldest go first. A turn shows at
/// most a page of mail, and acked mail never comes again.
const SHOWS_KEPT: usize = 256;

pub fn shows_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.shows", file_name(name)))
}

impl Shows {
    pub fn load(dir: &Path, name: &str) -> Self {
        mdkg_git::read_capped(&shows_path(dir, name), 1 << 20)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// How many earlier turns showed `id` without acking it.
    pub fn count(&self, id: &str) -> u32 {
        self.messages.get(id).map_or(0, |s| s.shows)
    }

    /// Counts one more show of each message.
    pub fn shown<'a>(&mut self, messages: impl IntoIterator<Item = (&'a str, u64)>) {
        for (id, seq) in messages {
            let e = self.messages.entry(id.to_string()).or_default();
            e.seq = seq;
            e.shows = e.shows.saturating_add(1);
        }
        while self.messages.len() > SHOWS_KEPT {
            let oldest = self
                .messages
                .iter()
                .min_by_key(|(id, s)| (s.seq, (*id).clone()))
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => self.messages.remove(&id),
                None => break,
            };
        }
    }

    /// Takes back one show of each message, for a failed turn that never
    /// delivered its prompt or whose failure wasn't the mail's: the model at
    /// capacity or the subscription's usage limit.
    pub fn unshown<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>) {
        for id in ids {
            if let Some(e) = self.messages.get_mut(id) {
                e.shows = e.shows.saturating_sub(1);
                if e.shows == 0 {
                    self.messages.remove(id);
                }
            }
        }
    }

    /// Forgets messages that were acked.
    pub fn acked<'a>(&mut self, ids: impl IntoIterator<Item = &'a String>) {
        for id in ids {
            self.messages.remove(id);
        }
    }

    pub fn save(&self, dir: &Path, name: &str) -> Result<(), RunError> {
        fs::create_dir_all(dir).map_err(|e| RunError::io("can't create the launcher folder", e))?;
        let path = shows_path(dir, name);
        let tmp = path.with_extension("shows.tmp");
        let text = serde_json::to_vec(self)
            .map_err(|e| RunError::failure(crate::error::CODE_IO, e.to_string()))?;
        fs::write(&tmp, text).map_err(|e| RunError::io("can't record the mail shown", e))?;
        fs::rename(&tmp, &path).map_err(|e| RunError::io("can't record the mail shown", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_count_forget_and_keep_the_newest_when_full() {
        let dir = std::env::temp_dir().join(format!("mdkg-shows-{}", uuid::Uuid::now_v7()));
        assert_eq!(Shows::load(&dir, "a"), Shows::default(), "none yet");
        let mut s = Shows::default();
        s.shown([("m1", 1), ("m2", 2)]);
        s.shown([("m1", 1)]);
        assert_eq!((s.count("m1"), s.count("m2"), s.count("m3")), (2, 1, 0));
        s.unshown(&["m1".to_string(), "m2".to_string(), "m3".to_string()]);
        assert_eq!((s.count("m1"), s.count("m2")), (1, 0), "taken back");
        assert!(!s.messages.contains_key("m2"), "none left is forgotten");
        s.shown([("m1", 1)]);
        s.acked(&["m1".to_string()]);
        assert_eq!(s.count("m1"), 0);
        s.save(&dir, "a").expect("save");
        assert_eq!(Shows::load(&dir, "a"), s);
        fs::write(shows_path(&dir, "a"), "{not json").expect("w");
        assert_eq!(
            Shows::load(&dir, "a"),
            Shows::default(),
            "unreadable counts nothing"
        );
        let ids: Vec<String> = (0..SHOWS_KEPT as u64 + 5)
            .map(|n| format!("x{n}"))
            .collect();
        let mut s = Shows::default();
        s.shown(
            ids.iter()
                .enumerate()
                .map(|(n, id)| (id.as_str(), n as u64)),
        );
        assert_eq!(s.messages.len(), SHOWS_KEPT);
        assert_eq!(s.count("x0"), 0, "the oldest went first");
        assert_eq!(s.count(&format!("x{}", SHOWS_KEPT + 4)), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn names_are_plain_and_never_reserved() {
        for bad in [
            "",
            "human:peer",
            "Role:x",
            "run:a",
            "mdkg:receipts",
            "MDKG:other",
            "graph:other",
            "Graph:x",
            "a/b",
            "../x",
            ".hidden",
            "a b",
            "Lane",
        ] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
        for good in [
            "go-lane-b",
            "codex:pr19-4226245",
            "a.b_c",
            "mdkg",
            "mdkg-worker",
            "x:mdkg:receipt",
        ] {
            assert!(check_name(good).is_ok(), "{good}");
        }
    }

    #[test]
    fn a_saved_spec_reads_from_the_launcher_state_file() {
        // The file mdkg-run's AgentState is saved as: the spec part is read,
        // with its defaults, and the launcher's other fields are left to it.
        let dir = std::env::temp_dir().join(format!(
            "mdkg-session-saved-spec-{}-{}",
            std::process::id(),
            mdkg_format::time::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        assert_eq!(load::<SavedSpec>(&dir, "codex:rev").expect("read"), None);
        let saved = serde_json::json!({
            "spec": {"name": "codex:rev", "harness": "codex", "role": "reviewer", "cwd": "/w"},
            "turns": 3,
            "session": "s1"
        });
        std::fs::write(state_path(&dir, "codex:rev"), saved.to_string()).expect("write");
        assert!(state_path(&dir, "codex:rev").ends_with("codex%3Arev.json"));
        let spec = load::<SavedSpec>(&dir, "codex:rev")
            .expect("read")
            .expect("saved")
            .spec;
        assert_eq!(
            (
                spec.harness,
                spec.role,
                spec.reports_to.as_str(),
                spec.mode.as_str()
            ),
            (Harness::Codex, Role::Reviewer, "orchestrator", "auto")
        );
        std::fs::write(state_path(&dir, "codex:rev"), "{").expect("write");
        let err = load::<SavedSpec>(&dir, "codex:rev").expect_err("not a state file");
        assert_eq!(err.code, crate::error::CODE_IO);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_run_folder_and_its_file_names_keep_their_layout() {
        // The on-disk layout other builds and older records read: the
        // folder is `<git common dir>/mdkg/run`, and a name's ':' is
        // written `%3A`, nothing else changed.
        let dir = std::env::temp_dir().join(format!(
            "mdkg-session-run-dir-{}-{}",
            std::process::id(),
            mdkg_format::time::now_ms()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ok = std::process::Command::new("git")
            .args(["init", "-q", "-b", "main"])
            .current_dir(&dir)
            .status()
            .expect("git starts")
            .success();
        assert!(ok, "git init");
        let root = std::fs::canonicalize(&dir).expect("canonical");
        assert_eq!(
            run_dir(&root).expect("run dir"),
            root.join(".git").join("mdkg").join("run")
        );
        for (name, file) in [
            ("lane", "lane"),
            ("codex:pr19", "codex%3Apr19"),
            ("x:mdkg:receipt", "x%3Amdkg%3Areceipt"),
            ("a.b_c-d", "a.b_c-d"),
        ] {
            assert_eq!(file_name(name), file, "{name}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
