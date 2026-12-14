//! The close gate: a node's entries, the filters over them, and the
//! evaluation of whether the node may close.

use super::fixes::fix_record;
use super::rounds::{
    PROMOTED, Round, Starts, WALK_WORK, Witnesses, final_round, present_rounds, rounds_in,
    rounds_now, walks_to, walks_within,
};
use super::rows::{load, load_all};
use super::{Entry, EntryError, Env, Kind, RequirementKey, Verdict, close, landing};
use crate::ledger::{NodeLink, message_seq};
use crate::wave_receipt::Receipt;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{borrow::Cow, collections::BTreeSet};

/// One node's ledger listing ([`Store::entry_lists`](crate::store::Store::entry_lists)).
#[derive(Debug, Clone)]
pub struct NodeEntries {
    pub node: NodeLink,
    /// The node's entries that match the filter, by kind letter and number.
    pub entries: Vec<Entry>,
    /// The latest recorded completion reason, present only in unfiltered lists.
    pub done_reason: Option<String>,
    /// Its open blocking questions' ids, over all its entries.
    pub input_required: Vec<String>,
    /// Its decisions in force, over all its entries.
    pub decisions_in_force: Vec<String>,
}

/// Which nodes [`Store::entry_lists`](crate::store::Store::entry_lists) lists.
#[derive(Debug, Clone, Copy)]
pub enum NodeSet<'a> {
    /// These nodes, in the order given, each once and each listed even
    /// when nothing matches.
    Named(&'a [NodeLink]),
    /// Every node of these (a graph's nodes) with a matching entry or
    /// a listed done reason, by node id. Nodes not given, such as another
    /// graph's sharing the store or a node since removed, are left out.
    Of(&'a [NodeLink]),
}

/// Which entries a list read returns.
#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub kind: Option<Kind>,
    pub state: Option<String>,
    pub severity: Option<String>,
    pub asked_of: Option<String>,
    pub blocking: Option<bool>,
}

impl Filter {
    pub(super) fn is_empty(&self) -> bool {
        matches!(
            self,
            Self {
                kind: None,
                state: None,
                severity: None,
                asked_of: None,
                blocking: None,
            }
        )
    }

    /// Whether `e` passes every filter given.
    pub fn matches(&self, e: &Entry) -> bool {
        self.kind.is_none_or(|k| k == e.kind)
            && self.state.as_deref().is_none_or(|s| s == e.state)
            && self
                .severity
                .as_deref()
                .is_none_or(|s| e.severity.as_deref() == Some(s))
            && self
                .asked_of
                .as_deref()
                .is_none_or(|a| e.asked_of() == Some(a))
            && self.blocking.is_none_or(|b| b == e.blocking)
    }
}

/// Counts a node's open entries for `entries_open`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenCounts {
    pub finding: u64,
    pub question: u64,
    pub issue: u64,
    pub req: u64,
}

/// A node's decisions in force: its accepted decisions, the
/// latest per slot; one with no slot is its own slot.
pub fn decisions_in_force(entries: &[Entry]) -> Vec<&Entry> {
    let mut out: Vec<&Entry> = Vec::new();
    let number = |e: &Entry| e.id[1..].parse::<u64>().unwrap_or_default();
    for e in entries
        .iter()
        .filter(|e| e.kind == Kind::Decision && e.state == "accepted")
    {
        match &e.slot {
            None => out.push(e),
            Some(slot) => match out.iter().position(|o| o.slot.as_ref() == Some(slot)) {
                Some(i) if number(out[i]) < number(e) => out[i] = e,
                Some(_) => {}
                None => out.push(e),
            },
        }
    }
    out.sort_by_key(|e| number(e));
    out
}

/// A node's open blocking questions: it is input required
/// while there is one.
pub fn input_required(entries: &[Entry]) -> Vec<&Entry> {
    entries
        .iter()
        .filter(|e| e.kind == Kind::Question && e.blocking && e.state == "open")
        .collect()
}

/// One condition of the gate that fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateFailure {
    /// The condition's number, 1 to 5.
    pub condition: u8,
    /// `findings_open`, `fixes_unverified`, `not_contained`,
    /// `input_required`, `requirements_open` or `design_edit`.
    pub reason: &'static str,
    /// The entries or requirements it names (`F3`, `R2`).
    pub items: Vec<String>,
    /// Whether `--residual` may record it (condition 2's out-of-range
    /// verified findings and condition 5 never).
    pub residual: bool,
    pub hint: String,
    /// Condition 2's facts: the finding, the walk's final SHA `final`,
    /// and the `paths` that failed; null elsewhere.
    pub data: Value,
}

impl GateFailure {
    pub fn to_json(&self) -> Value {
        json!({
            "condition": self.condition,
            "reason": self.reason,
            "items": self.items,
            "residual": self.residual,
            "hint": self.hint,
            "data": self.data,
        })
    }
}

/// The gate's verdict for conditions 1 to 4. Condition 5 reads
/// design-node content in git, so the caller adds it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gate {
    /// `S`: the node's highest `entry_events` seq when it was read.
    pub upto: u64,
    pub failures: Vec<GateFailure>,
    /// Condition 2 for `minor` and `info` findings.
    pub warnings: Vec<GateFailure>,
    /// The walk `(B, F)` from a work base to the final round by ancestry
    /// at `at`, the deepest, whether or not condition 2 needed it; none
    /// without one.
    pub range: Option<(String, String)>,
    /// The paths of the uncovered commits outside every landing that a
    /// walk residual accepted (the landing check's `main_unattributed`;
    /// the settle record's `waived`).
    pub waived: Vec<String>,
    /// The uncovered commits that walk residual accepted, each `{commit,
    /// why, paths}` (the settle record's `residue`).
    pub residue: Vec<Value>,
    /// The task's landings, each `{merge, first, side}`: the merge that
    /// brought a closed round's head into `at`. The settle record keeps them,
    /// and a settled read checks that the done revision arrived where they're
    /// in history.
    pub landings: Vec<Value>,
    /// The fixed findings whose attestation, with each fix commit in a
    /// main tip, satisfied `fixes_unverified`, then the unmet
    /// requirements whose attestation satisfied `requirements_open`:
    /// `{entry, by, sha, commits}` ([`Containment::attested`]).
    /// They stay `fixed` or `unmet`, so a reader tells them from verified
    /// findings and met requirements; the settle record keeps them.
    pub attested: Vec<Value>,
    /// The final round by ancestry, on the gated node.
    pub final_round: Option<String>,
    /// Closed rounds used by the walk or landing checks.
    pub rounds: Vec<ReviewEvidence>,
    /// Landed wave receipts used by the landing check.
    pub receipts: Vec<Receipt>,
}

impl Gate {
    pub fn ok(&self) -> bool {
        self.failures.is_empty()
    }
}

/// A selected round and the range it actually reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewEvidence {
    pub node: NodeLink,
    pub round: String,
    pub seq: Option<u64>,
    pub base: String,
    pub head: String,
    pub verdict: Option<Verdict>,
}

fn review_evidence(
    ledger: &Connection,
    used: BTreeSet<(String, String)>,
) -> Result<Vec<ReviewEvidence>, EntryError> {
    let mut evidence = Vec::new();
    for (uuid, id) in used {
        let Some(e) = load(ledger, &uuid, &id)? else {
            continue;
        };
        let Some((base, head)) = e.reviewed_range() else {
            continue;
        };
        let seq = match e.data.get("request").and_then(Value::as_str) {
            Some(request) => message_seq(ledger, request)?,
            None => None,
        };
        evidence.push(ReviewEvidence {
            verdict: round_verdict(&e),
            node: e.node,
            round: id,
            seq,
            base,
            head,
        });
    }
    Ok(evidence)
}

/// Whether an attestation can settle entry `e`'s gate condition: a
/// `fixed` finding's `fixes_unverified`, an `unmet` requirement's
/// `requirements_open`. Other states are settled, or open, without it.
fn attestable(e: &Entry) -> bool {
    matches!(
        (e.kind, e.state.as_str()),
        (Kind::Finding, "fixed") | (Kind::Req, "unmet")
    ) && !unconfirmed(e)
}

/// The fix set that was verified, with the single-SHA fallback for older rows.
fn verified_fixes(e: &Entry) -> Vec<&str> {
    let mut fixes: Vec<_> = e
        .data
        .get("verified")
        .and_then(|v| v.get("fix_commits"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if fixes.is_empty() {
        fixes.extend(e.fix_sha());
    }
    fixes
}

fn verifying_round(e: &Entry) -> Option<&str> {
    e.data.get("verified")?.get("review")?.as_str()
}

/// The paths re-verify watches for verified finding `e`: its fix
/// commits' `fix_paths` (the evidence), with any path its verifier's
/// confirmed scope adds (`watch_paths`). `None` when its
/// verification recorded no `fix_paths`, as one recorded before they
/// were kept.
fn verified_fix_paths(e: &Entry) -> Option<BTreeSet<String>> {
    let v = e.data.get("verified")?;
    let strs = |k: &str| -> Vec<String> {
        v.get(k)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    v.get("fix_paths").and_then(Value::as_array)?;
    Some(
        strs("fix_paths")
            .into_iter()
            .chain(strs("watch_paths"))
            .collect(),
    )
}

/// Rebuild the fix paths when an older verification did not record them:
/// every path its fix commits changed. A commit whose history can't be
/// read returns `Ok(None)` so the caller fails closed per-finding as
/// `needs_reverify` (`unread`), never aborting the whole node gate.
fn resolved_fix_paths(env: &dyn Env, e: &Entry) -> Result<Option<BTreeSet<String>>, EntryError> {
    if let Some(paths) = verified_fix_paths(e) {
        return Ok(Some(paths));
    }
    let mut paths = BTreeSet::new();
    for c in verified_fixes(e) {
        match env.commit_paths(c) {
            Ok((changed, _)) => paths.extend(changed),
            Err(EntryError::Git(_) | EntryError::UnknownCommit(_)) => return Ok(None),
            Err(err) => return Err(err),
        }
    }
    Ok(Some(paths))
}

/// Compare entries in the two trees directly, including mode changes
/// and deletions. This sees changes from main and merge resolutions.
fn changed_fix_paths(
    env: &dyn Env,
    from: &str,
    to: &str,
    paths: &BTreeSet<String>,
) -> Result<BTreeSet<String>, EntryError> {
    let mut changed = BTreeSet::new();
    if from != to {
        for path in paths {
            if env.tree_entry(from, path)? != env.tree_entry(to, path)? {
                changed.insert(path.clone());
            }
        }
    }
    Ok(changed)
}

/// Whether a SHA lies in a walk's range, through any parent.
fn inside(env: &dyn Env, sha: &str, base: &str, head: &str) -> Result<bool, EntryError> {
    Ok(env.contains(sha, head)? && !env.contains(sha, base)?)
}

/// Whether `e` is a finding its fixer recorded by attesting that no
/// person or coordinator has confirmed: its attestation settles nothing
/// and covers nothing until a `confirm`.
pub(super) fn unconfirmed(e: &Entry) -> bool {
    e.data
        .get("recorded")
        .is_some_and(|r| r.get("via") == Some(&json!("attest")) && r.get("confirmed").is_none())
}

/// Condition 2's containment check with its Git reads memoized
/// across the node's findings: each finding's walk and re-verify, and the
/// task's landing check ([`landing::landing_residue`]).
pub(super) struct Containment<'a> {
    at: &'a str,
    env: &'a dyn Env,
    entries: &'a [Entry],
    /// A gate judges the caller's pinned body. A standalone landing
    /// check gets the current terms from the graph through the env.
    requirements: Option<&'a [RequirementKey]>,
    /// The node's closed rounds as stored ([`rounds_in`], [`present_rounds`]): the landing
    /// judge's bound as it was before gate-time starts reads them.
    stored: Vec<Round>,
    /// Whether gate-time starts are taken.
    starts: Starts,
    /// The node's closed rounds, with the gate-time starts
    /// ([`rounds_now`]) under [`Starts::AtGate`].
    rounds: Vec<Round>,
    /// Each promoted round's witness, by round id.
    witnesses: Witnesses,
    /// The walks ending at the final round's head F: today's first, then
    /// those gate-time starts opened ([`Self::new`]).
    walks: Vec<Vec<Round>>,
    last: Option<Round>,
    /// The final round's own range when no walk from a stored start
    /// reached it: the binding a landing `waives_walk` residual had then,
    /// which still binds.
    legacy_bounds: Option<(String, String)>,
    /// The round ids used by the checks outside the landing judge.
    used_rounds: BTreeSet<String>,
    /// The ledger, for other nodes' rounds and the wave receipts.
    ledger: &'a Connection,
    /// The gated node's UUID, lowercase.
    node_uuid: String,
    /// The main ref's tips, read once.
    main_tips: Option<Vec<String>>,
    /// Per finding id, [`Self::attested`]'s record, read once.
    attested_by_entry: std::collections::HashMap<String, Option<Value>>,
    /// [`Self::attested_fixes`]'s list, read once.
    attested_fixes: Option<Vec<Value>>,
    /// The landing check's verdict, read once.
    landed: Option<landing::LandingResidue>,
}

struct FixCoverage<'a> {
    outside: Vec<&'a str>,
    earlier_rounds: BTreeSet<String>,
}

impl<'a> Containment<'a> {
    pub(super) fn new(
        entries: &'a [Entry],
        at: &'a str,
        env: &'a dyn Env,
        ledger: &'a Connection,
        starts: Starts,
    ) -> Result<Self, EntryError> {
        let owned = |w: Vec<&Round>| -> Vec<Round> { w.into_iter().cloned().collect() };
        // Today's: the final round and its walks from stored starts, with
        // today's budget and refusal.
        let stored = present_rounds(rounds_in(entries, true), env)?;
        let today = final_round(&stored, at, env)?.cloned();
        let (mut walks, used): (Vec<Vec<Round>>, usize) = match &today {
            Some(l) => {
                let (w, used) = walks_within(&stored, l, WALK_WORK)?;
                (w.into_iter().map(owned).collect(), used)
            }
            None => (Vec::new(), 0),
        };
        let stored_range = walks
            .first()
            .map(|w| (w[0].base.clone(), w[w.len() - 1].head.clone()));
        let legacy_bounds = match &today {
            Some(l) if walks.is_empty() => Some((l.base.clone(), l.head.clone())),
            _ => None,
        };
        let (rounds, witnesses) = match starts {
            Starts::AtGate => rounds_now(ledger, entries, true, env)?,
            Starts::Stored => (stored.clone(), Witnesses::new()),
        };
        let mut last = today.clone();
        if let Some(l) = &today
            && starts == Starts::AtGate
        {
            let at_f: Vec<&Round> = rounds
                .iter()
                .filter(|r| r.closed && r.head == l.head)
                .collect();
            if !witnesses.is_empty() || at_f.len() > 1 {
                let found = extra_walks(&rounds, &at_f, &l.id, WALK_WORK - used)?;
                let key = |w: &[Round]| -> Vec<(String, String)> {
                    w.iter().map(|r| (r.base.clone(), r.head.clone())).collect()
                };
                for w in found {
                    if !walks.iter().any(|x| key(x) == key(&w)) {
                        walks.push(w);
                    }
                }
                // With no walk of today's, the final round is the one
                // the first walk now ends at.
                if stored_range.is_none()
                    && let Some(w) = walks.first()
                {
                    last = w.last().cloned();
                }
            }
        }
        Ok(Self {
            at,
            env,
            entries,
            requirements: None,
            stored,
            starts,
            rounds,
            witnesses,
            walks,
            last,
            legacy_bounds,
            used_rounds: BTreeSet::new(),
            ledger,
            node_uuid: entries
                .first()
                .map(|e| e.node.uuid.to_ascii_lowercase())
                .unwrap_or_default(),
            main_tips: None,
            attested_by_entry: Default::default(),
            attested_fixes: None,
            landed: None,
        })
    }

    fn range(&mut self) -> Option<(String, String)> {
        let w = self.walks.first()?;
        self.used_rounds.extend(w.iter().map(|r| r.id.clone()));
        Some((w[0].base.clone(), w[w.len() - 1].head.clone()))
    }

    /// The witnesses of the promoted rounds among the walks the checks
    /// used, as `(node UUID, round)` keys for the gate's evidence.
    fn used_witnesses(&self) -> BTreeSet<(String, String)> {
        self.used_rounds
            .iter()
            .filter_map(|id| self.witnesses.get(id))
            .map(|w| (w.node_uuid.clone(), w.round.clone()))
            .collect()
    }

    /// The landing check, read once; `None` without a final round.
    pub(super) fn landed(&mut self) -> Result<Option<landing::LandingResidue>, EntryError> {
        if self.last.is_none() {
            return Ok(None);
        }
        if self.landed.is_none() {
            let attested: BTreeSet<String> = self
                .attested_fixes()?
                .iter()
                .filter_map(|c| c["commit"].as_str().map(str::to_string))
                .collect();
            let found = landing::landing_residue(
                self.env,
                self.ledger,
                &self.node_uuid,
                &self.rounds,
                &self.stored,
                self.starts,
                &self.witnesses,
                self.at,
                &attested,
            )?;
            self.landed = Some(found);
        }
        Ok(self.landed.clone())
    }

    /// Fix paths touched since verification (or a residual's head). Another
    /// walk can bound the landing above an edit on this walk, so inspect both
    /// the first-parent range and the landed commits outside `from`'s history.
    /// A merge touches a fix path when it differs from a parent there and the
    /// path is not a clean remerge.
    fn own_after(
        &mut self,
        from: &str,
        to: &str,
        fix: &BTreeSet<String>,
    ) -> Result<Option<BTreeSet<String>>, EntryError> {
        let mut paths = BTreeSet::new();
        if fix.is_empty() {
            return Ok(Some(paths));
        }
        let Some(mut commits) = self.env.verification_range(from, to)? else {
            return Ok(None);
        };
        if let Some(landing) = self.landed()? {
            let on_line: BTreeSet<_> = commits.iter().map(|(c, _)| c.clone()).collect();
            for (c, parents) in landing.landed {
                if c == from || on_line.contains(&c) {
                    continue;
                }
                match self.env.verification_contains(&c, from)? {
                    Some(false) => commits.push((c, parents)),
                    Some(true) => (),
                    None => return Ok(None),
                }
            }
        }
        for (c, parents) in commits {
            if parents.len() < 2 {
                let parent = parents.first().map(String::as_str);
                let Some(changed) = self.env.verification_paths(parent, &c)? else {
                    return Ok(None);
                };
                paths.extend(changed.intersection(fix).cloned());
                continue;
            }
            let mut differs = BTreeSet::new();
            for parent in &parents {
                let Some(changed) = self.env.verification_paths(Some(parent), &c)? else {
                    return Ok(None);
                };
                differs.extend(changed.intersection(fix).cloned());
            }
            for p in differs {
                if parents.len() == 2 {
                    match self
                        .env
                        .verification_remerge(&c, std::slice::from_ref(&p))?
                    {
                        Some(true) => continue,
                        Some(false) => (),
                        None => return Ok(None),
                    }
                }
                paths.insert(p);
            }
        }
        Ok(Some(paths))
    }

    /// The first main tip whose history holds commit `sha`, the tips read
    /// once; none when the main ref can't be read, which holds nothing.
    fn main_tip_holding(&mut self, sha: &str) -> Result<Option<String>, EntryError> {
        for tip in self.main_tips() {
            if self.env.contains(sha, &tip)? {
                return Ok(Some(tip));
            }
        }
        Ok(None)
    }

    /// The main ref's tips, read once; none when it can't be read.
    fn main_tips(&mut self) -> Vec<String> {
        self.main_tips
            .get_or_insert_with(|| self.env.main_tips().ok().flatten().unwrap_or_default())
            .clone()
    }

    /// Whether fixed finding `e`'s attestation satisfies condition 2's
    /// `fixes_unverified`, or unmet requirement `e`'s condition 4's
    /// `requirements_open`: it has one, and each of its fix commits
    /// (a finding's every one declared and not superseded, [`fix_record`];
    /// a requirement's those its attestation names) is in the attested
    /// head's history, in `at`'s, and in a main tip's, where a wave's
    /// merge leaves it ([`Self::main_tip_holding`]). None with no fix commit. Its
    /// record for the gate's `attested` when it does: `{entry, by, sha,
    /// commits: [{commit, by: "main", tip}]}`. It leaves the finding
    /// `fixed`, never `verified`, and the requirement `unmet`: its fix
    /// commits cover themselves in a landing's residue
    /// ([`Self::attested_fixes`]).
    fn attested(&mut self, e: &Entry) -> Result<Option<Value>, EntryError> {
        if let Some(record) = self.attested_by_entry.get(&e.id) {
            return Ok(record.clone());
        }
        let record = self.attestation(e)?;
        self.attested_by_entry.insert(e.id.clone(), record.clone());
        Ok(record)
    }

    /// [`Self::attested`]'s record, read.
    fn attestation(&mut self, e: &Entry) -> Result<Option<Value>, EntryError> {
        let Some(attested) = e.data.get("attested") else {
            return Ok(None);
        };
        if e.kind == Kind::Req {
            let current = match self.requirements {
                Some(reqs) => reqs.iter().any(|r| r.matches(e)),
                None => self
                    .env
                    .requirement_digest(&e.node, &e.id)?
                    .filter(|d| !d.is_empty())
                    .is_some_and(|d| e.requirement_digest() == Some(d.as_str())),
            };
            if !current {
                return Ok(None);
            }
        }
        let Some(head) = attested.get("sha").and_then(Value::as_str) else {
            return Ok(None);
        };
        let commits = match e.kind {
            Kind::Req => attested
                .get("commits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => fix_record(self.ledger, e)?.0,
        };
        if commits.is_empty() {
            return Ok(None);
        }
        let mut held = Vec::new();
        for c in &commits {
            if !self.env.contains(c, head)? || !self.env.contains(c, self.at)? {
                return Ok(None);
            }
            match self.main_tip_holding(c)? {
                Some(tip) => held.push(json!({"commit": c, "by": "main", "tip": tip})),
                None => return Ok(None),
            }
        }
        Ok(Some(json!({
            "entry": e.id,
            "by": attested.get("by").cloned().unwrap_or(Value::Null),
            "sha": head,
            "commits": held,
        })))
    }

    /// Each fix commit of this node's `fixed` findings, or `unmet`
    /// requirements, whose attestation [`Self::attested`] accepts, so a main
    /// tip holds it, a finished wave's receipt: it covers itself in a
    /// landing's residue, so a final fix made after a second review settles
    /// with no third round. `{commit, by: "attested_fix", entry, tip}`, read
    /// once.
    fn attested_fixes(&mut self) -> Result<Vec<Value>, EntryError> {
        if self.attested_fixes.is_none() {
            let mut found = Vec::new();
            let entries = self.entries;
            for e in entries.iter().filter(|e| attestable(e)) {
                let Some(record) = self.attested(e)? else {
                    continue;
                };
                for c in record["commits"].as_array().into_iter().flatten() {
                    found.push(json!({
                        "commit": c["commit"], "by": "attested_fix", "entry": e.id,
                        "tip": c["tip"],
                    }));
                }
            }
            self.attested_fixes = Some(found);
        }
        Ok(self.attested_fixes.clone().unwrap_or_default())
    }

    /// Whether a walk residual accepts the landing check's failure: it
    /// names the walk's base and final SHA and every uncovered path, and
    /// every uncovered commit lies outside the task's landings (R4's
    /// `main_unattributed`). Its reason text never covers a commit a
    /// landing brought.
    fn waived(&mut self, base: &str, head: &str, landed: &landing::LandingResidue) -> bool {
        let paths = landed.paths();
        landed.outside_only()
            && !paths.is_empty()
            && self
                .entries
                .iter()
                .filter(|e| e.kind == Kind::Issue && e.state == "residual")
                .filter_map(|e| e.data.get("waives_walk"))
                .any(|w| {
                    w.get("base").and_then(Value::as_str) == Some(base)
                        && w.get("head").and_then(Value::as_str) == Some(head)
                        && w.get("paths")
                            .and_then(Value::as_array)
                            .is_some_and(|named| {
                                paths
                                    .iter()
                                    .all(|p| named.iter().any(|n| n.as_str() == Some(p.as_str())))
                            })
                })
    }

    /// The walk that covers `v` for this final walk. A new slice can
    /// start at main after the verifying round landed. In that case
    /// the earlier walk attests to the fix, and the final walk still
    /// has to pass the usual checks on later edits and landings.
    fn verification_walk<'w>(
        &mut self,
        e: &Entry,
        v: &str,
        walk: &'w [Round],
    ) -> Result<Option<Cow<'w, [Round]>>, EntryError> {
        let first = &walk[0];
        if inside(self.env, v, &first.base, &walk[walk.len() - 1].head)? {
            return Ok(Some(Cow::Borrowed(walk)));
        }
        let Some(review) = verifying_round(e) else {
            return Ok(None);
        };
        Ok(self
            .earlier_landed_walk(v, first, Some(review))?
            .map(Cow::Owned))
    }

    /// Coverage from the same task before the current slice branched.
    /// The prior review head must be in both its base and a main tip.
    fn earlier_landed_walk(
        &mut self,
        sha: &str,
        first: &Round,
        review: Option<&str>,
    ) -> Result<Option<Vec<Round>>, EntryError> {
        for i in 0..self.rounds.len() {
            let prior = &self.rounds[i];
            if prior.number >= first.number
                || review.is_some_and(|id| id != prior.id)
                || !self.env.contains(&prior.head, &first.base)?
                || !self.env.contains(sha, &prior.head)?
            {
                continue;
            }
            let prior = prior.clone();
            if self.main_tip_holding(&prior.head)?.is_none() {
                continue;
            }
            for prior_walk in walks_to(&self.rounds, &prior)? {
                if !self.env.contains(sha, &prior_walk[0].base)? {
                    return Ok(Some(prior_walk.into_iter().cloned().collect()));
                }
            }
        }
        Ok(None)
    }

    /// After re-verification on a later slice, its walk holds V, while
    /// the fix commit may still be covered only by a prior landed walk.
    fn fix_coverage<'e>(
        &mut self,
        e: &'e Entry,
        covered: &[Round],
        allow_earlier: bool,
    ) -> Result<FixCoverage<'e>, EntryError> {
        let first = &covered[0];
        let head = &covered[covered.len() - 1].head;
        let mut outside = Vec::new();
        let mut earlier_rounds = BTreeSet::new();
        for fix in verified_fixes(e) {
            if inside(self.env, fix, &first.base, head)? {
                continue;
            }
            if allow_earlier
                && self.env.contains(fix, &first.base)?
                && let Some(prior) = self.earlier_landed_walk(fix, first, None)?
            {
                earlier_rounds.extend(prior.into_iter().map(|r| r.id));
            } else {
                outside.push(fix);
            }
        }
        Ok(FixCoverage {
            outside,
            earlier_rounds,
        })
    }

    /// The final walk a verified finding's residual binds. The requested
    /// head must hold every fix commit and the verification by ancestry;
    /// the reviewed walk (or an earlier landed walk) must account for V.
    pub(super) fn residual_scope(
        &mut self,
        e: &Entry,
    ) -> Result<Option<(&str, &str, bool)>, EntryError> {
        let Some(v) = e.verified_sha() else {
            return Ok(None);
        };
        let fixes = verified_fixes(e);
        let Some(fix) = e.fix_sha() else {
            return Ok(None);
        };
        for sha in [v, fix].into_iter().chain(fixes) {
            if !self.env.contains(sha, self.at)? {
                return Ok(None);
            }
        }
        for i in 0..self.walks.len() {
            let walk = self.walks[i].clone();
            if let Some(covered) = self.verification_walk(e, v, &walk)? {
                let carried = matches!(covered, Cow::Owned(_))
                    || !self
                        .fix_coverage(e, &covered, true)?
                        .earlier_rounds
                        .is_empty();
                let walk = &self.walks[i];
                return Ok(Some((&walk[0].base, &walk[walk.len() - 1].head, carried)));
            }
        }
        Ok(None)
    }

    /// Condition 2 for one verified finding whose SHA `at` holds: `None`
    /// when a walk ending at the final round contains it and it needs no
    /// re-verify (or a bound residual still accepts that it does). What
    /// the task's landing brought is judged once for the node
    /// ([`Self::landed`]), never per finding.
    fn check(&mut self, e: &Entry) -> Result<Option<GateFailure>, EntryError> {
        let v = e.verified_sha().unwrap_or_default().to_string();
        let f = self.last.as_ref().map(|l| l.head.clone());
        let fail = |reason: &'static str, residual: bool, hint: String, data: Value| GateFailure {
            condition: 2,
            reason,
            items: vec![e.id.clone()],
            residual,
            hint,
            data,
        };
        if f.is_none() {
            return Ok(self.unreviewed(e));
        }
        let f = f.unwrap_or_default();
        let recorded = verified_fix_paths(e);
        let mut resolved: Option<Option<BTreeSet<String>>> = None;
        let mut reverify = None;
        let mut unread = false;
        for i in 0..self.walks.len() {
            let walk = self.walks[i].clone();
            if v.is_empty() {
                continue;
            }
            let Some(covered) = self.verification_walk(e, &v, &walk)? else {
                continue;
            };
            let verification_carried = matches!(covered, Cow::Owned(_));
            let FixCoverage {
                outside,
                earlier_rounds,
            } = self.fix_coverage(e, &covered, !verification_carried)?;
            let carried = verification_carried || !earlier_rounds.is_empty();
            if !carried && v == f && outside.is_empty() {
                self.used_rounds.extend(walk.iter().map(|r| r.id.clone()));
                self.used_rounds
                    .extend(covered.iter().map(|r| r.id.clone()));
                self.used_rounds.extend(earlier_rounds);
                return Ok(None);
            }
            // Resolve missing legacy `fix_paths` lazily only when an
            // applicable walk needs them; unreadable commit history marks
            // this finding `unread` instead of aborting the node gate.
            let fix_paths = match &recorded {
                Some(paths) => Some(paths),
                None => {
                    if resolved.is_none() {
                        resolved = Some(resolved_fix_paths(self.env, e)?);
                    }
                    resolved.as_ref().and_then(Option::as_ref)
                }
            };
            let mut touched = match fix_paths {
                None if carried || v != f => None,
                None => Some(BTreeSet::new()),
                Some(_) if v == f => Some(BTreeSet::new()),
                Some(paths) => self.own_after(&v, &f, paths)?,
            };
            if let Some(touched) = &mut touched
                && carried
                && let Some(paths) = fix_paths
            {
                touched.extend(changed_fix_paths(self.env, &v, &f, paths)?);
                touched.extend(changed_fix_paths(self.env, &v, self.at, paths)?);
            }
            let accepted = if outside.is_empty() && touched.as_ref().is_some_and(BTreeSet::is_empty)
            {
                Some(true)
            } else {
                self.residual_holds(e, &v, &walk, fix_paths, carried)?
            };
            if accepted == Some(true) {
                self.used_rounds.extend(walk.iter().map(|r| r.id.clone()));
                self.used_rounds
                    .extend(covered.iter().map(|r| r.id.clone()));
                self.used_rounds.extend(earlier_rounds);
                return Ok(None);
            }
            unread |= touched.is_none() || accepted.is_none();
            // The walk whose range `outside` was judged against: the one
            // carrying the verification, which a re-pointed fix must lie
            // in.
            reverify.get_or_insert_with(|| {
                let reviewed = (
                    covered[0].base.clone(),
                    covered[covered.len() - 1].head.clone(),
                );
                (touched.unwrap_or_default(), outside, reviewed)
            });
        }
        if let Some((touched, outside, (base, head))) = reverify {
            let mut failure = fail(
                "needs_reverify",
                true,
                if unread {
                    format!(
                        "The verification history could not be read for {}. Fetch the missing history, \
                         have a reviewer other than the fixer verify it again at {f}, or have a \
                         coordinator record a residual.",
                        e.path()
                    )
                } else {
                    format!(
                        "{} changed after its verification, or a fix commit lies outside the \
                         reviewed walk: a reviewer other than the fixer verifies it again at a head \
                         that holds the change, or a coordinator records a residual",
                        e.path()
                    )
                },
                json!({"entry": e.path(), "final": f, "paths": touched, "outside": outside}),
            );
            self.name_repoint(e, &mut failure, &outside, &base, &head);
            return Ok(Some(failure));
        }
        Ok(Some(fail(
            "not_covered",
            false,
            format!(
                "{} was verified outside every reviewed walk ending at {f}: review the range that \
                 holds it",
                e.path()
            ),
            json!({"entry": e.path(), "final": f, "paths": []}),
        )))
    }

    /// Names the re-point in finding `e`'s `needs_reverify` `failure` when a
    /// fix commit in `outside` has the tree of a commit on the first-parent
    /// line of `base..head`, the walk carrying the verification (the newest
    /// such commit), as an amend that changed only a commit's identity leaves
    /// it: its hint gives the `entry fix --repoint` that moves the fix there,
    /// with no reopen and no new round, and its data's `repoint` lists each
    /// `{from, to, tree}`. Read only on this failure, and only in-process
    /// ([`Env::commit_tree`], [`Env::verification_range`]), so it never
    /// starts git; a range or tree this env can't read names none.
    fn name_repoint(
        &self,
        e: &Entry,
        failure: &mut GateFailure,
        outside: &[&str],
        base: &str,
        head: &str,
    ) {
        // A scoped finding's re-point is judged by the op alone, which
        // may read git: this hint never does, so names none.
        let wanted: Vec<(&str, String)> = outside
            .iter()
            .filter(|fix| !super::fixes::scoped(e, fix))
            .filter_map(|fix| Some((*fix, self.env.commit_tree(fix).ok()?)))
            .collect();
        if wanted.is_empty() {
            return;
        }
        let Ok(Some(range)) = self.env.verification_range(base, head) else {
            return;
        };
        let trees: Vec<(&str, Option<String>)> = range
            .iter()
            .map(|(c, _)| (c.as_str(), self.env.commit_tree(c).ok()))
            .collect();
        let mut found: Vec<(&str, &str, String)> = Vec::new();
        for (fix, tree) in wanted {
            if let Some((to, _)) = trees.iter().find(|(_, t)| t.as_ref() == Some(&tree)) {
                found.push((fix, to, tree));
            }
        }
        let Some((from, to, _)) = found.first() else {
            return;
        };
        failure.hint.push_str(&format!(
            "; or, as fix commit {from} has the same tree as the reviewed {to}, its fixer or a \
             coordinator re-points the fix there: `entry fix {} {} --sha {to} --repoint {from}`",
            e.node.id, e.id,
        ));
        failure.data["repoint"] = found
            .iter()
            .map(|(from, to, tree)| json!({"from": from, "to": to, "tree": tree}))
            .collect();
    }

    /// Condition 2's `not_covered` for finding `e` when no closed review
    /// round's head is in `at`'s history, so no walk covers it: `None`
    /// when one is. A verified finding and an attested one fail it alike
    /// (an attestation settles only `fixes_unverified`).
    fn unreviewed(&self, e: &Entry) -> Option<GateFailure> {
        if self.last.is_some() {
            return None;
        }
        Some(GateFailure {
            condition: 2,
            reason: "not_covered",
            items: vec![e.id.clone()],
            residual: false,
            hint: format!(
                "no closed review round's head is in {}'s history: fetch and pull, or review                      the gap",
                self.at
            ),
            data: json!({"entry": e.path(), "final": Value::Null, "paths": []}),
        })
    }

    /// A residual issue naming the finding and bound to its verification
    /// `v` and the walk it accepted, by its work base `b`, whose head `h`
    /// is `f` or in its history with none of the task's own commits after
    /// it touching the fix's paths, as re-verify requires. A residual
    /// recorded without its base binds nothing.
    fn residual_holds(
        &mut self,
        e: &Entry,
        v: &str,
        walk: &[Round],
        fix_paths: Option<&BTreeSet<String>>,
        carried: bool,
    ) -> Result<Option<bool>, EntryError> {
        let b = &walk[0].base;
        let f = &walk[walk.len() - 1].head;
        let path = e.path();
        let bound: Vec<(String, Option<String>)> = self
            .entries
            .iter()
            .filter(|i| i.kind == Kind::Issue && i.state == "residual")
            .filter(|i| i.refs().contains(&path))
            .filter_map(|i| {
                let w = i.data.get("waives")?;
                if w.get("verified")?.as_str()? != v || w.get("base")?.as_str()? != b {
                    return None;
                }
                let head = w.get("head")?.as_str()?.to_string();
                let at = w.get("at").and_then(Value::as_str).map(str::to_string);
                Some((head, at))
            })
            .collect();
        let mut result = Some(false);
        for (h, accepted_at) in bound {
            // An inherited fix's residual also binds the landed content
            // the coordinator accepted, which can differ from the review.
            if carried {
                let Some(accepted_at) = accepted_at else {
                    continue;
                };
                if !self.env.contains(&accepted_at, self.at)? {
                    continue;
                }
                if accepted_at != self.at || &h != f {
                    let Some(paths) = fix_paths else {
                        result = None;
                        continue;
                    };
                    if !changed_fix_paths(self.env, &accepted_at, self.at, paths)?.is_empty()
                        || !changed_fix_paths(self.env, &h, f, paths)?.is_empty()
                    {
                        continue;
                    }
                }
            }
            if &h == f {
                return Ok(Some(true));
            }
            if self.env.contains(&h, f)? {
                let Some(paths) = fix_paths else {
                    result = None;
                    continue;
                };
                match self.own_after(&h, f, paths)? {
                    Some(paths) if paths.is_empty() => return Ok(Some(true)),
                    Some(_) => (),
                    None => result = None,
                }
            }
        }
        Ok(result)
    }
}

/// Any findings verdict makes a closed round a findings round. It is
/// clean only when it has completions and all of them are clean.
pub(super) fn round_verdict(e: &Entry) -> Option<Verdict> {
    let done = e.data.get("completed")?.as_array()?;
    let has_verdict =
        |r: &Value, v: Verdict| r.get("verdict").and_then(Value::as_str) == Some(v.as_str());
    if done.iter().any(|r| has_verdict(r, Verdict::Findings)) {
        Some(Verdict::Findings)
    } else if !done.is_empty() && done.iter().all(|r| has_verdict(r, Verdict::Clean)) {
        Some(Verdict::Clean)
    } else {
        None
    }
}

/// The walks gate-time starts add at the final head F, over `rounds` with
/// gate-time starts: to the final round `last`, then to each other closed
/// round at F (`at_f`) by number, stored starts before promoted ones, within
/// `budget` steps in all. Past the budget the extras stop with what was
/// found, never an error, so today's walks stand.
fn extra_walks(
    rounds: &[Round],
    at_f: &[&Round],
    last: &str,
    budget: usize,
) -> Result<Vec<Vec<Round>>, EntryError> {
    let mut targets: Vec<&Round> = at_f.to_vec();
    targets.sort_by_key(|r| (r.id != last, r.number));
    let mut out = Vec::new();
    let mut left = budget;
    for t in targets {
        let (found, used) = match walks_within(rounds, t, left) {
            Ok(found) => found,
            Err(EntryError::WalkLimit(_)) => break,
            Err(e) => return Err(e),
        };
        left = left.saturating_sub(used);
        let mut found: Vec<Vec<Round>> = found
            .into_iter()
            .map(|w| w.into_iter().cloned().collect())
            .collect();
        if t.id != last {
            found.sort_by_key(|w| w[0].anchored.as_deref() == Some(PROMOTED));
        }
        out.extend(found);
    }
    Ok(out)
}

/// Node `uuid`'s closed review rounds whose completions are all clean.
pub(super) fn clean_closed_rounds(
    ledger: &Connection,
    uuid: &str,
) -> Result<Vec<Round>, EntryError> {
    let mut entries = load_all(ledger, uuid)?;
    entries.retain(|e| round_verdict(e) == Some(Verdict::Clean));
    Ok(rounds_in(&entries, true))
}

/// The landing check's failure hint: each uncovered commit with its reason,
/// what each reason needs, and whether `done --residual` may accept them.
fn landing_hint(at: &str, landed: &landing::LandingResidue) -> String {
    use landing::Why;
    let named: Vec<String> = landed
        .uncovered
        .iter()
        .map(|u| {
            format!(
                "{} ({})",
                &u.commit[..u.commit.len().min(12)],
                u.why.as_str()
            )
        })
        .collect();
    let mut needs: Vec<String> = Vec::new();
    for u in &landed.uncovered {
        // A note says why no paths are named, and what settles that.
        if let Some(note) = &u.note {
            let need = format!(
                "`{}` {}: {}; {}",
                u.why.as_str(),
                &u.commit[..u.commit.len().min(12)],
                note.text(),
                note.remedy()
            );
            if !needs.contains(&need) {
                needs.push(need);
            }
            continue;
        }
        let need = match u.why {
            Why::Residue => {
                "a landing brought each `residue` commit: review it in a round of this task"
            }
            Why::Resolution => {
                "a `resolution` is the landing merge's own: it needs a clean remerge or a \
                 landed wave receipt that holds it"
            }
            Why::LinearLanding => {
                "`linear_landing`: no merge brought the reviewed head in: land it with a merge \
                 (`--no-ff`)"
            }
            Why::FastForward => {
                "a `fast_forward` commit follows a reviewed head that a fast-forward landed, so \
                 it can't be told from the lane's own: review it in a round of this task, or \
                 land it with a wave whose receipt holds it"
            }
            Why::MainUnattributed => {
                "a `main_unattributed` commit changed a landed path on main after the landing"
            }
        };
        if !needs.iter().any(|n| n == need) {
            needs.push(need.to_string());
        }
    }
    let tail = if landed.outside_only() {
        "these commits lie outside the task's landings, so a coordinator's `done --residual` \
         with a reason may accept their paths"
    } else {
        "`done --residual` can't accept them"
    };
    format!(
        "{at} holds commits no review of this task, no other task's clean round, no clean \
         remerge, no recorded wave receipt and no landed attested fix covers: {}; {}; {tail}",
        named.join(", "),
        needs.join("; ")
    )
}

/// Evaluates the first four settlement conditions over a node's entries.
/// `requirements` are the active terms of the node's `# Requirements`;
/// `at` is a full SHA.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_gate(
    entries: &[Entry],
    requirements: &[RequirementKey],
    at: &str,
    upto: u64,
    env: &dyn Env,
    ledger: &Connection,
    starts: Starts,
) -> Result<Gate, EntryError> {
    let mut gate = Gate {
        upto,
        ..Gate::default()
    };
    let findings = || entries.iter().filter(|e| e.kind == Kind::Finding);
    // The graph's threshold still applies to rejected findings and fix checks.
    let blocking = env.blocking_severity()?;
    let serious = |e: &Entry| close::blocks(e.severity.as_deref(), blocking);
    // 1. No open finding or rejected finding at the blocking severity.
    let open: Vec<String> = findings()
        .filter(|e| {
            matches!(e.state.as_str(), "open" | "reopened" | "disputed")
                || (e.state == "rejected" && serious(e))
        })
        .map(|e| e.id.clone())
        .collect();
    if !open.is_empty() {
        gate.failures.push(GateFailure {
            condition: 1,
            reason: "findings_open",
            items: open,
            residual: true,
            hint: "fix them and have them verified, or have a coordinator record a residual".into(),
            data: Value::Null,
        });
    }
    // 2. Fixes are verified, at a SHA `at` holds, or, for a fixed one,
    // attested by one who may fix it and landed in a main tip.
    let mut c2 = Containment::new(entries, at, env, ledger, starts)?;
    c2.requirements = Some(requirements);
    let mut unverified = (Vec::new(), Vec::new());
    let mut uncontained = (Vec::new(), Vec::new());
    let mut verified_in: Vec<&Entry> = Vec::new();
    let mut attested_in: Vec<&Entry> = Vec::new();
    let mut unconfirmed_ids = (Vec::new(), Vec::new());
    for e in findings() {
        let list = |pair: &mut (Vec<String>, Vec<String>)| {
            if serious(e) {
                pair.0.push(e.id.clone());
            } else {
                pair.1.push(e.id.clone());
            }
        };
        match e.state.as_str() {
            // Recorded by its fixer and not confirmed: its attestation
            // counts for nothing yet.
            "fixed" if unconfirmed(e) => list(&mut unconfirmed_ids),
            "fixed" => match c2.attested(e)? {
                Some(record) => {
                    gate.attested.push(record);
                    attested_in.push(e);
                }
                None => list(&mut unverified),
            },
            "verified" => {
                let held = match e.verified_sha() {
                    Some(sha) => env.contains(sha, at).unwrap_or(false),
                    None => false,
                };
                if held {
                    verified_in.push(e);
                } else {
                    list(&mut uncontained);
                }
            }
            _ => {}
        }
    }
    let fixes = |items: Vec<String>| GateFailure {
        condition: 2,
        reason: "fixes_unverified",
        items,
        residual: true,
        hint: "a reviewer verifies each fix at a SHA that holds it, or a worker attests it \
               (`entry attest`) and each fix commit lands in a main tip"
            .into(),
        data: Value::Null,
    };
    let contained = |items: Vec<String>| GateFailure {
        condition: 2,
        reason: "not_contained",
        items,
        residual: false,
        // A SHA on no ref, as a branch rewrite leaves it, no fetch brings
        // into `at`'s history.
        hint: format!(
            "verified at a SHA that {at} doesn't hold: fetch and pull, or run the gate at a head \
             that holds it; when that SHA is on no ref, as after a branch rewrite, fetching \
             can't help: where {at} still holds every fix commit, a reviewer who never fixed it \
             re-verifies it at a reviewed head (`entry verify <node> <entry> --at <head>`); \
             otherwise the reviewer the latest round names reopens it at that round's head \
             (`entry reopen <node> <entry> --at <head> --text <why>`), a fixer supersedes the \
             fix with commits that head holds (`entry fix <node> <entry> --sha <commit> \
             --supersede`), and a reviewer who never fixed it verifies it there"
        ),
        data: Value::Null,
    };
    if !unverified.0.is_empty() {
        gate.failures.push(fixes(unverified.0));
    }
    let unconfirmed_failure = |items: Vec<String>| GateFailure {
        condition: 2,
        reason: "unconfirmed",
        items,
        residual: true,
        hint: "recorded by attesting, these settle nothing and cover nothing until a person or \
               a coordinator confirms a review reported them (`entry confirm`), or a reviewer \
               verifies them"
            .into(),
        data: Value::Null,
    };
    if !unconfirmed_ids.0.is_empty() {
        gate.failures.push(unconfirmed_failure(unconfirmed_ids.0));
    }
    if !unconfirmed_ids.1.is_empty() {
        gate.warnings.push(unconfirmed_failure(unconfirmed_ids.1));
    }
    if !uncontained.0.is_empty() {
        gate.failures.push(contained(uncontained.0));
    }
    if !unverified.1.is_empty() {
        gate.warnings.push(fixes(unverified.1));
    }
    if !uncontained.1.is_empty() {
        gate.warnings.push(contained(uncontained.1));
    }
    // Containment: coverage and content, then re-verify.
    gate.range = c2.range();
    // An attested finding is covered as a verified one is: with no
    // closed round's walk in `at`'s history, it's `not_covered`.
    for e in attested_in {
        if let Some(failure) = c2.unreviewed(e) {
            if serious(e) {
                gate.failures.push(failure);
            } else {
                gate.warnings.push(failure);
            }
        }
    }
    for e in verified_in {
        if let Some(failure) = c2.check(e)? {
            if serious(e) {
                gate.failures.push(failure);
            } else {
                gate.warnings.push(failure);
            }
        }
    }
    // What the task's landings brought is always judged at `at`, findings or
    // none, so a range it passes reads as settled: commits no review
    // covers fail until a round covers them. A walk residual accepts only
    // paths of commits outside every landing (the landing check's
    // `main_unattributed`). It runs whenever a final round exists, with or
    // without an anchored walk to it (a stacked lane's round based on its
    // predecessor's head has none); a residual then binds to the final
    // round's own range.
    let bounds = gate
        .range
        .clone()
        .or_else(|| c2.last.as_ref().map(|l| (l.base.clone(), l.head.clone())));
    let landed = c2.landed()?;
    if let (Some((base, head)), Some(landed)) = (bounds, &landed) {
        gate.landings = landed
            .landings
            .iter()
            .map(landing::Landing::to_json)
            .collect();
        // The binding a residual had before a gate-time start gave the
        // final round a walk still binds, with the same checks.
        let legacy = c2
            .legacy_bounds
            .clone()
            .filter(|b| *b != (base.clone(), head.clone()));
        if !landed.uncovered.is_empty() {
            if c2.waived(&base, &head, landed)
                || legacy.is_some_and(|(b, h)| c2.waived(&b, &h, landed))
            {
                gate.waived = landed.paths();
                gate.residue = landed
                    .uncovered
                    .iter()
                    .map(landing::Uncovered::to_json)
                    .collect();
            } else {
                gate.failures.push(GateFailure {
                    condition: 2,
                    reason: "not_covered",
                    items: Vec::new(),
                    residual: landed.outside_only(),
                    hint: landing_hint(at, landed),
                    data: json!({
                        "entry": Value::Null,
                        "base": base,
                        "final": head,
                        "paths": landed.paths(),
                        "landings": gate.landings,
                        "uncovered": landed
                            .uncovered
                            .iter()
                            .map(landing::Uncovered::to_json)
                            .collect::<Vec<_>>(),
                    }),
                });
            }
        }
    }
    // A residual issue covers a referenced question or the specific
    // requirements accepted when it became residual.
    let residuals: Vec<&Entry> = entries
        .iter()
        .filter(|e| e.kind == Kind::Issue && e.state == "residual")
        .collect();
    // 3. No blocking question is open.
    let waiting: Vec<String> = input_required(entries)
        .into_iter()
        .filter(|q| !residuals.iter().any(|i| i.refs().contains(&q.path())))
        .map(|q| q.id.clone())
        .collect();
    if !waiting.is_empty() {
        gate.failures.push(GateFailure {
            condition: 3,
            reason: "input_required",
            items: waiting,
            residual: true,
            hint: "answer the blocking questions".into(),
            data: Value::Null,
        });
    }
    // 4. Every requirement is settled: met, waived, or, for one a review
    // left unmet, attested by one who may fix it with each fix commit in a
    // main tip. An attested one stays `unmet` and is named under `attested`.
    // It settles only with a walk of closed rounds from an anchored one in
    // `at`'s history, which the content check then reads: an unanchored
    // closed round, or none, leaves it open.
    let (mut unsettled, mut stale) = (Vec::new(), Vec::new());
    for r in requirements {
        if residuals.iter().any(|i| {
            !r.digest.is_empty()
                && i.requirement().contains(&r.id)
                && i.data
                    .get("requirement_digests")
                    .and_then(|d| d.get(&r.id))
                    .and_then(Value::as_str)
                    == Some(r.digest.as_str())
        }) {
            continue;
        }
        let Some(e) = entries.iter().find(|e| r.matches(e)) else {
            if entries.iter().any(|e| e.kind == Kind::Req && e.id == r.id)
                || residuals.iter().any(|i| i.requirement().contains(&r.id))
            {
                stale.push(r.id.as_str());
            }
            unsettled.push(r.id.clone());
            continue;
        };
        match e.state.as_str() {
            "met" | "waived" => {}
            "unmet" if gate.range.is_some() => match c2.attested(e)? {
                Some(record) => gate.attested.push(record),
                None => unsettled.push(r.id.clone()),
            },
            _ => unsettled.push(r.id.clone()),
        }
    }
    if !unsettled.is_empty() {
        let guidance = "a reviewer marks each requirement met, a coordinator waives it, or, \
             for one a review left unmet, a worker attests the fix commits made after that verdict \
             (`entry attest R<n> --commits <sha>,...`), each lands in a main tip, and a \
             closed round's walk from an anchored one is in this head's history";
        let hint = if let Some(hint) = super::reqs::duplicate_hint(requirements) {
            hint
        } else if stale.is_empty() {
            guidance.into()
        } else {
            let ids = stale.join(", ");
            format!("{} ({ids}) {guidance}", super::STALE_REQUIREMENT)
        };
        gate.failures.push(GateFailure {
            condition: 4,
            reason: "requirements_open",
            items: unsettled,
            residual: true,
            hint,
            data: Value::Null,
        });
    }
    if let Some(last) = c2.last.clone() {
        c2.used_rounds.insert(last.id.clone());
        gate.final_round = Some(last.id);
    }
    let mut used_rounds = BTreeSet::new();
    if let Some(landed) = landed {
        used_rounds = landed.used_rounds;
        gate.receipts = landed.used_receipts;
    }
    // A promoted round's witness is evidence as the rounds are.
    used_rounds.extend(c2.used_witnesses());
    used_rounds.extend(
        c2.used_rounds
            .into_iter()
            .map(|id| (c2.node_uuid.clone(), id)),
    );
    gate.rounds = review_evidence(ledger, used_rounds)?;
    Ok(gate)
}
