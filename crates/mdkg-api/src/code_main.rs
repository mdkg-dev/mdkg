//! `main.observe` and `main.contains`: which commits and `Task:` ids the
//! code base ref has, from the store's projection of it
//! ([`mdkg_coord_sqlite::code_main`]), with no git process. `main.wave`:
//! a coordinator's receipt for a wave main took
//! ([`mdkg_coord_sqlite::wave_receipt`]), the close gate's evidence for the
//! wave's own commits. `main.receipt`: that receipt read back by its wave's
//! name, one key lookup on a read-only store open, writing nothing.
//!
//! - The ref is the repository's code base: `mdkg.mainRef`, else `main`,
//!   in graph-ref mode too ([`mdkg_git::code_main_ref`]); one that names
//!   no commit is refused (`main.no_ref`).
//! - `main.observe` records where the ref is now. Its first run, and one
//!   after the ref was rewritten, walk the ref's whole history; any other
//!   run walks only what it added.
//! - `main.contains` answers from the projection after recording a
//!   fast-forward itself, and applying records another writer appended
//!   without its rows. It never walks a whole history: never observed,
//!   rewritten since, or built by an older version of the projection
//!   ([`mdkg_coord_sqlite::projection`]), it refuses (`main.unobserved`)
//!   and names the explicit `main observe`, which rebuilds it and records
//!   that. A read that can't write answers from the last observation and
//!   says so (`main.stale`, with the records it's behind in `stale_by`).
//! - A projection a newer build maintains is neither read nor written
//!   (`projection.newer`).

use mdkg_coord_sqlite::code_main::{MainChange, MainObserved};
use mdkg_coord_sqlite::projection::{Rebuilt, Standing};
use mdkg_coord_sqlite::wave_receipt::{Receipt, WavePlan, WaveWrite, plan_wave_receipt};
use mdkg_coord_sqlite::{Store, git, ledger::NodeLink};
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::{GraphRef as _, Report};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use std::time::Duration;

use crate::Call;
use crate::entries::entry_failure;
use crate::entries::env::RepoEnv;
use crate::leases::repo::Repo;
use crate::store::{git_error, store_error};

/// `main observe`'s request: it takes no arguments.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ObserveRequest {}

/// What an observation did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    /// The ref is where it was last recorded: nothing written.
    Unchanged,
    /// Recorded `main.advanced`: a fast-forward, or the first observation.
    Advanced,
    /// Recorded `main.rewritten`: the old tip isn't in the new one's
    /// history, so the projection was built again from the new tip.
    Rewritten,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ObserveData {
    /// The code base ref observed, a full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    pub change: Change,
    /// The tip recorded before; absent on a first observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// The ref's commit now.
    pub tip: String,
    /// The commits and distinct `Task:` ids the record added.
    pub commits: u64,
    pub tasks: u64,
    /// The record's log seq; absent when nothing was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Records another writer appended without the projection's rows,
    /// applied first.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub caught_up: u64,
    /// The rebuild made first, when an older version of the projection
    /// (or none) built the store's rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebuilt: Option<RebuiltData>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A projection rebuild, as its `projection.rebuilt` record has it.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct RebuiltData {
    /// The version it replaced; absent when no version had built it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_version: Option<u32>,
    pub version: u32,
    /// The records it was built from, and the commit rows it holds.
    pub records: u64,
    pub rows: u64,
    /// How long it took, and its budget (`MDKG_PROJECTION_REBUILD_MS`).
    pub ms: u64,
    pub budget_ms: u64,
    /// The `projection.rebuilt` record's log seq.
    pub seq: u64,
}

impl From<Rebuilt> for RebuiltData {
    fn from(r: Rebuilt) -> Self {
        Self {
            from_version: r.from_version,
            version: r.version,
            records: r.records,
            rows: r.rows,
            ms: r.ms,
            budget_ms: r.budget_ms,
            seq: r.seq,
        }
    }
}

/// `main contains`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainsRequest {
    /// Full commit ids to look up.
    #[serde(default, deserialize_with = "crate::records::comma_list")]
    pub commit: Vec<String>,
    /// Node ids (`task-<uuid>`) to look up in `Task:` trailers.
    #[serde(default, deserialize_with = "crate::records::comma_list")]
    pub task: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct CommitAnswer {
    /// The commit as asked, lowercase.
    pub commit: String,
    /// Whether the observed history has it.
    pub contained: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct TaskAnswer {
    /// The node id as asked.
    pub task: String,
    /// Whether a `Task:` trailer of a commit in the observed history names
    /// it.
    pub contained: bool,
    /// Those commits, oldest observation first.
    pub commits: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ContainsData {
    /// The code base ref, a full ref name.
    #[serde(rename = "ref")]
    pub ref_name: String,
    /// The tip the answers come from, and the seq of its record.
    pub observed_tip: String,
    pub observed_seq: u64,
    /// The ref's commit now.
    pub tip: String,
    /// The ref moved past the observed tip, or records came that the
    /// projection hasn't applied, and this read couldn't record them:
    /// newer commits may read as not contained.
    pub stale: bool,
    /// How many code main records this read couldn't apply (0 when the
    /// projection holds them all).
    pub stale_by: u64,
    pub commits: Vec<CommitAnswer>,
    pub tasks: Vec<TaskAnswer>,
}

/// The code base ref: `mdkg.mainRef`, else `main`.
fn code_ref(call: &Call) -> Result<String, GraphError> {
    mdkg_git::code_main_ref(call.top()).map_err(git_error)
}

fn no_commit(ref_name: &str) -> GraphError {
    GraphError::not_found(
        Code::MainNoRef,
        format!("the code base ref {ref_name} names no commit"),
    )
    .with_hint("create it, or name the code base with `git config mdkg.mainRef <branch>`")
}

/// Why the projection can't answer until `main observe` runs.
enum Unobserved {
    Never,
    Rewritten,
    Rebuild(Option<u32>),
}

fn unobserved(ref_name: &str, why: Unobserved) -> GraphError {
    let (why, hint) = match why {
        Unobserved::Never => (
            format!("code main ({ref_name}) hasn't been observed yet"),
            format!("`{BIN} main observe` records it from the ref's whole history"),
        ),
        Unobserved::Rewritten => (
            format!("{ref_name} was rewritten since code main was last observed"),
            format!("`{BIN} main observe` records it from the ref's whole history"),
        ),
        Unobserved::Rebuild(from) => (
            match from {
                Some(v) => format!(
                    "code main's projection was built by version {v}; this build's is {}",
                    mdkg_coord_sqlite::code_main::PROJECTION.version
                ),
                None => "code main was observed by a build without projections".to_string(),
            },
            format!("`{BIN} main observe` rebuilds it from its records and records the rebuild"),
        ),
    };
    GraphError::not_found(Code::MainUnobserved, why).with_hint(hint)
}

fn newer(version: u32) -> GraphError {
    GraphError::failure(
        Code::ProjectionNewer,
        format!(
            "a newer build maintains code main's projection (version {version}; this build's \
             is {})",
            mdkg_coord_sqlite::code_main::PROJECTION.version
        ),
    )
    .with_hint("run the newer mdkg build")
}

fn over_budget(rebuilt: &RebuiltData) -> Option<Diagnostic> {
    (rebuilt.ms > rebuilt.budget_ms).then(|| {
        Diagnostic::warning(
            Code::ProjectionOverBudget,
            format!(
                "rebuilding code main's projection took {} ms, over its {} ms budget \
                 (MDKG_PROJECTION_REBUILD_MS); it was kept",
                rebuilt.ms, rebuilt.budget_ms
            ),
        )
    })
}

/// The rebuild budget the caller's `MDKG_PROJECTION_REBUILD_MS` names
/// (the interface reads it; the kernel reads no environment).
fn budget(call: &Call) -> Duration {
    mdkg_coord_sqlite::projection::rebuild_budget(call.env().projection_rebuild_ms.as_deref())
}

fn actor(call: &Call) -> &str {
    call.actor().unwrap_or(mdkg_coord_sqlite::log::SYSTEM_ACTOR)
}

/// `main.observe`: records where the code base ref is now, walking its
/// whole history when it was never observed or was rewritten.
pub(crate) fn observe(call: &Call, _req: &ObserveRequest) -> Report<ObserveData> {
    let mut warnings = Vec::new();
    let ran = (|| {
        let ref_name = code_ref(call)?;
        let common = git::common_dir(call.top()).map_err(git_error)?;
        let mut store = writable_store(call)?;
        let observed = store
            .observe_code_main(&common, &ref_name, actor(call), true, budget(call))
            .map_err(store_error)?;
        let change = match observed.change {
            MainChange::Unchanged => Change::Unchanged,
            MainChange::Advanced => Change::Advanced,
            MainChange::Rewritten => Change::Rewritten,
            MainChange::NoRef => return Err(no_commit(&ref_name)),
            MainChange::Newer { version } => return Err(newer(version)),
            MainChange::Unobserved
            | MainChange::RewritePending
            | MainChange::RebuildPending { .. } => {
                return Err(GraphError::failure(
                    Code::MainUnobserved,
                    "the whole walk was asked for, yet nothing was recorded",
                ));
            }
        };
        let rebuilt = observed.rebuilt.map(RebuiltData::from);
        warnings.extend(rebuilt.as_ref().and_then(over_budget));
        Ok(ObserveData {
            ref_name,
            change,
            from: observed.from,
            tip: observed.tip.unwrap_or_default(),
            commits: observed.commits,
            tasks: observed.tasks,
            seq: observed.seq,
            caught_up: observed.caught_up,
            rebuilt,
        })
    })();
    let mut report = ran.map_or_else(crate::op::failed, Report::ok);
    report.diagnostics.extend(warnings);
    report
}

fn writable_store(call: &Call) -> Result<Store, GraphError> {
    call.graph()?.open_store()?.ok_or_else(|| {
        crate::kernel::store_error(mdkg_coord_sqlite::StoreError::WritesForbidden, call.root())
    })
}

/// A full commit id, lowercased; refused otherwise.
fn full_commit(given: &str) -> Result<String, GraphError> {
    let commit = given.trim().to_ascii_lowercase();
    if matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(commit)
    } else {
        Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "--commit takes a full commit id (40 or 64 hex digits)",
        )
        .with_hint("resolve a short id first, such as with `git rev-parse <id>`"))
    }
}

/// Where the projection stands for a read: the observation to answer
/// from, whether the ref moved past it unrecorded, and how many records
/// the projection is behind unapplied. The ref and the projection are read
/// first with no lock; only a fast-forward to record, or records to apply,
/// take the store's write lock (a writable store), so a read of an unmoved
/// main never waits on writers.
fn caught_up(
    store: &mut Store,
    writable: bool,
    common: &std::path::Path,
    ref_name: &str,
    actor: &str,
) -> Result<(MainObserved, bool, u64), GraphError> {
    let before = store
        .code_main_lookup(ref_name, &[], &[])
        .map_err(store_error)?;
    let behind = match before.standing {
        Standing::Newer { version } => return Err(newer(version)),
        Standing::Rebuild { from } => return Err(unobserved(ref_name, Unobserved::Rebuild(from))),
        Standing::Behind { by, .. } => by,
        Standing::Current { .. } | Standing::Fresh => 0,
    };
    let recorded = before.observed.map(|(tip, _)| tip);
    let advance = mdkg_git::history::ref_advance(common, ref_name, recorded.as_deref(), false)
        .map_err(git_error)?
        .ok_or_else(|| {
            git_error(std::io::Error::other(format!(
                "{ref_name}'s history can't be read in-process here"
            )))
        })?;
    let change = match (&advance.tip, &recorded) {
        (None, _) => MainChange::NoRef,
        (Some(_), None) => MainChange::Unobserved,
        (Some(_), Some(_)) if advance.rewritten => MainChange::RewritePending,
        (Some(_), Some(_)) => MainChange::Unchanged,
    };
    let moved = change == MainChange::Unchanged && advance.tip != recorded;
    if (moved || behind > 0) && writable {
        // Recorded under the write lock, which reads the ref and the
        // projection again: a writer that got there first leaves nothing
        // to record or apply.
        let observed = store
            // No whole walk, so never a rebuild, and no budget to give.
            .observe_code_main(common, ref_name, actor, false, Duration::ZERO)
            .map_err(store_error)?;
        return Ok((observed, false, 0));
    }
    Ok((
        MainObserved {
            change,
            from: recorded,
            tip: advance.tip,
            commits: 0,
            tasks: 0,
            seq: None,
            caught_up: 0,
            rebuilt: None,
        },
        moved,
        behind,
    ))
}

/// `main.contains`: for each commit and node asked about, whether code
/// main has it, from the projection, after recording a fast-forward.
pub(crate) fn contains(call: &Call, req: &ContainsRequest) -> Report<ContainsData> {
    let mut warnings = Vec::new();
    let ran = (|| {
        let commits = req
            .commit
            .iter()
            .map(|c| full_commit(c))
            .collect::<Result<Vec<_>, _>>()?;
        let tasks = req
            .task
            .iter()
            .map(|t| {
                NodeLink::of(t.trim()).map_err(|_| {
                    GraphError::usage(
                        Code::UsageInvalidArguments,
                        "--task takes a node id with a UUID (task-<uuid>)",
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let ref_name = code_ref(call)?;
        let common = git::common_dir(call.top()).map_err(git_error)?;
        let uuids: Vec<String> = tasks.iter().map(|t| t.uuid.to_ascii_lowercase()).collect();
        let missing = || unobserved(&ref_name, Unobserved::Never);
        let lookup = |store: &Store| {
            store
                .code_main_lookup(&ref_name, &commits, &uuids)
                .map_err(store_error)
        };
        let snapshot = call
            .with_read_only_store(|store| {
                let state = caught_up(store, false, &common, &ref_name, actor(call))?;
                let (observed, moved, behind) = &state;
                if observed.change == MainChange::Unchanged
                    && (*moved || *behind > 0)
                    && !call.read_only()
                {
                    return Ok(None);
                }
                Ok(Some((state, lookup(store)?)))
            })?
            .ok_or_else(missing)?;
        let ((observed, moved, stale_by), found) = match snapshot {
            Some(answer) => answer,
            None => {
                // Recheck the ref and projection after releasing the snapshot.
                let (store, writable) = call.graph()?.open_store_or_read_only()?;
                let mut store = store.ok_or_else(missing)?;
                let state = caught_up(&mut store, writable, &common, &ref_name, actor(call))?;
                (state, lookup(&store)?)
            }
        };
        match observed.change {
            MainChange::NoRef => return Err(no_commit(&ref_name)),
            MainChange::Unobserved => return Err(unobserved(&ref_name, Unobserved::Never)),
            MainChange::RewritePending => {
                return Err(unobserved(&ref_name, Unobserved::Rewritten));
            }
            // Between the read and the write lock, another build moved it.
            MainChange::RebuildPending { from } => {
                return Err(unobserved(&ref_name, Unobserved::Rebuild(from)));
            }
            MainChange::Newer { version } => return Err(newer(version)),
            MainChange::Unchanged | MainChange::Advanced | MainChange::Rewritten => {}
        }
        let (observed_tip, observed_seq) = found
            .observed
            .ok_or_else(|| unobserved(&ref_name, Unobserved::Never))?;
        if moved || stale_by > 0 {
            warnings.push(crate::store::read_only_notice(
                "recording code main's advance",
            ));
        }
        if moved {
            warnings.push(Diagnostic::warning(
                Code::MainStale,
                format!(
                    "{ref_name} moved past the observed tip {observed_tip}: commits after it \
                     read as not contained"
                ),
            ));
        }
        if stale_by > 0 {
            warnings.push(Diagnostic::warning(
                Code::MainStale,
                format!(
                    "code main's projection is {stale_by} record(s) behind the log: commits \
                     they added may read as not contained"
                ),
            ));
        }
        Ok(ContainsData {
            ref_name,
            tip: observed.tip.unwrap_or_default(),
            stale: moved || stale_by > 0,
            stale_by,
            commits: commits
                .into_iter()
                .zip(found.commits)
                .map(|(commit, contained)| CommitAnswer { commit, contained })
                .collect(),
            tasks: tasks
                .into_iter()
                .zip(found.tasks)
                .map(|(task, commits)| TaskAnswer {
                    task: task.id,
                    contained: !commits.is_empty(),
                    commits,
                })
                .collect(),
            observed_tip,
            observed_seq,
        })
    })();
    let mut report = ran.map_or_else(crate::op::failed, Report::ok);
    report.diagnostics.extend(warnings);
    report
}

/// `main wave`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaveRequest {
    /// The wave's name, as its branch (`integrate/wave-<name>`) and its
    /// commits' `Wave:` and `Wave-fix:` lines name it.
    pub wave: String,
    /// The main commit the wave started from.
    pub base: String,
    /// The head main took from the wave.
    pub head: String,
    /// Commits in `base..head` off the wave head's first-parent line that
    /// the wave made (a fix on a lane branch).
    #[serde(default, deserialize_with = "crate::records::comma_list")]
    pub commit: Vec<String>,
    /// Check admission and the proposed receipt without writing it.
    #[serde(default, deserialize_with = "crate::op::switch")]
    pub dry_run: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct WaveData {
    pub wave: String,
    /// The main commit the wave started from, full.
    pub base: String,
    /// The head main took from the wave, full.
    pub head: String,
    /// The commits off the head's first-parent line the receipt lists.
    pub commits: Vec<String>,
    /// Who recorded the receipt, or would record it in a dry run.
    pub actor: String,
    /// The log sequence, absent for a proposed new or updated receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// Whether a receipt was (or would be) created or updated.
    pub changed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
}

/// `main.wave`: records a wave's receipt, as a coordinator (a person
/// outside a turn, or an agent others report to, outside a turn): the
/// wave's base and the head main took. The close gate covers a commit
/// naming a wave (`Wave-fix:`, `Wave:`, or wave.sh's `... into|for
/// integrate/<wave>`) only when its receipt holds it: on the head's
/// first-parent line after the base, or listed (`--commit`). Recording it
/// again with the same range adds commits; another range is refused.
pub(crate) fn wave(call: &Call, req: &WaveRequest) -> Report<WaveData> {
    let mut warnings = Vec::new();
    let ran = (|| {
        let repo = Repo::of_call(call)?;
        let actor = repo.actor(call.actor().map(str::to_owned));
        // The env classes the actor from its committed definitions and turn state.
        let class = if crate::actor::is_person(&actor) {
            mdkg_coord_sqlite::entries::Class::Person
        } else {
            mdkg_coord_sqlite::entries::Class::Other
        };
        let write = WaveWrite {
            wave: req.wave.trim(),
            base: req.base.trim(),
            head: req.head.trim(),
            commits: &req.commit,
            actor: &actor,
            class,
        };
        let open = || writable_store(call);
        let inputs = crate::entries::ops::inputs(call, &open);
        if req.dry_run {
            let env = RepoEnv::preview(&repo, &inputs)?;
            let plan = call.with_read_only_store(|store| {
                plan_wave_receipt(Some(store), &write, &env).map_err(entry_failure)
            })?;
            let plan = match plan {
                Some(plan) => plan,
                None => plan_wave_receipt(None, &write, &env).map_err(entry_failure)?,
            };
            return match plan {
                WavePlan::Unchanged(receipt) => Ok(wave_data(receipt, false, true)),
                WavePlan::Write {
                    base,
                    head,
                    commits,
                } => Ok(WaveData {
                    wave: write.wave.to_string(),
                    base,
                    head,
                    commits,
                    actor,
                    seq: None,
                    changed: true,
                    dry_run: true,
                }),
            };
        }
        let mut store = writable_store(call)?;
        warnings.extend(crate::store::upgrade_notices(&store));
        let env = RepoEnv::new(&repo, &inputs)?;
        let recorded = store
            .record_wave_receipt(&write, &env)
            .map_err(entry_failure)?;
        Ok(wave_data(recorded.receipt, recorded.changed, false))
    })();
    let mut report = ran.map_or_else(crate::op::failed, Report::ok);
    report.diagnostics.extend(warnings);
    report
}

fn wave_data(receipt: Receipt, changed: bool, dry_run: bool) -> WaveData {
    WaveData {
        wave: receipt.wave,
        base: receipt.base,
        head: receipt.head,
        commits: receipt.commits,
        actor: receipt.actor,
        seq: Some(receipt.seq),
        changed,
        dry_run,
    }
}

/// `main receipt`'s request: the CLI's argument, by its name.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReceiptRequest {
    /// The wave's name, exactly as its receipt was recorded (`main wave`).
    pub wave: String,
}

/// A recorded wave receipt, as `main wave` left it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct WaveReceipt {
    /// The main commit the wave started from, full.
    pub base: String,
    /// The head main took from the wave, full.
    pub head: String,
    /// The commits off the head's first-parent line the receipt lists.
    pub commits: Vec<String>,
    /// Who recorded the receipt as it stands, that record's log seq, and
    /// when it was made (RFC 3339, UTC).
    pub actor: String,
    pub seq: u64,
    pub recorded_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ReceiptData {
    /// The wave asked about.
    pub wave: String,
    /// Whether a receipt is recorded under exactly this name.
    pub recorded: bool,
    /// The receipt; absent when none is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<WaveReceipt>,
}

/// `main.receipt`: the receipt recorded for wave `wave`, or that none is,
/// read by its key on a read-only store open (the snapshot preflight's,
/// when it just opened this store), so it writes nothing and runs under
/// `--read-only`. No store yet reads as not recorded.
pub(crate) fn receipt(call: &Call, req: &ReceiptRequest) -> Report<ReceiptData> {
    let ran = (|| {
        let wave = req.wave.trim();
        if !mdkg_coord_sqlite::wave_receipt::is_wave_name(wave) {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "wave: one word of letters, digits, `.`, `_` and `-`, at most 100 bytes",
            ));
        }
        let found = call
            .with_read_only_store(|store| store.wave_receipt(wave).map_err(entry_failure))?
            .flatten();
        Ok(ReceiptData {
            wave: wave.to_string(),
            recorded: found.is_some(),
            receipt: found.map(|r| WaveReceipt {
                base: r.base,
                head: r.head,
                commits: r.commits,
                actor: r.actor,
                seq: r.seq,
                recorded_at: r.recorded_at,
            }),
        })
    })();
    ran.map_or_else(crate::op::failed, Report::ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A folder removed when the test ends.
    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// The budget, end to end: one `main.contains` call through the
    /// operation's function (the ref read, the request, the projection's
    /// standing, 10,000 commit and 10 node lookups against 10,000 rows,
    /// and the answer built), with no git start.
    #[test]
    fn ten_thousand_lookups_through_the_operation_fit_the_budget() {
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!(
            "mdkg-api-code-main-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join(".mdkg")).expect("dir");
        let scratch = Scratch(std::fs::canonicalize(&dir).expect("canonical"));
        let root = scratch.0.clone();
        std::fs::write(root.join(".mdkg/config.json"), "{}\n").expect("config");
        crate::test_git::init(&root, "main");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let kernel = crate::Kernel::new(crate::Options::default());
        let graph = kernel
            .open(&root, crate::OpenOptions::default())
            .expect("graph");
        let call = graph
            .call(crate::Caller {
                actor: Some("tester".into()),
                ..crate::Caller::this_process()
            })
            .expect("call");
        let observed = call.run_as::<_, ObserveData>("main.observe", ObserveRequest {});
        assert!(observed.data.is_some(), "{:?}", observed.diagnostics);
        let commits: Vec<String> = (0..10_000u32).map(|i| format!("{i:040x}")).collect();
        let uuids: Vec<String> = (0..1_000u32)
            .map(|i| format!("01920000-0000-7000-8000-{i:012x}"))
            .collect();
        let path = root.join(".git/mdkg/coord.sqlite");
        {
            let mut db = rusqlite::Connection::open(&path).expect("store");
            let tx = db.transaction().expect("tx");
            tx.execute_batch(
                "CREATE TABLE calibration_commits (
                    ref_name TEXT NOT NULL,
                    commit_id TEXT NOT NULL,
                    sample INTEGER NOT NULL,
                    PRIMARY KEY (ref_name, commit_id)
                ) WITHOUT ROWID;",
            )
            .expect("calibration table");
            for (i, c) in commits.iter().enumerate() {
                tx.execute(
                    "INSERT INTO main_commits (ref_name, commit_id, added_seq) \
                     VALUES ('refs/heads/main', ?1, 1)",
                    [c],
                )
                .expect("commit row");
                tx.execute(
                    "INSERT INTO main_tasks (ref_name, task_uuid, commit_id, added_seq) \
                     VALUES ('refs/heads/main', ?1, ?2, 1)",
                    [&uuids[i % uuids.len()], c],
                )
                .expect("task row");
                tx.execute(
                    "INSERT INTO calibration_commits VALUES ('refs/heads/main', ?1, 1)",
                    [c],
                )
                .expect("calibration row");
            }
            tx.commit().expect("commit");
        }
        let req = ContainsRequest {
            commit: commits,
            task: uuids[..10].iter().map(|u| format!("task-{u}")).collect(),
        };
        let calibration = || {
            let started = Instant::now();
            let (store, writable) = call
                .graph()
                .expect("graph")
                .open_store_or_read_only()
                .expect("calibration durable open");
            assert!(writable);
            let mut store = store.expect("calibration store");
            let complete = store
                .check_alone(&mut |tx| {
                    let mut seek = tx.prepare(
                        "SELECT sample FROM calibration_commits
                         WHERE ref_name = 'refs/heads/main' AND commit_id = ?1",
                    )?;
                    let mut total = 0i64;
                    for commit in &req.commit {
                        total += seek.query_row([commit], |row| row.get::<_, i64>(0))?;
                    }
                    Ok(total == 10_000)
                })
                .expect("calibration immediate transaction");
            drop(store);
            let elapsed = started.elapsed();
            assert!(complete, "calibration did not read all 10,000 rows");
            elapsed
        };

        let spawned = mdkg_git::children::spawned_here();
        let mut before = calibration();
        let mut runs: [_; 15] = std::array::from_fn(|_| {
            let req = req.clone();
            let started = Instant::now();
            let found = call.run_as::<_, ContainsData>("main.contains", req);
            let operation = started.elapsed();
            let after = calibration();
            let reference = (before + after) / 2;
            before = after;
            let data = found.data.as_ref().expect("answered");
            assert_eq!(data.commits.len(), 10_000);
            assert_eq!(data.tasks.len(), 10);
            assert!(data.commits.iter().all(|c| c.contained));
            assert!(data.tasks.iter().all(|t| t.commits.len() == 10));
            (operation.div_duration_f64(reference), operation, reference)
        });
        assert_eq!(mdkg_git::children::spawned_here(), spawned);
        runs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (median, operation, reference) = runs[runs.len() / 2];
        eprintln!(
            "main.contains: {} ratios, median {median:.3} ({operation:?} / {reference:?}), \
             range {:.3} to {:.3}",
            runs.len(),
            runs[0].0,
            runs[runs.len() - 1].0
        );
        // Divide each call by the mean of the durable scratch lookups on
        // either side. On macOS, 20 runs including load gave medians of
        // 0.988 to 1.330, with follow-up measurements of 1.214 to 1.411.
        // The 1.60 limit clears both bands and stays below twice 0.988 (1.976).
        // Linux A/B measurements gave similar ratios across revisions.
        // In 26 quiet runs with a SQLite reference under 9.6 ms, medians were
        // 1.584 to 1.709. In 34 loaded runs they were 1.073 to 1.777. The 2.10
        // limit gives 18% headroom above 1.777 and stays below twice even the
        // loaded minimum (2.146).
        let limit = if cfg!(target_os = "linux") {
            2.10
        } else {
            1.60
        };
        assert!(median < limit, "median ratio {median:.3} >= {limit}");
    }
}
