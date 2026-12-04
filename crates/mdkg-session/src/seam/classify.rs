//! Whether a live-turn record's turn is live, from the record and the
//! process table only, never a clock (H14's table, part 2 of the idle-cost
//! design).
//!
//! The machine first, as [`crate::host::holder_gone`] decides it: an equal
//! boot id is this machine whatever the host is called now; another boot of
//! this host is gone (every process ended at the reboot); a record that
//! names neither this boot nor this host is uncertain. Then the launcher's
//! lock, then the harness's process by pid and start time, and its group.
//! Uncertain never counts as gone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::live::{LiveProcess, LiveRecord};

/// A record's turn, as a reader classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    /// Its launcher holds the turn's lock.
    Live,
    /// Its launcher is gone but its harness runs, verified by its start
    /// time.
    Orphaned,
    /// Neither live nor gone can be shown.
    Uncertain,
    /// Nothing of the turn runs.
    Gone,
}

impl TurnState {
    /// `live`, `orphaned`, `uncertain` or `gone`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Orphaned => "orphaned",
            Self::Uncertain => "uncertain",
            Self::Gone => "gone",
        }
    }

    /// Whether the turn may still be running: anything but gone.
    pub fn running(self) -> bool {
        self != Self::Gone
    }
}

/// One row of the process table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub parent: u32,
    /// Its process group; 0 for another user's process on macOS, whose
    /// group is asked of the kernel only when a check names a group.
    pub group: u32,
    /// Its UTC start time in `ps -o lstart=` format. [`Table::read`] keeps
    /// the padding on single-digit days. [`Table::parse`] collapses spaces.
    /// Compare with [`compare_starts`]. Empty for another user's process on macOS.
    pub started: String,
    pub zombie: bool,
}

/// One read of the process table: pid, parent, group, state and start
/// time; never command arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Table {
    rows: BTreeMap<u32, Proc>,
    /// Processes that couldn't be read (other users'), whose rows, when
    /// there are any, hold only their parent.
    foreign: std::collections::BTreeSet<u32>,
}

impl Table {
    /// The table now, read in place (libproc on macOS, `/proc` on Linux):
    /// no process is started. An error when it can't be read: that never
    /// proves a process gone.
    pub fn read() -> Result<Self, String> {
        let read = super::procs::table().map_err(|err| err.to_string())?;
        Ok(Self {
            rows: read.rows,
            foreign: read.foreign,
        })
    }

    /// The table from `ps -A -o pid=,ppid=,pgid=,stat=,lstart=`'s text.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut table = BTreeMap::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let fields: Vec<_> = line.split_whitespace().collect();
            if fields.len() != 9 {
                return Err("incomplete process identity".into());
            }
            let number = |s: &str| s.parse::<u32>().map_err(|_| "invalid process identity");
            let proc = Proc {
                parent: number(fields[1])?,
                group: number(fields[2])?,
                zombie: fields[3].starts_with('Z'),
                started: fields[4..].join(" "),
            };
            if table.insert(number(fields[0])?, proc).is_some() {
                return Err("ambiguous process identity".into());
            }
        }
        Ok(Self::of(table))
    }

    /// A table of these rows (tests).
    pub fn of(rows: impl IntoIterator<Item = (u32, Proc)>) -> Self {
        Self {
            rows: rows.into_iter().collect(),
            foreign: Default::default(),
        }
    }

    pub fn get(&self, pid: u32) -> Option<&Proc> {
        self.rows.get(&pid)
    }

    /// Every row, by pid.
    pub fn rows(&self) -> impl Iterator<Item = (u32, &Proc)> {
        self.rows.iter().map(|(pid, p)| (*pid, p))
    }

    /// Whether a running (not zombie) process other than `except` is in
    /// `group`. A process that couldn't be read is found by asking the
    /// kernel for the group's members, and counts as running, its state
    /// unread; when they can't be listed, the group counts as running.
    pub fn group_runs(&self, group: u32, except: Option<u32>) -> bool {
        self.group_runs_by(group, except, super::procs::group_members)
    }

    fn group_runs_by(
        &self,
        group: u32,
        except: Option<u32>,
        members: impl Fn(u32) -> Option<Vec<u32>>,
    ) -> bool {
        let ours = self
            .rows
            .iter()
            .any(|(pid, p)| p.group == group && !p.zombie && Some(*pid) != except);
        ours || (!self.foreign.is_empty()
            && members(group).is_none_or(|m| {
                m.iter()
                    .any(|pid| self.foreign.contains(pid) && Some(*pid) != except)
            }))
    }

    /// Whether `ancestor` is `pid` or one of its ancestors. An ancestry
    /// that can't be followed (a pid missing from the table, a cycle, more
    /// than 128 levels) is an error, never false.
    pub fn descends(&self, pid: u32, ancestor: u32) -> Result<bool, String> {
        Ok(self.nearest(pid, |p| p == ancestor)?.is_some())
    }

    /// The nearest of `pid` and its ancestors that `wanted` picks.
    pub fn nearest(&self, pid: u32, wanted: impl Fn(u32) -> bool) -> Result<Option<u32>, String> {
        let mut pid = pid;
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..128 {
            if wanted(pid) {
                return Ok(Some(pid));
            }
            if pid == 0 || pid == 1 {
                return Ok(None);
            }
            if !seen.insert(pid) {
                return Err("cyclic process ancestry".into());
            }
            pid = self.get(pid).ok_or("incomplete process ancestry")?.parent;
        }
        Err("process ancestry exceeds limit".into())
    }

    /// Whether `process` is the running process its record names: its pid
    /// with its start time, not a zombie.
    pub fn verified(&self, process: &LiveProcess) -> bool {
        !process.started.is_empty()
            && self
                .get(process.pid)
                .is_some_and(|p| !p.zombie && same_start(&p.started, &process.started))
    }
}

/// How two start times compare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Starts {
    /// The same text, spaces collapsed (`ps` pads the day of the month).
    Same,
    /// A second apart, on Linux: there a start time is the boot time plus
    /// the ticks since, and the boot time moves with clock steps and
    /// `ps` versions, so a record `ps` wrote and a read in place can
    /// differ by a second. It can also be a pid reused a second later, so
    /// it neither verifies a process nor proves one gone. The launcher's
    /// `mdkg_run::turn::holder_gone_for` accepts Near for re-exec recovery
    /// when the claimant also matches the recorded holder and PID on the
    /// same boot (or host when a boot ID is missing).
    Near,
    /// Different starts: another process.
    Other,
}

/// How start times `a` and `b` compare.
pub fn compare_starts(a: &str, b: &str) -> Starts {
    if a.split_whitespace().eq(b.split_whitespace()) {
        return Starts::Same;
    }
    let near = cfg!(target_os = "linux")
        && super::procs::lstart_secs(a)
            .zip(super::procs::lstart_secs(b))
            .is_some_and(|(a, b)| (a - b).abs() <= 1);
    if near { Starts::Near } else { Starts::Other }
}

/// Whether `a` and `b` are the same start ([`Starts::Same`]).
pub fn same_start(a: &str, b: &str) -> bool {
    compare_starts(a, b) == Starts::Same
}

/// This machine, as a record names one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Here {
    pub boot: Option<String>,
    pub host: Option<String>,
}

impl Here {
    pub fn now() -> Self {
        Self {
            boot: crate::host::this_boot(),
            host: crate::host::this_host(),
        }
    }
}

/// `record`'s state. `lock_held`: the turn's `.json` marker is locked (its
/// launcher lives). `table`: the process table, or `None` when `ps` can't
/// be run.
pub fn classify(
    record: &LiveRecord,
    lock_held: bool,
    here: &Here,
    table: Option<&Table>,
) -> TurnState {
    let boot = record.boot_id.as_deref().filter(|b| !b.is_empty());
    let this_boot = boot.is_some() && here.boot.as_deref() == boot;
    let named_here = here.host.is_some() && here.host == record.host;
    if !this_boot && !named_here {
        return TurnState::Uncertain;
    }
    if !this_boot && boot.is_some() && here.boot.is_some() {
        return TurnState::Gone;
    }
    if lock_held {
        return TurnState::Live;
    }
    let Some(process) = &record.process else {
        // No harness yet and no launcher: nothing names a process to look
        // for; the restart's scan by turn mark settles it.
        return TurnState::Uncertain;
    };
    let Some(table) = table else {
        return TurnState::Uncertain;
    };
    let row = table.get(process.pid);
    if process.started.is_empty() {
        return if row.is_none() && !table.group_runs(process.group, None) {
            TurnState::Gone
        } else {
            TurnState::Uncertain
        };
    }
    match row {
        // Maybe the harness, maybe a pid reused a second later.
        Some(p) if compare_starts(&p.started, &process.started) == Starts::Near => {
            TurnState::Uncertain
        }
        Some(p) if same_start(&p.started, &process.started) => {
            if !p.zombie {
                TurnState::Orphaned
            } else if table.group_runs(process.group, Some(process.pid)) {
                TurnState::Uncertain
            } else {
                TurnState::Gone
            }
        }
        // Absent, or another start time: a reused pid leading that group,
        // or the same harness whose start text moved, while it has members.
        _ if table.group_runs(process.group, None) => TurnState::Uncertain,
        _ => TurnState::Gone,
    }
}

/// Whether the launcher of the turn `mark` names still holds its marker's
/// lock. The marker is opened without following a link; one that's gone
/// or can't be opened isn't held.
pub fn lock_held(common: &Path, mark: &str) -> bool {
    let path = crate::hooks::turn_file(common, mark);
    let Ok(fd) = rustix::fs::open(
        &path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    ) else {
        return false;
    };
    let file = std::fs::File::from(fd);
    let acquired = file.try_lock_shared();
    matches!(acquired, Err(std::fs::TryLockError::WouldBlock))
}

/// Every live-turn record in the turns folder, in name order, with its
/// path. A record that can't be read or parsed is skipped: it names no
/// process. A link, FIFO, device or oversized file isn't read at all
/// (`live::read_bytes`). No folder is no records.
pub fn records(common: &Path) -> std::io::Result<Vec<(PathBuf, LiveRecord)>> {
    listed(common, false)
}

/// [`records`], for a reader that admits a turn on what it finds: a
/// listing or a record read that fails for any reason other than "not a
/// record" (gone since the listing, a link, not a regular file, too large,
/// or no record's JSON) is an error, since the record it can't read may
/// name a harness that still runs.
fn listed(common: &Path, strict: bool) -> std::io::Result<Vec<(PathBuf, LiveRecord)>> {
    let dir = crate::hooks::dir(common).join("turns");
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut paths = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()?;
    paths.retain(|p| p.extension().and_then(|e| e.to_str()) == Some("seam"));
    paths.sort();
    let mut out = Vec::new();
    for p in paths {
        let bytes = match crate::seam::live::read_bytes(&p) {
            Ok(b) => b,
            Err(e) if strict && !not_a_record(&e) => {
                return Err(std::io::Error::new(
                    e.kind(),
                    format!("{}: {e}", p.display()),
                ));
            }
            Err(_) => continue,
        };
        if let Ok(record) = serde_json::from_slice(&bytes) {
            out.push((p, record));
        }
    }
    Ok(out)
}

/// Whether a record read's error says the file is no record, rather than
/// that it couldn't be read: removed since the listing, a link (`NOFOLLOW`),
/// or refused by `live::read_bytes`'s own checks (not a regular file, too
/// large).
fn not_a_record(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
        || (e.kind() == std::io::ErrorKind::Other && e.raw_os_error().is_none())
        || e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

/// Before a turn of `actor` starts: classifies each of `actor`'s records
/// and removes the gone ones, each with its marker, which no launcher
/// locks; the rest, with their states, are returned. Only the next
/// supervisor of that actor calls this; readers that only check never
/// delete. One folder listing when there are no records, and one `ps` only
/// when a record's lock isn't held. A record or marker that can't be
/// removed is left for the next turn. A gone record's marker is unlocked
/// and unique to its turn, so no live turn's marker is removed. A folder
/// or record that can't be read is an error (review of 2935243d): it may
/// name a harness that still runs, so no turn may start on it.
pub fn sweep(common: &Path, actor: &str) -> std::io::Result<Vec<Kept>> {
    Ok(sweep_counted(common, actor)?.0)
}

/// A record left by a sweep: its path, the record and its state.
pub type Kept = (PathBuf, LiveRecord, TurnState);

/// [`sweep`], with how many gone records of `actor` it removed: each is
/// a turn that ended unseen (its supervisor crashed, or stopped while it
/// waited), whose fault the caller clears.
pub fn sweep_counted(common: &Path, actor: &str) -> std::io::Result<(Vec<Kept>, usize)> {
    let mine: Vec<_> = listed(common, true)?
        .into_iter()
        .filter(|(_, r)| r.actor == actor)
        .collect();
    if mine.is_empty() {
        return Ok((Vec::new(), 0));
    }
    let mut removed = 0;
    let here = Here::now();
    let mut table: Option<Option<Table>> = None;
    let mut left = Vec::new();
    for (path, record) in mine {
        let held = record.mark.as_deref().is_some_and(|m| lock_held(common, m));
        let rows = if held {
            None
        } else {
            table.get_or_insert_with(|| Table::read().ok()).as_ref()
        };
        let state = classify(&record, held, &here, rows);
        if state == TurnState::Gone {
            if let Some(mark) = record.mark.as_deref() {
                let _ = std::fs::remove_file(crate::hooks::turn_file(common, mark));
            }
            let _ = std::fs::remove_file(&path);
            removed += 1;
        } else {
            left.push((path, record, state));
        }
    }
    Ok((left, removed))
}

/// A turn's record that may still run, as `agents status` shows it.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct HarnessTurn {
    pub turn_id: String,
    /// `live` (its launcher runs it), `orphaned` (its harness runs with no
    /// launcher) or `uncertain` (neither can be shown).
    pub state: String,
    /// The harness's pid and the group it leads, once spawned.
    pub pid: Option<u32>,
    pub group: Option<u32>,
    /// The turn's term, when it has one: an orphan's group is stopped then.
    pub deadline: Option<String>,
    /// `run.harness_orphaned` when no launcher of the turn runs it (orphaned
    /// or uncertain): no new turn of the agent starts until it ends.
    pub code: Option<String>,
}

/// Every actor's turns that may still run, from the records in `common`,
/// by actor. Read-only: nothing is removed (only the next supervisor of an
/// actor removes its records). One `ps` only when a record's lock isn't
/// held.
pub fn running(common: &Path) -> BTreeMap<String, Vec<HarnessTurn>> {
    let mut out: BTreeMap<String, Vec<HarnessTurn>> = BTreeMap::new();
    let all = records(common).unwrap_or_default();
    if all.is_empty() {
        return out;
    }
    let here = Here::now();
    let mut table: Option<Option<Table>> = None;
    for (_, record) in all {
        let held = record.mark.as_deref().is_some_and(|m| lock_held(common, m));
        let rows = if held {
            None
        } else {
            table.get_or_insert_with(|| Table::read().ok()).as_ref()
        };
        let state = classify(&record, held, &here, rows);
        if state == TurnState::Gone {
            continue;
        }
        out.entry(record.actor.clone())
            .or_default()
            .push(HarnessTurn::of(&record, state));
    }
    out
}

impl HarnessTurn {
    /// `record` in `state`, as `agents status` shows it.
    pub fn of(record: &LiveRecord, state: TurnState) -> Self {
        Self {
            turn_id: record.turn_id.clone(),
            state: state.as_str().into(),
            pid: record.process.as_ref().map(|p| p.pid),
            group: record.process.as_ref().map(|p| p.group),
            deadline: record.deadline_ms.map(mdkg_format::time::rfc3339_ms),
            code: (state != TurnState::Live)
                .then(|| crate::error::CODE_HARNESS_ORPHANED.to_string()),
        }
    }

    /// As a diagnostic's turn fact: the same fields.
    pub fn fact(self) -> mdkg_format::TurnFact {
        mdkg_format::TurnFact {
            turn_id: self.turn_id,
            state: self.state,
            pid: self.pid,
            group: self.group,
            deadline: self.deadline,
            code: self.code,
        }
    }
}

/// `record`'s state, reading its lock from `common`.
pub fn state_of(
    common: &Path,
    record: &LiveRecord,
    here: &Here,
    table: Option<&Table>,
) -> TurnState {
    let held = record.mark.as_deref().is_some_and(|m| lock_held(common, m));
    classify(record, held, here, table)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T0: &str = "Wed Nov 11 04:00:00 2026";
    const T1: &str = "Wed Nov 11 04:00:01 2026";
    /// A start well apart from [`T0`]: another process on every platform
    /// (on Linux a start a second off is only near).
    const T5: &str = "Wed Nov 11 04:00:05 2026";

    fn here() -> Here {
        Here {
            boot: Some("boot-a".into()),
            host: Some("mac".into()),
        }
    }

    fn record(pid: Option<(u32, &str)>) -> LiveRecord {
        LiveRecord {
            schema: super::super::live::SCHEMA.into(),
            turn_id: "t".into(),
            actor: "coder".into(),
            worktree: "/w".into(),
            harness: "claude".into(),
            process: pid.map(|(pid, started)| LiveProcess {
                pid,
                started: started.into(),
                group: pid,
            }),
            mark: Some("m".into()),
            launcher: None,
            host: Some("mac".into()),
            boot_id: Some("boot-a".into()),
            deadline_ms: None,
        }
    }

    fn proc(parent: u32, group: u32, started: &str, zombie: bool) -> Proc {
        Proc {
            parent,
            group,
            started: started.into(),
            zombie,
        }
    }

    #[test]
    fn the_table_reads_the_machine_rows_first() {
        let table = Table::of([(50, proc(1, 50, T0, false))]);
        let live = record(Some((50, T0)));
        // This boot under another host name: this machine, read on.
        let renamed = Here {
            host: Some("renamed".into()),
            ..here()
        };
        assert_eq!(
            classify(&live, false, &renamed, Some(&table)),
            TurnState::Orphaned
        );
        // Another boot of this host: gone, even with a process of that pid
        // and start time (it can't be the same one).
        let rebooted = Here {
            boot: Some("boot-b".into()),
            ..here()
        };
        assert_eq!(
            classify(&live, true, &rebooted, Some(&table)),
            TurnState::Gone
        );
        // Neither this boot nor this host: uncertain, never gone.
        let foreign = Here {
            boot: Some("boot-b".into()),
            host: Some("other".into()),
        };
        assert_eq!(
            classify(&live, false, &foreign, Some(&table)),
            TurnState::Uncertain
        );
        // No boot id recorded: the host decides.
        let mut no_boot = record(Some((50, T0)));
        no_boot.boot_id = None;
        assert_eq!(
            classify(&no_boot, false, &here(), Some(&table)),
            TurnState::Orphaned
        );
        assert_eq!(
            classify(&no_boot, false, &renamed, Some(&table)),
            TurnState::Uncertain
        );
        // This build can't read this boot: only the host can say.
        let unknown_boot = Here {
            boot: None,
            ..here()
        };
        assert_eq!(
            classify(&live, false, &unknown_boot, Some(&table)),
            TurnState::Orphaned
        );
    }

    #[test]
    fn the_lock_is_live_whatever_the_process() {
        let empty = Table::default();
        assert_eq!(
            classify(&record(None), true, &here(), Some(&empty)),
            TurnState::Live
        );
        assert_eq!(
            classify(&record(Some((50, T0))), true, &here(), None),
            TurnState::Live
        );
    }

    #[test]
    fn the_process_rows() {
        let r = record(Some((50, T0)));
        let state = |rows: Vec<(u32, Proc)>| classify(&r, false, &here(), Some(&Table::of(rows)));
        // Alive with its start time: live, its launcher gone.
        assert_eq!(
            state(vec![(50, proc(1, 50, T0, false))]),
            TurnState::Orphaned
        );
        // A zombie leader alone in its group: gone.
        assert_eq!(state(vec![(50, proc(1, 50, T0, true))]), TurnState::Gone);
        // A zombie leader with a running member: uncertain.
        assert_eq!(
            state(vec![
                (50, proc(1, 50, T0, true)),
                (51, proc(50, 50, T0, false))
            ]),
            TurnState::Uncertain
        );
        // Exited and reaped, nothing left of its group: gone.
        assert_eq!(state(vec![(7, proc(1, 7, T0, false))]), TurnState::Gone);
        // Exited, a member of its group still runs: uncertain.
        assert_eq!(
            state(vec![(51, proc(1, 50, T0, false))]),
            TurnState::Uncertain
        );
        // A reused pid leading the same group number: uncertain.
        assert_eq!(
            state(vec![(50, proc(1, 50, T5, false))]),
            TurnState::Uncertain
        );
        // A reused pid in another group, nothing left of the harness's: gone.
        assert_eq!(state(vec![(50, proc(1, 9, T5, false))]), TurnState::Gone);
        // `ps` can't be run: uncertain.
        assert_eq!(classify(&r, false, &here(), None), TurnState::Uncertain);
    }

    #[test]
    fn a_single_digit_start_day_matches_its_collapsed_form() {
        let padded = super::super::procs::lstart(1_796_083_200);
        assert_eq!(padded, "Tue Dec  1 00:00:00 2026");
        assert_eq!(
            compare_starts(&padded, "Tue Dec 1 00:00:00 2026"),
            Starts::Same
        );
    }

    /// A start time a second off is the same start only on the record's
    /// word: on Linux it's near, which neither verifies the harness nor
    /// proves it gone; elsewhere it's another process.
    #[test]
    fn a_start_a_second_off_neither_verifies_nor_proves_gone() {
        let near = if cfg!(target_os = "linux") {
            Starts::Near
        } else {
            Starts::Other
        };
        assert_eq!(compare_starts(T0, T1), near);
        assert_eq!(compare_starts(T1, T0), near);
        assert_eq!(
            compare_starts(T0, "Wed Nov  11 04:00:00 2026"),
            Starts::Same
        );
        assert_eq!(
            compare_starts(T0, "Wed Nov 11 04:00:02 2026"),
            Starts::Other
        );
        // The harness's pid now leads another group, a second later.
        let r = record(Some((50, T0)));
        let table = Table::of([(50, proc(1, 9, T1, false))]);
        assert!(!table.verified(&LiveProcess {
            pid: 50,
            started: T0.into(),
            group: 50
        }));
        assert_eq!(
            classify(&r, false, &here(), Some(&table)),
            if near == Starts::Near {
                TurnState::Uncertain
            } else {
                TurnState::Gone
            }
        );
    }

    #[test]
    fn a_record_without_a_process_or_a_start_time() {
        let table = Table::of([(50, proc(1, 50, T0, false))]);
        // No process yet and no launcher: uncertain.
        assert_eq!(
            classify(&record(None), false, &here(), Some(&table)),
            TurnState::Uncertain
        );
        // A pid with no start time: uncertain while it or its group runs.
        let no_start = record(Some((50, "")));
        assert_eq!(
            classify(&no_start, false, &here(), Some(&table)),
            TurnState::Uncertain
        );
        assert_eq!(
            classify(&no_start, false, &here(), Some(&Table::default())),
            TurnState::Gone
        );
    }

    #[test]
    fn the_table_parses_ps_and_follows_ancestry() {
        let text = format!(
            "    1     0     1 Ss   {T0}\n   40     1    40 S    {T0}\n   50    40    50 S+   Wed Nov  11 04:00:00 2026\n   60    50    60 Z    {T1}\n"
        );
        let table = Table::parse(&text).expect("parsed");
        assert_eq!(table.get(50).map(|p| p.parent), Some(40));
        assert!(table.get(60).is_some_and(|p| p.zombie));
        assert!(table.verified(&LiveProcess {
            pid: 50,
            started: T0.into(),
            group: 50
        }));
        assert!(!table.verified(&LiveProcess {
            pid: 60,
            started: T1.into(),
            group: 60
        }));
        assert_eq!(table.descends(60, 40), Ok(true));
        assert_eq!(table.descends(40, 50), Ok(false));
        assert!(table.descends(99, 40).is_err());
        assert!(Table::parse("1 0 1 S").is_err());
        assert!(Table::parse(&format!("1 0 1 S {T0}\n1 0 1 S {T0}")).is_err());
    }

    /// The table and a start time are read in place: no process starts.
    #[test]
    fn the_table_and_a_start_time_are_read_without_starting_a_process() {
        let before = mdkg_git::children::spawned_here();
        let table = Table::read().expect("readable");
        assert!(table.get(std::process::id()).is_some());
        assert!(
            crate::host::started(std::process::id())
                .expect("readable")
                .is_some()
        );
        assert_eq!(mdkg_git::children::spawned_here(), before);
    }

    /// Another user's process (macOS shows only its pid and parent) keeps
    /// a group running, unread state and all, unless it's the one
    /// excepted; a group none of them is in doesn't run.
    #[test]
    fn another_users_process_keeps_its_group_running() {
        let mut table = Table::of([(50, proc(1, 50, T0, true))]);
        table.foreign.insert(70);
        let members = |group: u32| Some(if group == 50 { vec![50, 70] } else { vec![] });
        assert!(table.group_runs_by(50, None, members));
        assert!(table.group_runs_by(50, Some(50), members));
        assert!(!table.group_runs_by(50, Some(70), members));
        assert!(!table.group_runs_by(60, None, members));
        // Members that can't be listed: the group may run.
        assert!(table.group_runs_by(60, None, |_| None));
        // With no other user's process in the table, the kernel isn't asked.
        table.foreign.clear();
        assert!(!table.group_runs_by(50, None, |_| unreachable!()));
    }

    #[test]
    fn the_real_table_names_this_process() {
        let table = Table::read().expect("readable process table");
        let me = std::process::id();
        let row = table.get(me).expect("this process");
        assert!(!row.zombie);
        let host_started = crate::host::started(me)
            .expect("readable start time")
            .expect("this process");
        assert!(
            compare_starts(&row.started, &host_started) != Starts::Other,
            "table start {:?}, identity start {host_started:?}",
            row.started
        );
        assert_eq!(table.descends(me, row.parent), Ok(true));
    }

    #[test]
    fn a_fifo_link_or_oversized_file_in_the_turns_folder_is_skipped_unread() {
        let common = std::env::temp_dir().join(format!("mdkg-seam-odd-{}", uuid::Uuid::now_v7()));
        let turns = crate::hooks::dir(&common).join("turns");
        std::fs::create_dir_all(&turns).unwrap();
        let mut good = record(Some((1, "Wed Nov 11 04:00:00 2026")));
        good.turn_id = "good".into();
        let good_path = super::super::live::path(&common, "good");
        std::fs::write(&good_path, serde_json::to_vec(&good).unwrap()).unwrap();
        // A FIFO nobody writes: a blocking read would never return.
        let status = std::process::Command::new("mkfifo")
            .arg(turns.join("fifo.seam"))
            .status()
            .unwrap();
        assert!(status.success());
        // A link to a valid record is still not followed.
        std::os::unix::fs::symlink(&good_path, turns.join("link.seam")).unwrap();
        // One byte over the limit.
        let mut big = serde_json::to_vec(&good).unwrap();
        big.resize(super::super::live::RECORD_MAX as usize + 1, b' ');
        std::fs::write(turns.join("big.seam"), &big).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let dir = common.clone();
        std::thread::spawn(move || tx.send(records(&dir).unwrap()).unwrap());
        let found = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("records() returned instead of blocking on the FIFO");
        let names: Vec<_> = found.iter().map(|(_, r)| r.turn_id.as_str()).collect();
        assert_eq!(names, ["good"]);
        assert!(super::super::live::read(&common, "good").is_some());
        assert!(super::super::live::read_bytes(&turns.join("fifo.seam")).is_err());
        let _ = std::fs::remove_dir_all(&common);
    }

    #[test]
    fn the_next_supervisor_removes_only_its_actors_gone_records() {
        let common = std::env::temp_dir().join(format!("mdkg-seam-sweep-{}", uuid::Uuid::now_v7()));
        let turns = crate::hooks::dir(&common).join("turns");
        std::fs::create_dir_all(&turns).unwrap();
        let now = Here::now();
        // A harness that ran and ended: its pid, reaped, leads no group.
        let mut ended = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = ended.id();
        ended.wait().unwrap();
        let write = |id: &str, actor: &str, mark: &str, elsewhere: bool| {
            let mut r = record(Some((pid, "Wed Nov 11 04:00:00 2026")));
            r.turn_id = id.into();
            r.actor = actor.into();
            r.mark = Some(mark.into());
            (r.host, r.boot_id) = if elsewhere {
                (Some("elsewhere".into()), Some("boot-elsewhere".into()))
            } else {
                (now.host.clone(), now.boot.clone())
            };
            std::fs::write(
                super::super::live::path(&common, id),
                serde_json::to_vec(&r).unwrap(),
            )
            .unwrap();
            std::fs::write(crate::hooks::turn_file(&common, mark), b"{}").unwrap();
        };
        write("gone", "coder", "m-gone", false);
        write("theirs", "reviewer", "m-theirs", false);
        write("far", "coder", "m-far", true);
        write("held", "coder", "m-held", false);
        let lock = std::fs::File::open(crate::hooks::turn_file(&common, "m-held")).unwrap();
        #[expect(clippy::disallowed_methods, reason = "simulates a live turn")]
        lock.lock().unwrap();
        // Readers that only check delete nothing.
        for (_, r) in records(&common).unwrap() {
            let _ = state_of(&common, &r, &now, Table::read().ok().as_ref());
        }
        assert_eq!(records(&common).unwrap().len(), 4);
        // What status shows: each actor's turns that may still run, with
        // the code for the one no launcher runs; it removes nothing.
        let shown = running(&common);
        let coder: Vec<_> = shown["coder"]
            .iter()
            .map(|t| {
                (
                    t.turn_id.as_str(),
                    t.state.as_str(),
                    t.pid,
                    t.code.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            coder,
            [
                ("far", "uncertain", Some(pid), Some("run.harness_orphaned")),
                ("held", "live", Some(pid), None),
            ]
        );
        assert!(!shown.contains_key("reviewer"), "{shown:?}");
        assert_eq!(records(&common).unwrap().len(), 4);
        let left = sweep(&common, "coder").expect("readable");
        let states: Vec<_> = left
            .iter()
            .map(|(_, r, s)| (r.turn_id.as_str(), *s))
            .collect();
        assert_eq!(
            states,
            [("far", TurnState::Uncertain), ("held", TurnState::Live)]
        );
        assert!(!super::super::live::path(&common, "gone").exists());
        assert!(!crate::hooks::turn_file(&common, "m-gone").exists());
        for (id, mark) in [("theirs", "m-theirs"), ("far", "m-far"), ("held", "m-held")] {
            assert!(super::super::live::path(&common, id).exists(), "{id}");
            assert!(crate::hooks::turn_file(&common, mark).exists(), "{mark}");
        }
        drop(lock);
        let _ = std::fs::remove_dir_all(&common);
    }

    /// A turns folder or a record that can't be read admits nothing: the
    /// sweep is an error (review of 2935243d), while a reader that only
    /// lists skips the record. A file that is no record is still skipped.
    #[test]
    fn an_unreadable_folder_or_record_fails_the_sweep() {
        use std::os::unix::fs::PermissionsExt as _;
        let common = std::env::temp_dir().join(format!("mdkg-sweep-{}", uuid::Uuid::now_v7()));
        let hooks = crate::hooks::dir(&common);
        std::fs::create_dir_all(&hooks).expect("hooks");
        // Not a folder: the listing fails.
        std::fs::write(hooks.join("turns"), "").expect("blocker");
        assert!(sweep(&common, "coder").is_err());
        assert!(records(&common).is_err());
        std::fs::remove_file(hooks.join("turns")).expect("unblock");
        let turns = hooks.join("turns");
        std::fs::create_dir_all(&turns).expect("turns");
        // No record's JSON, and a link: not records, skipped.
        std::fs::write(turns.join("junk.seam"), "not json").expect("junk");
        std::os::unix::fs::symlink(turns.join("junk.seam"), turns.join("link.seam")).expect("link");
        assert!(sweep(&common, "coder").expect("skipped").is_empty());
        // A record that can't be opened may name a running harness.
        let shut = turns.join("shut.seam");
        std::fs::write(&shut, "{}").expect("shut");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::File::open(&shut).is_err() {
            let e = sweep(&common, "coder").expect_err("unreadable");
            assert!(e.to_string().contains("shut.seam"), "{e}");
            assert!(records(&common).expect("lenient").is_empty());
        }
        let _ = std::fs::remove_dir_all(&common);
    }
}
