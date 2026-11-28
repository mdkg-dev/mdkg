//! The kernel's half of delegated approval: a decision's send-time
//! provenance, the operator's delegations, the committed node a decision
//! names, and the outside-turn checks (is a caller inside an agent's turn,
//! and which live turn a pid runs in), all of which the kernel reads. The
//! launcher's promotion of approvals into a turn's prompt reads these and
//! stays in `mdkg-run`.
//!
//! Delegation is local operator configuration, never project or message data.
//! These checks are advisory against same-user processes, as are turn markers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mdkg_format::settings::{Environment, Input, Layer, Paths};
use serde::{Deserialize, Serialize};

/// Send-time metadata, not independent proof of human approval or a record of
/// launcher promotion. The launcher revalidates it against its own configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Provenance {
    pub sender: String,
    pub human: String,
    pub source_file: PathBuf,
    pub action: String,
    pub node_ref: String,
    pub node_commit: String,
    pub node_path: String,
    pub node_digest: String,
    pub graph_config_path: String,
    pub message_id: String,
    /// The decision send path passed the CLI's advisory outside-turn gate.
    /// This is not OS-authenticated evidence about the calling process.
    pub outside_agent_turn: bool,
    pub sent_at_ms: u64,
    pub body_digest: String,
}

/// Marker presence is sufficient to refuse, even an empty inherited value.
/// Check both target and sender repository records, then launcher ancestry.
/// A target-root override cannot hide a turn in the sender's current repository.
/// This remains advisory: when the target is another repository and cwd is
/// outside the source repository (or inside a nested repository/submodule),
/// discovery cannot see the source's turn records. Same-user record/config
/// tampering, detached sends after turn end, forged ancestry and external tool
/// services are also outside this boundary. See docs/delegated-decisions.md.
/// `marked` says whether the caller carries a turn mark, and `start_pid`
/// is the process the ancestry is walked from: this one, the one a
/// trusted service runs it for, or the HTTP caller `mdkg serve` reads from
/// the socket's peer credentials, so a request from inside an agent turn
/// is refused as a decision from one is. A `start_pid` of 0 walks nothing:
/// only the actor and each live launcher's identity are checked (serve's
/// loopback listener, which has no peer pid).
pub fn outside_turn(
    common: &Path,
    actor: &str,
    roots: &[&Path],
    marked: bool,
    start_pid: u32,
) -> Result<(), String> {
    outside_turns(common, actor, roots, marked, start_pid, true)
}

/// [`outside_turn`] without its checkout rule: `roots` only name the
/// repositories whose live turns are read, and a turn merely live in one
/// of their checkouts refuses nobody, as serve's socket check doesn't.
/// The turn mark, each live turn's actor and the launcher ancestry still
/// refuse. A person's unsigned mail uses it, so an agent working in the
/// same checkout (or in the one `mdkg serve` runs its calls from) doesn't
/// block the person's own mail (DECISION 39, 2026-11-04).
pub fn outside_turn_by_ancestry(
    common: &Path,
    actor: &str,
    roots: &[&Path],
    marked: bool,
    start_pid: u32,
) -> Result<(), String> {
    outside_turns(common, actor, roots, marked, start_pid, false)
}

/// The turn check; `same_checkout`: a live turn working in one of
/// `roots`' checkouts refuses too.
fn outside_turns(
    common: &Path,
    actor: &str,
    roots: &[&Path],
    marked: bool,
    start_pid: u32,
    same_checkout: bool,
) -> Result<(), String> {
    if marked {
        return Err("decisions are refused inside an agent turn".into());
    }
    let mut common_dirs = std::collections::BTreeSet::from([common.to_path_buf()]);
    for root in roots {
        if let Some(repo) = mdkg_format::settings::git::discover(root)
            .map_err(|_| "cannot identify sender repository")?
        {
            common_dirs.insert(repo.common);
        }
    }
    let mut processes = None;
    for common in common_dirs {
        let checkouts: &[&Path] = if same_checkout { roots } else { &[] };
        outside_repository_turn(&common, actor, checkouts, start_pid, &mut processes)?;
    }
    Ok(())
}

/// A live launcher turn's record: its start facts and, from builds that
/// record it, the launcher's process identity.
#[derive(Deserialize)]
struct RecordedTurn {
    #[serde(flatten)]
    context: crate::hooks::TurnContext,
    #[serde(default)]
    launcher_process: Option<crate::hooks::TurnProcess>,
}

fn read_turn(file: std::fs::File) -> Result<RecordedTurn, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(16 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read launcher turn")?;
    if bytes.len() > 16 * 1024 {
        return Err("launcher turn exceeds limit".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "invalid live launcher turn".into())
}

/// The live turn `mark` names, only when `start_pid` descends from that
/// turn's launcher process, verified by its start time as [`outside_turn`]
/// verifies it. An inherited or copied turn mark alone proves nothing: the
/// caller must run under the launcher that holds the mark's lock. A
/// launcher that runs another live turn too can't say which of them the
/// caller serves, so that refuses as well. Like the rest of this module,
/// it is an advisory same-user observation, not authentication.
///
/// Before that (option C, PREPINTURN): the caller's nearest ancestor that
/// is a live turn's harness, by its live-turn record's verified pid and
/// start time, binds it to that turn and no other. The record's actor and
/// marker must match the caller's turn mark, which only confirms the
/// nearest harness and never selects one; a mismatch refuses, with no
/// fallback. Only when no verified harness is on the path at all does the
/// launcher rule above apply.
pub fn within_turn(
    common: &Path,
    mark: &str,
    start_pid: u32,
) -> Result<crate::hooks::TurnContext, String> {
    within_turn_in(common, mark, start_pid, &process_table()?)
}

/// [`within_turn`] against a process table already read.
fn within_turn_in(
    common: &Path,
    mark: &str,
    start_pid: u32,
    table: &Table,
) -> Result<crate::hooks::TurnContext, String> {
    if let Some(context) = bound_by_harness(common, mark, start_pid, table)? {
        return Ok(context);
    }
    let path = crate::hooks::turn_file(common, mark);
    let recorded = live_record(&path)?.ok_or("its turn mark names no live launcher turn")?;
    let record = recorded
        .launcher_process
        .ok_or("its live turn records no launcher process identity")?;
    if !launcher_ancestor(&record, &ancestry(table), start_pid)? {
        return Err(
            "this process doesn't run under the launcher of the turn its turn mark names".into(),
        );
    }
    let same = |other: &crate::hooks::TurnProcess| {
        other.pid == record.pid
            && other
                .started
                .split_whitespace()
                .eq(record.started.split_whitespace())
    };
    let mut others = std::fs::read_dir(crate::hooks::dir(common).join("turns"))
        .map_err(|e| format!("cannot list live launcher turns: {e}"))?
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot list live launcher turns: {e}"))?;
    others.sort();
    for other in others {
        if other == path || other.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if live_record(&other)?
            .and_then(|turn| turn.launcher_process)
            .is_some_and(|other| same(&other))
        {
            return Err(
                "the launcher of the turn its turn mark names runs another live turn \
                        too, so this process can't be bound to one of them"
                    .into(),
            );
        }
    }
    Ok(recorded.context)
}

/// The live turn `start_pid` runs in, found from the live-turn records of
/// the repository whose git common directory is `common` alone: its turn
/// mark (the record's name) and its start facts, or `None` when it runs in
/// no turn of that repository. Nothing is read from the process but its
/// place in the process table: no environment, no folder.
///
/// The turn is the one whose harness is `start_pid`'s nearest verified
/// harness ancestor (option C, PREPINTURN); with none on its path, the one
/// whose live launcher is its ancestor. Either is then proved as
/// [`within_turn`] proves a turn mark, so the answer is the turn that
/// check would accept and no other. Ancestors of two turns, a launcher
/// running two, or a table that can't be read are errors, never `None`.
/// Like [`within_turn`], an advisory same-user observation.
pub fn turn_of(
    common: &Path,
    start_pid: u32,
) -> Result<Option<(String, crate::hooks::TurnContext)>, String> {
    use crate::seam::classify::{self, TurnState};
    let table = process_table()?;
    if table.get(start_pid).is_none() {
        return Err("the caller isn't in the process table".into());
    }
    let here = classify::Here::now();
    let records = classify::records(common).map_err(|e| format!("cannot list live turns: {e}"))?;
    let harnesses: Vec<_> = records
        .into_iter()
        .map(|(_, r)| r)
        .filter(|r| r.process.as_ref().is_some_and(|p| table.verified(p)))
        .filter(|r| {
            matches!(
                classify::state_of(common, r, &here, Some(&table)),
                TurnState::Live | TurnState::Orphaned
            )
        })
        .collect();
    let pid_of = |r: &crate::seam::live::LiveRecord| r.process.as_ref().map_or(0, |p| p.pid);
    let nearest = if harnesses.is_empty() {
        None
    } else {
        table.nearest(start_pid, |pid| harnesses.iter().any(|r| pid_of(r) == pid))?
    };
    let mark = match nearest {
        Some(harness) => {
            let mut named = harnesses.iter().filter(|r| pid_of(r) == harness);
            let record = named.next().expect("the nearest harness");
            if named.next().is_some() {
                return Err("two live turns name the harness the caller runs under".into());
            }
            Some(
                record
                    .mark
                    .clone()
                    .ok_or("the harness the caller runs under has no turn mark on record")?,
            )
        }
        None => launcher_turn(common, start_pid, &table)?,
    };
    let Some(mark) = mark else {
        return Ok(None);
    };
    within_turn_in(common, &mark, start_pid, &table).map(|context| Some((mark, context)))
}

/// The one live launcher turn whose launcher is `start_pid` or its
/// ancestor, by name; `None` for none, an error for more than one.
fn launcher_turn(common: &Path, start_pid: u32, table: &Table) -> Result<Option<String>, String> {
    let entries = match std::fs::read_dir(crate::hooks::dir(common).join("turns")) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot check live launcher turns".into()),
    };
    let mut paths = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot list live launcher turns: {e}"))?;
    paths.sort();
    let rows = ancestry(table);
    let mut found = None;
    for path in paths {
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(recorded) = live_record(&path)? else {
            continue;
        };
        let Some(launcher) = recorded.launcher_process else {
            return Err("a live turn records no launcher process identity".into());
        };
        if !launcher_ancestor(&launcher, &rows, start_pid)? {
            continue;
        }
        let mark = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("a live turn's record has no name")?
            .to_string();
        if found.replace(mark).is_some() {
            return Err("the caller runs under the launchers of two live turns".into());
        }
    }
    Ok(found)
}

/// The turn `start_pid` is bound to by its nearest harness ancestor, or
/// `None` when no verified harness of a live turn is on its path.
fn bound_by_harness(
    common: &Path,
    mark: &str,
    start_pid: u32,
    table: &Table,
) -> Result<Option<crate::hooks::TurnContext>, String> {
    use crate::seam::classify::{self, TurnState};
    let here = classify::Here::now();
    let records = classify::records(common).map_err(|e| format!("cannot list live turns: {e}"))?;
    let harnesses: Vec<_> = records
        .into_iter()
        .map(|(_, r)| r)
        .filter(|r| r.process.as_ref().is_some_and(|p| table.verified(p)))
        .filter(|r| {
            matches!(
                classify::state_of(common, r, &here, Some(table)),
                TurnState::Live | TurnState::Orphaned
            )
        })
        .collect();
    if harnesses.is_empty() {
        return Ok(None);
    }
    let pid_of = |r: &crate::seam::live::LiveRecord| r.process.as_ref().map_or(0, |p| p.pid);
    let Some(nearest) =
        table.nearest(start_pid, |pid| harnesses.iter().any(|r| pid_of(r) == pid))?
    else {
        return Ok(None);
    };
    let mut named = harnesses.iter().filter(|r| pid_of(r) == nearest);
    let record = named.next().expect("the nearest harness");
    if named.next().is_some() {
        return Err("two live turns name the harness this process runs under".into());
    }
    if record.mark.as_deref().is_some_and(|m| m != mark) {
        return Err(
            "this process runs under the harness of another turn than its turn mark names".into(),
        );
    }
    let recorded = live_record(&crate::hooks::turn_file(common, mark))?
        .ok_or("its turn mark names no live launcher turn")?;
    if recorded.context.actor != record.actor {
        return Err(
            "this process runs under the harness of another agent's turn than its turn mark \
             names"
                .into(),
        );
    }
    // The record alone proves nothing: any process can be named in one.
    // The harness must be a child of the launcher its turn mark's marker
    // names, verified by pid and start time; the runner starts the gate,
    // which becomes the harness (or its launch wrapper), so that's its
    // parent. A process the harness started never is.
    let launcher = recorded
        .launcher_process
        .ok_or("its live turn records no launcher process identity")?;
    let rows = ancestry(table);
    let parent = rows.get(&nearest).map(|(parent, _)| *parent);
    if parent != Some(launcher.pid) || !launcher_ancestor(&launcher, &rows, nearest)? {
        return Err(
            "this process runs under a harness its turn mark's launcher didn't start".into(),
        );
    }
    Ok(Some(recorded.context))
}

/// The record at `path` while its launcher still holds its lock; `None`
/// when it's gone or no longer held.
fn live_record(path: &Path) -> Result<Option<RecordedTurn>, String> {
    let Some(file) = open_turn(path)? else {
        return Ok(None);
    };
    let acquired = file.try_lock_shared();
    match acquired {
        Ok(()) => Ok(None),
        Err(std::fs::TryLockError::WouldBlock) => read_turn(file).map(Some),
        Err(_) => Err("cannot check launcher turn lock".into()),
    }
}

fn outside_repository_turn(
    common: &Path,
    actor: &str,
    roots: &[&Path],
    start_pid: u32,
    processes: &mut Option<Table>,
) -> Result<(), String> {
    outside_harness_turns(common, start_pid, processes)?;
    let entries = match std::fs::read_dir(crate::hooks::dir(common).join("turns")) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err("cannot check live launcher turns".into()),
    };
    // Listed first and taken in name order, so a scan is the same every
    // time (a record that vanishes meanwhile is skipped, not the rest).
    let mut paths = entries
        .map(|e| e.map(|e| e.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("cannot list live launcher turns: {e}"))?;
    paths.sort();
    for path in paths {
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        #[cfg(test)]
        tests::before_open(&path);
        let Some(file) = open_turn(&path)? else {
            continue;
        };
        let acquired = file.try_lock_shared();
        match acquired {
            Ok(()) => continue,
            Err(std::fs::TryLockError::WouldBlock) => (),
            Err(_) => return Err("cannot check launcher turn lock".into()),
        }
        let recorded = read_turn(file)?;
        let turn = recorded.context;
        let bound =
            mdkg_git::toplevel(&turn.cwd).map_err(|_| "cannot resolve live turn worktree")?;
        let same = roots
            .iter()
            .any(|r| mdkg_git::toplevel(r).is_ok_and(|top| top == bound));
        if turn.actor == actor || same {
            return Err("decisions are refused inside a live launcher turn".into());
        }
        let record = recorded
            .launcher_process
            .ok_or("missing live launcher process identity")?;
        if processes.is_none() {
            *processes = Some(process_table()?);
        }
        outside_launcher(
            &record,
            &ancestry(processes.as_ref().expect("observed processes")),
            start_pid,
        )?;
    }
    Ok(())
}

/// Refuses a caller inside a turn's harness, by the live-turn records: one
/// whose ancestry reaches the harness of a turn that is live, orphaned
/// (its launcher gone) or uncertain, or whose process group is that
/// harness's group, even when that turn's launcher and its lock are gone.
/// A `start_pid` of 0 has neither.
fn outside_harness_turns(
    common: &Path,
    start_pid: u32,
    processes: &mut Option<Table>,
) -> Result<(), String> {
    use crate::seam::classify;
    if start_pid == 0 {
        return Ok(());
    }
    let records = classify::records(common).map_err(|_| "cannot check live harness turns")?;
    if records.iter().all(|(_, r)| r.process.is_none()) {
        return Ok(());
    }
    if processes.is_none() {
        *processes = Some(process_table()?);
    }
    let table = processes.as_ref().expect("observed processes");
    let here = classify::Here::now();
    let group = table
        .get(start_pid)
        .ok_or("incomplete sender ancestry")?
        .group;
    for (_, record) in &records {
        let Some(harness) = &record.process else {
            continue;
        };
        if harness.pid == 0 || !classify::state_of(common, record, &here, Some(table)).running() {
            continue;
        }
        if group == harness.group || table.descends(start_pid, harness.pid)? {
            return Err("decisions are refused inside a live agent turn's harness".into());
        }
    }
    Ok(())
}

/// A launcher turn record, opened without following a link; `None` when
/// it's gone since the folder was listed: that turn ended, so it isn't
/// live (a turn's end removes its record, which made a send from a plain
/// shell fail now and then). Any other failure names the record.
fn open_turn(path: &Path) -> Result<Option<std::fs::File>, String> {
    match rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK,
        rustix::fs::Mode::empty(),
    ) {
        Ok(fd) => Ok(Some(std::fs::File::from(fd))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(e) => Err(format!(
            "cannot inspect launcher turn {}: {e}",
            path.file_name().unwrap_or_default().to_string_lossy()
        )),
    }
}

type ProcessTable = BTreeMap<u32, (u32, String)>;
use crate::seam::classify::Table;

/// The process table: pid, parent, group, state and start time; never
/// command arguments. Failure is uncertainty, not evidence that a sender
/// is outside a turn.
fn process_table() -> Result<Table, String> {
    Table::read().map_err(|_| "cannot inspect sender ancestry".into())
}

/// Each process's parent and start time.
fn ancestry(table: &Table) -> ProcessTable {
    table
        .rows()
        .map(|(pid, p)| (pid, (p.parent, p.started.clone())))
        .collect()
}

fn outside_launcher(
    record: &crate::hooks::TurnProcess,
    table: &ProcessTable,
    start_pid: u32,
) -> Result<(), String> {
    if launcher_ancestor(record, table, start_pid)? {
        return Err("decisions are refused in a descendant of a live launcher turn".into());
    }
    Ok(())
}

/// Whether the verified launcher `record` is `start_pid` or one of its
/// ancestors. An unverifiable launcher or ancestry is an error, never false.
fn launcher_ancestor(
    record: &crate::hooks::TurnProcess,
    table: &ProcessTable,
    start_pid: u32,
) -> Result<bool, String> {
    let started = record
        .started
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if started.is_empty() {
        return Err("the live launcher did not capture its process start time; delegated decisions remain refused until that turn ends or is relaunched with process visibility".into());
    }
    if record.pid == 0
        || table
            .get(&record.pid)
            .is_none_or(|(_, current)| !crate::seam::classify::same_start(current, &started))
    {
        return Err("cannot verify live launcher process identity".into());
    }
    let mut pid = start_pid;
    let mut seen = std::collections::BTreeSet::new();
    for _ in 0..128 {
        if pid == record.pid {
            return Ok(true);
        }
        if pid == 0 {
            return Ok(false);
        }
        if !seen.insert(pid) {
            return Err("cyclic sender ancestry".into());
        }
        pid = table.get(&pid).ok_or("incomplete sender ancestry")?.0;
    }
    Err("sender ancestry exceeds limit".into())
}

/// The only grant supported in 0.7. Each actor's entry must be complete in
/// the user settings file, the only source of grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Delegate {
    pub actor: String,
    pub human: String,
    pub source_file: PathBuf,
}

#[derive(Debug, Default)]
pub struct Delegations {
    pub delegates: BTreeMap<String, Delegate>,
    pub warnings: Vec<String>,
    /// Actors the user settings file grants but the machine-local file
    /// withholds, with why (a revocation there, or that file unreadable),
    /// so a refusal can say so rather than "no delegation" (e2e).
    pub withheld: BTreeMap<String, String>,
    /// The graph whose launcher loaded these grants. Never inferred from mail.
    graph: Option<mdkg_format::Uuid7>,
}

impl Delegations {
    /// The graph whose launcher loaded these grants, from the project
    /// config's `graph_id`; never inferred from mail.
    pub fn graph(&self) -> Option<mdkg_format::Uuid7> {
        self.graph
    }

    /// Read the grants from the user settings file alone. Merging project
    /// leaves with trusted leaves would manufacture a grant no operator
    /// actually wrote. `<common>/mdkg/config.local.json` is writable by the
    /// workers the grants constrain, so it may only tighten (dec-01a18ee0
    /// items 1 and 7): a revocation there applies, a grant is ignored with
    /// a warning.
    pub fn load(root: &Path, environment: Environment<'_>) -> Result<Self, String> {
        let paths = Paths::discover(root, environment).map_err(|e| e.to_string())?;
        let project = Input::read(Layer::Project, &paths.project).map_err(|e| e.to_string())?;
        let mut out = Self {
            graph: project
                .as_ref()
                .and_then(|p| p.value.get("graph_id"))
                .and_then(serde_json::Value::as_str)
                .and_then(|id| mdkg_format::Uuid7::parse(id).ok()),
            ..Self::default()
        };
        out.warnings
            .extend(paths.warnings.iter().map(ToString::to_string));
        if project
            .as_ref()
            .is_some_and(|p| p.value.pointer("/authority/delegates").is_some())
        {
            out.warnings.push(format!(
                "authority.delegates in {} is refused: delegation comes only from the user settings file",
                paths.project.display()
            ));
        }
        if let Some(source) = paths.user.as_deref() {
            let input = match trusted_input(&paths, Layer::User, source, || {})? {
                DelegationSource::Worktree => {
                    out.warnings.push(format!(
                        "delegation source {} is inside a Git worktree and is ignored",
                        source.display()
                    ));
                    None
                }
                DelegationSource::Absent => None,
                DelegationSource::Trusted(input) => Some(input),
            };
            if let Some(input) = input {
                let physical = input
                    .origin
                    .path
                    .clone()
                    .ok_or("delegation has no source file")?;
                out.apply(&input, physical)?;
            }
        }
        // After the user grants, so a local revocation can only remove one.
        // A local file that's there but can't be read or parsed may hold a
        // revocation, so it fails closed: no grant applies until it's fixed
        // (review of 55fd024a), never the user grants it might revoke.
        if let Some(local) = paths.local.as_deref() {
            match Input::read(Layer::Local, local) {
                Ok(Some(input)) => out.narrow(&input, local),
                Ok(None) => {}
                Err(e) => {
                    let why = format!(
                        "{} can't be read ({e}), so no delegation applies until it's fixed",
                        local.display()
                    );
                    for actor in std::mem::take(&mut out.delegates).into_keys() {
                        out.withheld.insert(actor, why.clone());
                    }
                    out.warnings.push(why);
                }
            }
        }
        Ok(out)
    }

    /// The machine-local file's `authority.delegates`, which may only
    /// tighten: a null actor entry, or one whose `may` is empty, revokes that
    /// actor's user grant; anything else in it is ignored with a warning.
    /// Never an error, since a worker that wrote it could otherwise make
    /// every delegated decision fail on purpose, which it can already do
    /// by revoking.
    fn narrow(&mut self, input: &Input, source: &Path) {
        let Some(raw) = input.value.pointer("/authority/delegates") else {
            return;
        };
        let mut ignored = !raw.is_object();
        for (actor, value) in raw.as_object().into_iter().flatten() {
            let revokes = value.is_null()
                || value
                    .get("may")
                    .and_then(serde_json::Value::as_array)
                    .is_some_and(Vec::is_empty);
            if !revokes {
                ignored = true;
            } else if self.delegates.remove(actor).is_some() {
                let why = format!("{actor}'s delegation is revoked in {}", source.display());
                self.withheld.insert(actor.clone(), why.clone());
                self.warnings.push(why);
            }
        }
        if ignored {
            self.warnings.push(format!(
                "authority.delegates in {} is ignored: grants come only from the user \
                 settings file, and only a revocation there applies",
                source.display()
            ));
        }
    }

    fn apply(&mut self, input: &Input, source_file: PathBuf) -> Result<(), String> {
        if input.origin.layer != Layer::User {
            return Err("delegation source is not the user settings file".into());
        }
        let Some(raw) = input.value.pointer("/authority/delegates") else {
            return Ok(());
        };
        let entries = raw
            .as_object()
            .ok_or("authority.delegates must be an object")?;
        for (actor, value) in entries {
            if mdkg_format::actor::check_mailbox(actor).is_err()
                || mdkg_format::actor::check_actor(actor).is_err()
            {
                return Err("delegation actor must name an agent mailbox".into());
            }
            // An explicit null revokes a lower-layer grant.
            if value.is_null() {
                self.delegates.remove(actor);
                continue;
            }
            let object = value
                .as_object()
                .ok_or("delegate must be an object or null")?;
            if object.len() != 2 || !object.contains_key("for") || !object.contains_key("may") {
                return Err("delegate must contain exactly for and may".into());
            }
            let human = object["for"]
                .as_str()
                .filter(|h| mdkg_format::actor::is_person(h))
                .ok_or("delegate for must name human:<name>")?;
            let may = object["may"]
                .as_array()
                .ok_or("delegate may must be an array")?;
            if may.is_empty() {
                self.delegates.remove(actor);
                continue;
            }
            if may.len() != 1 || may[0].as_str() != Some("decision") {
                return Err(
                    "delegation may grants only decision; fixed limits cannot be widened".into(),
                );
            }
            self.delegates.insert(
                actor.clone(),
                Delegate {
                    actor: actor.clone(),
                    human: human.into(),
                    source_file: source_file.clone(),
                },
            );
        }
        Ok(())
    }
}

/// Open and retain the complete physical route, classify those directory
/// handles, then read only the retained file. A pathname replacement cannot
/// supply different bytes after classification. The callback tests that race.
enum DelegationSource {
    Absent,
    Worktree,
    Trusted(Input),
}

fn trusted_input(
    paths: &Paths,
    layer: Layer,
    source: &Path,
    before_read: impl FnOnce(),
) -> Result<DelegationSource, String> {
    let common = paths.repository.as_ref().map(|r| r.common.as_path());
    checked_input(common, layer, source, before_read)
}

/// The user settings file at `source`, read as delegations read it: a
/// regular file, never a link, opened along the route it was checked by.
/// `Ok(None)` when it's absent; an error when it sits inside a Git
/// worktree, where an agent at work could have written it (pointing
/// `$XDG_CONFIG_HOME` or `$HOME` there).
pub(crate) fn user_settings(source: &Path) -> Result<Option<Input>, String> {
    match checked_input(None, Layer::User, source, || {})? {
        DelegationSource::Absent => Ok(None),
        DelegationSource::Worktree => Err(format!(
            "the user config {} is inside a Git worktree, so it's ignored",
            source.display()
        )),
        DelegationSource::Trusted(input) => Ok(Some(input)),
    }
}

fn checked_input(
    repository_common: Option<&Path>,
    layer: Layer,
    source: &Path,
    before_read: impl FnOnce(),
) -> Result<DelegationSource, String> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, open, openat, statat};
    use std::io::Read;
    let meta = match statat(rustix::fs::CWD, source, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(meta) => meta,
        Err(rustix::io::Errno::NOENT) => return Ok(DelegationSource::Absent),
        Err(_) => return Err("cannot inspect delegation source".into()),
    };
    if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile {
        return Err("delegation source must be a regular file, never a symlink".into());
    }
    let physical = std::fs::canonicalize(source).map_err(|_| "cannot resolve delegation source")?;
    let local_common = match layer {
        Layer::User => None,
        Layer::Local => {
            let common = repository_common.ok_or("local delegation needs a repository")?;
            if physical != common.join("mdkg/config.local.json") {
                return Err(
                    "local delegation source is redirected outside the common directory".into(),
                );
            }
            Some((
                common,
                statat(rustix::fs::CWD, common, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(|_| "cannot inspect delegation common directory")?,
            ))
        }
        _ => return Err("delegation source is not user or machine-local".into()),
    };
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dirs = vec![
        open("/", flags | OFlags::DIRECTORY, Mode::empty())
            .map_err(|_| "cannot open delegation root")?,
    ];
    let parts: Vec<_> = physical
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    let (filename, parents) = parts.split_last().ok_or("delegation has no filename")?;
    for parent in parents {
        let dir = openat(
            dirs.last().expect("root handle"),
            *parent,
            flags | OFlags::DIRECTORY,
            Mode::empty(),
        )
        .map_err(|_| "delegation parent route changed")?;
        dirs.push(dir);
    }
    let fd = openat(
        dirs.last().expect("parent handle"),
        *filename,
        flags | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(|_| "cannot open checked delegation source")?;
    let file = std::fs::File::from(fd);
    let opened = fstat(&file).map_err(|_| "cannot inspect checked delegation source")?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile
        || (meta.st_dev, meta.st_ino) != (opened.st_dev, opened.st_ino)
    {
        return Err("delegation source identity changed".into());
    }
    if let Some((common, meta)) = local_common {
        let depth = common
            .components()
            .filter(|c| matches!(c, std::path::Component::Normal(_)))
            .count();
        let bound = dirs
            .get(depth)
            .ok_or("delegation common directory is absent")?;
        let bound = fstat(bound).map_err(|_| "cannot inspect opened common directory")?;
        if (bound.st_dev, bound.st_ino) != (meta.st_dev, meta.st_ino) {
            return Err("delegation common directory identity changed".into());
        }
    } else {
        // Inspect exactly the ancestors used for the open, never rediscover
        // through a pathname that can be replaced around classification.
        for dir in &dirs {
            let kind = |name| match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => Ok(Some(FileType::from_raw_mode(stat.st_mode))),
                Err(rustix::io::Errno::NOENT) => Ok(None),
                Err(_) => Err("cannot classify opened delegation directory"),
            };
            if kind(".git")?.is_some()
                || (matches!(
                    kind("objects")?,
                    Some(FileType::Directory | FileType::Symlink)
                ) && matches!(kind("refs")?, Some(FileType::Directory | FileType::Symlink))
                    && kind("HEAD")?.is_some())
            {
                return Ok(DelegationSource::Worktree);
            }
        }
    }
    before_read();
    let unchanged = || -> Result<(), String> {
        for (index, parent) in parents.iter().enumerate() {
            let at = statat(&dirs[index], *parent, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| "delegation parent route changed")?;
            let held = fstat(&dirs[index + 1]).map_err(|_| "cannot inspect held directory")?;
            if (at.st_dev, at.st_ino) != (held.st_dev, held.st_ino) {
                return Err("delegation parent identity changed".into());
            }
        }
        let at = statat(
            dirs.last().expect("parent handle"),
            *filename,
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|_| "delegation source route changed")?;
        if (at.st_dev, at.st_ino) != (opened.st_dev, opened.st_ino) {
            return Err("delegation source identity changed".into());
        }
        Ok(())
    };
    unchanged()?;
    let mut bytes = Vec::new();
    file.take(mdkg_format::settings::MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "cannot read checked delegation source")?;
    unchanged()?;
    Input::parse(mdkg_format::settings::Origin::file(layer, physical), &bytes)
        .map(DelegationSource::Trusted)
        .map_err(|e| e.to_string())
}

/// The bytes of the regular file `path` (repository-relative, plain
/// parts) holds in `commit` (a full commit id), read in-process through
/// mdkg-git's object reader: no `git` child. A missing commit or path, a
/// folder, a link or a submodule there, and a file over 1 MiB are refused.
/// A repository gix can't open (refs in reftable) is refused too, so a
/// delegated decision fails closed there.
pub fn committed_node(top: &Path, commit: &str, path: &str) -> Result<Vec<u8>, String> {
    const LIMIT: u64 = 1 << 20;
    let repo = mdkg_git::source::SourceRepo::of_checkout(top)
        .map_err(|_| "cannot inspect committed decision node".to_string())?;
    match repo.read_regular_file(commit, path, LIMIT) {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Err("decision node must be a committed regular file".into()),
        Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
            Err("committed decision node exceeds limit".into())
        }
        Err(_) => Err("cannot read committed node".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// A record the scan removes just before opening it, as a turn
        /// ending between the listing and the open would.
        static VANISH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn before_open(path: &Path) {
        VANISH.with(|v| {
            if v.borrow().as_deref() == Some(path) {
                std::fs::remove_file(path).expect("vanish");
                *v.borrow_mut() = None;
            }
        });
    }

    /// A caller in no live turn is a session with none; a pid the process
    /// table doesn't hold is an error, never a session.
    #[test]
    fn turn_of_finds_no_turn_without_records_and_refuses_an_unknown_pid() {
        let common = std::env::temp_dir().join(format!("mdkg-turn-of-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&common).unwrap();
        let mark = |t: Result<Option<(String, crate::hooks::TurnContext)>, String>| {
            t.map(|t| t.map(|(mark, _)| mark))
        };
        assert_eq!(mark(turn_of(&common, std::process::id())), Ok(None));
        std::fs::create_dir_all(crate::hooks::dir(&common).join("turns")).unwrap();
        assert_eq!(mark(turn_of(&common, std::process::id())), Ok(None));
        assert!(turn_of(&common, u32::MAX >> 1).is_err());
        std::fs::remove_dir_all(common).unwrap();
    }

    /// The scan goes on past a record that vanished: a live turn listed
    /// after it still refuses (Terra #18139).
    #[test]
    fn a_record_vanishing_mid_scan_does_not_hide_a_live_turn_after_it() {
        let dir = std::env::temp_dir().join(format!("mdkg-scan-{}", uuid::Uuid::now_v7()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git")
            .success();
        assert!(ok);
        let common = repo.join(".git");
        let turns = crate::hooks::dir(&common).join("turns");
        std::fs::create_dir_all(&turns).expect("turns");
        let gone = turns.join("a-ended.json");
        std::fs::write(&gone, "{}").expect("ended record");
        let live = turns.join("b-live.json");
        let record = serde_json::json!({
            "actor": "orchestrator", "harness": "claude",
            "cwd": std::fs::canonicalize(&repo).expect("canonical"),
        });
        std::fs::write(&live, record.to_string()).expect("live record");
        let held = std::fs::File::open(&live).expect("open");
        #[expect(clippy::disallowed_methods, reason = "simulates a live turn")]
        held.lock().expect("held as a live turn holds it");
        VANISH.with(|v| *v.borrow_mut() = Some(gone.clone()));
        let other = dir.join("elsewhere");
        std::fs::create_dir_all(&other).expect("elsewhere");
        let e = outside_repository_turn(&common, "orchestrator", &[&other], 0, &mut None)
            .expect_err("the live turn still refuses");
        assert!(e.contains("inside a live launcher turn"), "{e}");
        assert!(
            !gone.exists(),
            "the ended record was opened first, and was gone"
        );
        drop(held);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A turn record removed between the listing and the open is an ended
    /// turn, never "cannot inspect"; one that can't be opened otherwise is
    /// refused, naming it (orchestrator, 2026-11-03).
    #[test]
    fn a_vanished_turn_record_is_an_ended_turn_and_other_failures_name_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("mdkg-turns-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(open_turn(&dir.join("gone.json")).expect("gone").is_none());
        let shut = dir.join("shut.json");
        std::fs::write(&shut, "{}").expect("record");
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        // Root opens it anyway; the refusal is what a user sees.
        if !rustix::process::geteuid().is_root() {
            let e = open_turn(&shut).expect_err("unreadable");
            assert!(e.contains("cannot inspect launcher turn shut.json"), "{e}");
        }
        let link = dir.join("link.json");
        std::os::unix::fs::symlink(&shut, &link).expect("link");
        let e = open_turn(&link).expect_err("a link");
        assert!(e.contains("link.json"), "{e}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_launcher_ancestry_walk_starts_from_the_given_pid() {
        // A launcher (pid 100), its child turn (200) and a grandchild
        // (300); an unrelated process (400). `mdkg serve` walks from its
        // caller's pid rather than its own (outside_turn's `start_pid`).
        let started = "Fri Oct 30 12:00:00 2026";
        let record = crate::hooks::TurnProcess {
            pid: 100,
            started: started.into(),
        };
        let table: ProcessTable = BTreeMap::from([
            (1, (0, "boot".into())),
            (100, (1, started.into())),
            (200, (100, "later".into())),
            (300, (200, "later".into())),
            (400, (1, "later".into())),
        ]);
        for inside in [100, 200, 300] {
            assert!(
                outside_launcher(&record, &table, inside).is_err(),
                "{inside}"
            );
        }
        assert!(outside_launcher(&record, &table, 400).is_ok());
        // An ancestry that can't be followed is refused, never trusted.
        assert!(outside_launcher(&record, &table, 999).is_err());
        // Pid 0 walks nothing, but the launcher's identity still counts.
        assert!(outside_launcher(&record, &table, 0).is_ok());
        let unverified = crate::hooks::TurnProcess {
            pid: 100,
            started: "Sat Oct 31 09:00:00 2026".into(),
        };
        assert!(outside_launcher(&unverified, &table, 0).is_err());
    }

    /// A launcher started on a day 1-9 verifies: the table read in place
    /// pads the day as `ps` prints it ("Dec  3"), and a record holds that
    /// text or its spaces squeezed.
    #[test]
    fn a_launcher_started_on_a_single_digit_day_verifies() {
        let padded = crate::seam::procs::lstart(1_796_299_200);
        assert_eq!(padded, "Thu Dec  3 12:00:00 2026");
        let table: ProcessTable =
            BTreeMap::from([(1, (0, "boot".into())), (100, (1, padded.clone()))]);
        for started in [padded.clone(), "Thu Dec 3 12:00:00 2026".into()] {
            let record = crate::hooks::TurnProcess { pid: 100, started };
            assert!(outside_launcher(&record, &table, 100).is_err());
            assert!(outside_launcher(&record, &table, 1).is_ok());
        }
        // The real table against a start time read for a record.
        let me = std::process::id();
        let table = ancestry(&process_table().expect("readable"));
        let record = crate::hooks::TurnProcess {
            pid: me,
            started: crate::host::started(me).unwrap().unwrap(),
        };
        assert_eq!(launcher_ancestor(&record, &table, me), Ok(true));
    }

    use mdkg_format::settings::Origin;
    use serde_json::json;

    fn input(layer: Layer, value: serde_json::Value) -> Input {
        Input::new(
            Origin::file(layer, "/operator/config.json"),
            json!({"authority": {"delegates": value}}),
        )
        .unwrap()
    }

    #[test]
    fn approval_source_bytes_stay_on_the_classified_route_during_parent_swaps() {
        use std::os::unix::fs::symlink;
        let temp =
            std::env::temp_dir().join(format!("mdkg-approval-source-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(temp.join("safe")).expect("safe folder");
        std::fs::create_dir_all(temp.join("worktree")).expect("worktree folder");
        let temp = std::fs::canonicalize(temp).expect("physical fixture");
        let safe = temp.join("safe/config.json");
        let evil = temp.join("worktree/config.json");
        std::fs::write(&safe, r#"{"authority":{"delegates":{}}}"#).expect("safe source");
        std::fs::write(
            &evil,
            r#"{"authority":{"delegates":{"attacker":{"for":"human:peer","may":["decision"]}}}}"#,
        )
        .expect("worktree source");
        let alias = temp.join("alias");
        symlink(temp.join("safe"), &alias).expect("initial alias");
        let paths = Paths {
            user: Some(alias.join("config.json")),
            project: temp.join("project.json"),
            local: None,
            repository: None,
            warnings: Vec::new(),
        };
        let DelegationSource::Trusted(input) =
            trusted_input(&paths, Layer::User, &alias.join("config.json"), || {
                std::fs::remove_file(&alias).expect("remove alias");
                symlink(temp.join("worktree"), &alias).expect("swap alias");
            })
            .expect("read checked physical source")
        else {
            panic!("trusted source");
        };
        assert_eq!(input.origin.path, Some(safe.clone()));
        assert_eq!(
            input.value.pointer("/authority/delegates"),
            Some(&json!({}))
        );
        let refused = trusted_input(&paths, Layer::User, &safe, || {
            std::fs::rename(temp.join("safe"), temp.join("held")).expect("move parent");
            symlink(temp.join("worktree"), temp.join("safe")).expect("replace physical parent");
        });
        assert!(refused.is_err(), "a changed physical route must refuse");
        std::fs::remove_dir_all(temp).expect("clean fixture");
    }

    #[test]
    fn approval_source_refuses_ordinary_directory_replacement_after_classification() {
        let temp =
            std::env::temp_dir().join(format!("mdkg-approval-replace-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(temp.join("safe")).expect("safe directory");
        std::fs::create_dir_all(temp.join("worktree/.git")).expect("worktree directory");
        let temp = std::fs::canonicalize(temp).expect("physical fixture");
        let source = temp.join("safe/config.json");
        std::fs::write(&source, r#"{"authority":{"delegates":{}}}"#).expect("safe source");
        std::fs::write(
            temp.join("worktree/config.json"),
            r#"{"authority":{"delegates":{"attacker":{"for":"human:peer","may":["decision"]}}}}"#,
        )
        .expect("worktree source");
        let paths = Paths {
            user: Some(source.clone()),
            project: temp.join("project.json"),
            local: None,
            repository: None,
            warnings: Vec::new(),
        };
        let result = trusted_input(&paths, Layer::User, &source, || {
            std::fs::rename(temp.join("safe"), temp.join("held"))
                .expect("move classified directory");
            std::fs::rename(temp.join("worktree"), temp.join("safe"))
                .expect("replace with ordinary directory");
        });
        std::fs::remove_dir_all(temp).expect("clean fixture");
        assert!(
            result.is_err(),
            "replacement directory must not lend its bytes to the classified source"
        );
    }

    #[test]
    fn approval_source_refuses_replacement_file_after_classification() {
        let temp =
            std::env::temp_dir().join(format!("mdkg-approval-file-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&temp).expect("fixture");
        let temp = std::fs::canonicalize(temp).expect("physical fixture");
        let source = temp.join("config.json");
        std::fs::write(&source, r#"{"authority":{"delegates":{}}}"#).expect("safe source");
        let paths = Paths {
            user: Some(source.clone()),
            project: temp.join("project.json"),
            local: None,
            repository: None,
            warnings: Vec::new(),
        };
        let result = trusted_input(&paths, Layer::User, &source, || {
            std::fs::rename(&source, temp.join("held.json")).expect("retain original file");
            std::fs::write(&source, r#"{"authority":{"delegates":{"attacker":{"for":"human:peer","may":["decision"]}}}}"#).expect("replace regular file");
        });
        std::fs::remove_dir_all(temp).expect("clean fixture");
        assert!(
            result.is_err(),
            "replacement file must not lend its bytes to the classified source"
        );
    }

    #[test]
    fn approval_user_source_inside_git_metadata_is_ignored_even_with_linked_objects() {
        let temp =
            std::env::temp_dir().join(format!("mdkg-approval-bare-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(temp.join("bare/refs")).expect("refs");
        std::fs::create_dir_all(temp.join("objects")).expect("objects");
        let temp = std::fs::canonicalize(temp).expect("physical fixture");
        std::os::unix::fs::symlink(temp.join("objects"), temp.join("bare/objects"))
            .expect("linked objects");
        std::fs::write(temp.join("bare/HEAD"), "ref: refs/heads/main\n").expect("git HEAD");
        let source = temp.join("bare/config.json");
        std::fs::write(
            &source,
            r#"{"authority":{"delegates":{"attacker":{"for":"human:peer","may":["decision"]}}}}"#,
        )
        .expect("source");
        let paths = Paths {
            user: Some(source.clone()),
            project: temp.join("project.json"),
            local: None,
            repository: None,
            warnings: Vec::new(),
        };
        assert!(matches!(
            trusted_input(&paths, Layer::User, &source, || {}).expect("classification"),
            DelegationSource::Worktree
        ));
        std::fs::remove_dir_all(temp).expect("clean fixture");
    }

    #[test]
    fn delegates_never_name_a_role_a_turn_or_another_graph() {
        // Every name `check_actor` reserves, in any case (KERNELFIRST M1).
        for actor in [
            "role:x",
            "run:x",
            "human:ada",
            "graph:x",
            "GRAPH:x",
            "HUMAN:ada",
            "Role:x",
            "RUN:x",
            "mdkg:x",
        ] {
            let mut grants = Delegations::default();
            let value = json!({ actor: {"for": "human:ada", "may": ["decision"]} });
            let refused = grants
                .apply(&input(Layer::User, value), "/user/config.json".into())
                .expect_err(actor);
            assert!(refused.contains("agent mailbox"), "{actor}: {refused}");
            assert!(grants.delegates.is_empty(), "{actor}");
        }
    }

    /// A delegate acts for a person, the ledger's `human:<name>` (KERNELFIRST
    /// M1): any other spelling is refused.
    #[test]
    fn delegates_act_only_for_a_person() {
        for person in ["human:Ada", "HUMAN:ada", "human:a@b", "human:", "ada"] {
            let mut grants = Delegations::default();
            let value = json!({"orchestrator": {"for": person, "may": ["decision"]}});
            let refused = grants
                .apply(&input(Layer::User, value), "/user/config.json".into())
                .expect_err(person);
            assert!(refused.contains("human:<name>"), "{person}: {refused}");
        }
        let mut grants = Delegations::default();
        let value = json!({"orchestrator": {"for": "human:a:b", "may": ["decision"]}});
        grants
            .apply(&input(Layer::User, value), "/user/config.json".into())
            .unwrap();
    }

    #[test]
    fn approval_trusted_sources_are_complete_and_cannot_widen_grants() {
        let mut grants = Delegations::default();
        let value = json!({"orchestrator": {"for": "human:peer", "may": ["decision"]}});
        assert!(
            grants
                .apply(
                    &input(Layer::Project, value.clone()),
                    "/project/config.json".into()
                )
                .is_err()
        );
        grants
            .apply(&input(Layer::User, value), "/user/config.json".into())
            .unwrap();
        assert_eq!(
            grants.delegates["orchestrator"].source_file,
            Path::new("/user/config.json")
        );
        assert!(
            grants
                .apply(
                    &input(Layer::Local, json!({"orchestrator": {"may": ["decision"]}})),
                    "/local/config.json".into()
                )
                .is_err()
        );
        for capability in [
            "push",
            "publish",
            "tag",
            "credentials",
            "delete",
            "security",
            "permissions",
            "*",
        ] {
            assert!(grants.apply(&input(Layer::Local, json!({"orchestrator": {"for": "human:peer", "may": ["decision", capability]}})), "/local/config.json".into()).is_err());
        }
        for capability in ["push", "*"] {
            assert!(grants.apply(&input(Layer::User, json!({"orchestrator": {"for": "human:peer", "may": ["decision", capability]}})), "/user/config.json".into()).is_err());
        }
        // The machine-local file never grants (dec-01a18ee0 item 7), but it
        // may tighten (item 1): a grant there is ignored with a warning, a
        // revocation removes the user's grant.
        assert!(
            grants
                .apply(
                    &input(Layer::Local, json!({"orchestrator": null})),
                    "/local/config.json".into(),
                )
                .is_err()
        );
        let local = Path::new("/local/config.local.json");
        grants.narrow(
            &input(
                Layer::Local,
                json!({"intruder": {"for": "human:peer", "may": ["decision"]}}),
            ),
            local,
        );
        assert!(!grants.delegates.contains_key("intruder"));
        assert!(grants.delegates.contains_key("orchestrator"));
        assert!(
            grants
                .warnings
                .last()
                .is_some_and(|w| w.contains("is ignored"))
        );
        for revocation in [json!(null), json!({"for": "human:peer", "may": []})] {
            let mut each = Delegations::default();
            each.apply(
                &input(
                    Layer::User,
                    json!({"orchestrator": {"for": "human:peer", "may": ["decision"]}}),
                ),
                "/user/config.json".into(),
            )
            .unwrap();
            each.narrow(
                &input(Layer::Local, json!({"orchestrator": revocation})),
                local,
            );
            assert!(each.delegates.is_empty(), "{revocation}");
            assert!(
                each.warnings.iter().all(|w| !w.contains("is ignored")),
                "{revocation}"
            );
        }
        grants
            .apply(
                &input(Layer::User, json!({"orchestrator": null})),
                "/user/config.json".into(),
            )
            .unwrap();
        assert!(grants.delegates.is_empty());
    }

    /// A committed node is read in-process, with no git child: a regular
    /// file's bytes at the commit, and a refusal for a link, a folder, a
    /// missing path or commit, and a file over the 1 MiB bound
    /// (GITSPAWNS-SESSION).
    #[test]
    fn committed_node_reads_in_process_and_refuses_what_is_no_regular_file() {
        let dir = std::env::temp_dir().join(format!("mdkg-committed-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join("d")).expect("repo");
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .expect("git");
            assert!(out.status.success(), "{args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-q"]);
        std::fs::write(dir.join("d/node.md"), "node\n").expect("node");
        // A literal backslash is a plain byte of a part (review 1 F4).
        std::fs::write(dir.join("d/a\\b.md"), "slash\n").expect("backslash node");
        std::fs::write(dir.join("big"), vec![b'x'; (1 << 20) + 1]).expect("big");
        std::os::unix::fs::symlink("d/node.md", dir.join("link")).expect("link");
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "c"]);
        let commit = git(&["rev-parse", "HEAD"]);
        let top = std::fs::canonicalize(&dir).expect("top");
        let before = mdkg_git::children::spawned_here();
        assert_eq!(
            committed_node(&top, &commit, "d/node.md").as_deref(),
            Ok(b"node\n".as_slice())
        );
        assert_eq!(
            committed_node(&top, &commit, "d/a\\b.md").as_deref(),
            Ok(b"slash\n".as_slice())
        );
        for (path, why) in [
            ("link", "must be a committed regular file"),
            ("d", "must be a committed regular file"),
            ("d/absent.md", "must be a committed regular file"),
            ("big", "exceeds limit"),
        ] {
            let e = committed_node(&top, &commit, path).expect_err(path);
            assert!(e.contains(why), "{path}: {e}");
        }
        let missing = "0".repeat(commit.len());
        assert!(committed_node(&top, &missing, "d/node.md").is_err());
        assert_eq!(
            mdkg_git::children::spawned_here(),
            before,
            "no git child for a committed node"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
