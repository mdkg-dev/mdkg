//! Changesets: `sync` stacks a worktree on the unmerged versions it lacks,
//! and `abandon` drops a changeset whose branch won't merge, with the work
//! built on it. One implementation for every interface (`changeset.sync`,
//! `changeset.abandon`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use mdkg_coord::{ChangesetId, Command, Coordinator, Outcome, Settlement};
use mdkg_coord_sqlite::Store;
use mdkg_coord_sqlite::entries::reads::RoundHead;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::{GraphError, config};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::graph::{RefMode, git, graph_error, graph_info};
use super::inputs::Inputs;
use super::model::{FileRecord, missing_versions, refusal};
use super::repo::{Repo, refuse_ambiguous};
use crate::entries::entry_failure;
use crate::git_env::git_answer;
use crate::shown::shown;
use crate::store::{git_error, store_error};
use crate::{Call, GraphRef, Report};

/// `sync`'s request: the node id or folder path to sync (default: the
/// whole graph).
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SyncRequest {
    #[serde(deserialize_with = "text")]
    #[schemars(with = "String", skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct SyncData {
    /// Commits merged into this worktree's branch, in order.
    pub stacked: Vec<String>,
    /// Unmerged versions in the scope after syncing.
    pub files: Vec<FileRecord>,
    pub up_to_date: bool,
}

/// `abandon`'s request: one changeset (`cs-<n>`), or every open changeset
/// from `branch`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AbandonRequest {
    #[serde(deserialize_with = "text")]
    pub changeset: Option<String>,
    #[serde(deserialize_with = "text")]
    pub branch: Option<String>,
}

/// A text a request names only by giving it: absent is `None`, and a
/// present value must be a string. A `null` is refused rather than read as
/// absent, so `{"target": null}` can't widen a sync to the whole graph.
fn text<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Ok(Some(s)),
        other => Err(D::Error::custom(format!(
            "expected a string, not {}",
            crate::op::kind_of(&other)
        ))),
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AbandonData {
    /// Every changeset abandoned, including work built on it.
    pub abandoned: Vec<String>,
    /// Those abandoned because their commit contains abandoned work (a
    /// branch that synced on it), so merging them would bring it to main.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contained: Vec<String>,
    /// With `--branch`: the review rounds it closed because their heads
    /// were only on that branch (`<node>#V<n>`), so they hold no task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rounds: Vec<String>,
}

/// A read-only graph stacks and abandons nothing: both write the worktree
/// or the store, so they're refused before anything is read.
fn writable(call: &Call, name: &str) -> Result<(), GraphError> {
    if !call.read_only() {
        return Ok(());
    }
    Err(GraphError::usage(
        Code::StoreReadOnly,
        format!("{name} writes, and the graph is open read-only; nothing was written"),
    )
    .with_hint(format!("run {name} on a graph opened for writes")))
}

/// The repository the call names, once its config is one this build
/// reads: refused before anything is locked or opened, as the CLI refuses
/// it before any command runs (`config::check_version`).
fn checked_repo(root: &Path, inputs: &Inputs) -> Result<Repo, GraphError> {
    let repo = inputs.repo(root)?;
    config::check_version(&repo.root)?;
    Ok(repo)
}

/// The coordinator store, opened only now, after the request's checks:
/// the registry leaves the opening to these handlers
/// (`StoreOpening::Handler`), so a request they refuse opens, upgrades or
/// recovers no store. The open runs the kernel's own version checks under
/// the caller's upgrade policy.
fn opened_store(
    call: &Call,
    repo: &Repo,
    notices: &mut Vec<Diagnostic>,
) -> Result<Store, GraphError> {
    let store = call.graph()?.open_store()?.ok_or_else(|| {
        crate::kernel::store_error(mdkg_coord_sqlite::StoreError::WritesForbidden, call.root())
    })?;
    notices.extend(crate::store::upgrade_notices(&store));
    Ok(repo.configure_store(store))
}

/// The report of `run`, with the notices raised along the way, failed or
/// not.
fn reported<T>(
    call: &Call,
    run: impl FnOnce(&Inputs, &mut Vec<Diagnostic>) -> Result<Report<T>, GraphError>,
) -> Report<T> {
    let inputs = match Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(e) => return crate::op::failed(e),
    };
    let mut notices = Vec::new();
    let mut report = run(&inputs, &mut notices).unwrap_or_else(crate::op::failed);
    let mut diagnostics = notices;
    diagnostics.append(&mut report.diagnostics);
    report.diagnostics = diagnostics;
    report
}

/// Stacks this worktree on the unmerged versions in the target's scope
/// that it lacks.
pub(crate) fn sync(call: &Call, req: &SyncRequest) -> Report<SyncData> {
    if let Err(e) = writable(call, "sync") {
        return crate::op::failed(e);
    }
    reported(call, |inputs, notices| {
        sync_in(call, inputs, req.target.as_deref(), notices)
    })
}

fn sync_in(
    call: &Call,
    inputs: &Inputs,
    target: Option<&str>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<SyncData>, GraphError> {
    let repo = checked_repo(call.root(), inputs)?;
    // Stacking writes a graph checkout under the writers' lock: the CLI
    // holds it from before its first read; any other in-process caller
    // takes it here, in a checkout.
    let _writer = match repo.mode {
        None => mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
            .map_err(|e| e.into_graph_error())?,
        Some(_) => None,
    };
    let scope = match target {
        Some(t) => {
            refuse_ambiguous(&config::load(&repo.root)?, t)?;
            repo.resolve_handle_target(t, notices)?.scope
        }
        None => repo.graph_scope(),
    };
    let mut store = opened_store(call, &repo, notices)?;
    repo.observe(&mut store, inputs.clock.now_ms)?;
    // Ref mode: every reader reads the graph ref, which holds every
    // published version, so there's nothing to bring into a checkout (and
    // a code branch never takes graph commits).
    if repo.mode.is_some() {
        let mut report = Report::ok(SyncData {
            stacked: Vec::new(),
            files: Vec::new(),
            up_to_date: true,
        });
        report.diagnostics.push(graph_info(
            "graph.nothing_to_sync",
            "the graph ref holds every published version: nothing to bring in",
        ));
        return Ok(report);
    }
    let state = store.coordinator().map_err(store_error)?;
    let missing = missing_versions(&repo, &state, &scope)?;
    let needed: Vec<String> = state
        .settlement_queue()
        .into_iter()
        .filter(|c| c.state == Settlement::Sequenced)
        .filter_map(|c| c.source.as_ref().map(|s| s.commit.clone()))
        .filter(|commit| missing.iter().any(|f| f.commit.as_deref() == Some(commit)))
        .collect();
    let mut stacked: Vec<String> = Vec::new();
    for commit in needed {
        if !git::has_ref(&repo.top, &commit) {
            return Err(GraphError::conflict(
                Code::CoordSyncFailed,
                // Its branch is another actor's choice: `status` shows it
                // as data (`queue[].branch`), never here.
                format!("the version's commit {commit} is no longer in this repository"),
            )
            .with_hint(format!(
                "if its branch was dropped, abandon its work: `{BIN} status` lists the \
                 changeset and branch (`{BIN} abandon <changeset>`)"
            )));
        }
        if let Err(e) = git::stack_on(&repo.top, &commit) {
            return Err(sync_failure(&repo, &commit, &stacked, &e));
        }
        stacked.push(commit);
    }
    let files = missing_versions(&repo, &state, &scope)?;
    let diagnostics: Vec<Diagnostic> = files
        .iter()
        .map(|f| {
            Diagnostic::warning(Code::CoordSyncNeeded, "unmerged version is still missing")
                .at(f.path.clone(), None)
        })
        .collect();
    let mut report = Report::ok(SyncData {
        stacked,
        up_to_date: files.is_empty(),
        files,
    });
    report.diagnostics = diagnostics;
    Ok(report)
}

/// Why stacking on `commit` failed, and what to do: a merge left in progress
/// needs resolving or aborting; a merge that never started (local changes in
/// the way) left the worktree as it was.
fn sync_failure(repo: &Repo, commit: &str, stacked: &[String], e: &std::io::Error) -> GraphError {
    let before = if stacked.is_empty() {
        String::new()
    } else {
        format!(" (already stacked on {})", stacked.join(", "))
    };
    match git::merge_conflicts(&repo.top) {
        Ok(Some(paths)) => GraphError::conflict(
            Code::CoordSyncFailed,
            format!(
                "stacking on {commit} conflicted, and a merge is in progress{before}: {}",
                // Paths another branch named: escape them for display.
                if paths.is_empty() {
                    "-".into()
                } else {
                    shown(&paths.join(", "))
                }
            ),
        )
        .with_hint("resolve the conflicts and commit, or run `git merge --abort`; then sync again"),
        _ => GraphError::conflict(
            Code::CoordSyncFailed,
            format!("stacking on {commit} failed{before}: {e}"),
        )
        .with_hint("commit or stash local changes, then sync again"),
    }
}

/// For each open changeset's commit, the commits in its history that main
/// (the graph ref, in ref mode) doesn't have.
fn carried_by_open(
    repo: &Repo,
    state: &Coordinator,
) -> Result<BTreeMap<String, BTreeSet<String>>, GraphError> {
    let main = repo
        .mode
        .as_ref()
        .map_or_else(|| git::main_ref(&repo.top), |m| m.graph.name.clone());
    super::status::carried_by_open(repo, state, &main)
}

/// Open changesets whose commit carries one of `commits` that main doesn't
/// have yet (`carried`, from [`carried_by_open`]). Abandoned work that
/// reached main anyway is main's now, not a branch's to carry.
fn containing<'a>(
    carried: &BTreeMap<String, BTreeSet<String>>,
    state: &'a Coordinator,
    commits: &[String],
) -> Vec<&'a mdkg_coord::Changeset> {
    state
        .settlement_queue()
        .into_iter()
        .filter(|q| {
            q.source.as_ref().is_some_and(|s| {
                carried
                    .get(&s.commit)
                    .is_some_and(|only| commits.iter().any(|a| only.contains(a)))
            })
        })
        .collect()
}

/// Whether the graph ref holds a changeset: its commit is in the ref's
/// history, or every leaf it changes has its content there.
pub fn published(
    repo: &Repo,
    mode: &RefMode,
    c: &mdkg_coord::Changeset,
) -> Result<bool, GraphError> {
    if let Some(s) = &c.source
        && git::has_ref(&repo.top, &s.commit)
        && mdkg_git::history::is_ancestor_of(&repo.top, &s.commit, &mode.graph.name)
            .map_err(git_error)?
    {
        return Ok(true);
    }
    let seam = repo.graph_git();
    for (leaf, content) in &c.changes {
        let have = seam
            .leaves(&mode.graph.name, leaf.as_str())
            .map_err(git_error)?
            .remove(leaf);
        if have != *content {
            return Ok(false);
        }
    }
    Ok(!c.changes.is_empty())
}

fn parse_changeset(raw: &str) -> Result<ChangesetId, GraphError> {
    raw.strip_prefix("cs-")
        .and_then(|n| n.parse().ok())
        .map(ChangesetId)
        .ok_or_else(|| {
            GraphError::usage(Code::UsageUnknownChangeset, "that isn't a changeset id").with_hint(
                format!("changeset ids look like cs-3; see them with `{BIN} status`"),
            )
        })
}

/// Whether `commit` is in `tip`'s history, for a judgement that writes:
/// read in-process (git only for a question the reader can't answer). A
/// name git has no object for (a deleted branch, a pruned commit) is in
/// no history; any other failure is an error, never a no, so an
/// unreadable ancestry can't close a round whose head was merged.
fn holds_commit(common: &Path, commit: &str, tip: &str) -> Result<bool, GraphError> {
    let out = git_answer(common, &mdkg_git::history::ancestor_args(commit, tip))
        .map_err(entry_failure)?;
    match mdkg_git::history::ancestor_status(Some(out.code)) {
        Some(found) => Ok(found),
        None if out.code == 128 => Ok(false),
        None => Err(GraphError::failure(
            Code::EntryGit,
            format!(
                "git couldn't say whether {commit} is in {tip}'s history (exit {})",
                out.code
            ),
        )),
    }
}

/// The other branches and tags that keep a head alive when its branch is
/// dropped: every ref under `refs/heads/` and `refs/tags/` but `own` whose
/// history holds none of the dropped `work`. Read in-process.
fn keeping_refs(common: &Path, own: &str, work: &[String]) -> Result<Vec<String>, GraphError> {
    let out = git_answer(
        common,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/",
            "refs/tags/",
        ],
    )
    .map_err(entry_failure)?;
    if !out.success() {
        return Err(GraphError::failure(
            Code::EntryGit,
            format!("git couldn't list the branches (exit {})", out.code),
        ));
    }
    let mut keep = Vec::new();
    for name in String::from_utf8_lossy(&out.stdout).lines() {
        if name == own {
            continue;
        }
        let mut carries = false;
        for tip in work {
            if holds_commit(common, tip, name)? {
                carries = true;
                break;
            }
        }
        if !carries {
            keep.push(name.to_string());
        }
    }
    Ok(keep)
}

/// The review rounds whose heads `abandon --branch` orphans. A head the
/// settle branch has is never orphaned. One that carries some of the
/// dropped work (the branch's ref, or a commit its open changesets
/// recorded), as a branch that synced on the dropped one does, is (the
/// changeset cascade's rule, applied to review heads). One that is only in
/// the dropped work's history is orphaned unless another branch or tag
/// that carries none of it still reaches it: a branch stacked on another,
/// or an integration branch that merged a candidate, doesn't orphan the
/// heads below it. Read in-process, before any write.
fn orphaned_rounds(
    repo: &Repo,
    store: &Store,
    branch: &str,
    commits: &[String],
) -> Result<Vec<RoundHead>, GraphError> {
    let Some((common, settle)) = crate::goals::settle_ref(repo) else {
        return Ok(Vec::new());
    };
    let own = if branch.starts_with("refs/") {
        branch.to_string()
    } else {
        format!("refs/heads/{branch}")
    };
    let mut tips: Vec<String> = commits.to_vec();
    tips.push(own.clone());
    // A tip the settle branch already has carries no dropped work.
    let mut work = Vec::new();
    for tip in tips {
        if !holds_commit(&common, &tip, &settle)? {
            work.push(tip);
        }
    }
    let heads = store.round_heads().map_err(entry_failure)?;
    let mut keeping: Option<Vec<String>> = None;
    let mut out = Vec::new();
    for r in heads {
        if holds_commit(&common, &r.head, &settle)? {
            continue;
        }
        let (mut carries, mut inside) = (false, false);
        for tip in &work {
            carries = carries || holds_commit(&common, tip, &r.head)?;
            inside = inside || holds_commit(&common, &r.head, tip)?;
            if carries {
                break;
            }
        }
        let orphaned = carries
            || (inside && {
                if keeping.is_none() {
                    keeping = Some(keeping_refs(&common, &own, &work)?);
                }
                let mut kept = false;
                for name in keeping.iter().flatten() {
                    if holds_commit(&common, &r.head, name)? {
                        kept = true;
                        break;
                    }
                }
                !kept
            });
        if orphaned {
            out.push(r);
        }
    }
    Ok(out)
}

/// Whether the call's caller runs inside an agent's turn: it carries a
/// turn mark ([`mdkg_ops::caller::TURN_MARK`]).
fn in_a_turn(call: &Call) -> bool {
    call.caller()
        .and_then(|caller| caller.mark.as_ref())
        .is_some_and(|mark| !mark.is_empty())
}

/// Drops a changeset whose branch won't merge (or every open changeset
/// from a branch, closing the review rounds whose heads only it holds),
/// and the work built on it.
pub(crate) fn abandon(call: &Call, req: &AbandonRequest) -> Report<AbandonData> {
    if in_a_turn(call) {
        return crate::op::failed(GraphError::usage(
            Code::RunUnsupported,
            "abandon is refused in an agent turn",
        ));
    }
    if let Err(e) = writable(call, "abandon") {
        return crate::op::failed(e);
    }
    let named = match (req.changeset.as_deref(), req.branch.as_deref()) {
        (Some(_), Some(_)) | (None, None) => {
            return crate::op::failed(GraphError::usage(
                Code::UsageInvalidArguments,
                "abandon takes a changeset or a branch, one of the two",
            ));
        }
        (Some(raw), None) => match parse_changeset(raw) {
            Ok(id) => Some(id),
            Err(e) => return crate::op::failed(e),
        },
        (None, Some(_)) => None,
    };
    reported(call, |inputs, notices| {
        abandon_in(call, inputs, named, req.branch.as_deref(), notices)
    })
}

fn abandon_in(
    call: &Call,
    inputs: &Inputs,
    named: Option<ChangesetId>,
    branch: Option<&str>,
    notices: &mut Vec<Diagnostic>,
) -> Result<Report<AbandonData>, GraphError> {
    let repo = checked_repo(call.root(), inputs)?;
    let now = inputs.clock.now_ms;
    let mut store = opened_store(call, &repo, notices)?;
    repo.observe(&mut store, now)?;
    let state = store.coordinator().map_err(store_error)?;
    let ids: Vec<ChangesetId> = match (named, branch) {
        (Some(id), _) => vec![id],
        (None, Some(b)) => state
            .settlement_queue()
            .into_iter()
            .filter(|c| c.source.as_ref().is_some_and(|s| s.branch == b))
            .map(|c| c.id)
            .collect(),
        (None, None) => Vec::new(),
    };
    // The rounds a dropped branch orphans, read before any write.
    let orphaned = match branch {
        Some(b) => {
            let commits: Vec<String> = ids
                .iter()
                .filter_map(|id| state.changeset(*id))
                .filter_map(|c| c.source.as_ref().map(|s| s.commit.clone()))
                .collect();
            orphaned_rounds(&repo, &store, b, &commits)?
        }
        None => Vec::new(),
    };
    if ids.is_empty() && orphaned.is_empty() {
        return Err(GraphError::not_found(
            Code::CoordUnknownChangeset,
            "no open changesets from that branch",
        )
        .with_hint(format!("see open changesets with `{BIN} status`")));
    }
    // Ref mode: a recorded changeset is published, and the graph ref
    // holding its commit or its content can't be taken back by abandoning
    // it (edd-01a18867, Settlement).
    if let Some(mode) = &repo.mode {
        for id in &ids {
            if let Some(c) = state.changeset(*id)
                && published(&repo, mode, c)?
            {
                return Err(graph_error(
                    "coord.abandon_published",
                    format!(
                        "{id} is published on {}, so it can't be abandoned",
                        mode.graph.name
                    ),
                )
                .with_hint(
                    "change the node again (a later write), or revert it with a new write",
                ));
            }
        }
    }
    // Every git read the cascade needs happens before the first write, so
    // a git failure can't leave the cascade half done.
    let carried = carried_by_open(&repo, &state)?;
    // The orphaned rounds close first: a rerun after a failure past this
    // point still finds the branch's open changesets, and the closed rounds
    // no longer read as heads.
    let rounds = match branch {
        Some(b) if !orphaned.is_empty() => store
            .abandon_rounds(
                &orphaned,
                b,
                &format!("abandon --branch {b}: its head is on or carries the dropped work"),
                &repo.actor(inputs.actor.clone()),
                now,
            )
            .map_err(entry_failure)?
            .into_iter()
            .map(|c| format!("{}#{}", c.node.id, c.id))
            .collect(),
        _ => Vec::new(),
    };
    let mut abandoned: Vec<String> = Vec::new();
    for id in ids {
        let current = store.coordinator().map_err(store_error)?;
        if branch.is_some()
            && current
                .changeset(id)
                .is_some_and(|c| c.state == Settlement::Abandoned)
        {
            continue; // Dropped with an earlier one from the same branch.
        }
        match store
            .execute(&Command::Abandon { changeset: id })
            .map_err(store_error)?
        {
            Outcome::Abandoned { changesets } => {
                abandoned.extend(changesets.iter().map(ToString::to_string));
            }
            Outcome::Refused { error } => return Err(refusal(&error)),
            _ => {}
        }
    }
    // History cascade (2026-10-19): a branch that synced on abandoned work
    // carries it, so its open changesets go too.
    let mut contained = Vec::new();
    loop {
        let state = store.coordinator().map_err(store_error)?;
        let commits: Vec<String> = abandoned
            .iter()
            .filter_map(|id| parse_changeset(id).ok())
            .filter_map(|id| state.changeset(id))
            .filter_map(|c| c.source.as_ref().map(|s| s.commit.clone()))
            .collect();
        let next: Vec<ChangesetId> = containing(&carried, &state, &commits)
            .into_iter()
            .map(|c| c.id)
            .collect();
        if next.is_empty() {
            break;
        }
        for id in next {
            if let Outcome::Abandoned { changesets } = store
                .execute(&Command::Abandon { changeset: id })
                .map_err(store_error)?
            {
                for c in changesets {
                    contained.push(c.to_string());
                    abandoned.push(c.to_string());
                }
            }
        }
    }
    Ok(Report::ok(AbandonData {
        abandoned,
        contained,
        rounds,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::{CallInputs, Caller, Kernel, OpenOptions, Options};

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A committed checkout-mode graph with no changesets and no
    /// coordinator store yet, removed when dropped.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("mdkg-changeset-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
            let config = serde_json::json!({
                "schema_version": 3, "format_version": "0.7",
                "graph_id": "01920000-0000-7000-8000-0000000000ab",
                "work": {"location": "git"}
            });
            std::fs::write(dir.join(".mdkg/config.json"), config.to_string()).unwrap();
            std::fs::write(dir.join(".gitignore"), ".mdkg/index/\n").unwrap();
            git(&dir, &["init", "-q", "-b", "main"]);
            git(&dir, &["config", "user.name", "Test"]);
            git(&dir, &["config", "user.email", "test@example.invalid"]);
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "-q", "-m", "seed"]);
            Self(dir)
        }

        /// A call on `op`, opened as every interface opens one for it
        /// (its declared store opening), as `lane-a` judged as a caller
        /// carrying `mark`.
        fn call(&self, op: &str, mark: Option<&str>) -> Call {
            let op = crate::registry::find(op).unwrap();
            let kernel = Kernel::new(Options::default());
            let graph = kernel
                .open_for(&self.0, OpenOptions::default(), op, &CallInputs::default())
                .unwrap();
            graph
                .call(Caller {
                    actor: Some("lane-a".into()),
                    mark: mark.map(Into::into),
                    ..Caller::this_process()
                })
                .unwrap()
        }

        fn store(&self) -> PathBuf {
            self.0.join(".git/mdkg/coord.sqlite")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn abandon_req(changeset: Option<&str>, branch: Option<&str>) -> AbandonRequest {
        AbandonRequest {
            changeset: changeset.map(Into::into),
            branch: branch.map(Into::into),
        }
    }

    /// A graph with nothing pending syncs up to date, stacking nothing.
    #[test]
    fn sync_with_nothing_pending_is_up_to_date() {
        let f = Fixture::new("sync");
        let report = f
            .call("changeset.sync", None)
            .run_as::<_, SyncData>("changeset.sync", SyncRequest::default());
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let data = report.data.unwrap();
        assert!(data.up_to_date && data.stacked.is_empty() && data.files.is_empty());
    }

    /// A config this build can't read is refused before any store is
    /// opened, whether or not the sync names a target (V1 F1).
    #[test]
    fn sync_refuses_an_unreadable_config_before_opening_the_store() {
        let f = Fixture::new("version");
        let call = f.call("changeset.sync", None);
        assert!(!f.store().exists(), "the opening made no store");
        let path = f.0.join(".mdkg/config.json");
        let mut config: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        config["schema_version"] = 99.into();
        std::fs::write(&path, config.to_string()).unwrap();
        for req in [
            SyncRequest::default(),
            SyncRequest {
                target: Some(".mdkg/work".into()),
            },
        ] {
            let report = call.run_as::<_, SyncData>("changeset.sync", req);
            assert_eq!(
                report.diagnostics[0].code,
                Code::ConfigInvalid,
                "{report:?}"
            );
        }
        assert!(!f.store().exists(), "a refused sync opened no store");
    }

    /// A present `null` is no target: it's refused as usage, never read as
    /// the whole graph (V1 F2).
    #[test]
    fn a_null_names_nothing() {
        for (body, ok) in [
            (r#"{}"#, true),
            (r#"{"target": "task-1"}"#, true),
            (r#"{"target": null}"#, false),
            (r#"{"target": 3}"#, false),
        ] {
            let decoded = serde_json::from_str::<SyncRequest>(body);
            assert_eq!(decoded.is_ok(), ok, "{body}");
        }
        for body in [r#"{"changeset": null}"#, r#"{"branch": null}"#] {
            assert!(
                serde_json::from_str::<AbandonRequest>(body).is_err(),
                "{body}"
            );
        }
    }

    /// Abandoning a changeset the store doesn't have is not found.
    #[test]
    fn abandon_of_an_unknown_changeset_is_not_found() {
        let f = Fixture::new("unknown");
        let report = f
            .call("changeset.abandon", None)
            .run_as::<_, AbandonData>("changeset.abandon", abandon_req(Some("cs-9"), None));
        assert_eq!(report.diagnostics[0].code, Code::CoordUnknownChangeset);
    }

    /// Abandon judges the call's caller, not the process it runs in: a
    /// caller carrying a turn's mark is refused before any store is opened
    /// (V1 F3). A request naming both a changeset and a branch, or neither,
    /// or no changeset id, is refused as usage, opening nothing either.
    #[test]
    fn abandon_refuses_before_opening_the_store() {
        let f = Fixture::new("turn");
        let marked = f
            .call("changeset.abandon", Some("turn-1"))
            .run_as::<_, AbandonData>("changeset.abandon", abandon_req(None, Some("work")));
        assert_eq!(
            marked.diagnostics[0].code,
            Code::RunUnsupported,
            "{marked:?}"
        );
        assert!(
            marked.diagnostics[0]
                .message
                .contains("refused in an agent turn")
        );
        let call = f.call("changeset.abandon", None);
        for (req, code) in [
            (abandon_req(None, None), Code::UsageInvalidArguments),
            (
                abandon_req(Some("cs-1"), Some("work")),
                Code::UsageInvalidArguments,
            ),
            (
                abandon_req(Some("seven"), None),
                Code::UsageUnknownChangeset,
            ),
        ] {
            let refused = call.run_as::<_, AbandonData>("changeset.abandon", req);
            assert_eq!(refused.diagnostics[0].code, code, "{refused:?}");
        }
        assert!(!f.store().exists(), "a refused abandon opened no store");
    }
}
