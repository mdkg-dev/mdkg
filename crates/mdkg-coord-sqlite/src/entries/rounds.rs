//! Review rounds: the round entries, their walks back to an anchored
//! base, the round cap, opening a round and completing one.

use super::apply::anchored_in;
use super::fixes::{fix_record, record_trailer_fixes, verify_at};
use super::op::{Action, Op};
use super::opening::open_review_from_mail_in;
use super::rows::{Step, bad_transition, load_all, plain, transition, update};
use super::rules::full_oid;
use super::withdraw::RoundOpened;
use super::{
    Change, Changed, Class, Entry, EntryError, EntryRef, Env, Kind, New, Override, Unverified,
    Verdict,
};
use crate::ledger::NodeLink;
use mdkg_format::actor::is_person;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Records `reviewer`'s completion `record` on round `e` at its head `at`
/// (`review.complete`): `closed` once every named reviewer has completed,
/// else `answered`. The one place a round completes, whether a reviewer ran
/// `review.complete` or its imported reply stated a clean verdict
/// ([`Store::entry_attest_review_import`](crate::store::Store::entry_attest_review_import)).
/// A round that closes with every verdict clean verifies the fixes its range
/// holds ([`verify_round_fixes`]), listed in this completion's record with
/// the fixed findings it didn't verify, which it also returns. `confirm` is
/// this completion's own watch scopes by finding (`confirm_fix_paths`), empty
/// but for a reviewer's `review.complete` that closes it.
#[allow(clippy::too_many_arguments)]
pub(super) fn complete_round(
    tx: &Connection,
    e: &mut Entry,
    reviewer: &str,
    record: Value,
    at: &str,
    confirm: &BTreeMap<String, BTreeSet<String>>,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Completed, EntryError> {
    let done = e.completed_by();
    let all = e
        .reviewers()
        .iter()
        .all(|r| r == reviewer || done.contains(r));
    let mut completed = e
        .data
        .get("completed")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    completed.push(record);
    let clean = completed
        .iter()
        .all(|r| r.get("verdict").and_then(Value::as_str) == Some(Verdict::Clean.as_str()));
    e.data.insert("completed".into(), Value::Array(completed));
    let step = Step {
        at_sha: Some(at.to_string()),
        ..plain("review.complete", None)
    };
    let to = if all { "closed" } else { "answered" };
    let mut out = Completed {
        changed: vec![transition(tx, e, to, step, c)?],
        unverified: Vec::new(),
    };
    if all && clean {
        let (verified, unverified) = verify_round_fixes(tx, e, reviewer, confirm, c, env)?;
        if !verified.is_empty() || !unverified.is_empty() {
            let ids: Vec<&str> = verified.iter().map(|v| v.id.as_str()).collect();
            if let Some(last) = e
                .data
                .get_mut("completed")
                .and_then(Value::as_array_mut)
                .and_then(|a| a.last_mut())
            {
                last["verified"] = json!(ids);
                if !unverified.is_empty() {
                    last["unverified"] = unverified.iter().map(Unverified::to_json).collect();
                }
            }
            update(tx, e)?;
        }
        out.changed.extend(verified);
        out.unverified = unverified;
    }
    Ok(out)
}

/// What [`complete_round`] did: the entries it changed (the round, then
/// each finding it verified) and the fixed findings it didn't verify.
pub(super) struct Completed {
    pub(super) changed: Vec<Changed>,
    pub(super) unverified: Vec<Unverified>,
}

/// A clean round's verifies: each finding on `round`'s node that's `fixed`,
/// with a fix commit it declared in the round's range (`base..head`), is
/// verified at the round's head for `reviewer` through that commit (its last
/// fix when that's in range, else the latest declared one that is), with
/// `verify`'s checks and record ([`verify_at`]). The commit in range may be
/// an empty backfill commit whose `Fixes:` trailer re-recorded the fix as the
/// round opened ([`record_trailer_fixes`]), the fix itself having landed
/// earlier, and a later round's backfill may have been recorded since. One
/// `verify` refuses stays `fixed` and is returned with the refusal's code and
/// reason, so a clean verdict never fails over a fix it can't verify; a store
/// failure still fails. A fixed finding with no fix commit in the range is
/// returned too, as `entry.not_covered`: nothing about it is silent. A
/// finding `confirm` scopes is the exception: its refusal fails the
/// completion, as does a scoped finding that isn't fixed.
pub(super) fn verify_round_fixes(
    tx: &Connection,
    round: &Entry,
    reviewer: &str,
    confirm: &BTreeMap<String, BTreeSet<String>>,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<(Vec<Changed>, Vec<Unverified>), EntryError> {
    let (mut verified, mut refused) = (Vec::new(), Vec::new());
    let Some((base, head)) = round.reviewed_range() else {
        return Ok((verified, refused));
    };
    let all = load_all(tx, &round.node.uuid)?;
    if let Some(f) = all
        .iter()
        .find(|f| confirm.contains_key(&f.id) && (f.kind != Kind::Finding || f.state != "fixed"))
    {
        return Err(bad_transition(f, "confirm_fix_paths"));
    }
    let fixed = all
        .into_iter()
        .filter(|f| f.kind == Kind::Finding && f.state == "fixed");
    for mut f in fixed {
        let scope = confirm.get(&f.id).cloned().unwrap_or_default();
        let Some(last) = f.fix_sha().map(str::to_string) else {
            continue;
        };
        let mut declared = fix_record(tx, &f)?.0;
        declared.retain(|d| *d != last);
        declared.reverse();
        // Each in its own savepoint: a refusal leaves nothing behind.
        tx.execute_batch("SAVEPOINT round_verify")?;
        let outcome = (|| -> Result<Changed, EntryError> {
            let mut held = None;
            for commit in std::iter::once(&last).chain(&declared) {
                if env.contains(commit, &head)? && !env.contains(commit, &base)? {
                    held = Some(commit.clone());
                    break;
                }
            }
            let Some(fix) = held else {
                return Err(EntryError::NotCovered {
                    entry: f.path(),
                    fix: last.clone(),
                    at: format!("{base}..{head}"),
                });
            };
            verify_at(tx, &mut f, &fix, &head, "verify", reviewer, &scope, c, env)
        })();
        match outcome {
            Ok(one) => {
                tx.execute_batch("RELEASE round_verify")?;
                verified.push(one);
            }
            Err(e) => {
                tx.execute_batch("ROLLBACK TO round_verify; RELEASE round_verify")?;
                let Some(code) = e.code() else {
                    return Err(e);
                };
                if !scope.is_empty() {
                    return Err(e);
                }
                refused.push(Unverified {
                    entry: f.id.clone(),
                    code: code.to_string(),
                    reason: e.to_string(),
                });
            }
        }
    }
    Ok((verified, refused))
}

/// The verdict a reviewer's reply states (the review brief's verdict
/// line): its first line that reads `Verdict: clean`, `minor`, `major`
/// or `blocker`, with any text after the word. `None` when no line does.
pub fn stated_verdict(text: &str) -> Option<&'static str> {
    text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("Verdict:")?.trim_start();
        let word: String = rest
            .chars()
            .take_while(char::is_ascii_alphabetic)
            .collect::<String>()
            .to_ascii_lowercase();
        ["clean", "minor", "major", "blocker"]
            .into_iter()
            .find(|w| *w == word)
    })
}

/// A stored message's text parts, one after another, read in `tx`;
/// `None` when its body is gone.
pub(super) fn message_text(tx: &Connection, message: &str) -> Result<Option<String>, EntryError> {
    Ok(message_parts(tx, message)?.map(|parts| {
        parts
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }))
}

fn message_parts(tx: &Connection, message: &str) -> Result<Option<Value>, EntryError> {
    let parts: Option<String> = tx
        .query_row(
            "SELECT b.parts FROM msg_messages m JOIN msg_bodies b ON b.seq = m.seq
              WHERE m.message_id = ?1",
            params![message],
            |r| r.get(0),
        )
        .optional()?;
    Ok(parts.as_deref().map(serde_json::from_str).transpose()?)
}

/// The `findings` fields of a verify request's data parts.
pub fn finding_scopes(parts: &Value) -> impl Iterator<Item = &Value> {
    parts
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.pointer("/data/findings"))
}

/// A review round as walks read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Round {
    pub id: String,
    pub number: u64,
    pub base: String,
    pub head: String,
    pub closed: bool,
    /// `main` or `first`, recorded at opening; none for an
    /// unanchored round.
    pub anchored: Option<String>,
}

/// The node's review rounds with a range, lowest number first; only the
/// closed ones when `closed_only`. Each review request names one node.
pub(crate) fn node_rounds(
    tx: &Connection,
    node: &NodeLink,
    closed_only: bool,
) -> Result<Vec<Round>, EntryError> {
    Ok(rounds_in(&load_all(tx, &node.uuid)?, closed_only))
}

/// [`node_rounds`] over entries already read.
pub(crate) fn rounds_in(entries: &[Entry], closed_only: bool) -> Vec<Round> {
    let mut out: Vec<Round> = entries
        .iter()
        .filter(|e| e.kind == Kind::Review)
        // A round `abandon --branch` closed reviewed dropped work, and a
        // withdrawn one no one reviewed: neither covers anything, verifies
        // a fix, or ends a walk.
        .filter(|e| !e.data.contains_key("abandoned") && !e.is_withdrawn())
        .filter(|e| !closed_only || e.state == "closed")
        .filter_map(|e| {
            // A verify round covers only what its reviewer judged, from
            // the head it judges after: it extends a walk there and never
            // starts one, so a gap before it is never credited.
            let (base, head) = e.reviewed_range()?;
            Some(Round {
                number: e.id[1..].parse().unwrap_or(u64::MAX),
                closed: e.state == "closed",
                anchored: e
                    .data
                    .get("anchored")
                    .and_then(Value::as_str)
                    .filter(|_| !verify_round(e))
                    .map(str::to_string),
                id: e.id.clone(),
                base,
                head,
            })
        })
        .collect();
    out.sort_by_key(|r| r.number);
    out
}

/// `rounds` less each whose head or base is no longer in the object store, as
/// a rewritten branch's pruned head leaves it: such a round covers nothing
/// here, so it never refuses a verify or a gate another round settles. The
/// one rule both read. Only a full commit id ([`full_oid`]) that names
/// nothing is dropped: a range stored otherwise stays, so the checks that
/// refuse it still fail closed.
pub(crate) fn present_rounds(rounds: Vec<Round>, env: &dyn Env) -> Result<Vec<Round>, EntryError> {
    let present = |sha: &str| match env.commit(sha) {
        Ok(_) => Ok(true),
        Err(EntryError::UnknownCommit(_)) if full_oid(sha) => Ok(false),
        Err(EntryError::UnknownCommit(_)) => Ok(true),
        Err(other) => Err(other),
    };
    let mut out = Vec::with_capacity(rounds.len());
    for r in rounds {
        if present(&r.head)? && present(&r.base)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// Which starts the gate's walks take: [`Starts::AtGate`], the stored ones
/// plus [`anchor_now`]'s; or [`Starts::Stored`], the stored ones alone, which
/// is the gate as it was before gate-time starts. Where `done` and
/// `entry gate --at` judge is chosen by the stored verdict, so a promotion
/// changes a verdict at a target, never the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Starts {
    Stored,
    AtGate,
}

/// The start a gate-time promotion gives a round ([`anchor_now`]): held in
/// [`Round::anchored`] only, never written to the ledger, so the stored
/// anchor stays what [`anchored_in`] recorded.
pub(crate) const PROMOTED: &str = "promoted";

/// The round that vouched for a promoted round's base ([`anchor_now`]):
/// another node's clean closed code round headed there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Witness {
    pub node_uuid: String,
    pub round: String,
}

/// Promoted rounds' witnesses, by round id ([`rounds_now`]).
pub(crate) type Witnesses = std::collections::BTreeMap<String, Witness>;

/// [`rounds_in`], with each round [`anchor_now`] promotes started as
/// [`PROMOTED`], and the witness of each promotion by round id. Without a
/// promotion the rounds are exactly [`rounds_in`]'s that are
/// [`present_rounds`].
pub(crate) fn rounds_now(
    ledger: &Connection,
    entries: &[Entry],
    closed_only: bool,
    env: &dyn Env,
) -> Result<(Vec<Round>, Witnesses), EntryError> {
    let mut rounds = present_rounds(rounds_in(entries, closed_only), env)?;
    let mut witnesses = Witnesses::new();
    let mut tips: Option<Vec<String>> = None;
    for r in rounds.iter_mut().filter(|r| r.anchored.is_none()) {
        let Some(e) = entries
            .iter()
            .find(|e| e.kind == Kind::Review && e.id == r.id)
        else {
            continue;
        };
        if let Some(w) = anchor_now(ledger, e, &r.base, env, &mut tips)? {
            r.anchored = Some(PROMOTED.into());
            witnesses.insert(r.id.clone(), w);
        }
    }
    Ok((rounds, witnesses))
}

/// Whether round `e`, based on `base`, starts a walk on main though it was
/// stored unanchored: it is a closed code round (`graph` recorded `false`,
/// not a verify round, not abandoned or withdrawn) stored with a null anchor;
/// a main tip holds `base` now; and another node's clean closed code round is
/// headed at `base` with `base` inside its reviewed range. Its witness then,
/// else `None`. Every fact is read from the rows, never inferred: a legacy
/// row without `graph` is never promoted and never a witness. `tips` caches
/// the main tips; an unread main promotes nothing.
fn anchor_now(
    ledger: &Connection,
    e: &Entry,
    base: &str,
    env: &dyn Env,
    tips: &mut Option<Vec<String>>,
) -> Result<Option<Witness>, EntryError> {
    if e.state != "closed" || !code_row(e) || e.data.get("anchored").is_some_and(|a| !a.is_null()) {
        return Ok(None);
    }
    let tips = tips.get_or_insert_with(|| env.main_tips().ok().flatten().unwrap_or_default());
    if !tips.iter().any(|tip| known_in(env, base, tip)) {
        return Ok(None);
    }
    witness_at(ledger, &e.node.uuid, base, env)
}

/// Whether `ancestor` is in `head`'s history, for the optional search
/// [`anchor_now`] makes: read in-process only
/// ([`Env::contains_in_process`]), and anything it can't answer (a missing
/// commit, a layout git reads otherwise, a read error) is no, so the
/// search finds nothing rather than failing a gate its stored starts
/// already answer, or starting git.
fn known_in(env: &dyn Env, ancestor: &str, head: &str) -> bool {
    matches!(env.contains_in_process(ancestor, head), Ok(Some(true)))
}

/// A review row that is positively a code round: `graph` recorded
/// `false`, no verify mark, not abandoned and not withdrawn.
fn code_row(e: &Entry) -> bool {
    e.kind == Kind::Review
        && e.data.get("graph").and_then(Value::as_bool) == Some(false)
        && !verify_round(e)
        && !e.data.contains_key("abandoned")
        && !e.is_withdrawn()
}

/// The first round, by node UUID and round number, on a node other than
/// `own` that witnesses `base` ([`anchor_now`]): a closed code round
/// headed at `base` that completed at least once with every verdict
/// clean, and whose base doesn't hold `base`, so `base` is inside the
/// range it reviewed. One read of the closed review rows whose data
/// names `base`.
fn witness_at(
    ledger: &Connection,
    own: &str,
    base: &str,
    env: &dyn Env,
) -> Result<Option<Witness>, EntryError> {
    let mut stmt = ledger.prepare(
        "SELECT node_uuid, entry_id FROM entries
          WHERE kind = 'review' AND state = 'closed'
            AND lower(node_uuid) != lower(?1) AND instr(data, ?2) > 0
          ORDER BY lower(node_uuid), CAST(substr(entry_id, 2) AS INTEGER)",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![own, base], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    for (uuid, id) in rows {
        let Some(w) = super::rows::load(ledger, &uuid, &id)? else {
            continue;
        };
        if !code_row(&w) || super::gate::round_verdict(&w) != Some(Verdict::Clean) {
            continue;
        }
        let Some((from, head)) = w.range() else {
            continue;
        };
        // `base` not in the witness's base's history: read in-process,
        // and a base this env can't read vouches for nothing.
        if head == base && matches!(env.contains_in_process(base, &from), Ok(Some(false))) {
            return Ok(Some(Witness {
                node_uuid: uuid,
                round: id,
            }));
        }
    }
    Ok(None)
}

/// The final round by ancestry at `at`: among
/// the closed rounds whose head is `at` or in its history, the one whose
/// head no other such head descends from, the lowest round number
/// breaking a tie. `None` when no closed round's head is in `at`.
///
/// A closed round whose range isn't two full lowercase commit ids (a row
/// an earlier build stored as given) fails closed: its head could match
/// no history and silently end no walk, skipping the content check.
pub(crate) fn final_round<'a>(
    rounds: &'a [Round],
    at: &str,
    env: &dyn Env,
) -> Result<Option<&'a Round>, EntryError> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut heads: Vec<String> = Vec::new();
    for r in rounds.iter().filter(|r| r.closed) {
        if !full_oid(&r.base) || !full_oid(&r.head) {
            return Err(EntryError::Git(format!(
                "review round {} records the range {}..{}, not full commit ids, so its walk \
                 can't be judged: this store holds a round an earlier build recorded with short \
                 ids; recreate the dev store",
                r.id, r.base, r.head
            )));
        }
        // Every closed round's head counts toward the walk limit, checked
        // as each is added, and membership is a set's.
        if seen.insert(&r.head) {
            heads.push(r.head.clone());
            if heads.len() > WALK_WORK {
                return Err(EntryError::WalkLimit(WALK_WORK));
            }
        }
    }
    if heads.is_empty() {
        return Ok(None);
    }
    // One batched read finds the latest of them. A head that isn't present
    // locally (a branch never fetched) is in no history here, so it's no
    // final round, never an error that fails the gate of a node condition 2
    // doesn't need. If the gate needs missing history, its diagnostic
    // tells the user to fetch it.
    let latest: BTreeSet<String> = env.latest_heads(&heads, at)?.into_iter().collect();
    Ok(rounds
        .iter()
        .filter(|r| r.closed && latest.contains(&r.head))
        .min_by_key(|r| r.number))
}

/// Deepest first: every walk ending at `last`:
/// sequences of rounds, the first anchored, each starting exactly at the
/// previous one's head, at most 64 deep. Predecessors are closed rounds, and
/// among those, rounds with the same range count once, so an open duplicate
/// never hides a closed one: the earliest anchored one, else the
/// lowest-numbered, so an unanchored duplicate never hides an anchored round,
/// `last` included. Ties keep the lowest round numbers first. Every step
/// counts toward [`WALK_WORK`], the deduplication and each predecessor looked
/// at included, and more refuses ([`EntryError::WalkLimit`]) rather than run
/// unbounded.
pub(crate) fn walks_to<'a>(
    rounds: &'a [Round],
    last: &'a Round,
) -> Result<Vec<Vec<&'a Round>>, EntryError> {
    walks_within(rounds, last, WALK_WORK).map(|(walks, _)| walks)
}

/// [`walks_to`] within `budget` of [`WALK_WORK`]'s steps, and the steps
/// it took: past `budget` it refuses ([`EntryError::WalkLimit`]), so walks
/// searched one after another share one budget.
pub(crate) fn walks_within<'a>(
    rounds: &'a [Round],
    last: &'a Round,
    budget: usize,
) -> Result<(Vec<Vec<&'a Round>>, usize), EntryError> {
    use std::collections::HashMap;
    const DEPTH: usize = 64;
    let mut work = 0usize;
    let mut count = |n: usize| {
        work += n;
        if work > budget {
            Err(EntryError::WalkLimit(WALK_WORK))
        } else {
            Ok(())
        }
    };
    // Which round stands for a range: stored-anchored, then promoted (a
    // promotion never displaces a stored start), then unanchored, then the
    // lowest number.
    let rank = |r: &Round| {
        (
            r.anchored.is_none(),
            r.anchored.as_deref() == Some(PROMOTED),
            r.number,
        )
    };
    let mut by_range: HashMap<(&str, &str), &Round> = HashMap::new();
    for r in rounds.iter().filter(|r| r.closed) {
        count(1)?;
        by_range
            .entry((r.base.as_str(), r.head.as_str()))
            .and_modify(|kept| {
                if rank(r) < rank(kept) {
                    *kept = r;
                }
            })
            .or_insert(r);
    }
    let last = match by_range.get(&(last.base.as_str(), last.head.as_str())) {
        Some(kept) if rank(kept) < rank(last) => *kept,
        _ => last,
    };
    // Predecessors by head, the highest number first, as the stack pops
    // the lowest first.
    let mut by_head: HashMap<&str, Vec<&Round>> = HashMap::new();
    for r in by_range.values() {
        by_head.entry(r.head.as_str()).or_default().push(r);
    }
    for list in by_head.values_mut() {
        list.sort_by_key(|r| std::cmp::Reverse(r.number));
    }
    let mut out: Vec<Vec<&Round>> = Vec::new();
    // Paths are built backwards from `last`.
    let mut stack: Vec<Vec<&Round>> = vec![vec![last]];
    while let Some(path) = stack.pop() {
        count(1)?;
        let first = path[path.len() - 1];
        if first.anchored.is_some() {
            out.push(path.iter().rev().copied().collect());
        }
        if path.len() >= DEPTH {
            continue;
        }
        for r in by_head.get(first.base.as_str()).into_iter().flatten() {
            count(1)?;
            if !path
                .iter()
                .any(|p| p.id == r.id || (p.base == r.base && p.head == r.head))
            {
                let mut next = path.clone();
                next.push(r);
                stack.push(next);
            }
        }
    }
    out.sort_by(|a, b| {
        b.len().cmp(&a.len()).then_with(|| {
            let nums = |w: &Vec<&Round>| w.iter().map(|r| r.number).collect::<Vec<_>>();
            nums(a).cmp(&nums(b))
        })
    });
    Ok((out, work))
}

/// The most partial walks [`walks_to`] builds.
pub(super) const WALK_WORK: usize = 10_000;

/// The work base the verify's walk starts at: the longest walk ending at
/// `round` (the earliest work base); `None` without an anchored walk,
/// never the round's own base.
pub(super) fn walk_base(rounds: &[Round], round: &Round) -> Result<Option<String>, EntryError> {
    Ok(walks_to(rounds, round)?.first().map(|w| w[0].base.clone()))
}

/// What a review round opens as: a code round, which the cap counts; a round
/// on a graph range (a design node's text), which it never counts; or a
/// verify round (`--verify`), which judges only the commits after the newest
/// closed round's head ([`check_verify`]) and which the cap doesn't count
/// either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundKind<'a> {
    Code,
    Graph,
    Verify,
    ScopedVerify(&'a [String]),
}

/// A node's review rounds as the round cap counts them ([`round_count`]):
/// the one answer `entry.round_cap` and the `review.rounds` read give.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundCount {
    /// Code rounds: not abandoned (`abandon --branch`), withdrawn, on a
    /// graph range, or a verify round.
    pub rounds: usize,
    /// Verify rounds, not abandoned or withdrawn: never counted.
    pub verify: usize,
    /// Persons' rulings overriding the cap on the node
    /// ([`overrides_round_cap`]), each `(person, title)` once.
    pub overrides: usize,
    /// The graph's cap ([`Env::round_cap`]).
    pub cap: usize,
}

impl RoundCount {
    /// The code rounds the node takes: its cap, plus one per override.
    pub fn allowed(&self) -> usize {
        self.cap + self.overrides
    }

    /// Whether another code round opens now.
    pub fn opens(&self) -> bool {
        self.rounds < self.allowed()
    }
}

/// The verify refusals' fixed words ([`EntryError::VerifyRefused`]).
pub(super) const VERIFY_NO_CLOSED: &str = "no_closed_round";

pub(super) const VERIFY_OPEN: &str = "latest_round_open";

pub(super) const VERIFY_BASE: &str = "base_not_a_round_base";

pub(super) const VERIFY_HEAD: &str = "head_not_after_newest";

pub const VERIFY_GRAPH: &str = "graph_range";

/// Whether review round `e` is on a graph range: its `graph` mark, or for
/// a round opened before rounds were marked, its head judged now as a new
/// round's is ([`Env::graph_range`]).
fn graph_round(e: &Entry, env: &dyn Env) -> Result<bool, EntryError> {
    Ok(match e.data.get("graph").and_then(Value::as_bool) {
        Some(graph) => graph,
        None => match e.range() {
            Some((_, head)) => env.graph_range(&head)?,
            None => false,
        },
    })
}

/// Whether review round `e` is a verify round ([`check_verify`] accepted
/// it as it opened).
fn verify_round(e: &Entry) -> bool {
    e.data.get("verify").is_some_and(Value::is_object)
}

/// Prefer the reviewer's live assignments at the named head. If more than
/// one round could own the reopen, it must stay within every applicable scope.
pub(super) fn check_reopen_scope(
    tx: &Connection,
    finding: &Entry,
    at: Option<&str>,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<(), EntryError> {
    let node = c.node.unwrap_or(&finding.node);
    for node in [node, &finding.node]
        .into_iter()
        .take(if node.uuid == finding.node.uuid { 1 } else { 2 })
    {
        let entries = load_all(tx, &node.uuid)?;
        let rounds = entries
            .iter()
            .rev()
            .filter(|r| r.kind == Kind::Review && !r.is_abandoned() && !r.is_withdrawn());
        let at_head = |r: &&Entry| {
            at.is_some_and(|at| r.reviewed_range().is_some_and(|(_, head)| head == at))
        };
        let assigned = |r: &&Entry| {
            r.reviewers().iter().any(|actor| {
                actor == c.actor || (actor.starts_with("role:") && env.holds(c.actor, actor))
            })
        };
        let live: Vec<_> = rounds
            .clone()
            .filter(|r| matches!(r.state.as_str(), "requested" | "answered") && assigned(r))
            .collect();
        let candidates = if live.is_empty() {
            let mut historical = rounds.filter(at_head);
            let own: Vec<_> = historical
                .clone()
                .filter(|r| {
                    r.reviewers().iter().any(|actor| actor == c.actor)
                        || r.data
                            .get("completed")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .any(|r| r["by"] == c.actor && r["message"].is_null())
                })
                .collect();
            if own.is_empty() {
                historical.next().into_iter().collect()
            } else {
                own
            }
        } else if live.iter().any(at_head) {
            live.into_iter().filter(at_head).collect()
        } else {
            live
        };
        for round in candidates.into_iter().filter(|r| verify_round(r)) {
            check_round_scope(tx, round, finding)?;
        }
    }
    Ok(())
}

fn check_round_scope(tx: &Connection, round: &Entry, finding: &Entry) -> Result<(), EntryError> {
    let parts;
    let scope: Vec<&str> = if let Some(scope) = ["scope", "findings"]
        .iter()
        .filter_map(|key| round.data.get(*key)?.as_array())
        .find(|scope| !scope.is_empty())
    {
        scope.iter().filter_map(Value::as_str).collect()
    } else if let Some(request) = round.get_str("request") {
        parts = message_parts(tx, request)?;
        parts
            .iter()
            .flat_map(finding_scopes)
            .filter_map(Value::as_array)
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| {
                EntryRef::parse(id)
                    .is_ok_and(|entry| entry.node.is_none() && entry.id.starts_with('F'))
            })
            .collect()
    } else {
        Vec::new()
    };
    if !scope.is_empty()
        && (finding.node.uuid != round.node.uuid || !scope.contains(&finding.id.as_str()))
    {
        return Err(EntryError::ReopenOutOfScope {
            entry: finding.path(),
            round: round.path(),
        });
    }
    Ok(())
}

/// The node's code and verify rounds, lowest number first: its review
/// rounds that `abandon --branch` didn't close, no `review.withdraw`
/// withdrew and that aren't on a graph range.
fn reviewed_rounds<'a>(entries: &'a [Entry], env: &dyn Env) -> Result<Vec<&'a Entry>, EntryError> {
    let mut out = Vec::new();
    for e in entries
        .iter()
        .filter(|e| e.kind == Kind::Review)
        .filter(|e| !e.is_abandoned() && !e.is_withdrawn())
    {
        if !graph_round(e, env)? {
            out.push(e);
        }
    }
    out.sort_by_key(|e| e.id[1..].parse::<u64>().unwrap_or(u64::MAX));
    Ok(out)
}

/// The one rule of the review round cap, over a node's entries: its code
/// rounds ([`reviewed_rounds`] that aren't verify rounds; an expired or
/// unanswered round counts), its verify rounds, which never count, its
/// persons' overrides ([`overrides_round_cap`]) and the graph's cap
/// ([`Env::round_cap`]). [`check_round_cap`] refuses by it, and
/// [`Store::entry_round_count`](crate::store::Store::entry_round_count) reads
/// it.
pub fn round_count(entries: &[Entry], env: &dyn Env) -> Result<RoundCount, EntryError> {
    let reviewed = reviewed_rounds(entries, env)?;
    let verify = reviewed.iter().filter(|e| verify_round(e)).count();
    // One ruling is one override, however it was recorded: a ruling is
    // its acting person and its title on the node, so a decision and an
    // issue, a title-based and a typed one, or the person's own and one
    // recorded for them (`--for`) with the same words count once.
    let rulings: BTreeSet<(&str, &str)> = entries
        .iter()
        .filter(|e| overrides_round_cap(e))
        .filter_map(|e| Some((acting_person(e)?, e.title.as_str())))
        .collect();
    Ok(RoundCount {
        rounds: reviewed.len() - verify,
        verify,
        overrides: rulings.len(),
        cap: env.round_cap()?,
    })
}

/// Refuses a code review round on `node` past its cap
/// (`entry.round_cap`), in the opening transaction, by [`round_count`]. A
/// withdrawal in the same transaction counts first.
pub(super) fn check_round_cap(
    tx: &Connection,
    node: &NodeLink,
    env: &dyn Env,
) -> Result<(), EntryError> {
    let count = round_count(&load_all(tx, &node.uuid)?, env)?;
    if !count.opens() {
        return Err(EntryError::RoundCap {
            node: node.id.clone(),
            rounds: count.rounds,
            overrides: count.overrides,
            cap: count.cap,
        });
    }
    Ok(())
}

/// The `verify` mark a review request asks for, judged in the opening
/// transaction over the node's code and verify rounds ([`reviewed_rounds`]):
/// the node has a closed one, no live round of any kind (graph rounds
/// included) is still open, whichever closed first, the range starts at a
/// closed round's base, and its head descends from the newest closed
/// round's head, past it. Otherwise `entry.verify_refused`, naming the condition. The mark
/// the round keeps: the head it judges the commits after (`after`) and that
/// round (`round`).
pub(super) fn check_verify(
    tx: &Connection,
    node: &NodeLink,
    range: (&str, &str),
    env: &dyn Env,
) -> Result<Value, EntryError> {
    let refuse = |why| EntryError::VerifyRefused {
        node: node.id.clone(),
        why,
    };
    let entries = load_all(tx, &node.uuid)?;
    let rounds = reviewed_rounds(&entries, env)?;
    let closed: Vec<(&Entry, (String, String))> = rounds
        .iter()
        .filter(|e| e.state == "closed")
        .filter_map(|e| Some((*e, e.range()?)))
        .collect();
    let Some((newest, (_, after))) = closed.last() else {
        return Err(refuse(VERIFY_NO_CLOSED));
    };
    // Every live round on the node, of any kind and in any order, is
    // closed: an open round, still under review, comes first. Overlapping
    // lanes close out of order, and a graph round, which `rounds` leaves
    // out, may be older or newer than the newest closed code round.
    if entries
        .iter()
        .filter(|e| e.kind == Kind::Review && !e.is_abandoned() && !e.is_withdrawn())
        .any(|e| e.state != "closed")
    {
        return Err(refuse(VERIFY_OPEN));
    }
    if !closed.iter().any(|(_, (base, _))| base == range.0) {
        return Err(refuse(VERIFY_BASE));
    }
    if after == range.1 || !env.contains(after, range.1)? {
        return Err(refuse(VERIFY_HEAD));
    }
    Ok(json!({"after": after, "round": newest.id}))
}

/// Whether entry `e` is a person's override of the review round cap,
/// which lifts it by one: a decision or issue of the set a ruling counts
/// in ([`counts_as_ruling`]), a person's act ([`acting_person`]; a turn's
/// agent can't act as one), whose typed field says `override: round_cap`
/// ([`Override::RoundCap`]) or whose title names the cap
/// ([`names_round_cap`]).
pub(super) fn overrides_round_cap(e: &Entry) -> bool {
    counts_as_ruling(e)
        && acting_person(e).is_some()
        && (e.data.get("override").and_then(Value::as_str) == Some(Override::RoundCap.as_str())
            // Title matching, accepted for one release (0.7.5) so
            // the overrides recorded by title keep counting; 0.7.6
            // deletes it.
            || names_round_cap(&e.title))
}

/// Whether an entry's title names the review round cap, so a person's
/// decision or issue with it overrides the cap once: `round_cap` (as in
/// `entry.round_cap`) or `round cap`, in any case.
fn names_round_cap(title: &str) -> bool {
    let t = title.to_ascii_lowercase();
    t.contains("round_cap") || t.contains("round cap")
}

/// The person whose act an entry is: its opener when that's a person, or
/// the person a coordinator opened it for (`delegated.for`, with
/// `opened`), whose ruling it records. The one rule every check that
/// counts a person's entry reads ([`check_round_cap`], [`repeated_ruling`]),
/// so a ruling recorded for a person counts where their own would, and
/// nowhere else: a coordinator's own entry, or one a ruling only moved (a
/// residual in place, a requirement's state, an acceptance), is no
/// person's.
pub fn acting_person(e: &Entry) -> Option<&str> {
    if let Some(by) = e.opened_by().filter(|by| is_person(by)) {
        return Some(by);
    }
    // The ruling that opened it is the first a coordinator recorded on it.
    let d = e.data.get("delegated")?.as_array()?.first()?;
    if d.get("opened").and_then(Value::as_bool) != Some(true)
        || d.get("ruling")
            .and_then(Value::as_str)
            .is_none_or(|r| r.trim().is_empty())
    {
        return None;
    }
    d.get("for")
        .and_then(Value::as_str)
        .filter(|p| is_person(p))
}

/// Refuses an op recorded for a person (`for`) unless its actor is the
/// node's coordinator ([`class_on`](super::rules::class_on)), outside any turn: a worker, a
/// reviewer, an unknown actor, a turn's ledger block and a person (who
/// records their own ruling with `--as`) are refused.
pub(super) fn check_delegation(
    c: &Change<'_>,
    env: &dyn Env,
    name: &str,
) -> Result<(), EntryError> {
    if c.class != Class::Coordinator || c.turn.is_some() || env.in_turn(c.actor)? {
        return Err(EntryError::NotAllowed {
            class: c.class,
            op: format!(
                "{name} --for (a person's ruling, recorded only by the node's coordinator)"
            ),
        });
    }
    Ok(())
}

/// One record of `delegated`, the list of person's rulings an entry
/// keeps, oldest first, one per op recorded for a person that wrote it:
/// the op (`op`, a `req`'s with its state), the person (`for`), their
/// words (`ruling`), the coordinator that recorded it (`recorded_by`) and
/// when (`at`), and whether that op opened the entry (`opened`), which
/// alone makes the entry the person's act ([`acting_person`]). A later
/// ruling never replaces an earlier one. None for any other op.
pub(super) fn delegated_record(c: &Change<'_>, opened: bool) -> Option<Value> {
    let op = match &c.op.action {
        Action::Req { state, .. } => format!("req {}", state.as_str()),
        other => other.name().to_string(),
    };
    c.op.delegation.as_ref().map(|d| {
        json!({
            "op": op,
            "for": d.person,
            "ruling": d.ruling,
            "recorded_by": c.actor,
            "at": c.now_ms,
            "opened": opened,
        })
    })
}

/// `extra` with the op's [`delegated_record`], for an entry it opens.
pub(super) fn with_delegation(mut extra: Map<String, Value>, c: &Change<'_>) -> Map<String, Value> {
    if let Some(d) = delegated_record(c, true) {
        extra.insert("delegated".into(), json!([d]));
    }
    extra
}

/// Adds the op's [`delegated_record`] to `e`'s list, before the op's
/// transition of it writes it.
pub(super) fn keep_delegation(e: &mut Entry, c: &Change<'_>, opened: bool) {
    let Some(d) = delegated_record(c, opened) else {
        return;
    };
    match e.data.get_mut("delegated").and_then(Value::as_array_mut) {
        Some(list) => list.push(d),
        None => {
            e.data.insert("delegated".into(), json!([d]));
        }
    }
}

/// Whether an entry is of the set a person's ruling counts in: a decision
/// accepted or since superseded, or an issue in any state. The round cap
/// counts an override in it ([`check_round_cap`]), and a repeated ruling
/// matches only it ([`repeated_ruling`]), so the two never disagree.
fn counts_as_ruling(e: &Entry) -> bool {
    match e.kind {
        Kind::Decision => matches!(e.state.as_str(), "accepted" | "superseded"),
        Kind::Issue => true,
        _ => false,
    }
}

/// The decision or issue on `node` that this op would open again, when
/// it's a person's (their own, or recorded for them): one of `kind` with
/// the same `title`, the same acting person ([`acting_person`]) and
/// `same` true of it, among the entries a ruling counts in
/// ([`counts_as_ruling`], the round cap's set). The op then opens nothing
/// and names it, so recording one ruling twice grants it once. An
/// agent's own entries never match.
pub(super) fn repeated_ruling(
    tx: &Connection,
    node: &NodeLink,
    kind: Kind,
    title: &str,
    same: impl Fn(&Entry) -> bool,
    c: &Change<'_>,
) -> Result<Option<Entry>, EntryError> {
    let person = match &c.op.delegation {
        Some(d) => d.person.as_str(),
        None if c.class == Class::Person && is_person(c.actor) => c.actor,
        None => return Ok(None),
    };
    if !matches!(kind, Kind::Decision | Kind::Issue) {
        return Ok(None);
    }
    Ok(load_all(tx, &node.uuid)?.into_iter().find(|e| {
        e.kind == kind
            && e.title == title
            && counts_as_ruling(e)
            && acting_person(e) == Some(person)
            && same(e)
    }))
}

/// The review round a `review_request` sent with `--node` and `--range` opens
/// inside the caller's transaction: the mail send's, so the
/// request and its round commit together, or
/// [`Store::entry_open_round`](crate::store::Store::entry_open_round)'s.
/// Anchored through [`anchored_in`] in that transaction. The range must
/// already be full lowercase commit ids (resolved through [`Env::commit`]);
/// `None` when the request opened its round before (a retried send).
#[allow(clippy::too_many_arguments)]
pub fn open_round_in(
    tx: &Connection,
    node: &NodeLink,
    title: &str,
    range: (&str, &str),
    reviewers: &[String],
    sender: &str,
    message_id: &str,
    now_ms: u64,
    kind: RoundKind<'_>,
    env: &dyn Env,
) -> Result<Option<RoundOpened>, EntryError> {
    crate::store::check_mail_schema(tx)?;
    open_round_with(
        tx, node, title, range, reviewers, sender, message_id, now_ms, kind, None, env,
    )
}

/// [`open_round_in`]'s work, with the round a withdrawal replaced by this
/// one, if any ([`replace_round_in`](super::withdraw::replace_round_in)).
#[allow(clippy::too_many_arguments)]
pub(super) fn open_round_with(
    tx: &Connection,
    node: &NodeLink,
    title: &str,
    range: (&str, &str),
    reviewers: &[String],
    sender: &str,
    message_id: &str,
    now_ms: u64,
    kind: RoundKind<'_>,
    predecessor: Option<&str>,
    env: &dyn Env,
) -> Result<Option<RoundOpened>, EntryError> {
    let anchored = anchored_in(tx, env, node, range.0, kind == RoundKind::Graph)?;
    let trailers = env.trailers(range.0, range.1)?;
    let Some(changed) = open_review_from_mail_in(
        tx,
        node,
        title,
        range,
        reviewers,
        sender,
        message_id,
        now_ms,
        anchored,
        &trailers.tasks,
        kind,
        predecessor,
        env,
    )?
    else {
        return Ok(None);
    };
    // The findings its range's `Fixes:` lines name for this node are
    // fixed as the round opens, recorded by its sender.
    let op = Op {
        node: None,
        action: Action::Add {
            kind: Kind::Review,
            new: New::default(),
        },
        delegation: None,
    };
    let c = Change {
        op: &op,
        actor: sender,
        class: Class::Other,
        node: Some(node),
        message: Some(message_id),
        turn: None,
        now_ms,
    };
    let fixed = record_trailer_fixes(
        tx,
        node,
        trailers.fixes.get(&node.uuid.to_ascii_lowercase()),
        &c,
        env,
    )?;
    Ok(Some(RoundOpened {
        changed,
        anchored,
        fixed,
    }))
}
