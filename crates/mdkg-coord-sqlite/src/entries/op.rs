//! The ops an entry change carries: [`Action`], [`Op`] and its parsing
//! from a JSON object, and which fields each op takes ([`op_fields`]).

use super::rules::check_req_id;
use super::{Anchor, EntryError, EntryRef, Kind, New, Override, ReqState, TEXT_MAX, Verdict};
use crate::ledger::check_entry_id;
use mdkg_format::actor::is_person;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// One ledger op, in the form a ledger block, `mdkg entry update` and the
/// MCP `entry_update` tool share (A32).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Opens a finding, an issue, a question (`ask`) or an accepted
    /// decision.
    Add {
        kind: Kind,
        new: New,
    },
    /// Opens a decision as `proposed`.
    Propose(New),
    /// With `entry`, accepts a proposed decision; without, opens one as
    /// `accepted`.
    Decide {
        entry: Option<EntryRef>,
        new: Option<New>,
    },
    Fix {
        entry: EntryRef,
        sha: String,
        /// Every commit of the fix; `[sha]` when none is named (A27).
        commits: Vec<String>,
        /// On a reopened finding, by one of its fixers: these commits
        /// replace every one declared before (op `supersede`).
        supersede: bool,
        /// On a fixed or verified finding, by one of its fixers or a
        /// coordinator: the fix commit `sha` replaces, which has the same
        /// tree, as an identity-only amend leaves it (op `repoint`,
        /// ENTRYREPOINT).
        repoint: Option<String>,
        /// The paths of `sha` that fix this finding, each one `sha`
        /// changed (GATEWALK-PER-FINDING-SCOPE R1): its narrowed scope,
        /// which counts only once a reviewer confirms it. Empty: all of
        /// them.
        paths: Vec<String>,
    },
    Verify {
        entry: EntryRef,
        at: String,
        /// The verifier's watch scope, which holds every path the fix
        /// declared and may add more (Q5A): the paths whose later edit
        /// re-flags it. Empty: every path its fix commits changed.
        confirm_fix_paths: BTreeSet<String>,
    },
    /// An attestation, by one who may fix, that every fix commit of a
    /// finding, or `commits` of a requirement a review left `unmet`, is in
    /// head `at` (K6 and K6c, REALIGN1117): under Rule::Fix, it never
    /// verifies the finding nor marks the requirement met. With each fix
    /// commit in a main tip, it satisfies the gate's `fixes_unverified`
    /// for a finding, `requirements_open` for a requirement, and only
    /// that ([`evaluate_gate`](super::gate::evaluate_gate)).
    Attest {
        entry: EntryRef,
        at: String,
        /// A requirement's fix commits, at least one; a finding's come
        /// from its fixes, so it names none.
        commits: Vec<String>,
    },
    /// `attest` naming no entry (ATTESTUNREC): records a finding a review
    /// reported that no one recorded on the ledger, as one who may fix,
    /// fixed by `commits` (at least one, each after the head of the
    /// node's last closed review round) and attested at `at`, all at
    /// once. Opened by the attester, never by a reviewer, it backs no
    /// reviewer's `findings` verdict, and like any attestation it never
    /// verifies the finding, so only a reviewer's later verify does.
    AttestNew {
        new: New,
        at: String,
        commits: Vec<String>,
    },
    Reopen {
        entry: EntryRef,
        at: Option<String>,
        text: Option<String>,
    },
    Reject {
        entry: EntryRef,
        text: String,
    },
    Dispute {
        entry: EntryRef,
        text: String,
    },
    Residual {
        entry: EntryRef,
        text: String,
        /// For a verified finding that needs re-verify: the head whose
        /// walk's final SHA the residual is bound to (A29, "Re-verify").
        at: Option<String>,
    },
    /// `residual` with a `range` (`<base>..<final>`, a walk's) and
    /// `paths` instead of an `entry`: accepts condition 2's content
    /// failure for those paths when no first-parent commit of the walk
    /// touched them (`done --residual`; the orchestrator's ruling of
    /// 2026-11-11 on merges of main). Its reason text never covers a
    /// commit the walk made.
    ResidualWalk {
        range: String,
        paths: Vec<String>,
        text: String,
    },
    Outdated {
        entry: EntryRef,
        text: Option<String>,
    },
    Duplicate {
        entry: EntryRef,
        of: EntryRef,
    },
    Answer {
        entry: EntryRef,
        text: String,
    },
    Close {
        entry: EntryRef,
    },
    /// A person or a coordinator confirms that a review reported a
    /// finding its fixer recorded by attesting (ATTESTUNREC, root's ruling
    /// on V1 F1): until then its attestation settles nothing and its fix
    /// commits cover nothing ([`unconfirmed`](super::gate::unconfirmed)).
    Confirm {
        entry: EntryRef,
    },
    Withdraw {
        entry: EntryRef,
    },
    Resolve {
        entry: EntryRef,
    },
    Move {
        entry: EntryRef,
        to: String,
    },
    Req {
        req: String,
        state: ReqState,
        at: Option<String>,
        text: Option<String>,
    },
    /// An outside-turn coordinator relays an assigned reviewer's verdict.
    ReviewReceipt {
        round: EntryRef,
        reviewer: String,
        message: String,
        at: String,
        req: String,
        state: ReqState,
        text: Option<String>,
    },
    /// A reviewer opens a finding in its own name on a node an open
    /// review round assigns it by name: an `add` of kind `finding` that
    /// the ledger accepts only with that assignment (the MCP
    /// `review_finding` tool's op).
    ReviewFinding(New),
    /// A reviewer records its own verdict on a requirement, at the head
    /// an open review round on the node assigns it by name.
    ReviewVerdict {
        req: String,
        state: ReqState,
        at: String,
        text: Option<String>,
    },
    /// A coordinator's repair of a round opened before rounds were marked
    /// for routing (REVIEWWITHDRAW R6): withdraws `round`, whose request
    /// `request` went to `recipient` alone over `range`, for `successor`,
    /// a later round already open over the same range. A round opened
    /// since is withdrawn only by its successor's request
    /// ([`replace_round_in`](super::withdraw::replace_round_in)).
    ReviewWithdraw {
        round: EntryRef,
        request: String,
        recipient: String,
        range: String,
        successor: EntryRef,
        text: Option<String>,
    },
    /// A named reviewer completes a review round (A27, rule 8): the only
    /// op that moves a round.
    ReviewComplete {
        round: EntryRef,
        base: String,
        sha: String,
        verdict: Verdict,
        /// A clean verdict's watch scopes for the findings it verifies,
        /// by finding id (`F3:<path>` each), as `verify`'s.
        confirm_fix_paths: BTreeMap<String, BTreeSet<String>>,
    },
}

/// A scope path (Q5A): one repository-relative path as Git names it,
/// literally (commas, globs and tabs included), never absolute, empty,
/// `.`/`..`-stepping or holding a NUL.
pub(super) fn check_scope_path(path: &str, field: &str) -> Result<(), EntryError> {
    let bad = path.is_empty()
        || path.starts_with('/')
        || path.contains('\0')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
    if bad {
        return Err(Fields::bad(field));
    }
    Ok(())
}

fn scope_set(paths: Vec<String>, field: &str) -> Result<BTreeSet<String>, EntryError> {
    let mut out = BTreeSet::new();
    for p in paths {
        check_scope_path(&p, field)?;
        out.insert(p);
    }
    Ok(out)
}

impl Action {
    /// The op's name, as op objects spell it.
    pub fn name(&self) -> &'static str {
        match self {
            Action::Add { .. } => "add",
            Action::Propose(_) => "propose",
            Action::Decide { .. } => "decide",
            Action::Fix { .. } => "fix",
            Action::Verify { .. } => "verify",
            Action::Attest { .. } | Action::AttestNew { .. } => "attest",
            Action::Reopen { .. } => "reopen",
            Action::Reject { .. } => "reject",
            Action::Dispute { .. } => "dispute",
            Action::Residual { .. } | Action::ResidualWalk { .. } => "residual",
            Action::Outdated { .. } => "outdated",
            Action::Duplicate { .. } => "duplicate",
            Action::Answer { .. } => "answer",
            Action::Close { .. } => "close",
            Action::Confirm { .. } => "confirm",
            Action::Withdraw { .. } => "withdraw",
            Action::Resolve { .. } => "resolve",
            Action::Move { .. } => "move",
            Action::Req { .. } => "req",
            Action::ReviewReceipt { .. } => "review.receipt",
            Action::ReviewFinding(_) => "review.finding",
            Action::ReviewVerdict { .. } => "review.verdict",
            Action::ReviewWithdraw { .. } => "review.withdraw",
            Action::ReviewComplete { .. } => "review.complete",
        }
    }

    /// Whether a reviewer gives this op only from a checkout at the head
    /// it names ([`reviewed_here`](super::rules::reviewed_here)): a
    /// finding's verify, a review verdict and a round's completion. Such a
    /// checkout is the candidate's, whose tree may predate the node, so
    /// the op's node handles and folders are read on the graph authority
    /// instead ([`Env::head_checked`](super::Env::head_checked),
    /// ROUNDNODE); the head check itself stays exact.
    pub fn checks_head(&self) -> bool {
        matches!(
            self,
            Action::Verify { .. } | Action::ReviewVerdict { .. } | Action::ReviewComplete { .. }
        )
    }
}

/// An op and the node it's about, when it names one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    pub node: Option<String>,
    pub action: Action,
    /// A person's ruling the node's coordinator records on their behalf
    /// (`for` and `ruling`): only on `decide`, `req` and `residual`.
    pub delegation: Option<Delegation>,
}

/// A named person's ruling, given in chat, that the node's coordinator
/// records as theirs (`--for human:<name> --ruling <their words>`). The
/// ruling is the authority and the coordinator only its recorder: the
/// entry keeps both, under `delegated` ([`delegated_record`](super::rounds::delegated_record)), and counts
/// wherever the person's own would ([`acting_person`](super::rounds::acting_person)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delegation {
    /// The person, `human:<name>` ([`is_person`]).
    pub person: String,
    /// The person's words, non-empty.
    pub ruling: String,
}

/// The ops a coordinator may record as a person's ruling.
const DELEGABLE: [&str; 3] = ["decide", "req", "residual"];

/// Reads an op object's fields, refusing unknown ones and wrong types.
/// Refusals name the field only, never its value.
pub(super) struct Fields<'a> {
    obj: &'a Map<String, Value>,
    used: BTreeSet<&'static str>,
}

impl<'a> Fields<'a> {
    fn new(obj: &'a Map<String, Value>) -> Self {
        let mut used = BTreeSet::new();
        used.insert("op");
        used.insert("node");
        Self { obj, used }
    }

    pub(super) fn bad(field: &str) -> EntryError {
        EntryError::BadOp(field.to_string())
    }

    fn str(&mut self, key: &'static str) -> Result<Option<String>, EntryError> {
        self.used.insert(key);
        match self.obj.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(Self::bad(key)),
        }
    }

    fn need(&mut self, key: &'static str) -> Result<String, EntryError> {
        self.str(key)?.ok_or_else(|| Self::bad(key))
    }

    fn entry(&mut self, key: &'static str) -> Result<EntryRef, EntryError> {
        EntryRef::parse(&self.need(key)?).map_err(|_| Self::bad(key))
    }

    fn entries(&mut self, key: &'static str) -> Result<Vec<EntryRef>, EntryError> {
        self.strs(key)?
            .iter()
            .map(|s| EntryRef::parse(s).map_err(|_| Self::bad(key)))
            .collect()
    }

    fn strs(&mut self, key: &'static str) -> Result<Vec<String>, EntryError> {
        self.used.insert(key);
        match self.obj.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::String(s)) => Ok(vec![s.clone()]),
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| v.as_str().map(str::to_string).ok_or_else(|| Self::bad(key)))
                .collect(),
            Some(_) => Err(Self::bad(key)),
        }
    }

    fn bool(&mut self, key: &'static str) -> Result<bool, EntryError> {
        self.used.insert(key);
        match self.obj.get(key) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(Self::bad(key)),
        }
    }

    fn anchor(&mut self) -> Result<Option<Anchor>, EntryError> {
        self.used.insert("anchor");
        let bad = || Self::bad("anchor");
        match self.obj.get("anchor") {
            None | Some(Value::Null) => Ok(None),
            // `path:line`, or a bare path.
            Some(Value::String(s)) => Anchor::parse(s).map(Some).ok_or_else(bad),
            Some(Value::Object(o)) => {
                let path = o.get("path").and_then(Value::as_str).ok_or_else(bad)?;
                let line = match o.get("line") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or_else(bad)?),
                };
                if o.keys().any(|k| k != "path" && k != "line") {
                    return Err(bad());
                }
                Ok(Some(Anchor {
                    path: path.to_string(),
                    line,
                }))
            }
            Some(_) => Err(bad()),
        }
    }

    fn finish(self) -> Result<(), EntryError> {
        match self.obj.keys().find(|k| !self.used.contains(k.as_str())) {
            Some(k) => Err(Self::bad(k)),
            None => Ok(()),
        }
    }
}

impl Op {
    /// Parses one op object (A32's table). Unknown fields and wrong types
    /// are refused, naming the field.
    pub fn from_object(obj: &Map<String, Value>) -> Result<Self, EntryError> {
        let mut f = Fields::new(obj);
        let node = match obj.get("node") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(Fields::bad("node")),
        };
        let op = match obj.get("op") {
            Some(Value::String(s)) => s.clone(),
            _ => return Err(Fields::bad("op")),
        };
        let new = |f: &mut Fields<'_>| -> Result<New, EntryError> {
            Ok(New {
                title: f.need("title")?,
                text: f.str("text")?,
                slot: f.str("slot")?,
                supersedes: f.entries("supersedes")?,
                evidence: f.strs("evidence")?,
                ..New::default()
            })
        };
        let action = match op.as_str() {
            "add" | "ask" => {
                let kind = if op == "ask" {
                    f.used.insert("kind");
                    match f.obj.get("kind").and_then(Value::as_str) {
                        None | Some("question") => Kind::Question,
                        Some(_) => return Err(Fields::bad("kind")),
                    }
                } else {
                    let name = f.need("kind")?;
                    match Kind::parse(&name) {
                        Some(
                            k @ (Kind::Finding | Kind::Issue | Kind::Question | Kind::Decision),
                        ) => k,
                        _ => return Err(Fields::bad("kind")),
                    }
                };
                let mut n = New {
                    title: f.need("title")?,
                    text: f.str("text")?,
                    severity: f.str("severity")?,
                    anchor: f.anchor()?,
                    requirement: f.strs("requirement")?,
                    asked_of: f.str("asked_of")?,
                    blocking: f.bool("blocking")?,
                    slot: f.str("slot")?,
                    refs: f.entries("refs")?,
                    ..New::default()
                };
                if kind == Kind::Decision {
                    n.supersedes = f.entries("supersedes")?;
                    n.evidence = f.strs("evidence")?;
                }
                Action::Add { kind, new: n }
            }
            "propose" => Action::Propose(new(&mut f)?),
            "decide" => {
                f.used.insert("entry");
                if obj.contains_key("entry") {
                    Action::Decide {
                        entry: Some(f.entry("entry")?),
                        new: None,
                    }
                } else {
                    let mut n = new(&mut f)?;
                    n.r#override = match f.str("override")? {
                        None => None,
                        Some(o) => {
                            Some(Override::parse(&o).ok_or_else(|| Fields::bad("override"))?)
                        }
                    };
                    Action::Decide {
                        entry: None,
                        new: Some(n),
                    }
                }
            }
            "fix" => Action::Fix {
                entry: f.entry("entry")?,
                sha: f.need("sha")?,
                commits: f.strs("commits")?,
                supersede: f.bool("supersede")?,
                repoint: f.str("repoint")?,
                paths: scope_set(f.strs("paths")?, "paths")?.into_iter().collect(),
            },
            "verify" => Action::Verify {
                entry: f.entry("entry")?,
                at: f.need("at")?,
                confirm_fix_paths: scope_set(f.strs("confirm_fix_paths")?, "confirm_fix_paths")?,
            },
            // A title and no entry: the finding it records (ATTESTUNREC).
            "attest" if obj.get("entry").is_none() && obj.get("title").is_some() => {
                Action::AttestNew {
                    new: New {
                        title: f.need("title")?,
                        text: f.str("text")?,
                        severity: f.str("severity")?,
                        anchor: f.anchor()?,
                        ..New::default()
                    },
                    at: f.need("at")?,
                    commits: f.strs("commits")?,
                }
            }
            "attest" => Action::Attest {
                entry: f.entry("entry")?,
                at: f.need("at")?,
                commits: f.strs("commits")?,
            },
            "reopen" => Action::Reopen {
                entry: f.entry("entry")?,
                at: f.str("at")?,
                text: f.str("text")?,
            },
            "reject" => Action::Reject {
                entry: f.entry("entry")?,
                text: f.need("text")?,
            },
            "dispute" => Action::Dispute {
                entry: f.entry("entry")?,
                text: f.need("text")?,
            },
            "residual" if obj.get("entry").is_none() && obj.get("range").is_some() => {
                Action::ResidualWalk {
                    range: f.need("range")?,
                    paths: f.strs("paths")?,
                    text: f.need("text")?,
                }
            }
            "residual" => Action::Residual {
                entry: f.entry("entry")?,
                text: f.need("text")?,
                at: f.str("at")?,
            },
            "outdated" => Action::Outdated {
                entry: f.entry("entry")?,
                text: f.str("text")?,
            },
            "duplicate" => Action::Duplicate {
                entry: f.entry("entry")?,
                of: f.entry("of")?,
            },
            "answer" => Action::Answer {
                entry: f.entry("entry")?,
                text: f.need("text")?,
            },
            "close" => Action::Close {
                entry: f.entry("entry")?,
            },
            "confirm" => Action::Confirm {
                entry: f.entry("entry")?,
            },
            "withdraw" => Action::Withdraw {
                entry: f.entry("entry")?,
            },
            "resolve" => Action::Resolve {
                entry: f.entry("entry")?,
            },
            "move" => Action::Move {
                entry: f.entry("entry")?,
                to: f.need("to")?,
            },
            "req" => {
                let req = f.need("req")?;
                if !req.starts_with('R') || check_entry_id(&req).is_err() {
                    return Err(Fields::bad("req"));
                }
                let state = match f.need("state")?.as_str() {
                    "met" => ReqState::Met,
                    "unmet" => ReqState::Unmet,
                    "waived" => ReqState::Waived,
                    _ => return Err(Fields::bad("state")),
                };
                Action::Req {
                    req,
                    state,
                    at: f.str("at")?,
                    text: f.str("text")?,
                }
            }
            "review.receipt" => {
                let round = f.entry("round")?;
                if !round.id.starts_with('V') {
                    return Err(Fields::bad("round"));
                }
                let req = f.need("req")?;
                check_req_id(&req)?;
                let state = match f.need("state")?.as_str() {
                    "met" => ReqState::Met,
                    "unmet" => ReqState::Unmet,
                    _ => return Err(Fields::bad("state")),
                };
                Action::ReviewReceipt {
                    round,
                    reviewer: f.need("reviewer")?,
                    message: f.need("message")?,
                    at: f.need("at")?,
                    req,
                    state,
                    text: f.str("text")?,
                }
            }
            "review.finding" => Action::ReviewFinding(New {
                title: f.need("title")?,
                text: f.str("text")?,
                severity: f.str("severity")?,
                anchor: f.anchor()?,
                ..New::default()
            }),
            "review.verdict" => {
                let req = f.need("req")?;
                check_req_id(&req)?;
                let state = match f.need("state")?.as_str() {
                    "met" => ReqState::Met,
                    "unmet" => ReqState::Unmet,
                    _ => return Err(Fields::bad("state")),
                };
                Action::ReviewVerdict {
                    req,
                    state,
                    at: f.need("at")?,
                    text: f.str("text")?,
                }
            }
            "review.withdraw" => {
                let round = f.entry("round")?;
                let successor = f.entry("successor")?;
                if !round.id.starts_with('V') {
                    return Err(Fields::bad("round"));
                }
                if !successor.id.starts_with('V') {
                    return Err(Fields::bad("successor"));
                }
                Action::ReviewWithdraw {
                    round,
                    request: f.need("request")?,
                    recipient: f.need("recipient")?,
                    range: f.need("range")?,
                    successor,
                    text: f.str("text")?,
                }
            }
            "review.complete" => {
                let round = f.entry("round")?;
                if !round.id.starts_with('V') {
                    return Err(Fields::bad("round"));
                }
                let range = f.need("range")?;
                let (base, sha) = range
                    .split_once("..")
                    .filter(|(b, s)| !b.is_empty() && !s.is_empty() && !s.starts_with('.'))
                    .ok_or_else(|| Fields::bad("range"))?;
                let verdict = match f.need("verdict")?.as_str() {
                    "clean" => Verdict::Clean,
                    "findings" => Verdict::Findings,
                    _ => return Err(Fields::bad("verdict")),
                };
                let mut confirm_fix_paths: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
                for given in f.strs("confirm_fix_paths")? {
                    let bad = || Fields::bad("confirm_fix_paths");
                    let (id, path) = given.split_once(':').ok_or_else(bad)?;
                    if !id.starts_with('F') || check_entry_id(id).is_err() {
                        return Err(bad());
                    }
                    check_scope_path(path, "confirm_fix_paths")?;
                    confirm_fix_paths
                        .entry(id.to_string())
                        .or_default()
                        .insert(path.to_string());
                }
                Action::ReviewComplete {
                    round,
                    base: base.to_string(),
                    sha: sha.to_string(),
                    verdict,
                    confirm_fix_paths,
                }
            }
            _ => return Err(Fields::bad("op")),
        };
        let delegation = if DELEGABLE.contains(&op.as_str()) {
            delegation(&mut f)?
        } else {
            None
        };
        f.finish()?;
        // A head-checked op names its node only by its full id, never a
        // handle another node could answer to (ROUNDNODE V4 F5).
        if action.checks_head() {
            let named = match &action {
                Action::Verify { entry, .. } => Some(("entry", entry)),
                Action::ReviewComplete { round, .. } => Some(("round", round)),
                _ => None,
            };
            let handles = node
                .as_deref()
                .map(|n| ("node", n))
                .into_iter()
                .chain(named.and_then(|(field, r)| Some((field, r.node.as_deref()?))));
            for (field, handle) in handles {
                if !is_full_id(handle) {
                    return Err(EntryError::ShortHandle(field.into()));
                }
            }
        }
        Ok(Op {
            node,
            action,
            delegation,
        })
    }
}

/// Whether `handle` is a node's full canonical id, `<type>-<uuid>` as the
/// node's `id` spells it: the only handle a head-checked op takes
/// ([`Action::checks_head`]; ROUNDNODE V4 F5). A prefix, a qid, a legacy id
/// or a title fragment could name another node on the graph than the one
/// reviewed, so none is ever resolved for such an op.
pub fn is_full_id(handle: &str) -> bool {
    crate::ledger::NodeLink::of(handle).is_ok_and(|l| l.id == handle)
}

/// An op object's `for` and `ruling`, both or neither: `for` names a
/// person ([`is_person`]), and `ruling` holds their words, not blank.
pub(super) fn delegation(f: &mut Fields<'_>) -> Result<Option<Delegation>, EntryError> {
    match (f.str("for")?, f.str("ruling")?) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(Fields::bad("for")),
        (Some(_), None) => Err(Fields::bad("ruling")),
        (Some(person), Some(ruling)) => {
            if !is_person(&person) {
                return Err(Fields::bad("for"));
            }
            if ruling.trim().is_empty() || ruling.len() > TEXT_MAX {
                return Err(EntryError::BadText("ruling"));
            }
            Ok(Some(Delegation { person, ruling }))
        }
    }
}

/// The fields an op object may carry besides `op` and `node`, across all
/// of its forms ([`Op::from_object`] refuses any other, naming it): what
/// a command line or a help text may offer for the op. `None` for an op
/// that isn't one. A test holds this to the parser both ways.
pub fn op_fields(op: &str) -> Option<&'static [&'static str]> {
    op_shape(op).map(|(fields, _)| fields)
}

/// The string fields required in every form of this op.
pub fn op_required_fields(op: &str) -> Option<&'static [&'static str]> {
    op_shape(op).map(|(fields, required)| &fields[..required])
}

/// Accepted fields with those required in every form first.
fn op_shape(op: &str) -> Option<(&'static [&'static str], usize)> {
    const NEW: &[&str] = &[
        "title",
        "kind",
        "text",
        "severity",
        "anchor",
        "requirement",
        "asked_of",
        "blocking",
        "slot",
        "refs",
    ];
    Some(match op {
        // A decision's `supersedes`, besides the fields of any new entry.
        "add" => (
            &[
                "kind",
                "title",
                "text",
                "severity",
                "anchor",
                "requirement",
                "asked_of",
                "blocking",
                "slot",
                "refs",
                "supersedes",
            ],
            2,
        ),
        "ask" => (NEW, 1),
        "propose" => (&["title", "text", "slot", "supersedes"], 1),
        // `entry` accepts a proposed decision; the rest record a new one.
        "decide" => (
            &[
                "entry",
                "title",
                "text",
                "slot",
                "supersedes",
                "override",
                "for",
                "ruling",
            ],
            0,
        ),
        "fix" => (
            &["entry", "sha", "commits", "supersede", "repoint", "paths"],
            2,
        ),
        "verify" => (&["entry", "at", "confirm_fix_paths"], 2),
        // An entry's attestation, or (`title` and no `entry`) the finding
        // it records with its fix commits (ATTESTUNREC).
        "attest" => (
            &[
                "at", "entry", "commits", "title", "text", "severity", "anchor",
            ],
            1,
        ),
        "reopen" => (&["entry", "at", "text"], 1),
        "reject" | "dispute" | "answer" => (&["entry", "text"], 2),
        // An entry's residual, or a range's (`range`, `paths`).
        "residual" => (
            &["text", "entry", "at", "range", "paths", "for", "ruling"],
            1,
        ),
        "outdated" => (&["entry", "text"], 1),
        "duplicate" => (&["entry", "of"], 2),
        "close" | "confirm" | "withdraw" | "resolve" => (&["entry"], 1),
        "move" => (&["entry", "to"], 2),
        "req" => (&["req", "state", "at", "text", "for", "ruling"], 2),
        "review.receipt" => (
            &["round", "req", "state", "reviewer", "message", "at", "text"],
            6,
        ),
        "review.finding" => (&["title", "text", "severity", "anchor"], 1),
        "review.verdict" => (&["req", "state", "at", "text"], 3),
        "review.withdraw" => (
            &[
                "round",
                "request",
                "recipient",
                "range",
                "successor",
                "text",
            ],
            5,
        ),
        "review.complete" => (&["round", "range", "verdict", "confirm_fix_paths"], 3),
        _ => return None,
    })
}
