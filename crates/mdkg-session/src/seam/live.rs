//! `starting` and `spawned` (the edd's turn.starting and turn.spawned),
//! and the live-turn record's kernel form (H14).
//!
//! `starting` writes the record with the turn's actor, worktree, marker,
//! launcher, machine and deadline and no process, then journals
//! `harness.starting`; a record that can't be written refuses the spawn.
//! The record is written beside the launcher's locked marker in
//! `<common>/mdkg/hooks/turns/`, as `<turn id>.seam`, and removed when the
//! runner drops it at the turn's end. A crash leaves it, for the next
//! supervisor of that agent to classify ([`super::classify`]).
//!
//! With the gate (H19), the harness is started through [`gate`], which
//! writes its own pid, group and start time into the record before it
//! `exec`s the harness, so no harness instruction runs before a record
//! names it. Without it (a library caller that has no binary to start),
//! `spawned` names the process just after the spawn, as before.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Harness;
use crate::error::RunError;
use crate::journal;

/// The record's schema.
pub const SCHEMA: &str = "mdkg.seam.live_turn.v1";

/// One live turn, as the kernel records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveRecord {
    pub schema: String,
    pub turn_id: String,
    /// The agent the turn runs as.
    pub actor: String,
    /// The folder the harness runs in.
    pub worktree: PathBuf,
    /// The harness's name, as the runner gives it.
    pub harness: String,
    /// The harness's process, once spawned.
    #[serde(default)]
    pub process: Option<LiveProcess>,
    /// The turn marker's name (the turn's `MDKG_RUN_TURN`), which ties
    /// the record to its locked `.json` marker. Absent from records written
    /// before the gate, as are the fields after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<String>,
    /// The launcher that runs the turn, so the record stands alone after a
    /// crash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<LiveLauncher>,
    /// The host's name and boot id when the turn started: a record from
    /// another boot is gone at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_id: Option<String>,
    /// The turn's term, its start plus its timeout, in Unix ms; absent for
    /// a turn with no timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
}

/// The launcher process, by pid and start time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveLauncher {
    pub pid: u32,
    pub started: String,
}

/// A harness process, by pid and start time, and the process group it
/// leads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveProcess {
    pub pid: u32,
    /// Its start time as the process table gives it; empty when the
    /// process was gone before it could be read.
    pub started: String,
    pub group: u32,
}

/// Where `turn_id`'s record is kept.
pub fn path(common: &Path, turn_id: &str) -> PathBuf {
    crate::hooks::dir(common)
        .join("turns")
        .join(format!("{turn_id}.seam"))
}

/// `turn_id`'s record, while it's kept.
pub fn read(common: &Path, turn_id: &str) -> Option<LiveRecord> {
    read_path(&path(common, turn_id))
}

fn read_path(path: &Path) -> Option<LiveRecord> {
    let bytes = read_bytes(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The most a record may hold; a larger one isn't a record.
pub(crate) const RECORD_MAX: u64 = 64 * 1024;

/// A record's bytes, read without following a link and without blocking on
/// a FIFO: only a regular file of at most [`RECORD_MAX`] bytes is read, so a
/// planted link, FIFO or device in the shared turns folder can't hang or
/// exhaust a reader. Anything else is an error, and its reader skips it.
pub(crate) fn read_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    let file = std::fs::File::from(fd);
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(RECORD_MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > RECORD_MAX {
        return Err(std::io::Error::other("too large"));
    }
    Ok(bytes)
}

/// The gate's exit when it refuses to start the harness: its parent isn't
/// the recorded launcher, its start time can't be read, or the record
/// can't be written. Nothing ran.
pub const GATE_REFUSED: i32 = 125;
/// The gate's exit when the harness's `exec` fails.
pub const GATE_EXEC_FAILED: i32 = 127;

/// The words that start the gate in front of the harness's program and
/// arguments: `agents turn gate <record> <launcher pid> --`.
pub fn gate_args(record: &Path) -> Vec<std::ffi::OsString> {
    vec![
        "agents".into(),
        "turn".into(),
        "gate".into(),
        record.as_os_str().to_owned(),
        std::process::id().to_string().into(),
        "--".into(),
    ]
}

/// The gate (H19), run as `agents turn gate <record> <launcher pid> --
/// <program> [args...]` by the runner, in the process group the runner
/// made for it: it checks its parent is still the launcher the record
/// names, reads its own start time, writes its pid, group and start time
/// into the record (staged, renamed, synced), and only then `exec`s the
/// harness, which keeps its pid, group and start time. It opens no store
/// and runs no git. Returns the exit code when it doesn't `exec`.
pub fn gate(args: &[std::ffi::OsString]) -> i32 {
    match gate_checked(args) {
        Ok((program, rest)) => {
            use std::os::unix::process::CommandExt as _;
            let e = std::process::Command::new(&program).args(rest).exec();
            eprintln!(
                "mdkg: can't start {}: {}",
                crate::digest::terminal_safe(&program.to_string_lossy()),
                crate::digest::terminal_safe(&e.to_string())
            );
            // Nothing started: the record stops naming this process, so the
            // runner ends the turn not_started. Best effort.
            unname(Path::new(&args[0]));
            GATE_EXEC_FAILED
        }
        Err(why) => {
            eprintln!("mdkg: the turn gate refused to start the harness: {why}");
            GATE_REFUSED
        }
    }
}

fn gate_checked(
    args: &[std::ffi::OsString],
) -> Result<(std::ffi::OsString, &[std::ffi::OsString]), String> {
    let [record, launcher, dashes, program, rest @ ..] = args else {
        return Err(
            "usage: agents turn gate <record> <launcher pid> -- <program> [args...]".into(),
        );
    };
    if dashes != "--" {
        return Err(
            "usage: agents turn gate <record> <launcher pid> -- <program> [args...]".into(),
        );
    }
    let launcher: u32 = launcher
        .to_str()
        .and_then(|s| s.parse().ok())
        .ok_or("the launcher pid isn't a number")?;
    if std::os::unix::process::parent_id() != launcher {
        return Err("its launcher is no longer its parent".into());
    }
    let path = Path::new(record);
    let bytes = read_bytes(path).map_err(|e| format!("can't read the turn's record: {e}"))?;
    // As a value, so fields a newer build added survive the write.
    let mut value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "the turn's record isn't valid")?;
    if value
        .pointer("/launcher/pid")
        .and_then(serde_json::Value::as_u64)
        != Some(u64::from(launcher))
    {
        return Err("the turn's record names another launcher".into());
    }
    if !value.get("process").is_none_or(serde_json::Value::is_null) {
        return Err("the turn's record already names a process".into());
    }
    let pid = std::process::id();
    let started = crate::host::started(pid)
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
        .ok_or("can't read its own start time")?;
    let group = rustix::process::getpgrp().as_raw_nonzero().get() as u32;
    value["process"] = serde_json::json!({"pid": pid, "started": started, "group": group});
    let bytes = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
    replace_synced(path, &path.with_extension("seam.gate"), &bytes)
        .map_err(|e| format!("can't write the turn's record: {e}"))?;
    // Renamed, the record names this process for every reader; a folder
    // sync that fails only leaves it less durable across a machine crash,
    // which ends the harness too. Refusing now would leave a record naming
    // a harness that never ran.
    if let Err(e) = sync_folder(path) {
        eprintln!(
            "mdkg: warning: the turn's record is written but its folder couldn't be synced: {}",
            crate::digest::terminal_safe(&e.to_string())
        );
    }
    Ok((program.clone(), rest))
}

/// Takes the process out of the record at `path` after a gate that wrote
/// it couldn't `exec`. Best effort: a record that can't be rewritten still
/// names a process that ends now, which a reader finds gone.
fn unname(path: &Path) {
    let Ok(bytes) = read_bytes(path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return;
    };
    value["process"] = serde_json::Value::Null;
    if let Ok(bytes) = serde_json::to_vec(&value)
        && replace_synced(path, &path.with_extension("seam.gate"), &bytes).is_ok()
    {
        let _ = sync_folder(path);
    }
}

/// `starting`'s request, in-process.
#[derive(Debug)]
pub struct StartingRequest<'a> {
    pub common: &'a Path,
    pub turn_id: &'a str,
    pub actor: &'a str,
    pub worktree: &'a Path,
    pub harness: Harness,
    /// The turn's marker name.
    pub mark: Option<&'a str>,
    /// This launcher's start time, as its marker records it.
    pub launcher_started: &'a str,
    /// The turn's term, in Unix ms.
    pub deadline_ms: Option<u64>,
    /// The harness starts through [`gate`], which names its process.
    pub gated: bool,
}

/// A written record, removed when dropped.
#[derive(Debug)]
pub struct LiveTurn {
    path: PathBuf,
    record: LiveRecord,
    /// The harness's start time, being read off the turn's path.
    start_time: Option<std::sync::mpsc::Receiver<String>>,
    /// The gate names the process; until it has, the runner only reads.
    gated: bool,
    /// The spawned child's pid, which the gate's write must name.
    child: Option<u32>,
}

/// Writes `bytes` to `path` by staging beside it, syncing and renaming,
/// then syncs the folder.
fn write_synced(path: &Path, staged: &Path, bytes: &[u8]) -> std::io::Result<()> {
    replace_synced(path, staged, bytes)?;
    sync_folder(path)
}

/// Writes `bytes` to `path` by staging beside it, syncing and renaming.
fn replace_synced(path: &Path, staged: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let written = (|| {
        let mut file = std::fs::File::create(staged)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(staged, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(staged);
    }
    written
}

/// Syncs the folder `path` is in.
fn sync_folder(path: &Path) -> std::io::Result<()> {
    mdkg_format::fs::sync_dir(path.parent().expect("the turns folder"))
}

impl LiveTurn {
    fn write(&self) -> std::io::Result<()> {
        let dir = self.path.parent().expect("the turns folder");
        std::fs::create_dir_all(dir)?;
        let bytes = serde_json::to_vec(&self.record).map_err(std::io::Error::other)?;
        write_synced(&self.path, &self.path.with_extension("seam.tmp"), &bytes)
    }

    /// Whether the record names the spawned child: always without the
    /// gate; with it, once the gate has written it. Read afresh.
    pub fn names_child(&mut self) -> bool {
        self.settle();
        !self.gated
            || self
                .record
                .process
                .as_ref()
                .is_some_and(|p| Some(p.pid) == self.child)
    }
}

impl Drop for LiveTurn {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The live-turn record without a process, synced, then, from here the
/// harness may have run, `harness.starting` in the journal, synced. A
/// record or a journal that can't be written refuses the spawn: the turn
/// ends `not_started`.
pub fn starting(
    journal: Option<&mut journal::Writer>,
    req: StartingRequest<'_>,
) -> Result<Option<LiveTurn>, RunError> {
    let live = LiveTurn {
        path: path(req.common, req.turn_id),
        record: LiveRecord {
            schema: SCHEMA.into(),
            turn_id: req.turn_id.into(),
            actor: req.actor.into(),
            worktree: req.worktree.to_path_buf(),
            harness: req.harness.as_str().into(),
            process: None,
            mark: req.mark.map(str::to_string),
            launcher: Some(LiveLauncher {
                pid: std::process::id(),
                started: req.launcher_started.into(),
            }),
            host: crate::host::this_host(),
            boot_id: crate::host::this_boot(),
            deadline_ms: req.deadline_ms,
        },
        start_time: None,
        gated: req.gated,
        child: None,
    };
    live.write()
        .map_err(|e| RunError::io("can't write the turn's live record", e))?;
    if let Some(writer) = journal {
        writer.harness_starting(req.harness)?;
    }
    Ok(Some(live))
}

/// The harness's process is running as `pid`, the leader of its own
/// process group: the record names it at once. Its start time, which
/// takes a process-table read, is read on a thread of its own, so nothing
/// on the turn's path waits for it (review of 3a6d8300): the runner's
/// watch loop calls [`LiveTurn::settle`] to add it once it's read.
pub fn spawned(live: Option<&mut LiveTurn>, pid: u32) {
    spawned_with(live, pid, |pid| {
        crate::host::started(pid).ok().flatten().unwrap_or_default()
    });
}

fn spawned_with(live: Option<&mut LiveTurn>, pid: u32, read: fn(u32) -> String) {
    let Some(live) = live else {
        return;
    };
    live.child = Some(pid);
    if live.gated {
        // The gate writes it; the watch loop reads it back.
        return;
    }
    live.record.process = Some(LiveProcess {
        pid,
        started: String::new(),
        group: pid,
    });
    if let Err(e) = live.write() {
        warn(&e);
    }
    let (sent, received) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(read(pid));
    });
    live.start_time = Some(received);
}

impl LiveTurn {
    /// Adds the harness's start time once it has been read, without
    /// waiting for it.
    /// With the gate, reads the record back until it names the child.
    pub fn settle(&mut self) {
        if self.gated {
            if self.record.process.is_none()
                && let Some(read) = read_path(&self.path)
                && read.process.as_ref().map(|p| p.pid) == self.child
                && self.child.is_some()
            {
                self.record = read;
            }
            return;
        }
        let Some(received) = &self.start_time else {
            return;
        };
        let started = match received.try_recv() {
            Ok(started) => started,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => String::new(),
        };
        self.start_time = None;
        if started.is_empty() {
            return;
        }
        if let Some(process) = self.record.process.as_mut() {
            process.started = started;
        }
        if let Err(e) = self.write() {
            warn(&e);
        }
    }
}

fn warn(e: &std::io::Error) {
    eprintln!(
        "warning: can't write the turn's live record: {}",
        crate::digest::terminal_safe(&e.to_string())
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starting_records_the_turn_spawned_adds_its_process_and_the_end_removes_it() {
        let common = std::env::temp_dir().join(format!("mdkg-seam-live-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&common).expect("common");
        let turn_id = uuid::Uuid::now_v7().to_string();
        let worktree = common.join("wt");
        // Today's locked launcher records are `.json`; this one never is,
        // so the outside-turn scan, which reads only those, skips it.
        assert_eq!(
            path(&common, &turn_id).extension().and_then(|e| e.to_str()),
            Some("seam")
        );
        let mut live = starting(
            None,
            StartingRequest {
                common: &common,
                turn_id: &turn_id,
                actor: "coder",
                worktree: &worktree,
                harness: Harness::Codex,
                mark: Some("m-1"),
                launcher_started: "Wed Nov 11 04:00:00 2026",
                deadline_ms: Some(42),
                gated: false,
            },
        )
        .expect("starting")
        .expect("written");
        assert_eq!(
            read(&common, &turn_id),
            Some(LiveRecord {
                schema: SCHEMA.into(),
                turn_id: turn_id.clone(),
                actor: "coder".into(),
                worktree: worktree.clone(),
                harness: "codex".into(),
                process: None,
                mark: Some("m-1".into()),
                launcher: Some(LiveLauncher {
                    pid: std::process::id(),
                    started: "Wed Nov 11 04:00:00 2026".into(),
                }),
                host: crate::host::this_host(),
                boot_id: crate::host::this_boot(),
                deadline_ms: Some(42),
            })
        );
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("a process");
        spawned(Some(&mut live), child.id());
        let process = read(&common, &turn_id)
            .and_then(|r| r.process)
            .expect("the process");
        assert_eq!(process.pid, child.id());
        assert_eq!(process.group, child.id());
        // Its start time follows, once read.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let process = loop {
            live.settle();
            let process = read(&common, &turn_id)
                .and_then(|r| r.process)
                .expect("the process");
            if !process.started.is_empty() || std::time::Instant::now() > deadline {
                break process;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert_eq!(
            process.started,
            crate::host::started(child.id())
                .ok()
                .flatten()
                .unwrap_or_default()
        );
        assert!(!process.started.is_empty(), "a live process's start time");
        let _ = child.kill();
        let _ = child.wait();
        drop(live);
        assert!(read(&common, &turn_id).is_none());
        assert!(!path(&common, &turn_id).exists());
        let _ = std::fs::remove_dir_all(&common);
    }

    #[test]
    fn a_slow_start_time_read_never_holds_up_the_turn() {
        let common = std::env::temp_dir().join(format!("mdkg-seam-live-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&common).expect("common");
        let mut live = starting(
            None,
            StartingRequest {
                common: &common,
                turn_id: "t-slow",
                actor: "coder",
                worktree: &common,
                harness: Harness::Claude,
                mark: None,
                launcher_started: "",
                deadline_ms: None,
                gated: false,
            },
        )
        .expect("starting")
        .expect("written");
        fn slow(_: u32) -> String {
            std::thread::sleep(std::time::Duration::from_secs(2));
            "Wed Nov  4 00:00:00 2026".into()
        }
        let begun = std::time::Instant::now();
        spawned_with(Some(&mut live), 4242, slow);
        live.settle();
        assert!(
            begun.elapsed() < std::time::Duration::from_secs(1),
            "spawned and settle return before the read ends"
        );
        let process = read(&common, "t-slow")
            .and_then(|r| r.process)
            .expect("the pid");
        assert_eq!(
            (process.pid, process.group, process.started.as_str()),
            (4242, 4242, "")
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while live.start_time.is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
            live.settle();
        }
        let process = read(&common, "t-slow")
            .and_then(|r| r.process)
            .expect("the pid");
        assert_eq!(process.started, "Wed Nov  4 00:00:00 2026");
        drop(live);
        let _ = std::fs::remove_dir_all(&common);
    }

    #[test]
    fn a_record_that_cant_be_written_refuses_the_spawn() {
        let common = std::env::temp_dir().join(format!("mdkg-seam-live-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(crate::hooks::dir(&common)).expect("hooks");
        // A file where the turns folder goes.
        std::fs::write(crate::hooks::dir(&common).join("turns"), "").expect("blocker");
        let live = starting(
            None,
            StartingRequest {
                common: &common,
                turn_id: "t-1",
                actor: "coder",
                worktree: &common,
                harness: Harness::OpenCode,
                mark: None,
                launcher_started: "",
                deadline_ms: None,
                gated: false,
            },
        )
        .expect_err("refused");
        assert!(live.message.contains("live record"), "{}", live.message);
        let _ = std::fs::remove_dir_all(&common);
    }

    #[test]
    fn an_older_record_still_reads_and_the_new_fields_round_trip() {
        // A record from a build before the gate: no marker, launcher,
        // machine or deadline.
        let old = br#"{"schema":"mdkg.seam.live_turn.v1","turn_id":"t","actor":"coder","worktree":"/w","harness":"claude","process":{"pid":7,"started":"","group":7}}"#;
        let record: LiveRecord = serde_json::from_slice(old).expect("an older record reads");
        assert_eq!(
            (
                record.mark,
                record.launcher,
                record.host,
                record.boot_id,
                record.deadline_ms
            ),
            (None, None, None, None, None)
        );
        let new = LiveRecord {
            schema: SCHEMA.into(),
            turn_id: "t".into(),
            actor: "coder".into(),
            worktree: "/w".into(),
            harness: "codex".into(),
            process: None,
            mark: Some("m".into()),
            launcher: Some(LiveLauncher {
                pid: 9,
                started: "Wed Nov 11 04:00:00 2026".into(),
            }),
            host: Some("mac".into()),
            boot_id: Some("b".into()),
            deadline_ms: Some(1),
        };
        let bytes = serde_json::to_vec(&new).expect("written");
        assert_eq!(serde_json::from_slice::<LiveRecord>(&bytes).ok(), Some(new));
        // A reader that knows only today's fields ignores the new ones (the
        // same schema string).
        #[derive(Deserialize)]
        struct Before {
            #[allow(dead_code)]
            turn_id: String,
        }
        assert!(serde_json::from_slice::<Before>(&bytes).is_ok());
    }

    fn gated_record(common: &Path, launcher: u32) -> PathBuf {
        let record = path(common, "t-gate");
        std::fs::create_dir_all(record.parent().expect("turns")).expect("turns");
        let mut value = serde_json::json!({
            "schema": SCHEMA, "turn_id": "t-gate", "actor": "coder", "worktree": "/w",
            "harness": "claude", "launcher": {"pid": launcher, "started": "x"},
            "a_newer_field": 1,
        });
        value["process"] = serde_json::Value::Null;
        std::fs::write(&record, serde_json::to_vec(&value).expect("json")).expect("record");
        record
    }

    fn gate_words(record: &Path, launcher: u32) -> Vec<std::ffi::OsString> {
        vec![
            record.as_os_str().to_owned(),
            launcher.to_string().into(),
            "--".into(),
            "/bin/true".into(),
            "an arg".into(),
        ]
    }

    #[test]
    fn the_gate_names_itself_in_the_record_before_it_starts_the_harness() {
        let common = std::env::temp_dir().join(format!("mdkg-seam-gate-{}", uuid::Uuid::now_v7()));
        let parent = std::os::unix::process::parent_id();
        let record = gated_record(&common, parent);
        let words = gate_words(&record, parent);
        let (program, rest) = gate_checked(&words).expect("the gate passes");
        assert_eq!(
            (program.as_os_str(), rest),
            ("/bin/true".as_ref(), &words[4..])
        );
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).expect("record")).expect("json");
        let me = std::process::id();
        assert_eq!(written["process"]["pid"], me);
        assert_eq!(
            written["process"]["group"],
            rustix::process::getpgrp().as_raw_nonzero().get() as u32
        );
        assert_eq!(
            written["process"]["started"].as_str(),
            crate::host::started(me).ok().flatten().as_deref()
        );
        assert_eq!(
            written["a_newer_field"], 1,
            "fields it doesn't know survive"
        );
        // Once a record names a process, no gate writes it again.
        assert!(gate_checked(&words).is_err());
        let _ = std::fs::remove_dir_all(&common);
    }

    #[test]
    fn the_gate_refuses_when_its_parent_isnt_the_recorded_launcher() {
        let common = std::env::temp_dir().join(format!("mdkg-seam-gate-{}", uuid::Uuid::now_v7()));
        let parent = std::os::unix::process::parent_id();
        // Its parent, but the record names another launcher.
        let record = gated_record(&common, parent + 1);
        assert!(gate_checked(&gate_words(&record, parent)).is_err());
        // The record names it, but its parent is another process.
        let record = gated_record(&common, parent + 1);
        assert!(gate_checked(&gate_words(&record, parent + 1)).is_err());
        let value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).expect("record")).expect("json");
        assert!(value["process"].is_null(), "nothing written");
        // A record that can't be read.
        assert!(gate_checked(&gate_words(&common.join("none.seam"), parent)).is_err());
        // No program.
        assert!(gate_checked(&gate_words(&record, parent)[..3]).is_err());
        let _ = std::fs::remove_dir_all(&common);
    }
}
