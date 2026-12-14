//! What the launcher remembers per agent: its spec and its session. It
//! lives in the coordination plane (`<git common dir>/mdkg/run/`), shared by
//! every worktree and never committed.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::harness::Adapted as _;
use mdkg_format::time::now_ms;
use mdkg_session::error::{CODE_UNKNOWN_AGENT, RunError};
use mdkg_session::install::worktree::WorkBase;
use mdkg_session::state::{
    AgentSpec, LeaseRecord, check_name, check_reports_to, default_mode, default_reports_to,
    file_name, state_path,
};
use mdkg_session::{Harness, Role};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentState {
    pub spec: AgentSpec,
    /// The harness's session id, once a turn has started one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// Whether `session` was started in the user's own environment (mdkg
    /// 0.7.0), not in v0.1's private Codex or OpenCode folders, where the
    /// user's harness can't find it to resume. Unset, the agent's turn
    /// folder tells: only v0.1 made a private home there.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_session: bool,
    /// Turns run so far.
    #[serde(default)]
    pub turns: u64,
    /// The highest mail sequence a turn has shown, so `--watch` isn't woken
    /// again by mail a failed turn left unacked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
    /// Why the launcher refused the last commit for this worker, until one
    /// is made: the next prompt says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_refused: Option<String>,
    /// The commit the launcher cut the agent's worktree from, and why
    /// ([`mdkg_session::install::worktree::resolve_base`]); cleared when the agent moves to
    /// another folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_base: Option<WorkBase>,
    /// The tasks the agent's session has worked, with that session's id,
    /// so a turn on another task starts a fresh session
    /// ([`crate::turn::session`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worked: Option<crate::turn::session::Worked>,
}

/// An install under way in a worktree: written before
/// install looks for the agents working there, so an agent it couldn't
/// know of (one made, or moved there, meanwhile) still doesn't start a
/// turn in it.
///
/// Its install holds a lock on the file for as long as it runs, and the
/// system drops the lock with the process, Ctrl-C included: a marker whose
/// lock can be taken is dead, whatever its record says (review of
/// 08ff0f9, where a changed host name kept one alive for good). Past
/// `until_ms` it's dead too, should locks not work where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallMarker {
    pub record: LeaseRecord,
    /// The worktree's top, canonical.
    pub top: PathBuf,
    /// When it stops counting, in ms since the epoch.
    #[serde(default)]
    pub until_ms: u64,
}

/// How long a marker counts at most: a lease's two hours.
pub const MARKER_TTL_MS: u64 = 2 * 60 * 60 * 1000;

/// A marker this process holds: locked until dropped, then removed.
#[derive(Debug)]
pub struct HeldMarker {
    file: fs::File,
    pub path: PathBuf,
}

impl Drop for HeldMarker {
    fn drop(&mut self) {
        // Removed while still locked, so it's never seen unlocked and live.
        let _ = fs::remove_file(&self.path);
        let _ = self.file.unlock();
    }
}

/// Writes and locks this install's marker, after sweeping dead ones. It's
/// written under a name no reader looks at, locked, then renamed into
/// place, so every marker a reader finds is already locked while its
/// install runs.
pub fn mark_installing(dir: &Path, marker: &InstallMarker) -> std::io::Result<HeldMarker> {
    fs::create_dir_all(dir)?;
    sweep_markers(dir);
    let id = uuid::Uuid::now_v7().simple();
    let tmp = dir.join(format!(".install-{id}.tmp"));
    let path = dir.join(format!("install-{id}.installing"));
    let text = serde_json::to_vec(marker).map_err(std::io::Error::other)?;
    let held = (|| {
        fs::write(&tmp, &text)?;
        // Read and write: NFS emulates the lock with fcntl, whose exclusive
        // lock needs a writable file (review of 13b3e6e).
        let file = fs::OpenOptions::new().read(true).write(true).open(&tmp)?;
        #[expect(
            clippy::disallowed_methods,
            reason = "keeps a turn's activity marker live"
        )]
        let acquired = file.lock();
        match acquired {
            Ok(()) => {}
            // Where there are no locks, the deadline alone ends the marker.
            Err(e) if no_locks(&e) => {}
            Err(e) => return Err(e),
        }
        fs::rename(&tmp, &path)?;
        Ok(HeldMarker { file, path })
    })();
    if held.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    held
}

/// Whether a lock failed because the file system has none.
pub(crate) fn no_locks(e: &std::io::Error) -> bool {
    use rustix::io::Errno;
    e.kind() == std::io::ErrorKind::Unsupported
        || e.raw_os_error().is_some_and(|c| {
            [Errno::NOLCK, Errno::NOTSUP, Errno::OPNOTSUPP]
                .iter()
                .any(|n| n.raw_os_error() == c)
        })
}

/// Whether nobody holds `file`'s lock. Tested with a shared lock, so two
/// testers at once (a turn and a sweep) don't see each other as the
/// install (review of 13b3e6e). A lock that can't be tested counts as
/// held.
fn unlocked(file: &fs::File) -> bool {
    let acquired = file.try_lock_shared();
    matches!(acquired, Ok(()))
}

/// Whether the marker at `path` still counts: before its deadline, and its
/// lock held by its install.
fn marker_live(path: &Path, m: &InstallMarker) -> bool {
    if m.until_ms <= now_ms() {
        return false;
    }
    // Gone already: not live.
    fs::File::open(path).is_ok_and(|f| !unlocked(&f))
}

fn read_marker(path: &Path) -> Option<InstallMarker> {
    fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Every marker file in the launcher's folder.
fn markers(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "installing"))
                .collect()
        })
        .unwrap_or_default()
}

/// How old a marker's temporary file must be before a sweep may take it:
/// one being written right now isn't locked yet.
const TMP_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

/// Removes the markers of installs that are gone (or that can't be read),
/// and temporary ones they left half made (review of 13b3e6e).
pub fn sweep_markers(dir: &Path) {
    for path in markers(dir) {
        if !read_marker(&path).is_some_and(|m| marker_live(&path, &m)) {
            let _ = fs::remove_file(&path);
        }
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !(name.starts_with(".install-") && name.ends_with(".tmp")) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > TMP_GRACE);
        if old && fs::File::open(e.path()).is_ok_and(|f| unlocked(&f)) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Refuses a turn in `cwd` while a live install changes a worktree that
/// holds it, or that it holds.
pub fn not_installing(dir: &Path, cwd: &Path) -> Result<(), RunError> {
    let cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    for path in markers(dir) {
        let Some(m) = read_marker(&path) else {
            continue;
        };
        if (cwd.starts_with(&m.top) || m.top.starts_with(&cwd)) && marker_live(&path, &m) {
            return Err(RunError::new(
                mdkg_session::error::ErrorKind::Conflict,
                "coord.lease_held",
                format!(
                    "{} is installing in {}, where this agent works",
                    m.record.holder,
                    m.top.display()
                ),
            )
            .with_hint(format!(
                "{}; run the agent again once it's done (its marker is {}, and goes when that \
                 install ends)",
                crate::turn::INSTALLING,
                path.display()
            )));
        }
    }
    Ok(())
}

pub fn lease_record_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.lease", file_name(name)))
}

/// The record a claimant writes before it claims an agent's turn lease,
/// under the record lock, and renames to [`lease_record_path`] once it
/// holds the lease: a claimant killed between its claim and the record
/// is still named (friction 81).
pub fn pending_record_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.lease.pending", file_name(name)))
}

/// A holder record at `path`, if there's a readable one.
pub fn read_lease_record(path: &Path) -> Option<LeaseRecord> {
    mdkg_git::read_capped(path, 65536)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Published and pending records that name this lease holder.
pub(crate) fn holder_records(
    dir: &Path,
    name: &str,
    holder: &str,
) -> impl Iterator<Item = (PathBuf, LeaseRecord)> {
    [lease_record_path(dir, name), pending_record_path(dir, name)]
        .into_iter()
        .filter_map(move |path| {
            let record = read_lease_record(&path)?;
            (record.holder == holder).then_some((path, record))
        })
}

pub(crate) fn records_holder(dir: &Path, name: &str, holder: &str) -> bool {
    read_lease_record(&lease_record_path(dir, name)).is_some_and(|r| r.holder == holder)
}

/// Writes a holder record whole: to a temporary file, then renamed.
pub fn write_lease_record(path: &Path, record: &LeaseRecord) -> std::io::Result<()> {
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("lease")
    ));
    // Synced before the rename: after an OS crash, an empty record would
    // name no holder, and a dead one would never be found (review of
    // 350e4288).
    let mut file = fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(record)?)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// Serialize holder-record publication and conditional removal. The stable
/// lock is separate from the expiring coordinator lease: an old process may
/// resume after takeover, but cannot unlink a replacement's record.
pub fn lock_lease_record(dir: &Path, name: &str) -> Result<fs::File, RunError> {
    use std::os::unix::fs::OpenOptionsExt;
    check_name(name)?;
    fs::create_dir_all(dir).map_err(|e| RunError::io("can't create turn records", e))?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(lease_record_path(dir, name).with_extension("lease-lock"))
        .map_err(|e| RunError::io("can't open turn record lock", e))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(RunError::failure(
            mdkg_session::error::CODE_IO,
            "turn record lock isn't a regular file",
        ));
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes turn lease-record publication and removal"
    )]
    file.lock()
        .map_err(|e| RunError::io("can't lock turn record", e))?;
    Ok(file)
}

/// Caller holds lock_lease_record through this comparison and removal.
pub fn remove_lease_record(dir: &Path, name: &str, holder: &str) {
    if records_holder(dir, name, holder) {
        let _ = fs::remove_file(lease_record_path(dir, name));
    }
}

/// A turn lease its holder couldn't give back as its turn ended: the
/// coordinator's release failed (a busy store: `coord.store_failed`), so
/// the lease may still be held. The holder record stays beside it, so the
/// next claim can release it ([`crate::turn::claim_turn`]); `agents
/// status` shows it until a turn holds the lease again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseFailure {
    pub holder: String,
    /// The failed release's diagnostic code.
    pub code: String,
    pub message: String,
    pub at_ms: u64,
}

pub fn release_failure_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.release-failed", file_name(name)))
}

/// The turn lease release that failed last for `name`, if one is recorded.
pub fn read_release_failure(dir: &Path, name: &str) -> Option<ReleaseFailure> {
    mdkg_git::read_capped(&release_failure_path(dir, name), 65536)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

pub(crate) fn failure_names(dir: &Path, name: &str, holder: &str) -> bool {
    read_release_failure(dir, name).is_some_and(|f| f.holder == holder)
}

/// Records the holder whose lease release should be retried.
pub(crate) fn note_release_failure(dir: &Path, name: &str, holder: &str, e: &RunError) {
    let failure = ReleaseFailure {
        holder: holder.to_string(),
        code: e.code.to_string(),
        message: e.message.clone(),
        at_ms: now_ms(),
    };
    if let Err(w) = write_release_failure(dir, name, &failure) {
        eprintln!("warning: can't record the failed turn lease release: {w}");
    }
}

/// Records `failure`, whole. Caller holds [`lock_lease_record`].
pub fn write_release_failure(
    dir: &Path,
    name: &str,
    failure: &ReleaseFailure,
) -> std::io::Result<()> {
    let path = release_failure_path(dir, name);
    let tmp = path.with_extension("release-failed.tmp");
    let mut file = fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(failure)?)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// Clears the recorded failure. Caller holds [`lock_lease_record`].
pub fn clear_release_failure(dir: &Path, name: &str) {
    let _ = fs::remove_file(release_failure_path(dir, name));
}

/// A supervisor's wakes of an agent refused at admission, every one with
/// the same code (a worker's worktree on another branch:
/// `run.branch_refused`). The supervisor writes it at each refused wake
/// and removes it once a turn is admitted; `agents status` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    /// The refusal's diagnostic code.
    pub code: String,
    pub message: String,
    /// What fixes it, as the refusal says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The first refused wake of this series.
    pub since_ms: u64,
    /// The latest one.
    pub at_ms: u64,
    /// How many wakes in a row were refused with this code.
    pub count: u64,
}

pub fn refusal_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.refused", file_name(name)))
}

/// `name`'s current series of refused wakes, if one is recorded.
pub fn read_refusal(dir: &Path, name: &str) -> Option<Refusal> {
    mdkg_git::read_capped(&refusal_path(dir, name), 65536)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Records `refusal`, whole. Only `name`'s supervisor writes it.
pub fn write_refusal(dir: &Path, name: &str, refusal: &Refusal) -> std::io::Result<()> {
    let path = refusal_path(dir, name);
    let tmp = path.with_extension("refused.tmp");
    let mut file = fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(refusal)?)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// Ends `name`'s series of refused wakes; none recorded is fine.
pub fn clear_refusal(dir: &Path, name: &str) {
    let _ = fs::remove_file(refusal_path(dir, name));
}

/// An agent's clean path leases that weren't given back as its turn
/// ended: the `release --clean` that follows every turn failed (a busy
/// store's `coord.store_failed`). The supervisor tries it again between
/// turns ([`crate::turn::release_left`]), and the next turn's end does
/// too; either one that succeeds clears it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanFailure {
    /// The agent's worktree, where the release runs as the agent.
    pub top: PathBuf,
    /// The failed release's diagnostic code.
    pub code: String,
    pub message: String,
    pub at_ms: u64,
}

pub fn clean_failure_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.clean-failed", file_name(name)))
}

/// The clean release that failed last for `name`, if one is recorded.
pub fn read_clean_failure(dir: &Path, name: &str) -> Option<CleanFailure> {
    mdkg_git::read_capped(&clean_failure_path(dir, name), 65536)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

/// Records `failure`, whole. One launcher runs an agent's turns (its turn
/// lease), so no lock is needed.
pub fn write_clean_failure(dir: &Path, name: &str, failure: &CleanFailure) -> std::io::Result<()> {
    let path = clean_failure_path(dir, name);
    let tmp = path.with_extension("clean-failed.tmp");
    let mut file = fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut file, &serde_json::to_vec(failure)?)?;
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// Clears the recorded clean release failure.
pub fn clear_clean_failure(dir: &Path, name: &str) {
    let _ = fs::remove_file(clean_failure_path(dir, name));
}

/// Shows without an ack after which a message is set aside.
pub const SHOWS_MAX: u32 = 3;

/// The mail an agent's turns set aside in the last [`SET_ASIDE_KEPT_MS`]
/// (friction 62): each set-aside raises one `run.mail_set_aside` fault
/// naming all of it, since the store keeps only an agent's latest fault
/// of a code open (a new one supersedes the last).
/// Kept per agent beside [`mdkg_session::state::Shows`], written whole
/// under the turn lease.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAside {
    #[serde(default)]
    pub messages: Vec<SetAsideMessage>,
}

/// One message set aside ([`SetAside`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetAsideMessage {
    pub id: String,
    pub sender: String,
    /// When it was set aside, epoch milliseconds.
    pub at_ms: u64,
}

/// How long a set-aside message stays named in the agent's fault: a day.
pub const SET_ASIDE_KEPT_MS: u64 = 24 * 60 * 60 * 1000;

/// The most messages [`SetAside`] keeps: the oldest go first.
const SET_ASIDE_MAX: usize = 64;

pub fn set_aside_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{}.set-aside", file_name(name)))
}

impl SetAside {
    /// The record, without what's older than a day at `now_ms`; a missing
    /// or unreadable one holds nothing.
    pub fn load(dir: &Path, name: &str, now_ms: u64) -> Self {
        let mut s: Self = mdkg_git::read_capped(&set_aside_path(dir, name), 1 << 20)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        s.messages
            .retain(|m| m.at_ms.saturating_add(SET_ASIDE_KEPT_MS) > now_ms);
        s
    }

    /// Adds a message set aside at `now_ms`; one already named keeps its
    /// first time.
    pub fn add(&mut self, id: &str, sender: &str, now_ms: u64) {
        if !self.messages.iter().any(|m| m.id == id) {
            self.messages.push(SetAsideMessage {
                id: id.into(),
                sender: sender.into(),
                at_ms: now_ms,
            });
        }
        while self.messages.len() > SET_ASIDE_MAX {
            self.messages.remove(0);
        }
    }

    /// Written whole: a temporary file, synced, then renamed into place.
    pub fn save(&self, dir: &Path, name: &str) -> Result<(), RunError> {
        fs::create_dir_all(dir).map_err(|e| RunError::io("can't create the launcher folder", e))?;
        let path = set_aside_path(dir, name);
        let tmp = path.with_extension("set-aside.tmp");
        let text = serde_json::to_vec(self)
            .map_err(|e| RunError::failure(mdkg_session::error::CODE_IO, e.to_string()))?;
        let write = || -> std::io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            std::io::Write::write_all(&mut f, &text)?;
            f.sync_all()?;
            fs::rename(&tmp, &path)
        };
        write().map_err(|e| RunError::io("can't record the mail set aside", e))
    }
}

/// Writes the state atomically, so a crash never leaves half a file.
pub fn save(dir: &Path, state: &AgentState) -> Result<(), RunError> {
    fs::create_dir_all(dir).map_err(|e| RunError::io("can't create the launcher folder", e))?;
    let path = state_path(dir, &state.spec.name);
    let tmp = path.with_extension("json.tmp");
    let mut text = serde_json::to_string_pretty(state)
        .map_err(|e| RunError::failure(mdkg_session::error::CODE_IO, e.to_string()))?;
    text.push('\n');
    fs::write(&tmp, text).map_err(|e| RunError::io("can't write the agent's state", e))?;
    fs::rename(&tmp, &path).map_err(|e| RunError::io("can't write the agent's state", e))
}

/// Changes to an agent's spec from the command line.
#[derive(Debug, Clone, Default)]
pub struct SpecFlags {
    /// A complete committed definition, replacing optional fields too.
    pub definition: Option<AgentSpec>,
    pub harness: Option<Harness>,
    pub role: Option<Role>,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub sandbox: Option<String>,
    pub approvals: Option<String>,
    pub reports_to: Option<String>,
    pub allow: Vec<String>,
    pub protect: Vec<String>,
    pub base: Option<String>,
    /// Start a new session (`--fresh`).
    pub fresh: bool,
}

/// Claude Code's accepted `--effort` values.
pub const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
/// Codex's accepted `model_reasoning_effort` values.
pub const CODEX_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];
/// Compatibility union for configuration whose harness is not resolved yet.
/// Once known, the harness must be checked with [`check_effort`].
pub const EFFORTS: &[&str] = CODEX_EFFORTS;

/// An effort the agent's harness takes. OpenCode takes none; its model's
/// variant sets it instead.
pub fn check_effort(harness: Harness, effort: Option<&str>) -> Result<(), RunError> {
    check_configured_effort(Some(harness), effort)
}

/// Validate a configuration field before its harness is necessarily known.
/// Reserved remote definitions may omit the harness; recognizing an effort
/// does not make those definitions executable.
pub fn check_configured_effort(
    harness: Option<Harness>,
    effort: Option<&str>,
) -> Result<(), RunError> {
    let Some(e) = effort else {
        return Ok(());
    };
    let accepted = match harness {
        Some(h) => return h.adapter().validate_effort(e),
        None => EFFORTS,
    };
    if !accepted.contains(&e) {
        return Err(RunError::usage(
            "usage.invalid_arguments",
            format!("no effort {e:?}: it takes {}", accepted.join(", ")),
        ));
    }
    Ok(())
}

/// Apply flags to an agent's state. A new agent needs a harness and role.
/// Changing the harness or role starts a new session.
pub fn resolve(
    name: &str,
    existing: Option<AgentState>,
    flags: SpecFlags,
    default_cwd: &Path,
) -> Result<AgentState, RunError> {
    check_name(name)?;
    let definition = flags.definition.clone();
    let fresh = flags.fresh;
    // A move to OpenCode with no --effort drops the effort it had, which
    // OpenCode can't take; one asked for there is still refused (review
    // of 3d10456).
    let drop_effort = flags
        .harness
        .is_some_and(|h| h.adapter().efforts().is_none())
        && flags.effort.is_none();
    let mut state = resolve_spec(name, existing, flags, default_cwd)?;
    if let Some(spec) = definition {
        state = resolve_definition(state, spec, fresh)?;
    }
    if drop_effort {
        state.spec.effort = None;
    }
    check_execution(&state.spec)?;
    Ok(state)
}

/// Execution settings are checked for saved state as well as definitions.
pub(crate) fn check_execution(spec: &AgentSpec) -> Result<(), RunError> {
    check_effort(spec.harness, spec.effort.as_deref())?;
    check_native(
        Some(spec.harness),
        spec.role,
        &spec.mode,
        spec.sandbox.as_deref(),
        spec.approvals.as_deref(),
    )?;
    check_reports_to(&spec.name, &spec.reports_to)?;
    Ok(())
}

/// The preset and native overrides an agent takes. `harness` is `None`
/// for a hosted one (mdkg_session::HostedHarness): its host checks its
/// native values, so only the rules every harness shares apply.
pub(crate) fn check_native(
    harness: Option<Harness>,
    role: Role,
    mode: &str,
    sandbox: Option<&str>,
    approvals: Option<&str>,
) -> Result<(), RunError> {
    if mode != "auto" {
        return Err(RunError::usage(
            "usage.invalid_arguments",
            "mode must be auto; other presets are not supported",
        ));
    }
    let error = |message| RunError::usage("usage.invalid_arguments", message);
    if role == Role::Reviewer && (sandbox.is_some() || approvals.is_some()) {
        return Err(error(
            "reviewers are read-only; sandbox and approvals overrides are not allowed",
        ));
    }
    harness.map_or(Ok(()), |h| {
        h.adapter().validate_overrides(sandbox, approvals)
    })
}

/// Apply a complete committed definition to the latest machine-local state.
/// The caller holds the turn lease. Optional fields are replaced, including
/// fields the definition removed; session and progress remain machine-local.
pub fn resolve_definition(
    mut existing: AgentState,
    mut spec: AgentSpec,
    fresh: bool,
) -> Result<AgentState, RunError> {
    check_name(&spec.name)?;
    if spec.name != existing.spec.name {
        return Err(RunError::usage(
            CODE_UNKNOWN_AGENT,
            "the definition names another agent",
        ));
    }
    check_execution(&spec)?;
    let moved = spec.cwd != existing.spec.cwd;
    if fresh
        || moved
        || spec.harness != existing.spec.harness
        || spec.role != existing.spec.role
        || spec.mode != existing.spec.mode
        || spec.sandbox != existing.spec.sandbox
        || spec.approvals != existing.spec.approvals
    {
        existing.session = None;
        existing.user_session = false;
        existing.commit_refused = None;
    }
    if moved {
        existing.work_base = None;
    }
    spec.pinned = if moved {
        None
    } else {
        existing.spec.pinned.clone()
    };
    existing.spec = spec;
    Ok(existing)
}

fn resolve_spec(
    name: &str,
    existing: Option<AgentState>,
    flags: SpecFlags,
    default_cwd: &Path,
) -> Result<AgentState, RunError> {
    match existing {
        None => {
            let (Some(harness), Some(role)) = (flags.harness, flags.role) else {
                return Err(RunError::usage(
                    CODE_UNKNOWN_AGENT,
                    format!("no agent named {name} yet"),
                )
                .with_hint(
                    "start it with --harness claude|codex|opencode and --role worker|reviewer",
                ));
            };
            Ok(AgentState {
                spec: AgentSpec {
                    name: name.to_string(),
                    harness,
                    role,
                    cwd: flags.cwd.unwrap_or_else(|| default_cwd.to_path_buf()),
                    model: flags.model,
                    effort: flags.effort,
                    mode: flags.mode.unwrap_or_else(default_mode),
                    sandbox: flags.sandbox,
                    approvals: flags.approvals,
                    reports_to: flags.reports_to.unwrap_or_else(default_reports_to),
                    allow: flags.allow,
                    protect: flags.protect,
                    base: flags.base,
                    pinned: None,
                },
                session: None,
                user_session: false,
                turns: 0,
                cursor: None,
                commit_refused: None,
                work_base: None,
                worked: None,
            })
        }
        Some(mut state) => {
            if let Some(h) = flags.harness
                && h != state.spec.harness
            {
                state.spec.harness = h;
                state.session = None;
                state.commit_refused = None;
            }
            if let Some(r) = flags.role
                && r != state.spec.role
            {
                state.spec.role = r;
                state.session = None;
                state.commit_refused = None;
            }
            if let Some(c) = flags.cwd {
                // Re-pinned from the common dir alone, which is safe; a
                // worktree that was recreated then works again.
                state.spec.pinned = None;
                // A new folder: Claude keeps sessions per folder, so the old
                // one couldn't be resumed there, and an old refusal is about
                // another worktree.
                if c != state.spec.cwd {
                    state.session = None;
                    state.commit_refused = None;
                    state.work_base = None;
                }
                state.spec.cwd = c;
            }
            if flags.model.is_some() {
                state.spec.model = flags.model;
            }
            if flags.effort.is_some() {
                state.spec.effort = flags.effort;
            }
            if let Some(mode) = flags.mode {
                if mode != state.spec.mode {
                    state.session = None;
                    state.user_session = false;
                    state.commit_refused = None;
                }
                state.spec.mode = mode;
            }
            if let Some(sandbox) = flags.sandbox {
                if state.spec.sandbox.as_ref() != Some(&sandbox) {
                    state.session = None;
                    state.user_session = false;
                    state.commit_refused = None;
                }
                state.spec.sandbox = Some(sandbox);
            }
            if let Some(approvals) = flags.approvals {
                if state.spec.approvals.as_ref() != Some(&approvals) {
                    state.session = None;
                    state.user_session = false;
                    state.commit_refused = None;
                }
                state.spec.approvals = Some(approvals);
            }
            if let Some(reports_to) = flags.reports_to {
                state.spec.reports_to = reports_to;
            }
            if !flags.allow.is_empty() {
                state.spec.allow = flags.allow;
            }
            if !flags.protect.is_empty() {
                state.spec.protect = flags.protect;
            }
            if flags.base.is_some() {
                state.spec.base = flags.base;
            }
            if flags.fresh {
                state.session = None;
                state.user_session = false;
            }
            Ok(state)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_session::state::Pinned;

    #[test]
    fn set_aside_keeps_a_day_once_each_and_the_newest_when_full() {
        let dir = std::env::temp_dir().join(format!("mdkg-set-aside-{}", uuid::Uuid::now_v7()));
        let day = SET_ASIDE_KEPT_MS;
        assert_eq!(SetAside::load(&dir, "a", day), SetAside::default());
        let mut s = SetAside::default();
        s.add("m1", "x", 1_000);
        s.add("m2", "y", day);
        s.add("m1", "x", day + 5);
        assert_eq!(s.messages.len(), 2, "once each");
        assert_eq!(s.messages[0].at_ms, 1_000, "keeps its first time");
        s.save(&dir, "a").expect("save");
        assert_eq!(SetAside::load(&dir, "a", day), s);
        // A day after m1, only m2 is named.
        let later = SetAside::load(&dir, "a", day + 1_000);
        assert_eq!(later.messages.len(), 1);
        assert_eq!(later.messages[0].id, "m2");
        let mut full = SetAside::default();
        for n in 0..SET_ASIDE_MAX + 3 {
            full.add(&format!("x{n}"), "s", n as u64);
        }
        assert_eq!(full.messages.len(), SET_ASIDE_MAX);
        assert_eq!(full.messages[0].id, "x3", "the oldest went first");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn native_settings_round_trip_and_legacy_state_gets_auto_defaults() {
        let state = resolve(
            "worker",
            None,
            SpecFlags {
                harness: Some(Harness::Codex),
                role: Some(Role::Worker),
                sandbox: Some("read-only".into()),
                approvals: Some("never".into()),
                reports_to: Some("lead".into()),
                ..Default::default()
            },
            Path::new("/repo/worker"),
        )
        .unwrap();
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(
            serde_json::from_value::<AgentState>(json.clone()).unwrap(),
            state
        );
        let mut old = json;
        for key in ["mode", "sandbox", "approvals", "reports_to"] {
            old["spec"].as_object_mut().unwrap().remove(key);
        }
        let old: AgentState = serde_json::from_value(old).unwrap();
        assert_eq!(old.spec.mode, "auto");
        assert_eq!(old.spec.reports_to, "orchestrator");
        assert!(old.spec.sandbox.is_none() && old.spec.approvals.is_none());
    }

    #[test]
    fn a_work_base_round_trips_and_a_move_clears_it() {
        let flags = SpecFlags {
            harness: Some(Harness::Codex),
            role: Some(Role::Worker),
            ..Default::default()
        };
        let mut saved = resolve("worker", None, flags, Path::new("/repo/a")).unwrap();
        assert!(saved.work_base.is_none());
        let json = serde_json::to_value(&saved).unwrap();
        assert!(json.get("work_base").is_none(), "absent until set");
        saved.work_base = Some(WorkBase {
            commit: "a".repeat(40),
            from: "refs/remotes/origin/main".into(),
            source: mdkg_session::install::worktree::BaseSource::MainRef,
            notes: vec!["a note".into()],
            turns: 0,
        });
        let json = serde_json::to_value(&saved).unwrap();
        assert_eq!(json["work_base"]["source"], "main_ref");
        assert_eq!(serde_json::from_value::<AgentState>(json).unwrap(), saved);
        // The same folder keeps it; another drops it.
        let same = SpecFlags {
            cwd: Some("/repo/a".into()),
            ..Default::default()
        };
        let kept = resolve("worker", Some(saved.clone()), same, Path::new("/repo/a")).unwrap();
        assert_eq!(kept.work_base, saved.work_base);
        let moved = SpecFlags {
            cwd: Some("/repo/b".into()),
            ..Default::default()
        };
        let moved = resolve("worker", Some(saved.clone()), moved, Path::new("/repo/a")).unwrap();
        assert!(moved.work_base.is_none());
        // A definition that moves the agent drops it too.
        let mut spec = saved.spec.clone();
        spec.cwd = "/repo/c".into();
        let redefined = resolve_definition(saved, spec, false).unwrap();
        assert!(redefined.work_base.is_none());
    }

    #[test]
    fn receipt_targets_reject_self_and_reserved_names_in_new_and_saved_state() {
        let flags = SpecFlags {
            harness: Some(Harness::Codex),
            role: Some(Role::Worker),
            ..Default::default()
        };
        let saved = resolve("worker", None, flags.clone(), Path::new("/repo/worker")).unwrap();
        assert_eq!(saved.spec.reports_to, "orchestrator");
        for target in ["worker", "mdkg:receipts", "mdkg:other", "MDKG:receipts"] {
            let expected = if target == "worker" {
                "usage.invalid_arguments"
            } else {
                "msg.bad_id"
            };
            let mut fresh_flags = flags.clone();
            fresh_flags.reports_to = Some(target.into());
            let error =
                resolve("worker", None, fresh_flags, Path::new("/repo/worker")).unwrap_err();
            assert_eq!(error.code, expected);
            let mut json = serde_json::to_value(&saved).unwrap();
            json["spec"]["reports_to"] = target.into();
            let invalid_saved: AgentState = serde_json::from_value(json).unwrap();
            let error = resolve(
                "worker",
                Some(invalid_saved),
                SpecFlags::default(),
                Path::new("/repo/worker"),
            )
            .unwrap_err();
            assert_eq!(error.code, expected);
            let mut spec = saved.spec.clone();
            spec.reports_to = target.into();
            assert_eq!(
                resolve_definition(saved.clone(), spec, false)
                    .unwrap_err()
                    .code,
                expected
            );
        }
        let mut flags = flags;
        flags.reports_to = Some("launcher".into());
        assert_eq!(
            resolve("worker", None, flags, Path::new("/repo/worker"))
                .unwrap()
                .spec
                .reports_to,
            "launcher"
        );
    }

    #[test]
    fn an_explicit_receipt_target_repairs_invalid_saved_state_without_losing_the_session() {
        let mut saved = resolve(
            "worker",
            None,
            SpecFlags {
                harness: Some(Harness::Codex),
                role: Some(Role::Worker),
                ..Default::default()
            },
            Path::new("/repo/worker"),
        )
        .unwrap();
        saved.spec.reports_to = "worker".into();
        saved.session = Some("existing-session".into());
        let flags = SpecFlags {
            reports_to: Some("lead".into()),
            ..Default::default()
        };
        let fixed = resolve(
            "worker",
            Some(saved.clone()),
            flags,
            Path::new("/repo/worker"),
        )
        .unwrap();
        assert_eq!(fixed.spec.reports_to, "lead");
        assert_eq!(fixed.session, saved.session);
        let mut definition = saved.spec.clone();
        definition.reports_to = "lead".into();
        let fixed = resolve_definition(saved.clone(), definition, false).unwrap();
        assert_eq!(fixed.spec.reports_to, "lead");
        assert_eq!(fixed.session, saved.session);
    }

    #[test]
    fn native_definition_replacement_clears_overrides_and_permission_sessions() {
        let mut state = resolve(
            "worker",
            None,
            SpecFlags {
                harness: Some(Harness::Codex),
                role: Some(Role::Worker),
                sandbox: Some("read-only".into()),
                approvals: Some("never".into()),
                ..Default::default()
            },
            Path::new("/repo/worker"),
        )
        .unwrap();
        state.session = Some("old".into());
        state.turns = 3;
        state.cursor = Some(9);
        let mut spec = state.spec.clone();
        spec.reports_to = "lead".into();
        let retargeted = resolve_definition(state.clone(), spec.clone(), false).unwrap();
        assert_eq!(retargeted.session.as_deref(), Some("old"));
        for flags in [
            SpecFlags {
                sandbox: Some("workspace-write".into()),
                ..Default::default()
            },
            SpecFlags {
                approvals: Some("on-request".into()),
                ..Default::default()
            },
        ] {
            let changed = resolve(
                "worker",
                Some(state.clone()),
                flags,
                Path::new("/repo/worker"),
            )
            .unwrap();
            assert!(changed.session.is_none());
            assert_eq!((changed.turns, changed.cursor), (3, Some(9)));
        }
        spec.sandbox = None;
        spec.approvals = None;
        let cleared = resolve_definition(state, spec, false).unwrap();
        assert!(cleared.session.is_none());
        assert!(cleared.spec.sandbox.is_none() && cleared.spec.approvals.is_none());
        assert_eq!((cleared.turns, cleared.cursor), (3, Some(9)));
    }

    #[test]
    fn unsupported_native_settings_are_refused_in_saved_state_and_definitions() {
        for harness in [Harness::Claude, Harness::Codex, Harness::OpenCode] {
            for (sandbox, approvals) in [(Some("read-only"), None), (None, Some("never"))] {
                assert!(
                    check_native(Some(harness), Role::Reviewer, "auto", sandbox, approvals)
                        .is_err()
                );
                let mut saved = resolve(
                    "reader",
                    None,
                    SpecFlags {
                        harness: Some(harness),
                        role: Some(Role::Reviewer),
                        ..Default::default()
                    },
                    Path::new("/repo"),
                )
                .unwrap();
                saved.spec.sandbox = sandbox.map(String::from);
                saved.spec.approvals = approvals.map(String::from);
                let saved: AgentState =
                    serde_json::from_value(serde_json::to_value(saved).unwrap()).unwrap();
                assert!(
                    resolve(
                        "reader",
                        Some(saved),
                        SpecFlags::default(),
                        Path::new("/repo")
                    )
                    .is_err()
                );
                assert!(crate::orchestration::agent::parse("reader", serde_json::json!({"schema":"mdkg.agent.v1", "harness":harness, "role":"reviewer", "sandbox":sandbox, "approvals":approvals})).is_err());
            }
        }
        assert!(
            check_native(
                Some(Harness::Claude),
                Role::Worker,
                "auto",
                Some("read-only"),
                None
            )
            .is_err()
        );
        assert!(
            check_native(
                Some(Harness::OpenCode),
                Role::Worker,
                "auto",
                None,
                Some("allow")
            )
            .is_err()
        );
        assert!(check_native(Some(Harness::Codex), Role::Worker, "other", None, None).is_err());
        // A hosted harness: the shared rules only, never an adapter's.
        for (sandbox, approvals) in [(Some("read-only"), None), (None, Some("never"))] {
            assert!(check_native(None, Role::Reviewer, "auto", sandbox, approvals).is_err());
            assert!(check_native(None, Role::Worker, "auto", sandbox, approvals).is_ok());
        }
        assert!(check_native(None, Role::Worker, "other", None, None).is_err());
    }

    #[test]
    fn a_complete_definition_clears_removed_fields_without_losing_local_progress() {
        let mut original = resolve(
            "writer",
            None,
            SpecFlags {
                harness: Some(Harness::Claude),
                role: Some(Role::Worker),
                model: Some("old".into()),
                effort: Some("high".into()),
                allow: vec!["Bash(npm test *)".into()],
                base: Some("main".into()),
                ..Default::default()
            },
            Path::new("/repo/worker"),
        )
        .unwrap();
        original.session = Some("session".into());
        original.user_session = true;
        original.turns = 7;
        original.cursor = Some(91);
        let mut spec = original.spec.clone();
        spec.model = None;
        spec.effort = None;
        spec.allow.clear();
        spec.base = None;
        let updated = resolve(
            "writer",
            Some(original.clone()),
            SpecFlags {
                definition: Some(spec.clone()),
                ..Default::default()
            },
            Path::new("/unused"),
        )
        .unwrap();
        assert_eq!(updated.spec, spec);
        assert_eq!(
            (updated.turns, updated.cursor, updated.session.as_deref()),
            (7, Some(91), Some("session"))
        );
        for change in ["role", "harness", "cwd", "fresh"] {
            let mut target = spec.clone();
            match change {
                "role" => target.role = Role::Reviewer,
                "harness" => target.harness = Harness::Codex,
                "cwd" => target.cwd = "/repo/other".into(),
                _ => {}
            }
            let updated = resolve_definition(original.clone(), target, change == "fresh").unwrap();
            assert!(updated.session.is_none(), "{change}");
            assert!(!updated.user_session, "{change}");
            assert_eq!((updated.turns, updated.cursor), (7, Some(91)));
        }
    }

    #[test]
    fn ultra_effort_is_codex_only_and_harness_changes_revalidate_it() {
        let cwd = Path::new("/work");
        let codex = resolve(
            "astra",
            None,
            SpecFlags {
                harness: Some(Harness::Codex),
                role: Some(Role::Worker),
                model: Some("gpt-6-astra".into()),
                effort: Some("ultra".into()),
                ..Default::default()
            },
            cwd,
        )
        .expect("Codex ultra");
        assert_eq!(codex.spec.effort.as_deref(), Some("ultra"));
        assert!(resolve("astra", Some(codex.clone()), SpecFlags::default(), cwd).is_ok());
        assert!(
            resolve(
                "astra",
                Some(codex.clone()),
                SpecFlags {
                    harness: Some(Harness::Claude),
                    ..Default::default()
                },
                cwd
            )
            .is_err()
        );
        let opencode = resolve(
            "astra",
            Some(codex.clone()),
            SpecFlags {
                harness: Some(Harness::OpenCode),
                ..Default::default()
            },
            cwd,
        )
        .expect("OpenCode clears inherited effort");
        assert_eq!(opencode.spec.effort, None);
        let mut replacement = codex.spec.clone();
        assert!(resolve_definition(codex.clone(), replacement.clone(), false).is_ok());
        replacement.harness = Harness::Claude;
        assert!(resolve_definition(codex, replacement, false).is_err());
        for effort in ["low", "medium", "high", "xhigh", "max"] {
            assert!(check_effort(Harness::Claude, Some(effort)).is_ok());
            assert!(check_effort(Harness::Codex, Some(effort)).is_ok());
            assert!(check_effort(Harness::OpenCode, Some(effort)).is_err());
        }
        assert!(check_effort(Harness::Claude, Some("ultra")).is_err());
        assert!(check_effort(Harness::OpenCode, Some("ultra")).is_err());
        assert!(check_effort(Harness::Codex, Some("ULTRA")).is_err());
    }

    #[test]
    fn saved_effort_is_checked_on_resume_without_overrides_and_at_execution() {
        let cwd = Path::new("/work");
        for (harness, invalid) in [
            (Harness::Claude, "ultra"),
            (Harness::Codex, "unknown"),
            (Harness::OpenCode, "low"),
        ] {
            let mut saved = resolve(
                "saved",
                None,
                SpecFlags {
                    harness: Some(harness),
                    role: Some(Role::Worker),
                    ..Default::default()
                },
                cwd,
            )
            .expect("valid initial state");
            saved.spec.effort = Some(invalid.into());
            let error = resolve("saved", Some(saved.clone()), SpecFlags::default(), cwd)
                .expect_err("invalid saved effort must not resume");
            assert!(error.message.contains("effort"), "{error}");
            let error = check_execution(&saved.spec).expect_err("execution also validates effort");
            assert!(error.message.contains("effort"), "{error}");
        }
    }

    #[test]
    fn unresolved_efforts_cover_every_supported_harness_value() {
        for efforts in [CLAUDE_EFFORTS, CODEX_EFFORTS] {
            for effort in efforts {
                assert!(EFFORTS.contains(effort), "missing {effort}");
                assert!(check_configured_effort(None, Some(effort)).is_ok());
            }
        }
    }

    #[test]
    fn max_effort_reaches_claude_and_codex_and_opencode_takes_none() {
        let flags = |h: Harness, e: &str| SpecFlags {
            harness: Some(h),
            role: Some(Role::Worker),
            effort: Some(e.into()),
            ..SpecFlags::default()
        };
        let cwd = Path::new("/w");
        for h in [Harness::Claude, Harness::Codex] {
            let a = resolve("a", None, flags(h, "max"), cwd).expect("max");
            assert_eq!(a.spec.effort.as_deref(), Some("max"));
            assert!(resolve("a", None, flags(h, "huge"), cwd).is_err());
        }
        let e = resolve("a", None, flags(Harness::OpenCode, "low"), cwd).expect_err("opencode");
        assert!(
            e.message.contains("OpenCode takes no effort"),
            "{}",
            e.message
        );
        // Invalid saved settings are refused even without explicit overrides.
        let mut saved = resolve(
            "a",
            None,
            SpecFlags {
                harness: Some(Harness::OpenCode),
                role: Some(Role::Worker),
                ..SpecFlags::default()
            },
            cwd,
        )
        .expect("made");
        saved.spec.effort = Some("low".into());
        let error = resolve("a", Some(saved.clone()), SpecFlags::default(), cwd)
            .expect_err("saved OpenCode effort");
        let hint = error.hint.expect("recovery hint");
        assert!(hint.contains("--model <provider>/<model>#<variant>"));
        assert!(hint.contains("agents add <name> --harness opencode --role <role>"));
        assert!(hint.contains("replace saved or inline settings"));
        assert!(hint.contains(
            "remove its effort field there, then commit that file in the graph checkout"
        ));
        // Moving it to Codex checks the effort it has.
        let moved = SpecFlags {
            harness: Some(Harness::Codex),
            ..SpecFlags::default()
        };
        let codex = resolve("a", Some(saved), moved, cwd).expect("to codex");
        // A Codex agent with an effort moves to OpenCode, which drops it;
        // naming one for OpenCode is refused (review of 3d10456).
        let to_oc = |effort: Option<&str>| SpecFlags {
            harness: Some(Harness::OpenCode),
            effort: effort.map(Into::into),
            ..SpecFlags::default()
        };
        let oc = resolve("a", Some(codex.clone()), to_oc(None), cwd).expect("to opencode");
        assert_eq!(oc.spec.effort, None);
        assert!(resolve("a", Some(codex), to_oc(Some("high")), cwd).is_err());
    }

    #[test]
    fn a_live_install_in_a_worktree_holds_off_turns_there_and_a_dead_one_doesnt() {
        // Review of c99eb3b: an agent install didn't know of. Review of
        // 08ff0f9: a marker whose holder can't be proven gone (another host
        // name, Ctrl-C) blocked turns for good; the lock decides now.
        let dir = std::env::temp_dir().join(format!(
            "mdkg-marker-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let top = dir.join("wt");
        fs::create_dir_all(top.join("sub")).expect("mkdir");
        let top = fs::canonicalize(&top).expect("canonical");
        let marker = InstallMarker {
            record: crate::turn::lease_record("peer@install-1".into()),
            top: top.clone(),
            until_ms: now_ms() + MARKER_TTL_MS,
        };
        let held = mark_installing(&dir, &marker).expect("mark");
        let e = not_installing(&dir, &top.join("sub")).expect_err("installing");
        assert!(crate::turn::install_holds(&e), "{e:?}");
        assert!(
            e.hint.as_deref().is_some_and(|h| h.contains(".installing")),
            "{e:?}"
        );
        assert!(not_installing(&dir, &dir.join("elsewhere")).is_ok());
        // Another sweep leaves a live one alone.
        sweep_markers(&dir);
        assert!(held.path.exists());
        drop(held);
        assert!(not_installing(&dir, &top).is_ok());
        assert!(markers(&dir).is_empty(), "removed when its install ends");
        // Left by an install that's gone (no lock), with a live-looking
        // record from a host name that changed since: dead, and swept.
        for until_ms in [now_ms() + MARKER_TTL_MS, 0] {
            let stale = InstallMarker {
                record: LeaseRecord {
                    host: "old-name.local".into(),
                    ..marker.record.clone()
                },
                until_ms,
                ..marker.clone()
            };
            let path = dir.join("install-left.installing");
            fs::write(&path, serde_json::to_vec(&stale).expect("j")).expect("w");
            assert!(not_installing(&dir, &top).is_ok());
            sweep_markers(&dir);
            assert!(!path.exists());
        }
        // A locked one past its deadline counts for nothing either.
        let late = mark_installing(
            &dir,
            &InstallMarker {
                until_ms: 1,
                ..marker.clone()
            },
        )
        .expect("mark");
        assert!(not_installing(&dir, &top).is_ok());
        drop(late);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dead_marker_stays_dead_while_another_tester_looks_and_old_temporaries_go() {
        // Review of 13b3e6e: testing by taking the lock exclusively made a
        // second tester (or a sweep) look like the install.
        let dir = std::env::temp_dir().join(format!(
            "mdkg-marker-tester-{}-{}",
            std::process::id(),
            uuid::Uuid::now_v7().simple()
        ));
        let top = dir.join("wt");
        fs::create_dir_all(&top).expect("mkdir");
        let top = fs::canonicalize(&top).expect("canonical");
        let marker = InstallMarker {
            record: crate::turn::lease_record("peer@install-1".into()),
            top: top.clone(),
            until_ms: now_ms() + MARKER_TTL_MS,
        };
        let path = dir.join("install-left.installing");
        fs::write(&path, serde_json::to_vec(&marker).expect("j")).expect("w");
        let other = fs::File::open(&path).expect("open");
        other.lock_shared().expect("another tester");
        assert!(not_installing(&dir, &top).is_ok());
        drop(other);
        // A temporary file half made long ago goes; a fresh one stays.
        let (old, fresh) = (dir.join(".install-old.tmp"), dir.join(".install-new.tmp"));
        for f in [&old, &fresh] {
            fs::write(f, "{}").expect("w");
        }
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&old)
            .and_then(|f| f.set_modified(long_ago))
            .expect("mtime");
        sweep_markers(&dir);
        assert!(!old.exists() && fresh.exists() && !path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_holder_ps_cant_be_asked_about_is_never_gone() {
        // A recorded start time must remain protected when inspection fails.
        // This assertion runs even when the sandbox denies every ps call;
        // the `kill(pid, 0)` fallback can't ask about a pid past i32 either.
        let mut r = crate::turn::lease_record("launcher@run-x".into());
        r.started = "Thu Jan  1 00:00:00 1970".into();
        r.pid = u32::MAX;
        assert!(!mdkg_session::host::holder_gone(&r));
    }

    #[test]
    fn a_known_holder_is_live_until_it_exits() {
        // Probe the OS directly so a production metadata regression still fails.
        let available = ["/bin/ps", "/usr/bin/ps"]
            .into_iter()
            .find(|path| std::path::Path::new(path).is_file())
            .and_then(|ps| {
                std::process::Command::new(ps)
                    .args(["-o", "lstart=", "-p", &std::process::id().to_string()])
                    .output()
                    .ok()
            })
            .is_some_and(|out| {
                out.status.success() && out.stdout.iter().any(|b| !b.is_ascii_whitespace())
            });
        if !available {
            std::io::Write::write_all(
                &mut std::io::stderr(),
                b"skipped: a_known_holder_is_live_until_it_exits: process metadata (ps lstart) unavailable\n",
            ).expect("skip reason");
            return;
        }
        let mut r = crate::turn::lease_record("launcher@run-x".into());
        assert!(
            !mdkg_session::host::holder_gone(&r),
            "this process is alive"
        );
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("true");
        child.wait().expect("wait");
        r.pid = child.id();
        assert!(mdkg_session::host::holder_gone(&r));
    }

    fn flags(h: Option<Harness>, r: Option<Role>) -> SpecFlags {
        SpecFlags {
            harness: h,
            role: r,
            ..SpecFlags::default()
        }
    }

    #[test]
    fn a_new_agent_needs_a_harness_and_a_role() {
        let e = resolve(
            "a",
            None,
            flags(Some(Harness::Claude), None),
            Path::new("/w"),
        )
        .expect_err("needs a role");
        assert_eq!(e.code, CODE_UNKNOWN_AGENT);
        let s = resolve(
            "a",
            None,
            flags(Some(Harness::Codex), Some(Role::Reviewer)),
            Path::new("/w"),
        )
        .expect("created");
        assert_eq!(s.spec.cwd, PathBuf::from("/w"));
        assert_eq!(s.session, None);
    }

    #[test]
    fn switching_harness_or_role_drops_the_session() {
        let mut s = resolve(
            "a",
            None,
            flags(Some(Harness::Claude), Some(Role::Worker)),
            Path::new("/w"),
        )
        .expect("created");
        s.session = Some("x".into());
        let same = resolve(
            "a",
            Some(s.clone()),
            flags(Some(Harness::Claude), Some(Role::Worker)),
            Path::new("/"),
        )
        .expect("kept");
        assert_eq!(same.session.as_deref(), Some("x"));
        let role = resolve(
            "a",
            Some(s.clone()),
            flags(None, Some(Role::Reviewer)),
            Path::new("/"),
        )
        .expect("changed");
        assert_eq!((role.spec.role, role.session), (Role::Reviewer, None));
        let other = resolve(
            "a",
            Some(s),
            flags(Some(Harness::Codex), None),
            Path::new("/"),
        )
        .expect("switched");
        assert_eq!(other.session, None);
    }

    #[test]
    fn passing_a_folder_drops_the_pin_and_no_flags_keep_it() {
        let mut st = resolve(
            "w",
            None,
            flags(Some(Harness::Claude), Some(Role::Worker)),
            Path::new("/a"),
        )
        .expect("new");
        st.spec.pinned = Some(Pinned {
            top: "/a".into(),
            git_dir: "/r/.git/worktrees/a".into(),
        });
        let kept =
            resolve("w", Some(st.clone()), SpecFlags::default(), Path::new("/a")).expect("kept");
        assert!(kept.spec.pinned.is_some());
        let moved = SpecFlags {
            cwd: Some("/a".into()),
            ..SpecFlags::default()
        };
        let moved = resolve("w", Some(st), moved, Path::new("/a")).expect("moved");
        assert_eq!(moved.spec.pinned, None);
    }

    #[test]
    fn a_new_folder_drops_the_session_and_an_old_refusal() {
        let mut st = resolve(
            "w",
            None,
            flags(Some(Harness::Claude), Some(Role::Worker)),
            Path::new("/a"),
        )
        .expect("new");
        st.session = Some("s-1".into());
        st.commit_refused = Some("a .env changed".into());
        let same = SpecFlags {
            cwd: Some("/a".into()),
            ..SpecFlags::default()
        };
        let kept = resolve("w", Some(st.clone()), same, Path::new("/a")).expect("same");
        assert_eq!(kept.session.as_deref(), Some("s-1"));
        let moved = SpecFlags {
            cwd: Some("/b".into()),
            ..SpecFlags::default()
        };
        let moved = resolve("w", Some(st), moved, Path::new("/a")).expect("moved");
        assert_eq!((moved.session, moved.commit_refused), (None, None));
    }

    #[test]
    fn every_harness_takes_every_role() {
        for h in [Harness::Claude, Harness::Codex, Harness::OpenCode] {
            for r in [Role::Worker, Role::Reviewer] {
                resolve("a", None, flags(Some(h), Some(r)), Path::new("/w")).expect("runs");
            }
        }
    }

    #[test]
    fn state_round_trips_through_its_file() {
        let dir = std::env::temp_dir().join(format!("mdkg-run-state-{}", uuid::Uuid::now_v7()));
        let s = resolve(
            "codex:pr1",
            None,
            flags(Some(Harness::Codex), Some(Role::Reviewer)),
            Path::new("/w"),
        )
        .expect("created");
        save(&dir, &s).expect("saved");
        assert!(state_path(&dir, "codex:pr1").ends_with("codex%3Apr1.json"));
        let load = mdkg_session::state::load::<AgentState>;
        assert_eq!(load(&dir, "codex:pr1").expect("read"), Some(s));
        assert_eq!(load(&dir, "missing").expect("read"), None);
        let _ = fs::remove_dir_all(dir);
    }
}
