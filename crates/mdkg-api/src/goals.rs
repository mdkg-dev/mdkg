//! Picking work: what `next`, `goal current` and `goal next` offer, what
//! holds a goal's items back (a lease, a review round, a candidate), and
//! which graph a goal read reads.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::resolve::Resolution;
use mdkg_graph::{Config, GraphError, Index, IndexNode, config, index};
use mdkg_index::resolve::resolve_noted;
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use mdkg_graph::graph_checks::goal_scope;

use crate::leases::inputs::Inputs;
use crate::leases::model::LeaseRecord;
use crate::leases::repo::{Repo, aliases_named};
use crate::leases::update::TEMPORARY;
use crate::records::NodeRecord;
use crate::view::View;
use crate::{Call, GraphRef, Report};

pub(crate) mod change;
pub use change::{GoalChangeData, GoalChangeRequest};

/// The node types `next` and `goal next` offer, and the ready set and
/// critical path are made of.
pub(crate) const NEXT_TYPES: &[&str] = &["feat", "task", "bug", "test", "spike"];

/// Whether `next` may offer a node: a work item with a ready status (in the
/// preference list, and not `review` or `blocked`: another agent's state in
/// the coordinator, or a status a 0.6.0-written file still carries), with
/// nothing unfinished blocking it (the ready set), not leased
/// by someone else, and not withdrawn (archived, folded or superseded:
/// [`withdrawn`]) unless it has been reopened.
pub fn available(
    index: &Index,
    n: &IndexNode,
    config: &Config,
    view: Option<&View>,
    actor: &str,
    prefix: &str,
) -> bool {
    eligible(index, n, prefix, |s| {
        !TEMPORARY.contains(&s) && config.next_status_preference.iter().any(|p| p == s)
    }) && withdrawn(n).is_none()
        && view
            .and_then(|v| v.holder(&n.path, Some(&n.qid)))
            .is_none_or(|l| l.owner == actor)
}

/// Whether a held item would be offered but for what holds it: as
/// [`available`] judges, except that a status the coordinator sets while
/// someone is on the item (`progress` from a lease, a recorded `review` or
/// `blocked`) doesn't hide it, so a lane's hold is reported whatever the
/// status preference lists.
pub fn held_eligible(index: &Index, n: &IndexNode, config: &Config, prefix: &str) -> bool {
    eligible(index, n, prefix, |s| {
        COORDINATED.contains(&s) || config.next_status_preference.iter().any(|p| p == s)
    })
}

/// Statuses the coordinator gives an item someone is on.
pub const COORDINATED: &[&str] = &["progress", "review", "blocked"];

fn eligible(index: &Index, n: &IndexNode, prefix: &str, status_ok: impl Fn(&str) -> bool) -> bool {
    // A node in a folder named like a role or a turn, or in a workspace
    // aliased `run` or `role`, can't be claimed by id: never offer it.
    !aliases_named(&format!("{prefix}{}", n.path))
        && !matches!(n.ws.as_str(), "run" | "role")
        && NEXT_TYPES.contains(&n.node_type.as_str())
        && n.status.as_deref().is_some_and(status_ok)
        && mdkg_index::graph::open_blockers(index, n).is_empty()
}

/// Picks the next work item: available nodes (see [`available`]), by
/// priority, then status preference, then id.
pub fn pick<'a>(
    index: &Index,
    candidates: impl Iterator<Item = &'a IndexNode>,
    config: &Config,
    view: Option<&View>,
    actor: &str,
    prefix: &str,
) -> Option<&'a IndexNode> {
    let rank =
        |s: Option<&str>| s.and_then(|s| config.next_status_preference.iter().position(|p| p == s));
    let mut ready: Vec<&IndexNode> = candidates
        .filter(|n| available(index, n, config, view, actor, prefix))
        .collect();
    ready.sort_by(|a, b| {
        let p = |n: &IndexNode| n.priority.unwrap_or(config.priority_max + 1);
        p(a).cmp(&p(b))
            .then(rank(a.status.as_deref()).cmp(&rank(b.status.as_deref())))
            .then(a.qid.cmp(&b.qid))
    });
    ready.first().copied()
}

/// Whether the review ledger was read, as [`Holds::read`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ledger {
    /// No coordinator store exists (it's never been made), or there's no
    /// repository: no review can hold anything, so nothing is held, as
    /// before the ledger existed.
    Missing,
    /// The store opened and its review rounds read.
    Read,
    /// The store exists, or can't be told apart from one that does, but
    /// its review rounds couldn't be read: why, in words with no path or
    /// value in them.
    Unreadable(String),
}

/// Who asks what holds an item, which decides what an unreadable ledger
/// does ([`Holds::hold`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// The answer hands out work. The CLI uses `next` or `goal next`, and a
    /// coordinating host uses `goal next`. With the review history unknown,
    /// any item may be in review, so every item is held.
    Assign,
    /// The answer only shows work (`graph ready`, `graph critical-path`,
    /// `goal current`): items are shown, and the answer carries a
    /// `goal.ledger_unreadable` warning that they're unverified.
    Display,
}

/// What holds a goal's items back from `next`, `goal next`, the ready set
/// and the critical path: every node's review rounds from the ledger (one
/// read), whether each distinct round head is in the settle branch (one
/// repository open), and the nodes the unmerged heads' rounds name on a
/// `Task:` line, which each round stored when it opened. No read walks a
/// round's commits.
#[derive(Debug)]
pub struct Holds {
    ledger: Ledger,
    rounds: BTreeMap<String, mdkg_coord_sqlite::entries::reads::ReviewRounds>,
    /// Each round head whose ancestry was read, and whether it's in the
    /// settle branch's history.
    merged: BTreeMap<String, bool>,
    /// For each node (lowercase UUID) an unmerged round's stored `Task:`
    /// lines name, those rounds' heads.
    named: BTreeMap<String, BTreeSet<String>>,
}

impl Holds {
    /// No ledger: outside a repository, nothing a review holds.
    pub fn absent() -> Self {
        Self::of(Ledger::Missing)
    }

    /// A ledger that couldn't be read, for `why`: what an assigning read
    /// answers when the coordinator store didn't open before the ledger
    /// was reached.
    pub fn unreadable(why: impl Into<String>) -> Self {
        Self::of(Ledger::Unreadable(why.into()))
    }

    fn of(ledger: Ledger) -> Self {
        Self {
            ledger,
            rounds: BTreeMap::new(),
            merged: BTreeMap::new(),
            named: BTreeMap::new(),
        }
    }

    /// Reads the ledger once, through the store `open` opens, then answers
    /// every distinct round head's ancestry against the settle branch with
    /// one repository open, in-process. A read never creates the store.
    ///
    /// Missing and unreadable are told apart by the store's file: when the
    /// file isn't there ([`Path::try_exists`] answers no), the ledger is
    /// [`Ledger::Missing`] and nothing is held. When its path can't be
    /// found or checked, the file holds no schema (empty or cut short, with
    /// no write-ahead log to recover: [`crate::store::uninitialized`], read
    /// only, so the read never makes the store again), the store doesn't
    /// open, or either review read fails (a round whose data doesn't
    /// decode among them), it's [`Ledger::Unreadable`], and
    /// [`Holds::hold`] holds every item from an assigning caller. A head whose ancestry can't be read
    /// counts as not merged, so it holds its item `in review`.
    pub fn read(repo: &Repo, open: impl FnOnce() -> Result<Store, GraphError>) -> Self {
        if let Some(unopened) = Self::unopened(repo) {
            return unopened;
        }
        match open() {
            Ok(store) => Self::of_store(&store, settle_ref(repo)),
            Err(e) => Self::didnt_open(&e),
        }
    }

    /// What [`Holds::read`] answers before it opens the store: missing
    /// when the store's file isn't there, unreadable when that can't be
    /// checked or the file holds no schema. `None` when there's a store to
    /// open.
    pub(crate) fn unopened(repo: &Repo) -> Option<Self> {
        let path = mdkg_coord_sqlite::git::store_path(&repo.top);
        match path.as_ref().map(|p| p.try_exists()) {
            Ok(Ok(false)) => return Some(Self::of(Ledger::Missing)),
            Ok(Ok(true)) => {}
            Ok(Err(_)) | Err(_) => {
                return Some(Self::unreadable(
                    "the coordinator store's file can't be checked",
                ));
            }
        }
        match path.as_deref().map(crate::store::uninitialized) {
            Ok(Ok(false)) => None,
            Ok(Ok(true)) => Some(Self::unreadable(
                "the coordinator store holds no schema: it's empty or was cut short",
            )),
            Ok(Err(_)) | Err(_) => Some(Self::unreadable(
                "the coordinator store's schema can't be read",
            )),
        }
    }

    /// The ledger when the coordinator store didn't open with `e`.
    pub(crate) fn didnt_open(e: &GraphError) -> Self {
        Self::unreadable(format!(
            "the coordinator store didn't open ({})",
            e.diagnostic.code.as_str()
        ))
    }

    /// The ledger read from `store`, each distinct round head's ancestry
    /// answered against `settle` (the common git directory and a full ref
    /// name or commit id): none merged when it's `None` or can't be read.
    pub(crate) fn of_store(store: &Store, settle: Option<(std::path::PathBuf, String)>) -> Self {
        let (Ok(rounds), Ok(heads)) = (store.review_rounds(), store.round_heads()) else {
            return Self::of(Ledger::Unreadable(
                "the coordinator store's review rounds didn't read".into(),
            ));
        };
        let distinct: BTreeSet<&str> = heads
            .iter()
            .map(|r| r.head.as_str())
            .chain(rounds.values().filter_map(|r| r.head.as_deref()))
            .collect();
        let distinct: Vec<&str> = distinct.into_iter().collect();
        let answers = settle
            .and_then(|(common, settle)| {
                mdkg_git::history::in_history_of(&common, &distinct, &settle)
                    .ok()
                    .flatten()
            })
            .unwrap_or_else(|| vec![false; distinct.len()]);
        let merged: BTreeMap<String, bool> = distinct
            .iter()
            .map(|h| h.to_string())
            .zip(answers)
            .collect();
        let mut named: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for round in &heads {
            if merged.get(&round.head).copied().unwrap_or(false) {
                continue;
            }
            for uuid in round.tasks.iter().flatten() {
                named
                    .entry(uuid.clone())
                    .or_default()
                    .insert(round.head.clone());
            }
        }
        Self {
            ledger: Ledger::Read,
            rounds,
            merged,
            named,
        }
    }

    /// Whether the ledger was read.
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// The warning an answer carries when the ledger couldn't be read: an
    /// assigning answer offered nothing, a display answer's items are
    /// unverified. `None` when the ledger read or is missing.
    pub fn unverified(&self, purpose: Purpose) -> Option<Diagnostic> {
        let Ledger::Unreadable(why) = &self.ledger else {
            return None;
        };
        let message = match purpose {
            Purpose::Assign => format!(
                "the review ledger can't be read ({why}): nothing is offered, \
                 as a review may hold any item"
            ),
            Purpose::Display => format!(
                "the review ledger can't be read ({why}): these items are unverified, \
                 as what a review holds isn't known"
            ),
        };
        Some(
            Diagnostic::warning(Code::GoalLedgerUnreadable, message).with_hint(format!(
                "`{BIN} doctor` checks the store, and `{BIN} store list` lists the copies \
                 to restore from; `{BIN} graph ready` still shows the work, unverified"
            )),
        )
    }

    /// Whether `head` is in the settle branch's history, as [`Holds::read`]
    /// answered it.
    fn merged(&self, head: &str) -> bool {
        self.merged.get(head).copied().unwrap_or(false)
    }

    /// The head of `n`'s latest review round when the ref or commit the
    /// ancestry was read against holds it: the head [`Holds::hold`] calls
    /// `merged, not closed`.
    pub fn landed_head(&self, n: &IndexNode) -> Option<&str> {
        let uuid = mdkg_coord_sqlite::ledger::NodeLink::of(&n.id)
            .ok()?
            .uuid
            .to_ascii_lowercase();
        self.rounds
            .get(&uuid)?
            .head
            .as_deref()
            .filter(|h| self.merged(h))
    }
}

/// The common git directory and the full ref settlement observes: main in
/// checkout mode, the graph ref in ref mode. `None` when it can't be found.
pub fn settle_ref(repo: &Repo) -> Option<(std::path::PathBuf, String)> {
    let common = mdkg_git::common_dir(&repo.top).ok()?;
    let branch = repo.graph_git().settle_ref();
    let full = if branch.starts_with("refs/") {
        branch
    } else {
        format!("refs/heads/{branch}")
    };
    Some((common, full))
}

/// Why an item isn't offered, and what holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub reason: String,
    /// The lane whose lease holds the node, if any.
    pub lanes: Vec<String>,
    /// The reviewed heads, not on the settle branch, that hold it.
    pub heads: Vec<String>,
    /// The command that reopens a withdrawn item.
    pub reopen: Option<String>,
}

impl Holds {
    /// Why `n` isn't offered to `actor`, and what holds it, for `purpose`:
    /// `archived`, `folded` or `superseded` while a tag withdraws it
    /// ([`withdrawn`]; with the command that reopens it); else `taken by
    /// <lane>` while another lane leases the node; else, for an assigning
    /// caller when the ledger can't be read, `review history unreadable`;
    /// else, judged on its latest review round's head whatever that round's
    /// state, `merged, not closed` once the head is in the settle branch,
    /// `in review` while it's neither merged nor dropped by `abandon
    /// --branch` (a node whose rounds name no head: while one is open);
    /// else `in a candidate` while an unmerged reviewed head names it on a
    /// `Task:` line. `None` when nothing holds it.
    pub fn hold(
        &self,
        n: &IndexNode,
        view: Option<&View>,
        actor: &str,
        purpose: Purpose,
    ) -> Option<Hold> {
        if let Some(w) = withdrawn(n) {
            return Some(Hold {
                reason: w.reason.into(),
                lanes: Vec::new(),
                heads: Vec::new(),
                reopen: Some(w.reopen),
            });
        }
        let lane = view
            .and_then(|v| v.holder(&n.path, Some(&n.qid)))
            .map(|l| l.owner.clone());
        if purpose == Purpose::Assign
            && matches!(self.ledger, Ledger::Unreadable(_))
            && lane.as_deref().is_none_or(|l| l == actor)
        {
            return Some(Hold {
                reason: UNVERIFIED.into(),
                lanes: Vec::new(),
                heads: Vec::new(),
                reopen: None,
            });
        }
        let uuid = mdkg_coord_sqlite::ledger::NodeLink::of(&n.id)
            .ok()
            .map(|l| l.uuid.to_ascii_lowercase());
        let round = uuid.as_ref().and_then(|u| self.rounds.get(u));
        let own = round.and_then(|r| r.head.as_deref());
        let merged = own.is_some_and(|h| self.merged(h));
        let mut heads: BTreeSet<String> = uuid
            .as_ref()
            .and_then(|u| self.named.get(u))
            .cloned()
            .unwrap_or_default();
        if let (Some(h), Some(r)) = (own, round)
            && !merged
            && !r.abandoned
        {
            heads.insert(h.to_string());
        }
        let reason = match (&lane, round, own) {
            (Some(l), _, _) if l != actor => format!("taken by {l}"),
            (_, _, Some(_)) if merged => MERGED.into(),
            (_, Some(r), Some(_)) if !r.abandoned => IN_REVIEW.into(),
            (_, Some(r), None) if r.open => IN_REVIEW.into(),
            _ if !heads.is_empty() => IN_CANDIDATE.into(),
            _ => return None,
        };
        Some(Hold {
            reason,
            lanes: lane.into_iter().collect(),
            heads: heads.into_iter().collect(),
            reopen: None,
        })
    }
}

/// The reason an assigning caller gives every item while the ledger can't
/// be read.
const UNVERIFIED: &str = "review history unreadable";

/// Why an item is withdrawn from assignment, and the command that reopens
/// it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Withdrawn {
    /// `archived`, `folded` or `superseded`.
    pub reason: &'static str,
    /// The tags that withdraw it, as written.
    pub tags: Vec<String>,
    /// The command that takes those tags off, which reopens it.
    pub reopen: String,
}

/// Whether a tag withdraws `n`: an archive, a fold into another item or a
/// supersession is recorded as a tag (the bulk archive's
/// `archived-<date>`), and the item stays withdrawn until the tag is taken
/// off, so no reader offers it for assignment by its status alone. The
/// first withdrawing tag names the reason; the reopen command takes every
/// one off.
pub fn withdrawn(n: &IndexNode) -> Option<Withdrawn> {
    let tags: Vec<String> = n
        .tags
        .iter()
        .filter(|t| index::withdrawal_reason(t).is_some())
        .cloned()
        .collect();
    let reason = index::withdrawal_reason(tags.first()?)?;
    let edit = serde_json::json!({"edits": [{"node": n.id, "untag": tags}]});
    Some(Withdrawn {
        reason,
        reopen: format!(
            "printf '%s\\n' {} | {BIN} batch --data-file -",
            mdkg_format::shell::quote_posix(&edit.to_string())
        ),
        tags,
    })
}

/// The reason `goal next` gives for an item whose latest reviewed head
/// is neither merged nor abandoned.
const IN_REVIEW: &str = "in review";

/// The reason `goal next` gives for an item whose reviewed head is in the
/// settle branch while the item isn't done.
const MERGED: &str = "merged, not closed";

/// The reason given for an item an unmerged reviewed head names on a
/// `Task:` line.
const IN_CANDIDATE: &str = "in a candidate";

/// An item that wasn't offered, and why.
#[derive(Debug, Clone, serde::Deserialize, Serialize, JsonSchema)]
pub struct PassedOver {
    /// The item's id.
    pub id: String,
    /// `archived`, `folded` or `superseded` (a tag withdraws it until
    /// `reopen` runs), `taken by <lane>` (another lane leases it), `review
    /// history unreadable` (the ledger can't be read, so an assigning read
    /// offers nothing), `merged, not closed` (its latest review round's
    /// head is in the settle branch), `in review` (that head is neither
    /// merged nor abandoned, whatever the round's state) or `in a
    /// candidate` (a reviewed head the settle branch lacks names it on a
    /// `Task:` line).
    pub reason: String,
    /// The lane whose lease holds it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lanes: Vec<String>,
    /// The reviewed heads, not in the settle branch, that hold it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub heads: Vec<String>,
    /// The command that reopens a withdrawn item (`archived`, `folded`,
    /// `superseded`): it takes the withdrawing tags off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reopen: Option<String>,
}

impl PassedOver {
    pub fn of(n: &IndexNode, hold: Hold) -> Self {
        Self {
            id: n.id.clone(),
            reason: hold.reason,
            lanes: hold.lanes,
            heads: hold.heads,
            reopen: hold.reopen,
        }
    }
}

#[derive(Debug, serde::Deserialize, Serialize, JsonSchema)]
pub struct NextData {
    /// The full record, body included; absent when nothing is ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<NodeRecord>")]
    pub node: Option<Value>,
    /// When nothing is offered, the items that would be but for what
    /// holds them, and why, as `goal next` gives them: a withdrawn one with
    /// the command that reopens it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed_over: Vec<PassedOver>,
}

/// The note `next` and `goal next` give when nothing is ready.
pub fn none_ready() -> Diagnostic {
    Diagnostic::new(Code::NodeNoneReady, Severity::Info, "no work item is ready")
        .with_hint(format!("create one with `{BIN} new task \"...\"`"))
}

/// [`none_ready`] for an answer that passed items over: they're the work,
/// held, and each one's reason (and a withdrawn one's `reopen` command)
/// says what frees it.
pub fn none_ready_held(passed_over: &[PassedOver]) -> Diagnostic {
    if passed_over.is_empty() {
        return none_ready();
    }
    let hint = match passed_over.iter().find_map(|p| p.reopen.as_deref()) {
        Some(reopen) => format!(
            "`passed_over` says what holds each; a withdrawn one reopens with its `reopen` \
             command, such as `{reopen}`"
        ),
        None => "`passed_over` says what holds each".to_owned(),
    };
    Diagnostic::new(
        Code::NodeNoneReady,
        Severity::Info,
        format!(
            "no work item is ready: {} {} held",
            passed_over.len(),
            if passed_over.len() == 1 { "is" } else { "are" }
        ),
    )
    .with_hint(hint)
}

/// `goal current`.
#[derive(Debug, serde::Deserialize, Serialize, JsonSchema)]
pub struct GoalCurrentData {
    /// The active goal; absent when none is.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<NodeRecord>")]
    pub goal: Option<Value>,
    /// Active leases on items in the goal's scope.
    pub leases: Vec<LeaseRecord>,
    /// Every goal being pursued, by id: one `status: progress`, one whose
    /// `goal_state` is `active`, and one an agent definition's `goal`
    /// names, unless it's done or achieved.
    pub goals: Vec<PursuedGoal>,
    /// Which graph answered.
    pub source: GoalSource,
}

/// One goal `goal current` lists as pursued.
#[derive(Debug, Clone, serde::Deserialize, Serialize, JsonSchema)]
pub struct PursuedGoal {
    #[schemars(with = "NodeRecord")]
    pub goal: Value,
    /// Its next actionable item, as `goal next` picks it for the first of
    /// `actors` that gets one, else for the caller; absent when none is
    /// ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<NodeRecord>")]
    pub next: Option<Value>,
    /// The agents whose definitions name this goal, by name.
    pub actors: Vec<String>,
}

/// `goal next`.
#[derive(Debug, serde::Deserialize, Serialize, JsonSchema)]
pub struct GoalNextData {
    #[schemars(with = "NodeRecord")]
    pub goal: Value,
    /// The item to work on; absent when none is ready.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<NodeRecord>")]
    pub node: Option<Value>,
    /// The goal's ready items it didn't offer because a review holds them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passed_over: Vec<PassedOver>,
    /// Which graph answered.
    pub source: GoalSource,
}

/// Which graph `goal current` and `goal next` read.
#[derive(Debug, Clone, Default, serde::Deserialize, Serialize, JsonSchema)]
pub struct GoalSource {
    /// `graph`: the commit the coordinator's graph authority reads (the
    /// graph ref in ref mode, the registered graph checkout's HEAD in
    /// checkout mode), whichever checkout runs the command. `worktree`:
    /// this checkout's own graph folder, asked for with `--from-worktree`,
    /// or where this checkout's own HEAD is the authority (no graph
    /// checkout is registered). Run inside the registered graph checkout,
    /// `graph` reads its HEAD, so edits there count once committed.
    pub read: String,
    /// Where the commit came from, as the authority names it
    /// (`graph:<ref>@<sha12>`, `checkout:<name>@<sha12>`); absent for a
    /// worktree read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

impl GoalSource {
    pub fn worktree() -> Self {
        Self {
            read: "worktree".into(),
            from: None,
        }
    }

    pub fn graph(from: &str) -> Self {
        Self {
            read: "graph".into(),
            from: Some(from.to_owned()),
        }
    }
}

/// Where `goal current` and `goal next` read the graph from (its
/// `--from-worktree` flag, and the ref-mode gate's authority).
#[derive(Debug, Clone)]
pub enum GoalRead {
    /// The authority's graph: ref mode's bound graph ref (`root` is its
    /// cache, read as the source the gate named), or checkout mode's
    /// authority commit.
    Graph { bound: Option<String> },
    /// This checkout's own graph folder (`--from-worktree`). `ref_mode`
    /// refuses it: a ref-mode checkout's `.mdkg` is never the graph.
    Worktree { ref_mode: bool },
}

/// The config and index `goal current` and `goal next` read, and which
/// graph that is. In checkout mode, a checkout that isn't the authority
/// reads the authority's commit in-process, so a candidate worktree that
/// hasn't merged main gets the same queue as the graph checkout. The
/// paths are the graph root's, as a worktree read gives them.
pub fn goal_graph(
    root: &Path,
    opened: bool,
    read: &GoalRead,
) -> Result<(Config, Index, GoalSource), GraphError> {
    let worktree = |source: GoalSource| {
        let config = config::load(root)?;
        let index = index::build(root, &config)?;
        Ok((config, index, source))
    };
    let bound = match read {
        GoalRead::Worktree { ref_mode: false } => {
            return worktree(GoalSource::worktree());
        }
        GoalRead::Worktree { ref_mode: true } => {
            return Err(GraphError::usage(
                Code::UsageInvalidArguments,
                "--from-worktree reads a checkout-mode graph; this clone's graph is its graph ref",
            )
            .with_hint("drop --from-worktree: the graph ref is the only graph here"));
        }
        GoalRead::Graph { bound } => bound,
    };
    // Ref mode: `root` is the graph ref's cache, bound at its tip.
    if let Some(from) = bound {
        return worktree(GoalSource::graph(from));
    }
    // No repository (`goal current` only): there's no authority to read.
    if !opened {
        return worktree(GoalSource::worktree());
    }
    // Reading this checkout's graph instead takes `--from-worktree`: an
    // authority that can't be read is an error, never a quiet fallback.
    let found = mdkg_session::orchestration::authority_graph_checked(root).map_err(|e| {
        let e = e.into_graph_error();
        let hint = format!(
            "`--from-worktree` reads this checkout's own graph instead ({})",
            e.diagnostic
                .hint
                .as_deref()
                .unwrap_or("fix the graph checkout first")
        );
        e.with_hint(hint)
    })?;
    let Some(found) = found else {
        return worktree(GoalSource::worktree());
    };
    // With no graph checkout registered, this checkout's own HEAD is the
    // authority, and its files are that graph with any edits not yet
    // committed.
    if found.authority.source.starts_with("checkout:HEAD@") {
        return worktree(GoalSource::worktree());
    }
    // Machine-local work (`work.committed: none`): goals and the rest of
    // the graph come from the authority's commit, and the work nodes from
    // the one store folder every checkout reads, as a worktree read finds
    // them.
    let (config, index) = crate::graph_ref::committed_graph(
        root,
        &found.top,
        &found.authority.commit,
        &found.graph_root,
        &found.dir,
    )?;
    Ok((config, index, GoalSource::graph(&found.authority.source)))
}

/// The goals agent definitions name: each resolved goal's qid with the
/// agents naming it, and a warning for each `goal` that names no goal.
pub fn named_goals(
    index: &Index,
    named: &BTreeMap<String, String>,
) -> (BTreeMap<String, Vec<String>>, Vec<Diagnostic>) {
    let mut by_goal: BTreeMap<String, Vec<String>> = Default::default();
    let mut warnings = Vec::new();
    for (agent, handle) in named {
        match resolve_noted(index, handle, None).0 {
            Resolution::Ok(qid) if index.get(&qid).is_some_and(|n| n.node_type == "goal") => {
                by_goal.entry(qid).or_default().push(agent.clone());
            }
            _ => warnings.push(
                Diagnostic::warning(
                    Code::GoalNotGoal,
                    format!("agent {agent}'s definition names a goal that isn't a goal node here"),
                )
                .with_hint(format!("`{BIN} list --type goal` lists the goals")),
            ),
        }
    }
    (by_goal, warnings)
}

/// The workspace's focus among the active goals: one no agent's
/// definition names comes before a lane's own, each by id.
pub fn focus<'a>(
    active: &[&'a IndexNode],
    named: &BTreeMap<String, Vec<String>>,
) -> Option<&'a IndexNode> {
    active
        .iter()
        .find(|g| !named.contains_key(&g.qid))
        .or(active.first())
        .copied()
}

/// A goal's `goal_state` field.
pub fn goal_state(n: &IndexNode) -> Option<&str> {
    n.attributes.get("goal_state").and_then(|v| v.as_str())
}

/// The active goals, by id.
pub fn active_goals(index: &Index) -> Vec<&IndexNode> {
    let mut goals: Vec<&IndexNode> = index
        .nodes
        .iter()
        .filter(|n| n.node_type == "goal" && goal_state(n) == Some("active"))
        .collect();
    goals.sort_by(|a, b| a.qid.cmp(&b.qid));
    goals
}

/// `next`'s request: the CLI's arguments.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NextRequest {
    /// Follow this node's `next` chain to the first item that's ready.
    #[serde(default)]
    pub id: Option<String>,
}

/// `goal current`'s request: the CLI's flags.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalCurrentRequest {
    /// Read this checkout's own graph folder, not the authority's commit.
    #[serde(default, deserialize_with = "crate::records::flag")]
    pub from_worktree: bool,
}

/// `goal next`'s request: the CLI's arguments.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GoalNextRequest {
    /// The goal; without one, the goal the actor's definition names, else
    /// the workspace's focus.
    #[serde(default)]
    pub goal: Option<String>,
    /// Read this checkout's own graph folder, not the authority's commit.
    #[serde(default, deserialize_with = "crate::records::flag")]
    pub from_worktree: bool,
}

/// Where a goal read reads from on this call: `--from-worktree`, or the
/// authority's graph. A graph-ref graph's is the graph ref its interface
/// bound, named as the authority names it (`graph:<ref>@<sha12>`).
fn goal_read(lease: &Inputs, from_worktree: bool) -> GoalRead {
    match (&lease.ref_context, from_worktree) {
        (Some(_), true) => GoalRead::Worktree { ref_mode: true },
        (None, true) => GoalRead::Worktree { ref_mode: false },
        (Some(mode), false) => {
            let commit = mode
                .commit
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            GoalRead::Graph {
                bound: Some(format!(
                    "graph:{}@{}",
                    mode.graph.name,
                    commit.get(..12).unwrap_or(&commit)
                )),
            }
        }
        (None, false) => GoalRead::Graph { bound: None },
    }
}

/// An assigning read's view of the coordinator: the view, or, when the store
/// doesn't open, none and the failure. The read then still answers in the
/// hold shape, every item held as unreadable ([`unopened_holds`]), and fails
/// with the store's error ([`with_failure`]), so it's never taken for "nobody
/// holds anything".
fn assigning_view(
    call: &Call,
    notices: &mut Vec<Diagnostic>,
    nodes: &mut [IndexNode],
) -> Result<(Option<View>, Option<GraphError>), GraphError> {
    match crate::view::open(call, notices) {
        Ok(view) => Ok((crate::view::effective_or_fail(Ok(view), nodes)?, None)),
        Err(e) => {
            // Only the store can say a done node settled.
            crate::records::mark_unknown(nodes);
            Ok((None, Some(e)))
        }
    }
}

/// The holds of a read whose store didn't open: every item, as an
/// unreadable ledger's.
fn unopened_holds(e: &GraphError) -> Holds {
    Holds::unreadable(format!(
        "the coordinator store didn't open ({})",
        e.diagnostic.code.as_str()
    ))
}

/// `report`, failed with the store's error when it didn't open: the error
/// first, its exit code, and the hold shape kept as the data.
fn with_failure<T>(mut report: Report<T>, failed: &Option<GraphError>) -> Report<T> {
    if let Some(e) = failed {
        report.failure = Some(e.kind);
        report.diagnostics.insert(0, (*e.diagnostic).clone());
    }
    report
}

/// The record of `n` with its coordinator status.
fn record(view: Option<&View>, n: &IndexNode) -> Option<Value> {
    crate::records::records(view, &[n], &[]).pop()
}

/// Opens review holds for an assigning read, recording any store open error
/// into `failed` so [`with_failure`] refuses the report instead of answering ok.
pub(crate) fn read_holds(call: &Call, repo: &Repo, failed: &mut Option<GraphError>) -> Holds {
    if let Some(e) = failed {
        return unopened_holds(e);
    }
    if let Some(unopened) = Holds::unopened(repo) {
        return unopened;
    }
    match holds_store(call, repo) {
        Ok(holds) => holds,
        Err(e) => {
            let holds = Holds::didnt_open(&e);
            *failed = Some(e);
            holds
        }
    }
}

/// The `node.next` operation: the next ready work item nobody else holds,
/// with its full record; with `id`, the first ready one on that node's
/// `next` chain.
pub(crate) fn next(call: &Call, req: &NextRequest) -> Report<NextData> {
    next_report(call, req).unwrap_or_else(crate::op::failed)
}

fn next_report(call: &Call, req: &NextRequest) -> Result<Report<NextData>, GraphError> {
    next_report_with(call, req, || {})
}

fn next_report_with(
    call: &Call,
    req: &NextRequest,
    between_reads: impl FnOnce(),
) -> Result<Report<NextData>, GraphError> {
    let lease = Inputs::of(call)?;
    let root = call.files()?;
    let config = config::load(root)?;
    let mut index = index::build(root, &config)?;
    let mut notices = Vec::new();
    // `next` hands out work: never as if nobody held anything. A store
    // that doesn't open holds every item, as an unreadable ledger does.
    let (view, mut failed) = assigning_view(call, &mut notices, &mut index.nodes)?;
    between_reads();
    let repo = lease.repo(call.root()).ok();
    // A lease authority that's configured but can't be used fails it, as
    // an unreadable store does: who holds what can't be known.
    // A refusal before the hold shape gives the store's error first, as
    // it did before the hold shape.
    if let Some(repo) = &repo {
        crate::leases::authority::find(repo, &lease.env)
            .map_err(|e| failed.clone().unwrap_or(e))?;
    }
    let prefix = repo.as_ref().map(|r| r.prefix.clone()).unwrap_or_default();
    let actor = match &repo {
        Some(r) => r.actor(lease.actor.clone()),
        None => lease.actor.clone().unwrap_or_else(|| "agent".into()),
    };
    // It picks by local holders: a lease held through an authority isn't
    // seen here.
    let authority = repo
        .as_ref()
        .and_then(|r| crate::leases::status::authority_notice(r, &lease.env));
    // It hands out work, as `goal next` does: an item a review holds isn't
    // offered, and with the ledger unreadable nothing is.
    let holds = match repo.as_ref() {
        Some(r) => read_holds(call, r, &mut failed),
        None => failed.as_ref().map_or_else(Holds::absent, unopened_holds),
    };
    let unverified = holds.unverified(Purpose::Assign);
    let free = |n: &IndexNode| {
        holds
            .hold(n, view.as_ref(), &actor, Purpose::Assign)
            .is_none()
    };
    let answer = |node: Option<Value>,
                  passed_over: Vec<PassedOver>,
                  mut diagnostics: Vec<Diagnostic>,
                  notices: Vec<Diagnostic>| {
        diagnostics.extend(unverified.clone());
        diagnostics.extend(authority.clone());
        diagnostics.extend(notices);
        with_failure(
            Report {
                diagnostics,
                ..Report::ok(NextData { node, passed_over })
            },
            &failed,
        )
    };
    if let Some(id) = &req.id {
        let (node, notes) = crate::entries::env::noted_node(&index, id, "id")
            .map_err(|e| failed.clone().unwrap_or(e))?;
        notices.extend(notes);
        let qid = node.qid.clone();
        // Follow the `next` chain to the first item that's available.
        let mut seen = BTreeSet::new();
        let mut at = index.get(&qid).and_then(|n| n.edges.next.clone());
        while let Some(q) = at.filter(|q| seen.insert(q.clone())) {
            let Some(n) = index.get(&q) else { break };
            if available(&index, n, &config, view.as_ref(), &actor, &prefix) && free(n) {
                return Ok(answer(
                    record(view.as_ref(), n),
                    Vec::new(),
                    Vec::new(),
                    notices,
                ));
            }
            at = n.edges.next.clone();
        }
    }
    let picked = pick(
        &index,
        index.nodes.iter().filter(|n| free(n)),
        &config,
        view.as_ref(),
        &actor,
        &prefix,
    );
    let node = picked.and_then(|n| record(view.as_ref(), n));
    if node.is_some() {
        return Ok(answer(node, Vec::new(), Vec::new(), notices));
    }
    // Nothing offered: the items held back, with what holds each.
    let passed_over: Vec<PassedOver> = index
        .nodes
        .iter()
        .filter(|n| held_eligible(&index, n, &config, &prefix))
        .filter_map(|n| {
            holds
                .hold(n, view.as_ref(), &actor, Purpose::Assign)
                .map(|hold| PassedOver::of(n, hold))
        })
        .collect();
    let empty = vec![none_ready_held(&passed_over)];
    Ok(answer(None, passed_over, empty, notices))
}

/// The `goal.current` operation: the workspace's active goal and the
/// leases inside it, and every goal being pursued with its next item,
/// read from the authority's graph (or this checkout's, with
/// `from_worktree`).
pub(crate) fn current(call: &Call, req: &GoalCurrentRequest) -> Report<GoalCurrentData> {
    current_report(call, req).unwrap_or_else(crate::op::failed)
}

/// The goal each committed agent's definition names, by agent, from the
/// pinned graph authority, as the host's launcher reads it
/// ([`crate::Options::launcher_read`]): the kernel types no launcher
/// field. Every definition is read, and one the launcher refuses is an
/// error that doesn't quote it ([`crate::agents::definition::launcher_refused`]),
/// as is a config whose `agents` isn't an object. A positively absent
/// graph names none, and so does a host with no launcher.
fn committed_goals(call: &Call) -> Result<std::collections::BTreeMap<String, String>, GraphError> {
    let mut named = std::collections::BTreeMap::new();
    let Some(read) = call.host().launcher_read else {
        return Ok(named);
    };
    let Some(authority) = mdkg_session::orchestration::authority_or_absent(call.root())
        .map_err(mdkg_session::RunError::into_graph_error)?
    else {
        return Ok(named);
    };
    crate::agents::definition::check_agents_shape(&authority.config)?;
    for (name, def) in &authority.definitions {
        let goal = read(name, &def.value, def.inline)
            .map_err(|e| crate::agents::definition::launcher_refused(name, e))?;
        if let Some(goal) = goal {
            named.insert(name.clone(), goal);
        }
    }
    Ok(named)
}

fn current_report(
    call: &Call,
    req: &GoalCurrentRequest,
) -> Result<Report<GoalCurrentData>, GraphError> {
    let lease = Inputs::of(call)?;
    // It only reports, so it works where git refuses the repository (with
    // a warning below).
    let opened = lease.repo(call.root()).ok();
    let actor = opened
        .as_ref()
        .map(|r| r.actor(lease.actor.clone()))
        .unwrap_or_default();
    let read = goal_read(&lease, req.from_worktree);
    let (config, mut index, source) = goal_graph(call.files()?, opened.is_some(), &read)?;
    let mut notices = Vec::new();
    // Only reporting: a coordinator that can't be read is warned about.
    let (view, skipped) =
        crate::view::effective_or_warn(crate::view::open(call, &mut notices), &mut index.nodes);
    // A definition authority that can't be read names no goals, with a
    // warning.
    let (named, unread) = match opened.as_ref() {
        None => (Default::default(), None),
        Some(_) => match committed_goals(call) {
            Ok(named) => (named, None),
            Err(e) => {
                let mut d = *e.diagnostic;
                d.severity = Severity::Warning;
                (Default::default(), Some(d))
            }
        },
    };
    let (by_goal, mut named_warnings) = named_goals(&index, &named);
    named_warnings.extend(unread);
    let prefix = opened
        .as_ref()
        .map(|r| r.prefix.clone())
        .unwrap_or_default();
    let holds = opened.as_ref().map(|r| read_holds(call, r, &mut None));
    let mut pursued: Vec<&IndexNode> = index
        .nodes
        .iter()
        .filter(|n| {
            n.node_type == "goal"
                && n.status.as_deref() != Some("done")
                && goal_state(n) != Some("achieved")
                && (n.status.as_deref() == Some("progress")
                    || goal_state(n) == Some("active")
                    || by_goal.contains_key(&n.qid))
        })
        .collect();
    pursued.sort_by(|a, b| a.qid.cmp(&b.qid));
    let pursued: Vec<PursuedGoal> = pursued
        .into_iter()
        .filter_map(|g| {
            let actors = by_goal.get(&g.qid).cloned().unwrap_or_default();
            let scope = goal_scope(&index, g);
            // Each naming actor in turn, then the caller: an item one of
            // them holds is that actor's pick.
            let next = actors
                .iter()
                .chain(std::iter::once(&actor))
                .find_map(|picker| {
                    let candidates = index.nodes.iter().filter(|n| {
                        scope.actionable.contains(&n.qid)
                            && holds.as_ref().is_none_or(|h| {
                                h.hold(n, view.as_ref(), picker, Purpose::Display).is_none()
                            })
                    });
                    pick(&index, candidates, &config, view.as_ref(), picker, &prefix)
                })
                .and_then(|n| record(view.as_ref(), n));
            Some(PursuedGoal {
                goal: record(view.as_ref(), g)?,
                next,
                actors,
            })
        })
        .collect();
    let goals = active_goals(&index);
    let unnamed: Vec<&IndexNode> = goals
        .iter()
        .copied()
        .filter(|g| !by_goal.contains_key(&g.qid))
        .collect();
    let mut diagnostics = skipped;
    diagnostics.extend(named_warnings);
    // Only reporting: with the ledger unreadable, each goal's next item is
    // shown, unverified.
    diagnostics.extend(holds.as_ref().and_then(|h| h.unverified(Purpose::Display)));
    let Some(goal) = focus(&goals, &by_goal) else {
        diagnostics.push(Diagnostic::new(
            Code::GoalNoneActive,
            Severity::Info,
            "no goal is active",
        ));
        diagnostics.extend(notices);
        return Ok(Report {
            diagnostics,
            ..Report::ok(GoalCurrentData {
                goal: None,
                leases: Vec::new(),
                goals: pursued,
                source,
            })
        });
    };
    let scope = goal_scope(&index, goal);
    let leases = view
        .as_ref()
        .map(|v| {
            scope
                .qids
                .iter()
                .filter_map(|q| index.get(q))
                .filter_map(|n| v.holder(&n.path, Some(&n.qid)))
                .map(crate::leases::model::lease_record)
                .collect()
        })
        .unwrap_or_default();
    // Its active node may be in another clone's store.
    diagnostics.extend(mdkg_graph::graph_checks::absent_pointers(&index, goal));
    // A goal an agent's definition names is that lane's own, so it doesn't
    // compete for the workspace's focus.
    if unnamed.len() > 1 {
        diagnostics.push(
            Diagnostic::warning(
                Code::GoalMultipleActive,
                format!(
                    "{} goals are active: {}",
                    unnamed.len(),
                    unnamed
                        .iter()
                        .map(|g| crate::records::display_ref(&g.qid))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
            .with_hint(format!(
                "activate exactly one with `{BIN} goal activate <goal-id>`"
            )),
        );
    }
    diagnostics.extend(notices);
    Ok(Report {
        diagnostics,
        ..Report::ok(GoalCurrentData {
            goal: record(view.as_ref(), goal),
            leases,
            goals: pursued,
            source,
        })
    })
}

/// The goal `goal next` names, refused unless it's a goal node.
pub(crate) fn named_goal(
    index: &Index,
    id: &str,
    notices: &mut Vec<Diagnostic>,
) -> Result<IndexNode, GraphError> {
    let (node, notes) = crate::entries::env::noted_node(index, id, "goal")?;
    notices.extend(notes);
    // The handle was typed, so it isn't echoed in an error.
    if node.node_type != "goal" {
        return Err(crate::record::create::bad(
            Code::GoalNotGoal,
            format!("that node is a {}, not a goal", node.node_type),
        )
        .with_hint(format!("`{BIN} list --type goal` lists the goals")));
    }
    Ok(node.clone())
}

/// Read review rounds without creating or upgrading the store.
fn holds_store(call: &Call, repo: &Repo) -> Result<Holds, GraphError> {
    let settle = settle_ref(repo);
    call.with_read_only_store(|store| Ok(Holds::of_store(store, settle.clone())))?
        .ok_or_else(|| {
            GraphError::failure(
                Code::CoordStoreFailed,
                "this repository has no coordinator store yet",
            )
        })
}

/// The `goal.next` operation: the goal's next ready item for the actor,
/// read from the authority's graph (or this checkout's, with
/// `from_worktree`), and the ready items a lease or a review holds,
/// passed over with the reason.
pub(crate) fn goal_next(call: &Call, req: &GoalNextRequest) -> Report<GoalNextData> {
    goal_next_report(call, req).unwrap_or_else(crate::op::failed)
}

fn goal_next_report(
    call: &Call,
    req: &GoalNextRequest,
) -> Result<Report<GoalNextData>, GraphError> {
    let lease = Inputs::of(call)?;
    let repo = lease.repo(call.root())?;
    let actor = repo.actor(lease.actor.clone());
    let read = goal_read(&lease, req.from_worktree);
    let (config, mut index, source) = goal_graph(call.files()?, true, &read)?;
    let mut notices = Vec::new();
    // It hands out work, so it needs the leases: a store that doesn't open
    // holds every item, as an unreadable ledger does.
    let (view, mut failed) = assigning_view(call, &mut notices, &mut index.nodes)?;
    // With no id, the goal the actor's definition names comes before the
    // workspace's focus. A read that can't answer in the hold shape (no
    // goal to read) fails with the store's error first, as it did before
    // the hold shape.
    let goal = (|| -> Result<IndexNode, GraphError> {
        Ok(match &req.goal {
            Some(id) => named_goal(&index, id, &mut notices)?,
            None => {
                let named = committed_goals(call)?;
                match named.get(&actor) {
                    Some(own) => named_goal(&index, own, &mut notices)?,
                    None => {
                        let (by_goal, _) = named_goals(&index, &named);
                        match focus(&active_goals(&index), &by_goal) {
                            Some(g) => g.clone(),
                            None => active_goals(&index)
                                .first()
                                .map(|g| (*g).clone())
                                .ok_or_else(|| {
                                    GraphError::not_found(Code::GoalNoneActive, "no goal is active")
                                        .with_hint(format!(
                                            "activate one with `{BIN} goal activate <goal-id>`"
                                        ))
                                })?,
                        }
                    }
                }
            }
        })
    })()
    .map_err(|e| failed.clone().unwrap_or(e))?;
    let mut diagnostics = mdkg_graph::graph_checks::absent_pointers(&index, &goal);
    let scope = goal_scope(&index, &goal);
    crate::leases::authority::find(&repo, &lease.env)?;
    let prefix = repo.prefix.clone();
    // One ledger read: an item a lease or a review holds is reported, not
    // offered; with the ledger unreadable, every item is held.
    let holds = read_holds(call, &repo, &mut failed);
    diagnostics.extend(holds.unverified(Purpose::Assign));
    let mut passed_over = Vec::new();
    let candidates: Vec<&IndexNode> = index
        .nodes
        .iter()
        .filter(|n| scope.actionable.contains(&n.qid))
        .filter(
            |n| match holds.hold(n, view.as_ref(), &actor, Purpose::Assign) {
                None => true,
                Some(hold) => {
                    // Available but for what holds it.
                    if held_eligible(&index, n, &config, &prefix) {
                        passed_over.push(PassedOver::of(n, hold));
                    }
                    false
                }
            },
        )
        .collect();
    let picked = pick(
        &index,
        candidates.into_iter(),
        &config,
        view.as_ref(),
        &actor,
        &prefix,
    );
    let goal_record = record(view.as_ref(), &goal).unwrap_or_default();
    let Some(picked) = picked else {
        diagnostics.push(none_ready_held(&passed_over));
        diagnostics.extend(notices);
        return Ok(with_failure(
            Report {
                diagnostics,
                ..Report::ok(GoalNextData {
                    goal: goal_record,
                    node: None,
                    passed_over,
                    source,
                })
            },
            &failed,
        ));
    };
    // The record from the graph just read, with its coordinator status:
    // never this checkout's copy, which may lag.
    let node = record(view.as_ref(), picked);
    // It picks by local holders, like `next`.
    diagnostics.extend(crate::leases::status::authority_notice(&repo, &lease.env));
    diagnostics.extend(notices);
    Ok(with_failure(
        Report {
            diagnostics,
            ..Report::ok(GoalNextData {
                goal: goal_record,
                node,
                passed_over,
                source,
            })
        },
        &failed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    const TASK: &str = "task-0192f3a4-0000-7000-8000-00000000c113";

    /// A git checkout holding a graph with one `todo` task tagged `tags`,
    /// removed when dropped.
    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(
                self.0.join(".git/mdkg"),
                std::fs::Permissions::from_mode(0o755),
            );
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Fixture {
        fn new(tags: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-readyhold-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
            let dir = std::fs::canonicalize(dir).unwrap();
            std::fs::write(
                dir.join(".mdkg/config.json"),
                r#"{"schema_version": 3, "format_version": "0.7", "graph_id": "0192f3a0-0000-7000-8000-000000000000"}"#,
            )
            .unwrap();
            std::fs::write(
                dir.join(".mdkg/work/task.md"),
                format!(
                    "---\nid: {TASK}\ntype: task\ntitle: A task\nstatus: todo\ntags: [{tags}]\n\
                     created: 2026-11-18T00:00:00.000Z\nupdated: 2026-11-18T00:00:00.000Z\n---\nBody.\n"
                ),
            )
            .unwrap();
            crate::test_git::init(&dir, "main");
            Self(dir)
        }

        fn repo(&self) -> Repo {
            Repo::open(&self.0, None, None).unwrap()
        }

        fn store_path(&self) -> PathBuf {
            self.0.join(".git/mdkg/coord.sqlite")
        }

        fn open(&self) -> Result<Store, GraphError> {
            std::fs::create_dir_all(self.store_path().parent().unwrap()).unwrap();
            Store::open(&self.store_path(), 1000)
                .map_err(|e| GraphError::failure(Code::CoordStoreFailed, e.to_string()))
        }

        fn node(&self) -> IndexNode {
            let config = config::load(&self.0).unwrap();
            let index = index::build(&self.0, &config).unwrap();
            index.nodes.into_iter().find(|n| n.id == TASK).unwrap()
        }
    }

    /// The batch a reopen command feeds `batch --data-file -`, as the shell
    /// gives it: the command run by `/bin/sh` with `cat` in mdkg's place.
    fn reopen_batch(reopen: &str) -> Value {
        let tail = format!(" | {BIN} batch --data-file -");
        let head = reopen
            .strip_suffix(&tail)
            .unwrap_or_else(|| panic!("{reopen}"));
        let dir = std::env::temp_dir().join(format!("mdkg-reopen-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("{head} | cat")])
            .current_dir(&dir)
            .output()
            .unwrap();
        let made = std::fs::read_dir(&dir).unwrap().count();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success(), "{reopen}");
        assert_eq!(made, 0, "the shell ran graph text: {reopen}");
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {reopen}"))
    }

    fn reason(holds: &Holds, n: &IndexNode, purpose: Purpose) -> Option<String> {
        holds.hold(n, None, "lane-a", purpose).map(|h| h.reason)
    }

    /// No store was ever made: nothing is held, and nothing is opened.
    #[test]
    fn a_missing_ledger_holds_nothing() {
        let fx = Fixture::new("");
        let holds = Holds::read(&fx.repo(), || panic!("a missing store isn't opened"));
        assert_eq!(holds.ledger(), &Ledger::Missing);
        assert!(!fx.store_path().exists(), "the read made no store");
        let n = fx.node();
        assert_eq!(reason(&holds, &n, Purpose::Assign), None);
        assert_eq!(reason(&holds, &n, Purpose::Display), None);
        assert!(holds.unverified(Purpose::Assign).is_none());
        assert_eq!(Holds::absent().ledger(), &Ledger::Missing);
    }

    /// A store that opened and read: nothing holds an item no review names.
    #[test]
    fn a_readable_ledger_holds_only_what_a_review_holds() {
        let fx = Fixture::new("");
        drop(fx.open().unwrap());
        let holds = Holds::read(&fx.repo(), || fx.open());
        assert_eq!(holds.ledger(), &Ledger::Read);
        let n = fx.node();
        assert_eq!(reason(&holds, &n, Purpose::Assign), None);
        assert!(holds.unverified(Purpose::Assign).is_none());
        assert!(holds.unverified(Purpose::Display).is_none());
    }

    /// The store exists but doesn't open, or opens and its review rounds
    /// don't read, or its file can't even be checked: an assigning caller
    /// is given a hold for every item, a display caller sees the item with
    /// a warning that it's unverified.
    #[test]
    fn an_unreadable_ledger_holds_every_item_for_an_assigning_caller() {
        let fx = Fixture::new("");
        let n = fx.node();
        drop(fx.open().unwrap());
        let check = |holds: &Holds| {
            assert!(
                matches!(holds.ledger(), Ledger::Unreadable(_)),
                "{:?}",
                holds.ledger()
            );
            assert_eq!(
                reason(holds, &n, Purpose::Assign).as_deref(),
                Some("review history unreadable")
            );
            assert_eq!(reason(holds, &n, Purpose::Display), None);
            for purpose in [Purpose::Assign, Purpose::Display] {
                let d = holds.unverified(purpose).expect("a warning");
                assert_eq!(d.code, Code::GoalLedgerUnreadable);
                assert_eq!(d.severity, Severity::Warning);
            }
        };
        // The store doesn't open.
        let holds = Holds::read(&fx.repo(), || {
            Err(GraphError::failure(Code::CoordStoreFailed, "refused"))
        });
        check(&holds);
        let Ledger::Unreadable(why) = holds.ledger() else {
            unreachable!()
        };
        assert!(why.contains("coord.store_failed"), "{why}");
        // It opens, but its review rounds don't read: a review row whose
        // data isn't text.
        rusqlite::Connection::open(fx.store_path())
            .unwrap()
            .execute_batch(
                "INSERT INTO entries (node_uuid, entry_id, kind, state, title, data, \
                 opened_ms, updated_ms) VALUES ('0192f3a4-0000-7000-8000-00000000c118', \
                 'V1', 'review', 'requested', 'r', jsonb('{}'), 0, 0)",
            )
            .unwrap();
        let holds = Holds::read(&fx.repo(), || fx.open());
        check(&holds);
        assert_eq!(
            holds.ledger(),
            &Ledger::Unreadable("the coordinator store's review rounds didn't read".into())
        );
        // A completed round whose data is text SQLite's JSON takes (JSON5)
        // but isn't JSON: its head can't be read.
        let conn = rusqlite::Connection::open(fx.store_path()).unwrap();
        conn.execute_batch(
            "DELETE FROM entries; INSERT INTO entries (node_uuid, entry_id, kind, state, title, \
             data, opened_ms, updated_ms) VALUES ('0192f3a4-0000-7000-8000-00000000c118', 'V1', \
             'review', 'closed', 'r', '{range: {sha: ''abc''}, request: ''r1''}', 0, 0)",
        )
        .unwrap();
        drop(conn);
        let holds = Holds::read(&fx.repo(), || fx.open());
        check(&holds);
        // The file is there but empty (cut short, no log to recover): never
        // opened, so never made again by the read.
        let wal = |end: &str| {
            let mut p = fx.store_path().into_os_string();
            p.push(end);
            PathBuf::from(p)
        };
        std::fs::write(fx.store_path(), b"").unwrap();
        let _ = std::fs::remove_file(wal("-wal"));
        let _ = std::fs::remove_file(wal("-shm"));
        let holds = Holds::read(&fx.repo(), || panic!("an empty store isn't opened"));
        check(&holds);
        assert_eq!(std::fs::metadata(fx.store_path()).unwrap().len(), 0);
        assert!(crate::store::uninitialized(&fx.store_path()).unwrap());
        // Its folder can't be searched, so whether the file is there isn't
        // known: never read as missing.
        let folder = fx.store_path().parent().unwrap().to_path_buf();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unchecked = fx.store_path().try_exists();
        let holds = Holds::read(&fx.repo(), || panic!("an unchecked store isn't opened"));
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Running as root, the folder is searched anyway.
        if unchecked.is_err() {
            check(&holds);
        }
    }

    /// An archived, folded or superseded task is held from every caller,
    /// with the command that reopens it, which takes off every withdrawing
    /// tag and nothing else; a tag that only starts with the word doesn't
    /// withdraw.
    #[test]
    fn archived_folded_and_superseded_tasks_are_held_until_reopened() {
        for (tags, want, untag) in [
            (
                "process, archived-2026-11-16",
                "archived",
                vec!["archived-2026-11-16"],
            ),
            ("archive", "archived", vec!["archive"]),
            (
                "archived-realign1117",
                "archived",
                vec!["archived-realign1117"],
            ),
            ("folded-into-672d", "folded", vec!["folded-into-672d"]),
            // Graph text the shell must never read as syntax.
            (
                "archived-peer's-$(touch pwned)-`id`-\\n",
                "archived",
                vec!["archived-peer's-$(touch pwned)-`id`-\\n"],
            ),
            (
                "superseded, later-follow-up, archived-x",
                "superseded",
                vec!["superseded", "archived-x"],
            ),
        ] {
            let fx = Fixture::new(tags);
            let n = fx.node();
            let w = withdrawn(&n).unwrap_or_else(|| panic!("{tags}: withdrawn"));
            assert_eq!(w.reason, want, "{tags}");
            assert_eq!(w.tags, untag, "{tags}");
            assert_eq!(
                reopen_batch(&w.reopen),
                serde_json::json!({"edits": [{"node": TASK, "untag": untag}]}),
                "{tags}"
            );
            let holds = Holds::absent();
            for purpose in [Purpose::Assign, Purpose::Display] {
                let hold = holds.hold(&n, None, "lane-a", purpose).expect("held");
                assert_eq!(hold.reason, want);
                assert_eq!(hold.reopen.as_deref(), Some(w.reopen.as_str()));
            }
            let config = config::load(&fx.0).unwrap();
            let index = index::build(&fx.0, &config).unwrap();
            assert!(
                !available(&index, &n, &config, None, "lane-a", ""),
                "{tags}"
            );
        }
        for tags in [
            "",
            "archivedness",
            "later-follow-up",
            "unfolded",
            "deferred-moved",
        ] {
            let fx = Fixture::new(tags);
            let n = fx.node();
            assert_eq!(withdrawn(&n), None, "{tags}");
            let config = config::load(&fx.0).unwrap();
            let index = index::build(&fx.0, &config).unwrap();
            assert!(available(&index, &n, &config, None, "lane-a", ""), "{tags}");
        }
    }

    /// `next` uses the non-upgrading, non-creating read-only hold reader and
    /// propagates its refusal if a schema-8 store appears strictly between
    /// `assigning_view` (which saw no store) and `Holds::read`; the store stays
    /// byte-identical with no backup copies, no work is offered, and a
    /// disappearing store is never recreated.
    #[test]
    fn next_hold_reader_refuses_schema_8_appearing_between_view_and_hold_reads() {
        let fx = Fixture::new("");
        let kernel = crate::Kernel::new(crate::Options::default());
        let op = crate::find("node.next").expect("node.next row");
        let graph = kernel
            .open_for(
                &fx.0,
                crate::OpenOptions::default().allow_store_upgrade(true),
                op,
                &crate::CallInputs::default(),
            )
            .expect("store-less open_for");
        let call = graph
            .call(crate::Caller {
                actor: Some("lane-a".into()),
                ..crate::Caller::this_process()
            })
            .expect("call");

        let store_path = fx.store_path();
        let pre_copies = || {
            std::fs::read_dir(store_path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".pre-"))
                .collect::<Vec<_>>()
        };

        // `assigning_view` runs first on a store-less repo (`Ok((None, None))`);
        // then `between_reads` installs a 0.7.6 schema-8 store before `Holds::read`.
        let mut before = Vec::new();
        let report = next_report_with(&call, &NextRequest::default(), || {
            assert!(!store_path.exists(), "view must have seen no store");
            std::fs::create_dir_all(store_path.parent().unwrap()).unwrap();
            drop(Store::open(&store_path, 1_000).unwrap());
            rusqlite::Connection::open(&store_path)
                .unwrap()
                .execute("UPDATE meta SET value = '8' WHERE key = 'schema'", [])
                .unwrap();
            before = std::fs::read(&store_path).unwrap();
        })
        .expect("next_report_with returns Report with failure");

        assert_eq!(
            report.failure,
            Some(mdkg_graph::ErrorKind::Failure),
            "must fail instead of exiting 0 with empty work: {:?}",
            report.diagnostics
        );
        assert_eq!(report.diagnostics[0].code, Code::CoordStoreFailed);
        assert!(
            report.data.as_ref().and_then(|d| d.node.as_ref()).is_none(),
            "no work may be offered when hold read refuses schema 8"
        );
        assert_eq!(std::fs::read(&store_path).unwrap(), before);
        assert!(pre_copies().is_empty());

        // If the store disappears before `holds_store` opens, nothing is recreated.
        std::fs::remove_file(&store_path).unwrap();
        let err = holds_store(&call, &fx.repo()).unwrap_err();
        assert_eq!(err.diagnostic.code, Code::CoordStoreFailed);
        assert!(
            !store_path.exists(),
            "holds_store must never recreate store"
        );
    }
}
