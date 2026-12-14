//! The close gate's landing residue: condition 2's `not_covered` judges what
//! a task's landing brought to `at`, from the ledger's round ranges, git
//! ancestry, the recorded wave receipts and the main ref's reflog, never from
//! who a commit's message says made it.
//!
//! - **Landings (R1).** The merge that brought each of the task's closed
//!   round heads into `at`: [`Env::entry_merge`] on `at`'s first-parent
//!   line, followed into the merged side while that side is a landed wave
//!   receipt's head (main took the wave through a wrapper merge).
//! - **Fast-forwards (D1).** Each closed head H that no merge brought in
//!   is on `at`'s first-parent line: main fast-forwarded to it (or `at` is
//!   H itself), whatever merge landed another of the task's heads. The
//!   walk to H's round must start at a round anchored on main, whose base
//!   B was in a main tip when that round opened, and the main tip H
//!   arrived on (the old id of the move in the main ref's reflog that
//!   brought H in, every newer move chained to it, or main's tip when it
//!   doesn't hold H; the newest move must end at main's tip now) must
//!   still hold B: B then stands in for the landing's first parent. R2's
//!   covers judge `rev-list H ^B`, and every first-parent commit of `at`
//!   after H must be the task's reviewed work, graph-only, receipt-held or
//!   a clean remerge (`fast_forward`), since nothing tells the lane's own
//!   later commits from main's; a merge among them also has its side
//!   judged by R2's covers (D2).
//!   Otherwise H fails closed as `linear_landing`, with a note saying why.
//!   H, bounded or not, is skipped when a later head that is bounded holds
//!   it and the tip H arrived on holds that head's B (D3): what H's move
//!   brought is then judged in that head's range.
//! - **Residue (R2).** What a landing's merged side brought that its first
//!   parent didn't have (`rev-list H ^M1`), and what each of its other
//!   parents past the first brought, and those of every wrapper merge
//!   followed to it (no merge lands only some of its sides), each
//!   commit covered only by a closed round of the task, another node's
//!   clean closed round, a merge that is a clean single-base remerge, or a
//!   landed attested fix of the task; anything else fails.
//! - **Resolution (R3).** The landing merge is a clean remerge, or a
//!   recorded receipt holds it; one with more than two parents has no
//!   remerge, so it must differ from none of them.
//! - **Main line (R4).** After a landing, a first-parent commit of `at`
//!   that touches a path the task landed (the union of `diff(M1, M)`) is
//!   receipt-held, graph-only or a merge that is a clean remerge; anything
//!   else is `main_unattributed`, which a walk residual may accept.
//!
//! Every uncovered commit names its paths, or a [`Note`] saying why it can't.
//! No `Task:`, `Fixes:` or other message line is read here.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::gate::clean_closed_rounds;
use super::rounds::{PROMOTED, Round, Starts, Witnesses, present_rounds, walks_to};
use super::{EntryError, Env, ReflogMoves};
use crate::wave_receipt::Receipt;

mod coverage;
mod linear;

/// How deep a landing is followed into merged sides: deeper than any real
/// chain of wrapper merges reads as no landing.
const DEPTH: usize = 64;

/// One landing of a task's reviewed work: the merge that brought one of
/// its closed round heads into `at`, its first parent (what was there
/// before) and the parent that brought the head in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landing {
    pub merge: String,
    pub first: String,
    pub side: String,
}

impl Landing {
    pub fn to_json(&self) -> Value {
        json!({"merge": self.merge, "first": self.first, "side": self.side})
    }
}

/// Why a commit is uncovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// A landing brought it, and no review or clean remerge covers it (R2).
    Residue,
    /// The landing merge's own resolution (R3).
    Resolution,
    /// A first-parent commit after a landing that touched a landed path
    /// (R4).
    MainUnattributed,
    /// No merge brought the task's reviewed head in, and nothing bounds
    /// what the fast-forward brought (R1, D1). Its paths are empty, and its
    /// note says why.
    LinearLanding,
    /// A first-parent commit of `at` after a reviewed head that a
    /// fast-forward landed, which no review of the task, receipt,
    /// graph-only change or clean remerge covers: it can't be told from
    /// the lane's own (D1).
    FastForward,
}

impl Why {
    pub fn as_str(self) -> &'static str {
        match self {
            Why::Residue => "residue",
            Why::Resolution => "resolution",
            Why::MainUnattributed => "main_unattributed",
            Why::LinearLanding => "linear_landing",
            Why::FastForward => "fast_forward",
        }
    }
}

/// Why an uncovered commit names no paths, and what settles it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Note {
    /// No walk of closed rounds reaches the fast-forwarded head from a
    /// round anchored on main.
    Unanchored,
    /// The head isn't on the judged commit's first-parent line as far as
    /// that line is read.
    OffLine,
    /// The main ref's reflog doesn't show the tip the head arrived on.
    NoArrival,
    /// The main tip the head arrived on (the commit) doesn't hold the
    /// walk's main base.
    StaleAnchor(String),
    /// The commits after it couldn't be read here.
    Unread,
    /// A merge that isn't a two-parent clean remerge (an octopus, or one
    /// with no single merge base), whose tree matches its parents'.
    MergeUnchecked,
}

impl Note {
    /// The note as the gate's data shows it.
    pub fn text(&self) -> String {
        match self {
            Note::Unanchored => "no merge brought the reviewed head in, and no walk of closed \
                                 rounds reaches it from a round anchored on main, so nothing \
                                 bounds what the fast-forward brought"
                .into(),
            Note::OffLine => "no merge brought the reviewed head in that the check could find, \
                              and the head isn't on the judged commit's first-parent line as \
                              far as it is read"
                .into(),
            Note::NoArrival => "the main ref's reflog doesn't show the tip main held before the \
                                reviewed head arrived (no reflog, a fresh clone, a gap in its \
                                moves, or one that doesn't reach back that far), so its walk's main base bounds \
                                nothing"
                .into(),
            Note::StaleAnchor(tip) => format!(
                "the main tip the reviewed head arrived on, {}, doesn't hold its walk's main \
                 base, so that base doesn't bound what arrived",
                &tip[..tip.len().min(12)]
            ),
            Note::Unread => "the commits after it couldn't be read here, so none was judged".into(),
            Note::MergeUnchecked => "a merge that isn't a two-parent clean remerge (an octopus, \
                                     or one with no single merge base), with no path that differs \
                                     from its parents"
                .into(),
        }
    }

    /// What settles it, for the gate's hint.
    pub fn remedy(&self) -> &'static str {
        match self {
            Note::Unanchored => {
                "land the reviewed head with a merge (`--no-ff`), or have the range reviewed in \
                 rounds from a main commit"
            }
            Note::OffLine => {
                "judge the gate at a commit nearer the reviewed head, whose first-parent line \
                 reaches it within the history read, or land the head with a merge (`--no-ff`)"
            }
            Note::NoArrival => {
                "land the reviewed head with a merge (`--no-ff`) in a checkout whose main ref \
                 keeps a reflog"
            }
            Note::StaleAnchor(_) => {
                "have the range from the tip it arrived on reviewed, or land the reviewed head \
                 with a merge (`--no-ff`)"
            }
            Note::Unread => "fetch the missing history and run the gate again",
            Note::MergeUnchecked => "review the merge in a round of this task",
        }
    }
}

/// A commit the landing check leaves uncovered, with the paths it
/// changed against its first parent (R4: only the landed ones). With no
/// paths, `note` says why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uncovered {
    pub commit: String,
    pub why: Why,
    pub paths: Vec<String>,
    pub note: Option<Note>,
}

impl Uncovered {
    /// An uncovered commit with no paths to name, and why.
    fn unnamed(commit: &str, why: Why, note: Note) -> Self {
        Self {
            commit: commit.to_string(),
            why,
            paths: Vec::new(),
            note: Some(note),
        }
    }

    /// An uncovered commit and its paths; with none, `empty` says why.
    fn with_paths(commit: &str, why: Why, paths: Vec<String>, empty: Note) -> Self {
        let note = paths.is_empty().then_some(empty);
        Self {
            commit: commit.to_string(),
            why,
            paths,
            note,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({"commit": self.commit, "why": self.why.as_str(), "paths": self.paths});
        if let Some(note) = &self.note {
            v["note"] = json!(note.text());
        }
        v
    }
}

/// What [`landing_residue`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LandingResidue {
    pub landings: Vec<Landing>,
    pub uncovered: Vec<Uncovered>,
    /// The task's own landed commits, with their parents: those on each
    /// landing's merged side's first-parent line that its first parent
    /// lacks, which re-verify reads (R6).
    pub landed: Vec<(String, Vec<String>)>,
    /// Round keys (node UUID, entry id) and landed receipts used as evidence.
    pub(super) used_rounds: BTreeSet<(String, String)>,
    pub(super) used_receipts: Vec<Receipt>,
}

impl LandingResidue {
    /// Whether every uncovered commit lies outside the task's landings
    /// (R4's), so a walk residual may accept their paths.
    pub fn outside_only(&self) -> bool {
        !self.uncovered.is_empty()
            && self
                .uncovered
                .iter()
                .all(|u| u.why == Why::MainUnattributed)
    }

    /// The uncovered commits' paths, once each, sorted.
    pub fn paths(&self) -> Vec<String> {
        let all: BTreeSet<&String> = self.uncovered.iter().flat_map(|u| &u.paths).collect();
        all.into_iter().cloned().collect()
    }
}

/// The landing check over the task's closed rounds `own` (the close
/// gate's condition 2, R1-R4 and D1 above) at `at`, with the gate-time
/// starts in `own` and their `witnesses` by round id. `attested` holds
/// the fix commits of the task's attested, landed fixed findings, which
/// cover themselves. Reads git only through `env`, in-process, and
/// the other nodes' clean rounds and the wave receipts from `ledger`,
/// each only when a commit needs them.
#[allow(clippy::too_many_arguments)]
pub(super) fn landing_residue(
    env: &dyn Env,
    ledger: &Connection,
    node_uuid: &str,
    own: &[Round],
    stored: &[Round],
    starts: Starts,
    witnesses: &Witnesses,
    at: &str,
    attested: &BTreeSet<String>,
) -> Result<LandingResidue, EntryError> {
    Judge {
        stored,
        starts,
        ..Judge::new(env, ledger, node_uuid, own, witnesses, attested)
    }
    .run(at)
}

impl<'a> Judge<'a> {
    fn new(
        env: &'a dyn Env,
        ledger: &'a Connection,
        node_uuid: &'a str,
        own: &'a [Round],
        witnesses: &'a Witnesses,
        attested: &'a BTreeSet<String>,
    ) -> Self {
        Judge {
            env,
            ledger,
            node_uuid,
            own,
            stored: own,
            starts: Starts::Stored,
            witnesses,
            attested,
            others: None,
            receipts: None,
            main_tips: None,
            main_log: None,
            used_rounds: BTreeSet::new(),
            used_receipts: BTreeSet::new(),
        }
    }
}

/// What bounds a fast-forward landing (D1): its walk's main base B,
/// which the main tip the head arrived on holds; or, for a base a
/// gate-time start gave that arrived in the landing move itself (the
/// stacked predecessor landing with it), that base and the tip the head
/// arrived on, both bounding: residue `H ^arrival ∪ H ^B`.
struct Bound {
    base: String,
    arrival: Option<String>,
    /// Whether it is the bound the code before gate-time starts gave the
    /// head, from stored starts: only such a bound lets D3 skip an earlier
    /// head.
    today: bool,
}

/// One landing, with the commit on `at`'s first-parent line that brought
/// it there and that commit's first parent: the landing merge itself, or
/// main's wrapper merge of the receipted wave that holds it.
struct Found {
    landing: Landing,
    /// Every merge followed to `landing`, the entry first and `landing`
    /// last, each with the side that was followed.
    chain: Vec<Landing>,
    entry: String,
    entry_first: String,
    receipts: Vec<u64>,
}

/// A different node's clean round that could cover residue.
struct CleanCover {
    uuid: String,
    id: String,
    base: String,
    head: String,
}

struct Judge<'a> {
    env: &'a dyn Env,
    ledger: &'a Connection,
    node_uuid: &'a str,
    own: &'a [Round],
    /// The task's closed rounds as stored, which today's bound reads.
    stored: &'a [Round],
    /// Whether a head today's bound fails takes the other candidates.
    starts: Starts,
    /// Each promoted round's witness, by round id.
    witnesses: &'a Witnesses,
    attested: &'a BTreeSet<String>,
    /// Other nodes' clean closed rounds, read once.
    others: Option<Vec<CleanCover>>,
    /// The recorded wave receipts whose head a main tip holds, read once.
    receipts: Option<Vec<Receipt>>,
    main_tips: Option<Vec<String>>,
    /// The main ref's reflog, newest first, read once.
    main_log: Option<Option<ReflogMoves>>,
    used_rounds: BTreeSet<(String, String)>,
    used_receipts: BTreeSet<u64>,
}

impl Judge<'_> {
    fn run(mut self, at: &str) -> Result<LandingResidue, EntryError> {
        let mut found: Vec<Found> = Vec::new();
        // Each closed head with no merge landing, once per head: main
        // fast-forwarded to it, whatever merge landed another.
        let mut linear: Vec<&Round> = Vec::new();
        for r in self.own {
            if !self.env.contains(&r.head, at)? {
                continue;
            }
            match self.landing_of(&r.head, at)? {
                Some(f) => {
                    if !found.iter().any(|x| x.landing.merge == f.landing.merge) {
                        self.used_rounds
                            .insert((self.node_uuid.into(), r.id.clone()));
                        self.used_receipts.extend(&f.receipts);
                        found.push(f);
                    }
                }
                None => linear.push(r),
            }
        }
        let mut out = LandingResidue::default();
        // A landing merge is judged by R3 alone, wherever it sits.
        let mut judged: BTreeSet<String> = found.iter().map(|f| f.landing.merge.clone()).collect();
        let mut heads: Vec<(&str, Result<Bound, Note>)> = Vec::new();
        for i in 0..linear.len() {
            let head = linear[i].head.as_str();
            if heads.iter().all(|(h, _)| *h != head) {
                let same: Vec<&Round> = linear.iter().filter(|r| r.head == head).copied().collect();
                heads.push((head, self.bound(&same, at)?));
            }
        }
        for (head, bound) in &heads {
            if self.covered_by_later(head, &heads)? {
                continue;
            }
            match bound {
                Ok(bound) => self.fast_forward(head, bound, at, &mut judged, &mut out)?,
                Err(note) => {
                    out.uncovered
                        .push(Uncovered::unnamed(head, Why::LinearLanding, note.clone()))
                }
            }
        }
        // R4's landed paths: the union of each landing's `diff(M1, M)`.
        let mut landed = BTreeSet::new();
        for f in &found {
            landed.extend(self.env.diff_paths(&f.landing.first, &f.landing.merge)?);
            for c in self.own_line(&f.landing)? {
                if !out.landed.iter().any(|(x, _)| *x == c.0) {
                    out.landed.push(c);
                }
            }
        }
        for f in &found {
            self.residue(&f.landing.first, &f.landing.side, &mut out)?;
            let mut parents = None;
            for l in &f.chain {
                parents = self.other_sides(l, &mut out)?;
            }
            if let Some(parents) = parents {
                self.resolution(&f.landing, &parents, &mut out)?;
            }
            // R4: `at`'s first-parent line after the landing; a wrapper
            // merge that brought it is the line's first commit.
            let from = if f.entry == f.landing.merge {
                &f.entry
            } else {
                &f.entry_first
            };
            let Some(line) = self.env.range_commits(from, at, true)? else {
                out.uncovered.push(Uncovered::unnamed(
                    from,
                    Why::MainUnattributed,
                    Note::Unread,
                ));
                continue;
            };
            for (c, parents) in line {
                if judged.insert(c.clone()) {
                    self.main_commit(&c, &parents, &landed, &mut out)?;
                }
            }
            out.landings.push(f.landing.clone());
        }
        Ok(self.finish(out))
    }

    /// The evidence used, moved into `out`.
    fn finish(self, mut out: LandingResidue) -> LandingResidue {
        out.used_rounds = self.used_rounds;
        out.used_receipts = self
            .receipts
            .into_iter()
            .flatten()
            .filter(|r| self.used_receipts.contains(&r.seq))
            .collect();
        out
    }
}

/// Other nodes' clean closed rounds. A pruned base or head leaves no
/// range to credit, so skip that witness before checking ancestry.
fn other_clean_rounds(
    ledger: &Connection,
    own: &str,
    env: &dyn Env,
) -> Result<Vec<CleanCover>, EntryError> {
    let mut stmt = ledger.prepare(
        "SELECT DISTINCT node_uuid FROM entries
         WHERE kind = 'review' AND state = 'closed' AND lower(node_uuid) != lower(?1)
         ORDER BY node_uuid",
    )?;
    let uuids: Vec<String> = stmt
        .query_map(params![own], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    let mut out = Vec::new();
    for uuid in uuids {
        for round in present_rounds(clean_closed_rounds(ledger, &uuid)?, env)? {
            out.push(CleanCover {
                uuid: uuid.clone(),
                id: round.id,
                base: round.base,
                head: round.head,
            });
        }
    }
    Ok(out)
}

/// All-parent preflight. Reuse the landing judge's residue covers, with no
/// receipt, graph-only exemption or landed attestation credited here.
pub(super) fn pending_gap(
    env: &dyn Env,
    ledger: &Connection,
    entries: &[super::Entry],
    reviewed: &str,
    at: &str,
    base: &str,
    fixes: &BTreeSet<String>,
) -> Result<Option<String>, EntryError> {
    let own = present_rounds(super::rounds::rounds_in(entries, true), env)?;
    let witnesses = Witnesses::new();
    let empty = BTreeSet::new();
    let mut judge = Judge::new(env, ledger, &entries[0].node.uuid, &own, &witnesses, &empty);
    let mut out = LandingResidue::default();
    let Some(walk) = env.range_commits(reviewed, at, false)? else {
        return Ok(Some(at.into()));
    };
    let mut unseen = fixes.clone();
    for (commit, parents) in walk {
        if env.contains(&commit, base)? {
            continue;
        }
        if unseen.remove(&commit) {
            let graph = env.graph_root().unwrap_or_else(|| ".mdkg/".into());
            // A merge may drop a graph change from a side parent while
            // leaving the first parent's graph tree byte-identical.
            let paths = if parents.len() > 1 {
                let mut changed = BTreeSet::new();
                for parent in &parents {
                    changed.extend(env.diff_paths(parent, &commit)?);
                }
                changed
            } else {
                env.commit_paths(&commit)?.0
            };
            if paths
                .iter()
                .any(|p| p.starts_with(&graph) || p.starts_with(".mdkg/"))
            {
                return Ok(Some(commit));
            }
            continue;
        }
        judge.residue_commit(base, commit, parents, &mut out)?;
        if let Some(row) = out.uncovered.pop() {
            return Ok(Some(row.commit));
        }
    }
    Ok(unseen.into_iter().next())
}
