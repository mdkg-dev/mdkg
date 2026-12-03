//! Coordinator status projection and its read-only graph diagnostics.

use super::graph::{git, graph_info, graph_warning};
use super::model::*;
use super::paths::*;
use super::repo::Repo;
use crate::store::git_error;
use crate::store::{store_error, store_error_in, unreachable_store};
use crate::{Call, GraphRef, Report};
use mdkg_coord::{ChangesetId, Command, Coordinator, Settlement, Status};
use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::time::rfc3339;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::GraphError;
use mdkg_graph::sync::{self, Approval};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Local-store reads say when a configured authority holds the leases
/// elsewhere, or can't be used. Finding it uses the caller's inputs.
pub fn authority_notice(repo: &Repo, env: &crate::config::CallerEnv) -> Option<Diagnostic> {
    match super::authority::find(repo, env) {
        Ok(None) => None,
        Ok(Some(authority)) => Some(
            Diagnostic::warning(
                Code::CoordAuthorityRemote,
                format!(
                    "leases are held by the lease authority `{}`; this shows only the local store",
                    authority.name()
                ),
            )
            .with_hint("claim, release and renew go through the authority"),
        ),
        Err(error) => {
            let mut diagnostic = *error.diagnostic;
            diagnostic.severity = Severity::Warning;
            Some(diagnostic)
        }
    }
}

/// Whether `mark` could be a turn id: one file name of letters, digits,
/// `-` and `_`, at most 120 bytes (a turn record's file name keeps no
/// more). A path (`/`, `..`) or any other character is never looked up.
pub fn turn_mark_shaped(mark: &str) -> bool {
    (1..=120).contains(&mark.len())
        && mark
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `mark` is a live turn of the repository whose git common
/// directory is `common`, acting as `actor`: its record under
/// `<common>/mdkg/hooks/turns/` exists, its running turn holds the lock,
/// and it names `actor`. Read-only: it opens one file and writes nothing.
pub fn turn_here(common: &Path, mark: &str, actor: &str) -> bool {
    turn_mark_shaped(mark)
        && mdkg_session::hooks::live_turn_context(common, mark).is_some_and(|t| t.actor == actor)
}

/// The commit `refname` names in `top`, or `None` when it names none (an
/// unborn `HEAD`, a ref not made yet). Only git's own "no such commit"
/// answer is `None`: a git that can't start or fails otherwise is an error.
pub fn commit_named(top: &Path, refname: &str) -> std::io::Result<Option<String>> {
    // In-process where it can be (no `git` started); otherwise `git
    // rev-parse --verify --quiet`, whose exit 1 is the only "none".
    mdkg_git::rev_verify(top, &format!("{refname}^{{commit}}"))
}

/// Missing source objects are unmerged; a failed history check must never
/// become persisted false settlement evidence.
pub fn status_merged(
    repo: &Repo,
    state: &Coordinator,
    main: &str,
) -> std::io::Result<std::collections::BTreeSet<String>> {
    // A refresh may release the graph lock before this store snapshot was
    // read. Never project an older bound tip onto a newer coordinator.
    if let Some(mode) = &repo.mode {
        let current = mdkg_git::commit_of(&repo.top, &mode.graph.name)?;
        if current != main {
            return Err(std::io::Error::other(
                "the bound graph tip changed before the coordinator snapshot was validated",
            ));
        }
    }
    let commits: std::collections::BTreeSet<String> = state
        .settlement_queue()
        .into_iter()
        .filter_map(|c| c.source.as_ref())
        .map(|s| s.commit.clone())
        .collect();
    let mut merged = std::collections::BTreeSet::new();
    for commit in commits {
        match mdkg_git::history::is_ancestor_of(&repo.top, &commit, main) {
            Ok(true) => {
                merged.insert(commit);
            }
            Ok(false) => {}
            Err(error) => {
                // The typed object reader distinguishes an absent object
                // from unreadable history without starting another git.
                let mut reader = mdkg_git::ObjectReader::open(&repo.top)?;
                if reader.info(&commit)?.is_some() {
                    return Err(error);
                }
            }
        }
    }
    Ok(merged)
}

/// For each open changeset's commit, the commits in its history that main
/// doesn't have. A commit git no longer has carries nothing; any other git
/// failure is reported, so the cascade and the warning never fail silently.
pub fn carried_by_open(
    repo: &Repo,
    state: &Coordinator,
    main: &str,
) -> Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>, GraphError> {
    let open: std::collections::BTreeSet<String> = state
        .settlement_queue()
        .into_iter()
        .filter_map(|q| q.source.as_ref().map(|s| s.commit.clone()))
        .collect();
    let mut out = std::collections::BTreeMap::new();
    for c in open {
        let only = if git::has_ref(&repo.top, &c) {
            git::commits_not_on(&repo.top, &c, main).map_err(git_error)?
        } else {
            std::collections::BTreeSet::new()
        };
        out.insert(c, only);
    }
    Ok(out)
}

/// Status flags preserve the CLI's projected snapshot and text selection.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StatusRequest {
    pub all: bool,
    pub mine: bool,
    pub no_observe: bool,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[schemars(with = "StatusData")]
pub struct StatusOutput {
    #[serde(flatten)]
    pub data: StatusData,
    #[serde(skip)]
    pub now_ms: u64,
    #[serde(skip)]
    pub mine: bool,
}

/// The shared coordinator snapshot, with an optional zero-wait observation.
pub(crate) fn status(call: &Call, req: &StatusRequest) -> Report<StatusOutput> {
    let inputs = match super::inputs::Inputs::of(call) {
        Ok(inputs) => inputs,
        Err(error) => return crate::op::failed(error),
    };
    let mut notices = Vec::new();
    let observe = call.inputs.peer_status.is_none()
        && !req.no_observe
        && !mdkg_coord_sqlite::store_writes_forbidden();
    // A graph config the interface can't trust is read for none of the
    // node names, the authority's notices or the committed key warning.
    let unread = call.inputs.config_unread.as_deref();
    let now = call.clock().now_ms;
    let mark = (!call.actor_override())
        .then(|| call.caller().and_then(|caller| caller.mark.clone()))
        .flatten()
        .filter(|m| !m.is_empty());
    let report = (|| -> Result<Report<StatusData>, GraphError> {
        let repo = inputs.repo(call.root())?;
        let actor = repo.actor(inputs.actor.clone());
        let path = git::store_path(&repo.top).map_err(git_error)?;
        unreachable_store(&path)?;
        // The snapshot preflight's own read-only open, when it opened this
        // store just now: the call opens the store once.
        let store = match call.take_snapshot(&path) {
            Some(store) => store,
            None => Store::open_read_only(&path)
                .map_err(|e| store_error_in(e, Some(repo.command_root())))?,
        };
        let had_store = store.is_some();
        let store_id = match &store {
            Some(store) => Some(store.store_id().map_err(store_error)?),
            None => None,
        };
        let mut state = match &store {
            Some(store) => store.coordinator().map_err(store_error)?,
            None => Coordinator::new(call.clock().lease_ttl_ms),
        };
        let mail = match &store {
            Some(store) if let Some(mailbox) = &call.inputs.peer_mailbox => store
                .unacked(std::slice::from_ref(mailbox))
                .map_err(crate::mail::mail_error)?,
            Some(store) => crate::mail::unacked(store, &actor, now)?,
            None => Vec::new(),
        }
        .into_iter()
        .map(|(mailbox, unacked)| MailCount { mailbox, unacked })
        .collect();
        // No SQLite handle or transaction survives into Git, index reads or
        // output. Expiry is projected only; observation recording uses a
        // separate zero-wait connection after Git has finished.
        drop(store);
        let projection = match &repo.mode {
            Some(mode) => Some(mode.commit()),
            None => repo.observation_ref()?,
        };
        let mut observation_warning = None;
        let observation = if let Some(main) = projection {
            match status_merged(&repo, &state, &main) {
                Ok(merged) => {
                    let observation = mdkg_coord::Observation {
                        read_generation: state.generation(),
                        leaves: repo
                            .graph_git()
                            .leaves_read_only_cached(
                                &main,
                                &repo.graph_scope().to_string(),
                                git::digest_cache_path(&path).as_deref(),
                            )
                            .map_err(git_error)?,
                        merged,
                        prefix: Some(repo.graph_scope()),
                    };
                    state.apply(&Command::ObserveMain {
                        observation: observation.clone(),
                    });
                    Some(observation)
                }
                Err(error) => {
                    observation_warning = Some(Diagnostic::warning(
                        Code::CoordStoreFailed,
                        format!("observation deferred: history validation failed: {error}"),
                    ));
                    None
                }
            }
        } else {
            None
        };
        state.expire_due(now);
        // Open changesets whose commit still carries abandoned work.
        // A failed history check leaves status usable from its stored snapshot.
        let only = if observation_warning.is_none() {
            carried_by_open(
                &repo,
                &state,
                &match &repo.mode {
                    Some(mode) => mode.graph.name.clone(),
                    None => git::main_ref(&repo.top),
                },
            )?
        } else {
            std::collections::BTreeMap::new()
        };
        let abandoned: Vec<&mdkg_coord::Changeset> = state
            .changesets()
            .filter(|c| c.state == Settlement::Abandoned && c.source.is_some())
            .collect();
        let mut carried: std::collections::BTreeMap<ChangesetId, Vec<&mdkg_coord::Changeset>> =
            std::collections::BTreeMap::new();
        for q in state.settlement_queue() {
            let Some(set) = q.source.as_ref().and_then(|s| only.get(&s.commit)) else {
                continue;
            };
            for a in &abandoned {
                if a.source.as_ref().is_some_and(|s| set.contains(&s.commit)) {
                    carried.entry(q.id).or_default().push(a);
                }
            }
        }
        let mut warnings: Vec<Diagnostic> = carried
            .into_iter()
            .filter_map(|(q, abandoned)| {
                let q = state.changeset(q)?;
                let ids: Vec<String> = abandoned.iter().map(|a| a.id.to_string()).collect();
                Some(
                    Diagnostic::warning(
                        Code::CoordContainsAbandoned,
                        // Its branch is another actor's choice: data
                        // (`queue[].branch`), never prose.
                        format!("{} contains abandoned {}", q.id, ids.join(", ")),
                    )
                    .with_hint(format!(
                        "drop those commits from its branch (a revert keeps them in its history), or run `{BIN} abandon {}`",
                        q.id
                    )),
                )
            })
            .collect();
        warnings.extend(observation_warning);
        if observe
            && had_store
            && let Some(observation) = &observation
        {
            let deferred = match Store::try_record_observation(&path, observation) {
                Ok(reason) => reason.map(str::to_owned),
                Err(error) => Some(error.to_string()),
            };
            if let Some(reason) = deferred {
                warnings.push(Diagnostic::warning(
                    Code::CoordStoreFailed,
                    format!("observation deferred: {reason}"),
                ));
            }
        }
        let idle = idle_leases(&repo, &actor, &state, now);
        let paths = path_states(&repo, &actor, &state, now);
        let mut changes = Changes::default();
        let leases = state
            .leases()
            .filter(|l| l.confirmed && l.status == Status::Active)
            .map(|l| {
                let merge_conflicts = if l.owner == actor && l.deadline > now {
                    lease_merge_conflicts(&repo, &actor, &state, l, &mut changes)
                } else {
                    Vec::new()
                };
                let record = LeaseRecord {
                    mine: Some(l.owner == actor),
                    expiring: Some(expiring(&state, l, now)),
                    idle: Some(idle.contains(&l.id)),
                    merge_conflicts,
                    ..lease_record_in(&state, l)
                };
                with_path_state(record, &state, l, paths.get(&l.id).copied(), now)
            })
            .collect();
        let expired = recently_expired(&state, (!req.all).then_some(actor.as_str()), now)
            .into_iter()
            .map(|l| LeaseRecord {
                mine: Some(l.owner == actor),
                ..lease_record(l)
            })
            .collect();
        let mut leases: Vec<LeaseRecord> = leases;
        let mut expired: Vec<LeaseRecord> = expired;
        let mut work: Vec<WorkRecord> = state
            .work_states()
            .filter(|(_, w)| w.status != "done")
            .map(|(scope, w)| WorkRecord {
                scope: scope.to_string(),
                node: None,
                status: w.status.clone(),
                actor: w.actor.clone(),
                since: rfc3339(w.at),
            })
            .collect();
        // Node names come from the graph config and nodes: left unnamed
        // when that config can't be trusted (`graph.needs_repair`).
        if unread.is_none() {
            name_store_scopes(
                &repo,
                leases
                    .iter_mut()
                    .chain(expired.iter_mut())
                    .map(|l| (l.scope.as_str(), &mut l.node))
                    .chain(work.iter_mut().map(|w| (w.scope.as_str(), &mut w.node))),
            );
        }
        let graph = graph_status(&repo, &mut notices);
        let turn = mark.as_ref().map(|mark| TurnHere {
            here: mark.to_str().is_some_and(|mark| {
                mdkg_git::common_dir(&repo.top).is_ok_and(|common| turn_here(&common, mark, &actor))
            }),
        });
        let mut report = Report::ok(StatusData {
            build_commit: Some(call.build().commit.clone()),
            schema_version: Some(crate::STORE_SCHEMA_VERSION.to_owned()),
            features: crate::reach::peer::FEATURES
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            peer: call.inputs.peer_status.clone(),
            turn,
            actor,
            main: match &repo.mode {
                Some(mode) => mode.graph.name.clone(),
                None => git::main_ref(&repo.top),
            },
            code_base: repo
                .mode
                .as_ref()
                .and_then(|m| m.graph.main_ref_base.clone()),
            store_id,
            graph,
            leases,
            expired,
            queue: state
                .settlement_queue()
                .into_iter()
                .map(changeset_record)
                .collect(),
            work,
            mail,
            config_unread: unread.map(|why| mdkg_session::install::worktree::ConfigUnread {
                reason: why.to_owned(),
                unavailable: super::model::STATUS_UNREAD_FIELDS
                    .iter()
                    .map(|f| (*f).to_owned())
                    .collect(),
            }),
        });
        report.diagnostics.extend(warnings);
        Ok(report)
    })();
    let mut report = report.unwrap_or_else(crate::op::failed);
    // Both read the graph config: not when it can't be trusted.
    if unread.is_none() {
        if let Ok(repo) = inputs.repo(call.root()) {
            report
                .diagnostics
                .extend(authority_notice(&repo, call.env()));
        }
        report
            .diagnostics
            .extend(super::authority::committed_key_warning(
                inputs.files(call.root()),
                call.env(),
            ));
    }
    report.diagnostics.extend(notices);
    Report {
        data: report.data.map(|data| StatusOutput {
            data,
            now_ms: now,
            mine: req.mine,
        }),
        diagnostics: report.diagnostics,
        failure: report.failure,
        busy: report.busy,
    }
}

/// `status`'s graph block: in ref mode the graph ref and its tip, with the
/// `graph.hand_edits` notice when anything was edited outside it; in
/// checkout mode `ref` null and the worktree's `HEAD`, or none while
/// `HEAD` names no commit.
/// A git read of HEAD that fails is a warning, not an unborn `HEAD`.
pub fn graph_status(repo: &Repo, notices: &mut Vec<Diagnostic>) -> Option<GraphStatus> {
    let Some(mode) = repo.mode.as_ref() else {
        return match commit_named(&repo.top, "HEAD") {
            Ok(tip) => tip.map(|tip| GraphStatus {
                name: None,
                tip,
                remote: None,
                hand_edits: Vec::new(),
            }),
            Err(e) => {
                notices.push(mdkg_format::Diagnostic::warning(
                    Code::IoGitFailed,
                    format!("can't read the checkout's HEAD for graph: {e}"),
                ));
                None
            }
        };
    };
    let hand_edits: Vec<HandEditRecord> = super::graph::hand_edits(mode)
        .into_iter()
        .map(|h| HandEditRecord {
            source: h.source.into(),
            at: h.at,
        })
        .collect();
    if !hand_edits.is_empty() {
        notices.push(
            super::graph::graph_warning(
                "graph.hand_edits",
                format!(
                    "{} graph edit(s) outside the graph ref are reported and never read",
                    hand_edits.len()
                ),
            )
            .with_hint(super::graph::hand_edit_hint(None)),
        );
    }
    // graph.remote sync: approval, offline, a hook's refusal, conflicts.
    for note in status_notes(&mode.checkout, &mode.graph, Some(&mode.commit())) {
        notices.push(note);
    }
    Some(GraphStatus {
        name: Some(mode.graph.name.clone()),
        tip: mode.commit(),
        remote: mode.graph.remote.as_ref().map(|r| r.name.clone()),
        hand_edits,
    })
}

fn status_notes(
    from: &Path,
    graph: &mdkg_graph::graphref::GraphRef,
    tip: Option<&str>,
) -> Vec<Diagnostic> {
    let mut notes = Vec::new();
    let Some(remote) = &graph.remote else {
        return notes;
    };
    match sync::approval(from, graph) {
        Ok(Approval::Approved) => {}
        Ok(Approval::Unapproved) => notes.push(graph_info(
            "graph.remote_unapproved",
            format!(
                "graph remote {} isn't approved, so nothing is pushed; a person runs `{} graph remote approve`",
                remote.name,
                mdkg_format::program::BIN
            ),
        )),
        Ok(Approval::Changed(why)) => notes.push(graph_warning(
            "graph.remote_changed",
            format!(
                "graph remote {}'s destination changed since it was approved ({why}); sync is stopped until a person approves it again",
                remote.name
            ),
        )),
        Err(e) => notes.push(graph_warning(e.code, e.message)),
    }
    if let Ok(state) = sync::State::load(&graph.common) {
        if let Some(r) = &state.refused {
            // The latch of a push whose outcome is unknown says so; only a
            // recorded refusal names a hook (Terra #17986).
            let why = if r.code == sync::UNRECORDED {
                r.shown()
            } else {
                format!("a hook refused the last graph push ({})", r.shown())
            };
            notes.push(graph_warning(
                "graph.push_refused",
                format!(
                    "{why}; background sync waits for a person's `{} graph sync`",
                    mdkg_format::program::BIN
                ),
            ));
        } else if let Some(f) = &state.last_error {
            notes.push(graph_warning(
                // The stored code is ours; anything else reads as a git error.
                code_of(&f.code),
                format!(
                    "graph sync failing since {} ({} in a row): {}",
                    mdkg_format::time::rfc3339_seconds(i128::from(f.time)),
                    state.attempts,
                    f.shown()
                ),
            ));
        }
    }
    match sync::conflicts(&graph.common, tip) {
        Ok(list) if !list.is_empty() => notes.push(graph_warning(
            "graph.sync_conflict",
            format!(
                "{} unresolved graph sync conflict(s); `{} graph conflicts` lists them",
                list.len(),
                mdkg_format::program::BIN
            ),
        )),
        Ok(_) => {}
        // Shown, never read as none (Terra #19873), under the listing
        // error's own code: no conflict is known yet (Terra #19929).
        Err(e) => notes.push(graph_warning(
            e.code,
            format!("the graph sync conflicts can't be listed: {}", e.message),
        )),
    }
    notes
}

fn code_of(code: &str) -> &'static str {
    const KNOWN: &[&str] = &[
        "graph.remote_unreachable",
        "graph.remote_auth",
        "graph.remote_rewritten",
        "graph.remote_changed",
        "graph.remote_is_code",
        "graph.remote_invalid",
        "graph.secret",
        "graph.secret_scan_unavailable",
        "graph.push_large",
        "graph.shape",
        "graph.overlapping_workspace",
        "graph.sync_invalid",
        "graph.sync_contended",
        "graph.identity_unset",
    ];
    KNOWN
        .iter()
        .find(|k| **k == code)
        .copied()
        .unwrap_or("graph.git")
}
