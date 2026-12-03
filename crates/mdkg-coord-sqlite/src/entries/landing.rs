//! The close gate's landing residue (GATELAND, task-01a1f663-1d0a):
//! condition 2's `not_covered` judges what a task's landing brought to
//! `at`, from the ledger's round ranges, git ancestry, the recorded wave
//! receipts and the main ref's reflog, never from who a commit's message
//! says made it.
//!
//! - **Landings (R1).** The merge that brought each of the task's closed
//!   round heads into `at`: [`Env::entry_merge`] on `at`'s first-parent
//!   line, followed into the merged side while that side is a landed wave
//!   receipt's head (main took the wave through a wrapper merge).
//! - **Fast-forwards (GATELINEAR D1, 2026-11-23).** Each closed head
//!   H that no merge brought in is on `at`'s first-parent line: main
//!   fast-forwarded to it (or `at` is H itself), whatever merge landed
//!   another of the task's heads. The walk to H's round must start at a
//!   round anchored on main, whose base B0 was in a main tip when that
//!   round opened, and the main tip H arrived on (the old id of the move
//!   in the main ref's reflog that brought H in, every newer move chained
//!   to it, or main's tip when it doesn't hold H; the newest move must
//!   end at main's tip now, F8) must still hold B0 (F1): B0 then stands
//!   in for the landing's first parent. R2's covers judge `rev-list H
//!   ^B0`, and every first-parent commit of `at` after H must be the
//!   task's reviewed work, graph-only, receipt-held or a clean remerge
//!   (`fast_forward`), since nothing tells the lane's own later commits
//!   from main's; a merge among them also has its side judged by R2's
//!   covers (D2, 2026-11-24).
//!   Otherwise H fails closed as `linear_landing`, with a note saying why.
//!   H, bounded or not, is skipped when a later head that is bounded holds
//!   it and the tip H arrived on holds that head's B0 (D3, 2026-11-24):
//!   what H's move brought is then judged in that head's range.
//! - **Residue (R2).** What a landing's merged side brought that its first
//!   parent didn't have (`rev-list H ^M1`), and what each of its other
//!   parents past the first brought, and those of every wrapper merge
//!   followed to it (F9: no merge lands only some of its sides), each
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
//! Every uncovered commit names its paths, or a [`Note`] saying why it
//! can't (GATELINEAR R3). No `Task:`, `Fixes:` or other message line is
//! read here.

use std::collections::BTreeSet;

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::gate::clean_closed_rounds;
use super::rounds::{PROMOTED, Round, Starts, Witnesses, present_rounds, walks_to};
use super::{EntryError, Env, ReflogMoves};
use crate::wave_receipt::Receipt;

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

/// Why an uncovered commit names no paths (GATELINEAR R3), and what
/// settles it.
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
/// paths, `note` says why (GATELINEAR R3).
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

/// The landing check over the task's closed rounds `own` (A29 condition
/// 2, GATELAND R1-R4, GATELINEAR D1) at `at`, with GATEWALK's gate-time
/// starts in `own` and their `witnesses` by round id. `attested` holds
/// the fix commits of the task's attested, landed fixed findings (K6b),
/// which cover themselves. Reads git only through `env`, in-process, and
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
        env,
        ledger,
        node_uuid,
        own,
        stored,
        starts,
        witnesses,
        attested,
        others: None,
        receipts: None,
        main_tips: None,
        main_log: None,
        used_rounds: BTreeSet::new(),
        used_receipts: BTreeSet::new(),
    }
    .run(at)
}

/// What bounds a fast-forward landing (D1): its walk's main base B0,
/// which the main tip the head arrived on holds; or, for a base a
/// gate-time start gave that arrived in the landing move itself (the
/// stacked predecessor landing with it, GATEWALK), that base and the
/// tip the head arrived on, both bounding: residue `H ^arrival ∪ H ^B0`.
struct Bound {
    base: String,
    arrival: Option<String>,
    /// Whether it is the bound the code before GATEWALK gave the head,
    /// from stored starts: only such a bound lets D3 skip an earlier head
    /// (the design note's §2.4, revision 5; review 1's F2).
    today: bool,
}

/// One landing, with the commit on `at`'s first-parent line that brought
/// it there and that commit's first parent: the landing merge itself, or
/// main's wrapper merge of the receipted wave that holds it.
struct Found {
    landing: Landing,
    /// Every merge followed to `landing`, the entry first and `landing`
    /// last, each with the side that was followed (F9).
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
    /// Each promoted round's witness, by round id (GATEWALK).
    witnesses: &'a Witnesses,
    attested: &'a BTreeSet<String>,
    /// Other nodes' clean closed rounds, read once.
    others: Option<Vec<CleanCover>>,
    /// The recorded wave receipts whose head a main tip holds, read once.
    receipts: Option<Vec<Receipt>>,
    main_tips: Option<Vec<String>>,
    /// The main ref's reflog, newest first, read once (F1).
    main_log: Option<Option<ReflogMoves>>,
    used_rounds: BTreeSet<(String, String)>,
    used_receipts: BTreeSet<u64>,
}

impl Judge<'_> {
    fn run(mut self, at: &str) -> Result<LandingResidue, EntryError> {
        let mut found: Vec<Found> = Vec::new();
        // Each closed head with no merge landing, once per head: main
        // fast-forwarded to it, whatever merge landed another (F2).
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

    /// What bounds a fast-forward landing of head H, the head of every
    /// round in `rounds` (D1), or why nothing does: B0, the base of the
    /// first walk [`walks_to`] lists (deepest first) to one of them whose
    /// first round is anchored on main, H on `at`'s first-parent line, and
    /// the main tip H arrived on, which must hold B0 (F1). B0 is then no
    /// newer than the tip main fast-forwarded from, so `rev-list H ^B0`
    /// holds everything the fast-forward brought.
    ///
    /// GATEWALK (the design note's §2.4, revision 5): where today's code
    /// bounds H (the first walk from a stored main start, its base held by
    /// the arrival tip), that bound is used unchanged. Only where it fails
    /// (`Unanchored`, `StaleAnchor`) do the other candidates bound H, with
    /// [`Starts::AtGate`]: every walk to those rounds whose first round is
    /// anchored on main, stored starts first, then gate-time ones, the
    /// first whose base the arrival tip holds; else a gate-time base the
    /// arrival tip lacks, which arrived in the landing move with its
    /// stacked predecessor and bounds with the arrival tip (`H ^arrival ∪
    /// H ^B0`); else `StaleAnchor`. That search is optional: past the walk
    /// bound it finds nothing (review 1's F3).
    fn bound(&mut self, rounds: &[&Round], at: &str) -> Result<Result<Bound, Note>, EntryError> {
        let head = &rounds[0].head;
        // Today's: over the stored rounds, the first round with a walk
        // from a main start, and that walk's base.
        let mut today = None;
        for r in rounds {
            let Some(s) = self.stored.iter().find(|s| s.id == r.id) else {
                continue;
            };
            today = walks_to(self.stored, s)?
                .into_iter()
                .find(|w| w[0].anchored.as_deref() == Some("main"))
                .map(|w| w[0].base.clone());
            if today.is_some() {
                break;
            }
        }
        // The other candidates, searched only where today's code fails H.
        let mut others = None;
        if today.is_none() {
            let found = self.candidates(rounds);
            if found.is_empty() {
                return Ok(Err(Note::Unanchored));
            }
            others = Some(found);
        }
        if head != at && !self.env.on_first_parent_line(head, at)? {
            return Ok(Err(Note::OffLine));
        }
        let Some(arrived) = self.arrival(head)? else {
            return Ok(Err(Note::NoArrival));
        };
        if let Some(base) = today
            && self.env.contains(&base, &arrived)?
        {
            return Ok(Ok(Bound {
                base,
                arrival: None,
                today: true,
            }));
        }
        let others = match others {
            Some(found) => found,
            None => self.candidates(rounds),
        };
        for (base, start, _) in &others {
            if self.env.contains(base, &arrived)? {
                self.use_witness(start);
                return Ok(Ok(Bound {
                    base: base.clone(),
                    arrival: None,
                    today: false,
                }));
            }
        }
        if let Some((base, start, _)) = others.iter().find(|(_, _, promoted)| *promoted) {
            self.use_witness(start);
            return Ok(Ok(Bound {
                base: base.clone(),
                arrival: Some(arrived),
                today: false,
            }));
        }
        Ok(Err(Note::StaleAnchor(arrived)))
    }

    /// The bound's other candidates for the rounds at one head: each walk
    /// to them over the rounds with gate-time starts whose first round is
    /// anchored on main, `(base, first round, promoted)`, stored starts
    /// before gate-time ones. An optional search: a round whose walks pass
    /// the bound adds none.
    fn candidates(&self, rounds: &[&Round]) -> Vec<(String, String, bool)> {
        let (mut stored, mut promoted) = (Vec::new(), Vec::new());
        if self.starts == Starts::Stored {
            return stored;
        }
        for r in rounds {
            let Ok(walks) = walks_to(self.own, r) else {
                continue;
            };
            for w in walks {
                match w[0].anchored.as_deref() {
                    Some("main") => stored.push((w[0].base.clone(), w[0].id.clone(), false)),
                    Some(PROMOTED) => promoted.push((w[0].base.clone(), w[0].id.clone(), true)),
                    _ => {}
                }
            }
        }
        stored.extend(promoted);
        stored
    }

    /// A gate-time start's witness, when own round `start` has one, is
    /// evidence for the gate.
    fn use_witness(&mut self, start: &str) {
        if let Some(w) = self.witnesses.get(start) {
            self.used_rounds
                .insert((w.node_uuid.clone(), w.round.clone()));
        }
    }

    /// D3 (2026-11-24): fast-forwarded head `head` needs no bound of
    /// its own when a later head among `heads` holds it, that later head
    /// is bounded by B0, and the main tip `head` arrived on holds B0. What
    /// `head`'s fast-forward brought (`rev-list head ^arrival`) then lies
    /// inside the later head's `rev-list H ^B0`, which that head's check
    /// judges, with the commits between them.
    fn covered_by_later(
        &mut self,
        head: &str,
        heads: &[(&str, Result<Bound, Note>)],
    ) -> Result<bool, EntryError> {
        let mut arrived: Option<Option<String>> = None;
        for (later, bound) in heads {
            // Only today's bound skips an earlier head: one a gate-time
            // or other start gave never does, so a promotion uncharges
            // nothing the head's own bound charged (review 1's F2).
            let Ok(bound) = bound else {
                continue;
            };
            if !bound.today {
                continue;
            }
            if *later == head || !self.env.contains(head, later)? {
                continue;
            }
            if arrived.is_none() {
                arrived = Some(self.arrival(head)?);
            }
            if let Some(Some(tip)) = &arrived
                && self.env.contains(&bound.base, tip)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A fast-forward landing of head H that `bound` bounds (D1): B0
    /// stands in for the landing's first parent, so R2's covers judge
    /// `rev-list H ^B0`. A later commit on `at`'s first-parent line can't
    /// be told from the lane's own, so each not yet `judged` is judged by
    /// [`Self::after_fast_forward`]. There is no landing merge, so no
    /// resolution (R3) and no recorded landing.
    fn fast_forward(
        &mut self,
        head: &str,
        bound: &Bound,
        at: &str,
        judged: &mut BTreeSet<String>,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        match &bound.arrival {
            None => self.residue(&bound.base, head, out)?,
            // Two reads, each with its own lower bound, never one
            // `rev-list H ^arrival ^B0` (GATEWALK §2.4).
            Some(arrival) => self.residue_arms(&[arrival, &bound.base], head, out)?,
        }
        for c in self
            .env
            .range_commits(&bound.base, head, true)?
            .unwrap_or_default()
        {
            if !out.landed.iter().any(|(x, _)| *x == c.0) {
                out.landed.push(c);
            }
        }
        let Some(line) = self.env.range_commits(head, at, true)? else {
            out.uncovered
                .push(Uncovered::unnamed(head, Why::FastForward, Note::Unread));
            return Ok(());
        };
        for (c, parents) in line {
            if judged.insert(c.clone()) {
                self.after_fast_forward(&c, &parents, out)?;
            }
        }
        Ok(())
    }

    /// The main tip `head` arrived on (F1), from the main ref's reflog,
    /// newest first, whose newest move must have left the ref at its tip
    /// now (F8: an unlogged write, or deleted entries, break that): the tip
    /// when it doesn't hold `head` yet (the tip a landing would start
    /// from); otherwise the old id of the move that brought `head` in, the
    /// newest whose old id lacks it. Each move read on the way must start
    /// where the next older one ended, so an expired or deleted entry never
    /// lets an older tip pass for the one `head` arrived on. `None`, which
    /// bounds nothing, when there's no reflog or main tip, the newest move
    /// didn't end at the tip, a move created the ref already holding
    /// `head`, the chain breaks, or the log ends first.
    fn arrival(&mut self, head: &str) -> Result<Option<String>, EntryError> {
        if self.main_log.is_none() {
            self.main_log = Some(self.env.main_reflog()?);
        }
        let moves = self.main_log.clone().flatten().unwrap_or_default();
        let Some((_, tip)) = moves.first() else {
            return Ok(None);
        };
        match self.main_tips().first() {
            Some(now) if now.eq_ignore_ascii_case(tip) => {}
            _ => return Ok(None),
        }
        if !self.env.contains(head, tip)? {
            return Ok(Some(tip.clone()));
        }
        for (i, (old, _)) in moves.iter().enumerate() {
            let Some(old) = old else {
                return Ok(None);
            };
            if !self.env.contains(head, old)? {
                return Ok(Some(old.clone()));
            }
            match moves.get(i + 1) {
                Some((_, older)) if older.eq_ignore_ascii_case(old) => {}
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// D1: a first-parent commit of `at` after a reviewed head a
    /// fast-forward landed is covered only by a landed receipt that holds
    /// it, one of the task's closed rounds, or, for one that isn't a
    /// merge, changing nothing or only graph paths. A merge also has every
    /// commit its side brought judged by R2's covers (D2, 2026-11-24:
    /// the task's rounds, another task's clean round, a clean remerge or a
    /// landed attested fix), as a `--no-ff` landing of the same history
    /// would, and is then covered by the task's rounds or its clean
    /// remerge, judged before any diff (F3: one that kept its first
    /// parent's tree and dropped its side's change differs from its first
    /// parent in nothing). Otherwise it's `fast_forward`, with every path
    /// it changed, a merge's those it differs from any parent in.
    fn after_fast_forward(
        &mut self,
        c: &str,
        parents: &[String],
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        if self.receipt_holds(c)? {
            return Ok(());
        }
        let paths = if parents.len() > 1 {
            for side in &parents[1..] {
                self.residue(&parents[0], side, out)?;
            }
            if self.own_holds(c)? || self.clean_merge(c, parents)? {
                return Ok(());
            }
            let mut paths = BTreeSet::new();
            for p in parents {
                paths.extend(self.env.diff_paths(p, c)?);
            }
            paths
        } else {
            if self.own_holds(c)? {
                return Ok(());
            }
            let paths = self.env.commit_paths(c)?.0;
            if paths.is_empty() || self.graph_only(&paths) {
                return Ok(());
            }
            paths
        };
        out.uncovered.push(Uncovered::with_paths(
            c,
            Why::FastForward,
            paths.into_iter().collect(),
            Note::MergeUnchecked,
        ));
        Ok(())
    }

    /// The landing that brought `head` into `at` (R1): the merge
    /// [`Env::entry_merge`] finds on `at`'s first-parent line, followed
    /// into the merged side while that side is a landed wave receipt's
    /// head (main took the wave through a wrapper merge). `None` when
    /// `head` is on `at`'s first-parent line itself: a cover only.
    fn landing_of(&mut self, head: &str, at: &str) -> Result<Option<Found>, EntryError> {
        let Some((entry, first, side)) = self.env.entry_merge(head, at)? else {
            return Ok(None);
        };
        let mut landing = Landing {
            merge: entry.clone(),
            first: first.clone(),
            side,
        };
        let mut receipts = Vec::new();
        let mut chain = vec![landing.clone()];
        for _ in 0..DEPTH {
            self.landed_receipts()?;
            let Some(receipt) = self
                .receipts
                .iter()
                .flatten()
                .find(|r| r.head.eq_ignore_ascii_case(&landing.side))
            else {
                break;
            };
            match self.env.entry_merge(head, &landing.side)? {
                Some((merge, first, side)) => {
                    landing = Landing { merge, first, side };
                    chain.push(landing.clone());
                    receipts.push(receipt.seq);
                }
                None => break,
            }
        }
        Ok(Some(Found {
            landing,
            chain,
            entry,
            entry_first: first,
            receipts,
        }))
    }

    /// R2: each commit the landing's side brought that its first parent
    /// lacks (`rev-list H ^M1`), covered only by one of the task's closed
    /// rounds, another node's clean closed round, a merge that is a clean
    /// remerge, or a landed attested fix of the task. A commit that isn't
    /// a merge and changed nothing brings nothing; a merge is judged by
    /// its remerge, never by its first-parent diff (an `-s ours` merge
    /// changed nothing against its first parent).
    fn residue(
        &mut self,
        first: &str,
        side: &str,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        self.residue_arms(&[first], side, out)
    }

    /// [`Self::residue`] over the union of `side ^first` for each of
    /// `firsts` (GATEWALK §2.4's `H ^arrival ∪ H ^B0`): one range read per
    /// arm, each commit judged once, under the first arm that lists it and
    /// with that arm's lower bound for the other nodes' covers.
    fn residue_arms(
        &mut self,
        firsts: &[&str],
        side: &str,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        let mut seen = BTreeSet::new();
        for first in firsts {
            let Some(brought) = self.env.range_commits(first, side, false)? else {
                out.uncovered
                    .push(Uncovered::unnamed(side, Why::Residue, Note::Unread));
                return Ok(());
            };
            for (c, parents) in brought {
                if seen.insert(c.clone()) {
                    self.residue_commit(first, c, parents, out)?;
                }
            }
        }
        Ok(())
    }

    /// One commit `c` (with `parents`) a landing's side brought that
    /// `first` lacks, judged by R2's covers ([`Self::residue`]).
    fn residue_commit(
        &mut self,
        first: &str,
        c: String,
        parents: Vec<String>,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        if self.own_holds(&c)? || self.attested.contains(&c) || self.others_hold(&c, Some(first))? {
            return Ok(());
        }
        let paths: BTreeSet<String> = if parents.len() > 1 {
            if self.clean_merge(&c, &parents)? {
                return Ok(());
            }
            let mut paths = BTreeSet::new();
            for p in &parents {
                paths.extend(self.env.diff_paths(p, &c)?);
            }
            paths
        } else {
            let paths = self.env.commit_paths(&c)?.0;
            if paths.is_empty() {
                return Ok(());
            }
            paths
        };
        // An octopus whose tree matches its parents names none (F5).
        out.uncovered.push(Uncovered::with_paths(
            &c,
            Why::Residue,
            paths.into_iter().collect(),
            Note::MergeUnchecked,
        ));
        Ok(())
    }

    /// The lane's own commits a landing brought, with their parents: those
    /// on its merged side's first-parent line that its first parent lacks,
    /// which re-verify reads (R6).
    fn own_line(&self, l: &Landing) -> Result<Vec<(String, Vec<String>)>, EntryError> {
        Ok(self
            .env
            .range_commits(&l.first, &l.side, true)?
            .unwrap_or_default())
    }

    /// F9: the parents of merge `l` that it wasn't followed through,
    /// past its first, each with its residue judged against `l`'s first
    /// parent (R2), so a merge with more than two parents covers none of
    /// its sides by landing another. Returns all of `l`'s parents, or
    /// `None` with `l` uncovered when they can't be read.
    fn other_sides(
        &mut self,
        l: &Landing,
        out: &mut LandingResidue,
    ) -> Result<Option<Vec<String>>, EntryError> {
        let parents = self
            .env
            .range_commits(&l.first, &l.merge, true)?
            .and_then(|line| {
                line.into_iter()
                    .find(|(c, _)| c.eq_ignore_ascii_case(&l.merge))
            })
            .map(|(_, parents)| parents);
        let Some(parents) = parents.filter(|p| p.len() > 1) else {
            out.uncovered
                .push(Uncovered::unnamed(&l.merge, Why::Residue, Note::Unread));
            return Ok(None);
        };
        for side in &parents[1..] {
            if !side.eq_ignore_ascii_case(&l.side) {
                self.residue(&l.first, side, out)?;
            }
        }
        Ok(Some(parents))
    }

    /// R3: the landing merge, with `parents`, is a clean remerge, or a
    /// receipt holds it. A merge with more than two parents has no
    /// remerge: it's clean only when it differs from none of them (F9).
    /// Its paths are those it resolved differently from both parents, or,
    /// when it kept its first parent whole (`-s ours`), those it differs
    /// from the side in, or, when it kept the side whole, those it differs
    /// from the first parent in; with more parents, those it differs from
    /// any of them in.
    fn resolution(
        &mut self,
        l: &Landing,
        parents: &[String],
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        if self.receipt_holds(&l.merge)? {
            return Ok(());
        }
        if parents.len() > 2 {
            let mut paths = BTreeSet::new();
            for p in parents {
                paths.extend(self.env.diff_paths(p, &l.merge)?);
            }
            if !paths.is_empty() {
                out.uncovered.push(Uncovered::with_paths(
                    &l.merge,
                    Why::Resolution,
                    paths.into_iter().collect(),
                    Note::MergeUnchecked,
                ));
            }
            return Ok(());
        }
        if self.clean_merge(&l.merge, parents)? {
            return Ok(());
        }
        let ours = self.env.diff_paths(&l.first, &l.merge)?;
        let theirs = self.env.diff_paths(&l.side, &l.merge)?;
        let mut paths: Vec<String> = ours.intersection(&theirs).cloned().collect();
        if paths.is_empty() {
            paths = theirs.into_iter().collect();
        }
        if paths.is_empty() {
            paths = ours.into_iter().collect();
        }
        out.uncovered.push(Uncovered::with_paths(
            &l.merge,
            Why::Resolution,
            paths,
            Note::MergeUnchecked,
        ));
        Ok(())
    }

    /// R4: a commit on `at`'s first-parent line after a landing that
    /// touched a landed path is covered only when a landed receipt holds
    /// it ([`crate::wave_receipt::Receipt::holds`]), every path it changed
    /// is under the graph root, or it is a merge that is a clean remerge.
    /// Otherwise it's `main_unattributed`, with the landed paths it
    /// touched. A fast-forward landing's later commits are judged by
    /// [`Self::after_fast_forward`] instead.
    fn main_commit(
        &mut self,
        c: &str,
        parents: &[String],
        landed: &BTreeSet<String>,
        out: &mut LandingResidue,
    ) -> Result<(), EntryError> {
        let paths = self.env.commit_paths(c)?.0;
        let touched: Vec<String> = paths.intersection(landed).cloned().collect();
        if touched.is_empty()
            || self.graph_only(&paths)
            || self.receipt_holds(c)?
            || (parents.len() > 1 && self.clean_merge(c, parents)?)
        {
            return Ok(());
        }
        out.uncovered.push(Uncovered::with_paths(
            c,
            Why::MainUnattributed,
            touched,
            Note::MergeUnchecked,
        ));
        Ok(())
    }

    /// Every path is under the graph store's folder.
    fn graph_only(&self, paths: &BTreeSet<String>) -> bool {
        match self.env.graph_root() {
            Some(root) => !paths.is_empty() && paths.iter().all(|p| p.starts_with(&root)),
            None => false,
        }
    }

    /// A two-parent merge whose every path that differs from either
    /// parent is a clean remerge ([`Env::clean_remerge`]).
    fn clean_merge(&self, c: &str, parents: &[String]) -> Result<bool, EntryError> {
        let [first, side] = parents else {
            return Ok(false);
        };
        let mut paths = self.env.diff_paths(first, c)?;
        paths.extend(self.env.diff_paths(side, c)?);
        if paths.is_empty() {
            return Ok(true);
        }
        let paths: Vec<String> = paths.into_iter().collect();
        self.env.clean_remerge(c, &paths)
    }

    /// One of the task's closed rounds holds `c`: in its head's history,
    /// not in its base's.
    fn own_holds(&mut self, c: &str) -> Result<bool, EntryError> {
        for r in self.own {
            if self.env.contains(c, &r.head)? && !self.env.contains(c, &r.base)? {
                self.used_rounds
                    .insert((self.node_uuid.into(), r.id.clone()));
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Another node's clean closed round holds `c`, found by the rounds'
    /// ranges alone. With `first`, a round whose head `first` already
    /// holds is skipped: it can't hold a commit `first` lacks.
    fn others_hold(&mut self, c: &str, first: Option<&str>) -> Result<bool, EntryError> {
        if self.others.is_none() {
            self.others = Some(other_clean_rounds(self.ledger, self.node_uuid, self.env)?);
        }
        for r in self.others.iter().flatten() {
            if let Some(first) = first
                && self.env.contains(&r.head, first)?
            {
                continue;
            }
            if self.env.contains(c, &r.head)? && !self.env.contains(c, &r.base)? {
                self.used_rounds.insert((r.uuid.clone(), r.id.clone()));
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A recorded wave receipt whose head a main tip holds (the wave
    /// landed) holds `c` ([`crate::wave_receipt::Receipt::holds`]: on its
    /// head's first-parent line after its base, or listed), whatever `c`'s
    /// message says. R3 and R4 only: a receipt covers no residue (R2).
    fn receipt_holds(&mut self, c: &str) -> Result<bool, EntryError> {
        self.landed_receipts()?;
        for r in self.receipts.iter().flatten() {
            if r.holds(c, self.env)? {
                self.used_receipts.insert(r.seq);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The recorded wave receipts whose head a main tip holds, read once.
    fn landed_receipts(&mut self) -> Result<(), EntryError> {
        if self.receipts.is_some() {
            return Ok(());
        }
        let tips = self.main_tips();
        let mut landed = Vec::new();
        for r in crate::wave_receipt::all_receipts(self.ledger)? {
            for tip in &tips {
                if self.env.contains(&r.head, tip)? {
                    landed.push(r);
                    break;
                }
            }
        }
        self.receipts = Some(landed);
        Ok(())
    }

    /// The main ref's tips, read once; none when it can't be read, which
    /// lands no wave.
    fn main_tips(&mut self) -> Vec<String> {
        self.main_tips
            .get_or_insert_with(|| self.env.main_tips().ok().flatten().unwrap_or_default())
            .clone()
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
