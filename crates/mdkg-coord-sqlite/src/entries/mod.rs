//! The ledger: small, durable, typed entries on a node, each with a lifecycle
//! tied to git SHAs.
//!
//! - **Entries.** Questions, decisions, findings, issues, review rounds and
//!   requirement states, keyed by the node's UUID, so a retype or a move of
//!   the node file keeps them. Ids are per node and per kind letter (`F3`),
//!   allocated inside the write transaction and never reused; a
//!   requirement's entry takes the requirement's own id (`R2`).
//! - **Transitions.** Every op is checked, in this order, against the entry
//!   it names, then "Who may do what" (keyed on the actor's [`Class`]), then
//!   the kind's state machine, then the SHAs it cites. A refused op writes
//!   nothing: no row, no record.
//! - **Records.** Each change writes one `entry_events` row and one log
//!   record (`entry.open` or `entry.change`) in the same transaction. The
//!   record carries the entry's whole state after the change as a
//!   `snapshot`, without its texts: titles, texts and notes enter the log
//!   only as digests, like message bodies.
//! - **Untrusted text.** Titles and texts are data. The mail secret filter
//!   is the caller's (the CLI runs it before any op reaches the store); here
//!   they are only bounded.
//! - **Trust.** The class rules are guard rails inside one trust domain
//!   (API v1, "The trust model"): actor names are believed. They stop
//!   accidents and quoted-text injection, not a hostile actor.

use std::collections::BTreeSet;

use mdkg_format::actor::is_person;
use mdkg_session::Role;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::ledger::{NodeLink, check_entry_id};
use crate::store::StoreError;
use op::Op;
use rounds::{VERIFY_BASE, VERIFY_GRAPH, VERIFY_HEAD, VERIFY_NO_CLOSED, VERIFY_OPEN};
use rows::lease_on;

mod apply;
pub mod batch;
pub mod close;
mod fixes;
pub mod gate;
pub mod landing;
pub mod op;
pub(crate) mod opening;
pub mod reads;
mod reply;
mod reqs;
pub mod rounds;
mod rows;
mod rules;
pub mod section;
pub mod settle;
mod store_api;
pub use batch::{GateBatch, GateQuery, LandingBatch, LandingQuery};
pub use store_api::FixPreflight;
#[cfg(test)]
mod tests;
pub mod withdraw;

/// A title's bounds, in bytes.
pub const TITLE_MAX: usize = 200;

/// A text's (or a note's) bound, in bytes.
pub const TEXT_MAX: usize = 4 * 1024;

/// A finding with no severity is taken as this one, so a reviewer who
/// leaves it out never lets a finding past the gate.
pub const DEFAULT_SEVERITY: &str = "major";

/// The code review rounds a node takes before a person must override,
/// when the graph's committed config sets no
/// `coordination.reviews.round_cap` ([`Env::round_cap`]). The 2026-11-17
/// review policy sets two reviews per candidate, in sequence.
pub const DEFAULT_ROUND_CAP: usize = 2;

fn ms(v: i64) -> u64 {
    u64::try_from(v).unwrap_or_default()
}

fn sql(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// An entry's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Question,
    Decision,
    Finding,
    Issue,
    Review,
    Req,
}

impl Kind {
    pub const ALL: [Kind; 6] = [
        Kind::Question,
        Kind::Decision,
        Kind::Finding,
        Kind::Issue,
        Kind::Review,
        Kind::Req,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Question => "question",
            Kind::Decision => "decision",
            Kind::Finding => "finding",
            Kind::Issue => "issue",
            Kind::Review => "review",
            Kind::Req => "req",
        }
    }

    /// The letter its ids start with.
    pub fn letter(self) -> char {
        match self {
            Kind::Question => 'Q',
            Kind::Decision => 'D',
            Kind::Finding => 'F',
            Kind::Issue => 'I',
            Kind::Review => 'V',
            Kind::Req => 'R',
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// The kind an entry id names, by its letter.
    pub fn of_id(id: &str) -> Option<Self> {
        let letter = id.chars().next()?;
        Self::ALL.into_iter().find(|k| k.letter() == letter)
    }

    /// Whether `state` is one of this kind's terminal states.
    pub fn is_terminal(self, state: &str) -> bool {
        match self {
            Kind::Question => matches!(state, "closed" | "withdrawn" | "moved"),
            Kind::Decision => matches!(state, "superseded" | "rejected"),
            Kind::Finding => matches!(
                state,
                "verified" | "closed" | "residual" | "duplicate" | "outdated"
            ),
            Kind::Issue => matches!(state, "resolved" | "residual" | "moved"),
            Kind::Review => state == "closed",
            Kind::Req => state == "waived",
        }
    }
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An actor's ledger authorization class, derived from the agent definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// An agent whose definition has `role: "worker"`.
    Worker,
    /// An agent whose definition has `role: "reviewer"`.
    Reviewer,
    /// A `human:*` actor.
    Person,
    /// On node N: an actor that isn't `human:*`, named as the
    /// `reports_to` of N's worker, an agent other than itself, and holding
    /// no live lease on N. Judged per node, inside the
    /// op's write transaction ([`Env::definitions`]).
    Coordinator,
    Other,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Worker => Role::Worker.as_str(),
            Class::Reviewer => Role::Reviewer.as_str(),
            Class::Person => "person",
            Class::Coordinator => "coordinator",
            Class::Other => "other",
        }
    }

    /// The ledger write classes this actor class can use where it
    /// applies. Individual operations also check node and entry state.
    pub fn write_classes(self) -> impl Iterator<Item = &'static str> {
        rules::Rule::ALL
            .into_iter()
            .filter(move |&rule| rules::allowed(self, rule))
            .map(rules::Rule::as_str)
    }

    /// The class of `actor` by its own definition, given every agent
    /// definition the graph branch commits: never `Coordinator`, which is
    /// judged per node ([`class_on`](rules::class_on)).
    pub fn of(actor: &str, agents: &[AgentFacts]) -> Self {
        if is_person(actor) {
            return Class::Person;
        }
        match agents.iter().find(|a| a.name == actor) {
            Some(agent) => match agent.role.as_deref().and_then(Role::parse) {
                Some(Role::Reviewer) => Class::Reviewer,
                Some(Role::Worker) => Class::Worker,
                None => Class::Other,
            },
            None => Class::Other,
        }
    }

    /// The agents whose definitions name `actor` as their `reports_to`.
    pub fn subordinates(actor: &str, agents: &[AgentFacts]) -> Vec<String> {
        agents
            .iter()
            .filter(|a| a.name != actor && a.reports_to.as_deref() == Some(actor))
            .map(|a| a.name.clone())
            .collect()
    }
}

impl std::fmt::Display for Class {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What an agent definition says that classes depend on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentFacts {
    pub name: String,
    pub role: Option<String>,
    pub reports_to: Option<String>,
}

/// Lease facts read inside a refused op's transaction, scoped to its node's
/// graph folder. Diagnostic context only; never used to grant a class.
#[derive(Debug)]
pub struct ClassRefusal {
    pub node: String,
    pub live_holder: Option<String>,
    pub most_recent_worker: Option<String>,
}

/// Why an entry read or write failed. Nothing here echoes an entry's or
/// an op's text: only ids, states, field names, actor names, classes and SHAs.
#[derive(Debug)]
pub enum EntryError {
    Store(StoreError),
    /// An op object that doesn't parse; names the field or the reason.
    BadOp(String),
    /// A head-checked op ([`op::Action::checks_head`]) names its node, in
    /// the field given, by a handle other than the node's full canonical
    /// id: refused before any node is read.
    ShortHandle(String),
    /// A title or text out of bounds; names which.
    BadText(&'static str),
    /// No entry has this path (`<node-id>#F3`).
    NotFound(String),
    /// An entry named without a node, where no node is implied.
    NoNode,
    /// A node handle that doesn't resolve.
    NodeNotFound(String),
    /// Resolving the graph failed before a requirement could be judged.
    Graph(mdkg_format::Code, String),
    /// The entry's state doesn't allow this op.
    BadTransition {
        entry: String,
        state: String,
        op: String,
    },
    /// The op cites evidence for an earlier or unbound requirement.
    StaleRequirement {
        entry: String,
        state: String,
        op: &'static str,
    },
    /// The actor's class may not make this op.
    NotAllowed {
        class: Class,
        op: String,
    },
    /// A class refusal with the node's lease facts from the same transaction.
    NotAllowedOnNode {
        class: Class,
        op: String,
        context: Box<ClassRefusal>,
    },
    /// A typed round cap override without a person's decision.
    RoundCapNeedsPerson,
    /// A requirement's attestation naming commit `commit` that the head
    /// `at` where a review last judged it unmet already holds, or, with
    /// `at` none, after an unmet verdict that names no head: only a
    /// fix made after the verdict can answer it.
    FixBeforeVerdict {
        entry: String,
        commit: String,
        at: Option<String>,
    },
    /// A finding recorded by its fixer's attestation naming fix commit
    /// `commit` that head `at` of `round`, the node's last closed review
    /// round, already holds, or, with `round` none, on a node with no closed
    /// round: a fix answers a review it came after.
    FixBeforeReview {
        node: String,
        commit: Option<String>,
        round: Option<(String, String)>,
    },
    /// A reopen whose reviewed SHA doesn't hold the fix.
    FixAfterRange {
        entry: String,
        fix: String,
        at: String,
    },
    /// A verify whose SHA doesn't hold the fix.
    NotCovered {
        entry: String,
        fix: String,
        at: String,
    },
    /// A verify at a SHA where the fix is undone: some fix commit's paths
    /// all read there as at that commit's first parent.
    FixAbsent {
        entry: String,
        commit: String,
        at: String,
    },
    /// A `review.complete` whose range isn't its round's.
    RangeMismatch {
        entry: String,
    },
    /// A `findings` verdict with no finding the completing reviewer
    /// opened, reopened or seconded on the node since the round opened.
    VerdictUnbacked {
        entry: String,
    },
    /// A reviewer's verdict, round completion or verify given from a
    /// checkout whose HEAD isn't the head it names: the review read other
    /// code than the request's (a stale reviewer checkout).
    HeadMismatch {
        entry: String,
        request: String,
        checkout: String,
    },
    /// A SHA that isn't in the repository, or isn't unique.
    UnknownCommit(String),
    /// Git couldn't answer.
    Git(String),
    /// The actor's class can't be judged, so the op is refused. The graph
    /// ref is missing or holds a definition
    /// that doesn't validate, a running agent's saved launcher spec
    /// differs from its committed `role` or `reports_to` (names the
    /// `<agent>.<field>`s), or a turn record can't be read.
    Unclassed(String),
    /// More walks of review rounds than are judged: coverage is refused
    /// rather than computed without a bound.
    WalkLimit(usize),
    /// A review round past the node's cap ([`RoundCount`](rounds::RoundCount): the graph's
    /// cap of code rounds, abandoned, withdrawn and verify rounds not
    /// counted, plus one per person's override). The 2026-11-17 review
    /// policy sets two reviews per candidate by default.
    RoundCap {
        node: String,
        /// The code rounds the node already has, abandoned, withdrawn and
        /// verify rounds not counted.
        rounds: usize,
        /// The persons' overrides of the cap on the node.
        overrides: usize,
        /// The graph's cap ([`Env::round_cap`]).
        cap: usize,
    },
    /// A review request marked `verify` whose round isn't a verify round:
    /// `why` says which condition it misses, in fixed words
    /// ([`check_verify`](rounds::check_verify)).
    VerifyRefused {
        node: String,
        why: &'static str,
    },
    ReopenOutOfScope {
        entry: String,
        round: String,
    },
    /// A review round that can't be withdrawn (`review.withdraw`): not a
    /// routing request's round, no longer untaken, or a successor that
    /// doesn't match it; `why` says which, in fixed words.
    NotWithdrawable {
        entry: String,
        why: &'static str,
    },
    /// A review round already withdrawn: a reply, import, completion or
    /// relay on it, or a withdrawal naming another successor than the one
    /// it went to.
    RoundWithdrawn {
        entry: String,
        /// The request of the round it went to.
        successor: Option<String>,
    },
    /// A re-point of a finding's fix (`fix` with `repoint`) that would
    /// change what was fixed.
    RepointRefused(Box<RepointRefusal>),
    /// A fix's declared path its commit `commit` didn't change (`fix`
    /// `paths`); a verify's watch scope (`confirm_fix_paths`) leaving out
    /// a path the fix declared, or adding one head `commit` doesn't hold;
    /// or a fix commit no path of the scope names (`fix_paths`).
    ScopeRefused {
        entry: String,
        field: &'static str,
        path: String,
        commit: Option<String>,
    },
}

/// [`EntryError::RepointRefused`]'s facts: finding `entry`'s fix commit
/// `from` and the commit `to` it was to move to. `why` is
/// [`REPOINT_NOT_FIX`], [`REPOINT_SAME`], [`REPOINT_TREE`] or [`REPOINT_SCOPE`], with
/// `trees` (`from`'s, then `to`'s) for the last.
#[derive(Debug)]
pub struct RepointRefusal {
    pub entry: String,
    pub from: String,
    pub to: String,
    pub why: &'static str,
    pub trees: Option<(String, String)>,
}

/// [`EntryError::RepointRefused`]'s reasons: `from` isn't one of the
/// finding's fix commits, `to` is `from`, or their trees differ.
pub const REPOINT_NOT_FIX: &str = "not_a_fix_commit";
pub const REPOINT_SAME: &str = "same_commit";
pub const REPOINT_TREE: &str = "tree_differs";
/// `to` doesn't change every path the finding declared for `from`, or
/// the finding's verification holds a narrowed scope and `to` changes
/// other paths than `from`: it's reopened and verified again.
pub const REPOINT_SCOPE: &str = "scope_differs";

impl EntryError {
    /// The diagnostic code; `None` for a store failure, which the
    /// caller reports as it reports any.
    pub fn code(&self) -> Option<&'static str> {
        Some(match self {
            Self::Store(_) => return None,
            Self::BadOp(_) | Self::ShortHandle(_) | Self::ScopeRefused { .. } => "entry.bad_op",
            Self::BadText(_) => "entry.bad_text",
            Self::NotFound(_) => "entry.not_found",
            Self::NoNode => "entry.no_node",
            Self::NodeNotFound(_) => "node.not_found",
            Self::Graph(code, _) => code.as_str(),
            Self::BadTransition { .. }
            | Self::StaleRequirement { .. }
            | Self::FixBeforeVerdict { .. }
            | Self::FixBeforeReview { .. }
            | Self::RepointRefused(_) => "entry.bad_transition",
            Self::NotAllowed { .. }
            | Self::NotAllowedOnNode { .. }
            | Self::RoundCapNeedsPerson
            | Self::Unclassed(_) => "entry.not_allowed",
            Self::FixAfterRange { .. } => "entry.fix_after_range",
            Self::NotCovered { .. } | Self::WalkLimit(_) => "entry.not_covered",
            Self::FixAbsent { .. } => "entry.fix_absent",
            Self::RangeMismatch { .. } => "entry.range_mismatch",
            Self::VerdictUnbacked { .. } => "entry.verdict_unbacked",
            Self::HeadMismatch { .. } => "entry.head_mismatch",
            Self::UnknownCommit(_) => "entry.unknown_commit",
            Self::Git(_) => "entry.git",
            Self::RoundCap { .. } => "entry.round_cap",
            Self::VerifyRefused { .. } => "entry.verify_refused",
            Self::ReopenOutOfScope { .. } => "entry.reopen_out_of_scope",
            Self::NotWithdrawable { .. } => "entry.not_withdrawable",
            Self::RoundWithdrawn { .. } => "entry.round_withdrawn",
        })
    }

    /// Facts for a diagnostic's `data`: ids, states, classes, SHAs.
    pub fn data(&self) -> Value {
        match self {
            Self::BadOp(field) => json!({"field": field}),
            Self::ShortHandle(field) => json!({"field": field, "full_id": true}),
            Self::BadText(field) => json!({"field": field}),
            Self::NotFound(entry)
            | Self::RangeMismatch { entry }
            | Self::VerdictUnbacked { entry } => json!({"entry": entry}),
            Self::NodeNotFound(node) => json!({"node": node}),
            Self::BadTransition { entry, state, op } => {
                json!({"entry": entry, "state": state, "op": op})
            }
            Self::StaleRequirement { entry, state, op } => {
                json!({"entry": entry, "state": state, "op": op})
            }
            Self::NotAllowed { class, op } => json!({"class": class.as_str(), "op": op}),
            Self::NotAllowedOnNode { class, op, context } => json!({
                "class": class.as_str(), "op": op, "node": context.node,
                "live_holder": context.live_holder,
                "most_recent_worker": context.most_recent_worker,
            }),
            Self::FixAfterRange { entry, fix, at } | Self::NotCovered { entry, fix, at } => {
                json!({"entry": entry, "fix": fix, "at": at})
            }
            Self::FixAbsent { entry, commit, at } => {
                json!({"entry": entry, "commit": commit, "at": at})
            }
            Self::FixBeforeVerdict { entry, commit, at } => {
                json!({"entry": entry, "commit": commit, "unmet_at": at})
            }
            Self::FixBeforeReview {
                node,
                commit,
                round,
            } => json!({
                "node": node, "commit": commit,
                "round": round.as_ref().map(|(id, _)| id),
                "round_head": round.as_ref().map(|(_, head)| head),
            }),
            Self::HeadMismatch {
                entry,
                request,
                checkout,
            } => json!({"entry": entry, "request_head": request, "checkout_head": checkout}),
            Self::UnknownCommit(sha) => json!({"sha": sha}),
            Self::WalkLimit(limit) => json!({"limit": limit}),
            Self::RoundCap {
                node,
                rounds,
                overrides,
                cap,
            } => json!({
                "node": node, "rounds": rounds, "overrides": overrides, "cap": cap,
                "allowed": cap + overrides,
            }),
            Self::VerifyRefused { node, why } => json!({"node": node, "why": why}),
            Self::ReopenOutOfScope { entry, round } => json!({"entry": entry, "round": round}),
            Self::NotWithdrawable { entry, why } => json!({"entry": entry, "why": why}),
            Self::RoundWithdrawn { entry, successor } => {
                json!({"entry": entry, "successor_request": successor})
            }
            Self::ScopeRefused {
                entry,
                field,
                path,
                commit,
            } => json!({"entry": entry, "field": field, "path": path, "commit": commit}),
            Self::RepointRefused(r) => json!({
                "entry": r.entry, "from": r.from, "to": r.to, "why": r.why,
                "from_tree": r.trees.as_ref().map(|t| &t.0),
                "to_tree": r.trees.as_ref().map(|t| &t.1),
            }),
            Self::Store(_)
            | Self::Graph(..)
            | Self::NoNode
            | Self::Git(_)
            | Self::Unclassed(_)
            | Self::RoundCapNeedsPerson => json!({}),
        }
    }

    fn not_allowed_on_node(
        tx: &Connection,
        class: Class,
        op: String,
        node: &NodeLink,
        env: &dyn Env,
        now_ms: u64,
    ) -> Result<Self, EntryError> {
        let folder = env.node_folder(node)?;
        let state = crate::store::coordinator_in(tx)?;
        let leases: Vec<_> = state
            .leases()
            .filter(|l| l.confirmed && lease_on(l, node, &folder))
            .collect();
        let live_holder = leases
            .iter()
            .rev()
            .find(|l| l.status == mdkg_coord::lease::Status::Active && l.deadline > now_ms)
            .map(|l| l.owner.clone());
        let most_recent_worker = leases.last().map(|l| l.owner.clone());
        Ok(Self::NotAllowedOnNode {
            class,
            op,
            context: Box::new(ClassRefusal {
                node: node.id.clone(),
                live_holder,
                most_recent_worker,
            }),
        })
    }
}

impl std::fmt::Display for EntryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => write!(f, "{e}"),
            Self::BadOp(field) if field == "op" => write!(f, "not a ledger op"),
            // A missing or malformed field names the field, never reads
            // as an unknown op.
            Self::BadOp(field) => write!(
                f,
                "the op's {field} is missing, not valid, or not one this op takes"
            ),
            Self::ShortHandle(field) => write!(
                f,
                "verify, review.verdict and review.complete name their node only by its full \
                 id (`<type>-<uuid>`): the op's {field} names it otherwise"
            ),
            Self::BadText(field) => write!(
                f,
                "the {field} is out of bounds: a title is 1 to {TITLE_MAX} bytes on one line, \
                 a text at most {TEXT_MAX}"
            ),
            Self::NotFound(entry) => write!(f, "no entry {entry}"),
            Self::NoNode => f.write_str("the entry names no node, and none is implied"),
            Self::NodeNotFound(node) => write!(f, "no node {node}"),
            Self::Graph(_, why) => f.write_str(why),
            Self::BadTransition { entry, state, op } => {
                write!(f, "{entry} is {state}; `{op}` doesn't apply to it")
            }
            Self::StaleRequirement { entry, state, op } => {
                if state == "duplicate" {
                    return write!(f, "cannot apply {op} to duplicate requirement {entry}");
                }
                write!(f, "cannot apply {op} to {entry}. {STALE_REQUIREMENT}")?;
                f.write_str(match *op {
                    "review.receipt" => " Request a new review and send a new receipt.",
                    "review.verdict" => {
                        " Request review of the new terms and update the verdict text."
                    }
                    "req" => " Review the terms and update the disposition text.",
                    _ => "",
                })
            }
            Self::NotAllowed { class, op } | Self::NotAllowedOnNode { class, op, .. } => {
                write!(f, "a {class} may not `{op}`")
            }
            Self::RoundCapNeedsPerson => {
                f.write_str("`--override round_cap` requires a person's decision")
            }
            Self::FixAfterRange { entry, fix, at } => write!(
                f,
                "{entry}'s fix {fix} landed after the reviewed {at}: review a range that holds it"
            ),
            Self::NotCovered { entry, fix, at } => {
                write!(f, "{at} doesn't hold {entry}'s fix {fix}")
            }
            Self::RangeMismatch { entry } => {
                write!(
                    f,
                    "that isn't {entry}'s range: complete the round you reviewed"
                )
            }
            Self::VerdictUnbacked { entry } => write!(
                f,
                "a findings verdict on {entry} needs a finding you opened, reopened or seconded \
                 on the node since the round opened: add it, or complete it as clean"
            ),
            Self::FixAbsent { entry, commit, at } => write!(
                f,
                "{at} undoes {entry}'s fix commit {commit}: every path it changed reads as before it"
            ),
            Self::FixBeforeVerdict {
                entry,
                commit,
                at: Some(at),
            } => write!(
                f,
                "{at}, where a review judged {entry} unmet, already holds {commit}: attest only \
                 fix commits made after that verdict"
            ),
            Self::FixBeforeVerdict {
                entry, at: None, ..
            } => write!(
                f,
                "{entry}'s unmet verdict names no head, so no fix can be told after it: a \
                 reviewer records it unmet at the head reviewed"
            ),
            Self::FixBeforeReview {
                node,
                commit: Some(commit),
                round: Some((round, head)),
            } => write!(
                f,
                "{head}, the head {node}'s last closed review round {round} reviewed, already \
                 holds {commit}: a finding recorded by attesting is fixed only by commits made \
                 after that review"
            ),
            Self::FixBeforeReview { node, .. } => write!(
                f,
                "{node} has no closed review round, so no review reported a finding to attest: \
                 a reviewer records findings on it"
            ),
            Self::HeadMismatch {
                entry,
                request,
                checkout,
            } => write!(
                f,
                "{entry} is reviewed at the request's head {request}, but this checkout's HEAD \
                 is {checkout}: check out {request}, review it there, and try again"
            ),
            Self::UnknownCommit(sha) => write!(f, "no commit {sha} here: fetch it first"),
            Self::Git(e) => write!(f, "git: {e}"),
            Self::Unclassed(why) => write!(f, "the actor's class can't be judged: {why}"),
            Self::WalkLimit(limit) => write!(
                f,
                "the node's review rounds make more than {limit} walks to judge: coverage is refused"
            ),
            Self::RoundCap {
                node,
                rounds,
                overrides,
                cap,
            } => write!(
                f,
                "{node} has {rounds} review rounds, abandoned, withdrawn and verify ones not \
                 counted, and takes {}: {cap}, plus one per person's override ({overrides} so \
                 far). Another round needs a person's decision on {node} with `override: \
                 round_cap`, or a verify round over only the commits after the last closed one",
                cap + overrides
            ),
            Self::VerifyRefused { node, why } => write!(
                f,
                "{node}'s review request is marked verify, but {}",
                match *why {
                    VERIFY_NO_CLOSED => "the node has no closed code round to verify after",
                    VERIFY_OPEN => {
                        "its latest round isn't closed, or an earlier one of any kind isn't: \
                         a verify round follows once every round on the node is closed"
                    }
                    VERIFY_BASE => "its range doesn't start at a closed round's base",
                    VERIFY_HEAD => "its head doesn't descend from the newest closed round's head",
                    VERIFY_GRAPH => "its range is a graph (design) range, which no cap counts",
                    other => other,
                }
            ),
            Self::ReopenOutOfScope { entry, round } => {
                write!(f, "{entry} is outside verify round {round}'s finding scope")
            }
            Self::NotWithdrawable { entry, why } => {
                write!(f, "{entry} can't be withdrawn: {why}")
            }
            Self::RoundWithdrawn {
                entry,
                successor: Some(successor),
            } => write!(
                f,
                "{entry} was withdrawn for the round request {successor} opened: it takes no \
                 reply, completion, relay or other withdrawal"
            ),
            Self::RoundWithdrawn {
                entry,
                successor: None,
            } => write!(
                f,
                "{entry} was withdrawn: it takes no reply, completion, relay or other withdrawal"
            ),
            Self::ScopeRefused {
                entry,
                field: "fix_paths",
                commit: Some(commit),
                ..
            } => write!(
                f,
                "{entry}'s fix scope names no path its fix commit {commit} changed: declare its \
                 paths again"
            ),
            Self::ScopeRefused {
                entry,
                field: "confirm_fix_paths",
                path,
                commit: Some(at),
            } => write!(
                f,
                "{path:?} isn't a file entry in {at}'s tree: a watch path {entry}'s verify adds \
                 is a blob, symlink or submodule the verified head holds"
            ),
            Self::ScopeRefused {
                entry,
                path,
                commit: Some(commit),
                ..
            } => write!(
                f,
                "{commit} doesn't change {path:?}: {entry}'s fix declares only paths its commit \
                 changed"
            ),
            Self::ScopeRefused { entry, path, .. } => write!(
                f,
                "the watch paths leave out {path:?}, which {entry}'s fix declared: a verify \
                 confirms the declared paths and may add more"
            ),
            Self::RepointRefused(r) => {
                let RepointRefusal {
                    entry, from, to, ..
                } = &**r;
                match (r.why, &r.trees) {
                    (REPOINT_TREE, Some((had, has))) => write!(
                        f,
                        "{to}'s tree {has} isn't {from}'s tree {had}: a re-point of {entry}'s \
                         fix keeps its tree"
                    ),
                    (REPOINT_SAME, _) => write!(f, "{entry}'s fix is already {to}"),
                    (REPOINT_SCOPE, _) => write!(
                        f,
                        "{to} doesn't change the paths {entry}'s narrowed fix scope names for \
                         {from}: reopen it, fix it at {to} and have it verified again"
                    ),
                    _ => write!(f, "{from} isn't one of {entry}'s fix commits"),
                }
            }
        }
    }
}

impl std::error::Error for EntryError {}

impl From<StoreError> for EntryError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<rusqlite::Error> for EntryError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(StoreError::from(e))
    }
}

impl From<serde_json::Error> for EntryError {
    fn from(e: serde_json::Error) -> Self {
        Self::Store(StoreError::from(e))
    }
}

/// What the ledger needs from outside the store: node handles resolved
/// against the graph index, and SHAs checked against the repository's
/// pinned common directory, never an agent's checkout.
/// A range's commits, each with its parents' full ids, the first parent
/// first ([`Env::range_commits`]).
pub type RangeCommits = Vec<(String, Vec<String>)>;

/// A ref's reflog moves, newest first: each entry's old id (`None` where it
/// created the ref) and the commit it moved the ref to ([`Env::main_reflog`]).
pub type ReflogMoves = Vec<(Option<String>, String)>;

pub trait Env {
    /// Active terms pinned by a review request before the send transaction.
    fn round_requirements(&self) -> Option<&[RequirementKey]> {
        None
    }

    /// The node a handle (an id, a qid or a unique prefix) names.
    fn node(&self, handle: &str) -> Result<NodeLink, EntryError>;
    /// Active terms on the op's graph. An empty digest marks a duplicate
    /// active id. A missing requirement has no digest.
    fn requirement_digest(
        &self,
        _node: &NodeLink,
        _req: &str,
    ) -> Result<Option<String>, EntryError> {
        Ok(None)
    }
    /// The full SHA a full or uniquely abbreviated one names;
    /// [`EntryError::UnknownCommit`] when there's none.
    fn commit(&self, sha: &str) -> Result<String, EntryError>;
    /// Whether `ancestor` is `head` or in its history (both full).
    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError>;
    /// [`Self::contains`] for an optional search, the gate-time starts':
    /// answered in-process only, so it never starts git. `None`
    /// when this env can't say that way (grafts, replace refs, a `head`
    /// that names no commit here); the search then finds nothing, and the
    /// gate stands as its stored starts give it.
    fn contains_in_process(&self, ancestor: &str, head: &str) -> Result<Option<bool>, EntryError> {
        self.contains(ancestor, head).map(Some)
    }
    /// Whether `actor` holds the `role:<name>` lease `role` names now.
    fn holds(&self, actor: &str, role: &str) -> bool;
    /// The actor's class by its own definition, and the agents whose
    /// definitions name it as their `reports_to`, read when called: the
    /// store calls it inside the op's write transaction, so no definition
    /// read earlier stands in. `None`
    /// keeps the change's own class, with no subordinates.
    fn definitions(&self, _actor: &str) -> Result<Option<(Class, Vec<String>)>, EntryError> {
        Ok(None)
    }
    /// Whether `actor` is inside a launcher turn. For an agent: its durable
    /// progress record holds a turn that started and hasn't ended, or this
    /// process is that agent's turn. For a `human:*` actor: this process is
    /// marked as some turn's (`MDKG_RUN_TURN`, or the progress record of the
    /// agent `MDKG_ACTOR` names). A coordinator-class op through the CLI or
    /// MCP gets only the actor's own class then, and a person op is
    /// refused: inside a turn an agent acts only through its ledger block.
    fn in_turn(&self, _actor: &str) -> Result<bool, EntryError> {
        Ok(false)
    }
    /// The node folder holding `node`, as lease keys spell it
    /// (`<folder>#<id>`, lowercase), read from the graph ref, never the
    /// invoking checkout.
    fn node_folder(&self, _node: &NodeLink) -> Result<NodeFolder, EntryError> {
        Ok(NodeFolder::Any)
    }
    /// The mailboxes the graph designates as routing mailboxes
    /// (`coordination.reviews.routing_mailboxes` in its committed
    /// config): a review request whose sole recipient is one of
    /// them opens a round marked `routing`, which that mailbox or the
    /// node's coordinator may withdraw as a named reviewer's round opens
    /// in its place ([`replace_round_in`](withdraw::replace_round_in)). Read from trusted graph
    /// state, never from a message. None by default.
    fn routing_mailboxes(&self) -> Result<Vec<String>, EntryError> {
        Ok(Vec::new())
    }
    /// The code review rounds a node takes before a person's override
    /// (`coordination.reviews.round_cap` in the graph's committed config),
    /// read from trusted graph state, never from a message: the one input
    /// of the cap's policy ([`round_count`](rounds::round_count)). [`DEFAULT_ROUND_CAP`] when
    /// the config sets none.
    fn round_cap(&self) -> Result<usize, EntryError> {
        Ok(DEFAULT_ROUND_CAP)
    }
    /// The close gate's severity threshold for rejected findings and fix
    /// checks, read from trusted graph state ([`close`]).
    fn blocking_severity(&self) -> Result<&'static str, EntryError> {
        Ok(close::DEFAULT_BLOCKING_SEVERITY)
    }
    /// Whether a review round's head `head` (full) is on a graph range (a
    /// design node's text, on the graph ref and in no main tip's history),
    /// the judgment a round's `graph` mark records; read for a round
    /// opened before rounds were marked ([`check_round_cap`](rounds::check_round_cap)). Refused by
    /// an env that can't tell.
    fn graph_range(&self, _head: &str) -> Result<bool, EntryError> {
        Err(EntryError::Git("this env can't tell a graph range".into()))
    }
    /// The main ref's tip and its upstream's (full SHAs), read-only;
    /// `None` only when the main ref is known not to resolve. The Git
    /// reads below default to an error, so an env
    /// that doesn't implement them refuses rather than anchors or passes.
    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        Err(EntryError::Git("this env doesn't read the main ref".into()))
    }
    /// What the commits in `base..head` say on their `Task:` and `Fixes:`
    /// lines ([`crate::ledger::trailers`]), read when a review round opens
    /// or `done` judges a head, so that reads never walk commits again.
    /// An env that can't read history names none.
    fn trailers(&self, _base: &str, _head: &str) -> Result<crate::ledger::Trailers, EntryError> {
        Ok(Default::default())
    }
    /// Whether merge commit `merge` holds, at each of `paths`, only what
    /// a clean three-way merge of its two parents gives (an empty remerge
    /// diff for them), read in-process: a path where it took one parent's
    /// entry only as git's trivial merge gives it, and with no single
    /// merge base only a path where the merge and both parents agree.
    /// `false` for a commit that isn't such a merge, and when this env
    /// can't say.
    fn clean_remerge(&self, _merge: &str, _paths: &[String]) -> Result<bool, EntryError> {
        Ok(false)
    }
    /// Of `heads` (full SHAs), the ones that are `at` or in its history and
    /// that no other such head descends from (`at` itself when it is one), in
    /// one walk of `at`'s history and one `merge-base --independent`, never a
    /// check per pair. A head not present locally is in no history here.
    fn latest_heads(&self, _heads: &[String], _at: &str) -> Result<Vec<String>, EntryError> {
        Err(EntryError::Git("this env doesn't walk history".into()))
    }
    /// The commits `head` has and `base` hasn't, each with its parents' full
    /// ids, the first parent first, newest first; with `first_parent`, only
    /// those on `head`'s first-parent line. Read in-process. `None` when this
    /// env can't say, which covers nothing.
    fn range_commits(
        &self,
        _base: &str,
        _head: &str,
        _first_parent: bool,
    ) -> Result<Option<RangeCommits>, EntryError> {
        Ok(None)
    }
    /// A finding's first-parent verification interval, including each commit's
    /// parents. Read only in process. An unread interval cannot clear a finding.
    fn verification_range(
        &self,
        _base: &str,
        _head: &str,
    ) -> Result<Option<RangeCommits>, EntryError> {
        Ok(None)
    }
    /// These verification reads never start Git. None means the evidence is unavailable.
    fn verification_contains(
        &self,
        _ancestor: &str,
        _head: &str,
    ) -> Result<Option<bool>, EntryError> {
        Ok(None)
    }
    fn verification_paths(
        &self,
        _parent: Option<&str>,
        _commit: &str,
    ) -> Result<Option<BTreeSet<String>>, EntryError> {
        Ok(None)
    }
    fn verification_remerge(
        &self,
        _commit: &str,
        _paths: &[String],
    ) -> Result<Option<bool>, EntryError> {
        Ok(None)
    }
    /// The paths whose entries differ between commits `a` and `b`
    /// (`diff --name-only --no-renames`), read in-process.
    fn diff_paths(&self, _a: &str, _b: &str) -> Result<BTreeSet<String>, EntryError> {
        Err(EntryError::Git("this env doesn't diff trees".into()))
    }
    /// The graph store's folder from the repository's top (`.mdkg/`, or
    /// `sub/dir/.mdkg/`), ending in `/`: a commit that changed only paths
    /// under it is a graph write. `None` when this env reads no graph, so no
    /// commit is one.
    fn graph_root(&self) -> Option<String> {
        None
    }
    /// The main ref's reflog (the ref the anchoring reads, never its
    /// upstream), newest first, among its newest 10,000 entries, read
    /// in-process: each entry's old id (`None` where it created the ref) and
    /// the commit it moved the ref to. The landing check reads the tip a
    /// fast-forwarded head arrived on from it. `None` when there's no main
    /// ref or no reflog, or this env can't say, which bounds no fast-forward.
    fn main_reflog(&self) -> Result<Option<ReflogMoves>, EntryError> {
        Ok(None)
    }
    /// Whether `c` is on `at`'s first-parent line, among its newest
    /// 10,000 commits: a wave's own commit, when `at` is a wave receipt's
    /// head ([`crate::wave_receipt::Receipt::holds`]). `false` when this
    /// env can't say.
    fn on_first_parent_line(&self, _c: &str, _at: &str) -> Result<bool, EntryError> {
        Ok(false)
    }
    /// Where `f` enters `at`'s first-parent line through a merge: that
    /// merge, its first parent, and its first other parent that holds
    /// `f`, for the line's oldest commit holding `f`. `None` when `f` is
    /// on `at`'s first-parent line itself (a straight line, or a
    /// fast-forward), `at` doesn't hold it, the merge is further back than
    /// the line is read, or this env can't say.
    fn entry_merge(
        &self,
        _f: &str,
        _at: &str,
    ) -> Result<Option<(String, String, String)>, EntryError> {
        Ok(None)
    }
    /// The paths commit `c` changed against its first parent
    /// (`diff-tree -r --no-commit-id --no-renames --name-only -z <c>^1 <c>`,
    /// `--root` for a root commit), and that parent (`None` for a root).
    fn commit_paths(&self, _c: &str) -> Result<(BTreeSet<String>, Option<String>), EntryError> {
        Err(EntryError::Git(
            "this env doesn't list a commit's paths".into(),
        ))
    }
    /// `path`'s entry in commit `at`'s tree as `ls-tree -z --full-tree
    /// --literal-pathspecs` gives it (mode, type, object id and name), or
    /// `None` when it's absent there.
    fn tree_entry(&self, _at: &str, _path: &str) -> Result<Option<String>, EntryError> {
        Err(EntryError::Git("this env doesn't read trees".into()))
    }
    /// The id of commit `c`'s tree (`rev-parse <c>^{tree}`), read
    /// in-process: what a re-point compares.
    fn commit_tree(&self, _c: &str) -> Result<String, EntryError> {
        Err(EntryError::Git("this env doesn't read trees".into()))
    }
    /// A blob's bytes by object id, used to compare revisions of the node file.
    fn blob(&self, _oid: &str) -> Result<Vec<u8>, EntryError> {
        Err(EntryError::Git("this env doesn't read blobs".into()))
    }
    /// The full SHA of the caller's own checkout's HEAD: the one read
    /// here of an agent's checkout rather than the common directory, so a
    /// reviewer's verdict is refused unless it was given where the
    /// reviewed head is checked out. An env that can't say refuses.
    fn checkout_head(&self) -> Result<String, EntryError> {
        Err(EntryError::Git(
            "this env doesn't read the caller's checkout".into(),
        ))
    }
    /// Called by the ledger before it judges each op, with whether that
    /// op checks the reviewer's head ([`op::Action::checks_head`]), and
    /// with `false` once it's judged: until then an env resolves the op's
    /// node handles ([`Env::node`]) and node folders ([`Env::node_folder`])
    /// where such an op's node is read. A head-checked op is given from
    /// the candidate's checkout, whose tree and config may predate the
    /// node, so the CLI's env reads both on the graph authority; every
    /// other op keeps its own lookup.
    fn head_checked(&self, _yes: bool) {}
}

/// Which leases are on a node, by the folder of the graph holding it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeFolder {
    /// Leases on its id, in any folder: an env that reads no graph.
    Any,
    /// Leases keyed `<folder>#<id>` in this folder (lowercase).
    In(String),
    /// None: the node isn't on the graph ref, so no lease there makes
    /// anyone its worker, and no actor is its coordinator.
    Nowhere,
}

/// An entry named in an op: `F3`, or `<node>#F3`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRef {
    pub node: Option<String>,
    pub id: String,
}

impl EntryRef {
    pub fn parse(s: &str) -> Result<Self, EntryError> {
        let (node, id) = match s.rsplit_once('#') {
            Some((node, id)) if !node.is_empty() => (Some(node.to_string()), id),
            Some(_) => return Err(EntryError::BadOp("entry".into())),
            None => (None, s),
        };
        check_entry_id(id).map_err(|_| EntryError::BadOp("entry".into()))?;
        Ok(Self {
            node,
            id: id.to_string(),
        })
    }
}

/// A finding's place: a repository path and, optionally, a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub path: String,
    pub line: Option<u64>,
}

impl Anchor {
    fn to_json(&self) -> Value {
        json!({"path": self.path, "line": self.line})
    }

    /// `path:line`, or a bare path; `None` for a line too large.
    fn parse(s: &str) -> Option<Self> {
        let (path, line) = match s.rsplit_once(':') {
            Some((p, l)) if !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()) => {
                (p, Some(l.parse::<u64>().ok()?))
            }
            _ => (s, None),
        };
        Some(Anchor {
            path: path.to_string(),
            line,
        })
    }
}

pub const STALE_REQUIREMENT: &str = "The recorded disposition is unbound or covers different \
                                     requirement terms. Record a fresh disposition.";

/// An active body requirement. Empty digests mark duplicate ids and never match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequirementKey {
    pub id: String,
    pub digest: String,
}

impl RequirementKey {
    pub fn matches(&self, e: &Entry) -> bool {
        let same_id = e.kind == Kind::Req && e.id == self.id;
        same_id && !self.digest.is_empty() && e.requirement_digest() == Some(self.digest.as_str())
    }
}

/// A requirement's state, as a `req` op sets it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReqState {
    Met,
    Unmet,
    Waived,
}

impl ReqState {
    pub fn as_str(self) -> &'static str {
        match self {
            ReqState::Met => "met",
            ReqState::Unmet => "unmet",
            ReqState::Waived => "waived",
        }
    }
}

/// A reviewer's verdict on a round (`review.complete`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Clean,
    Findings,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Clean => "clean",
            Verdict::Findings => "findings",
        }
    }
}

/// A new entry's content (`add`, `propose`, `decide`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct New {
    pub title: String,
    pub text: Option<String>,
    pub severity: Option<String>,
    pub anchor: Option<Anchor>,
    pub requirement: Vec<String>,
    pub asked_of: Option<String>,
    pub blocking: bool,
    pub slot: Option<String>,
    pub refs: Vec<EntryRef>,
    /// For decisions: what they supersede, on the same node.
    pub supersedes: Vec<EntryRef>,
    /// For decisions: their evidence as given, each a commit, a
    /// repository place or a URL ([`evidence`](opening::evidence) types it).
    pub evidence: Vec<String>,
    /// For a decision `decide` opens: the policy it overrides once, typed
    /// (`override: round_cap`), kept in its data.
    pub r#override: Option<Override>,
}

/// A policy a person's decision overrides once, by its typed `override`
/// field ([`New::override`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Override {
    /// The review round cap: one more code round on the node
    /// ([`overrides_round_cap`](rounds::overrides_round_cap)).
    RoundCap,
}

impl Override {
    pub fn as_str(self) -> &'static str {
        match self {
            Override::RoundCap => "round_cap",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "round_cap" => Some(Override::RoundCap),
            _ => None,
        }
    }
}

/// One entry as stored. `data` holds the remaining fields, including
/// `node` (its id when opened), `opened`, `anchor`, `requirement`,
/// `asked_of`, `range`, `reviewers`, `answered_by`, `fix`, `verified`,
/// `attested`, `answer`, `refs`, `duplicate_of`, `superseded_by`,
/// `moved_to`, a decision's `evidence` and, for a proposed decision,
/// `supersedes`. Times are milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub node: NodeLink,
    pub id: String,
    pub kind: Kind,
    pub state: String,
    pub severity: Option<String>,
    pub slot: Option<String>,
    pub blocking: bool,
    pub title: String,
    pub text: Option<String>,
    pub data: Map<String, Value>,
    pub opened_ms: u64,
    pub updated_ms: u64,
}

impl Entry {
    /// `<node-id>#F3`, its name across the coordinator.
    pub fn path(&self) -> String {
        format!("{}#{}", self.node.id, self.id)
    }

    fn get_str(&self, key: &str) -> Option<&str> {
        self.data.get(key).and_then(Value::as_str)
    }

    fn get_strs(&self, key: &str) -> Vec<String> {
        self.data
            .get(key)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Who opened it.
    pub fn opened_by(&self) -> Option<&str> {
        self.data
            .get("opened")
            .and_then(|o| o.get("by"))
            .and_then(Value::as_str)
    }

    pub fn asked_of(&self) -> Option<&str> {
        self.get_str("asked_of")
    }

    /// The fix SHA, for a finding that has one.
    pub fn fix_sha(&self) -> Option<&str> {
        self.data
            .get("fix")
            .and_then(|o| o.get("sha"))
            .and_then(Value::as_str)
    }

    /// The SHA it was verified (or, for a requirement, met) at.
    pub fn verified_sha(&self) -> Option<&str> {
        self.data
            .get("verified")
            .and_then(|o| o.get("sha"))
            .and_then(Value::as_str)
    }

    pub fn requirement(&self) -> Vec<String> {
        self.get_strs("requirement")
    }

    pub fn refs(&self) -> Vec<String> {
        self.get_strs("refs")
    }

    pub fn reviewers(&self) -> Vec<String> {
        self.get_strs("reviewers")
    }

    pub fn answered_by(&self) -> Vec<String> {
        self.get_strs("answered_by")
    }

    /// A round's reviewers that have completed it.
    pub fn completed_by(&self) -> Vec<String> {
        self.data
            .get("completed")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.get("reviewer").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A review's range, `(base, sha)`, as its request named it.
    pub fn range(&self) -> Option<(String, String)> {
        let r = self.data.get("range")?;
        Some((
            r.get("base")?.as_str()?.to_string(),
            r.get("sha")?.as_str()?.to_string(),
        ))
    }

    /// The commits a review round's reviewer judged, `(base, sha)`: its
    /// range, or for a verify round only those after the head it was
    /// marked to judge after (`verify.after`). What every
    /// coverage read takes: walks, `entry verify`, the fixes a clean
    /// completion verifies, and another task's clean round as a cover.
    pub fn reviewed_range(&self) -> Option<(String, String)> {
        let (base, sha) = self.range()?;
        match self.data.get("verify") {
            Some(Value::Object(v)) => Some((v.get("after")?.as_str()?.to_string(), sha)),
            _ => Some((base, sha)),
        }
    }

    pub fn is_terminal(&self) -> bool {
        self.kind.is_terminal(&self.state)
    }

    /// Whether a review round was withdrawn (`review.withdraw`): closed,
    /// with its successor in `withdrawn`. It covers nothing, counts toward
    /// no cap and takes no reply.
    pub fn is_withdrawn(&self) -> bool {
        self.kind == Kind::Review && self.data.get("withdrawn").is_some_and(|w| !w.is_null())
    }

    /// Whether `abandon --branch` closed a review round.
    fn is_abandoned(&self) -> bool {
        self.data.get("abandoned").is_some_and(|a| !a.is_null())
    }

    /// Its state after the change, without its texts:
    /// what `entry.open` and `entry.change` records carry.
    pub fn snapshot(&self) -> Value {
        let field = |k: &str| self.data.get(k).cloned().unwrap_or(Value::Null);
        let list = |k: &str| self.data.get(k).cloned().unwrap_or_else(|| json!([]));
        let mut snapshot = json!({
            "kind": self.kind.as_str(),
            "state": self.state,
            "severity": self.severity,
            "slot": self.slot,
            "blocking": self.blocking,
            "anchor": field("anchor"),
            "requirement": list("requirement"),
            "asked_of": field("asked_of"),
            "range": field("range"),
            "reviewers": list("reviewers"),
            "answered_by": list("answered_by"),
            "fix": field("fix"),
            "fix_commits": list("fix_commits"),
            "fixers": list("fixers"),
            "superseded_commits": list("superseded_commits"),
            "repoints": list("repoints"),
            "anchored": field("anchored"),
            "verified": field("verified"),
            "attested": field("attested"),
            "refs": list("refs"),
            "evidence": list("evidence"),
            "duplicate_of": field("duplicate_of"),
            "superseded_by": field("superseded_by"),
            "moved_to": field("moved_to"),
            "completed": list("completed"),
            "request": field("request"),
            "notified": field("notified"),
            "abandoned": field("abandoned"),
            "routing": field("routing"),
            "withdrawn": field("withdrawn"),
            "predecessor": field("predecessor"),
            "title_digest": crate::log::text_digest(&self.title),
            "text_digest": self.text.as_deref().map(crate::log::text_digest),
        });
        // A fix's declarations, kept with the event that made them
        // across later re-points and supersedes; absent where none were.
        if let Some(declared) = self.data.get("fix_declared_paths") {
            snapshot["fix_declared_paths"] = declared.clone();
        }
        for key in ["requirement_digest", "requirement_digests"] {
            if let Some(digest) = self.data.get(key) {
                snapshot[key] = digest.clone();
            }
        }
        snapshot
    }

    /// The terms this requirement entry records, absent on legacy rows.
    pub fn requirement_digest(&self) -> Option<&str> {
        self.get_str("requirement_digest")
    }

    /// Historical rows are retained in the audit but never settle active terms.
    pub(super) fn historical_status(&self, keys: &[RequirementKey]) -> Option<&'static str> {
        if self.kind != Kind::Req {
            return None;
        }
        match keys.iter().find(|key| key.id == self.id) {
            None => Some("retired"),
            Some(key) if !key.matches(self) => Some("stale"),
            Some(_) => None,
        }
    }

    /// Graph bindings are internal to the ledger and its audit log.
    pub fn public_data(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.data.iter().filter(|(k, _)| {
            !matches!(
                k.as_str(),
                "node" | "requirement_digest" | "requirement_digests"
            )
        })
    }

    /// The whole entry for a read: identity, classification, content,
    /// context and transitions, with times as ms.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("node".into(), self.node.id.clone().into());
        out.insert("id".into(), self.id.clone().into());
        out.insert("kind".into(), self.kind.as_str().into());
        out.insert("state".into(), self.state.clone().into());
        out.insert("severity".into(), self.severity.clone().into());
        out.insert("slot".into(), self.slot.clone().into());
        out.insert("blocking".into(), self.blocking.into());
        out.insert("title".into(), self.title.clone().into());
        out.insert("text".into(), self.text.clone().into());
        for (k, v) in self.public_data() {
            out.insert(k.clone(), v.clone());
        }
        out.insert("opened_ms".into(), self.opened_ms.into());
        out.insert("updated_ms".into(), self.updated_ms.into());
        Value::Object(out)
    }
}

/// One transition in an entry's history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub seq: u64,
    pub op: String,
    pub from: Option<String>,
    pub to: String,
    pub by: String,
    pub at_ms: u64,
    pub sha: Option<String>,
    pub message: Option<String>,
    pub turn: Option<String>,
    pub note: Option<String>,
    pub log_seq: Option<u64>,
}

impl Event {
    pub fn to_json(&self) -> Value {
        json!({
            "seq": self.seq,
            "op": self.op,
            "from": self.from,
            "to": self.to,
            "by": self.by,
            "at_ms": self.at_ms,
            "sha": self.sha,
            "message": self.message,
            "turn": self.turn,
            "note": self.note,
        })
    }
}

/// Who makes an op, and the context it came in.
#[derive(Debug, Clone, Copy)]
pub struct Change<'a> {
    pub op: &'a Op,
    pub actor: &'a str,
    pub class: Class,
    /// The node implied when the op names none: a CLI's `<node>`
    /// argument, or a turn's single card.
    pub node: Option<&'a NodeLink>,
    /// The message the op came in, if any (a reply's import).
    pub message: Option<&'a str>,
    pub turn: Option<&'a str>,
    pub now_ms: u64,
}

/// Evidence supplied only by the installed launcher's in-process final-import
/// callback, never by an entry op, mail body, CLI flag or MCP argument.
#[derive(Debug)]
pub struct ReviewImportEvidence<'a> {
    pub reviewer: &'a str,
    pub launcher: &'a str,
    pub turn: &'a str,
    pub message: &'a str,
    pub digest: &'a str,
    pub requests: &'a [String],
    pub now_ms: u64,
}

/// One entry an op changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub node: NodeLink,
    pub id: String,
    pub op: String,
    pub from: Option<String>,
    pub to: String,
    pub log_seq: u64,
}

impl Changed {
    pub fn path(&self) -> String {
        format!("{}#{}", self.node.id, self.id)
    }
}

/// What an op did: the entries it changed, in order, or, for an `add`
/// that repeats an open finding, the existing finding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub changed: Vec<Changed>,
    pub existing: Option<String>,
    /// For a `review.complete` that closed its round clean: each fixed
    /// finding on the node it didn't verify, with why.
    pub unverified: Vec<Unverified>,
}

/// A fixed finding a clean round didn't verify ([`verify_round_fixes`](rounds::verify_round_fixes)):
/// its fix isn't in the round's range, or `verify` refused it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unverified {
    /// The finding's id, `F1`.
    pub entry: String,
    /// The refusal's code: `entry.not_covered` for a fix outside the range.
    pub code: String,
    /// Why, in words.
    pub reason: String,
}

impl Unverified {
    /// Its record in the round's `completed` entry.
    fn to_json(&self) -> Value {
        json!({"entry": self.entry, "code": self.code, "reason": self.reason})
    }
}
