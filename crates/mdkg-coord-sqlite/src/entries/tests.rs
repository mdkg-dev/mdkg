use super::apply::anchored_in;
use super::fixes::{fix_record, record_trailer_fixes};
use super::gate::{
    Filter, Gate, NodeEntries, NodeSet, clean_closed_rounds, decisions_in_force, input_required,
};
use super::op::{Action, Op, op_fields, op_required_fields};
use super::opening::open_review_from_mail_in;
use super::reads::{RequirementStateReader, RoundHead};
use super::rounds::{
    PROMOTED, Round, RoundCount, RoundKind, Starts, WALK_WORK, acting_person, final_round,
    open_round_in, rounds_in, stated_verdict, walks_to, walks_within,
};
use super::rows::{load, load_all};
use super::section::{
    LEDGER_LINE_MAX, LEDGER_SECTION_MAX, node_revision_text, render_ledger_section,
    with_ledger_section, without_ledger_section,
};
use super::settle::{Settle, SettleError, settle_in};
use super::withdraw::{RoundReplaced, WithdrawRound, replace_round_in};
use super::*;
use crate::ledger::NodeLink;
use crate::store::{Store, Upgrade};
use mdkg_format::actor::is_person;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

mod overlap;

const NODE_A: &str = "task-0192f3a4-0000-7000-8000-00000000c104";

#[test]
fn ledger_reads_use_the_settlement_index_and_read_old_stores_without_writing() {
    let dir = Scratch::new("ledger-index");
    let path = dir.0.join("coord.sqlite");
    let mut store = dir.store();
    run(
        &mut store,
        "reviewer",
        Reviewer,
        json!({
            "op": "req", "req": "R1", "state": "met"
        }),
    )
    .expect("requirement");
    // Include an unrelated record that also matches the SQL predicate:
    // the reader must still check the record's kind and node.
    for (kind, id, revision) in [
        ("ledger.settle", NODE_A, "older"),
        ("ledger.settle", NODE_B, "other node"),
        ("fixture.unrelated", NODE_A, "not a settlement"),
        ("ledger.settle", NODE_A, "newer"),
    ] {
        crate::log::append(
            &store.conn,
            "worker",
            kind,
            vec![mdkg_log::record::node_ref(id)],
            json!({"node": id, "revision": revision, "marker": "ledger.settle"})
                .as_object()
                .expect("body")
                .clone(),
        )
        .expect("append");
    }
    let expected = store.ledger_reads().expect("indexed read");
    assert!(expected.has_ledger(&node(NODE_A).uuid));
    assert_eq!(expected.settles(&node(NODE_A).uuid).len(), 2);
    assert_eq!(expected.settles(&node(NODE_A).uuid)[0]["revision"], "newer");
    assert_eq!(expected.settles(&node(NODE_A).uuid)[1]["revision"], "older");
    assert_eq!(expected.settles(&node(NODE_B).uuid).len(), 1);

    // Simulate schema 5 written before the index existed. Keep a writer
    // open so strict read-only access needs no new WAL side files.
    store
        .conn
        .execute_batch("DROP INDEX log_ledger_settles_by_seq;")
        .expect("old schema 5");
    let before = std::fs::read(&path).expect("store bytes");
    let ((), created) = crate::store::without_store_writes(|| {
        let reader = Store::open_read_only(&path)
            .expect("read-only open")
            .expect("store");
        let actual = reader.ledger_reads().expect("unindexed read");
        assert_eq!(actual.ledger, expected.ledger);
        assert_eq!(actual.settles, expected.settles);
        let count: i64 = reader
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name = 'log_ledger_settles_by_seq'",
                [],
                |r| r.get(0),
            )
            .expect("index count");
        assert_eq!(count, 0, "read-only open installs nothing");
    });
    assert!(created.is_empty(), "no side files created: {created:?}");
    assert_eq!(std::fs::read(&path).expect("unchanged bytes"), before);

    for _ in 0..2 {
        let writer = dir.store();
        let actual = writer.ledger_reads().expect("backfilled read");
        assert_eq!(actual.ledger, expected.ledger);
        assert_eq!(actual.settles, expected.settles);
        let indexes: i64 = writer
            .conn
            .query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name = 'log_ledger_settles_by_seq'",
                [],
                |r| r.get(0),
            )
            .expect("one index");
        assert_eq!(indexes, 1, "writable opens install the index once");
        let mut query = writer
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN SELECT record FROM log
                 WHERE instr(record, '\"ledger.settle\"') > 0 ORDER BY seq DESC",
            )
            .expect("query plan");
        let plan: Vec<String> = query
            .query_map([], |r| r.get(3))
            .expect("plan rows")
            .collect::<Result<_, _>>()
            .expect("plan");
        assert!(
            plan.iter()
                .any(|p| p.contains("USING INDEX log_ledger_settles_by_seq")),
            "{plan:?}"
        );
    }
    store
        .verify_log()
        .expect("the index does not alter the log");
}

/// [`op_fields`] lists exactly what [`Op::from_object`] takes: each
/// form of each op parses with every field the table gives it, the
/// forms together use all of them, and any other field an op could
/// be handed is refused, naming it.
#[test]
fn op_fields_lists_exactly_what_each_op_takes() {
    const OPS: &[&str] = &[
        "add",
        "ask",
        "propose",
        "decide",
        "fix",
        "verify",
        "attest",
        "reopen",
        "reject",
        "dispute",
        "residual",
        "outdated",
        "duplicate",
        "answer",
        "close",
        "confirm",
        "withdraw",
        "resolve",
        "move",
        "req",
        "review.receipt",
        "review.finding",
        "review.verdict",
        "review.withdraw",
        "review.complete",
    ];
    let value = |op: &str, k: &str, decision: bool| -> Value {
        match k {
            "entry" | "of" => "F2".into(),
            "successor" => "V2".into(),
            "refs" => json!(["F3"]),
            "supersedes" => json!(["D1"]),
            "req" => "R1".into(),
            "round" => "V1".into(),
            "requirement" => json!(["R1"]),
            "state" => "met".into(),
            "verdict" => "clean".into(),
            "range" => "aaaa..bbbb".into(),
            "anchor" => "src/a.rs:3".into(),
            "blocking" | "supersede" => true.into(),
            "commits" | "paths" => json!(["c1"]),
            "confirm_fix_paths" if op == "review.complete" => json!(["F1:src/a.rs"]),
            "confirm_fix_paths" => json!(["src/a.rs"]),
            "kind" if op == "ask" => "question".into(),
            "kind" if decision => "decision".into(),
            "kind" => "finding".into(),
            "for" => "human:peer".into(),
            "override" => "round_cap".into(),
            _ => "x".into(),
        }
    };
    let forms = |op: &str| -> Vec<(Vec<&'static str>, bool)> {
        let all = op_fields(op).expect("an op").to_vec();
        match op {
            "add" => vec![
                (
                    all.iter().copied().filter(|k| *k != "supersedes").collect(),
                    false,
                ),
                (all, true),
            ],
            "decide" => vec![(vec!["entry"], false), (all[1..].to_vec(), false)],
            "attest" => vec![
                (vec!["entry", "at", "commits"], false),
                (
                    vec!["title", "text", "severity", "anchor", "at", "commits"],
                    false,
                ),
            ],
            "residual" => vec![
                (vec!["entry", "text", "at"], false),
                (vec!["range", "paths", "text", "for", "ruling"], false),
            ],
            _ => vec![(all, false)],
        }
    };
    let object = |op: &str, keys: &[&str], decision: bool| -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("op".into(), op.into());
        for k in keys {
            m.insert((*k).into(), value(op, k, decision));
        }
        m
    };
    let every: BTreeSet<&str> = OPS
        .iter()
        .flat_map(|op| op_fields(op).expect("an op").iter().copied())
        .collect();
    for op in OPS {
        let table: BTreeSet<&str> = op_fields(op).expect("an op").iter().copied().collect();
        let required = op_required_fields(op).expect("an op");
        let mut used = BTreeSet::new();
        for (keys, decision) in forms(op) {
            let m = object(op, &keys, decision);
            Op::from_object(&m).unwrap_or_else(|e| panic!("{op} {keys:?}: {e}"));
            for &key in required {
                let mut missing = m.clone();
                assert!(missing.remove(key).is_some(), "{op} requires {key}");
                assert!(Op::from_object(&missing).is_err(), "{op} without {key}");
                missing.insert(key.into(), Value::Null);
                assert!(Op::from_object(&missing).is_err(), "{op} with null {key}");
            }
            used.extend(keys);
        }
        assert_eq!(used, table, "{op}");
        let (first, decision) = forms(op).remove(0);
        for k in every.difference(&table) {
            let mut m = object(op, &first, decision);
            m.insert((*k).into(), value(op, k, decision));
            match Op::from_object(&m) {
                Err(EntryError::BadOp(field)) => assert_eq!(field, *k, "{op} given {k}"),
                other => panic!("{op} given {k}: {other:?}"),
            }
        }
    }
    assert_eq!(op_fields("bogus"), None);
}

const NODE_B: &str = "bug-0192f3a4-0000-7000-8000-00000000c105";

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mdkg-entries-{name}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("scratch");
        Scratch(dir)
    }

    fn store(&self) -> Store {
        Store::open_with(&self.0.join("coord.sqlite"), 1_000, Upgrade::Allow).expect("store")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// A line of history, c1 ← c2 ← c3, plus a side commit s1 off c1, and
/// `role:review` held by `rev2`.
struct Fake {
    terms: &'static str,
    round_terms: [RequirementKey; 3],
    parents: BTreeMap<&'static str, Option<&'static str>>,
    /// Commit -> the paths it changed.
    paths: BTreeMap<&'static str, Vec<&'static str>>,
    /// (commit, path) -> its tree entry; absent when missing.
    trees: BTreeMap<(&'static str, &'static str), &'static str>,
    /// The main ref's tips, `None` when it doesn't resolve.
    main: Option<Vec<&'static str>>,
    folder: NodeFolder,
    /// Calls of `latest_heads` and of `contains`.
    walks: std::cell::Cell<usize>,
    checks: std::cell::Cell<usize>,
    /// The commits on every `at`'s first-parent line.
    main_line: Vec<&'static str>,
    /// The caller's checkout's HEAD.
    checkout: Checkout,
    /// The last SHA `commit` resolved: the head a [`Checkout::Follows`]
    /// checkout is at.
    resolved: std::cell::RefCell<Option<String>>,
    /// The heads `graph_range` says are on a graph range.
    graph_heads: Vec<&'static str>,
    /// The graph's routing mailboxes.
    routing: Vec<&'static str>,
    /// Merge commit -> its side parent; its first is in `parents`.
    sides: BTreeMap<&'static str, &'static str>,
    /// Merge commit -> its parents after its side: an octopus's.
    octopus: BTreeMap<&'static str, Vec<&'static str>>,
    /// The merges whose remerge isn't clean.
    dirty: Vec<&'static str>,
    /// The graph's review round cap.
    round_cap: usize,
    /// The main ref's reflog tips, newest first, each move starting where
    /// the next older one ended; `None` when it has none.
    main_log: Option<Vec<&'static str>>,
    /// The main ref's reflog moves as they are, `(old, new)` newest first,
    /// over `main_log`.
    main_moves: Option<Vec<(Option<&'static str>, &'static str)>>,
    /// Commits whose ancestry reads fail, as a commit missing from the
    /// object store makes them.
    missing: Vec<&'static str>,
    /// Commits whose `commit_paths` reads fail, as an unreadable legacy
    /// commit makes them.
    unread_commits: BTreeSet<&'static str>,
    unread_verification: Option<(String, String)>,
    /// Commit -> its tree id, where two commits share one; any other
    /// commit's tree is its own.
    tree_ids: BTreeMap<&'static str, &'static str>,
}

/// Where the caller's checkout is.
#[derive(Clone, Copy)]
enum Checkout {
    /// At whatever head the op names (its last resolved SHA), so a
    /// test about something else never trips the head check.
    Follows,
    At(&'static str),
    Unreadable,
}

fn sha(short: &str) -> String {
    format!("{short}{}", "0".repeat(40 - short.len()))
}

impl Fake {
    fn new() -> Self {
        let mut parents = BTreeMap::new();
        parents.insert("c1", None);
        parents.insert("c2", Some("c1"));
        parents.insert("c3", Some("c2"));
        parents.insert("e1", Some("c1"));
        Fake {
            terms: "original",
            round_terms: ["R1", "R2", "R3"].map(requirement),
            parents,
            paths: BTreeMap::new(),
            trees: BTreeMap::new(),
            main: None,
            folder: NodeFolder::Any,
            walks: Default::default(),
            checks: Default::default(),
            main_line: Vec::new(),
            checkout: Checkout::Follows,
            resolved: Default::default(),
            graph_heads: Vec::new(),
            routing: vec!["host"],
            sides: BTreeMap::new(),
            octopus: BTreeMap::new(),
            dirty: Vec::new(),
            round_cap: DEFAULT_ROUND_CAP,
            main_log: None,
            main_moves: None,
            missing: Vec::new(),
            unread_commits: BTreeSet::new(),
            unread_verification: None,
            tree_ids: BTreeMap::new(),
        }
    }

    fn key(&self, c: &str) -> Option<&'static str> {
        self.parents.keys().find(|k| sha(k) == c).copied()
    }

    /// A commit's parents, its first one first.
    fn parents_of(&self, k: &str) -> Vec<&'static str> {
        let mut out: Vec<&'static str> =
            self.parents.get(k).copied().flatten().into_iter().collect();
        out.extend(self.sides.get(k).copied());
        out.extend(self.octopus.get(k).into_iter().flatten().copied());
        out
    }

    /// A commit and every commit in its history, newest first along
    /// each parent in turn.
    fn history(&self, head: &str) -> Vec<&'static str> {
        let mut out = Vec::new();
        let mut todo: Vec<&'static str> = self.key(head).into_iter().collect();
        while let Some(k) = todo.pop() {
            if out.contains(&k) {
                continue;
            }
            out.push(k);
            todo.extend(self.parents_of(k).into_iter().rev());
        }
        out
    }
}

impl Env for Fake {
    fn round_requirements(&self) -> Option<&[RequirementKey]> {
        Some(&self.round_terms)
    }

    fn requirement_digest(
        &self,
        _node: &NodeLink,
        requirement: &str,
    ) -> Result<Option<String>, EntryError> {
        Ok((!self.terms.is_empty()).then(|| format!("{requirement}-{}", self.terms)))
    }

    fn routing_mailboxes(&self) -> Result<Vec<String>, EntryError> {
        Ok(self.routing.iter().map(|m| m.to_string()).collect())
    }
    fn round_cap(&self) -> Result<usize, EntryError> {
        Ok(self.round_cap)
    }
    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        NodeLink::of(handle).map_err(|_| EntryError::NodeNotFound(handle.into()))
    }
    fn commit(&self, s: &str) -> Result<String, EntryError> {
        let hits: Vec<&&str> = self
            .parents
            .keys()
            .filter(|k| sha(k).starts_with(s) && s.len() >= 2)
            .collect();
        match hits.as_slice() {
            [one] => {
                *self.resolved.borrow_mut() = Some(sha(one));
                Ok(sha(one))
            }
            _ => Err(EntryError::UnknownCommit(s.into())),
        }
    }
    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        if self
            .missing
            .iter()
            .any(|m| sha(m) == ancestor || sha(m) == head)
        {
            return Err(EntryError::Git("a commit is missing".into()));
        }
        self.checks.set(self.checks.get() + 1);
        Ok(self.history(head).iter().any(|k| sha(k) == ancestor))
    }
    fn graph_range(&self, head: &str) -> Result<bool, EntryError> {
        Ok(self.graph_heads.iter().any(|h| sha(h) == head))
    }
    fn holds(&self, actor: &str, role: &str) -> bool {
        actor == "rev2" && role == "role:review"
    }
    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        Ok(self
            .main
            .as_ref()
            .map(|t| t.iter().map(|k| sha(k)).collect()))
    }
    fn commit_paths(&self, c: &str) -> Result<(BTreeSet<String>, Option<String>), EntryError> {
        if self.unread_commits.iter().any(|u| sha(u) == c) {
            return Err(EntryError::Git("can't list the changed paths".into()));
        }
        let key = self.parents.keys().find(|k| sha(k) == c).copied();
        let paths = key
            .and_then(|k| self.paths.get(k))
            .map(|p| p.iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();
        let parent = key
            .and_then(|k| self.parents.get(k).copied().flatten())
            .map(sha);
        Ok((paths, parent))
    }
    /// The commits `head` holds and `base` doesn't, newest first,
    /// with their parents: with `first_parent`, only those on its
    /// first-parent line.
    fn range_commits(
        &self,
        base: &str,
        head: &str,
        first_parent: bool,
    ) -> Result<Option<RangeCommits>, EntryError> {
        let held = self.history(base);
        let line: Vec<&'static str> = if first_parent {
            let mut line = Vec::new();
            let mut at = self.key(head);
            while let Some(k) = at {
                line.push(k);
                at = self.parents.get(k).copied().flatten();
            }
            line
        } else {
            self.history(head)
        };
        Ok(Some(
            line.into_iter()
                .take_while(|k| !first_parent || !held.contains(k))
                .filter(|k| !held.contains(k))
                .map(|k| {
                    let parents = self.parents_of(k).into_iter().map(sha).collect();
                    (sha(k), parents)
                })
                .collect(),
        ))
    }
    fn verification_range(
        &self,
        base: &str,
        head: &str,
    ) -> Result<Option<RangeCommits>, EntryError> {
        if self
            .unread_verification
            .as_ref()
            .is_some_and(|(a, b)| a == base && b == head)
        {
            return Ok(None);
        }
        self.range_commits(base, head, true)
    }
    fn verification_contains(
        &self,
        ancestor: &str,
        head: &str,
    ) -> Result<Option<bool>, EntryError> {
        self.contains(ancestor, head).map(Some)
    }
    fn verification_paths(
        &self,
        parent: Option<&str>,
        commit: &str,
    ) -> Result<Option<BTreeSet<String>>, EntryError> {
        match parent {
            Some(p) => self.diff_paths(p, commit).map(Some),
            None => Ok(Some(self.commit_paths(commit)?.0)),
        }
    }
    fn verification_remerge(
        &self,
        commit: &str,
        paths: &[String],
    ) -> Result<Option<bool>, EntryError> {
        self.clean_remerge(commit, paths).map(Some)
    }
    /// Every path a commit one holds and the other doesn't changed.
    fn diff_paths(&self, a: &str, b: &str) -> Result<BTreeSet<String>, EntryError> {
        let (ha, hb) = (self.history(a), self.history(b));
        Ok(ha
            .iter()
            .filter(|k| !hb.contains(k))
            .chain(hb.iter().filter(|k| !ha.contains(k)))
            .flat_map(|k| self.paths.get(k).into_iter().flatten())
            .map(|p| p.to_string())
            .collect())
    }
    fn clean_remerge(&self, merge: &str, _paths: &[String]) -> Result<bool, EntryError> {
        Ok(self.key(merge).is_some_and(|k| !self.dirty.contains(&k)))
    }
    /// The oldest commit on `at`'s first-parent line that holds `f`,
    /// when it's a merge whose first parent doesn't.
    fn entry_merge(
        &self,
        f: &str,
        at: &str,
    ) -> Result<Option<(String, String, String)>, EntryError> {
        let mut found = None;
        let mut k = self.key(at);
        while let Some(c) = k {
            if !self.history(&sha(c)).iter().any(|h| sha(h) == f) {
                break;
            }
            found = Some(c);
            k = self.parents.get(c).copied().flatten();
        }
        Ok(found.and_then(|c| {
            let first = self.parents.get(c).copied().flatten()?;
            // The first other parent that holds `f`, as git_env's does.
            let side = self
                .parents_of(c)
                .into_iter()
                .skip(1)
                .find(|s| self.history(&sha(s)).iter().any(|h| sha(h) == f))?;
            Some((sha(c), sha(first), sha(side)))
        }))
    }
    fn on_first_parent_line(&self, c: &str, _at: &str) -> Result<bool, EntryError> {
        Ok(self.main_line.iter().any(|m| sha(m) == c))
    }
    fn main_reflog(&self) -> Result<Option<ReflogMoves>, EntryError> {
        if let Some(moves) = &self.main_moves {
            return Ok(Some(
                moves.iter().map(|(o, n)| (o.map(sha), sha(n))).collect(),
            ));
        }
        Ok(self.main_log.as_ref().map(|l| {
            (0..l.len())
                .map(|i| (l.get(i + 1).map(|o| sha(o)), sha(l[i])))
                .collect()
        }))
    }
    /// Pairwise over its own map, with no env calls, each call
    /// counted.
    fn latest_heads(&self, heads: &[String], at: &str) -> Result<Vec<String>, EntryError> {
        self.walks.set(self.walks.get() + 1);
        let history =
            |head: &str| -> Vec<String> { self.history(head).into_iter().map(sha).collect() };
        let held: Vec<&String> = {
            let mine = history(at);
            heads.iter().filter(|h| mine.contains(h)).collect()
        };
        Ok(held
            .iter()
            .filter(|h| !held.iter().any(|o| o != *h && history(o).contains(h)))
            .map(|h| (*h).clone())
            .collect())
    }
    fn tree_entry(&self, at: &str, path: &str) -> Result<Option<String>, EntryError> {
        Ok(self
            .trees
            .iter()
            .find(|((c, p), _)| sha(c) == at && *p == path)
            .map(|(_, e)| e.to_string()))
    }
    fn commit_tree(&self, c: &str) -> Result<String, EntryError> {
        let k = self
            .key(c)
            .ok_or_else(|| EntryError::Git("no such commit".into()))?;
        Ok(sha(&format!(
            "f{}",
            self.tree_ids.get(k).copied().unwrap_or(k)
        )))
    }
    fn node_folder(&self, _node: &NodeLink) -> Result<NodeFolder, EntryError> {
        Ok(self.folder.clone())
    }
    fn checkout_head(&self) -> Result<String, EntryError> {
        match self.checkout {
            Checkout::Follows => self.resolved.borrow().clone(),
            Checkout::At(head) => Some(sha(head)),
            Checkout::Unreadable => None,
        }
        .ok_or_else(|| EntryError::Git("no checkout".into()))
    }
}

fn op(json: Value) -> Op {
    match json {
        Value::Object(m) => Op::from_object(&m).expect("op"),
        _ => panic!("not an object"),
    }
}

fn node(id: &str) -> NodeLink {
    NodeLink::of(id).expect("node")
}

pub(super) fn requirement(id: &str) -> RequirementKey {
    RequirementKey {
        id: id.into(),
        digest: format!("{id}-original"),
    }
}

/// Applies `json` on NODE_A as `actor` of `class` at `now`.
fn run(s: &mut Store, actor: &str, class: Class, json: Value) -> Result<Applied, EntryError> {
    let a = node(NODE_A);
    let o = op(json);
    s.entry_apply(
        &Change {
            op: &o,
            actor,
            class,
            node: Some(&a),
            message: None,
            turn: Some("turn-1"),
            now_ms: 5,
        },
        &Fake::new(),
    )
}

fn state(s: &Store, id: &str) -> String {
    s.entry(&node(NODE_A).uuid, id)
        .expect("read")
        .expect("entry")
        .state
}

fn code(r: Result<Applied, EntryError>) -> &'static str {
    r.expect_err("refused").code().expect("a code")
}

use Class::{Coordinator, Other, Person, Reviewer, Worker};

/// A reply's verdict is its first `Verdict: <word>` line, the word one
/// of the brief's four, whatever follows it; anything else states none.
#[test]
fn a_reply_states_its_verdict_on_a_verdict_line() {
    for (text, want) in [
        ("Verdict: clean\n\nNo findings.", Some("clean")),
        ("Verdict: major\nF1: retry never stops", Some("major")),
        ("  Verdict: minor  \n", Some("minor")),
        ("Verdict: blocker", Some("blocker")),
        ("Verdict: clean (ledger step only)", Some("clean")),
        ("Verdict: Major", Some("major")),
        (
            "I read the range.\nVerdict: clean\nVerdict: major",
            Some("clean"),
        ),
        ("Reviewed abc: R1 met.\n", None),
        ("Verdict: cleanish", None),
        ("Verdict: findings", None),
        ("The Verdict: clean line comes first.", None),
        ("verdict: clean", None),
        ("", None),
    ] {
        assert_eq!(stated_verdict(text), want, "{text:?}");
    }
}

/// Opens round V<n> on NODE_A over `base..head`, anchored as a first
/// round, for a verify to lie in.
fn round(s: &mut Store, base: &str, head: &str, request: &str) {
    round_with(s, base, head, request, Some("first"));
}

/// Records `n` person's overrides of the round cap on NODE_A, for a
/// fixture with more than [`DEFAULT_ROUND_CAP`] rounds.
fn allow_rounds(s: &mut Store, n: usize) {
    // Each its own title: one ruling recorded twice grants it once.
    for i in 0..n {
        run(
            s,
            "human:peer",
            Person,
            json!({"op": "decide", "title": format!("override round_cap: fixture {i}")}),
        )
        .expect("override");
    }
}

/// A round on NODE_A recorded with `anchored`.
fn round_with(s: &mut Store, base: &str, head: &str, request: &str, anchored: Option<&str>) {
    let tx = s.conn.transaction().expect("tx");
    open_review_from_mail_in(
        &tx,
        &node(NODE_A),
        "review",
        (&sha(base), &sha(head)),
        &["rev".into()],
        "orchestrator",
        request,
        1,
        anchored,
        &Default::default(),
        RoundKind::Code,
        None,
        &Fake::new(),
    )
    .expect("round");
    tx.commit().expect("commit");
}

/// [`Fake`], plus committed definitions and running turns, as the
/// CLI's environment reads them inside the op's transaction.
struct Classed {
    fake: Fake,
    agents: Vec<AgentFacts>,
    turning: Vec<&'static str>,
    unclassed: bool,
    /// The graph's node folder, as lease keys spell it.
    folder: NodeFolder,
}

fn facts(name: &str, role: &str, reports_to: &str) -> AgentFacts {
    AgentFacts {
        name: name.into(),
        role: Some(role.into()),
        reports_to: Some(reports_to.into()),
    }
}

impl Classed {
    /// `wrk` (worker) and `rev` (reviewer) report to `orch`, a worker
    /// agent itself; `lone` (worker) reports to `boss`.
    fn new() -> Self {
        Classed {
            fake: Fake::new(),
            agents: vec![
                facts("wrk", "worker", "orch"),
                facts("rev", "reviewer", "orch"),
                facts("orch", "worker", "human:peer"),
                facts("lone", "worker", "boss"),
                facts("rev2", "reviewer", "orch"),
            ],
            turning: Vec::new(),
            unclassed: false,
            folder: NodeFolder::Any,
        }
    }
}

impl Env for Classed {
    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        self.fake.node(handle)
    }
    fn commit(&self, s: &str) -> Result<String, EntryError> {
        self.fake.commit(s)
    }
    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        self.fake.contains(ancestor, head)
    }
    fn holds(&self, actor: &str, role: &str) -> bool {
        self.fake.holds(actor, role)
    }
    fn definitions(&self, actor: &str) -> Result<Option<(Class, Vec<String>)>, EntryError> {
        if self.unclassed {
            return Err(EntryError::Unclassed(
                "the graph ref doesn't resolve".into(),
            ));
        }
        if is_person(actor) {
            return Ok(Some((Person, Vec::new())));
        }
        Ok(Some((
            Class::of(actor, &self.agents),
            Class::subordinates(actor, &self.agents),
        )))
    }
    fn in_turn(&self, actor: &str) -> Result<bool, EntryError> {
        Ok(self.turning.contains(&actor))
    }
    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        self.fake.main_tips()
    }
    fn latest_heads(&self, heads: &[String], at: &str) -> Result<Vec<String>, EntryError> {
        self.fake.latest_heads(heads, at)
    }
    fn commit_paths(&self, c: &str) -> Result<(BTreeSet<String>, Option<String>), EntryError> {
        self.fake.commit_paths(c)
    }
    fn tree_entry(&self, at: &str, path: &str) -> Result<Option<String>, EntryError> {
        self.fake.tree_entry(at, path)
    }
    fn node_folder(&self, _node: &NodeLink) -> Result<NodeFolder, EntryError> {
        Ok(self.folder.clone())
    }
    fn routing_mailboxes(&self) -> Result<Vec<String>, EntryError> {
        self.fake.routing_mailboxes()
    }
}

/// Applies `json` on `on` as `actor`, classed by `env` alone (the
/// change's own class is a placeholder), from a ledger block when
/// `turn` is set and through the CLI otherwise.
fn run_classed(
    s: &mut Store,
    env: &Classed,
    on: &str,
    actor: &str,
    turn: Option<&str>,
    json: Value,
) -> Result<Applied, EntryError> {
    let n = node(on);
    let o = op(json);
    s.entry_apply(
        &Change {
            op: &o,
            actor,
            class: Other,
            node: Some(&n),
            message: None,
            turn,
            now_ms: 5,
        },
        env,
    )
}

fn lease_node(s: &mut Store, owner: &str, on: &str, file: &str) -> mdkg_coord::LeaseId {
    match s
        .execute(&mdkg_coord::Command::Claim {
            owner: owner.into(),
            scope: mdkg_coord::Scope::new(file),
            mode: mdkg_coord::Mode::Exclusive,
            now: 0,
            request: None,
            node: Some(on.into()),
            branch: None,
        })
        .expect("claim")
    {
        mdkg_coord::Outcome::Lease { lease } => lease,
        other => panic!("claim: {other:?}"),
    }
}

fn finding(title: &str) -> Value {
    json!({"op": "add", "kind": "finding", "title": title})
}

/// Applies `json` on NODE_A as `actor` of `class` against `env`.
fn run_env(
    s: &mut Store,
    env: &dyn Env,
    actor: &str,
    class: Class,
    json: Value,
) -> Result<Applied, EntryError> {
    let a = node(NODE_A);
    let o = op(json);
    s.entry_apply(
        &Change {
            op: &o,
            actor,
            class,
            node: Some(&a),
            message: None,
            turn: None,
            now_ms: 5,
        },
        env,
    )
}

#[test]
fn a_verify_needs_a_round_another_actor_and_the_fix_in_place() {
    let dir = Scratch::new("verify-rules");
    let mut s = dir.store();
    let mut env = Fake::new();
    // c2 changes src/a.rs; c3 puts it back as c1 had it (a revert).
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.trees
        .insert(("c1", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    env.trees
        .insert(("c3", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    // rev2 is a reviewer here, and records the fix as a person might.
    run_env(
        &mut s,
        &env,
        "fixer",
        Person,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    // No round yet: not covered, a finding added outside a review too.
    let verify = |at: &str| json!({"op": "verify", "entry": "F1", "at": at});
    assert_eq!(
        code(run_env(&mut s, &env, "rev", Reviewer, verify("c2"))),
        "entry.not_covered"
    );
    round(&mut s, "c1", "c3", "m1");
    // The fixer never verifies, whatever its class.
    let e = run_env(&mut s, &env, "fixer", Person, verify("c2")).expect_err("fixer");
    assert_eq!(e.code(), Some("entry.not_allowed"));
    // At c3 the fix is undone: c2's every path reads as c1 had it.
    let e = run_env(&mut s, &env, "rev", Reviewer, verify("c3")).expect_err("absent");
    assert_eq!(e.code(), Some("entry.fix_absent"));
    assert_eq!(e.data()["commit"], sha("c2"));
    // At c2 it's in place, and the verify records its commit set and paths.
    run_env(&mut s, &env, "rev", Reviewer, verify("c2")).expect("verify");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(f.data["verified"]["fix_commits"], json!([sha("c2")]));
    assert_eq!(f.data["verified"]["fix_paths"], json!(["src/a.rs"]));
    assert_eq!(f.data["verified"]["review"], "V1");
    // A verified finding takes a re-verify, recorded as `reverify`.
    run_env(&mut s, &env, "rev2", Reviewer, verify("c2")).expect("reverify");
    let ops: Vec<String> = s
        .entry_history(&node(NODE_A).uuid, "F1")
        .expect("history")
        .into_iter()
        .map(|h| h.op)
        .collect();
    assert_eq!(ops.last().map(String::as_str), Some("reverify"));
    assert_eq!(state(&s, "F1"), "verified");
}

#[test]
fn every_declared_fix_commit_counts_across_reopens() {
    let dir = Scratch::new("fix-commits");
    let mut s = dir.store();
    let env = Fake::new();
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["e1"]}),
    )
    .expect("fix");
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen");
    run_env(
        &mut s,
        &env,
        "w2",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    )
    .expect("fix again");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(
        f.data["fix_commits"],
        json!([sha("c2"), sha("e1"), sha("c3")])
    );
    // Both fixers are fixers: neither verifies.
    for who in ["w", "w2"] {
        let r = run_env(
            &mut s,
            &env,
            who,
            Person,
            json!({"op": "verify", "entry": "F1", "at": "c3"}),
        );
        assert_eq!(code(r), "entry.not_allowed", "{who}");
    }
}

#[test]
fn walks_start_anchored_and_chain_head_to_base() {
    let r = |id: &str, n: u64, base: &str, head: &str, anchored: bool| Round {
        id: id.into(),
        number: n,
        base: sha(base),
        head: sha(head),
        closed: true,
        anchored: anchored.then(|| "main".to_string()),
    };
    // V1 c1..c2 anchored, V2 c2..c3, V3 c1..c2 a duplicate, V4 e1..c3 unanchored.
    let rounds = vec![
        r("V1", 1, "c1", "c2", true),
        r("V2", 2, "c2", "c3", false),
        r("V3", 3, "c1", "c2", true),
        r("V4", 4, "e1", "c3", false),
    ];
    let walks = walks_to(&rounds, &rounds[1]).expect("walks");
    let ids: Vec<Vec<&str>> = walks
        .iter()
        .map(|w| w.iter().map(|r| r.id.as_str()).collect())
        .collect();
    assert_eq!(ids, vec![vec!["V1", "V2"]], "the duplicate counts once");
    assert!(
        walks_to(&rounds, &rounds[3]).expect("walks").is_empty(),
        "an unanchored lone round starts no walk"
    );
}

/// Predecessors are closed before ranges are deduplicated, so an open
/// duplicate never hides a closed one.
#[test]
fn an_open_duplicate_never_hides_a_closed_predecessor() {
    let r = |id: &str, n: u64, base: &str, head: &str, closed: bool| Round {
        id: id.into(),
        number: n,
        base: sha(base),
        head: sha(head),
        closed,
        anchored: Some("first".into()),
    };
    // V1 c1..c2 expired open, V2 its replacement closed, V3 from c2.
    let rounds = vec![
        r("V1", 1, "c1", "c2", false),
        r("V2", 2, "c1", "c2", true),
        r("V3", 3, "c2", "c3", false),
    ];
    let walks = walks_to(&rounds, &rounds[2]).expect("walks");
    let ids: Vec<Vec<&str>> = walks
        .iter()
        .map(|w| w.iter().map(|r| r.id.as_str()).collect())
        .collect();
    assert_eq!(ids[0], vec!["V2", "V3"]);
}

/// An unanchored duplicate never hides an anchored round with the same range,
/// as a predecessor or as the walk's own last round.
#[test]
fn an_unanchored_duplicate_never_hides_an_anchored_round() {
    let r = |id: &str, n: u64, base: &str, head: &str, anchored: Option<&str>| Round {
        id: id.into(),
        number: n,
        base: sha(base),
        head: sha(head),
        closed: true,
        anchored: anchored.map(str::to_string),
    };
    // V1 c1..c2 closed before main held c1; V2, the same range, after
    // main was fetched; V3 c2..c3; V4, V2 again, unanchored.
    let rounds = vec![
        r("V1", 1, "c1", "c2", None),
        r("V2", 2, "c1", "c2", Some("main")),
        r("V3", 3, "c2", "c3", None),
        r("V4", 4, "c1", "c2", None),
    ];
    let ids = |last: &Round| -> Vec<Vec<String>> {
        walks_to(&rounds, last)
            .expect("walks")
            .iter()
            .map(|w| w.iter().map(|r| r.id.clone()).collect())
            .collect()
    };
    assert_eq!(ids(&rounds[2]), vec![vec!["V2", "V3"]]);
    assert_eq!(ids(&rounds[0]), vec![vec!["V2"]]);
    assert_eq!(ids(&rounds[3]), vec![vec!["V2"]]);
}

/// Branching and rejoining rounds refuse past a bound rather than enumerate
/// every walk.
#[test]
fn walks_past_the_bound_refuse() {
    let mut rounds = Vec::new();
    let c = |i: usize, side: &str| format!("{side}{i:038}");
    for i in 0..20 {
        for (n, side) in ["m", "n"].iter().enumerate() {
            let number = (i * 4 + n * 2) as u64;
            rounds.push(Round {
                id: format!("V{number}"),
                number,
                base: c(i, "k"),
                head: c(i, side),
                closed: true,
                anchored: (i == 0).then(|| "first".to_string()),
            });
            rounds.push(Round {
                id: format!("V{}", number + 1),
                number: number + 1,
                base: c(i, side),
                head: c(i + 1, "k"),
                closed: true,
                anchored: None,
            });
        }
    }
    let last = rounds.last().expect("last").clone();
    let e = walks_to(&rounds, &last).expect_err("bounded");
    assert_eq!(e.code(), Some("entry.not_covered"));
}

/// A graph range never anchors on main, even when main holds its base.
#[test]
fn a_graph_range_never_anchors_on_main() {
    let dir = Scratch::new("graph-anchor");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.main = Some(vec!["c3"]);
    let a = node(NODE_A);
    let at = |s: &mut Store, base: &str| {
        let tx = s.conn.transaction().expect("tx");
        anchored_in(&tx, &env, &a, &sha(base), true).expect("anchored")
    };
    assert_eq!(at(&mut s, "c2"), Some("first"));
    round(&mut s, "c2", "c3", "m1");
    // c1 is on main, but this graph node's work base is c2.
    assert_eq!(at(&mut s, "c1"), None);
    assert_eq!(at(&mut s, "c2"), Some("first"));
}

/// Verify needs an anchored walk; it never falls back to a round's own base,
/// and picks a later round with a walk over an earlier one without.
#[test]
fn a_verify_needs_an_anchored_walk() {
    let dir = Scratch::new("verify-walk");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c3", vec!["src/a.rs"]);
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("c3", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    )
    .expect("fix");
    let verify = json!({"op": "verify", "entry": "F1", "at": "c3"});
    // V1 c2..c3 holds the fix but starts no walk.
    round_with(&mut s, "c2", "c3", "m1", None);
    assert_eq!(
        code(run_env(&mut s, &env, "rev", Reviewer, verify.clone())),
        "entry.not_covered"
    );
    // V2 c1..c3 is anchored: the verify takes it, not V1.
    round(&mut s, "c1", "c3", "m2");
    run_env(&mut s, &env, "rev", Reviewer, verify).expect("verify");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(f.data["verified"]["review"], "V2");
}

/// On a reopened finding a fixer may replace its declared commits
/// (`supersede`); they drop out of the checks.
#[test]
fn a_fixer_supersedes_its_declared_commits_on_a_reopened_finding() {
    let dir = Scratch::new("supersede");
    let mut s = dir.store();
    let mut env = Fake::new();
    // c2's fix is reverted by c3; the new fix is e1, elsewhere.
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("e1", vec!["src/b.rs"]);
    env.trees
        .insert(("c1", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    env.trees
        .insert(("c3", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("e1", "src/b.rs"), "100644 blob ccc\tsrc/b.rs");
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    let fix = |sha: &str, supersede: bool| json!({"op": "fix", "entry": "F1", "sha": sha, "supersede": supersede});
    // Not on an open finding.
    assert_eq!(
        code(run_env(&mut s, &env, "w", Worker, fix("c2", true))),
        "entry.bad_transition"
    );
    run_env(&mut s, &env, "w", Worker, fix("c2", false)).expect("fix");
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen");
    // Only a fixer supersedes.
    assert_eq!(
        code(run_env(&mut s, &env, "w2", Worker, fix("e1", true))),
        "entry.not_allowed"
    );
    run_env(&mut s, &env, "w", Worker, fix("e1", true)).expect("supersede");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(f.data["fix_commits"], json!([sha("e1")]));
    assert_eq!(f.data["superseded_commits"], json!([sha("c2")]));
    let ops: Vec<String> = s
        .entry_history(&node(NODE_A).uuid, "F1")
        .expect("history")
        .into_iter()
        .map(|h| h.op)
        .collect();
    assert_eq!(ops.last().map(String::as_str), Some("supersede"));
    // c2, reverted at c3, no longer refuses the verify. e1 is a round
    // of its own: c1..e1.
    round(&mut s, "c1", "e1", "m2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "e1"}),
    )
    .expect("verify");
}

/// F2 and F3 verified at c3, on a branch a rewrite dropped, and F1 verified
/// at the rebuilt head e2 while still declaring the dropped c2. The reviewer
/// the latest round names, who never fixed them, reopens each at that round's
/// head e2 with a reason; a fixer supersedes the fix with e1, and a non-fixer
/// verifies it there, with the old head c3 pruned; the gate then passes.
#[test]
fn a_verified_finding_whose_fix_a_rewrite_dropped_reopens_and_reverifies() {
    let dir = Scratch::new("rewrite-reopen");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("e2", Some("e1"));
    let go = |s: &mut Store, actor: &str, class: Class, json: Value| {
        run_env(s, &env, actor, class, json)
    };
    let complete = |s: &mut Store, round: &str, range: &str| {
        go(
            s,
            "rev",
            Reviewer,
            json!({"op": "review.complete", "round": round, "range": range, "verdict": "clean"}),
        )
        .expect("complete");
    };
    let verify = |id: &str, at: &str| json!({"op": "verify", "entry": id, "at": at});
    let reopen = |id: &str, at: &str, text: Option<&str>| {
        let mut op = json!({"op": "reopen", "entry": id, "at": at});
        if let Some(text) = text {
            op["text"] = text.into();
        }
        op
    };
    let why = Some("c2 dropped by the rewrite");
    let supersede = |id: &str| json!({"op": "fix", "entry": id, "sha": "e1", "supersede": true});
    for t in ["one", "two", "three"] {
        go(&mut s, "rev", Reviewer, finding(t)).expect("add");
    }
    for (id, at) in [("F1", "c2"), ("F2", "c2"), ("F3", "c3")] {
        go(
            &mut s,
            "w",
            Worker,
            json!({"op": "fix", "entry": id, "sha": at}),
        )
        .expect("fix");
    }
    round(&mut s, "c1", "c3", "m1");
    go(&mut s, "rev", Reviewer, reopen("F1", "c3", None)).expect("reopen F1");
    for id in ["F2", "F3"] {
        go(&mut s, "rev", Reviewer, verify(id, "c3")).expect("verify");
    }
    complete(&mut s, "V1", "c1..c3");
    // The rebuilt branch: F1 fixed again at e1 by another worker; V2
    // reads e1, and V3, the latest, its head e2, where F1 is verified
    // though it still declares c2.
    go(
        &mut s,
        "g",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "e1"}),
    )
    .expect("fix F1");
    round(&mut s, "c1", "e1", "m2");
    complete(&mut s, "V2", "c1..e1");
    allow_rounds(&mut s, 1);
    round(&mut s, "c1", "e2", "m3");
    go(&mut s, "rev", Reviewer, verify("F1", "e2")).expect("verify F1");
    complete(&mut s, "V3", "c1..e2");
    let gate = |s: &Store, env: &Fake| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha("e2"), env)
            .expect("gate")
    };
    let g = gate(&s, &env);
    let off = g
        .failures
        .iter()
        .find(|f| f.reason == "not_contained")
        .expect("not_contained");
    assert_eq!(off.items, vec!["F2".to_string(), "F3".to_string()]);
    for path in ["entry verify", "entry reopen", "--supersede"] {
        assert!(off.hint.contains(path), "{path}: {}", off.hint);
    }
    // Refused: by a fixer, a coordinator, a person, or a reviewer the
    // latest round doesn't name; with no reason; at an older round's
    // head that lacks the fix too (e1); at a head holding every fix
    // commit.
    for (who, class) in [
        ("w", Worker),
        ("orchestrator", Coordinator),
        ("human:peer", Person),
        ("rev2", Reviewer),
    ] {
        assert_eq!(
            code(go(&mut s, who, class, reopen("F2", "e2", why))),
            "entry.not_allowed",
            "{who}"
        );
    }
    assert_eq!(
        code(go(&mut s, "rev", Reviewer, reopen("F2", "e2", None))),
        "entry.bad_op"
    );
    assert_eq!(
        code(go(&mut s, "rev", Reviewer, reopen("F2", "e1", why))),
        "entry.bad_op"
    );
    assert_eq!(
        code(go(&mut s, "rev", Reviewer, reopen("F2", "c3", why))),
        "entry.bad_transition"
    );
    for id in ["F1", "F2", "F3"] {
        go(&mut s, "rev", Reviewer, reopen(id, "e2", why)).expect("reopen");
        let f = s.entry(&node(NODE_A).uuid, id).expect("r").expect("entry");
        assert_eq!(f.state, "reopened", "{id}");
        assert!(f.data.get("verified").is_none(), "{id}");
    }
    // F1's fixers are w and g; only one of them supersedes.
    assert_eq!(
        code(go(&mut s, "rev2", Reviewer, supersede("F2"))),
        "entry.not_allowed"
    );
    go(&mut s, "w", Worker, supersede("F2")).expect("supersede F2");
    go(&mut s, "w", Worker, supersede("F3")).expect("supersede F3");
    go(&mut s, "g", Worker, supersede("F1")).expect("supersede F1");
    let f2 = s.entry(&node(NODE_A).uuid, "F2").expect("r").expect("F2");
    assert_eq!(f2.data["superseded_commits"], json!([sha("c2")]));
    // The old head c3 pruned: V1 covers nothing, and never refuses the verify
    // V2 and V3 cover.
    let mut pruned = Fake::new();
    pruned.parents.insert("e2", Some("e1"));
    pruned.parents.remove("c3");
    pruned.missing.push("c3");
    // The fixer never verifies, whatever its class; another reviewer does.
    assert_eq!(
        code(run_env(&mut s, &pruned, "w", Person, verify("F2", "e2"))),
        "entry.not_allowed"
    );
    for id in ["F1", "F2", "F3"] {
        run_env(&mut s, &pruned, "rev2", Reviewer, verify(id, "e2")).expect("verify at e2");
        assert_eq!(state(&s, id), "verified");
    }
    // No finding fails the gate any more, with c3 still pruned (review
    // 2's F5): the fixture has no main ref, so the landing check alone
    // stands, naming no entry.
    let g = gate(&s, &pruned);
    assert!(
        g.failures.iter().all(|f| f.items.is_empty()),
        "{:?}",
        g.failures
    );
}

/// A finding fixed before `fixers` and `fix_commits` were recorded carries
/// them forward; its fixer never verifies.
#[test]
fn a_legacy_fix_carries_its_fixer_and_commit_forward() {
    let dir = Scratch::new("legacy-fix");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    s.conn
        .execute(
            "UPDATE entries SET data = json_remove(data, '$.fixers', '$.fix_commits')",
            [],
        )
        .expect("legacy");
    round(&mut s, "c1", "c3", "m1");
    let verify = |at: &str| json!({"op": "verify", "entry": "F1", "at": at});
    assert_eq!(
        code(run_env(&mut s, &env, "w", Person, verify("c2"))),
        "entry.not_allowed"
    );
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen");
    run_env(
        &mut s,
        &env,
        "w2",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    )
    .expect("fix again");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(f.data["fix_commits"], json!([sha("c2"), sha("c3")]));
    assert_eq!(f.data["fixers"], json!(["w", "w2"]));
}

/// A legacy finding fixed twice, by two actors, carries both fixers and every
/// commit forward from its history, not only its last fix.
#[test]
fn a_legacy_finding_carries_every_earlier_fix_forward() {
    let dir = Scratch::new("legacy-fixes");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "alice",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["c1"]}),
    )
    .expect("alice's fix");
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen");
    run_env(
        &mut s,
        &env,
        "bob",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    )
    .expect("bob's fix");
    s.conn
        .execute(
            "UPDATE entries SET data = json_remove(data, '$.fixers', '$.fix_commits')",
            [],
        )
        .expect("legacy");
    let verify = json!({"op": "verify", "entry": "F1", "at": "c3"});
    for fixer in ["alice", "bob"] {
        assert_eq!(
            code(run_env(&mut s, &env, fixer, Person, verify.clone())),
            "entry.not_allowed",
            "{fixer}"
        );
    }
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    let (declared, fixers) = fix_record(&s.conn, &f).expect("record");
    assert_eq!(declared, vec![sha("c2"), sha("c1"), sha("c3")]);
    assert_eq!(fixers, vec!["alice", "bob"]);
    // A partly migrated record (an earlier build filled the fields
    // from the last fix only) is reconciled with its history too.
    s.conn
        .execute(
            &format!(
                "UPDATE entries SET data = json_set(data, '$.fixers', json('[\"bob\"]'),
                     '$.fix_commits', json('[\"{}\"]'))",
                sha("c3")
            ),
            [],
        )
        .expect("partial");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    let (declared, fixers) = fix_record(&s.conn, &f).expect("record");
    assert_eq!(declared, vec![sha("c3"), sha("c2"), sha("c1")]);
    assert_eq!(fixers, vec!["bob", "alice"]);
    assert_eq!(
        code(run_env(&mut s, &env, "alice", Person, verify.clone())),
        "entry.not_allowed"
    );
}

/// A repeat with no severity is the default, `major`, and raises a minor
/// finding.
#[test]
fn a_repeat_without_a_severity_raises_a_minor_to_major() {
    let dir = Scratch::new("second-default");
    let mut s = dir.store();
    let env = Fake::new();
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "nit", "severity": "minor"}),
    )
    .expect("add");
    run_env(&mut s, &env, "rev2", Reviewer, finding("nit")).expect("second");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(f.severity.as_deref(), Some("major"));
}

#[test]
fn a_round_anchors_on_main_when_it_resolves_and_else_on_the_first_round() {
    let dir = Scratch::new("anchored");
    let mut s = dir.store();
    let mut env = Fake::new();
    let a = node(NODE_A);
    let at = |s: &mut Store, env: &Fake, base: &str, graph: bool| {
        let tx = s.conn.transaction().expect("tx");
        anchored_in(&tx, env, &a, &sha(base), graph).expect("anchored")
    };
    // Without a main ref: the node's first round anchors at its base.
    assert_eq!(at(&mut s, &env, "c2", false), Some("first"));
    round(&mut s, "c2", "c3", "m1");
    // That round never closes (its request may expire): its base stays
    // the work base, so a replacement round from it anchors too, and a
    // round from another base never re-anchors.
    assert_eq!(at(&mut s, &env, "c2", false), Some("first"));
    assert_eq!(at(&mut s, &env, "c1", false), None);
    assert_eq!(at(&mut s, &env, "c3", false), None);
    // With a main ref, only a base it holds anchors for a code round.
    env.main = Some(vec!["c2"]);
    assert_eq!(at(&mut s, &env, "c1", false), Some("main"));
    assert_eq!(at(&mut s, &env, "e1", false), None);
    let dir2 = Scratch::new("anchored-fresh");
    let mut fresh = dir2.store();
    assert_eq!(
        at(&mut fresh, &env, "e1", false),
        None,
        "a fresh code node with main gets no first"
    );
    // A graph range's first round anchors even when main resolves.
    assert_eq!(at(&mut fresh, &env, "e1", true), Some("first"));
}

#[test]
fn class_refusal_context_tracks_leases_only_in_the_nodes_graph() {
    let dir = Scratch::new("class-refusal-context");
    let mut s = dir.store();
    let mut env = Classed::new();
    env.folder = NodeFolder::In(".mdkg".into());
    let refusal = |s: &mut Store, env: &Classed| {
        let e = run_classed(s, env, NODE_A, "outsider", None, finding("refused"))
            .expect_err("other cannot add a finding");
        assert_eq!(e.code(), Some("entry.not_allowed"));
        e.data()
    };
    lease_node(
        &mut s,
        "lone",
        &format!("b/.mdkg#{NODE_A}"),
        "b/.mdkg/work/a.md",
    );
    let empty = json!({
        "class": "other", "op": "add", "node": NODE_A,
        "live_holder": null, "most_recent_worker": null,
    });
    assert_eq!(refusal(&mut s, &env), empty);
    let lease = lease_node(&mut s, "wrk", &format!(".mdkg#{NODE_A}"), ".mdkg/work/a.md");
    assert_eq!(
        refusal(&mut s, &env),
        json!({
            "class": "other", "op": "add", "node": NODE_A,
            "live_holder": "wrk", "most_recent_worker": "wrk",
        })
    );
    // An expired lease remains history, never a live holder.
    let on = node(NODE_A);
    let op = op(finding("expired"));
    let e = s
        .entry_apply(
            &Change {
                op: &op,
                actor: "outsider",
                class: Other,
                node: Some(&on),
                message: None,
                turn: None,
                now_ms: u64::MAX - 1,
            },
            &env,
        )
        .expect_err("expired lease grants no class");
    assert_eq!(e.data()["live_holder"], Value::Null);
    assert_eq!(e.data()["most_recent_worker"], "wrk");
    s.execute(&mdkg_coord::Command::Release {
        owner: "wrk".into(),
        lease,
        now: 6,
    })
    .expect("release");
    let after = refusal(&mut s, &env);
    assert_eq!(after["live_holder"], Value::Null);
    assert_eq!(after["most_recent_worker"], "wrk");
    env.folder = NodeFolder::Nowhere;
    assert_eq!(refusal(&mut s, &env), empty);
    assert!(s.entry(&on.uuid, "F1").expect("entry").is_none());
}

#[test]
fn class_refusal_context_uses_the_ops_node_instead_of_the_implied_node() {
    let dir = Scratch::new("class-refusal-target");
    let mut s = dir.store();
    let env = Classed::new();
    lease_node(&mut s, "wrk", NODE_A, ".mdkg/work/a.md");
    lease_node(&mut s, "lone", NODE_B, ".mdkg/work/b.md");
    let e = run_classed(
        &mut s,
        &env,
        NODE_A,
        "outsider",
        None,
        json!({
            "op": "add", "node": NODE_B, "kind": "finding", "title": "refused",
        }),
    )
    .expect_err("other cannot add a finding");
    assert_eq!(
        e.data(),
        json!({
            "class": "other", "op": "add", "node": NODE_B,
            "live_holder": "lone", "most_recent_worker": "lone",
        })
    );
}

#[test]
fn a_coordinator_is_judged_per_node_from_the_leases_the_op_reads() {
    let dir = Scratch::new("coordinator");
    let mut s = dir.store();
    let env = Classed::new();
    // No agent ever leased NODE_A: no worker, so no coordinator, and
    // orch is the worker its own definition says.
    let r = run_classed(&mut s, &env, NODE_A, "orch", None, finding("unleased"));
    assert_eq!(code(r), "entry.not_allowed");
    // Once wrk, which reports to orch, holds the node, orch coordinates.
    let lease = lease_node(&mut s, "wrk", NODE_A, ".mdkg/work/a.md");
    run_classed(&mut s, &env, NODE_A, "orch", None, finding("leased")).expect("coordinator");
    // It stays wrk's node after the lease ends: its most recent worker.
    s.execute(&mdkg_coord::Command::Release {
        owner: "wrk".into(),
        lease,
        now: 1,
    })
    .expect("release");
    run_classed(&mut s, &env, NODE_A, "orch", None, finding("released")).expect("still");
    // A node whose worker reports to someone else gives orch nothing.
    lease_node(&mut s, "lone", NODE_B, ".mdkg/work/b.md");
    let r = run_classed(&mut s, &env, NODE_B, "orch", None, finding("not mine"));
    assert_eq!(code(r), "entry.not_allowed");
    // Nor does its own work: orch holding NODE_A makes it the worker.
    lease_node(&mut s, "orch", NODE_A, ".mdkg/work/a.md");
    let r = run_classed(&mut s, &env, NODE_A, "orch", None, finding("own work"));
    assert_eq!(code(r), "entry.not_allowed");
    // A reviewer stays a reviewer wherever it is: its own definition.
    run_classed(&mut s, &env, NODE_B, "rev", None, finding("by rev")).expect("reviewer");
}

/// A lease on the same node id in another graph sharing the coordinator makes
/// no one a coordinator.
#[test]
fn a_lease_in_another_graph_grants_no_coordinator() {
    let dir = Scratch::new("coordinator-graphs");
    let mut s = dir.store();
    let mut env = Classed::new();
    env.folder = NodeFolder::In(".mdkg".into());
    lease_node(
        &mut s,
        "wrk",
        &format!("b/.mdkg#{NODE_A}"),
        "b/.mdkg/work/a.md",
    );
    let r = run_classed(&mut s, &env, NODE_A, "orch", None, finding("other graph"));
    assert_eq!(code(r), "entry.not_allowed");
    lease_node(&mut s, "wrk", &format!(".mdkg#{NODE_A}"), ".mdkg/work/a.md");
    run_classed(&mut s, &env, NODE_A, "orch", None, finding("this graph")).expect("coordinator");
    // A node the graph ref doesn't hold has no worker by any lease.
    env.folder = NodeFolder::Nowhere;
    let r = run_classed(&mut s, &env, NODE_A, "orch", None, finding("off the ref"));
    assert_eq!(code(r), "entry.not_allowed");
}

/// A lease of the actor's own on the node, keyed in another folder than the
/// one the gate reads (a checkout that moved the file, a workspace list
/// changed since the claim), never leaves it a coordinator on its own work,
/// live or as the most recent holder; a later lease by its subordinate makes
/// it one again.
#[test]
fn its_own_lease_keyed_elsewhere_still_makes_the_node_its_own_work() {
    let dir = Scratch::new("coordinator-split");
    let mut s = dir.store();
    let mut env = Classed::new();
    env.folder = NodeFolder::In(".mdkg".into());
    let old = lease_node(&mut s, "wrk", &format!(".mdkg#{NODE_A}"), ".mdkg/work/a.md");
    s.execute(&mdkg_coord::Command::Release {
        owner: "wrk".into(),
        lease: old,
        now: 1,
    })
    .expect("release");
    let own = lease_node(
        &mut s,
        "orch",
        &format!(".mdkg/work/nested#{NODE_A}"),
        ".mdkg/work/nested/a.md",
    );
    let r = run_classed(
        &mut s,
        &env,
        NODE_A,
        "orch",
        None,
        finding("held elsewhere"),
    );
    assert_eq!(code(r), "entry.not_allowed");
    s.execute(&mdkg_coord::Command::Release {
        owner: "orch".into(),
        lease: own,
        now: 1,
    })
    .expect("release");
    let r = run_classed(&mut s, &env, NODE_A, "orch", None, finding("most recent"));
    assert_eq!(code(r), "entry.not_allowed");
    lease_node(&mut s, "wrk", &format!(".mdkg#{NODE_A}"), ".mdkg/work/a.md");
    run_classed(&mut s, &env, NODE_A, "orch", None, finding("wrk's again")).expect("coordinator");
}

#[test]
fn inside_a_turn_a_coordinator_acts_only_through_its_ledger_block() {
    let dir = Scratch::new("coord-turn");
    let mut s = dir.store();
    let mut env = Classed::new();
    lease_node(&mut s, "wrk", NODE_A, ".mdkg/work/a.md");
    env.turning.push("orch");
    let r = run_classed(&mut s, &env, NODE_A, "orch", None, finding("from the CLI"));
    assert_eq!(code(r), "entry.not_allowed");
    run_classed(
        &mut s,
        &env,
        NODE_A,
        "orch",
        Some("turn-9"),
        finding("from a block"),
    )
    .expect("a ledger block coordinates");
}

#[test]
fn a_person_op_is_refused_inside_a_turn_and_accepted_outside() {
    let dir = Scratch::new("person-turn");
    let mut s = dir.store();
    let mut env = Classed::new();
    run_classed(&mut s, &env, NODE_A, "human:peer", None, finding("outside"))
        .expect("a person outside a turn");
    env.turning.push("human:peer");
    let r = run_classed(&mut s, &env, NODE_A, "human:peer", None, finding("inside"));
    let e = r.expect_err("refused");
    assert_eq!(e.code(), Some("entry.not_allowed"));
    assert_eq!(e.data()["class"], "person");
}

/// Only the exact lowercase `human:` with a well-formed name is a
/// person in the store too: `human:Ana` reaching an op without the
/// CLI's check is classed by its definition, here none, so `other`.
#[test]
fn a_misspelled_human_is_no_person_in_a_store_op() {
    assert_eq!(Class::of("human:Ana", &[]), Other);
    assert_eq!(Class::of("HUMAN:peer", &[]), Other);
    assert_eq!(Class::of("human:", &[]), Other);
    assert_eq!(Class::of("human:a,b", &[]), Other);
    assert_eq!(Class::of("human:peer", &[]), Person);
    let dir = Scratch::new("person-spelling");
    let mut s = dir.store();
    let env = Classed::new();
    for actor in ["human:Ana", "HUMAN:peer", "Human:peer"] {
        let e = run_classed(&mut s, &env, NODE_A, actor, None, finding("misspelled"))
            .expect_err("not a person");
        assert_eq!(e.code(), Some("entry.not_allowed"), "{actor}");
        assert_eq!(e.data()["class"], "other", "{actor}");
    }
    run_classed(
        &mut s,
        &env,
        NODE_A,
        "human:peer",
        None,
        finding("a person"),
    )
    .expect("a person adds a finding");
}

#[test]
fn an_unjudgeable_class_refuses_every_op() {
    let dir = Scratch::new("unclassed");
    let mut s = dir.store();
    let mut env = Classed::new();
    env.unclassed = true;
    for actor in ["rev", "wrk"] {
        let r = run_classed(&mut s, &env, NODE_A, actor, None, finding("refused"));
        assert_eq!(code(r), "entry.not_allowed", "{actor}");
    }
    assert!(
        s.entries(&node(NODE_A).uuid, &Filter::default())
            .expect("read")
            .is_empty()
    );
}

#[test]
fn a_finding_runs_open_fixed_verified_and_then_takes_nothing() {
    let dir = Scratch::new("finding");
    let mut s = dir.store();
    round(&mut s, "c1", "c3", "m-round");
    let added = run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "leaks a lease", "anchor": "src/a.rs:3"}),
    )
    .expect("add");
    assert_eq!(added.changed[0].id, "F1");
    assert_eq!(state(&s, "F1"), "open");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(f.severity.as_deref(), Some(DEFAULT_SEVERITY));
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c3"}),
    )
    .expect("verify");
    assert_eq!(state(&s, "F1"), "verified");
    for o in [
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
        json!({"op": "outdated", "entry": "F1"}),
    ] {
        assert_eq!(
            code(run(&mut s, "rev", Reviewer, o)),
            "entry.bad_transition"
        );
    }
    assert_eq!(
        code(run(
            &mut s,
            "orchestrator",
            Coordinator,
            json!({"op": "outdated", "entry": "F1", "text": "superseded draft"}),
        )),
        "entry.bad_transition"
    );
    assert_eq!(state(&s, "F1"), "verified");
    assert_eq!(
        code(run(
            &mut s,
            "h",
            Person,
            // A residual on a verified finding is bound to a head, so
            // it needs `at`.
            json!({"op": "residual", "entry": "F1", "text": "x"})
        )),
        "entry.bad_op"
    );
    // Ids are per node and kind, and never reused.
    let second = run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "another"}),
    )
    .expect("F2");
    assert_eq!(second.changed[0].id, "F2");
    let on_b = run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "issue", "title": "b", "node": NODE_B}),
    )
    .expect("I1");
    assert_eq!(on_b.changed[0].path(), format!("{NODE_B}#I1"));
    s.verify_log().expect("the chain holds");
}

/// One read lists several nodes or every node: named nodes in the
/// order given (each once, even with nothing matching), every node by
/// id with empty ones left out, the filter applied per node.
#[test]
fn entry_lists_read_several_nodes_or_every_node_at_once() {
    let dir = Scratch::new("lists");
    let mut s = dir.store();
    for op in [
        json!({"op": "add", "kind": "finding", "severity": "major", "title": "a"}),
        json!({"op": "add", "kind": "issue", "title": "b", "node": NODE_B}),
    ] {
        run(&mut s, "orchestrator", Coordinator, op).expect("add");
    }
    let ids = |lists: &[NodeEntries]| -> Vec<(String, Vec<String>)> {
        lists
            .iter()
            .map(|n| {
                (
                    n.node.id.clone(),
                    n.entries.iter().map(|e| e.id.clone()).collect(),
                )
            })
            .collect()
    };
    let graph = [node(NODE_A), node(NODE_B)];
    let all = s
        .entry_lists(NodeSet::Of(&graph), &Filter::default())
        .expect("all");
    // By node id: bug-... before task-....
    assert_eq!(
        ids(&all),
        [
            (NODE_B.to_string(), vec!["I1".to_string()]),
            (NODE_A.to_string(), vec!["F1".to_string()]),
        ]
    );
    let findings = Filter {
        kind: Some(Kind::Finding),
        ..Filter::default()
    };
    let only = s
        .entry_lists(NodeSet::Of(&graph), &findings)
        .expect("findings");
    assert_eq!(ids(&only), [(NODE_A.to_string(), vec!["F1".to_string()])]);
    // A node not given is left out (another graph's, or one removed),
    // and each is tagged as given: here NODE_A's uuid under a new type,
    // as after a retype, while its entry still names the old id.
    let retyped = NodeLink::of(&NODE_A.replacen("task-", "bug-", 1)).expect("retyped");
    let only_a = s
        .entry_lists(
            NodeSet::Of(std::slice::from_ref(&retyped)),
            &Filter::default(),
        )
        .expect("graph of one");
    assert_eq!(ids(&only_a), [(retyped.id.clone(), vec!["F1".to_string()])]);
    let named = [node(NODE_A), node(NODE_B), node(NODE_A)];
    let named = s
        .entry_lists(NodeSet::Named(&named), &findings)
        .expect("named");
    assert_eq!(
        ids(&named),
        [
            (NODE_A.to_string(), vec!["F1".to_string()]),
            (NODE_B.to_string(), vec![]),
        ]
    );
    assert!(
        s.entry_lists(NodeSet::Named(&[]), &findings)
            .expect("none")
            .is_empty()
    );
}

#[test]
fn who_may_do_what_is_checked_per_class() {
    let dir = Scratch::new("who");
    let mut s = dir.store();
    round(&mut s, "c1", "c3", "m-round");
    let add = json!({"op": "add", "kind": "finding", "title": "t"});
    assert_eq!(
        code(run(&mut s, "w", Worker, add.clone())),
        "entry.not_allowed"
    );
    assert_eq!(
        code(run(&mut s, "x", Other, add.clone())),
        "entry.not_allowed"
    );
    run(&mut s, "orchestrator", Coordinator, add).expect("a coordinator adds");
    assert_eq!(
        code(run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "fix", "entry": "F1", "sha": "c2"})
        )),
        "entry.not_allowed"
    );
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    for (who, class) in [("w", Worker), ("orchestrator", Coordinator)] {
        let r = run(
            &mut s,
            who,
            class,
            json!({"op": "verify", "entry": "F1", "at": "c3"}),
        );
        assert_eq!(code(r), "entry.not_allowed", "{who}");
    }
    assert_eq!(
        code(run(
            &mut s,
            "w",
            Worker,
            json!({"op": "residual", "entry": "F1", "text": "later"})
        )),
        "entry.not_allowed"
    );
    assert_eq!(
        code(run(
            &mut s,
            "w",
            Worker,
            json!({"op": "req", "req": "R1", "state": "met"})
        )),
        "entry.not_allowed"
    );
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "verify", "entry": "F1", "at": "c3"}),
    )
    .expect("a person verifies");
    // The refused ops wrote nothing.
    let history = s.entry_history(&node(NODE_A).uuid, "F1").expect("history");
    let ops: Vec<&str> = history.iter().map(|e| e.op.as_str()).collect();
    assert_eq!(ops, vec!["open", "fix", "verify"]);
    assert!(history.iter().all(|e| e.log_seq.is_some()));
}

#[test]
fn shas_are_checked_against_the_range() {
    let dir = Scratch::new("shas");
    let mut s = dir.store();
    round(&mut s, "c1", "c3", "m-round");
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "t"}),
    )
    .expect("add");
    assert_eq!(
        code(run(
            &mut s,
            "w",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "ff"})
        )),
        "entry.unknown_commit"
    );
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    )
    .expect("fix");
    assert_eq!(
        code(run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "verify", "entry": "F1", "at": "c2"})
        )),
        "entry.not_covered"
    );
    assert_eq!(
        code(run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "reopen", "entry": "F1", "at": "e1"})
        )),
        "entry.fix_after_range"
    );
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3", "text": "still leaks"}),
    )
    .expect("reopen");
    assert_eq!(state(&s, "F1"), "reopened");
}

/// P4's reader: an existing store's requirement states, read-only and
/// scoped to the graph; a missing, linked, foldered or other-version
/// store is unavailable, nothing is created, and a bad id says so.
#[test]
fn the_requirement_reader_reads_states_and_never_creates_a_store() {
    use mdkg_format::Code;
    let dir = Scratch::new("req-reader");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.folder = NodeFolder::In(".mdkg".into());
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R1", "state": "met"}),
    )
    .expect("met");
    run_env(
        &mut s,
        &env,
        "human:peer",
        Person,
        json!({"op": "req", "req": "R2", "state": "waived", "text": "later"}),
    )
    .expect("waived");
    // The same node UUID in another graph sharing the store.
    env.folder = NodeFolder::In("b/.mdkg".into());
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R3", "state": "met"}),
    )
    .expect("other graph");
    // Graph B's change to the R1 graph A recorded is refused, never written
    // across graphs; so is one from a node whose graph can't be told.
    for folder in [NodeFolder::In("b/.mdkg".into()), NodeFolder::Nowhere] {
        env.folder = folder;
        assert_eq!(
            code(run_env(
                &mut s,
                &env,
                "rev",
                Reviewer,
                json!({"op": "req", "req": "R1", "state": "unmet"}),
            )),
            "entry.not_allowed"
        );
    }
    drop(s);
    let path = dir.0.join("coord.sqlite");
    let before = std::fs::read(&path).expect("store");
    let reader = RequirementStateReader::open_at(&path).expect("reader");
    let states = reader.states(".mdkg", NODE_A).expect("states");
    assert_eq!(states["R1"].state, "met");
    assert_eq!(states["R2"].state, "waived");
    assert_eq!(states["R1"].digest.as_deref(), Some("R1-original"));
    let all = reader.states_all().expect("all");
    let key = (String::from(".mdkg"), node(NODE_A).uuid);
    assert_eq!(all[&key], states);
    assert_eq!(states.get("R3"), None, "another graph's state");
    assert_eq!(reader.states("B/.mdkg", NODE_A).expect("b").len(), 1);
    assert!(
        reader
            .states(".mdkg", NODE_B)
            .expect("other node")
            .is_empty()
    );
    assert_eq!(
        reader.states(".mdkg", "task-12").expect_err("bad id").code,
        Code::NodeBadId
    );
    assert_eq!(
        std::fs::read(&path).expect("store"),
        before,
        "nothing written"
    );
    // A store another process moved to another version since the open
    // is reported, never read.
    {
        let w = Connection::open(&path).expect("writer");
        w.execute("UPDATE meta SET value = '999' WHERE key = 'msg_schema'", [])
            .expect("bump");
    }
    assert_eq!(
        reader.states(".mdkg", NODE_A).expect_err("stale").code,
        Code::CoordStoreFailed
    );
    drop(reader);
    assert_eq!(
        RequirementStateReader::open_at(&path)
            .expect_err("other version")
            .code,
        Code::CoordStoreFailed
    );
    {
        let w = Connection::open(&path).expect("writer");
        w.execute(
            "UPDATE meta SET value = ?1 WHERE key = 'msg_schema'",
            [crate::mail::MAIL_SCHEMA_VERSION],
        )
        .expect("restore");
    }
    // A link to the store, and a folder in its place, are refused.
    let link = dir.0.join("link.sqlite");
    std::os::unix::fs::symlink(&path, &link).expect("link");
    assert_eq!(
        RequirementStateReader::open_at(&link)
            .expect_err("link")
            .code,
        Code::CoordStoreFailed
    );
    let folder = dir.0.join("folder.sqlite");
    std::fs::create_dir(&folder).expect("folder");
    assert_eq!(
        RequirementStateReader::open_at(&folder)
            .expect_err("folder")
            .code,
        Code::CoordStoreFailed
    );
    let missing = dir.0.join("none").join("coord.sqlite");
    let e = RequirementStateReader::open_at(&missing).expect_err("unavailable");
    assert_eq!(e.code, Code::CoordStoreFailed);
    assert!(!missing.exists() && !missing.parent().expect("dir").exists());
}

#[test]
fn the_requirement_reader_leaves_zero_byte_store_and_sidecars_untouched() {
    let dir = Scratch::new("req-reader-zero");
    let path = dir.0.join("coord.sqlite");
    let files = [
        (path.clone(), Vec::new()),
        (dir.0.join("coord.sqlite-wal"), b"existing wal".to_vec()),
        (dir.0.join("coord.sqlite-shm"), b"existing shm".to_vec()),
        (
            dir.0.join("coord.sqlite-journal"),
            b"existing journal".to_vec(),
        ),
    ];
    for (file, bytes) in &files {
        std::fs::write(file, bytes).expect("fixture");
    }
    let error = RequirementStateReader::open_at(&path).expect_err("absent store");
    for (file, bytes) in &files {
        assert_eq!(
            std::fs::read(file).expect("file remains"),
            *bytes,
            "{}",
            file.display()
        );
    }
    assert_eq!(error.code, mdkg_format::Code::CoordStoreFailed);
    assert!(error.message.contains("absent"), "{}", error.message);
}

/// SQLite's NOFOLLOW refuses a link anywhere in the path, so the
/// reader resolves the folder first: a store reached through a linked
/// folder opens (`/tmp` and `/var` are links on macOS), and a store
/// file that is itself a link is still refused, through a linked
/// folder or a real one. Built under the scratch folder's real path,
/// so it doesn't depend on whether `$TMPDIR` holds a link.
#[test]
fn the_requirement_reader_follows_a_linked_folder_but_never_a_linked_store() {
    use mdkg_format::Code;
    let dir = Scratch::new("req-reader-links");
    let root = std::fs::canonicalize(&dir.0).expect("real scratch");
    let real = root.join("real");
    std::fs::create_dir(&real).expect("real folder");
    drop(Store::open_with(&real.join("coord.sqlite"), 1_000, Upgrade::Allow).expect("store"));
    let linked = root.join("linked");
    std::os::unix::fs::symlink(&real, &linked).expect("linked folder");
    let reader =
        RequirementStateReader::open_at(&linked.join("coord.sqlite")).expect("through a link");
    assert!(reader.states(".mdkg", NODE_A).expect("states").is_empty());
    drop(reader);
    // Relative to a linked folder, too: `..` isn't resolved lexically.
    RequirementStateReader::open_at(&linked.join("../real/coord.sqlite"))
        .expect("through a link and ..");
    std::os::unix::fs::symlink(real.join("coord.sqlite"), real.join("link.sqlite"))
        .expect("linked store");
    for path in [real.join("link.sqlite"), linked.join("link.sqlite")] {
        assert_eq!(
            RequirementStateReader::open_at(&path)
                .expect_err("a linked store")
                .code,
            Code::CoordStoreFailed,
            "{}",
            path.display()
        );
    }
}

/// A serious verified finding meets the containment condition when a
/// walk ending at the final round covers it and nothing unreviewed
/// landed after it; a later touch to its fix's paths needs a
/// re-verify, which a bound residual accepts only while nothing after
/// its head touches them.
#[test]
fn the_gate_checks_coverage_landing_and_reverify() {
    let dir = Scratch::new("gate-two");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("d1", Some("c3"));
    env.parents.insert("d2", Some("d1"));
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("d1", vec!["src/a.rs"]);
    // Main's merges of the lane at c3, d1 and d2, each off c1.
    for (m, side) in [("m1", "c3"), ("m2", "d1"), ("m3", "d2")] {
        env.parents.insert(m, Some("c1"));
        env.sides.insert(m, side);
    }
    for (at, oid) in [
        ("c1", "aaa"),
        ("c2", "bbb"),
        ("c3", "ccc"),
        ("d1", "ddd"),
        ("d2", "ddd"),
    ] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
        );
    }
    for at in ["c3", "d1", "d2"] {
        env.trees
            .insert((at, "src/b.rs"), "100644 blob eee\tsrc/b.rs");
    }
    let gate = |s: &Store, env: &Fake, at: &str| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha(at), env)
            .expect("gate")
    };
    let complete = |s: &mut Store, env: &Fake, round: &str, range: &str| {
        run_env(
            s,
            env,
            "rev",
            Reviewer,
            json!({"op": "review.complete", "round": round, "range": range, "verdict": "clean"}),
        )
        .expect("complete");
    };
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    round(&mut s, "c1", "c3", "m1");
    // Verified inside the round, at c2: c3 then touched src/a.rs.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c2"}),
    )
    .expect("verify");
    // No closed round: not covered.
    let g = gate(&s, &env, "m1");
    assert_eq!(g.failures[0].reason, "not_covered", "{:?}", g.failures);
    assert_eq!(g.range, None);
    complete(&mut s, &env, "V1", "c1..c3");
    let g = gate(&s, &env, "m1");
    assert_eq!(g.range, Some((sha("c1"), sha("c3"))));
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(g.failures[0].reason, "needs_reverify");
    assert_eq!(g.failures[0].data["paths"], json!(["src/a.rs"]));
    assert!(g.failures[0].residual);
    // A residual bound to V (c2) and F (c3) passes it.
    run_env(
        &mut s,
        &env,
        "human:peer",
        Person,
        json!({"op": "residual", "entry": "F1", "text": "accepted", "at": "c3"}),
    )
    .expect("residual");
    assert!(
        gate(&s, &env, "m1").ok(),
        "{:?}",
        gate(&s, &env, "m1").failures
    );
    // d1 changes src/a.rs again without a round: main's merge of the
    // lane at d1 lands it as residue.
    let g = gate(&s, &env, "m2");
    assert_eq!(g.failures[0].reason, "not_covered");
    assert_eq!(g.failures[0].data["paths"], json!(["src/a.rs"]));
    assert_eq!(g.failures[0].data["final"], json!(sha("c3")));
    // A round c3..d1 covers it, but touches the fix's paths after the
    // residual's head: a new decision is needed.
    round(&mut s, "c3", "d1", "m2");
    complete(&mut s, &env, "V2", "c3..d1");
    let g = gate(&s, &env, "m3");
    assert_eq!(g.range, Some((sha("c1"), sha("d1"))));
    assert_eq!(g.failures[0].reason, "needs_reverify", "{:?}", g.failures);
    // A re-verify at d1 by a reviewer (not the fixer) settles it.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "d1"}),
    )
    .expect("reverify");
    assert!(
        gate(&s, &env, "m3").ok(),
        "{:?}",
        gate(&s, &env, "m3").failures
    );
    assert!(gate(&s, &env, "m2").ok());
}

/// The gate's `needs_reverify` accepts a clean verify round as it accepts a
/// clean code round over the same commits. A fix verified in the closed round
/// V1 (c1..c3) needs a re-verify once d1 touches its path; a second round
/// over c1..d1, re-verified at d1 and completed clean, settles it, the same
/// whether it was opened as a code round or marked verify.
#[test]
fn a_clean_verify_round_settles_needs_reverify_as_a_code_round_does() {
    let outcome = |kind: RoundKind| {
        let dir = Scratch::new("verify-reverify");
        let mut s = dir.store();
        let mut env = Fake::new();
        env.parents.insert("d1", Some("c3"));
        env.paths.insert("c2", vec!["src/a.rs"]);
        env.paths.insert("d1", vec!["src/a.rs"]);
        for (at, oid) in [("c1", "aaa"), ("c2", "bbb"), ("c3", "bbb"), ("d1", "ddd")] {
            env.trees.insert(
                (at, "src/a.rs"),
                Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
            );
        }
        // Main's merge of the lane at d1, off c1.
        env.parents.insert("md1", Some("c1"));
        env.sides.insert("md1", "d1");
        env.main = Some(vec!["md1"]);
        let a = node(NODE_A);
        let gate =
            |s: &Store, env: &Fake| s.entry_gate(&a.uuid, &[], &sha("md1"), env).expect("gate");
        let review = |s: &mut Store, env: &Fake, op: Value| {
            run_env(s, env, "rev", Reviewer, op).expect("review op");
        };
        run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
        run_env(
            &mut s,
            &env,
            "w",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2"}),
        )
        .expect("fix");
        open_over(&mut s, &env, &a, ("c1", "c3"), "m1", RoundKind::Code)
            .expect("V1")
            .expect("a round");
        review(
            &mut s,
            &env,
            json!({"op": "verify", "entry": "F1", "at": "c2"}),
        );
        review(
            &mut s,
            &env,
            json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
        );
        open_over(&mut s, &env, &a, ("c1", "d1"), "m2", kind)
            .expect("V2")
            .expect("a round");
        let before: Vec<&str> = gate(&s, &env).failures.iter().map(|f| f.reason).collect();
        review(
            &mut s,
            &env,
            json!({"op": "verify", "entry": "F1", "at": "d1"}),
        );
        review(
            &mut s,
            &env,
            json!({"op": "review.complete", "round": "V2", "range": "c1..d1", "verdict": "clean"}),
        );
        let after = gate(&s, &env);
        let marked = s
            .entry(&a.uuid, "V2")
            .expect("read")
            .expect("V2")
            .data
            .get("verify")
            .is_some();
        (before, after.ok(), after.failures.len(), marked)
    };
    let code = outcome(RoundKind::Code);
    let verify = outcome(RoundKind::Verify);
    assert!(code.1, "a clean code round settles it: {code:?}");
    assert_eq!(
        (code.0, code.1, code.2),
        (verify.0.clone(), verify.1, verify.2)
    );
    assert!(!code.3 && verify.3, "only the verify round is marked");
}

/// A residual is bound to the walk it accepted, by its work base. History
/// a1 < b0 < a2 < b1 < a5 < f0 < f1; the fix's commits are a1 and a2. A
/// residual accepted a1 outside the walk from b0; once the walk starts at
/// b1, a2 is outside too, and the residual no longer holds.
#[test]
fn a_residual_binds_the_walk_base_it_accepted() {
    let dir = Scratch::new("residual-base");
    let mut s = dir.store();
    let mut env = Fake::new();
    for (c, p) in [
        ("a1", None),
        ("b0", Some("a1")),
        ("a2", Some("b0")),
        ("b1", Some("a2")),
        ("a5", Some("b1")),
        ("f0", Some("a5")),
        ("f1", Some("f0")),
    ] {
        env.parents.insert(c, p);
    }
    // Main's merges of the lane at f0 and f1, off b1.
    for (m, side) in [("m0", "f0"), ("m1", "f1")] {
        env.parents.insert(m, Some("b1"));
        env.sides.insert(m, side);
    }
    env.paths.insert("a1", vec!["src/x.rs"]);
    env.paths.insert("a2", vec!["src/y.rs"]);
    env.paths.insert("f1", vec!["src/z.rs"]);
    for at in ["a5", "f0", "f1"] {
        env.trees
            .insert((at, "src/x.rs"), "100644 blob aaa\tsrc/x.rs");
        env.trees
            .insert((at, "src/y.rs"), "100644 blob bbb\tsrc/y.rs");
    }
    let gate = |s: &Store, env: &Fake, at: &str| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha(at), env)
            .expect("gate")
    };
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "a2", "commits": ["a1"]}),
    )
    .expect("fix");
    round(&mut s, "b0", "f0", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "a5"}),
    )
    .expect("verify");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "b0..f0", "verdict": "clean"}),
    )
    .expect("complete");
    let g = gate(&s, &env, "m0");
    assert_eq!(g.failures[0].reason, "needs_reverify", "{:?}", g.failures);
    assert_eq!(g.failures[0].data["outside"], json!([sha("a1")]));
    run_env(
        &mut s,
        &env,
        "human:peer",
        Person,
        json!({"op": "residual", "entry": "F1", "text": "C1 accepted", "at": "f0"}),
    )
    .expect("residual");
    let residual = s
        .entries(&node(NODE_A).uuid, &Filter::default())
        .expect("list")
        .into_iter()
        .find(|e| e.kind == Kind::Issue)
        .expect("issue");
    assert_eq!(residual.data["waives"]["base"], json!(sha("b0")));
    assert!(
        gate(&s, &env, "m0").ok(),
        "{:?}",
        gate(&s, &env, "m0").failures
    );
    // A round from b1, which main holds, becomes the final round: its
    // walk starts at b1, leaving a2 outside as well. f1 touches no
    // fixed path, so only the base binds the residual.
    round_with(&mut s, "b1", "f1", "m2", Some("main"));
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V2", "range": "b1..f1", "verdict": "clean"}),
    )
    .expect("complete");
    let g = gate(&s, &env, "m1");
    assert_eq!(g.range, Some((sha("b1"), sha("f1"))));
    assert_eq!(g.failures[0].reason, "needs_reverify", "{:?}", g.failures);
    assert_eq!(g.failures[0].data["outside"], json!([sha("a2"), sha("a1")]));
}

/// Open and close one round on the fixture's current candidate line.
fn close_slice_round(
    s: &mut Store,
    env: &Fake,
    base: &str,
    head: &str,
    id: &str,
    anchor: Option<&str>,
) {
    round_with(s, base, head, id, anchor);
    run_env(
        s,
        env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": id, "range": format!("{base}..{head}"), "verdict": "clean"}),
    )
    .expect("complete round");
}

fn verify_first_slice(s: &mut Store, env: &Fake) {
    run_env(s, env, "rev", Reviewer, finding("first slice finding")).expect("add");
    run_env(
        s,
        env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("record fix");
    close_slice_round(s, env, "c1", "c2", "V1", Some("main"));
    close_slice_round(s, env, "c2", "c3", "V2", None);
    run_env(
        s,
        env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c3"}),
    )
    .expect("verify first slice");
}

/// Two landed slices: the second slice starts from main after
/// main merged the first. Its reviews start a separate walk.
fn two_landed_slices(s: &mut Store, second_path: &'static str) -> Fake {
    let mut env = Fake::new();
    env.parents.extend([
        ("b1", Some("c1")),
        ("b2", Some("b1")),
        ("d1", Some("b2")),
        ("b3", Some("b2")),
    ]);
    env.sides.extend([("b1", "c3"), ("b3", "d1")]);
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("b2", vec![".mdkg/work/receipt.md"]);
    env.paths.insert("d1", vec![second_path]);
    for at in ["c2", "c3", "b1", "b2", "d1", "b3"] {
        env.trees
            .insert((at, "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    }
    env.main = Some(vec!["b3"]);
    verify_first_slice(s, &env);
    allow_rounds(s, 1);
    close_slice_round(s, &env, "b2", "d1", "V3", Some("main"));
    env
}

#[test]
fn an_earlier_landed_slice_covers_its_verified_finding() {
    let dir = Scratch::new("carried-verification");
    let mut s = dir.store();
    let mut env = two_landed_slices(&mut s, "src/b.rs");
    let gate = |env: &Fake| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha("b3"), env)
            .expect("gate")
    };
    let g = gate(&env);
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.range, Some((sha("b2"), sha("d1"))));
    assert!(g.rounds.iter().any(|r| r.round == "V2"), "{:?}", g.rounds);
    env.main = Some(vec!["c1"]);
    let g = gate(&env);
    assert!(
        g.failures
            .iter()
            .any(|f| f.reason == "not_covered" && f.items == ["F1"])
    );
}

#[test]
fn an_intervening_main_merge_that_reverts_a_fix_requires_reverification() {
    let dir = Scratch::new("carried-fix-reverted-on-main");
    let mut s = dir.store();
    let mut env = two_landed_slices(&mut s, "src/b.rs");
    // The intervening main merge b2 cleanly brings in another line's
    // revert. d1's review starts after it and touches only src/b.rs.
    env.parents.insert("e2", Some("b1"));
    env.sides.insert("b2", "e2");
    env.paths.remove("b2");
    env.paths.insert("e2", vec!["src/a.rs"]);
    for at in ["b2", "d1", "b3"] {
        env.trees.remove(&(at, "src/a.rs"));
    }
    let gate = |s: &Store, env: &Fake, at: &str| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha(at), env)
            .expect("gate")
    };
    assert!(gate(&s, &env, "b1").ok());
    let g = gate(&s, &env, "b3");
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(g.failures[0].reason, "needs_reverify");
    assert_eq!(g.failures[0].data["paths"], json!(["src/a.rs"]));

    run_env(&mut s, &env, "orchestrator", Coordinator,
        json!({"op": "residual", "entry": "F1", "at": "b3", "text": "intentionally accepted the removal"}))
        .expect("coordinator accepts the landed content explicitly");
    assert!(gate(&s, &env, "b3").ok());
    env.parents.extend([("e3", Some("b3")), ("b4", Some("b3"))]);
    env.sides.insert("b4", "e3");
    env.paths.insert("e3", vec!["src/a.rs"]);
    env.trees
        .insert(("b4", "src/a.rs"), "100644 blob ddd\tsrc/a.rs");
    env.main = Some(vec!["b4"]);
    let g = gate(&s, &env, "b4");
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(
        g.failures[0].reason, "needs_reverify",
        "the same final review does not extend the residual to newer main content"
    );
}

#[test]
fn a_fix_reapplied_differently_on_main_requires_reverification() {
    let dir = Scratch::new("carried-fix-reapplied");
    let mut s = dir.store();
    let mut env = two_landed_slices(&mut s, "src/b.rs");
    for at in ["b2", "d1", "b3"] {
        env.trees
            .insert((at, "src/a.rs"), "100644 blob zzz\tsrc/a.rs");
    }
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("b3"), &env)
        .expect("gate");
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(g.failures[0].reason, "needs_reverify");
    assert_eq!(g.failures[0].data["paths"], json!(["src/a.rs"]));
}

#[test]
fn reverifying_in_a_later_slice_reuses_the_earlier_landed_fix_review() {
    let dir = Scratch::new("carried-fix-reverified");
    let mut s = dir.store();
    let mut env = two_landed_slices(&mut s, "src/a.rs");
    for at in ["d1", "b3"] {
        env.trees
            .insert((at, "src/a.rs"), "100644 blob ddd\tsrc/a.rs");
    }
    let gate = |s: &Store, env: &Fake| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha("b3"), env)
            .expect("gate")
    };
    let before = gate(&s, &env);
    assert_eq!(before.failures.len(), 1, "{:?}", before.failures);
    assert_eq!(before.failures[0].reason, "needs_reverify");
    run_env(
        &mut s,
        &env,
        "rev2",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "d1"}),
    )
    .expect("re-verify in the later review");
    let after = gate(&s, &env);
    assert!(after.ok(), "{:?}", after.failures);
    assert!(after.rounds.iter().any(|r| r.head == sha("c2")));

    env.main = Some(vec!["c1"]);
    let g = gate(&s, &env);
    assert!(
        g.failures
            .iter()
            .any(|f| f.reason == "needs_reverify" && f.data["outside"] == json!([sha("c2")]))
    );
}

#[test]
fn a_residual_can_bind_the_later_walk_when_its_head_holds_the_fix_through_a_merge() {
    let dir = Scratch::new("carried-residual");
    let mut s = dir.store();
    let env = two_landed_slices(&mut s, "src/a.rs");
    let gate = |s: &Store| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha("b3"), &env)
            .expect("gate")
    };
    let g = gate(&s);
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(g.failures[0].reason, "needs_reverify");
    assert_eq!(g.failures[0].data["paths"], json!(["src/a.rs"]));
    let residual = |s: &mut Store, at: &str| {
        run_env(
            s,
            &env,
            "orchestrator",
            Coordinator,
            json!({"op": "residual", "entry": "F1", "at": at, "text": "accepted the reviewed follow-up"}),
        )
    };
    assert_eq!(code(residual(&mut s, "e1")), "entry.not_covered");
    residual(&mut s, "b3").expect("holds c2 through b1's second parent");
    assert_eq!(state(&s, "F1"), "verified");
    let issue = s
        .entry(&node(NODE_A).uuid, "I1")
        .expect("read")
        .expect("residual");
    assert_eq!(
        issue.data["waives"],
        json!({
            "entry": format!("{NODE_A}#F1"), "verified": sha("c3"), "base": sha("b2"), "head": sha("d1"), "at": sha("b3"),
        })
    );
    assert!(gate(&s).ok(), "{:?}", gate(&s).failures);
}

/// Records the `Fixes: <id>` trailer of `commit` on NODE_A, as a round
/// opening over it does, sent by `orchestrator`.
fn trailer_fix(s: &mut Store, env: &Fake, id: &str, commit: &str) -> Vec<Changed> {
    let o = Op {
        node: None,
        action: Action::Add {
            kind: Kind::Review,
            new: New::default(),
        },
        delegation: None,
    };
    let a = node(NODE_A);
    let c = Change {
        op: &o,
        actor: "orchestrator",
        class: Class::Other,
        node: Some(&a),
        message: Some("m"),
        turn: None,
        now_ms: 5,
    };
    let fixes = BTreeMap::from([(id.to_string(), vec![sha(commit)])]);
    let tx = s.conn.transaction().expect("tx");
    let changed = record_trailer_fixes(&tx, &a, Some(&fixes), &c, env).expect("trailers");
    tx.commit().expect("commit");
    changed
}

/// A finding already fixed at a commit before a round's range is
/// verified by a clean round over an empty backfill commit whose
/// `Fixes:` trailer names it, even after a later round's backfill
/// was recorded too. A fixed finding with no fix commit in a clean
/// round's range comes back unverified, with its reason.
#[test]
fn a_clean_round_over_a_backfill_verifies_a_finding_fixed_before_it() {
    let dir = Scratch::new("backfill");
    let mut s = dir.store();
    let mut env = Fake::new();
    // c3 fixes src/x.rs; d1 and d2 are empty backfill commits.
    env.parents.insert("d1", Some("c3"));
    env.parents.insert("d2", Some("d1"));
    env.paths.insert("c3", vec!["src/x.rs"]);
    for at in ["c3", "d1", "d2"] {
        env.trees
            .insert((at, "src/x.rs"), "100644 blob bbb\tsrc/x.rs");
    }
    round(&mut s, "c1", "c2", "m1");
    for title in ["Off by one", "Leaks"] {
        run_env(&mut s, &env, "rev", Reviewer, finding(title)).expect("finding");
    }
    for id in ["F1", "F2"] {
        run_env(
            &mut s,
            &env,
            "wrk",
            Worker,
            json!({"op": "fix", "entry": id, "sha": sha("c3")}),
        )
        .expect("fix");
    }
    // Two verify-only rounds, one per backfill, both opened before
    // either completes: a third round, so a person overrides the cap.
    allow_rounds(&mut s, 1);
    round(&mut s, "c3", "d1", "m2");
    assert_eq!(trailer_fix(&mut s, &env, "F1", "d1").len(), 1);
    round(&mut s, "d1", "d2", "m3");
    assert_eq!(trailer_fix(&mut s, &env, "F1", "d2").len(), 1);
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.fix_sha(), Some(sha("d2").as_str()));
    assert_eq!(
        f1.get_strs("fix_commits"),
        [sha("c3"), sha("d1"), sha("d2")]
    );
    let a = run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V2", "range": "c3..d1", "verdict": "clean"}),
    )
    .expect("complete");
    let ids: Vec<&str> = a.changed.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["V2", "F1"]);
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "verified");
    assert_eq!(f1.data["verified"]["sha"], sha("d1"));
    // F2's fix, c3, is the round's base: not in its range.
    assert_eq!(a.unverified.len(), 1, "{:?}", a.unverified);
    assert_eq!(a.unverified[0].entry, "F2");
    assert_eq!(a.unverified[0].code, "entry.not_covered");
    assert!(
        a.unverified[0].reason.contains(&sha("c3")),
        "{:?}",
        a.unverified
    );
}

/// The landing check runs even with no finding. A fast-forward to the
/// reviewed head fails closed (`linear_landing`), a merge of it passes, the
/// lane's unreviewed commit a merge lands is residue, and a direct main edit
/// of a landed path after the landing is `main_unattributed`.
#[test]
fn a_clean_walk_is_checked_on_its_landing() {
    let dir = Scratch::new("clean-content");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("d1", Some("c3"));
    env.paths.insert("c2", vec!["src/x.rs"]);
    env.paths.insert("d1", vec!["src/x.rs"]);
    // Main's merges of the lane at c3 and at d1, off c1, and a direct
    // main edit after the first.
    for (m, side) in [("m1", "c3"), ("m2", "d1")] {
        env.parents.insert(m, Some("c1"));
        env.sides.insert(m, side);
    }
    env.parents.insert("n1", Some("m1"));
    env.paths.insert("n1", vec!["src/x.rs"]);
    env.trees
        .insert(("c3", "src/x.rs"), "100644 blob aaa\tsrc/x.rs");
    env.trees
        .insert(("d1", "src/x.rs"), "100644 blob bbb\tsrc/x.rs");
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    let gate = |at: &str| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha(at), &env)
            .expect("gate")
    };
    // R1: a fast-forward to the reviewed head of a walk no main base
    // bounds is no landing (V1 anchors "first"), and says why (D1).
    let g = gate("c3");
    assert_eq!(
        g.failures[0].data["uncovered"],
        json!([{
            "commit": sha("c3"),
            "why": "linear_landing",
            "paths": [],
            "note": landing::Note::Unanchored.text(),
        }]),
        "{:?}",
        g.failures
    );
    assert!(!g.failures[0].residual);
    assert!(
        g.failures[0]
            .hint
            .contains("land the reviewed head with a merge (`--no-ff`)"),
        "{}",
        g.failures[0].hint
    );
    assert!(gate("m1").ok(), "{:?}", gate("m1").failures);
    // R2: the lane's unreviewed d1, landed by main's merge, is residue.
    let g = gate("m2");
    assert_eq!(g.range, Some((sha("c1"), sha("c3"))));
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(g.failures[0].reason, "not_covered");
    assert!(!g.failures[0].residual);
    assert_eq!(g.failures[0].data["paths"], json!(["src/x.rs"]));
    assert_eq!(
        g.failures[0].data["uncovered"],
        json!([{"commit": sha("d1"), "why": "residue", "paths": ["src/x.rs"]}])
    );
    // R4: a direct main edit of a landed path after the landing.
    let g = gate("n1");
    assert!(g.failures[0].residual, "{:?}", g.failures);
    assert_eq!(
        g.failures[0].data["uncovered"],
        json!([{"commit": sha("n1"), "why": "main_unattributed", "paths": ["src/x.rs"]}])
    );
}

/// NODE_A's round `id` over `base..head`, opened anchored as `anchored`
/// and completed clean.
fn clean_round(s: &mut Store, env: &Fake, id: &str, range: (&str, &str), anchored: Option<&str>) {
    clean_round_on(s, env, NODE_A, id, range, anchored);
}

/// Node `on`'s round `id` over `base..head`, opened anchored as `anchored`
/// and completed clean.
fn clean_round_on(
    s: &mut Store,
    env: &Fake,
    on: &str,
    id: &str,
    range: (&str, &str),
    anchored: Option<&str>,
) {
    let n = node(on);
    let tx = s.conn.transaction().expect("tx");
    open_review_from_mail_in(
        &tx,
        &n,
        "review",
        (&sha(range.0), &sha(range.1)),
        &["rev".into()],
        "orchestrator",
        &format!("r-{on}-{id}"),
        1,
        anchored,
        &Default::default(),
        RoundKind::Code,
        None,
        env,
    )
    .expect("round");
    tx.commit().expect("commit");
    let o = op(json!({
        "op": "review.complete",
        "round": id,
        "range": format!("{}..{}", range.0, range.1),
        "verdict": "clean",
    }));
    s.entry_apply(
        &Change {
            op: &o,
            actor: "rev",
            class: Reviewer,
            node: Some(&n),
            message: None,
            turn: None,
            now_ms: 5,
        },
        env,
    )
    .expect("complete");
}

/// NODE_A's gate at `at`.
fn gate_at(s: &mut Store, env: &Fake, at: &str) -> Gate {
    s.entry_gate(&node(NODE_A).uuid, &[], &sha(at), env)
        .expect("gate")
}

/// The gate's one `not_covered` failure, which no residual takes, and
/// its uncovered commits.
fn uncovered_of(g: &Gate) -> Value {
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(g.failures[0].reason, "not_covered");
    assert!(!g.failures[0].residual, "{:?}", g.failures);
    g.failures[0].data["uncovered"].clone()
}

/// Main fast-forwarded over A's reviewed c2 and then merged e1. B's
/// clean a1..b1 includes e1 through b1's side parent. Either end of
/// that foreign round may have disappeared since it closed.
fn merge_with_pruned_foreign_round(s: &mut Store, missing: &'static str) -> Fake {
    let mut env = Fake::new();
    env.parents.insert("a1", Some("c1"));
    env.parents.insert("b1", Some("a1"));
    env.sides.insert("b1", "e1");
    env.parents.insert("d1", Some("c2"));
    env.sides.insert("d1", "e1");
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("e1", vec!["src/b.rs"]);
    env.main_line = vec!["d1", "c2", "c1"];
    env.main_log = Some(vec!["d1", "c2", "c1"]);
    env.main = Some(vec!["d1"]);
    clean_round(s, &env, "V1", ("c1", "c2"), Some("main"));
    clean_round_on(s, &env, NODE_B, "V1", ("a1", "b1"), None);
    env.parents.remove(missing);
    env.missing.push(missing);
    env
}

#[test]
fn absent_foreign_head_doesnt_block_a_readable_witness() {
    let dir = Scratch::new("pruned-foreign-head");
    let mut s = dir.store();
    let env = merge_with_pruned_foreign_round(&mut s, "b1");
    clean_round_on(&mut s, &env, NODE_B, "V2", ("c1", "e1"), Some("main"));
    let gate = gate_at(&mut s, &env, "d1");
    assert!(gate.ok(), "{:?}", gate.failures);
    assert!(evidence_names(&gate, NODE_B, "V2"));
    assert!(!evidence_names(&gate, NODE_B, "V1"));
}

#[test]
fn absent_foreign_base_leaves_the_merge_side_not_covered() {
    let dir = Scratch::new("pruned-foreign-base");
    let mut s = dir.store();
    let env = merge_with_pruned_foreign_round(&mut s, "a1");
    let gate = gate_at(&mut s, &env, "d1");
    assert_eq!(
        uncovered_of(&gate),
        json!([{"commit": sha("e1"), "why": "residue", "paths": ["src/b.rs"]}])
    );
    assert!(!evidence_names(&gate, NODE_B, "V1"));
}

/// A fast-forward landing of a walk whose first round is anchored on main is
/// judged from that round's base, the main tip the head arrived on (c1, in
/// the reflog) holding it. The reviewed head itself passes (`--at H`), and so
/// does a clean remerge main made on top of it (first parent H). A commit on
/// the line after H that changed anything and isn't a clean remerge fails
/// `fast_forward`, which no residual takes: a direct edit of any path, or a
/// dirty remerge, with every path it differs from a parent in.
#[test]
fn an_anchored_fast_forward_is_judged_from_its_main_base() {
    let dir = Scratch::new("ff-anchored");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/x.rs"]);
    env.paths.insert("c3", vec!["src/x.rs"]);
    // Main fast-forwarded from c1 to c3, then merged another task's e1
    // (m1), then took a direct edit of another path (n1).
    env.parents.insert("m1", Some("c3"));
    env.sides.insert("m1", "e1");
    env.paths.insert("e1", vec!["src/e.rs"]);
    env.paths.insert("m1", vec!["src/e.rs"]);
    env.parents.insert("n1", Some("m1"));
    env.paths.insert("n1", vec!["src/y.rs"]);
    env.main_line = vec!["n1", "m1", "c3", "c2", "c1"];
    env.main_log = Some(vec!["n1", "m1", "c3", "c1"]);
    env.main = Some(vec!["n1"]);
    clean_round(&mut s, &env, "V1", ("c1", "c3"), Some("main"));
    // D2: m1's side e1 is judged as a `--no-ff` landing would judge it;
    // unreviewed, it fails, though m1 is a clean remerge.
    assert_eq!(
        uncovered_of(&gate_at(&mut s, &env, "m1")),
        json!([{"commit": sha("e1"), "why": "residue", "paths": ["src/e.rs"]}]),
    );
    // Another task's clean round over e1 covers it.
    clean_round_on(&mut s, &env, NODE_B, "V1", ("c1", "e1"), Some("main"));
    for at in ["c3", "m1"] {
        let g = gate_at(&mut s, &env, at);
        assert!(g.ok(), "{at}: {:?}", g.failures);
        assert!(g.landings.is_empty(), "{at}: {:?}", g.landings);
        assert_eq!(g.range, Some((sha("c1"), sha("c3"))));
    }
    let g = gate_at(&mut s, &env, "n1");
    assert_eq!(
        uncovered_of(&g),
        json!([{"commit": sha("n1"), "why": "fast_forward", "paths": ["src/y.rs"]}]),
    );
    assert!(
        g.failures[0]
            .hint
            .contains("can't be told from the lane's own"),
        "{}",
        g.failures[0].hint
    );
    env.dirty.push("m1");
    assert_eq!(
        uncovered_of(&gate_at(&mut s, &env, "m1")),
        json!([{"commit": sha("m1"), "why": "fast_forward", "paths": ["src/e.rs", "src/x.rs"]}]),
    );
}

/// A merge after the fast-forwarded head that kept its first parent's tree,
/// dropping its side's change, changed nothing against its first parent; it
/// is judged by its remerge before any diff, so it fails `fast_forward`
/// (an earlier build passed it on its empty first-parent diff).
#[test]
fn a_dirty_merge_with_no_first_parent_change_after_a_fast_forward_fails() {
    let dir = Scratch::new("ff-ours");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c3", vec!["src/x.rs"]);
    env.parents.insert("m1", Some("c3"));
    env.sides.insert("m1", "e1");
    env.paths.insert("e1", vec!["src/e.rs"]);
    env.dirty.push("m1");
    env.main_line = vec!["m1", "c3", "c2", "c1"];
    env.main_log = Some(vec!["m1", "c1"]);
    env.main = Some(vec!["m1"]);
    clean_round(&mut s, &env, "V1", ("c1", "c3"), Some("main"));
    clean_round_on(&mut s, &env, NODE_B, "V1", ("c1", "e1"), Some("main"));
    let uncovered = uncovered_of(&gate_at(&mut s, &env, "m1"));
    assert_eq!(uncovered[0]["commit"], sha("m1"));
    assert_eq!(uncovered[0]["why"], "fast_forward");
    assert!(
        uncovered[0]["paths"]
            .as_array()
            .is_some_and(|p| p.contains(&json!("src/e.rs"))),
        "{uncovered}"
    );
}

/// The walk's main base bounds a fast-forward only when the main tip the head
/// arrived on still holds it. Main took c2 when V1 opened over c2..c3, then
/// went back to c1 and fast-forwarded to c3, bringing c2 again: the reflog
/// shows c1 as the tip c3 arrived on, so the gate fails closed
/// (`StaleAnchor`). So does a head checked before it lands while main (the
/// local ref, whatever its upstream holds) is at c1, and one whose rewind
/// entry expired: the move that brought c3 in still names c1 as its start. A
/// reflog that can't show the arrival (a gap, a ref created holding c3, none
/// at all) fails closed too (`NoArrival`). An earlier build passed all of
/// them.
#[test]
fn a_stale_main_anchor_bounds_no_fast_forward() {
    let dir = Scratch::new("ff-stale");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/u.rs"]);
    env.paths.insert("c3", vec!["src/x.rs"]);
    env.main_line = vec!["c3", "c2", "c1"];
    clean_round(&mut s, &env, "V1", ("c2", "c3"), Some("main"));
    let stale = json!([{
        "commit": sha("c3"),
        "why": "linear_landing",
        "paths": [],
        "note": landing::Note::StaleAnchor(sha("c1")).text(),
    }]);
    for log in [vec!["c3", "c1", "c2", "c1"], vec!["c1"]] {
        env.main = Some(vec![log[0]]);
        env.main_log = Some(log);
        let g = gate_at(&mut s, &env, "c3");
        assert_eq!(uncovered_of(&g), stale);
        assert!(
            g.failures[0]
                .hint
                .contains("have the range from the tip it arrived on reviewed"),
            "{}",
            g.failures[0].hint
        );
    }
    // The rewind's entry expired: the newer ids alone read c2 as the tip c3
    // arrived on, but the move that brought c3 in started at c1, and that old
    // id is what the gate reads.
    env.main_log = None;
    env.main = Some(vec!["c3"]);
    env.main_moves = Some(vec![(Some("c1"), "c3"), (Some("c1"), "c2"), (None, "c1")]);
    assert_eq!(uncovered_of(&gate_at(&mut s, &env, "c3")), stale);
    // A move that already held c3 whose start no older entry ends at
    // (a gap in the log), a ref created holding c3, and no reflog at all
    // bound nothing.
    env.parents.insert("n1", Some("c3"));
    env.main_line = vec!["n1", "c3", "c2", "c1"];
    for (moves, tip) in [
        (Some(vec![(Some("c3"), "n1"), (Some("c1"), "c2")]), "n1"),
        (Some(vec![(None, "c3")]), "c3"),
        (None, "c3"),
    ] {
        env.main = Some(vec![tip]);
        env.main_moves = moves;
        assert_eq!(
            uncovered_of(&gate_at(&mut s, &env, "c3"))[0]["note"],
            json!(landing::Note::NoArrival.text())
        );
    }
    env.main_moves = None;
    env.main_line = vec!["c3", "c2", "c1"];
    // Main at c2 when c3 arrived: the anchor holds.
    env.main_log = Some(vec!["c3", "c2", "c1"]);
    env.main = Some(vec!["c3"]);
    let g = gate_at(&mut s, &env, "c3");
    assert!(g.ok(), "{:?}", g.failures);
    // The newest move didn't leave main where it is now (an
    // unlogged write, or deleted entries), so the log shows nothing.
    env.main = Some(vec!["n1"]);
    assert_eq!(
        uncovered_of(&gate_at(&mut s, &env, "c3"))[0]["note"],
        json!(landing::Note::NoArrival.text())
    );
}

/// Each landing is judged. V1's head c3 landed by main's merge aa, which
/// changed src/a.rs; V2 then reviewed d1 on top of aa, and main
/// fast-forwarded through d1 to bb, an unreviewed edit of src/b.rs. The merge
/// landing doesn't stand in for the fast-forward: bb fails `fast_forward`
/// (an earlier build passed it, as R4 reads only aa's paths).
#[test]
fn a_merge_landing_doesnt_cover_a_later_fast_forward() {
    let dir = Scratch::new("ff-after-merge");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/a.rs"]);
    env.parents.insert("aa", Some("c1"));
    env.sides.insert("aa", "c3");
    env.paths.insert("aa", vec!["src/a.rs"]);
    env.parents.insert("d1", Some("aa"));
    env.paths.insert("d1", vec!["src/c.rs"]);
    env.parents.insert("bb", Some("d1"));
    env.paths.insert("bb", vec!["src/b.rs"]);
    env.main_line = vec!["bb", "d1", "aa", "c1"];
    env.main_log = Some(vec!["bb", "aa", "c1"]);
    env.main = Some(vec!["bb"]);
    clean_round(&mut s, &env, "V1", ("c1", "c3"), Some("main"));
    clean_round(&mut s, &env, "V2", ("aa", "d1"), Some("main"));
    assert!(gate_at(&mut s, &env, "d1").ok());
    let g = gate_at(&mut s, &env, "bb");
    assert_eq!(
        uncovered_of(&g),
        json!([{"commit": sha("bb"), "why": "fast_forward", "paths": ["src/b.rs"]}]),
    );
    assert_eq!(g.landings.len(), 1, "{:?}", g.landings);
}

/// D3 (2026-11-24): a fast-forwarded head with no bound of its own is skipped
/// when a later head holds it, that later head is bounded, and the tip the
/// earlier head arrived on holds the later head's base. V1 (c1..c2) and V2
/// (c2..c3) anchor "first", as rounds opened before a main ref was set do,
/// and main fast-forwarded from c1 to c3 in one move: both heads fail. A
/// later code round over c1..c3, anchored on main (the usual route), bounds
/// c3, and c2 arrived on c1 too, so the gate passes. It must not skip c2 when
/// c2 arrived earlier, from c1, and the new round's base is c2: nothing
/// bounds what that move brought.
#[test]
fn a_later_bounded_head_covers_an_earlier_fast_forwarded_one() {
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/b.rs"]);
    env.main_line = vec!["c3", "c2", "c1"];
    env.main = Some(vec!["c3"]);
    let linear = |note: &str| {
        json!({"commit": sha(note), "why": "linear_landing", "paths": [],
               "note": landing::Note::Unanchored.text()})
    };
    let first_rounds = |s: &mut Store, env: &Fake| {
        clean_round(s, env, "V1", ("c1", "c2"), Some("first"));
        clean_round(s, env, "V2", ("c2", "c3"), None);
    };
    let dir = Scratch::new("ff-d3");
    let mut s = dir.store();
    env.main_log = Some(vec!["c3", "c1"]);
    first_rounds(&mut s, &env);
    assert_eq!(
        uncovered_of(&gate_at(&mut s, &env, "c3")),
        json!([linear("c2"), linear("c3")]),
    );
    allow_rounds(&mut s, 1);
    clean_round(&mut s, &env, "V3", ("c1", "c3"), Some("main"));
    let g = gate_at(&mut s, &env, "c3");
    assert!(g.ok(), "{:?}", g.failures);
    // c2 arrived first, from c1; the new round starts at c2.
    let dir = Scratch::new("ff-d3-not");
    let mut s = dir.store();
    env.main_log = Some(vec!["c3", "c2", "c1"]);
    first_rounds(&mut s, &env);
    allow_rounds(&mut s, 1);
    clean_round(&mut s, &env, "V3", ("c2", "c3"), Some("main"));
    assert_eq!(
        uncovered_of(&gate_at(&mut s, &env, "c3")),
        json!([linear("c2")])
    );
}

/// A merge the gate judges has every side's residue judged, not only the side
/// that brought the task's head. After H (c2) fast-forwarded, octopus f1
/// merges H, the task's other reviewed head A (e1) and U (a1), which nothing
/// reviewed. f1 lands A, and before F9 the gate judged it as A's two-parent
/// merge alone, so U was never read; it now fails as `residue`. An octopus
/// has no remerge, so f1 itself passes only when its tree is each parent's
/// (the fake's never is). The same holds for a merge landing straight from a
/// main tip (b1 over c1). Once another task's clean round covers U, U is no
/// longer listed.
#[test]
fn every_side_of_an_octopus_landing_is_judged() {
    let mut env = Fake::new();
    env.parents.insert("a1", Some("c1"));
    env.parents.insert("f1", Some("c2"));
    env.parents.insert("b1", Some("c1"));
    env.sides.insert("f1", "e1");
    env.sides.insert("b1", "e1");
    env.octopus.insert("f1", vec!["a1"]);
    env.octopus.insert("b1", vec!["a1"]);
    env.paths.insert("c2", vec!["src/h.rs"]);
    env.paths.insert("e1", vec!["src/a.rs"]);
    env.paths.insert("a1", vec!["src/u.rs"]);
    let u = json!({"commit": sha("a1"), "why": "residue", "paths": ["src/u.rs"]});
    let resolution =
        |m: &str, paths: &[&str]| json!({"commit": sha(m), "why": "resolution", "paths": paths});
    // After a fast-forward of H.
    env.main_line = vec!["f1", "c2", "c1"];
    env.main = Some(vec!["f1"]);
    env.main_log = Some(vec!["f1", "c1"]);
    let dir = Scratch::new("ff-octopus");
    let mut s = dir.store();
    clean_round(&mut s, &env, "V1", ("c1", "c2"), Some("main"));
    clean_round(&mut s, &env, "V2", ("c1", "e1"), None);
    let f1 = resolution("f1", &["src/a.rs", "src/h.rs", "src/u.rs"]);
    assert_eq!(uncovered_of(&gate_at(&mut s, &env, "f1")), json!([u, f1]));
    clean_round_on(&mut s, &env, NODE_B, "V1", ("c1", "a1"), Some("main"));
    assert_eq!(uncovered_of(&gate_at(&mut s, &env, "f1")), json!([f1]));
    // A merge landing from main's tip.
    env.main_line = vec!["b1", "c1"];
    env.main = Some(vec!["b1"]);
    env.main_log = Some(vec!["b1", "c1"]);
    let dir = Scratch::new("octopus-landing");
    let mut s = dir.store();
    clean_round(&mut s, &env, "V1", ("c1", "e1"), Some("main"));
    let b1 = resolution("b1", &["src/a.rs", "src/u.rs"]);
    assert_eq!(uncovered_of(&gate_at(&mut s, &env, "b1")), json!([u, b1]));
    clean_round_on(&mut s, &env, NODE_B, "V1", ("c1", "a1"), Some("main"));
    assert_eq!(uncovered_of(&gate_at(&mut s, &env, "b1")), json!([b1]));
}

/// A fast-forward no main-anchored walk bounds still fails closed as
/// `linear_landing`, its note and the hint saying why: a round after an
/// unreviewed commit between the main base and the head (a gap no walk
/// crosses), and a head the judged commit's first-parent line doesn't hold as
/// far as it is read, whose hint names the read, not a missing anchor.
#[test]
fn an_unbounded_fast_forward_fails_closed_with_a_note() {
    let mut env = Fake::new();
    // V1 reviews c1..c2 from main; c3 is unreviewed; V2 reviews c3..d1.
    env.parents.insert("d1", Some("c3"));
    env.paths.insert("c3", vec!["src/u.rs"]);
    env.paths.insert("d1", vec!["src/x.rs"]);
    env.main_line = vec!["d1", "c3", "c2", "c1"];
    env.main_log = Some(vec!["d1", "c1"]);
    env.main = Some(vec!["d1"]);
    let unbounded = |s: &mut Store, env: &Fake, head: &str, note: landing::Note| {
        let g = gate_at(s, env, "d1");
        assert_eq!(
            uncovered_of(&g),
            json!([{"commit": sha(head), "why": "linear_landing", "paths": [], "note": note.text()}]),
        );
        assert!(
            g.failures[0].hint.contains(note.remedy()),
            "{}",
            g.failures[0].hint
        );
        g.failures[0].hint.clone()
    };
    let dir = Scratch::new("ff-gap");
    let mut s = dir.store();
    clean_round(&mut s, &env, "V1", ("c1", "c2"), Some("main"));
    clean_round(&mut s, &env, "V2", ("c3", "d1"), None);
    // V1's own fast-forward names the gap: c3, after its head.
    let g = gate_at(&mut s, &env, "d1");
    assert_eq!(
        uncovered_of(&g),
        json!([
            {"commit": sha("c3"), "why": "fast_forward", "paths": ["src/u.rs"]},
            {
                "commit": sha("d1"),
                "why": "linear_landing",
                "paths": [],
                "note": landing::Note::Unanchored.text(),
            },
        ]),
    );
    // V2 alone, with no anchored walk.
    let dir = Scratch::new("ff-unanchored");
    let mut s = dir.store();
    clean_round(&mut s, &env, "V1", ("c3", "d1"), None);
    unbounded(&mut s, &env, "d1", landing::Note::Unanchored);
    // V1 alone, anchored on main, judged past its head at d1, whose
    // first-parent line as read doesn't hold it.
    let dir = Scratch::new("ff-off-line");
    let mut s = dir.store();
    env.main_line = vec!["d1"];
    clean_round(&mut s, &env, "V1", ("c1", "c2"), Some("main"));
    let hint = unbounded(&mut s, &env, "c2", landing::Note::OffLine);
    assert!(!hint.contains("no walk"), "{hint}");
}

/// The final round among many is found with one batched history read, never a
/// check per pair of heads.
#[test]
fn the_final_round_among_many_takes_one_history_read() {
    let dir = Scratch::new("many-rounds");
    let mut s = dir.store();
    let mut env = Fake::new();
    // A line of 200 commits after c3, each a round's head.
    let names: Vec<&'static str> = (0..200)
        .map(|i| &*Box::leak(format!("d{i:03x}").into_boxed_str()))
        .collect();
    let mut prev = "c3";
    for n in &names {
        env.parents.insert(n, Some(prev));
        prev = n;
    }
    allow_rounds(&mut s, names.len() - DEFAULT_ROUND_CAP);
    for (i, n) in names.iter().enumerate() {
        let base = if i == 0 { "c3" } else { names[i - 1] };
        round(&mut s, base, n, &format!("m{i}"));
    }
    {
        let tx = s.conn.transaction().expect("tx");
        tx.execute(
            "UPDATE entries SET state = 'closed' WHERE kind = 'review'",
            [],
        )
        .expect("close");
        tx.commit().expect("commit");
    }
    let entries = s
        .entries(&node(NODE_A).uuid, &Filter::default())
        .expect("list");
    let rounds = rounds_in(&entries, true);
    assert_eq!(rounds.len(), 200);
    env.checks.set(0);
    let last = final_round(&rounds, &sha(names[199]), &env)
        .expect("final")
        .expect("a round");
    assert_eq!(last.head, sha(names[199]));
    assert_eq!(env.walks.get(), 1);
    assert_eq!(env.checks.get(), 0, "no per-head ancestry check");
}

#[test]
fn stale_settle() {
    let dir = Scratch::new("stale-settle");
    let mut s = dir.store();
    let mut env = Fake::new();
    let link = node(NODE_A);
    let reqs = [requirement("R1")];
    let at = sha("c3");
    let settle = Settle {
        node: &link,
        requirements: &reqs,
        at: &at,
        revision: "first",
        changeset: None,
        reason: None,
    };
    let op = json!({"op": "req", "req": "R1", "state": "waived", "text": "later"});
    run(&mut s, "human:person", Person, op.clone()).expect("waiver");
    let tx = s.conn.transaction().expect("tx");
    settle_in(&tx, "worker", &settle, &env).expect("settle");
    tx.commit().expect("commit");
    let past = s.ledger_settles(&link).expect("receipt");
    let mut changed = reqs.clone();
    changed[0].digest = "R1-edited".into();
    let next = Settle {
        requirements: &changed,
        revision: "second",
        ..settle
    };
    for candidate in [&next, &settle] {
        if candidate.revision == "first" {
            // A legacy row has no binding even when its id matches.
            s.conn
                .execute(
                    "UPDATE entries SET data = json_remove(data, '$.requirement_digest')",
                    [],
                )
                .expect("legacy");
        }
        let tx = s.conn.transaction().expect("tx");
        let Err(SettleError::Gate(g)) = settle_in(&tx, "worker", candidate, &env) else {
            panic!("expected stale verdict to block settlement");
        };
        assert_eq!(g.failures[0].items, ["R1"]);
        tx.rollback().expect("rollback");
        assert_eq!(s.ledger_settles(&link).expect("history"), past);
        let section = s
            .ledger_section(&link, candidate.requirements)
            .expect("read");
        assert!(
            section
                .expect("ledger")
                .contains("- R1 unverified (stale waived")
        );
    }
    env.terms = "edited";
    let mut fresh = op;
    fresh["text"] = json!("accepted the edit");
    run_env(&mut s, &env, "human:person", Person, fresh).expect("fresh waiver");
    let tx = s.conn.transaction().expect("tx");
    settle_in(&tx, "worker", &next, &env).expect("settle");
    tx.commit().expect("commit");
    let records = s.ledger_settles(&link).expect("receipts");
    assert_eq!(records[1], past[0]);
    assert_eq!(
        records[0]["requirements"][0]["requirement_digest"],
        "R1-edited"
    );
    s.verify_log().expect("intact history");
}

#[test]
fn audit_terms() {
    let dir = Scratch::new("audit-terms");
    let mut s = dir.store();
    let link = node(NODE_A);
    for req in ["R1", "R2"] {
        let op = json!({"op": "req", "req": req, "state": "waived", "text": "later"});
        run(&mut s, "human:person", Person, op).expect("waived");
    }
    let issue = json!({"op": "add", "kind": "issue", "title": "defer", "requirement": ["R1"]});
    run(&mut s, "worker", Worker, issue).expect("issue");
    let mut env = Fake::new();
    env.terms = "changed";
    let accept = json!({"op": "residual", "entry": "I1", "text": "new scope"});
    run_env(&mut s, &env, "human:person", Person, accept).expect("accepted");
    let keys = [RequirementKey {
        id: "R1".into(),
        digest: "R1-changed".into(),
    }];
    let section = s
        .ledger_section(&link, &keys)
        .expect("section")
        .expect("text");
    assert!(section.contains("- R1 unverified (stale waived R1-original)"));
    assert!(section.contains("- R2 waived (retired R2-original)"));
    let settle = Settle {
        node: &link,
        requirements: &keys,
        at: &sha("c3"),
        revision: "second",
        changeset: None,
        reason: None,
    };
    let tx = s.conn.transaction().expect("tx");
    settle_in(&tx, "worker", &settle, &env).expect("residual covers new terms");
    tx.commit().expect("commit");
    let records = s.ledger_settles(&link).expect("receipts");
    let rows = &records[0]["requirements"];
    assert_eq!(rows[0]["state"], "unverified");
    assert_eq!(rows[0]["requirement_digest"], "R1-changed");
    for (i, status) in [(1, "stale"), (2, "retired")] {
        assert_eq!(rows[i]["status"], status);
        assert_eq!(rows[i]["state"], "waived");
        assert_eq!(rows[i]["requirement_digest"], format!("R{i}-original"));
    }
}

#[test]
fn verdict_retry() {
    let dir = Scratch::new("verdict-binding");
    let mut s = dir.store();
    let mut env = Fake::new();
    round(&mut s, "c1", "c3", "request");
    let verdict = json!({"op": "review.verdict", "req": "R1", "state": "met", "at": "c3"});
    let apply = |s: &mut Store, env: &Fake| {
        run_env(s, env, "rev", Reviewer, verdict.clone())
            .expect("verdict")
            .changed
    };
    assert_eq!(apply(&mut s, &env).len(), 2);
    assert!(apply(&mut s, &env).is_empty());
    env.terms = "edited";
    let mut fresh = verdict.clone();
    fresh["text"] = json!("reviewed the edit");
    let changed = run_env(&mut s, &env, "rev", Reviewer, fresh.clone());
    assert!(matches!(changed, Err(EntryError::StaleRequirement { .. })));
    let close = json!({"op": "review.complete", "round": "V1",
        "range": "c1..c3", "verdict": "clean"});
    run_env(&mut s, &env, "rev", Reviewer, close).expect("close");
    env.round_terms[0].digest = "R1-edited".into();
    open_from(&mut s, &env, "orchestrator", &["rev"], "m2", ("c1", "c3"));
    // Someone else has already reached the same conclusion on the edit.
    run_env(
        &mut s,
        &env,
        "human:person",
        Person,
        json!({"op": "req", "req": "R1", "state": "met"}),
    )
    .expect("independent verdict");
    let replay = run_env(&mut s, &env, "rev", Reviewer, verdict.clone());
    assert!(matches!(replay, Err(EntryError::StaleRequirement { .. })));
    run_env(&mut s, &env, "rev", Reviewer, fresh.clone()).expect("new review");
    // An older round with no snapshot cannot authorize even a first verdict.
    let legacy = "UPDATE entries SET data = json_remove(data, '$.requirement_digests')
                  WHERE entry_id = 'V2'";
    assert_eq!(s.conn.execute(legacy, []).expect("legacy round"), 1);
    let mut other = verdict;
    other["req"] = json!("R2");
    let first = run(&mut s, "rev", Reviewer, other);
    assert!(matches!(first, Err(EntryError::StaleRequirement { .. })));
    env.terms = "again";
    let replay = run_env(&mut s, &env, "rev", Reviewer, fresh);
    assert!(matches!(replay, Err(EntryError::StaleRequirement { .. })));
    let sql = "SELECT json_extract(l.record, '$.body.snapshot.requirement_digest')
               FROM entry_events ev JOIN log l ON l.seq = ev.log_seq
               WHERE ev.entry_id = 'R1' ORDER BY ev.seq";
    let mut stmt = s.conn.prepare(sql).expect("query");
    let history = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .expect("digests")
        .collect::<Result<Vec<_>, _>>()
        .expect("snapshots");
    let old = "R1-original";
    let next = "R1-edited";
    assert_eq!(history, [old, old, next, next]);
}

#[test]
fn req_replay() {
    for state in ["met", "waived"] {
        let dir = Scratch::new("req-replay");
        let mut s = dir.store();
        let mut env = Fake::new();
        let mut op = json!({"op": "req", "req": "R1", "state": state, "text": "ok"});
        run_env(&mut s, &env, "human:person", Person, op.clone()).expect("first");
        env.terms = "new";
        let result = run_env(&mut s, &env, "human:person", Person, op.clone());
        assert!(matches!(result, Err(EntryError::StaleRequirement { .. })));
        assert_eq!(entry_a(&s, "R1").requirement_digest(), Some("R1-original"));
        op["text"] = json!("reviewed again");
        run_env(&mut s, &env, "human:person", Person, op).expect("fresh");
        assert_eq!(entry_a(&s, "R1").requirement_digest(), Some("R1-new"));
    }
}

#[test]
fn receipt_replay() {
    let dir = Scratch::new("receipt-binding");
    let mut s = dir.store();
    let tx = s.conn.transaction().expect("tx");
    let link = node(NODE_A);
    let op = op(json!({"op": "req", "req": "R1", "state": "met"}));
    let relay = |env: &Fake, message: &str| -> Result<usize, EntryError> {
        let change = Change {
            op: &op,
            actor: "coordinator",
            class: Coordinator,
            node: Some(&link),
            message: Some(message),
            turn: None,
            now_ms: 1,
        };
        let mut changed = Vec::new();
        super::reqs::req_change(
            &tx,
            &link,
            "R1",
            ReqState::Met,
            Some(sha("c3")),
            None,
            Some(&json!({"reviewer": "rev", "message": message})),
            &change,
            env,
            &mut changed,
        )?;
        Ok(changed.len())
    };
    let mut env = Fake::new();
    assert_eq!(relay(&env, "m1").expect("first"), 2);
    assert_eq!(relay(&env, "m1").expect("retry"), 0);
    env.terms = "edited";
    assert!(matches!(relay(&env, "m1"), Err(EntryError::BadOp(_))));
    assert_eq!(relay(&env, "m2").expect("fresh verdict"), 1);
    env.terms = "";
    relay(&env, "old").expect("unbound receipt");
    env.terms = "new";
    let error = relay(&env, "old").expect_err("legacy replay");
    assert_eq!(error.code(), Some("entry.bad_transition"));
    assert!(error.to_string().contains("send a new receipt"));
    assert_eq!(relay(&env, "m3").expect("new receipt"), 1);
}

#[test]
fn stale_refusals() {
    let dir = Scratch::new("stale-refusals");
    let mut s = dir.store();
    let mut env = Fake::new();
    let link = node(NODE_A);
    let unmet = json!({"op": "req", "req": "R1", "state": "unmet", "at": "c2"});
    run_env(&mut s, &env, "rev", Reviewer, unmet).expect("review");
    let mut key = requirement("R1");
    for terms in ["changed", "original"] {
        env.terms = terms;
        key.digest = format!("R1-{terms}");
        if terms == "original" {
            let sql = "UPDATE entries SET data = json_remove(data, '$.requirement_digest')";
            s.conn.execute(sql, []).expect("legacy");
        }
        let reqs = &[key.clone(), requirement("R2")];
        let gate = s
            .entry_gate(&link.uuid, reqs, &sha("c3"), &env)
            .expect("gate");
        assert_eq!(gate.failures[0].reason, "requirements_open");
        assert_eq!(gate.failures[0].items, ["R1", "R2"]);
        assert!(gate.failures[0].hint.contains("(R1)"));
        assert!(gate.failures[0].hint.contains("a reviewer marks"));
        assert!(gate.failures[0].hint.contains("fresh disposition"));
        let op = json!({"op": "attest", "entry": "R1", "at": "c3", "commits": ["c3"]});
        let err = run_env(&mut s, &env, "w", Worker, op).expect_err("stale");
        assert_eq!(err.code(), Some("entry.bad_transition"));
        assert!(err.to_string().contains("fresh disposition"));
        assert!(!entry_a(&s, "R1").data.contains_key("attested"));
    }
}

#[test]
fn delegated_terms() {
    let dir = Scratch::new("delegated-terms");
    let mut s = dir.store();
    let mut env = Fake::new();
    let waive = |ruling: &str| {
        json!({"op": "req", "req": "R1", "state": "waived", "text": ruling,
            "for": "human:person", "ruling": ruling})
    };
    run_outside(&mut s, "lead", Coordinator, waive("original"), &env).expect("waiver");
    assert_eq!(entry_a(&s, "R1").data["delegated"][0]["ruling"], "original");
    env.terms = "edited";
    let met = json!({"op": "req", "req": "R1", "state": "met"});
    run_env(&mut s, &env, "rev", Reviewer, met).expect("new verdict");
    assert!(!entry_a(&s, "R1").data.contains_key("delegated"));
    for terms in ["third", "fourth"] {
        env.terms = terms;
        run_outside(&mut s, "lead", Coordinator, waive(terms), &env).expect("new waiver");
        let entry = entry_a(&s, "R1");
        let kept = entry.data["delegated"].as_array().expect("ruling");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["ruling"], terms);
    }
}

#[test]
fn residual_scope() {
    let dir = Scratch::new("residual-binding");
    let mut s = dir.store();
    let mut env = Fake::new();
    let uuid = node(NODE_A).uuid;
    let mut reqs = [requirement("R1"), requirement("R2")];
    let gate = |s: &Store, reqs: &[RequirementKey], env: &Fake| {
        s.entry_gate(&uuid, reqs, &sha("c3"), env).expect("gate")
    };
    let issue = json!({"op": "add", "kind": "issue", "title": "later", "requirement": ["R1"]});
    run(&mut s, "worker", Worker, issue).expect("issue");
    for entry in ["I1", "R2"] {
        let accept = json!({"op": "residual", "entry": entry, "text": "later"});
        run(&mut s, "human:person", Person, accept).expect("residual");
    }
    assert!(gate(&s, &reqs, &env).ok());
    env.terms = "edited";
    for r in &mut reqs {
        r.digest = format!("{}-edited", r.id);
    }
    let stale = gate(&s, &reqs, &env);
    assert_eq!(stale.failures[0].items, ["R1", "R2"]);
    assert!(stale.failures[0].hint.contains("R1, R2"));
    for entry in ["R1", "R2"] {
        let accept = json!({"op": "residual", "entry": entry, "text": "new terms"});
        run_env(&mut s, &env, "human:person", Person, accept).expect("new waiver");
    }
    assert!(gate(&s, &reqs, &env).ok());
}

/// A failing gate writes nothing. A passing one records what it checked.
#[test]
fn a_settle_checks_the_gate_and_records_what_it_settled() {
    let dir = Scratch::new("settle");
    let mut s = dir.store();
    let env = Fake::new();
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "bad", "severity": "blocker"}),
    )
    .expect("add");
    let link = node(NODE_A);
    let reqs = [requirement("R1")];
    let at = sha("c3");
    let settle = Settle {
        node: &link,
        requirements: &reqs,
        at: &at,
        revision: "sha256:rev",
        changeset: Some("cs-1"),
        reason: Some("Batch 60, gate passed"),
    };
    let log_before: i64 = s
        .conn
        .query_row("SELECT COUNT(*) FROM log", [], |r| r.get(0))
        .expect("log");
    {
        let tx = s.conn.transaction().expect("tx");
        match settle_in(&tx, "w", &settle, &env) {
            Err(SettleError::Gate(g)) => {
                let reasons: Vec<&str> = g.failures.iter().map(|f| f.reason).collect();
                assert_eq!(reasons, vec!["findings_open", "requirements_open"]);
            }
            other => panic!("expected a gate failure: {other:?}"),
        }
    }
    let log_after: i64 = s
        .conn
        .query_row("SELECT COUNT(*) FROM log", [], |r| r.get(0))
        .expect("log");
    assert_eq!(log_before, log_after, "nothing written");
    assert!(s.ledger_settles(&link).expect("settles").is_empty());
    assert!(
        s.ledger_reads()
            .expect("before settlement")
            .settles(&link.uuid)
            .is_empty()
    );
    run_env(
        &mut s,
        &env,
        "human:peer",
        Person,
        json!({"op": "residual", "entry": "F1", "text": "accepted"}),
    )
    .expect("residual");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R1", "state": "met"}),
    )
    .expect("met");
    {
        let tx = s.conn.transaction().expect("tx");
        let gate = settle_in(&tx, "w", &settle, &env).expect("settles");
        assert!(gate.ok());
        tx.commit().expect("commit");
    }
    let records = s.ledger_settles(&link).expect("settles");
    assert_eq!(records[0]["reason"], "Batch 60, gate passed");
    assert_eq!(
        s.ledger_reads()
            .expect("fresh settlement")
            .settles(&link.uuid),
        records
    );
    assert_eq!(records.len(), 1);
    let r = &records[0];
    assert_eq!(r["node"], json!(NODE_A));
    assert_eq!(r["at"], json!(at));
    assert_eq!(r["revision"], json!("sha256:rev"));
    assert_eq!(r["changeset"], json!("cs-1"));
    assert_eq!(r["range"], Value::Null);
    assert!(r["upto"].as_u64().is_some_and(|u| u > 0));
    assert_eq!(r["entries"][0]["id"], json!("F1"));
    assert_eq!(r["entries"][0]["state"], json!("residual"));
    assert_eq!(
        r["requirements"],
        json!([{"id": "R1", "state": "met", "sha": null, "requirement_digest": "R1-original"}])
    );
    // Another node's settle isn't this one's.
    assert!(s.ledger_settles(&node(NODE_B)).expect("other").is_empty());
    // A retry can settle without resupplying a reason. The original
    // annotation stays visible on the ledger.
    let tx = s.conn.transaction().expect("tx");
    settle_in(
        &tx,
        "w",
        &Settle {
            reason: None,
            ..settle
        },
        &env,
    )
    .expect("settles");
    tx.commit().expect("commit");
    let state_only = Filter {
        state: Some("unverified".into()),
        ..Filter::default()
    };
    let named = NodeSet::Named(std::slice::from_ref(&link));
    let pending = s
        .entry_lists_for_projection(named, &state_only)
        .expect("before projection");
    assert!(pending[0].done_reason.is_none());
    assert!(pending[0].entries.iter().any(|e| e.id == "R1"));
    let listed = s
        .entry_lists(NodeSet::Named(&[link]), &Filter::default())
        .expect("entries");
    assert_eq!(
        listed[0].done_reason.as_deref(),
        Some("Batch 60, gate passed")
    );
    s.verify_log().expect("the chain holds");
}

/// A reviewer's requirement verdict is refused, naming both heads,
/// when its checkout's HEAD isn't the head its request names; the
/// same verdict from that head is recorded.
#[test]
fn a_verdict_from_another_checkout_head_is_refused() {
    let dir = Scratch::new("verdict-head");
    let mut s = dir.store();
    let mut env = Fake::new();
    round(&mut s, "c1", "c3", "m1");
    let verdict = json!({"op": "review.verdict", "req": "R1", "state": "met", "at": "c3"});
    env.checkout = Checkout::At("c2");
    match run_env(&mut s, &env, "rev", Reviewer, verdict.clone()) {
        Err(e @ EntryError::HeadMismatch { .. }) => {
            assert_eq!(e.code(), Some("entry.head_mismatch"));
            assert_eq!(
                e.data(),
                json!({"entry": format!("{NODE_A}#R1"), "request_head": sha("c3"),
                    "checkout_head": sha("c2")})
            );
            let text = e.to_string();
            assert!(
                text.contains(&sha("c3")) && text.contains(&sha("c2")),
                "{text}"
            );
        }
        other => panic!("not a head mismatch: {other:?}"),
    }
    // A checkout that can't be read refuses too, never passes.
    env.checkout = Checkout::Unreadable;
    assert_eq!(
        code(run_env(&mut s, &env, "rev", Reviewer, verdict.clone())),
        "entry.git"
    );
    env.checkout = Checkout::At("c3");
    let applied = run_env(&mut s, &env, "rev", Reviewer, verdict).expect("at the head");
    assert!(!applied.changed.is_empty());
}

/// A reviewer's verify and round completion are refused, naming both
/// heads, from a checkout at another head than the one they name, and
/// fail closed when it can't be read; a person's are never checked.
#[test]
fn a_verify_or_completion_from_another_checkout_head_is_refused() {
    let dir = Scratch::new("complete-head");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.trees
        .insert(("c1", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    env.trees
        .insert(("c3", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    {
        let tx = s.conn.transaction().expect("tx");
        open_review_from_mail_in(
            &tx,
            &node(NODE_A),
            "review",
            (&sha("c1"), &sha("c3")),
            &["rev".into(), "lead".into()],
            "orchestrator",
            "m1",
            1,
            Some("first"),
            &Default::default(),
            RoundKind::Code,
            None,
            &Fake::new(),
        )
        .expect("round");
        tx.commit().expect("commit");
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "fixer",
        Person,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    let verify = json!({"op": "verify", "entry": "F1", "at": "c3"});
    let complete =
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"});
    // From a stale checkout, both are refused naming both heads.
    env.checkout = Checkout::At("c2");
    for (op, entry) in [(verify.clone(), "F1"), (complete.clone(), "V1")] {
        match run_env(&mut s, &env, "rev", Reviewer, op) {
            Err(e @ EntryError::HeadMismatch { .. }) => {
                assert_eq!(e.code(), Some("entry.head_mismatch"));
                assert_eq!(
                    e.data(),
                    json!({"entry": format!("{NODE_A}#{entry}"), "request_head": sha("c3"),
                        "checkout_head": sha("c2")})
                );
                let text = e.to_string();
                assert!(
                    text.contains(&sha("c3")) && text.contains(&sha("c2")),
                    "{text}"
                );
            }
            other => panic!("not a head mismatch: {other:?}"),
        }
    }
    assert_eq!(state(&s, "F1"), "fixed");
    assert_eq!(state(&s, "V1"), "requested");
    // A checkout that can't be read refuses too, never passes.
    env.checkout = Checkout::Unreadable;
    assert_eq!(
        code(run_env(&mut s, &env, "rev", Reviewer, verify.clone())),
        "entry.git"
    );
    assert_eq!(
        code(run_env(&mut s, &env, "rev", Reviewer, complete.clone())),
        "entry.git"
    );
    // A person's completion isn't checked: it may come from anywhere.
    run_env(&mut s, &env, "lead", Person, complete.clone()).expect("a person's");
    // At the head, the reviewer's verify and completion are recorded.
    env.checkout = Checkout::At("c3");
    run_env(&mut s, &env, "rev", Reviewer, verify).expect("verify at the head");
    assert_eq!(state(&s, "F1"), "verified");
    run_env(&mut s, &env, "rev", Reviewer, complete).expect("complete at the head");
    assert_eq!(state(&s, "V1"), "closed");
}

/// `review.finding` opens a finding only on a node with an open review
/// round naming the actor itself: none before the round, none for a
/// reviewer it doesn't name, none once it's closed, each refused with
/// `entry.not_allowed` and nothing added. The finding it opens is
/// `add`'s, by the same class rule (a worker the round names is still
/// refused), and backs a `findings` verdict.
#[test]
fn a_review_finding_needs_an_open_round_naming_the_actor() {
    let dir = Scratch::new("review-finding");
    let mut s = dir.store();
    let env = Fake::new();
    let finding = |title: &str| {
        json!({"op": "review.finding", "title": title, "severity": "major",
            "anchor": "src/a.rs:3"})
    };
    let findings = |s: &Store| {
        s.entry_lists(NodeSet::Named(&[node(NODE_A)]), &Filter::default())
            .expect("entries")[0]
            .entries
            .iter()
            .filter(|e| e.kind == Kind::Finding)
            .count()
    };
    let refused = |r: Result<Applied, EntryError>| match r {
        Err(e @ (EntryError::NotAllowed { .. } | EntryError::NotAllowedOnNode { .. })) => {
            assert_eq!(e.code(), Some("entry.not_allowed"));
            assert!(e.to_string().contains("names you"), "{e}");
        }
        other => panic!("not refused: {other:?}"),
    };
    refused(run_env(&mut s, &env, "rev", Reviewer, finding("early")));
    round(&mut s, "c1", "c3", "m1");
    refused(run_env(
        &mut s,
        &env,
        "rev2",
        Reviewer,
        finding("not asked"),
    ));
    assert_eq!(findings(&s), 0, "nothing added");
    // The class rule is `add`'s: a round naming a worker doesn't let it
    // open a finding.
    {
        let tx = s.conn.transaction().expect("tx");
        open_review_from_mail_in(
            &tx,
            &node(NODE_A),
            "review",
            (&sha("c1"), &sha("c3")),
            &["wrk".into()],
            "orchestrator",
            "m2",
            1,
            Some("first"),
            &Default::default(),
            RoundKind::Code,
            None,
            &Fake::new(),
        )
        .expect("round");
        tx.commit().expect("commit");
    }
    assert_eq!(
        code(run_env(&mut s, &env, "wrk", Worker, finding("a worker's"))),
        "entry.not_allowed"
    );
    run_env(&mut s, &env, "rev", Reviewer, finding("Retry never stops")).expect("named");
    assert_eq!(findings(&s), 1);
    assert_eq!(state(&s, "F1"), "open");
    let complete =
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "findings"});
    run_env(&mut s, &env, "rev", Reviewer, complete).expect("backed by the finding");
    assert_eq!(state(&s, "V1"), "closed");
    refused(run_env(&mut s, &env, "rev", Reviewer, finding("late")));
    assert_eq!(findings(&s), 1);
}

/// A findings verdict needs a finding the completing
/// reviewer opened, reopened or seconded since the round opened.
#[test]
fn a_findings_verdict_is_backed() {
    let dir = Scratch::new("verdict");
    let mut s = dir.store();
    let env = Fake::new();
    run_env(&mut s, &env, "rev", Reviewer, finding("before")).expect("before the round");
    round(&mut s, "c1", "c3", "m1");
    let findings =
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "findings"});
    assert_eq!(
        code(run_env(&mut s, &env, "rev", Reviewer, findings.clone())),
        "entry.verdict_unbacked"
    );
    // Another reviewer's finding backs nothing of rev's.
    run_env(&mut s, &env, "rev3", Reviewer, finding("theirs")).expect("theirs");
    assert_eq!(
        code(run_env(&mut s, &env, "rev", Reviewer, findings.clone())),
        "entry.verdict_unbacked"
    );
    // Seconding the earlier finding backs it.
    run_env(&mut s, &env, "rev", Reviewer, finding("before")).expect("second");
    run_env(&mut s, &env, "rev", Reviewer, findings).expect("backed");
}

#[test]
fn the_node_text_drops_status_updated_and_the_ledger() {
    let a = b"---\nid: x\nstatus: todo\nupdated: 1\n---\n# Body\n\nText.\n";
    let b = b"---\nid: x\nstatus: done\nupdated: 2\n---\n# Body\n\nText.\n# Ledger\n\n<!-- mdkg:ledger begin upto=3 -->\n- F1 major verified\n<!-- mdkg:ledger end -->\n";
    assert_eq!(node_revision_text(a), node_revision_text(b));
    let c = b"---\nid: x\nstatus: done\n---\n# Body\n\nText changed.\n";
    assert_ne!(node_revision_text(a), node_revision_text(c));
    // Only the writer's own rendering is stripped: an appended requirement
    // line, a lower heading or a line outside the markers keeps the section
    // in the comparison.
    let ledger = "# Ledger\n\n<!-- mdkg:ledger begin upto=7 -->\n- F1 major verified@0123456789ab by rev: Title (src/a.rs:3)\n- R2 met@0123456789ab by rev\n- R3 waived by human:peer: later\n- \u{2026} 4 more: mdkg entry list task-x\n<!-- mdkg:ledger end -->\n";
    let d = format!("# Body\nText.\n{ledger}");
    assert_eq!(
        node_revision_text(d.as_bytes()),
        b"# Body\nText.\n".to_vec()
    );
    for appended in [
        "- R1: the system shall do something unreviewed\n",
        "## More\n",
        "Text.\n",
    ] {
        let inside = d.replacen(
            "<!-- mdkg:ledger end -->",
            &format!("{appended}<!-- mdkg:ledger end -->"),
            1,
        );
        assert_eq!(
            node_revision_text(inside.as_bytes()),
            inside.as_bytes().to_vec(),
            "{appended}"
        );
        let after = format!("{d}{appended}");
        assert_eq!(
            node_revision_text(after.as_bytes()),
            after.as_bytes().to_vec(),
            "{appended}"
        );
    }
    let unmarked = b"# Body\n# Ledger\n- F1 major\n";
    assert_eq!(node_revision_text(unmarked), unmarked.to_vec());
    // Only the last level-one heading can be the writer's section:
    // one followed by another, ATX or setext, strips nothing.
    for kept in [
        &b"# Ledger\n- F1\n# After\nkept\n"[..],
        b"# Ledger\n- F1\n   # Indented after\nkept\n",
        b"# Ledger\n- F1\nAfter\n=====\nkept\n",
    ] {
        assert_eq!(node_revision_text(kept), kept.to_vec());
    }
    // Two candidates strip nothing.
    let two = b"# Body\n# Ledger\n- R1: reviewed text\n# Ledger\n- F1\n";
    assert_eq!(node_revision_text(two), two.to_vec());
    // Never fenced or indented.
    for kept in [&b"```\n# Ledger\n```\n"[..], b"x\n # Ledger\n- F1\n"] {
        assert_eq!(node_revision_text(kept), kept.to_vec());
    }
    // A three-backtick line inside a four-backtick block is fenced text, so a
    // quoted `# Ledger` after it hides nothing; a tilde run never closes a
    // backtick fence.
    let f = b"````\n```\n# Ledger\nreviewed change\n````\n# After\n";
    assert_eq!(node_revision_text(f), f.to_vec());
    let g = b"```\n~~~\n# Ledger\nx\n```\n";
    assert_eq!(node_revision_text(g), g.to_vec());
    // A closing run may be longer, but not followed by text.
    let h = format!("```\n```rust\n# Ledger\nx\n`````\n{ledger}");
    assert_eq!(
        node_revision_text(h.as_bytes()),
        b"```\n```rust\n# Ledger\nx\n`````\n".to_vec()
    );
    // The reviewer's case: a ledger heading inside an HTML comment never
    // strips text that isn't the writer's, so a change to R1 after it shows.
    // Comments aren't tracked: the commented `# Ledger` counts, and `# Other`
    // after it is the last heading.
    let reviewed =
        b"# Overview\n<!--\n# Ledger\n-->\n## Requirements\n- R1: reviewed text\n# Other\n";
    let changed =
        b"# Overview\n<!--\n# Ledger\n-->\n## Requirements\n- R1: changed text\n# Other\n";
    assert_ne!(node_revision_text(reviewed), node_revision_text(changed));
    assert_eq!(node_revision_text(reviewed), reviewed.to_vec());
    // A comment opened mid-line hides nothing, and a tail that isn't
    // the grammar keeps the whole text; one opened and closed on its
    // line, or quoted in a code span, is just text before the section.
    let mid = b"Text <!-- note\n# Ledger\n-->\n";
    assert_eq!(node_revision_text(mid), mid.to_vec());
    let closed = format!("Text <!-- note --> and `<!--`\n{ledger}");
    assert_eq!(
        node_revision_text(closed.as_bytes()),
        b"Text <!-- note --> and `<!--`\n".to_vec()
    );
}

/// Escaped comment text, a tab-indented fence or an over-indented closing
/// fence between `# Ledger` and a real `# Requirements` strips nothing, since
/// the tail isn't plainly the writer's grammar; so a change to R1 shows.
/// Before the section, a misread can strip only writer-grammar lines.
#[test]
fn misread_markdown_after_the_ledger_heading_strips_nothing() {
    let grammar =
        "<!-- mdkg:ledger begin upto=1 -->\n- F1 major verified\n<!-- mdkg:ledger end -->\n";
    for between in [
        "\\<!-- literal\n",
        "\t```\n",
        "```\n    ```\n",
        "~~~\n     ~~~\n",
    ] {
        for shape in [
            format!("# Body\nText.\n# Ledger\n{between}# Requirements\n- R1: reviewed\n"),
            format!(
                "# Body\nText.\n# Ledger\n\n{grammar}{between}# Requirements\n- R1: reviewed\n"
            ),
            format!(
                "# Body\nText.\n# Ledger\n\n<!-- mdkg:ledger begin upto=1 -->\n{between}# Requirements\n- R1: reviewed\n<!-- mdkg:ledger end -->\n"
            ),
        ] {
            let changed = shape.replace("R1: reviewed", "R1: changed");
            assert_eq!(
                node_revision_text(shape.as_bytes()),
                shape.as_bytes().to_vec(),
                "{shape:?}"
            );
            assert_ne!(
                node_revision_text(shape.as_bytes()),
                node_revision_text(changed.as_bytes()),
                "{shape:?}"
            );
        }
    }
    // Before the heading, an over-indented closing fence (fenced text
    // to Markdown, which the scan closes on) can only expose a
    // `# Ledger` whose tail is the grammar: what's stripped is that
    // grammar and nothing else, and R1 above it still compares.
    let before =
        format!("# Requirements\n- R1: reviewed\n```\ncode\n    ```\n# Ledger\n\n{grammar}");
    assert_eq!(
        node_revision_text(before.as_bytes()),
        b"# Requirements\n- R1: reviewed\n```\ncode\n    ```\n".to_vec()
    );
    let changed = before.replace("R1: reviewed", "R1: changed");
    assert_ne!(
        node_revision_text(before.as_bytes()),
        node_revision_text(changed.as_bytes())
    );
}

/// Unmatched backtick runs of every length up to two thousand on one line,
/// about 2 MB, read in one linear pass (the comment scan that rescanned the
/// line per run is gone).
#[test]
fn a_line_of_unmatched_backtick_runs_reads_in_linear_time() {
    let mut line = String::from("# Ledger ");
    for n in 1..=2000 {
        line.push_str(&"`".repeat(n));
        line.push(' ');
    }
    let text = format!("# Body\n{line}\n# Ledger\n- F1\n");
    let started = std::time::Instant::now();
    assert_eq!(
        node_revision_text(text.as_bytes()),
        text.as_bytes().to_vec()
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        started.elapsed()
    );
}

/// A review round whose stored data doesn't decode (text SQLite's JSON
/// functions take, JSON5 here, that isn't JSON; or JSON that isn't an object)
/// fails both review reads, so a completed round's head is never lost as if
/// nothing held its node.
#[test]
fn review_reads_fail_on_round_data_that_doesnt_decode() {
    let dir = Scratch::new("rounds-bad");
    let s = dir.store();
    for data in ["{range: {sha: 'abc'}, request: 'r1'}", "[1]"] {
        s.conn
            .execute(
                "INSERT INTO entries (node_uuid, entry_id, kind, state, title, data, \
                     opened_ms, updated_ms) VALUES (?1, 'V1', 'review', 'closed', 'r', ?2, 0, 0)",
                rusqlite::params![NODE_A.trim_start_matches("task-"), data],
            )
            .expect("row");
        assert!(s.review_rounds().is_err(), "{data}");
        assert!(s.round_heads().is_err(), "{data}");
        s.conn.execute("DELETE FROM entries", []).expect("clear");
    }
    assert!(s.review_rounds().expect("read").is_empty());
    assert!(s.round_heads().expect("read").is_empty());
}

/// `goal next`'s one ledger read: per node, whether a review round is
/// still open, and the head its latest round names.
#[test]
fn review_rounds_reads_each_nodes_open_state_and_latest_head() {
    let dir = Scratch::new("rounds");
    let mut s = dir.store();
    let env = Fake::new();
    let (a, b) = (node(NODE_A), node(NODE_B));
    assert!(s.review_rounds().expect("read").is_empty(), "no rounds");
    let open = |s: &mut Store, n: &NodeLink, head: &str, id: &str| {
        s.entry_open_round(
            n,
            "review",
            ("c1", head),
            &["rev".into()],
            "orchestrator",
            id,
            1,
            RoundKind::Code,
            &env,
        )
        .expect("open")
        .expect("a round");
    };
    open(&mut s, &a, "c2", "m1");
    open(&mut s, &a, "c3", "m2");
    open(&mut s, &b, "c2", "m3");
    s.conn
        .execute(
            "UPDATE entries SET state = 'closed' WHERE kind = 'review' AND node_uuid = ?1",
            params![b.uuid],
        )
        .expect("close b's round");
    let rounds = s.review_rounds().expect("read");
    assert_eq!(rounds.len(), 2, "{rounds:?}");
    let ra = &rounds[&a.uuid.to_ascii_lowercase()];
    assert!(ra.open);
    assert_eq!(
        ra.head.as_deref(),
        Some(sha("c3").as_str()),
        "the latest round's"
    );
    let rb = &rounds[&b.uuid.to_ascii_lowercase()];
    assert!(!rb.open, "a closed round holds nothing open");
    assert_eq!(rb.head.as_deref(), Some(sha("c2").as_str()));
}

/// `abandon --branch` closes the rounds it orphans: each moves to
/// `closed` by an `abandon` step with its reason, keeps the branch in
/// `abandoned`, covers nothing at `done`, and reads abandoned in
/// `review_rounds`; `round_heads` no longer lists it, and a rerun
/// changes nothing.
#[test]
fn abandon_rounds_closes_each_once_and_covers_nothing() {
    let dir = Scratch::new("abandon-rounds");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    s.entry_open_round(
        &a,
        "review",
        ("c1", "c2"),
        &["rev".into()],
        "orchestrator",
        "m1",
        1,
        RoundKind::Code,
        &env,
    )
    .expect("open")
    .expect("a round");
    let heads = s.round_heads().expect("heads");
    assert_eq!(heads.len(), 1, "{heads:?}");
    assert_eq!(heads[0].head, sha("c2"));
    let changed = s
        .abandon_rounds(&heads, "work", "dropped", "person", 5)
        .expect("abandon");
    assert_eq!(changed.len(), 1);
    assert_eq!(
        (changed[0].op.as_str(), changed[0].to.as_str()),
        ("abandon", "closed")
    );
    let e = s.entry(&a.uuid, "V1").expect("read").expect("V1");
    assert_eq!(e.state, "closed");
    assert_eq!(e.data["abandoned"]["branch"], "work");
    let history = s.entry_history(&a.uuid, "V1").expect("history");
    assert_eq!(
        history.last().and_then(|h| h.note.as_deref()),
        Some("dropped")
    );
    let rounds = s.review_rounds().expect("rounds");
    let ra = &rounds[&a.uuid.to_ascii_lowercase()];
    assert!(!ra.open && ra.abandoned, "{ra:?}");
    assert!(s.round_heads().expect("heads").is_empty());
    assert!(
        rounds_in(&s.entries(&a.uuid, &Filter::default()).expect("all"), true).is_empty(),
        "an abandoned round covers nothing"
    );
    let again = s
        .abandon_rounds(&heads, "work", "dropped", "person", 6)
        .expect("rerun");
    assert!(again.is_empty(), "a rerun changes nothing");
}

/// Opens a round on `n` over `c1..c2` through [`Store::entry_open_round`],
/// as the send does, for request `request`.
fn open_on(
    s: &mut Store,
    env: &Fake,
    n: &NodeLink,
    request: &str,
    kind: RoundKind,
) -> Result<Option<Changed>, EntryError> {
    s.entry_open_round(
        n,
        "review",
        ("c1", "c2"),
        &["rev".into()],
        "orchestrator",
        request,
        1,
        kind,
        env,
    )
}

/// The review entries on `n`.
fn review_count(s: &Store, n: &NodeLink) -> usize {
    s.entries(&n.uuid, &Filter::default())
        .expect("list")
        .iter()
        .filter(|e| e.kind == Kind::Review)
        .count()
}

/// K5 R1 and R2: a node takes two code rounds; a third is refused
/// with `entry.round_cap` naming the node, the rounds counted and the
/// overrides, and writes nothing, while a resend of an opened request
/// still opens nothing quietly. A worker's decision naming the cap, or
/// a person's that doesn't name it, overrides nothing; each person's
/// decision or issue naming it allows exactly one more round.
#[test]
fn a_third_round_needs_a_persons_override_and_each_allows_one() {
    let dir = Scratch::new("round-cap");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    for m in ["m1", "m2"] {
        open_on(&mut s, &env, &a, m, RoundKind::Code)
            .expect("open")
            .expect("a round");
    }
    let refused =
        |s: &mut Store, request: &str| match open_on(s, &env, &a, request, RoundKind::Code) {
            Err(e @ EntryError::RoundCap { .. }) => e,
            other => panic!("{request}: {other:?}"),
        };
    let e = refused(&mut s, "m3");
    assert_eq!(e.code(), Some("entry.round_cap"));
    assert_eq!(
        e.data(),
        json!({"node": NODE_A, "rounds": 2, "overrides": 0, "cap": 2, "allowed": 2})
    );
    let said = e.to_string();
    assert!(
        said.contains(NODE_A) && said.contains("2 review rounds"),
        "{said}"
    );
    assert!(said.contains("round_cap"), "{said}");
    assert_eq!(review_count(&s, &a), 2, "a refused round writes nothing");
    assert!(
        open_on(&mut s, &env, &a, "m2", RoundKind::Code)
            .expect("resend")
            .is_none(),
        "a resend opens nothing, cap or not"
    );
    // Neither a worker's override nor a person's unrelated decision
    // counts.
    run(
        &mut s,
        "wrk",
        Worker,
        json!({"op": "decide", "title": "override round_cap"}),
    )
    .expect("worker decision");
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "decide", "title": "use sqlite"}),
    )
    .expect("person decision");
    refused(&mut s, "m3");
    // A person's decision naming the cap: exactly one more.
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "decide", "title": "Override the Round Cap for a third pass"}),
    )
    .expect("override");
    open_on(&mut s, &env, &a, "m3", RoundKind::Code)
        .expect("third")
        .expect("a round");
    let e = refused(&mut s, "m4");
    assert_eq!(
        e.data(),
        json!({"node": NODE_A, "rounds": 3, "overrides": 1, "cap": 2, "allowed": 3})
    );
    // A person's issue naming it: one more again.
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "add", "kind": "issue", "title": "entry.round_cap: one more"}),
    )
    .expect("issue");
    open_on(&mut s, &env, &a, "m4", RoundKind::Code)
        .expect("fourth")
        .expect("a round");
    refused(&mut s, "m5");
    assert_eq!(review_count(&s, &a), 4);
}

/// Opens a round of `kind` on `n` over `base..head` through
/// [`Store::entry_open_round`], as the send does, for request `request`.
#[allow(clippy::too_many_arguments)]
fn open_over(
    s: &mut Store,
    env: &Fake,
    n: &NodeLink,
    (base, head): (&str, &str),
    request: &str,
    kind: RoundKind,
) -> Result<Option<Changed>, EntryError> {
    s.entry_open_round(
        n,
        "review",
        (base, head),
        &["rev".into()],
        "orchestrator",
        request,
        1,
        kind,
        env,
    )
}

/// Closes every open review round on `n`, as a clean completion does.
fn close_rounds(s: &mut Store, n: &NodeLink) {
    s.conn
        .execute(
            "UPDATE entries SET state = 'closed' WHERE kind = 'review' AND node_uuid = ?1",
            params![n.uuid],
        )
        .expect("close");
}

/// [`Fake::new`] with `c4` and `c5` after `c3`: fixes after a round.
fn fixes_after_c3() -> Fake {
    let mut env = Fake::new();
    env.parents.insert("c4", Some("c3"));
    env.parents.insert("c5", Some("c4"));
    env
}

/// Verify rounds don't count. After two closed code rounds, a third and a
/// fourth round open marked verify with no override, while a third code round
/// is still refused; the count says so.
#[test]
fn verify_rounds_open_past_the_cap_and_a_third_code_round_is_still_refused() {
    let dir = Scratch::new("round-cap-verify");
    let mut s = dir.store();
    let env = fixes_after_c3();
    let a = node(NODE_A);
    open_over(&mut s, &env, &a, ("c1", "c2"), "m1", RoundKind::Code)
        .expect("first")
        .expect("a round");
    open_over(&mut s, &env, &a, ("c1", "c3"), "m2", RoundKind::Code)
        .expect("second")
        .expect("a round");
    close_rounds(&mut s, &a);
    open_over(&mut s, &env, &a, ("c1", "c4"), "m3", RoundKind::Verify)
        .expect("a third, verify")
        .expect("a round");
    close_rounds(&mut s, &a);
    open_over(&mut s, &env, &a, ("c1", "c5"), "m4", RoundKind::Verify)
        .expect("a fourth, verify")
        .expect("a round");
    let v3 = s.entry(&a.uuid, "V3").expect("read").expect("V3");
    assert_eq!(
        v3.data["verify"],
        json!({"after": sha("c3"), "round": "V2"})
    );
    let v4 = s.entry(&a.uuid, "V4").expect("read").expect("V4");
    assert_eq!(
        v4.data["verify"],
        json!({"after": sha("c4"), "round": "V3"})
    );
    assert!(
        s.entry(&a.uuid, "V1")
            .expect("read")
            .expect("V1")
            .data
            .get("verify")
            .is_none(),
        "a code round has no mark"
    );
    close_rounds(&mut s, &a);
    match open_over(&mut s, &env, &a, ("c1", "c5"), "m5", RoundKind::Code) {
        Err(e @ EntryError::RoundCap { .. }) => assert_eq!(
            e.data(),
            json!({"node": NODE_A, "rounds": 2, "overrides": 0, "cap": 2, "allowed": 2})
        ),
        other => panic!("a third code round: {other:?}"),
    }
    assert_eq!(
        s.entry_round_count(&a, &env).expect("count"),
        RoundCount {
            rounds: 2,
            verify: 2,
            overrides: 0,
            cap: 2
        }
    );
    assert_eq!(review_count(&s, &a), 4);
}

/// A round marked verify opens only when the node's latest round is closed,
/// the range starts at a closed round's base, and its head descends past the
/// newest closed round's head; each refusal is `entry.verify_refused` naming
/// its condition, and opens nothing.
#[test]
fn a_verify_round_is_refused_for_each_condition_it_misses() {
    let dir = Scratch::new("verify-refused");
    let mut s = dir.store();
    let env = fixes_after_c3();
    let a = node(NODE_A);
    let refused = |s: &mut Store, range: (&str, &str), request: &str| match open_over(
        s,
        &env,
        &a,
        range,
        request,
        RoundKind::Verify,
    ) {
        Err(e @ EntryError::VerifyRefused { .. }) => {
            assert_eq!(e.code(), Some("entry.verify_refused"));
            e.data()["why"].as_str().unwrap_or_default().to_string()
        }
        other => panic!("{request}: {other:?}"),
    };
    // No closed round yet: nothing to verify after.
    assert_eq!(refused(&mut s, ("c1", "c2"), "v1"), "no_closed_round");
    open_over(&mut s, &env, &a, ("c1", "c2"), "m1", RoundKind::Code)
        .expect("first")
        .expect("a round");
    assert_eq!(refused(&mut s, ("c1", "c3"), "v2"), "no_closed_round");
    close_rounds(&mut s, &a);
    open_over(&mut s, &env, &a, ("c1", "c3"), "m2", RoundKind::Code)
        .expect("second")
        .expect("a round");
    // The latest round is still open: no closed final round.
    assert_eq!(refused(&mut s, ("c1", "c4"), "v3"), "latest_round_open");
    close_rounds(&mut s, &a);
    // A base no closed round started at.
    assert_eq!(refused(&mut s, ("c2", "c4"), "v4"), "base_not_a_round_base");
    // The newest closed round's head itself, and a head off its line.
    assert_eq!(refused(&mut s, ("c1", "c3"), "v5"), "head_not_after_newest");
    assert_eq!(refused(&mut s, ("c1", "e1"), "v6"), "head_not_after_newest");
    assert_eq!(review_count(&s, &a), 2, "a refused verify opens nothing");
    // A head after the newest closed round's, from a closed round's base.
    open_over(&mut s, &env, &a, ("c1", "c4"), "v7", RoundKind::Verify)
        .expect("accepted")
        .expect("a round");
    let v3 = s.entry(&a.uuid, "V3").expect("read").expect("V3");
    assert_eq!(
        v3.data["verify"],
        json!({"after": sha("c3"), "round": "V2"})
    );
}

/// A verify round covers only the commits after the head it judges after. Two
/// closed rounds leave a gap (c1..c2, then c3..c4); a verify round from the
/// first round's base opens over c1..c5, but its reviewer judges only c4..c5,
/// so a fix at c3, in the gap, is neither verified by its clean completion
/// nor covered for `entry verify`.
#[test]
fn a_verify_round_never_credits_a_gap_before_the_head_it_judges_after() {
    let dir = Scratch::new("verify-gap");
    let mut s = dir.store();
    let mut env = fixes_after_c3();
    env.paths.insert("c3", vec!["src/a.rs"]);
    for (at, oid) in [
        ("c1", "aaa"),
        ("c2", "aaa"),
        ("c3", "bbb"),
        ("c4", "bbb"),
        ("c5", "bbb"),
    ] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
        );
    }
    let a = node(NODE_A);
    let complete = |s: &mut Store, env: &Fake, round: &str, range: &str| {
        run_env(
            s,
            env,
            "rev",
            Reviewer,
            json!({"op": "review.complete", "round": round, "range": range, "verdict": "clean"}),
        )
        .expect("complete");
    };
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    )
    .expect("fix");
    open_over(&mut s, &env, &a, ("c1", "c2"), "m1", RoundKind::Code)
        .expect("V1")
        .expect("a round");
    complete(&mut s, &env, "V1", "c1..c2");
    open_over(&mut s, &env, &a, ("c3", "c4"), "m2", RoundKind::Code)
        .expect("V2")
        .expect("a round");
    complete(&mut s, &env, "V2", "c3..c4");
    open_over(&mut s, &env, &a, ("c1", "c5"), "m3", RoundKind::Verify)
        .expect("V3")
        .expect("a round");
    complete(&mut s, &env, "V3", "c1..c5");
    let f1 = s.entry(&a.uuid, "F1").expect("read").expect("F1");
    assert_eq!(f1.state, "fixed", "a fix in the gap isn't verified");
    assert!(matches!(
        run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "verify", "entry": "F1", "at": "c5"}),
        ),
        Err(EntryError::NotCovered { .. })
    ));
    // The verify round's walk starts nowhere: it extends V2, which no
    // anchored round leads to.
    let rounds = rounds_in(&s.entries(&a.uuid, &Filter::default()).expect("all"), true);
    let v3 = rounds.iter().find(|r| r.id == "V3").expect("V3");
    assert_eq!(
        (v3.base.as_str(), v3.anchored.as_deref()),
        (sha("c4").as_str(), None)
    );
    assert!(walks_to(&rounds, v3).expect("walks").is_empty());
}

/// One ruling is one override. A person's title-based ruling, recorded again
/// typed, again typed for them by the coordinator (`--for`) and once more as
/// an issue with the same words, lifts the cap by exactly one.
#[test]
fn a_ruling_counts_once_however_it_is_recorded() {
    let dir = Scratch::new("ruling-once");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    for m in ["m1", "m2"] {
        open_on(&mut s, &env, &a, m, RoundKind::Code)
            .expect("open")
            .expect("a round");
    }
    let title = "override round_cap: a third pass";
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "decide", "title": title}),
    )
    .expect("by title");
    let typed = run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "decide", "title": title, "override": "round_cap"}),
    )
    .expect("typed");
    assert_eq!(typed.existing, Some(format!("{NODE_A}#D1")), "{typed:?}");
    let ruled = json!({"op": "decide", "title": title, "override": "round_cap",
        "for": "human:peer", "ruling": "yes, a third pass"});
    let delegated =
        run_outside(&mut s, "orchestrator", Coordinator, ruled, &env).expect("delegated");
    assert_eq!(
        delegated.existing,
        Some(format!("{NODE_A}#D1")),
        "{delegated:?}"
    );
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "add", "kind": "issue", "title": title}),
    )
    .expect("as an issue");
    let count = s.entry_round_count(&a, &env).expect("count");
    assert_eq!((count.overrides, count.allowed()), (1, 3));
    open_on(&mut s, &env, &a, "m3", RoundKind::Code)
        .expect("third")
        .expect("a round");
    assert!(matches!(
        open_on(&mut s, &env, &a, "m4", RoundKind::Code),
        Err(EntryError::RoundCap {
            rounds: 3,
            overrides: 1,
            ..
        })
    ));
}

/// A verify request waits for every live round after the newest closed one,
/// graph rounds included: an open graph round on the node refuses it with
/// `latest_round_open`.
#[test]
fn an_open_graph_round_refuses_a_verify_round() {
    let dir = Scratch::new("verify-graph-open");
    let mut s = dir.store();
    let mut env = fixes_after_c3();
    env.graph_heads = vec!["e1"];
    let a = node(NODE_A);
    open_over(&mut s, &env, &a, ("c1", "c2"), "m1", RoundKind::Code)
        .expect("V1")
        .expect("a round");
    open_over(&mut s, &env, &a, ("c1", "c3"), "m2", RoundKind::Code)
        .expect("V2")
        .expect("a round");
    close_rounds(&mut s, &a);
    open_over(&mut s, &env, &a, ("c1", "e1"), "g1", RoundKind::Graph)
        .expect("a design round")
        .expect("a round");
    match open_over(&mut s, &env, &a, ("c1", "c4"), "v1", RoundKind::Verify) {
        Err(e @ EntryError::VerifyRefused { .. }) => {
            assert_eq!(e.data()["why"], "latest_round_open")
        }
        other => panic!("{other:?}"),
    }
    close_rounds(&mut s, &a);
    open_over(&mut s, &env, &a, ("c1", "c4"), "v2", RoundKind::Verify)
        .expect("once it closes")
        .expect("a round");
}

/// A typed override an agent recorded before only a person's override
/// counted remains in the ledger and still grants no extra round.
#[test]
fn a_legacy_agent_override_is_read_without_counting_or_rewriting_it() {
    let dir = Scratch::new("legacy-agent-override");
    let s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    let before = s.entry_round_count(&a, &env).expect("count before");
    let data = json!({
        "node": NODE_A,
        "opened": {"by": "orchestrator", "at": 1, "message": null, "turn": null},
        "override": "round_cap",
    });
    s.conn
        .execute(
            "INSERT INTO entries (node_uuid, entry_id, kind, state, title, data, opened_ms, updated_ms)
             VALUES (?1, 'D1', 'decision', 'accepted', 'One more pass', ?2, 1, 1)",
            params![a.uuid, data.to_string()],
        )
        .expect("legacy decision");
    let original = s
        .entry(&a.uuid, "D1")
        .expect("read before")
        .expect("legacy D1");
    drop(s);
    let s = dir.store();
    assert_eq!(s.entry_round_count(&a, &env).expect("count after"), before);
    assert_eq!(s.entry(&a.uuid, "D1").expect("read after"), Some(original));
}

/// The graph's cap (`coordination.reviews.round_cap`) sets the
/// code rounds a node takes, and a person's decision with the typed
/// `override: round_cap` lifts it by one, whatever its title. Unknown
/// overrides and overrides on ops that do not take them are refused.
#[test]
fn the_graph_cap_and_a_typed_override_set_the_code_rounds_a_node_takes() {
    let dir = Scratch::new("round-cap-typed");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.round_cap = 3;
    let a = node(NODE_A);
    for m in ["m1", "m2", "m3"] {
        open_on(&mut s, &env, &a, m, RoundKind::Code)
            .expect("open")
            .expect("a round");
    }
    let refused = |s: &mut Store, env: &Fake, request: &str| match open_on(
        s,
        env,
        &a,
        request,
        RoundKind::Code,
    ) {
        Err(e @ EntryError::RoundCap { .. }) => e.data(),
        other => panic!("{request}: {other:?}"),
    };
    assert_eq!(
        refused(&mut s, &env, "m4"),
        json!({"node": NODE_A, "rounds": 3, "overrides": 0, "cap": 3, "allowed": 3})
    );
    // Only a decision takes it, and only a policy it names.
    for refused in [
        json!({"op": "decide", "title": "one more", "override": "gate"}),
        json!({"op": "add", "kind": "issue", "title": "one more", "override": "round_cap"}),
        json!({"op": "decide", "entry": "D1", "override": "round_cap"}),
    ] {
        let Value::Object(m) = &refused else {
            unreachable!()
        };
        assert!(
            matches!(Op::from_object(m), Err(EntryError::BadOp(ref f)) if f == "override"),
            "{refused}"
        );
    }
    // A person's typed override, with a title that doesn't name the cap.
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "decide", "title": "a fourth pass", "override": "round_cap"}),
    )
    .expect("typed override");
    let d = s
        .entries(&a.uuid, &Filter::default())
        .expect("entries")
        .into_iter()
        .find(|e| e.title == "a fourth pass")
        .expect("the decision");
    assert_eq!(d.data["override"], "round_cap");
    open_on(&mut s, &env, &a, "m4", RoundKind::Code)
        .expect("fourth")
        .expect("a round");
    assert_eq!(
        refused(&mut s, &env, "m5"),
        json!({"node": NODE_A, "rounds": 4, "overrides": 1, "cap": 3, "allowed": 4})
    );
    // The same typed ruling again grants nothing more.
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "decide", "title": "a fourth pass", "override": "round_cap"}),
    )
    .expect("repeat");
    refused(&mut s, &env, "m5");
    // The default cap, read through the same rule.
    env.round_cap = DEFAULT_ROUND_CAP;
    let count = s.entry_round_count(&a, &env).expect("count");
    assert_eq!((count.allowed(), count.opens()), (3, false));
}

/// K5: a round `abandon --branch` closed doesn't count against the
/// cap; an expired or unanswered one still does.
#[test]
fn abandoned_rounds_dont_count_against_the_cap() {
    let dir = Scratch::new("round-cap-abandon");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    for m in ["m1", "m2"] {
        open_on(&mut s, &env, &a, m, RoundKind::Code)
            .expect("open")
            .expect("a round");
    }
    let heads = s.round_heads().expect("heads");
    s.abandon_rounds(&heads, "work", "dropped", "person", 5)
        .expect("abandon");
    for m in ["m3", "m4"] {
        open_on(&mut s, &env, &a, m, RoundKind::Code)
            .expect("open after abandon")
            .expect("a round");
    }
    assert!(matches!(
        open_on(&mut s, &env, &a, "m5", RoundKind::Code),
        Err(EntryError::RoundCap { rounds: 2, .. })
    ));
}

/// Review 1 F1 (K5 R3 after an upgrade): a round opened before rounds
/// were marked is judged by its head now, as a new round's is
/// ([`Env::graph_range`]): two unmarked graph rounds don't count, so
/// the node's first code round opens, while an unmarked code round
/// does count. An env that judges those heads code counts them all.
#[test]
fn unmarked_legacy_graph_rounds_dont_count_against_the_cap() {
    let dir = Scratch::new("round-cap-legacy");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.graph_heads = vec!["c3"];
    let a = node(NODE_A);
    let open_at =
        |s: &mut Store, env: &Fake, range: (&str, &str), request: &str, kind: RoundKind| {
            s.entry_open_round(
                &a,
                "review",
                range,
                &["rev".into()],
                "orchestrator",
                request,
                1,
                kind,
                env,
            )
        };
    for g in ["g1", "g2"] {
        open_at(&mut s, &env, ("c2", "c3"), g, RoundKind::Graph)
            .expect("graph round")
            .expect("a round");
    }
    open_at(&mut s, &env, ("c1", "c2"), "l1", RoundKind::Code)
        .expect("code round")
        .expect("a round");
    // As an earlier build stored them: no mark.
    s.conn
        .execute(
            "UPDATE entries SET data = json_remove(data, '$.graph') WHERE kind = 'review'",
            [],
        )
        .expect("unmark");
    let e = s.entry(&a.uuid, "V1").expect("read").expect("V1");
    assert!(e.data.get("graph").is_none(), "{:?}", e.data);
    // An env that judges every head code counts all three.
    assert!(matches!(
        open_at(&mut s, &Fake::new(), ("c1", "c2"), "m1", RoundKind::Code),
        Err(EntryError::RoundCap { rounds: 3, .. })
    ));
    open_at(&mut s, &env, ("c1", "c2"), "m1", RoundKind::Code)
        .expect("the first code round after two legacy graph rounds")
        .expect("a round");
    assert!(matches!(
        open_at(&mut s, &env, ("c1", "c2"), "m2", RoundKind::Code),
        Err(EntryError::RoundCap { rounds: 2, .. })
    ));
}

/// K5 R3: rounds on a graph range (a design node's text) are exempt:
/// they open past the cap, are marked `graph`, and don't count
/// against the node's code rounds.
#[test]
fn graph_rounds_are_exempt_and_uncounted() {
    let dir = Scratch::new("round-cap-graph");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    for m in ["g1", "g2", "g3"] {
        open_on(&mut s, &env, &a, m, RoundKind::Graph)
            .expect("graph round")
            .expect("a round");
    }
    let e = s.entry(&a.uuid, "V1").expect("read").expect("V1");
    assert_eq!(e.data["graph"], json!(true));
    for m in ["m1", "m2"] {
        let r = open_on(&mut s, &env, &a, m, RoundKind::Code)
            .expect("code round")
            .expect("a round");
        let e = s.entry(&a.uuid, &r.id).expect("read").expect("round");
        assert_eq!(e.data["graph"], json!(false), "{:?}", e.data);
    }
    assert!(matches!(
        open_on(&mut s, &env, &a, "m3", RoundKind::Code),
        Err(EntryError::RoundCap { rounds: 2, .. })
    ));
    open_on(&mut s, &env, &a, "g4", RoundKind::Graph)
        .expect("a graph round past the cap")
        .expect("a round");
}

/// A round's range is stored as full lowercase commit ids, resolved
/// when it opens; one that doesn't resolve, or isn't full, is
/// refused; and a stored row that isn't (an earlier build's) fails the
/// gate closed, never skipping the content check.
#[test]
fn round_ranges_are_full_commit_ids_and_a_short_stored_one_fails_closed() {
    let dir = Scratch::new("canonical");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    let open = |s: &mut Store, range: (&str, &str), id: &str| {
        s.entry_open_round(
            &a,
            "review",
            range,
            &["rev".into()],
            "orchestrator",
            id,
            1,
            RoundKind::Code,
            &env,
        )
    };
    assert_eq!(
        open(&mut s, ("c1", "zz"), "m0")
            .expect_err("unknown")
            .code(),
        Some("entry.unknown_commit")
    );
    open(&mut s, ("c1", "c3"), "m1")
        .expect("open")
        .expect("a round");
    let entries = s.entries(&a.uuid, &Filter::default()).expect("list");
    assert_eq!(
        entries[0].range(),
        Some((sha("c1"), sha("c3"))),
        "stored whole"
    );
    // The store API refuses a range that isn't already whole.
    for range in [
        (sha("c1"), "c3".to_string()),
        (sha("c1"), sha("c3").to_ascii_uppercase()),
    ] {
        let tx = s.conn.transaction().expect("tx");
        let refused = open_review_from_mail_in(
            &tx,
            &a,
            "review",
            (&range.0, &range.1),
            &["rev".into()],
            "orchestrator",
            "m2",
            1,
            None,
            &Default::default(),
            RoundKind::Code,
            None,
            &Fake::new(),
        )
        .expect_err("refused");
        assert_eq!(refused.code(), Some("entry.bad_op"), "{range:?}");
    }
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    assert!(
        s.entry_gate(&a.uuid, &[], &sha("c3"), &env)
            .expect("gate")
            .range
            .is_some()
    );
    // An earlier build's row, its head stored as given.
    for head in ["c3".to_string(), sha("c3").to_ascii_uppercase()] {
        s.conn
            .execute(
                "UPDATE entries SET data = json_set(data, '$.range.sha', ?1)
                     WHERE kind = 'review'",
                params![head],
            )
            .expect("legacy row");
        let err = s
            .entry_gate(&a.uuid, &[], &sha("c3"), &env)
            .expect_err("fails closed");
        assert_eq!(err.code(), Some("entry.git"), "{head}");
        assert!(err.to_string().contains("not full commit ids"), "{err}");
    }
}

/// The final round's distinct heads are counted as they're added, so more
/// than the walk limit is refused before any history read.
#[test]
fn the_final_round_refuses_past_the_head_limit_before_reading_history() {
    let env = Fake::new();
    let rounds: Vec<Round> = (0..=WALK_WORK)
        .map(|i| Round {
            id: format!("V{}", i + 1),
            number: i as u64 + 1,
            closed: true,
            base: sha("c1"),
            head: format!("{:040x}", i + 1),
            anchored: None,
        })
        .collect();
    env.walks.set(0);
    let err = final_round(&rounds, &sha("c3"), &env).expect_err("limit");
    assert!(matches!(err, EntryError::WalkLimit(WALK_WORK)), "{err}");
    assert_eq!(env.walks.get(), 0, "no history read");
}

#[test]
fn questions_block_the_node_until_answered_by_whom_they_ask() {
    let dir = Scratch::new("questions");
    let mut s = dir.store();
    run(&mut s, "w", Worker, json!({"op": "ask", "title": "which schema?", "asked_of": "orchestrator", "blocking": true})).expect("ask");
    let all = s
        .entries(&node(NODE_A).uuid, &Filter::default())
        .expect("list");
    assert_eq!(input_required(&all).len(), 1);
    let gate = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("c3"), &Fake::new())
        .expect("gate");
    assert_eq!(gate.failures[0].reason, "input_required");
    assert_eq!(
        code(run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "answer", "entry": "Q1", "text": "4"})
        )),
        "entry.not_allowed"
    );
    assert_eq!(
        code(run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "withdraw", "entry": "Q1"})
        )),
        "entry.not_allowed"
    );
    run(
        &mut s,
        "orchestrator",
        Coordinator,
        json!({"op": "answer", "entry": "Q1", "text": "schema 4"}),
    )
    .expect("answer");
    assert_eq!(
        code(run(
            &mut s,
            "orchestrator",
            Coordinator,
            json!({"op": "close", "entry": "Q1"})
        )),
        "entry.not_allowed"
    );
    run(&mut s, "w", Worker, json!({"op": "close", "entry": "Q1"})).expect("close");
    assert!(
        s.entry_gate(&node(NODE_A).uuid, &[], &sha("c3"), &Fake::new())
            .expect("gate")
            .ok()
    );
    // A blocking question asked of no one: only its asker answers it,
    // so no other actor can clear the gate by answering.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "ask", "title": "unaddressed?", "blocking": true}),
    )
    .expect("ask");
    for (actor, class) in [
        ("rev", Reviewer),
        ("w2", Worker),
        ("orchestrator", Coordinator),
    ] {
        assert_eq!(
            code(run(
                &mut s,
                actor,
                class,
                json!({"op": "answer", "entry": "Q2", "text": "x"})
            )),
            "entry.not_allowed",
            "{actor}"
        );
    }
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "answer", "entry": "Q2", "text": "mine"}),
    )
    .expect("the asker answers");
    // The answer's text is on its event, never in the log.
    let q = s.entry_history(&node(NODE_A).uuid, "Q1").expect("history");
    assert_eq!(q[1].note.as_deref(), Some("schema 4"));
    let log = crate::log::texts(&s.conn).expect("log");
    assert!(
        log.iter()
            .all(|(_, _, t)| !t.contains("schema 4") && !t.contains("which schema"))
    );
}

#[test]
fn a_decision_carries_typed_evidence_and_a_superseding_one_its_own() {
    let dir = Scratch::new("evidence");
    let mut s = dir.store();
    let evidence = |s: &Store, id: &str| {
        s.entry(&node(NODE_A).uuid, id)
            .expect("read")
            .expect("entry")
            .data
            .get("evidence")
            .cloned()
    };
    // A short SHA is stored full; a place and a URL as given; a
    // duplicate once.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "decide", "title": "use sqlite", "evidence": [
            "c200000", "src/store.rs:42", "docs/store.md",
            "https://example.com/bench?run=7", "src/store.rs:42",
        ]}),
    )
    .expect("D1");
    assert_eq!(
        evidence(&s, "D1"),
        Some(json!([
            {"kind": "commit", "sha": sha("c2")},
            {"kind": "anchor", "path": "src/store.rs", "line": 42},
            {"kind": "anchor", "path": "docs/store.md", "line": null},
            {"kind": "url", "url": "https://example.com/bench?run=7"},
        ]))
    );
    // The open record's snapshot carries it, so the trail keeps it.
    let d1 = s
        .entry(&node(NODE_A).uuid, "D1")
        .expect("read")
        .expect("D1");
    assert_eq!(d1.snapshot()["evidence"], evidence(&s, "D1").expect("some"));
    // A superseding decision has its own; the superseded keeps its.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "decide", "title": "use wal", "supersedes": ["D1"],
               "evidence": "e100000"}),
    )
    .expect("D2");
    assert_eq!(state(&s, "D1"), "superseded");
    assert_eq!(
        evidence(&s, "D2"),
        Some(json!([{"kind": "commit", "sha": sha("e1")}]))
    );
    assert_eq!(
        evidence(&s, "D1").expect("kept").as_array().map(Vec::len),
        Some(4)
    );
    // A proposal carries it too, and `add` for a decision.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "propose", "title": "no daemon", "evidence": ["src/a.rs:1"]}),
    )
    .expect("D3");
    assert!(evidence(&s, "D3").is_some());
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "add", "kind": "decision", "title": "one store",
               "evidence": ["src/b.rs"]}),
    )
    .expect("D4");
    assert!(evidence(&s, "D4").is_some());
    // None given: no key at all.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "decide", "title": "plain"}),
    )
    .expect("D5");
    assert_eq!(evidence(&s, "D5"), None);
    // A four-digit abbreviation is a commit too, never a path.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "decide", "title": "short", "evidence": ["e100"]}),
    )
    .expect("D6");
    assert_eq!(
        evidence(&s, "D6"),
        Some(json!([{"kind": "commit", "sha": sha("e1")}]))
    );
}

#[test]
fn evidence_is_refused_off_decisions_and_when_malformed() {
    let dir = Scratch::new("evidence-bad");
    let mut s = dir.store();
    let refused = |s: &mut Store, op: Value| code(run(s, "w", Worker, op));
    // Only decisions take it, and only as strings: refused at parsing,
    // naming the field, for a finding, for accepting a proposal and for
    // a number.
    for op in [
        json!({"op": "add", "kind": "finding", "title": "t", "evidence": ["src/a.rs"]}),
        json!({"op": "decide", "entry": "D1", "evidence": ["src/a.rs"]}),
        json!({"op": "decide", "title": "t", "evidence": [7]}),
    ] {
        let obj = op.as_object().expect("object");
        assert!(
            matches!(Op::from_object(obj), Err(EntryError::BadOp(f)) if f == "evidence"),
            "{op}"
        );
    }
    run(&mut s, "w", Worker, json!({"op": "propose", "title": "p"})).expect("D1");
    for bad in [
        json!(""),
        json!("https://"),
        // Assembled, so no tracked line looks like a credential.
        json!(concat!("https://user", ":pw", "@example.com/x")),
        json!("https://example.com/a b"),
        json!("src/a.rs:0"),
        json!("src/a.rs\u{7}"),
    ] {
        assert_eq!(
            refused(
                &mut s,
                json!({"op": "decide", "title": "t", "evidence": [bad.clone()]})
            ),
            "entry.bad_op",
            "{bad}"
        );
    }
    let many: Vec<String> = (0..33).map(|i| format!("src/f{i}.rs")).collect();
    assert_eq!(
        refused(
            &mut s,
            json!({"op": "decide", "title": "t", "evidence": many})
        ),
        "entry.bad_op"
    );
    // Hex that names no commit isn't read as a path.
    assert_eq!(
        refused(
            &mut s,
            json!({"op": "decide", "title": "t", "evidence": ["abcdef1"]})
        ),
        "entry.unknown_commit"
    );
    assert_eq!(
        refused(
            &mut s,
            json!({"op": "decide", "title": "t", "evidence": ["abcd"]})
        ),
        "entry.unknown_commit"
    );
    // Nothing refused was written.
    let all = s
        .entries(&node(NODE_A).uuid, &Filter::default())
        .expect("list");
    assert_eq!(all.len(), 1);
}

#[test]
fn decisions_in_force_are_the_latest_accepted_per_slot() {
    let dir = Scratch::new("decisions");
    let mut s = dir.store();
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "decide", "title": "use sqlite", "slot": "store"}),
    )
    .expect("D1");
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "decide", "title": "no daemon"}),
    )
    .expect("D2");
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "propose", "title": "use wal", "slot": "store", "supersedes": ["D1"]}),
    )
    .expect("D3");
    let force = |s: &Store| {
        let all = s
            .entries(&node(NODE_A).uuid, &Filter::default())
            .expect("list");
        decisions_in_force(&all)
            .iter()
            .map(|e| e.id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(force(&s), vec!["D1", "D2"]);
    assert_eq!(
        code(run(
            &mut s,
            "x",
            Other,
            json!({"op": "decide", "entry": "D3"})
        )),
        "entry.not_allowed"
    );
    run(
        &mut s,
        "orchestrator",
        Coordinator,
        json!({"op": "decide", "entry": "D3"}),
    )
    .expect("accept");
    assert_eq!(state(&s, "D1"), "superseded");
    assert_eq!(force(&s), vec!["D2", "D3"]);
    assert_eq!(
        code(run(
            &mut s,
            "w",
            Worker,
            json!({"op": "reject", "entry": "D3", "text": "no"})
        )),
        "entry.bad_transition"
    );
}

/// K6 R1 and R3: a fixed finding whose attestation names a head that
/// holds every fix commit, each in a main tip, satisfies
/// `fixes_unverified`; the gate names it under `attested`, and it
/// stays `fixed`. Without a main receipt, at a head that misses a fix
/// commit, or after a reopen, it doesn't; with no closed round's walk
/// it's still `not_covered`. Only a class that may fix attests.
#[test]
fn an_attested_fix_in_a_main_tip_satisfies_fixes_unverified() {
    let dir = Scratch::new("attest");
    let mut s = dir.store();
    let mut env = Fake::new();
    // Main's merge of the lane at c3, off c1.
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    let uuid = node(NODE_A).uuid;
    let gate =
        |s: &Store, env: &Fake, at: &str| s.entry_gate(&uuid, &[], &sha(at), env).expect("gate");
    let reasons = |g: &Gate| g.failures.iter().map(|f| f.reason).collect::<Vec<_>>();
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "t", "severity": "major"}),
    )
    .expect("F1");
    // An open finding may be attested: its trailer fix is recorded
    // later, and the attestation stands then.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "attest", "entry": "F1", "at": "c3"}),
    )
    .expect("attest open");
    assert_eq!(state(&s, "F1"), "open");
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    // No main ref: nothing holds the fix, so it stays unverified.
    let g = gate(&s, &env, "m1");
    assert_eq!(reasons(&g), vec!["fixes_unverified"]);
    assert!(g.attested.is_empty());
    // With main's merge of c3 a main tip, the attestation settles `fixes_unverified`,
    // and only that: with no closed round's walk in c3's history the
    // fix is `not_covered`, as a verified one would be.
    env.main = Some(vec!["m1"]);
    let g = gate(&s, &env, "m1");
    assert_eq!(reasons(&g), vec!["not_covered"], "{:?}", g.failures);
    assert_eq!(g.failures[0].items, vec!["F1".to_string()]);
    assert!(!g.failures[0].residual);
    assert_eq!(g.attested.len(), 1);
    // Review 2's round, c2..c3, closed clean: the fix at c2 came
    // before it, so the round doesn't verify it, and its walk covers.
    round(&mut s, "c2", "c3", "m-round");
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c2..c3", "verdict": "clean"}),
    )
    .expect("complete");
    let g = gate(&s, &env, "m1");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(
        g.attested,
        vec![json!({
            "entry": "F1", "by": "w", "sha": sha("c3"),
            "commits": [{"commit": sha("c2"), "by": "main", "tip": sha("m1")}],
        })]
    );
    // Never moved to verified.
    assert_eq!(state(&s, "F1"), "fixed");
    // A head without the fix commit: unverified again.
    assert_eq!(reasons(&gate(&s, &env, "e1")), vec!["fixes_unverified"]);
    // A reviewer may not attest.
    assert_eq!(
        code(run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "attest", "entry": "F1", "at": "c3"}),
        )),
        "entry.not_allowed"
    );
    // A reopen drops the attestation; a refix needs a new one, at a
    // head holding every fix commit.
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen");
    let reopened = s.entry(&uuid, "F1").expect("read").expect("F1");
    assert!(!reopened.data.contains_key("attested"));
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    )
    .expect("refix");
    assert_eq!(reasons(&gate(&s, &env, "m1")), vec!["fixes_unverified"]);
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "attest", "entry": "F1", "at": "c2"}),
    )
    .expect("attest c2");
    // c2 doesn't hold the refix's c3.
    assert_eq!(reasons(&gate(&s, &env, "m1")), vec!["fixes_unverified"]);
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "attest", "entry": "F1", "at": "c3"}),
    )
    .expect("attest c3");
    let g = gate(&s, &env, "m1");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.attested[0]["commits"].as_array().map(Vec::len), Some(2));
    // A minor finding attested the same way leaves no warning.
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "nit", "severity": "minor"}),
    )
    .expect("F2");
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c3"}),
    )
    .expect("fix F2");
    assert_eq!(gate(&s, &env, "m1").warnings.len(), 1);
    run(
        &mut s,
        "orchestrator",
        Coordinator,
        json!({"op": "attest", "entry": "F2", "at": "c3"}),
    )
    .expect("attest F2");
    let g = gate(&s, &env, "m1");
    assert!(g.ok() && g.warnings.is_empty(), "{:?}", g.warnings);
    assert_eq!(g.attested.len(), 2);
    // The ops' history records each attestation.
    let ops: Vec<String> = s
        .entry_history(&uuid, "F1")
        .expect("events")
        .into_iter()
        .map(|e| e.op)
        .collect();
    assert_eq!(ops.iter().filter(|o| *o == "attest").count(), 3, "{ops:?}");
    // The settle record keeps what was attested.
    let link = node(NODE_A);
    let at = sha("m1");
    let settle = Settle {
        node: &link,
        requirements: &[],
        at: &at,
        revision: "sha256:rev",
        changeset: None,
        reason: None,
    };
    let tx = s.conn.transaction().expect("tx");
    settle_in(&tx, "w", &settle, &env).expect("settles");
    tx.commit().expect("commit");
    let records = s.ledger_settles(&link).expect("settles");
    assert_eq!(records[0]["attested"], json!(g.attested));
}

/// A second review's finding, fixed after the final round, attested, and
/// landed in a main tip by main's merge of the lane, settles the gate with no
/// new round: the ledger names its fix commit by SHA, so it covers itself in
/// the landing's residue. Not landed, or unattested, the commit is residue; a
/// later commit that fixes nothing still needs a round of its own.
#[test]
fn an_attested_landed_fix_covers_the_reviewed_path_it_changed() {
    let dir = Scratch::new("attest-walk");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("d1", Some("c3"));
    env.parents.insert("d2", Some("d1"));
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/a.rs"]);
    env.paths.insert("d1", vec!["src/a.rs"]);
    env.paths.insert("d2", vec!["src/a.rs"]);
    for (at, oid) in [
        ("c1", "aaa"),
        ("c2", "bbb"),
        ("c3", "ccc"),
        ("d1", "ddd"),
        ("d2", "eee"),
    ] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
        );
    }
    // Main's merges of the lane at c3, d1 and d2, each off c1.
    for (m, side) in [("m1", "c3"), ("md1", "d1"), ("md2", "d2")] {
        env.parents.insert(m, Some("c1"));
        env.sides.insert(m, side);
    }
    env.main = Some(vec!["m1"]);
    let gate = |s: &Store, env: &Fake, at: &str| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha(at), env)
            .expect("gate")
    };
    let reasons = |g: &Gate| g.failures.iter().map(|f| f.reason).collect::<Vec<_>>();
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    assert!(gate(&s, &env, "m1").ok());
    // Review 2's finding, fixed after the final round at d1, which
    // changes src/a.rs, and attested there.
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    for op in [
        json!({"op": "fix", "entry": "F1", "sha": "d1"}),
        json!({"op": "attest", "entry": "F1", "at": "d1"}),
    ] {
        run_env(&mut s, &env, "w", Worker, op).expect("fix and attest");
    }
    // Not landed: no main tip holds d1, so it covers nothing.
    let residue = |c: &str| json!([{"commit": sha(c), "why": "residue", "paths": ["src/a.rs"]}]);
    let g = gate(&s, &env, "md1");
    assert_eq!(reasons(&g), vec!["fixes_unverified", "not_covered"]);
    let content = &g.failures[1];
    assert_eq!(content.data["paths"], json!(["src/a.rs"]));
    assert_eq!(content.data["final"], json!(sha("c3")));
    assert_eq!(content.data["uncovered"], residue("d1"));
    assert!(!content.residual);
    assert!(
        content
            .hint
            .contains(&format!("{} (residue)", &sha("d1")[..12]))
    );
    assert_eq!(g.landings.len(), 1);
    assert!(g.attested.is_empty());
    // Main's merge lands it: the attested fix covers itself.
    env.main = Some(vec!["md1"]);
    let g = gate(&s, &env, "md1");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.landings[0]["merge"], json!(sha("md1")));
    assert_eq!(g.attested.len(), 1);
    assert_eq!(state(&s, "F1"), "fixed");
    // A later commit of the task that fixes nothing still needs a
    // round: d1 stays covered, d2 doesn't.
    env.main = Some(vec!["md2"]);
    let g = gate(&s, &env, "md2");
    assert_eq!(reasons(&g), vec!["not_covered"], "{:?}", g.failures);
    assert_eq!(g.failures[0].data["uncovered"], residue("d2"));
    assert_eq!(g.attested.len(), 1);
    // A verified finding's fix commit covers nothing, attestation or
    // none.
    env.main = Some(vec!["md1"]);
    let set = |s: &mut Store, sql: &str| {
        let tx = s.conn.transaction().expect("tx");
        tx.execute(sql, []).expect("update F1");
        tx.commit().expect("commit");
    };
    set(
        &mut s,
        "UPDATE entries SET state = 'verified' WHERE entry_id = 'F1'",
    );
    let g = gate(&s, &env, "md1");
    assert_eq!(
        reasons(&g),
        vec!["not_contained", "not_covered"],
        "{:?}",
        g.failures
    );
    assert_eq!(g.failures[1].data["uncovered"], residue("d1"));
    // Unattested, the landed fix covers nothing.
    set(
        &mut s,
        "UPDATE entries SET state = 'fixed', data = json_remove(data, '$.attested') \
             WHERE entry_id = 'F1'",
    );
    let g = gate(&s, &env, "md1");
    assert_eq!(reasons(&g), vec!["fixes_unverified", "not_covered"]);
    assert_eq!(g.failures[1].data["uncovered"], residue("d1"));
}

/// A second review reported a finding no one recorded on the
/// ledger, and the worker fixed it after the final round. Unrecorded,
/// the landed fix is `not_covered`, with nothing to attest. An
/// `attest` with a title and no entry records the finding as its
/// fixer's (opened by the worker, marked `recorded` by attesting, and
/// naming the round it answers), fixed by the commits named and
/// attested at the head, so the landed fix settles the gate the way a
/// recorded one does (K6, K6b), and stays `fixed`. Only commits after
/// the last closed round's head, at least one, on a node with a
/// closed round, by a class that may fix.
#[test]
fn a_fix_no_one_recorded_is_attested_by_recording_its_finding() {
    let dir = Scratch::new("attest-unrecorded");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("d1", Some("c3"));
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/a.rs"]);
    env.paths.insert("d1", vec!["src/a.rs"]);
    for (at, oid) in [("c1", "aaa"), ("c2", "bbb"), ("c3", "ccc"), ("d1", "ddd")] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
        );
    }
    // Main's merge of the lane at d1, off c1.
    env.parents.insert("md1", Some("c1"));
    env.sides.insert("md1", "d1");
    env.main = Some(vec!["md1"]);
    let uuid = node(NODE_A).uuid;
    let gate =
        |s: &Store, env: &Fake, at: &str| s.entry_gate(&uuid, &[], &sha(at), env).expect("gate");
    let reasons = |g: &Gate| g.failures.iter().map(|f| f.reason).collect::<Vec<_>>();
    let unrecorded = |commits: Value| {
        json!({
            "op": "attest", "title": "clippy type_complexity", "severity": "major",
            "anchor": "src/a.rs:3", "at": "d1", "commits": commits,
        })
    };
    // No closed round: no review reported anything to attest.
    assert!(matches!(
        run_env(&mut s, &env, "w", Worker, unrecorded(json!(["d1"]))),
        Err(EntryError::FixBeforeReview { round: None, .. })
    ));
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    // The landed fix of a finding no one recorded: nothing covers it.
    let g = gate(&s, &env, "md1");
    assert_eq!(reasons(&g), vec!["not_covered"], "{:?}", g.failures);
    assert!(g.attested.is_empty());
    // A commit the reviewed head holds can't be the fix, nor can none.
    let refused = run_env(&mut s, &env, "w", Worker, unrecorded(json!(["d1", "c3"])))
        .expect_err("before the review");
    assert_eq!(refused.code(), Some("entry.bad_transition"));
    assert!(matches!(
        refused,
        EntryError::FixBeforeReview { round: Some((ref v, ref head)), ref commit, .. }
            if v == "V1" && *head == sha("c3") && commit.as_deref() == Some(sha("c3").as_str())
    ));
    let mut none = unrecorded(json!([]));
    none.as_object_mut().expect("op").remove("commits");
    assert_eq!(
        code(run_env(&mut s, &env, "w", Worker, none)),
        "entry.bad_op"
    );
    // An entry and a title: an entry's attestation takes no title.
    let mut both = unrecorded(json!(["d1"]));
    both["entry"] = "F1".into();
    assert!(matches!(
        Op::from_object(both.as_object().expect("op")),
        Err(EntryError::BadOp(ref f)) if f == "title"
    ));
    // A reviewer records its findings with `add`; it may not attest.
    assert_eq!(
        code(run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            unrecorded(json!(["d1"]))
        )),
        "entry.not_allowed"
    );
    assert!(
        s.entry(&uuid, "F1").expect("read").is_none(),
        "refusals wrote nothing"
    );
    // The worker records it, fixed at d1 and attested there, at once.
    let applied = run_env(&mut s, &env, "w", Worker, unrecorded(json!(["d1"]))).expect("attest");
    let ops: Vec<(&str, &str)> = applied
        .changed
        .iter()
        .map(|c| (c.id.as_str(), c.op.as_str()))
        .collect();
    assert_eq!(ops, vec![("F1", "open"), ("F1", "fix"), ("F1", "attest")]);
    let f1 = s.entry(&uuid, "F1").expect("read").expect("F1");
    assert_eq!((f1.kind, f1.state.as_str()), (Kind::Finding, "fixed"));
    assert_eq!(f1.severity.as_deref(), Some("major"));
    assert_eq!(f1.data["opened"]["by"], json!("w"));
    assert_eq!(f1.data["recorded"], json!({"via": "attest", "round": "V1"}));
    assert_eq!(f1.data["fix"]["from"], json!("attest"));
    assert_eq!(f1.data["fix_commits"], json!([sha("d1")]));
    assert_eq!(f1.data["attested"]["sha"], json!(sha("d1")));
    assert_eq!(f1.data["fixers"], json!(["w"]));
    // Landed but unconfirmed, it settles nothing and covers nothing: the gate
    // names it `unconfirmed`, and the reviewed path stays `not_covered`.
    let g = gate(&s, &env, "md1");
    assert_eq!(
        reasons(&g),
        vec!["unconfirmed", "not_covered"],
        "{:?}",
        g.failures
    );
    assert_eq!(g.failures[0].items, vec!["F1".to_string()]);
    assert_eq!(g.landings.len(), 1);
    assert!(g.attested.is_empty());
    // Only a person or a coordinator confirms it, never a worker (its
    // recorder) nor a reviewer, and never the one who recorded it.
    let confirm = || json!({"op": "confirm", "entry": "F1"});
    for (actor, class) in [("w", Worker), ("w2", Worker), ("rev", Reviewer)] {
        assert_eq!(
            code(run_env(&mut s, &env, actor, class, confirm())),
            "entry.not_allowed",
            "{actor}"
        );
    }
    assert_eq!(
        code(run_env(&mut s, &env, "w", Coordinator, confirm())),
        "entry.not_allowed"
    );
    run_env(&mut s, &env, "orchestrator", Coordinator, confirm()).expect("confirm");
    let f1 = s.entry(&uuid, "F1").expect("read").expect("F1");
    assert_eq!(
        f1.data["recorded"]["confirmed"]["by"],
        json!("orchestrator")
    );
    assert_eq!(f1.state, "fixed");
    // Once only, and a reviewer's own finding needs none.
    assert_eq!(
        code(run_env(&mut s, &env, "human:peer", Person, confirm())),
        "entry.bad_transition"
    );
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "own", "severity": "minor"}),
    )
    .expect("F2");
    assert_eq!(
        code(run_env(
            &mut s,
            &env,
            "orchestrator",
            Coordinator,
            json!({"op": "confirm", "entry": "F2"}),
        )),
        "entry.bad_transition"
    );
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "outdated", "entry": "F2"}),
    )
    .expect("settle the separate reviewer finding");
    // Confirmed and landed, its fix covers itself, as a
    // reviewer-opened finding's attested fix does.
    let g = gate(&s, &env, "md1");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.attested.len(), 1);
    assert_eq!(state(&s, "F1"), "fixed");
    // Not landed, it settles nothing.
    env.main = Some(vec!["c3"]);
    assert_eq!(
        reasons(&gate(&s, &env, "md1")),
        vec!["fixes_unverified", "not_covered"]
    );
}

/// Recording a finding by attesting never records or changes a reviewer's
/// verdict. A worker may not `add` a finding (Rule::Review: reviewers,
/// persons, coordinators). The finding it records by attesting leaves every
/// round as it was, backs no reviewer's `findings` verdict, and isn't
/// verified by the worker: only a reviewer's own verdict (here a clean round
/// over its fix) verifies it, recorded as the reviewer's.
#[test]
fn an_attestation_never_records_or_changes_a_reviewers_verdict() {
    let dir = Scratch::new("attest-verdict");
    let mut s = dir.store();
    let env = Fake::new();
    let uuid = node(NODE_A).uuid;
    // The finding author class: a worker can't record one as a
    // reviewer would.
    assert_eq!(
        code(run_env(&mut s, &env, "w", Worker, finding("forged"))),
        "entry.not_allowed"
    );
    round(&mut s, "c1", "c2", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c2", "verdict": "clean"}),
    )
    .expect("complete V1");
    let v1 = s.entry(&uuid, "V1").expect("read").expect("V1");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "attest", "title": "unrecorded", "at": "c3", "commits": ["c3"]}),
    )
    .expect("attest");
    // The closed round's record, verdict included, is unchanged.
    assert_eq!(s.entry(&uuid, "V1").expect("read").expect("V1"), v1);
    // The worker can't verify it, nor complete a round.
    assert_eq!(
        code(run_env(
            &mut s,
            &env,
            "w",
            Worker,
            json!({"op": "verify", "entry": "F1", "at": "c3"}),
        )),
        "entry.not_allowed"
    );
    round_with(&mut s, "c2", "c3", "m2", None);
    assert_eq!(
        code(run_env(
            &mut s,
            &env,
            "w",
            Worker,
            json!({"op": "review.complete", "round": "V2", "range": "c2..c3", "verdict": "clean"}),
        )),
        "entry.not_allowed"
    );
    // It backs no reviewer's `findings` verdict: only the reviewer's
    // own finding does.
    assert!(matches!(
        run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "review.complete", "round": "V2", "range": "c2..c3", "verdict": "findings"}),
        ),
        Err(EntryError::VerdictUnbacked { .. })
    ));
    assert_eq!(state(&s, "V2"), "requested");
    assert_eq!(state(&s, "F1"), "fixed");
    // The reviewer's clean verdict over its fix verifies it, as the
    // reviewer's.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V2", "range": "c2..c3", "verdict": "clean"}),
    )
    .expect("complete V2");
    assert_eq!(state(&s, "F1"), "verified");
    let history = s.entry_history(&uuid, "F1").expect("events");
    let ops: Vec<(&str, &str)> = history
        .iter()
        .map(|e| (e.op.as_str(), e.by.as_str()))
        .collect();
    assert_eq!(
        ops,
        vec![
            ("open", "w"),
            ("fix", "w"),
            ("attest", "w"),
            ("verify", "rev")
        ]
    );
}

/// K6c R1 to R3: a requirement a review left `unmet`, its fix attested by one
/// who may fix (`--commits` naming the fix), settles `requirements_open` once
/// a main tip holds every fix commit and an anchored walk of closed rounds is
/// in the head's history; the gate names it under `attested`, and it stays
/// `unmet`. With no fix commit named, one the verdict's head already holds, a
/// verdict with no head, at a head or main that misses one, or with only an
/// unanchored closed round (V1 F2), it doesn't; a review's later `unmet`
/// drops the attestation; an unverified or met requirement can't be attested;
/// a reviewer can't attest.
#[test]
fn an_attested_unmet_requirement_settles_once_main_holds_its_fix() {
    let dir = Scratch::new("attest-req");
    let mut s = dir.store();
    let mut env = Fake::new();
    // Main's merge of the lane at c3, off c1.
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    let uuid = node(NODE_A).uuid;
    let reqs = [requirement("R1")];
    let gate =
        |s: &Store, env: &Fake, at: &str| s.entry_gate(&uuid, &reqs, &sha(at), env).expect("gate");
    let reasons = |g: &Gate| g.failures.iter().map(|f| f.reason).collect::<Vec<_>>();
    // Only a requirement a review left unmet: none recorded, or met.
    let attest =
        |commits: Value| json!({"op": "attest", "entry": "R1", "at": "c3", "commits": commits});
    assert_eq!(
        code(run(&mut s, "w", Worker, attest(json!(["c3"])))),
        "entry.not_found"
    );
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R2", "state": "met"}),
    )
    .expect("R2 met");
    assert_eq!(
        code(run(
            &mut s,
            "w",
            Worker,
            json!({"op": "attest", "entry": "R2", "at": "c3", "commits": ["c3"]}),
        )),
        "entry.bad_transition"
    );
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R1", "state": "unmet", "at": "c2"}),
    )
    .expect("R1 unmet");
    assert_eq!(reasons(&gate(&s, &env, "m1")), vec!["requirements_open"]);
    // No fix commit named: refused, as a finding's attestation naming
    // commits is (its commits are its fixes').
    assert_eq!(
        code(run(&mut s, "w", Worker, attest(json!([])))),
        "entry.bad_op"
    );
    assert_eq!(
        code(run(
            &mut s,
            "w",
            Worker,
            json!({"op": "attest", "entry": "F9", "at": "c3", "commits": ["c3"]}),
        )),
        "entry.not_found"
    );
    // A reviewer may not attest.
    assert_eq!(
        code(run(&mut s, "rev", Reviewer, attest(json!(["c3"])))),
        "entry.not_allowed"
    );
    // Only commits after the verdict: c2, where R1 was judged unmet,
    // already holds c1 and c2.
    for before in [json!(["c2"]), json!(["c3", "c1"])] {
        let refused = run(&mut s, "w", Worker, attest(before)).expect_err("before");
        assert!(
            matches!(refused, EntryError::FixBeforeVerdict { ref at, .. } if at.as_deref() == Some(sha("c2").as_str())),
            "{refused:?}"
        );
        assert_eq!(refused.code(), Some("entry.bad_transition"));
    }
    // A verdict that names no head can't be told a fix after.
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R3", "state": "unmet"}),
    )
    .expect("R3 unmet");
    assert!(matches!(
        run(
            &mut s,
            "w",
            Worker,
            json!({"op": "attest", "entry": "R3", "at": "c3", "commits": ["c3"]}),
        ),
        Err(EntryError::FixBeforeVerdict { at: None, .. })
    ));
    run(&mut s, "w", Worker, attest(json!(["c3"]))).expect("attest R1");
    let r1 = s.entry(&uuid, "R1").expect("read").expect("R1");
    assert_eq!(r1.state, "unmet");
    assert_eq!(r1.data["attested"]["commits"], json!([sha("c3")]));
    assert_eq!(r1.data["attested"]["sha"], json!(sha("c3")));
    // No main ref, or a main tip that misses the fix: still open (R2).
    let g = gate(&s, &env, "m1");
    assert_eq!(reasons(&g), vec!["requirements_open"]);
    assert_eq!(g.failures[0].items, vec!["R1".to_string()]);
    assert!(g.attested.is_empty());
    env.main = Some(vec!["c2"]);
    assert_eq!(reasons(&gate(&s, &env, "m1")), vec!["requirements_open"]);
    // Landed, but with no closed round, or only an unanchored one, no
    // walk is read: still open.
    env.main = Some(vec!["m1"]);
    let g = gate(&s, &env, "m1");
    assert_eq!(reasons(&g), vec!["requirements_open"], "{:?}", g.failures);
    assert!(g.attested.is_empty());
    round_with(&mut s, "c1", "c2", "m-loose", None);
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c2", "verdict": "clean"}),
    )
    .expect("complete unanchored");
    let g = gate(&s, &env, "m1");
    assert_eq!(reasons(&g), vec!["requirements_open"], "{:?}", g.failures);
    assert!(g.range.is_none() && g.attested.is_empty());
    // An anchored round's walk: settled by attestation.
    round(&mut s, "c1", "c2", "m-round");
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V2", "range": "c1..c2", "verdict": "clean"}),
    )
    .expect("complete");
    let g = gate(&s, &env, "m1");
    assert!(g.ok(), "{:?}", g.failures);
    // Named apart from met ones (R3), and never moved to met.
    assert_eq!(
        g.attested,
        vec![json!({
            "entry": "R1", "by": "w", "sha": sha("c3"),
            "commits": [{"commit": sha("c3"), "by": "main", "tip": sha("m1")}],
        })]
    );
    assert_eq!(state(&s, "R1"), "unmet");
    // A head that misses the fix commit: open again.
    assert_eq!(reasons(&gate(&s, &env, "e1")), vec!["requirements_open"]);
    // The settle record keeps what was attested.
    let link = node(NODE_A);
    let at = sha("m1");
    let settle = Settle {
        node: &link,
        requirements: &reqs,
        at: &at,
        revision: "sha256:rev",
        changeset: None,
        reason: None,
    };
    let tx = s.conn.transaction().expect("tx");
    settle_in(&tx, "w", &settle, &env).expect("settles");
    tx.commit().expect("commit");
    let records = s.ledger_settles(&link).expect("settles");
    assert_eq!(records[0]["attested"], json!(g.attested));
    // A review's later `unmet` drops the attestation: the fix needs a
    // new one.
    for state in ["met", "unmet"] {
        run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "req", "req": "R1", "state": state, "at": "c2"}),
        )
        .expect(state);
    }
    let r1 = s.entry(&uuid, "R1").expect("read").expect("R1");
    assert!(!r1.data.contains_key("attested"));
    assert_eq!(reasons(&gate(&s, &env, "m1")), vec!["requirements_open"]);
    // The ops' history records the attestation.
    let ops: Vec<String> = s
        .entry_history(&uuid, "R1")
        .expect("events")
        .into_iter()
        .map(|e| e.op)
        .collect();
    assert_eq!(ops.iter().filter(|o| *o == "attest").count(), 1, "{ops:?}");
}

/// K6c with K6b: a requirement's attested fix commit, made after the
/// final round, covers itself once a main tip holds it, as an attested
/// finding's fix does; not landed, it covers nothing.
#[test]
fn an_attested_landed_requirement_fix_covers_the_reviewed_path_it_changed() {
    let dir = Scratch::new("attest-req-walk");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("d1", Some("c3"));
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/a.rs"]);
    env.paths.insert("d1", vec!["src/a.rs"]);
    for (at, oid) in [("c1", "aaa"), ("c2", "bbb"), ("c3", "ccc"), ("d1", "ddd")] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
        );
    }
    // Main's merges of the lane at c3 and at d1, off c1.
    for (m, side) in [("m1", "c3"), ("md1", "d1")] {
        env.parents.insert(m, Some("c1"));
        env.sides.insert(m, side);
    }
    env.main = Some(vec!["m1"]);
    let reqs = [requirement("R1")];
    let gate = |s: &Store, env: &Fake, at: &str| {
        s.entry_gate(&node(NODE_A).uuid, &reqs, &sha(at), env)
            .expect("gate")
    };
    let reasons = |g: &Gate| g.failures.iter().map(|f| f.reason).collect::<Vec<_>>();
    round(&mut s, "c1", "c3", "m1");
    for op in [
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
        json!({"op": "req", "req": "R1", "state": "unmet", "at": "c3"}),
    ] {
        run_env(&mut s, &env, "rev", Reviewer, op).expect("review");
    }
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "attest", "entry": "R1", "at": "d1", "commits": ["d1"]}),
    )
    .expect("attest");
    // Not landed: open, and d1 isn't covered.
    let g = gate(&s, &env, "md1");
    assert_eq!(reasons(&g), vec!["not_covered", "requirements_open"]);
    assert_eq!(g.landings.len(), 1);
    assert!(g.attested.is_empty());
    // Landed: the attested fix covers itself.
    env.main = Some(vec!["md1"]);
    let g = gate(&s, &env, "md1");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.attested.len(), 1);
    assert_eq!(state(&s, "R1"), "unmet");

    // The old fix no longer covers the walk or the rewritten requirement.
    env.terms = "edited";
    let mut edited = reqs;
    edited[0].digest = "R1-edited".into();
    let g = s
        .entry_gate(&node(NODE_A).uuid, &edited, &sha("md1"), &env)
        .expect("gate");
    assert_eq!(reasons(&g), vec!["not_covered", "requirements_open"]);
    assert!(g.attested.is_empty());
    let attest = json!({"op": "attest", "entry": "R1", "at": "d1", "commits": ["d1"]});
    assert_eq!(
        code(run_env(&mut s, &env, "w", Worker, attest)),
        "entry.bad_transition"
    );
    let mut unmet = json!({"op": "req", "req": "R1", "state": "unmet", "at": "c3"});
    let retry = run_env(&mut s, &env, "rev", Reviewer, unmet.clone());
    assert!(matches!(retry, Err(EntryError::StaleRequirement { .. })));
    unmet["text"] = json!("reviewed the revised terms");
    env.round_terms[0].digest = "R1-edited".into();
    open_from(&mut s, &env, "orchestrator", &["rev"], "m2", ("c1", "c3"));
    run_env(&mut s, &env, "rev", Reviewer, unmet).expect("fresh review");
    assert!(!entry_a(&s, "R1").data.contains_key("attested"));
}

#[test]
fn the_gate_fails_each_condition_alone_and_residuals_settle_what_they_may() {
    let dir = Scratch::new("gate");
    let mut s = dir.store();
    // Main's merge of the lane at c3, off c1.
    let mut env = Fake::new();
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    round(&mut s, "c1", "c3", "m-round");
    let uuid = node(NODE_A).uuid;
    let gate = |s: &Store, at: &str| {
        s.entry_gate(&uuid, &[requirement("R1")], &sha(at), &env)
            .expect("gate")
    };
    assert_eq!(gate(&s, "m1").failures[0].reason, "requirements_open");
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R1", "state": "met", "at": "c3"}),
    )
    .expect("met");
    assert!(gate(&s, "m1").ok());
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "t", "severity": "blocker"}),
    )
    .expect("F1");
    assert_eq!(gate(&s, "m1").failures[0].reason, "findings_open");
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    assert_eq!(gate(&s, "m1").failures[0].reason, "fixes_unverified");
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c3"}),
    )
    .expect("verify");
    // No closed round covers it yet.
    assert_eq!(gate(&s, "m1").failures[0].reason, "not_covered");
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    assert!(gate(&s, "m1").ok());
    // At a head without the verified SHA: not waivable.
    let off = gate(&s, "e1");
    assert_eq!(off.failures[0].reason, "not_contained");
    assert!(!off.failures[0].residual);
    // A minor finding left fixed only warns.
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "nit", "severity": "minor"}),
    )
    .expect("F2");
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c3"}),
    )
    .expect("fix");
    let g = gate(&s, "m1");
    assert!(g.ok());
    assert_eq!(g.warnings[0].items, vec!["F2".to_string()]);
    // A coordinator's residual on a blocking question passes condition 3.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "ask", "title": "ok?", "blocking": true}),
    )
    .expect("Q1");
    assert!(!gate(&s, "m1").ok());
    let r = run(
        &mut s,
        "orchestrator",
        Coordinator,
        json!({"op": "residual", "entry": "Q1", "text": "ship without"}),
    )
    .expect("residual");
    assert_eq!(r.changed.last().map(|c| c.to.as_str()), Some("residual"));
    assert_eq!(state(&s, "Q1"), "open");
    assert!(gate(&s, "m1").ok());
    assert_eq!(gate(&s, "m1").upto, s.ledger_upto(&uuid).expect("upto"));
}

#[test]
fn the_gate_keeps_rejected_findings_severity_dependent() {
    let dir = Scratch::new("gate-rejected");
    let mut s = dir.store();
    for (entry, severity) in [("F1", "minor"), ("F2", "major")] {
        run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "add", "kind": "finding", "title": entry, "severity": severity}),
        )
        .expect("add");
        run(
            &mut s,
            "w",
            Worker,
            json!({"op": "reject", "entry": entry, "text": "intended"}),
        )
        .expect("reject");
        assert_eq!(state(&s, entry), "rejected");
    }
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("c1"), &Fake::new())
        .expect("gate");
    assert_eq!(reasons_of(&g), ["findings_open"]);
    assert_eq!(g.failures[0].items, ["F2"]);
    assert!(g.warnings.is_empty());
}

#[test]
fn the_gate_accepts_outdated_duplicate_and_residual_findings() {
    let dir = Scratch::new("gate-settled-findings");
    let mut s = dir.store();
    let uuid = node(NODE_A).uuid;
    for (entry, expected, actor, class, op) in [
        (
            "F1",
            "outdated",
            "rev",
            Reviewer,
            json!({"op": "outdated", "entry": "F1"}),
        ),
        (
            "F2",
            "duplicate",
            "rev",
            Reviewer,
            json!({"op": "duplicate", "entry": "F2", "of": "F1"}),
        ),
        (
            "F3",
            "residual",
            "orchestrator",
            Coordinator,
            json!({"op": "residual", "entry": "F3", "text": "accepted"}),
        ),
    ] {
        run(&mut s, "rev", Reviewer, finding(entry)).expect("add");
        run(&mut s, actor, class, op).expect(expected);
        assert_eq!(state(&s, entry), expected);
        let g = s
            .entry_gate(&uuid, &[], &sha("c1"), &Fake::new())
            .expect("gate");
        assert!(g.ok(), "{expected}: {g:?}");
        assert!(g.warnings.is_empty(), "{expected}: {g:?}");
    }
}

#[test]
fn a_repeated_finding_names_the_open_one() {
    let dir = Scratch::new("dup");
    let mut s = dir.store();
    let add = json!({"op": "add", "kind": "finding", "title": "same", "anchor": {"path": "a.rs", "line": 2}});
    run(&mut s, "rev", Reviewer, add.clone()).expect("F1");
    let again = run(&mut s, "rev2", Reviewer, add.clone()).expect("again");
    assert_eq!(again.existing, Some(format!("{NODE_A}#F1")));
    // It seconds F1: one `second` event, state unchanged.
    assert_eq!(again.changed.len(), 1);
    assert_eq!(again.changed[0].op, "second");
    assert_eq!(state(&s, "F1"), "open");
    // A higher severity raises F1's; a lower one never lowers it.
    let mut blocker = add.clone();
    blocker["severity"] = json!("blocker");
    run(&mut s, "rev3", Reviewer, blocker).expect("raise");
    let mut minor = add.clone();
    minor["severity"] = json!("minor");
    run(&mut s, "rev4", Reviewer, minor).expect("no lower");
    let f = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(f.severity.as_deref(), Some("blocker"));
    // A fixed finding isn't repeated: the same add opens F2.
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    let fresh = run(&mut s, "rev", Reviewer, add).expect("new");
    assert_eq!(fresh.changed[0].id, "F2");
    assert_eq!(fresh.existing, None);
}

#[test]
fn a_round_closes_only_by_its_named_reviewers_completing_it() {
    let dir = Scratch::new("review");
    let mut s = dir.store();
    let a = node(NODE_A);
    {
        let tx = s.conn.transaction().expect("tx");
        open_review_from_mail_in(
            &tx,
            &a,
            "review P3",
            (&sha("c1"), &sha("c3")),
            &["rev1".into(), "role:review".into()],
            "orchestrator",
            "m1",
            1,
            None,
            &Default::default(),
            RoundKind::Code,
            None,
            &Fake::new(),
        )
        .expect("open");
        tx.commit().expect("commit");
    }
    let complete = |range: &str| json!({"op": "review.complete", "round": "V1", "range": range, "verdict": "clean"});
    assert_eq!(
        code(run(&mut s, "rev1", Reviewer, complete("c1..c2"))),
        "entry.range_mismatch"
    );
    assert_eq!(
        code(run(&mut s, "rev3", Reviewer, complete("c1..c3"))),
        "entry.not_allowed"
    );
    assert_eq!(
        code(run(&mut s, "w", Worker, complete("c1..c3"))),
        "entry.not_allowed"
    );
    run(&mut s, "rev1", Reviewer, complete("c1..c3")).expect("rev1");
    assert_eq!(state(&s, "V1"), "answered");
    assert_eq!(
        code(run(&mut s, "rev1", Reviewer, complete("c1..c3"))),
        "entry.bad_transition"
    );
    run(&mut s, "rev2", Reviewer, complete("c1..c3")).expect("the role's holder");
    assert_eq!(state(&s, "V1"), "closed");
    let v = s.entry(&a.uuid, "V1").expect("r").expect("V1");
    assert_eq!(
        v.completed_by(),
        vec!["rev1".to_string(), "role:review".into()]
    );
    assert_eq!(v.snapshot()["completed"][1]["by"], "rev2");
}

#[test]
fn op_objects_refuse_unknown_fields_and_any_actor() {
    let bad = |v: Value| match v {
        Value::Object(m) => Op::from_object(&m).expect_err("refused").code(),
        _ => None,
    };
    assert_eq!(
        bad(json!({"op": "fix", "entry": "F1", "sha": "c2", "actor": "rev"})),
        Some("entry.bad_op")
    );
    assert_eq!(
        bad(json!({"op": "verify", "entry": "F1", "at": "c2", "as": "human:peer"})),
        Some("entry.bad_op")
    );
    assert_eq!(
        bad(json!({"op": "add", "kind": "review", "title": "t"})),
        Some("entry.bad_op")
    );
    assert_eq!(bad(json!({"op": "nope"})), Some("entry.bad_op"));
    // A missing field names itself, never reads as an unknown op.
    let missing = Op::from_object(
        json!({"op": "add", "kind": "finding", "text": "x"})
            .as_object()
            .expect("obj"),
    )
    .expect_err("no title");
    assert_eq!(
        missing.to_string(),
        "the op's title is missing, not valid, or not one this op takes"
    );
    let unknown =
        Op::from_object(json!({"op": "nope"}).as_object().expect("obj")).expect_err("nope");
    assert_eq!(unknown.to_string(), "not a ledger op");
    assert_eq!(
        bad(json!({"op": "review.complete", "round": "F1", "range": "a..b", "verdict": "clean"})),
        Some("entry.bad_op")
    );
    let o = op(json!({"op": "fix", "entry": format!("{NODE_B}#F3"), "sha": "c2"}));
    assert!(
        matches!(o.action, Action::Fix { ref entry, .. } if entry.node.as_deref() == Some(NODE_B) && entry.id == "F3")
    );
}

/// A node with an entry of every kind, a residual, and requirements met,
/// waived and still unverified, for the `# Ledger` writer's tests.
fn every_kind(s: &mut Store) {
    let mut env = Fake::new();
    env.paths.insert("c3", vec!["src/a.rs"]);
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("c3", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
    let ok = |s: &mut Store, actor: &str, class: Class, v: Value| {
        run_env(s, &env, actor, class, v.clone()).unwrap_or_else(|e| panic!("{v}: {e}"));
    };
    ok(
        s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "Leaks <!-- a lease -->", "anchor": "src/a.rs:3"}),
    );
    ok(
        s,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c3"}),
    );
    round(s, "c1", "c3", "m1");
    ok(
        s,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c3"}),
    );
    ok(
        s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "severity": "minor", "title": "Off by -->one"}),
    );
    ok(
        s,
        "orch",
        Coordinator,
        json!({"op": "residual", "entry": "F2", "text": "later\n# Ledger\n<!-- x"}),
    );
    ok(
        s,
        "w",
        Worker,
        json!({"op": "add", "kind": "question", "title": "Which way?", "asked_of": "orch"}),
    );
    ok(
        s,
        "w",
        Worker,
        json!({"op": "propose", "title": "Use the store"}),
    );
    ok(
        s,
        "w",
        Worker,
        json!({"op": "add", "kind": "issue", "title": "Flaky test"}),
    );
    ok(
        s,
        "rev",
        Reviewer,
        json!({"op": "req", "req": "R1", "state": "met", "at": "c3"}),
    );
    ok(
        s,
        "human:peer",
        Person,
        json!({"op": "req", "req": "R2", "state": "waived", "text": "not in 0.7.1"}),
    );
}

const LEDGER_NODE: &str = "---\nid: x\nstatus: todo\nupdated: 1\n---\n# Overview\n\nText.\n\n# Requirements\n\n- R1: The writer shall render the strip's grammar.\n- R2: The writer shall cap its lines.\n- R3 (adds edd-x#R1): The writer shall cap its section.\n";

/// The writer's section for every entry kind and
/// a node with requirements, written into the node file, strips back to the
/// file's own text; rewriting it replaces it whole, and the same section
/// leaves the same bytes.
#[test]
fn the_ledger_section_strips_back_for_every_kind() {
    let dir = Scratch::new("ledger-writer");
    let mut s = dir.store();
    every_kind(&mut s);
    let reqs = ["R1", "R2", "R3"].map(requirement);
    assert_eq!(s.ledger_section(&node(NODE_B), &[]).expect("none"), None);
    let section = s
        .ledger_section(&node(NODE_A), &reqs)
        .expect("section")
        .expect("a ledger");
    let lines: Vec<&str> = section.lines().collect();
    let upto = s.ledger_upto(&node(NODE_A).uuid).expect("upto");
    assert_eq!(lines[0], "# Ledger");
    assert_eq!(lines[1], "");
    assert_eq!(lines[2], format!("<!-- mdkg:ledger begin upto={upto} -->"));
    assert_eq!(lines[lines.len() - 1], "<!-- mdkg:ledger end -->");
    let short = &sha("c3")[..12];
    let want = [
        "- D1 proposed by w: Use the store".to_string(),
        format!("- F1 major verified@{short} by rev: Leaks  a lease  (src/a.rs:3)"),
        "- F2 minor residual by orch: Off by one; reason: later# Ledger x".to_string(),
        "- I1 open by w: Flaky test".to_string(),
        "- Q1 open by w: Which way?".to_string(),
        format!("- R1 met@{short} by rev"),
        "- R2 waived by human:peer: not in 0.7.1".to_string(),
        "- R3 unverified".to_string(),
        format!(
            "- V1 requested by orchestrator: review ({}..{short})",
            &sha("c1")[..12]
        ),
    ];
    assert_eq!(&lines[3..lines.len() - 1], &want[..], "{section}");
    assert_eq!(section.matches("<!--").count(), 2, "{section}");
    assert_eq!(section.matches("-->").count(), 2, "{section}");
    for file in [
        LEDGER_NODE.to_string(),
        LEDGER_NODE.replace('\n', "\r\n"),
        "---\nid: x\n---\n".to_string(),
        String::new(),
    ] {
        let written = with_ledger_section(file.as_bytes(), &section).expect("written");
        // In the file's own line ending.
        let ending = if file.starts_with("---\r\n") {
            section.replace('\n', "\r\n")
        } else {
            section.clone()
        };
        assert!(written.ends_with(ending.as_bytes()), "{file:?}");
        assert_eq!(
            node_revision_text(&written),
            node_revision_text(file.as_bytes()),
            "{file:?}"
        );
        assert_eq!(
            with_ledger_section(&written, &section).as_deref(),
            Some(&written[..]),
            "the same section, the same bytes: {file:?}"
        );
    }
    // A later section replaces the writer's own whole.
    let written = with_ledger_section(LEDGER_NODE.as_bytes(), &section).expect("written");
    run(
        &mut s,
        "w",
        Worker,
        json!({"op": "add", "kind": "issue", "title": "Later"}),
    )
    .expect("I2");
    let later = s
        .ledger_section(&node(NODE_A), &reqs)
        .expect("later")
        .expect("a ledger");
    assert_ne!(later, section);
    let rewritten = with_ledger_section(&written, &later).expect("rewritten");
    assert_eq!(
        rewritten,
        [LEDGER_NODE.as_bytes(), later.as_bytes()].concat()
    );
    assert_eq!(
        node_revision_text(&rewritten),
        node_revision_text(LEDGER_NODE.as_bytes())
    );
}

/// A file's own section can be taken out again, leaving exactly the file it
/// was written into; a file without one has none.
#[test]
fn the_writers_section_comes_out_whole() {
    let section = render_ledger_section(NODE_A, 3, &[], &Default::default(), &["R1".into()]);
    for file in [LEDGER_NODE.to_string(), LEDGER_NODE.replace('\n', "\r\n")] {
        let written = with_ledger_section(file.as_bytes(), &section).expect("written");
        assert_eq!(
            without_ledger_section(&written).as_deref(),
            Some(file.as_bytes())
        );
        assert_eq!(without_ledger_section(file.as_bytes()), None);
    }
}

/// A file that can't take a section the strip removes again gets none:
/// another `# Ledger` heading, an unclosed fence, no final newline, an
/// unclosed front matter.
#[test]
fn a_file_that_cannot_strip_the_section_back_gets_none() {
    let section = render_ledger_section(NODE_A, 3, &[], &Default::default(), &["R1".into()]);
    assert_eq!(
        section,
        "# Ledger\n\n<!-- mdkg:ledger begin upto=3 -->\n- R1 unverified\n<!-- mdkg:ledger end -->\n"
    );
    for file in [
        "# Body\n\n# Ledger\n\nMy own notes.\n",
        "# Body\n\n```\nopen fence\n",
        "# Body\n\nText.",
        "---\nid: x\nstatus: todo\n",
    ] {
        assert_eq!(
            with_ledger_section(file.as_bytes(), &section),
            None,
            "{file:?}"
        );
    }
}

/// The caps: each line at most 240 bytes, cut at a character
/// boundary, and the section at most 16 KiB, ending in the `more` line;
/// either way it still strips back.
#[test]
fn the_ledger_section_is_capped_and_still_strips_back() {
    let entry = |n: u64, title: &str| Entry {
        node: node(NODE_A),
        id: format!("I{n}"),
        kind: Kind::Issue,
        state: "open".into(),
        severity: None,
        slot: None,
        blocking: false,
        title: title.into(),
        text: None,
        data: Map::new(),
        opened_ms: 1,
        updated_ms: 1,
    };
    let long = "é".repeat(150);
    let entries: Vec<Entry> = (1..=400).map(|n| entry(n, &long)).collect();
    let section = render_ledger_section(NODE_A, 9, &entries, &Default::default(), &[]);
    assert!(section.len() <= LEDGER_SECTION_MAX, "{}", section.len());
    assert!(section.lines().all(|l| l.len() <= LEDGER_LINE_MAX));
    let more = section.lines().rev().nth(1).expect("more");
    let shown = section.lines().filter(|l| l.starts_with("- I")).count();
    assert_eq!(
        more,
        format!("- … {} more: mdkg entry list {NODE_A}", 400 - shown)
    );
    let written = with_ledger_section(LEDGER_NODE.as_bytes(), &section).expect("written");
    assert_eq!(
        node_revision_text(&written),
        node_revision_text(LEDGER_NODE.as_bytes())
    );
}

// ---- Withdrawal: a routing request's round, withdrawn as its
// named reviewer's round opens.

/// A round on NODE_A over `base..head`, from `sender` to `to`, as a
/// request's send opens it, against `env` (its routing designation).
fn open_from(
    s: &mut Store,
    env: &dyn Env,
    sender: &str,
    to: &[&str],
    request: &str,
    range: (&str, &str),
) -> Entry {
    let tx = s.conn.transaction().expect("tx");
    let to: Vec<String> = to.iter().map(|m| m.to_string()).collect();
    let changed = open_round_in(
        &tx,
        &node(NODE_A),
        "review",
        (&sha(range.0), &sha(range.1)),
        &to,
        sender,
        request,
        1,
        RoundKind::Code,
        env,
    )
    .expect("round")
    .expect("opened");
    tx.commit().expect("commit");
    s.entry(&node(NODE_A).uuid, &changed.changed.id)
        .expect("read")
        .expect("the round")
}

/// `inner`'s classes, where it defines none: `rev*` a reviewer, any
/// other actor unjudged. For [`Fake`]-based withdrawals, whose
/// successors must be reviewers.
struct WithReviewers<'a>(&'a dyn Env);

impl Env for WithReviewers<'_> {
    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        self.0.node(handle)
    }
    fn commit(&self, sha: &str) -> Result<String, EntryError> {
        self.0.commit(sha)
    }
    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        self.0.contains(ancestor, head)
    }
    fn holds(&self, actor: &str, role: &str) -> bool {
        self.0.holds(actor, role)
    }
    fn definitions(&self, actor: &str) -> Result<Option<(Class, Vec<String>)>, EntryError> {
        Ok(match self.0.definitions(actor)? {
            Some(found) => Some(found),
            None if actor.starts_with("rev") => Some((Reviewer, Vec::new())),
            None => None,
        })
    }
    fn in_turn(&self, actor: &str) -> Result<bool, EntryError> {
        self.0.in_turn(actor)
    }
    fn node_folder(&self, node: &NodeLink) -> Result<NodeFolder, EntryError> {
        self.0.node_folder(node)
    }
    fn routing_mailboxes(&self) -> Result<Vec<String>, EntryError> {
        self.0.routing_mailboxes()
    }
}

/// `sender` withdraws round `source` (opened by `request`) for a new
/// round over `range` to `to`, opened by request `id`, in one
/// transaction committed only when it succeeds.
#[allow(clippy::too_many_arguments)]
fn replace(
    s: &mut Store,
    env: &dyn Env,
    sender: &str,
    source: &str,
    request: &str,
    to: &[&str],
    id: &str,
    range: (&str, &str),
) -> Result<RoundReplaced, EntryError> {
    let tx = s.conn.transaction().expect("tx");
    let to: Vec<String> = to.iter().map(|m| m.to_string()).collect();
    let replaced = replace_round_in(
        &tx,
        &node(NODE_A),
        "review",
        (&sha(range.0), &sha(range.1)),
        &to,
        sender,
        id,
        2,
        RoundKind::Code,
        &WithdrawRound {
            round: source,
            request,
            reason: Some("routed to its reviewer"),
        },
        env,
        &WithReviewers(env),
    );
    if replaced.is_ok() {
        tx.commit().expect("commit");
    }
    replaced
}

fn entry_of(s: &Store, id: &str) -> Entry {
    s.entry(&node(NODE_A).uuid, id).expect("read").expect(id)
}

fn the_code<T: std::fmt::Debug>(r: Result<T, EntryError>) -> &'static str {
    r.expect_err("refused").code().expect("a code")
}

/// The log record `log_seq` names.
fn log_record(s: &Store, log_seq: u64) -> Value {
    let text: String = s
        .conn
        .query_row(
            "SELECT record FROM log WHERE seq = ?1",
            params![sql(log_seq)],
            |r| r.get(0),
        )
        .expect("record");
    serde_json::from_str(&text).expect("json")
}

/// R1 (designation): a request whose sole recipient is a routing
/// mailbox the graph designates, other than its sender, opens a round
/// marked with it; a named reviewer's, mixed recipients', a
/// self-addressed one's and an undesignated mailbox's record null.
#[test]
fn only_a_sole_designated_routing_recipient_marks_a_round() {
    let dir = Scratch::new("routing-mark");
    let mut s = dir.store();
    let env = Fake::new();
    let marked = open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    assert_eq!(marked.data["routing"], "host");
    for (sender, to, id) in [
        ("wrk", vec!["rev"], "rr-2"),
        ("wrk", vec!["host", "rev"], "rr-3"),
        ("host", vec!["host"], "rr-4"),
        ("wrk", vec!["router"], "rr-5"),
    ] {
        let mut s = Scratch::new("routing-null").store();
        let e = open_from(&mut s, &env, sender, &to, id, ("c1", "c2"));
        assert_eq!(
            e.data.get("routing"),
            Some(&Value::Null),
            "{to:?} from {sender}"
        );
    }
    // The mark is in the open's own snapshot.
    let events = s
        .entry_history(&node(NODE_A).uuid, &marked.id)
        .expect("history");
    let record = log_record(&s, events[0].log_seq.expect("logged"));
    assert_eq!(record["body"]["snapshot"]["routing"], "host", "{record:#}");
}

/// R1 and R3: the routing mailbox withdraws its untaken round as the
/// named reviewer's round opens, in one transaction: the source is
/// `closed`, `withdrawn` for the successor's request and round, its
/// opener, recipients, range, request and empty completions kept; the
/// successor is a fresh round over the same range naming its
/// predecessor. The withdrawal is recorded as `review.withdraw` with
/// its actor, time, reason and successor request, and logged as an
/// `entry.change` with the disposition in its snapshot. The same
/// request again returns the first receipt and changes nothing; another
/// request naming the withdrawn round is refused.
#[test]
fn a_routing_round_is_withdrawn_as_its_successor_opens_and_a_repeat_changes_nothing() {
    let dir = Scratch::new("withdraw");
    let mut s = dir.store();
    let env = Fake::new();
    let before = open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    let done = replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev"],
        "rr-2",
        ("c1", "c2"),
    )
    .expect("replaced");
    assert_eq!(done.withdrawn, format!("{NODE_A}#V1"));
    assert_eq!(done.withdrawn_request, "rr-1");
    assert_eq!(done.successor, format!("{NODE_A}#V2"));
    assert_eq!(
        done.anchored.as_deref(),
        Some("first"),
        "the work base kept"
    );
    assert!(!done.repeat);
    assert_eq!(
        done.changed
            .iter()
            .map(|c| (c.id.as_str(), c.op.as_str()))
            .collect::<Vec<_>>(),
        [("V1", "review.withdraw"), ("V2", "open")]
    );
    let source = entry_of(&s, "V1");
    assert_eq!(source.state, "closed");
    assert!(source.is_withdrawn());
    assert_eq!(source.data["withdrawn"]["by"], "host");
    assert_eq!(source.data["withdrawn"]["successor"], "rr-2");
    assert_eq!(source.data["withdrawn"]["successor_round"], "V2");
    assert_eq!(source.data["withdrawn"]["repair"], false);
    for kept in [
        "opened",
        "reviewers",
        "range",
        "request",
        "completed",
        "routing",
    ] {
        assert_eq!(source.data[kept], before.data[kept], "{kept}");
    }
    let next = entry_of(&s, "V2");
    assert_eq!(next.state, "requested");
    assert_eq!(next.data["predecessor"], format!("{NODE_A}#V1"));
    assert_eq!(next.data["request"], "rr-2");
    assert_eq!(next.reviewers(), ["rev"]);
    assert_eq!(next.range(), source.range());
    assert_eq!(next.data["routing"], Value::Null);
    let history = s.entry_history(&node(NODE_A).uuid, "V1").expect("history");
    let last = history.last().expect("withdrawal");
    assert_eq!(
        (last.op.as_str(), last.from.as_deref(), last.to.as_str()),
        ("review.withdraw", Some("requested"), "closed")
    );
    assert_eq!(last.by, "host");
    assert_eq!(last.at_ms, 2);
    assert_eq!(last.message.as_deref(), Some("rr-2"));
    assert_eq!(last.note.as_deref(), Some("routed to its reviewer"));
    let record = log_record(&s, last.log_seq.expect("logged"));
    assert_eq!(record["kind"], "entry.change");
    assert_eq!(record["body"]["op"], "review.withdraw");
    assert_eq!(record["body"]["snapshot"]["withdrawn"]["successor"], "rr-2");
    assert_eq!(record["body"]["snapshot"]["state"], "closed", "{record:#}");
    let opened = s.entry_history(&node(NODE_A).uuid, "V2").expect("history");
    let record = log_record(&s, opened[0].log_seq.expect("logged"));
    assert_eq!(
        record["body"]["snapshot"]["predecessor"],
        format!("{NODE_A}#V1")
    );

    // The same ids again: the first receipt, nothing written.
    let events = |s: &Store| -> i64 {
        s.conn
            .query_row("SELECT COUNT(*) FROM entry_events", [], |r| r.get(0))
            .expect("count")
    };
    let written = events(&s);
    let again = replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev"],
        "rr-2",
        ("c1", "c2"),
    )
    .expect("a repeat");
    assert!(again.repeat);
    assert!(again.changed.is_empty());
    assert_eq!(
        (again.withdrawn.as_str(), again.successor.as_str()),
        (done.withdrawn.as_str(), done.successor.as_str())
    );
    assert_eq!(again.anchored, done.anchored);
    assert_eq!(events(&s), written);
    assert_eq!(review_count(&s, &node(NODE_A)), 2);
    // Another request naming the withdrawn round conflicts.
    let other = replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev"],
        "rr-3",
        ("c1", "c2"),
    );
    assert_eq!(the_code(other), "entry.round_withdrawn");
    assert_eq!(review_count(&s, &node(NODE_A)), 2);
}

/// R2: the routing mailbox it went to, or the node's recognized
/// coordinator, withdraws; the worker on its own request, an unrelated
/// coordinator, a reviewer, a person, the coordinator or the routing
/// mailbox inside a turn, and a routing mailbox holding the node's work
/// are refused with `entry.not_allowed`, writing nothing.
#[test]
fn only_the_routing_mailbox_or_the_nodes_coordinator_withdraws() {
    let classed = |turning: Vec<&'static str>| Classed {
        turning,
        ..Classed::new()
    };
    let setup = |name: &str| {
        let dir = Scratch::new(name);
        let mut s = dir.store();
        lease_node(&mut s, "wrk", NODE_A, "src/a.rs");
        open_from(
            &mut s,
            &classed(Vec::new()),
            "wrk",
            &["host"],
            "rr-1",
            ("c1", "c2"),
        );
        (dir, s)
    };
    for (actor, turning, why) in [
        ("wrk", vec![], "the worker on its own request"),
        ("lone", vec![], "a coordinator of other work"),
        ("rev", vec![], "a reviewer"),
        ("human:peer", vec![], "a person"),
        ("orch", vec!["orch"], "the coordinator inside a turn"),
        ("host", vec!["host"], "the routing mailbox inside a turn"),
    ] {
        let (_dir, mut s) = setup("withdraw-who");
        let refused = replace(
            &mut s,
            &classed(turning),
            actor,
            "V1",
            "rr-1",
            &["rev2"],
            "rr-2",
            ("c1", "c2"),
        );
        assert_eq!(the_code(refused), "entry.not_allowed", "{why}");
        assert_eq!(entry_of(&s, "V1").state, "requested", "{why}");
        assert_eq!(review_count(&s, &node(NODE_A)), 1, "{why}");
    }
    // A routing mailbox holding the node's work withdraws nothing.
    let dir = Scratch::new("withdraw-own");
    let mut s = dir.store();
    lease_node(&mut s, "host", NODE_A, "src/a.rs");
    open_from(
        &mut s,
        &classed(Vec::new()),
        "wrk",
        &["host"],
        "rr-1",
        ("c1", "c2"),
    );
    let refused = replace(
        &mut s,
        &classed(Vec::new()),
        "host",
        "V1",
        "rr-1",
        &["rev2"],
        "rr-2",
        ("c1", "c2"),
    );
    assert_eq!(the_code(refused), "entry.not_allowed");
    for actor in ["host", "orch"] {
        let (_dir, mut s) = setup("withdraw-ok");
        let done = replace(
            &mut s,
            &classed(Vec::new()),
            actor,
            "V1",
            "rr-1",
            &["rev2"],
            "rr-2",
            ("c1", "c2"),
        )
        .unwrap_or_else(|e| panic!("{actor}: {e}"));
        assert_eq!(done.successor, format!("{NODE_A}#V2"), "{actor}");
        assert_eq!(entry_of(&s, "V1").data["withdrawn"]["by"], actor);
    }
    // F1: every successor recipient completes as
    // `review.complete` allows, a committed reviewer or a person: a
    // worker, a role mailbox, another graph's address and an undefined
    // name are refused, writing nothing.
    for to in ["lone", "orch", "role:review", "rev@elsewhere", "ghost"] {
        let (_dir, mut s) = setup("withdraw-successor");
        let refused = replace(
            &mut s,
            &classed(Vec::new()),
            "host",
            "V1",
            "rr-1",
            &[to],
            "rr-2",
            ("c1", "c2"),
        );
        assert_eq!(the_code(refused), "entry.not_withdrawable", "{to}");
        assert_eq!(entry_of(&s, "V1").state, "requested", "{to}");
        assert_eq!(review_count(&s, &node(NODE_A)), 1, "{to}");
    }
    let (_dir, mut s) = setup("withdraw-person");
    replace(
        &mut s,
        &classed(Vec::new()),
        "host",
        "V1",
        "rr-1",
        &["human:peer"],
        "rr-2",
        ("c1", "c2"),
    )
    .expect("a person reviews");
}

/// R2 and R4: only an untaken routing round over the successor's own
/// range is withdrawn, for a fresh request to a named reviewer. A
/// named reviewer's round, mixed recipients, a self-addressed request,
/// another request's id, another range, a successor to the routing
/// mailbox, the worker, the withdrawing actor or another routing
/// mailbox, a round its recipient completed or recorded a finding or
/// verdict on, and an abandoned one are refused, writing nothing.
#[test]
fn a_round_someone_took_or_of_another_shape_is_not_withdrawn() {
    let env = Fake::new();
    let not = |s: &mut Store, source: &str, request: &str, to: &[&str], id, range| {
        let refused = replace(s, &env, "host", source, request, to, id, range);
        let code = the_code(refused);
        assert_eq!(
            review_count(s, &node(NODE_A)),
            source[1..].parse::<usize>().unwrap()
        );
        code
    };
    // Shapes.
    for (sender, to) in [
        ("wrk", vec!["rev"]),
        ("wrk", vec!["host", "rev"]),
        ("host", vec!["host"]),
    ] {
        let mut s = Scratch::new("withdraw-shape").store();
        open_from(&mut s, &env, sender, &to, "rr-1", ("c1", "c2"));
        assert_eq!(
            not(&mut s, "V1", "rr-1", &["rev2"], "rr-2", ("c1", "c2")),
            "entry.not_withdrawable",
            "{to:?} from {sender}"
        );
    }
    let mut s = Scratch::new("withdraw-args").store();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    for (request, to, id, range) in [
        ("rr-x", vec!["rev2"], "rr-2", ("c1", "c2")),
        ("rr-1", vec!["rev2"], "rr-2", ("c1", "c3")),
        ("rr-1", vec!["rev2"], "rr-1", ("c1", "c2")),
        ("rr-1", vec!["host"], "rr-2", ("c1", "c2")),
        ("rr-1", vec!["wrk"], "rr-2", ("c1", "c2")),
        ("rr-1", vec!["rev2", "host"], "rr-2", ("c1", "c2")),
        ("rr-1", vec![], "rr-2", ("c1", "c2")),
    ] {
        assert_eq!(
            not(&mut s, "V1", request, &to, id, range),
            "entry.not_withdrawable",
            "{request} {to:?} {id} {range:?}"
        );
    }
    let routing2 = Fake {
        routing: vec!["host", "router"],
        ..Fake::new()
    };
    assert_eq!(
        the_code(replace(
            &mut s,
            &routing2,
            "host",
            "V1",
            "rr-1",
            &["router"],
            "rr-2",
            ("c1", "c2")
        )),
        "entry.not_withdrawable"
    );
    // Activity on the round refuses it: its recipient's finding on
    // the node since it opened, or a completion.
    let mut s = Scratch::new("withdraw-finding").store();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    run(&mut s, "host", Reviewer, finding("seen")).expect("finding");
    assert_eq!(
        not(&mut s, "V1", "rr-1", &["rev2"], "rr-2", ("c1", "c2")),
        "entry.not_withdrawable"
    );
    let mut s = Scratch::new("withdraw-verdict").store();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    run(
        &mut s,
        "host",
        Reviewer,
        json!({"op": "req", "req": "R1", "state": "met", "at": sha("c2")}),
    )
    .expect("verdict");
    assert_eq!(
        not(&mut s, "V1", "rr-1", &["rev2"], "rr-2", ("c1", "c2")),
        "entry.not_withdrawable"
    );
    // Another actor's finding isn't the round's: it still withdraws.
    let mut s = Scratch::new("withdraw-other").store();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    run(&mut s, "rev", Reviewer, finding("unrelated")).expect("finding");
    replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev2"],
        "rr-2",
        ("c1", "c2"),
    )
    .expect("withdrawn");
}

/// R5's races, each serialized by the store's write lock: a completion
/// or an abandon that wins leaves nothing to withdraw (refused, no
/// successor); a withdrawal that wins refuses the completion (and a
/// relay) and keeps its disposition through a later abandon, which
/// also no longer holds its head.
#[test]
fn completion_and_abandon_race_a_withdrawal_and_one_disposition_survives() {
    let env = Fake::new();
    let a = node(NODE_A);
    let complete = |s: &mut Store| {
        run(
            s,
            "host",
            Reviewer,
            json!({"op": "review.complete", "round": "V1",
                   "range": format!("{}..{}", sha("c1"), sha("c2")), "verdict": "clean"}),
        )
    };
    // The completion wins.
    let mut s = Scratch::new("race-complete").store();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    complete(&mut s).expect("completed");
    let refused = replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev"],
        "rr-2",
        ("c1", "c2"),
    );
    assert_eq!(the_code(refused), "entry.not_withdrawable");
    assert_eq!(review_count(&s, &a), 1, "no successor");
    assert!(!entry_of(&s, "V1").is_withdrawn());
    // The abandon wins.
    let mut s = Scratch::new("race-abandon").store();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    let heads = s.round_heads().expect("heads");
    s.abandon_rounds(&heads, "work", "dropped", "orch", 3)
        .expect("abandoned");
    let refused = replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev"],
        "rr-2",
        ("c1", "c2"),
    );
    assert_eq!(the_code(refused), "entry.not_withdrawable");
    assert_eq!(review_count(&s, &a), 1, "no successor");
    // The withdrawal wins.
    let mut s = Scratch::new("race-withdraw").store();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev"],
        "rr-2",
        ("c1", "c2"),
    )
    .expect("withdrawn");
    assert_eq!(code(complete(&mut s)), "entry.round_withdrawn");
    let relay = run_env(
        &mut s,
        &env,
        "orch",
        Coordinator,
        json!({"op": "review.receipt", "round": "V1", "reviewer": "host",
               "message": "m-1", "at": sha("c2"), "req": "R1", "state": "met"}),
    );
    assert_eq!(code(relay), "entry.round_withdrawn");
    let heads = s.round_heads().expect("heads");
    assert_eq!(
        heads.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(),
        ["V2"],
        "a withdrawn round holds no head"
    );
    let all = vec![RoundHead {
        node_uuid: a.uuid.to_ascii_lowercase(),
        id: "V1".into(),
        head: sha("c2"),
        tasks: None,
    }];
    // F3: an abandon that read V1 before the withdrawal closes its successor,
    // on the same dropped head, in its own transaction; V1 keeps its first
    // disposition.
    let changed = s
        .abandon_rounds(&all, "work", "dropped", "orch", 4)
        .expect("abandon");
    assert_eq!(
        changed
            .iter()
            .map(|c| (c.id.as_str(), c.op.as_str()))
            .collect::<Vec<_>>(),
        [("V2", "abandon")]
    );
    let source = entry_of(&s, "V1");
    assert!(source.is_withdrawn() && !source.data.contains_key("abandoned"));
    assert!(entry_of(&s, "V2").data.contains_key("abandoned"));
    assert!(s.round_heads().expect("heads").is_empty(), "nothing held");
    let again = s
        .abandon_rounds(&all, "work", "dropped", "orch", 5)
        .expect("again");
    assert!(again.is_empty(), "a rerun changes nothing");
}

/// R4, rehearsal 4: one real review and one placeholder fill the
/// cap, so a plain request is refused; the placeholder's atomic
/// replacement opens, since the source is withdrawn before the cap
/// checks its successor. Then a third real round is refused until a
/// person overrides the cap. The withdrawn round is no round any
/// evidence reads.
#[test]
fn a_placeholders_replacement_fits_the_cap_and_a_third_real_round_does_not() {
    let dir = Scratch::new("withdraw-cap");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    // Review 1, real and complete.
    open_from(&mut s, &env, "wrk", &["rev"], "rr-1", ("c1", "c2"));
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1",
               "range": format!("{}..{}", sha("c1"), sha("c2")), "verdict": "clean"}),
    )
    .expect("review 1");
    // The worker's request for review 2, to the routing mailbox.
    open_from(&mut s, &env, "wrk", &["host"], "rr-2", ("c2", "c3"));
    let tx = s.conn.transaction().expect("tx");
    let plain = open_round_in(
        &tx,
        &a,
        "review",
        (&sha("c2"), &sha("c3")),
        &["rev2".into()],
        "host",
        "rr-x",
        2,
        RoundKind::Code,
        &env,
    );
    assert!(
        matches!(plain, Err(EntryError::RoundCap { rounds: 2, .. })),
        "{plain:?}"
    );
    drop(tx);
    let done = replace(
        &mut s,
        &env,
        "host",
        "V2",
        "rr-2",
        &["rev2"],
        "rr-3",
        ("c2", "c3"),
    )
    .expect("the replacement fits");
    assert_eq!(done.successor, format!("{NODE_A}#V3"));
    // A third real round: refused, then allowed by a person's override.
    let third = |s: &mut Store, id: &str| {
        let tx = s.conn.transaction().expect("tx");
        let r = open_round_in(
            &tx,
            &a,
            "review",
            (&sha("c2"), &sha("c3")),
            &["rev".into()],
            "wrk",
            id,
            3,
            RoundKind::Code,
            &env,
        );
        if r.is_ok() {
            tx.commit().expect("commit");
        }
        r
    };
    assert!(
        matches!(
            third(&mut s, "rr-4"),
            Err(EntryError::RoundCap { rounds: 2, .. })
        ),
        "the withdrawn round isn't counted, the real ones are"
    );
    allow_rounds(&mut s, 1);
    third(&mut s, "rr-4").expect("overridden").expect("opened");
    // No evidence reads the withdrawn round.
    let entries = s.entries(&a.uuid, &Filter::default()).expect("all");
    let ids = |closed| -> Vec<String> {
        rounds_in(&entries, closed)
            .into_iter()
            .map(|r| r.id)
            .collect()
    };
    assert_eq!(ids(false), ["V1", "V3", "V4"]);
    assert_eq!(ids(true), ["V1"]);
    let tx = s.conn.transaction().expect("tx");
    let clean = clean_closed_rounds(&tx, &a.uuid).expect("clean");
    assert_eq!(
        clean.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
        ["V1"]
    );
}

/// R4: a node whose only closed round is a withdrawn one has no reviewed head
/// (an attestation that names no entry refuses, naming no round), and a
/// withdrawn first round keeps the node's work base: once its successor is
/// abandoned, a round from another base isn't anchored as the first.
#[test]
fn a_withdrawn_round_is_no_reviewed_head_and_keeps_the_first_base() {
    let dir = Scratch::new("withdraw-evidence");
    let mut s = dir.store();
    let env = Fake::new();
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    replace(
        &mut s,
        &env,
        "host",
        "V1",
        "rr-1",
        &["rev"],
        "rr-2",
        ("c1", "c2"),
    )
    .expect("withdrawn");
    let attest = run(
        &mut s,
        "wrk",
        Worker,
        json!({"op": "attest", "title": "found in review", "at": sha("c3"),
               "commits": [sha("c3")]}),
    );
    assert!(
        matches!(attest, Err(EntryError::FixBeforeReview { round: None, .. })),
        "{attest:?}"
    );
    let a = node(NODE_A);
    let all = vec![RoundHead {
        node_uuid: a.uuid.to_ascii_lowercase(),
        id: "V2".into(),
        head: sha("c2"),
        tasks: None,
    }];
    s.abandon_rounds(&all, "work", "dropped", "orch", 3)
        .expect("abandoned");
    let elsewhere = open_from(&mut s, &env, "wrk", &["rev"], "rr-3", ("e1", "c3"));
    assert_eq!(elsewhere.data["anchored"], Value::Null, "no new work base");
    let same = open_from(&mut s, &env, "wrk", &["rev"], "rr-4", ("c1", "c3"));
    assert_eq!(same.data["anchored"], "first", "the first round's base");
}

/// R6: a round opened before rounds were marked is withdrawn only by
/// the node's coordinator, outside a turn, naming its request, its sole
/// recipient (designated for routing now), its range and a later round
/// over that range as its successor, one at a time: rehearsal 4's
/// placeholder beside a manual real review then frees the cap. A
/// marked round, another actor, a wrong name, range or successor, and
/// an undesignated recipient are refused; the same repair again
/// changes nothing.
#[test]
fn a_coordinator_repairs_one_pre_upgrade_placeholder_named_in_full() {
    let range = format!("{}..{}", sha("c1"), sha("c2"));
    let repair = |round: &str, request: &str, recipient: &str, range: &str, successor: &str| {
        json!({"op": "review.withdraw", "round": round, "request": request,
               "recipient": recipient, "range": range, "successor": successor,
               "text": "pre-upgrade placeholder"})
    };
    let setup = |name: &str| {
        let dir = Scratch::new(name);
        let mut s = dir.store();
        let env = Classed::new();
        lease_node(&mut s, "wrk", NODE_A, "src/a.rs");
        open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
        // As a schema 6 build opened it: no routing mark.
        s.conn
            .execute(
                "UPDATE entries SET data = json_remove(data, '$.routing')
                     WHERE entry_id = 'V1'",
                [],
            )
            .expect("unmark");
        open_from(&mut s, &env, "orch", &["rev"], "rr-2", ("c1", "c2"));
        (dir, s, env)
    };
    let (_dir, mut s, env) = setup("repair");
    // The send path refuses the unmarked round, pointing at the repair.
    let refused = replace(
        &mut s,
        &env,
        "orch",
        "V1",
        "rr-1",
        &["rev2"],
        "rr-3",
        ("c1", "c2"),
    );
    assert_eq!(the_code(refused), "entry.not_withdrawable");
    let tx = s.conn.transaction().expect("tx");
    assert!(matches!(
        open_round_in(
            &tx,
            &node(NODE_A),
            "review",
            (&sha("c2"), &sha("c3")),
            &["rev".into()],
            "wrk",
            "rr-x",
            3,
            RoundKind::Code,
            &env
        ),
        Err(EntryError::RoundCap { rounds: 2, .. })
    ));
    drop(tx);
    for (actor, json, want) in [
        (
            "host",
            repair("V1", "rr-1", "host", &range, "V2"),
            "entry.not_allowed",
        ),
        (
            "wrk",
            repair("V1", "rr-1", "host", &range, "V2"),
            "entry.not_allowed",
        ),
        (
            "orch",
            repair("V1", "rr-x", "host", &range, "V2"),
            "entry.not_withdrawable",
        ),
        (
            "orch",
            repair("V1", "rr-1", "rev", &range, "V2"),
            "entry.not_withdrawable",
        ),
        (
            "orch",
            repair(
                "V1",
                "rr-1",
                "host",
                &format!("{}..{}", sha("c1"), sha("c3")),
                "V2",
            ),
            "entry.range_mismatch",
        ),
        (
            "orch",
            repair("V2", "rr-2", "rev", &range, "V1"),
            "entry.not_withdrawable",
        ),
    ] {
        let r = run_classed(&mut s, &env, NODE_A, actor, None, json.clone());
        assert_eq!(code(r), want, "{actor}: {json}");
        assert!(!entry_of(&s, "V1").is_withdrawn());
    }
    // Inside a turn, even through its ledger block.
    let r = run_classed(
        &mut s,
        &env,
        NODE_A,
        "orch",
        Some("turn-1"),
        repair("V1", "rr-1", "host", &range, "V2"),
    );
    assert_eq!(code(r), "entry.not_allowed");
    // Not designated now: refused.
    let mut undesignated = Classed::new();
    undesignated.fake.routing = Vec::new();
    let r = run_classed(
        &mut s,
        &undesignated,
        NODE_A,
        "orch",
        None,
        repair("V1", "rr-1", "host", &range, "V2"),
    );
    assert_eq!(code(r), "entry.not_withdrawable");
    // The repair.
    let done = run_classed(
        &mut s,
        &env,
        NODE_A,
        "orch",
        None,
        repair("V1", "rr-1", "host", &range, "V2"),
    )
    .expect("repaired");
    assert_eq!(
        done.changed
            .iter()
            .map(|c| (c.id.as_str(), c.op.as_str()))
            .collect::<Vec<_>>(),
        [("V1", "review.withdraw"), ("V2", "review.link")]
    );
    let source = entry_of(&s, "V1");
    assert_eq!(source.state, "closed");
    assert_eq!(source.data["withdrawn"]["successor"], "rr-2");
    assert_eq!(source.data["withdrawn"]["successor_round"], "V2");
    assert_eq!(source.data["withdrawn"]["repair"], true);
    assert_eq!(source.data["withdrawn"]["by"], "orch");
    let next = entry_of(&s, "V2");
    assert_eq!(next.state, "requested");
    assert_eq!(next.data["predecessor"], format!("{NODE_A}#V1"));
    let again = run_classed(
        &mut s,
        &env,
        NODE_A,
        "orch",
        None,
        repair("V1", "rr-1", "host", &range, "V2"),
    )
    .expect("a repeat");
    assert!(again.changed.is_empty());
    assert_eq!(again.existing, Some(format!("{NODE_A}#V1")));
    // Review 2 now opens.
    let tx = s.conn.transaction().expect("tx");
    open_round_in(
        &tx,
        &node(NODE_A),
        "review",
        (&sha("c2"), &sha("c3")),
        &["rev".into()],
        "wrk",
        "rr-4",
        3,
        RoundKind::Code,
        &env,
    )
    .expect("review 2")
    .expect("opened");
    tx.commit().expect("commit");
    // A marked round is never repaired: its successor's send withdraws it.
    let dir = Scratch::new("repair-marked");
    let mut s = dir.store();
    lease_node(&mut s, "wrk", NODE_A, "src/a.rs");
    open_from(&mut s, &env, "wrk", &["host"], "rr-1", ("c1", "c2"));
    open_from(&mut s, &env, "orch", &["rev"], "rr-2", ("c1", "c2"));
    let r = run_classed(
        &mut s,
        &env,
        NODE_A,
        "orch",
        None,
        repair("V1", "rr-1", "host", &range, "V2"),
    );
    assert_eq!(code(r), "entry.not_withdrawable");
    assert!(!entry_of(&s, "V1").is_withdrawn());
}

/// Applies `json` on NODE_A as `actor` of `class` outside any turn
/// (the CLI's or MCP's channel, never a ledger block), against `env`.
fn run_outside(
    s: &mut Store,
    actor: &str,
    class: Class,
    json: Value,
    env: &dyn Env,
) -> Result<Applied, EntryError> {
    let a = node(NODE_A);
    let o = op(json);
    s.entry_apply(
        &Change {
            op: &o,
            actor,
            class,
            node: Some(&a),
            message: None,
            turn: None,
            now_ms: 7,
        },
        env,
    )
}

/// `inner`, with `actor` in a running turn.
struct InTurn<'a>(&'a dyn Env, &'static str);

impl Env for InTurn<'_> {
    fn node(&self, handle: &str) -> Result<NodeLink, EntryError> {
        self.0.node(handle)
    }
    fn commit(&self, sha: &str) -> Result<String, EntryError> {
        self.0.commit(sha)
    }
    fn contains(&self, ancestor: &str, head: &str) -> Result<bool, EntryError> {
        self.0.contains(ancestor, head)
    }
    fn holds(&self, actor: &str, role: &str) -> bool {
        self.0.holds(actor, role)
    }
    fn in_turn(&self, actor: &str) -> Result<bool, EntryError> {
        Ok(actor == self.1 || self.0.in_turn(actor)?)
    }
    fn node_folder(&self, node: &NodeLink) -> Result<NodeFolder, EntryError> {
        self.0.node_folder(node)
    }
}

fn entry_a(s: &Store, id: &str) -> Entry {
    s.entry(&node(NODE_A).uuid, id)
        .expect("read")
        .expect("entry")
}

/// Delegated rulings, R1: `decide`, `req` and `residual` take a
/// person's ruling (`for`, `ruling`) only from the node's coordinator
/// outside any turn. A worker, a reviewer, an unknown actor, a person,
/// a coordinator's ledger block and a coordinator with a turn running
/// are refused (`entry.not_allowed`), writing nothing; `for` must name
/// a person and `ruling` hold their words; no other op takes them. The
/// entry keeps its recorder (`opened.by`), the person and the ruling.
#[test]
fn a_persons_ruling_is_recorded_only_by_the_coordinator_outside_a_turn() {
    let dir = Scratch::new("delegate-who");
    let mut s = dir.store();
    let env = Fake::new();
    let ruled = json!({"op": "decide", "title": "use sqlite", "for": "human:peer",
        "ruling": "yes, sqlite"});
    for (who, class) in [
        ("wrk", Worker),
        ("rev", Reviewer),
        ("stranger", Other),
        ("human:peer", Person),
        ("human:ann", Person),
    ] {
        let r = run_outside(&mut s, who, class, ruled.clone(), &env);
        assert_eq!(code(r), "entry.not_allowed", "{who}");
    }
    let block = run(&mut s, "orchestrator", Coordinator, ruled.clone());
    assert_eq!(code(block), "entry.not_allowed", "a ledger block");
    let turning = InTurn(&env, "orchestrator");
    let r = run_outside(&mut s, "orchestrator", Coordinator, ruled.clone(), &turning);
    assert_eq!(code(r), "entry.not_allowed", "a turn running");
    assert!(
        s.entries(&node(NODE_A).uuid, &Filter::default())
            .expect("list")
            .is_empty(),
        "a refused ruling writes nothing"
    );
    // `for` names a person, `ruling` their words, both or neither,
    // and only on the three ops.
    for (bad, code, field) in [
        (
            json!({"op": "decide", "title": "t", "for": "orchestrator", "ruling": "r"}),
            "entry.bad_op",
            "for",
        ),
        (
            json!({"op": "decide", "title": "t", "for": "Human:Peer", "ruling": "r"}),
            "entry.bad_op",
            "for",
        ),
        (
            json!({"op": "decide", "title": "t", "for": "human:peer"}),
            "entry.bad_op",
            "ruling",
        ),
        (
            json!({"op": "decide", "title": "t", "ruling": "r"}),
            "entry.bad_op",
            "for",
        ),
        (
            json!({"op": "req", "req": "R1", "state": "waived", "for": "human:peer",
                "ruling": "  "}),
            "entry.bad_text",
            "ruling",
        ),
        (
            json!({"op": "add", "kind": "issue", "title": "t", "for": "human:peer",
                "ruling": "r"}),
            "entry.bad_op",
            "for",
        ),
        (
            json!({"op": "fix", "entry": "F1", "sha": "c2", "for": "human:peer",
                "ruling": "r"}),
            "entry.bad_op",
            "for",
        ),
    ] {
        let e = Op::from_object(bad.as_object().expect("object")).expect_err("refused");
        assert_eq!(e.code(), Some(code), "{bad}");
        assert_eq!(e.data(), json!({"field": field}), "{bad}");
    }
    // The coordinator outside its turn records it: the recorder opens
    // it, and the entry names the person and keeps their words.
    run_outside(&mut s, "orchestrator", Coordinator, ruled, &env).expect("recorded");
    let d = entry_a(&s, "D1");
    assert_eq!(
        (d.state.as_str(), d.opened_by()),
        ("accepted", Some("orchestrator"))
    );
    assert_eq!(
        d.data["delegated"],
        json!([{"op": "decide", "for": "human:peer", "ruling": "yes, sqlite",
            "recorded_by": "orchestrator", "at": 7, "opened": true}])
    );
    assert_eq!(acting_person(&d), Some("human:peer"));
    // A requirement: waived, or met as the person's verdict, which the
    // coordinator alone may not give.
    let waive = json!({"op": "req", "req": "R1", "state": "waived", "text": "later",
        "for": "human:peer", "ruling": "R1 can wait"});
    run_outside(&mut s, "orchestrator", Coordinator, waive, &env).expect("waived");
    let r1 = entry_a(&s, "R1");
    assert_eq!(r1.state, "waived");
    assert_eq!(r1.data["delegated"][0]["for"], "human:peer");
    assert_eq!(r1.data["delegated"][0]["op"], "req waived");
    assert_eq!(r1.data["delegated"][0]["opened"], true);
    let plain = json!({"op": "req", "req": "R2", "state": "met"});
    let r = run_outside(&mut s, "orchestrator", Coordinator, plain, &env);
    assert_eq!(code(r), "entry.not_allowed", "a coordinator's own verdict");
    let met = json!({"op": "req", "req": "R2", "state": "met", "for": "human:peer",
        "ruling": "R2 works, I tried it"});
    run_outside(&mut s, "orchestrator", Coordinator, met, &env).expect("met");
    assert_eq!(entry_a(&s, "R2").state, "met");
    // A later ruling on it is added, never replacing the first: both people
    // and both rulings stay.
    let unmet = json!({"op": "req", "req": "R2", "state": "unmet", "for": "human:ann",
        "ruling": "R2 broke again"});
    run_outside(&mut s, "orchestrator", Coordinator, unmet, &env).expect("unmet");
    let r2 = entry_a(&s, "R2");
    assert_eq!(r2.state, "unmet");
    let kept: Vec<(&str, &str, &str)> = r2.data["delegated"]
        .as_array()
        .expect("a list")
        .iter()
        .map(|d| {
            (
                d["op"].as_str().expect("op"),
                d["for"].as_str().expect("for"),
                d["ruling"].as_str().expect("ruling"),
            )
        })
        .collect();
    assert_eq!(
        kept,
        [
            ("req met", "human:peer", "R2 works, I tried it"),
            ("req unmet", "human:ann", "R2 broke again"),
        ]
    );
    // A residual moves a reviewer's finding in place: the ruling is
    // kept, and the finding stays the reviewer's.
    run(
        &mut s,
        "rev",
        Reviewer,
        json!({"op": "add", "kind": "finding", "title": "slow path"}),
    )
    .expect("finding");
    let residual = json!({"op": "residual", "entry": "F1", "text": "accepted",
        "for": "human:peer", "ruling": "fine for now"});
    run_outside(&mut s, "orchestrator", Coordinator, residual, &env).expect("residual");
    let f1 = entry_a(&s, "F1");
    assert_eq!(f1.state, "residual");
    assert_eq!(f1.data["delegated"][0]["ruling"], "fine for now");
    assert_eq!(f1.data["delegated"][0]["opened"], false);
    assert_eq!(acting_person(&f1), None);
}

/// Delegated rulings, R2 and R3: a ruling recorded for a person
/// overrides the round cap as their own decision would, by exactly
/// one round, and recording it again grants nothing more. The
/// coordinator's own decision naming the cap overrides nothing, and
/// nor does a worker's issue a ruling only moved to residual.
#[test]
fn a_delegated_override_lifts_the_round_cap_by_exactly_one() {
    let dir = Scratch::new("delegate-cap");
    let mut s = dir.store();
    let env = Fake::new();
    let a = node(NODE_A);
    for m in ["m1", "m2"] {
        open_on(&mut s, &env, &a, m, RoundKind::Code)
            .expect("open")
            .expect("a round");
    }
    let refused =
        |s: &mut Store, request: &str| match open_on(s, &env, &a, request, RoundKind::Code) {
            Err(EntryError::RoundCap {
                rounds, overrides, ..
            }) => (rounds, overrides),
            other => panic!("{request}: {other:?}"),
        };
    let own = json!({"op": "decide", "title": "override round_cap: the coordinator's own"});
    run_outside(&mut s, "orchestrator", Coordinator, own, &env).expect("own decision");
    assert_eq!(refused(&mut s, "m3"), (2, 0));
    run(
        &mut s,
        "wrk",
        Worker,
        json!({"op": "add", "kind": "issue", "title": "round_cap: one more please"}),
    )
    .expect("worker issue");
    let moved = json!({"op": "residual", "entry": "I1", "text": "noted",
        "for": "human:peer", "ruling": "noted"});
    run_outside(&mut s, "orchestrator", Coordinator, moved, &env).expect("residual");
    assert_eq!(refused(&mut s, "m3"), (2, 0));
    // The person's ruling, recorded for them: exactly one more.
    let ruled = json!({"op": "decide", "title": "override round_cap: a third pass",
        "for": "human:peer", "ruling": "ok, one more round"});
    let first =
        run_outside(&mut s, "orchestrator", Coordinator, ruled.clone(), &env).expect("ruling");
    assert_eq!(first.changed.len(), 1);
    open_on(&mut s, &env, &a, "m3", RoundKind::Code)
        .expect("third")
        .expect("a round");
    assert_eq!(refused(&mut s, "m4"), (3, 1));
    // The same ruling recorded again names the first and grants
    // nothing.
    let again = run_outside(&mut s, "orchestrator", Coordinator, ruled, &env).expect("again");
    assert_eq!(again.existing, Some(format!("{NODE_A}#D2")));
    assert!(again.changed.is_empty());
    assert_eq!(refused(&mut s, "m4"), (3, 1));
    // Another ruling, under its own title, is one more again.
    let next = json!({"op": "decide", "title": "override round_cap: a fourth pass",
        "for": "human:peer", "ruling": "one last round"});
    run_outside(&mut s, "orchestrator", Coordinator, next, &env).expect("next");
    open_on(&mut s, &env, &a, "m4", RoundKind::Code)
        .expect("fourth")
        .expect("a round");
    assert_eq!(refused(&mut s, "m5"), (4, 2));
    // A person's override issue, resolved, still counts, and so the same
    // issue opened again is that one, not a second override: a repeat matches
    // exactly what the cap counts.
    let issue = json!({"op": "add", "kind": "issue", "title": "round cap: a fifth pass"});
    run(&mut s, "human:peer", Person, issue.clone()).expect("issue");
    run(
        &mut s,
        "human:peer",
        Person,
        json!({"op": "resolve", "entry": "I2"}),
    )
    .expect("resolved");
    assert_eq!(entry_a(&s, "I2").state, "resolved");
    let again = run(&mut s, "human:peer", Person, issue).expect("again");
    assert_eq!(again.existing, Some(format!("{NODE_A}#I2")));
    open_on(&mut s, &env, &a, "m5", RoundKind::Code)
        .expect("fifth")
        .expect("a round");
    assert_eq!(refused(&mut s, "m6"), (5, 3));
}

/// Delegated rulings, R3, the DECISION on a person's own repeat: the
/// same decision or issue a person opens twice (same node, kind,
/// title and person) is opened once, and the repeat names it; a
/// residual on a question recorded twice for a person opens one
/// issue. Another person's, or another title, is a new entry.
#[test]
fn a_persons_ruling_recorded_twice_is_recorded_once() {
    let dir = Scratch::new("delegate-repeat");
    let mut s = dir.store();
    let env = Fake::new();
    let decide = json!({"op": "decide", "title": "override round_cap: again"});
    run(&mut s, "human:peer", Person, decide.clone()).expect("first");
    let again = run(&mut s, "human:peer", Person, decide.clone()).expect("again");
    assert_eq!(again.existing, Some(format!("{NODE_A}#D1")));
    assert!(again.changed.is_empty());
    // Recorded for the same person, it's that person's repeat too.
    let ruled = json!({"op": "decide", "title": "override round_cap: again",
        "for": "human:peer", "ruling": "same thing"});
    let r = run_outside(&mut s, "orchestrator", Coordinator, ruled, &env).expect("ruled");
    assert_eq!(r.existing, Some(format!("{NODE_A}#D1")));
    run(&mut s, "human:ann", Person, decide).expect("another person's");
    let issue = json!({"op": "add", "kind": "issue", "title": "round cap: once"});
    run(&mut s, "human:peer", Person, issue.clone()).expect("issue");
    let again = run(&mut s, "human:peer", Person, issue).expect("issue again");
    assert_eq!(again.existing, Some(format!("{NODE_A}#I1")));
    let ids: Vec<String> = s
        .entries(&node(NODE_A).uuid, &Filter::default())
        .expect("list")
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(ids, ["D1", "D2", "I1"]);
    // A residual on a question, recorded twice for the person.
    run(
        &mut s,
        "wrk",
        Worker,
        json!({"op": "ask", "title": "which store?"}),
    )
    .expect("ask");
    let residual = json!({"op": "residual", "entry": "Q1", "text": "later",
        "for": "human:peer", "ruling": "decide it later"});
    let first =
        run_outside(&mut s, "orchestrator", Coordinator, residual.clone(), &env).expect("1");
    assert_eq!(first.changed.len(), 2);
    let i2 = entry_a(&s, "I2");
    assert_eq!(i2.state, "residual");
    assert_eq!(acting_person(&i2), Some("human:peer"));
    let again = run_outside(&mut s, "orchestrator", Coordinator, residual, &env).expect("2");
    assert_eq!(again.existing, Some(format!("{NODE_A}#I2")));
    assert!(again.changed.is_empty());
}

// A stacked round whose base has landed under another node's clean round
// starts a walk at gate time.

/// Node `on`'s round `id` of `kind` over `base..head`, stored anchored as
/// `anchored`, then completed by `rev` with `verdict`.
#[allow(clippy::too_many_arguments)]
fn round_done_on(
    s: &mut Store,
    env: &Fake,
    on: &str,
    id: &str,
    range: (&str, &str),
    anchored: Option<&str>,
    kind: RoundKind,
    verdict: &str,
) {
    let n = node(on);
    let tx = s.conn.transaction().expect("tx");
    open_review_from_mail_in(
        &tx,
        &n,
        "review",
        (&sha(range.0), &sha(range.1)),
        &["rev".into()],
        "orchestrator",
        &format!("r-{on}-{id}"),
        1,
        anchored,
        &Default::default(),
        kind,
        None,
        env,
    )
    .expect("round");
    tx.commit().expect("commit");
    let apply = |s: &mut Store, o: &Op| {
        s.entry_apply(
            &Change {
                op: o,
                actor: "rev",
                class: Reviewer,
                node: Some(&n),
                message: None,
                turn: None,
                now_ms: 5,
            },
            env,
        )
    };
    // A findings verdict is backed by a finding (an unbacked one is
    // refused).
    if verdict == "findings" {
        apply(s, &op(finding("Nit"))).expect("finding");
    }
    let o = op(json!({
        "op": "review.complete",
        "round": id,
        "range": format!("{}..{}", range.0, range.1),
        "verdict": verdict,
    }));
    apply(s, &o).expect("complete");
}

/// Rewrites round `id`'s data on node `on` with the SQL expression
/// `set` over `data`: a row shape no op writes today.
fn edit_round(s: &Store, on: &str, id: &str, set: &str) {
    s.conn
        .execute(
            &format!("UPDATE entries SET data = {set} WHERE node_uuid = ?1 AND entry_id = ?2"),
            params![node(on).uuid, id],
        )
        .expect("edit");
}

/// Whether the gate's evidence names round `round` of node `on`.
fn evidence_names(g: &Gate, on: &str, round: &str) -> bool {
    g.rounds
        .iter()
        .any(|r| r.node.uuid == node(on).uuid && r.round == round)
}

/// An op's refusal code, or `ok` when it applied.
fn code_or_ok(r: Result<Applied, EntryError>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(e) => e.code().expect("a code"),
    }
}

/// The failure reasons of a gate, in order.
fn reasons_of(g: &Gate) -> Vec<&'static str> {
    g.failures.iter().map(|f| f.reason).collect()
}

/// The `Fake` of a stacked lane in miniature: NODE_B's clean code round
/// c1..b1 stands for the predecessor task's; NODE_A's lane is b1 ← a1 ← a2 ←
/// a3, F1 and F2 are fixed at a2 (src/a.rs), and main is at c1, so a round
/// opened on b1 now is stored unanchored.
fn namescan() -> Fake {
    let mut env = Fake::new();
    for (c, p) in [("b1", "c1"), ("a1", "b1"), ("a2", "a1"), ("a3", "a2")] {
        env.parents.insert(c, Some(p));
    }
    env.paths.insert("b1", vec!["src/b.rs"]);
    env.paths.insert("a1", vec!["src/a.rs"]);
    env.paths.insert("a2", vec!["src/a.rs"]);
    env.paths.insert("a3", vec!["src/c.rs"]);
    for (at, oid) in [("a1", "aaa"), ("a2", "bbb"), ("a3", "bbb")] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
        );
    }
    env.main = Some(vec!["c1"]);
    env
}

/// Case A's history up to V2: NODE_B's clean round, NODE_A's V1 b1..a1
/// (stored unanchored, closed with findings F1 and F2), both fixed at a2
/// by `w`, and the verify round V2 b1..a2 open.
fn namescan_to_v2(s: &mut Store, env: &Fake) {
    let a = node(NODE_A);
    clean_round_on(s, env, NODE_B, "V1", ("c1", "b1"), Some("main"));
    open_over(s, env, &a, ("b1", "a1"), "m1", RoundKind::Code)
        .expect("V1")
        .expect("a round");
    let v1 = load(&s.conn, &a.uuid, "V1").expect("load").expect("V1");
    assert!(v1.data["anchored"].is_null(), "{:?}", v1.data);
    for t in ["F1", "F2"] {
        run_env(s, env, "rev", Reviewer, finding(t)).expect("add");
    }
    run_env(
        s,
        env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "b1..a1", "verdict": "findings"}),
    )
    .expect("V1 findings");
    for f in ["F1", "F2"] {
        run_env(
            s,
            env,
            "w",
            Worker,
            json!({"op": "fix", "entry": f, "sha": "a2"}),
        )
        .expect("fix");
    }
    open_over(s, env, &a, ("b1", "a2"), "m2", RoundKind::Verify)
        .expect("V2")
        .expect("a round");
}

/// The stacked lane with V4: V2 and V3 completed clean while main lacked b1,
/// so neither verified F1 or F2; V4, a counted code round anchored on main,
/// was opened to verify them; and `final_round` picks V3, the verify round at
/// the same head, whose stored walk has no start: today F1 and F2 fail
/// `not_covered`. Once main holds b1, V1 starts a walk on NODE_B's witness,
/// and the gate passes at F with V3 final, the range from b1, and the witness
/// in its evidence.
#[test]
fn namescan_with_v4_passes_at_its_final_head() {
    let dir = Scratch::new("gatewalk-namescan-v4");
    let mut s = dir.store();
    let mut env = namescan();
    let a = node(NODE_A);
    namescan_to_v2(&mut s, &env);
    let complete = |s: &mut Store, env: &Fake, round: &str, range: &str| {
        run_env(
            s,
            env,
            "rev",
            Reviewer,
            json!({"op": "review.complete", "round": round, "range": range, "verdict": "clean"}),
        )
        .expect("complete")
    };
    complete(&mut s, &env, "V2", "b1..a2");
    assert_eq!(state(&s, "F1"), "fixed");
    open_over(&mut s, &env, &a, ("b1", "a3"), "m3", RoundKind::Verify)
        .expect("V3")
        .expect("a round");
    complete(&mut s, &env, "V3", "b1..a3");
    assert_eq!(state(&s, "F1"), "fixed");
    // Main takes b1: V4 is anchored on main, and the reviewer verifies
    // through it.
    env.main = Some(vec!["b1"]);
    open_over(&mut s, &env, &a, ("b1", "a3"), "m4", RoundKind::Code)
        .expect("V4")
        .expect("a round");
    for f in ["F1", "F2"] {
        run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "verify", "entry": f, "at": "a3"}),
        )
        .expect("verify");
        let e = s.entry(&a.uuid, f).expect("r").expect("finding");
        assert_eq!(e.data["verified"]["review"], "V4", "{f}");
    }
    complete(&mut s, &env, "V4", "b1..a3");
    // Main fast-forwards b1 → a3.
    env.main = Some(vec!["a3"]);
    env.main_log = Some(vec!["a3", "b1", "c1"]);
    env.main_line = vec!["a3", "a2", "a1", "b1", "c1"];
    let g = gate_at(&mut s, &env, "a3");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.final_round.as_deref(), Some("V3"));
    assert_eq!(g.range, Some((sha("b1"), sha("a3"))));
    assert!(evidence_names(&g, NODE_B, "V1"), "{:?}", g.rounds);
    // A gate read writes no anchor.
    let v1 = load(&s.conn, &a.uuid, "V1").expect("load").expect("V1");
    assert!(v1.data["anchored"].is_null(), "{:?}", v1.data);
}

/// The stacked lane without V4: once main holds b1, V2's clean completion
/// closes V2 before it verifies the fixes, so it verifies F1 and F2 through
/// the promoted V1; an explicit `verify`, refused while main lacked b1, does
/// the same separately. Then the gate passes at V2's head.
#[test]
fn namescan_without_v4_verifies_through_the_promoted_round() {
    for explicit in [false, true] {
        let dir = Scratch::new("gatewalk-namescan");
        let mut s = dir.store();
        let mut env = namescan();
        let a = node(NODE_A);
        namescan_to_v2(&mut s, &env);
        let verify = |f: &str| json!({"op": "verify", "entry": f, "at": "a2"});
        if explicit {
            assert_eq!(
                code_or_ok(run_env(&mut s, &env, "rev", Reviewer, verify("F1"))),
                "entry.not_covered"
            );
            env.main = Some(vec!["b1"]);
            for f in ["F1", "F2"] {
                run_env(&mut s, &env, "rev", Reviewer, verify(f)).expect("verify");
            }
        } else {
            env.main = Some(vec!["b1"]);
        }
        run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "review.complete", "round": "V2", "range": "b1..a2", "verdict": "clean"}),
        )
        .expect("V2 clean");
        for f in ["F1", "F2"] {
            let e = s.entry(&a.uuid, f).expect("r").expect("finding");
            assert_eq!(e.state, "verified", "{f} explicit={explicit}");
            assert_eq!(e.data["verified"]["review"], "V2", "{f}");
            assert_eq!(e.data["verified"]["sha"], sha("a2"), "{f}");
            assert_eq!(e.data["verified"]["fix_commits"], json!([sha("a2")]));
            assert_eq!(e.data["verified"]["fix_paths"], json!(["src/a.rs"]));
        }
        env.main = Some(vec!["a2"]);
        env.main_log = Some(vec!["a2", "b1", "c1"]);
        env.main_line = vec!["a2", "a1", "b1", "c1"];
        let g = gate_at(&mut s, &env, "a2");
        assert!(g.ok(), "explicit={explicit}: {:?}", g.failures);
        assert_eq!(g.final_round.as_deref(), Some("V2"));
        assert_eq!(g.range, Some((sha("b1"), sha("a2"))));
        assert!(evidence_names(&g, NODE_B, "V1"), "{:?}", g.rounds);
    }
}

/// The promotion fixture's history: c1 ← b0 ← b1 ← a1 ← a2, each with
/// its own path, main fast-forwarded c1 → b1 → a1 when `lands`, else
/// still at c1.
fn promotion_env(lands: bool) -> Fake {
    let mut env = Fake::new();
    for (c, p) in [("b0", "c1"), ("b1", "b0"), ("a1", "b1"), ("a2", "a1")] {
        env.parents.insert(c, Some(p));
    }
    env.paths.insert("b0", vec!["src/b0.rs"]);
    env.paths.insert("b1", vec!["src/b.rs"]);
    env.paths.insert("a1", vec!["src/a.rs"]);
    env.paths.insert("a2", vec!["src/a.rs"]);
    if lands {
        env.main = Some(vec!["a1"]);
        env.main_log = Some(vec!["a1", "b1", "c1"]);
        env.main_line = vec!["a1", "b1", "b0", "c1"];
    } else {
        env.main = Some(vec!["c1"]);
    }
    env
}

/// NODE_A's candidate round over b1..a1, stored unanchored and closed
/// clean, after `witness` records what may vouch for b1 and returns how
/// many of NODE_A's own rounds it opened; with `unknown`, the candidate's
/// row loses its `graph` field (a legacy row). The gate at a1, and the
/// candidate's id.
fn promotion(
    name: &str,
    lands: bool,
    unknown: bool,
    witness: impl FnOnce(&mut Store, &Fake) -> u64,
) -> (Gate, String) {
    let dir = Scratch::new(name);
    let mut s = dir.store();
    let env = promotion_env(lands);
    let own = witness(&mut s, &env);
    let id = format!("V{}", own + 1);
    clean_round(&mut s, &env, &id, ("b1", "a1"), None);
    if unknown {
        edit_round(&s, NODE_A, &id, "json_remove(data, '$.graph')");
    }
    (gate_at(&mut s, &env, "a1"), id)
}

/// A closed clean code round on another node, headed at the base with the
/// base inside its reviewed range. An empty b1..b1 round vouches for nothing,
/// a stacked b0..b1 does (and is the one used when both exist), and each of
/// the rest leaves the candidate unpromoted: its own node's round, a findings
/// round, a withdrawn or abandoned round, a graph round, a verify round, a
/// legacy row without `graph` (as witness or as candidate), and a base main
/// never holds.
#[test]
fn only_a_foreign_clean_code_round_holding_the_base_witnesses_it() {
    let clean = |on: &'static str, id: &'static str, range: (&'static str, &'static str)| {
        move |s: &mut Store, env: &Fake| {
            round_done_on(s, env, on, id, range, None, RoundKind::Code, "clean");
            u64::from(on == NODE_A)
        }
    };
    // Promoted: the stacked witness alone, and beside an empty one.
    let (g, id) = promotion("gw-stacked", true, false, clean(NODE_B, "V1", ("b0", "b1")));
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.range, Some((sha("b1"), sha("a1"))));
    assert_eq!(g.final_round.as_deref(), Some(id.as_str()));
    assert!(evidence_names(&g, NODE_B, "V1"), "{:?}", g.rounds);
    let (g, _) = promotion("gw-paired", true, false, |s, env| {
        round_done_on(
            s,
            env,
            NODE_B,
            "V1",
            ("b1", "b1"),
            None,
            RoundKind::Code,
            "clean",
        );
        round_done_on(
            s,
            env,
            NODE_B,
            "V2",
            ("b0", "b1"),
            None,
            RoundKind::Code,
            "clean",
        );
        0
    });
    assert!(g.ok(), "{:?}", g.failures);
    assert!(evidence_names(&g, NODE_B, "V2"), "{:?}", g.rounds);
    assert!(!evidence_names(&g, NODE_B, "V1"), "{:?}", g.rounds);
    // Unpromoted: no walk, so no range, and no foreign evidence.
    let unpromoted = |label: &str, (g, _): (Gate, String)| {
        assert_eq!(g.range, None, "{label}");
        assert!(
            !g.rounds.iter().any(|r| r.node.uuid == node(NODE_B).uuid),
            "{label}: {:?}",
            g.rounds
        );
        assert!(!g.ok(), "{label}");
    };
    unpromoted(
        "empty",
        promotion("gw-empty", true, false, clean(NODE_B, "V1", ("b1", "b1"))),
    );
    unpromoted(
        "self",
        promotion("gw-self", true, false, clean(NODE_A, "V1", ("b0", "b1"))),
    );
    unpromoted(
        "findings",
        promotion("gw-findings", true, false, |s, env| {
            round_done_on(
                s,
                env,
                NODE_B,
                "V1",
                ("b0", "b1"),
                None,
                RoundKind::Code,
                "findings",
            );
            0
        }),
    );
    for (label, set) in [
        (
            "withdrawn",
            "json_set(data, '$.withdrawn', json('{\"by\": \"x\"}'))",
        ),
        (
            "abandoned",
            "json_set(data, '$.abandoned', json('{\"by\": \"x\"}'))",
        ),
        ("unknown witness", "json_remove(data, '$.graph')"),
    ] {
        unpromoted(
            label,
            promotion(
                &format!("gw-{}", label.replace(' ', "-")),
                true,
                false,
                |s, env| {
                    round_done_on(
                        s,
                        env,
                        NODE_B,
                        "V1",
                        ("b0", "b1"),
                        None,
                        RoundKind::Code,
                        "clean",
                    );
                    edit_round(s, NODE_B, "V1", set);
                    0
                },
            ),
        );
    }
    unpromoted(
        "graph",
        promotion("gw-graph", true, false, |s, env| {
            round_done_on(
                s,
                env,
                NODE_B,
                "V1",
                ("b0", "b1"),
                None,
                RoundKind::Graph,
                "clean",
            );
            0
        }),
    );
    unpromoted(
        "verify",
        promotion("gw-verify", true, false, |s, env| {
            round_done_on(
                s,
                env,
                NODE_B,
                "V1",
                ("c1", "b0"),
                Some("main"),
                RoundKind::Code,
                "clean",
            );
            round_done_on(
                s,
                env,
                NODE_B,
                "V2",
                ("c1", "b1"),
                None,
                RoundKind::Verify,
                "clean",
            );
            0
        }),
    );
    unpromoted(
        "unknown candidate",
        promotion(
            "gw-unknown-candidate",
            true,
            true,
            clean(NODE_B, "V1", ("b0", "b1")),
        ),
    );
    unpromoted(
        "never lands",
        promotion(
            "gw-never-lands",
            false,
            false,
            clean(NODE_B, "V1", ("b0", "b1")),
        ),
    );
}

/// A verify round never starts a walk, even on a witnessed base main holds;
/// an open round is never promoted, so a verify through it is refused; and an
/// open round's stored anchor still admits a verify, as before.
#[test]
fn only_closed_code_rounds_are_promoted() {
    let dir = Scratch::new("gw-verify-start");
    let mut s = dir.store();
    let mut env = promotion_env(true);
    env.main = Some(vec!["a2"]);
    // NODE_A's V1 b0..b1 (no witness at b0), then verify round V2 judged
    // after b1, which NODE_B's clean round vouches for.
    clean_round(&mut s, &env, "V1", ("b0", "b1"), None);
    round_done_on(
        &mut s,
        &env,
        NODE_B,
        "V1",
        ("c1", "b1"),
        None,
        RoundKind::Code,
        "clean",
    );
    round_done_on(
        &mut s,
        &env,
        NODE_A,
        "V2",
        ("b0", "a1"),
        None,
        RoundKind::Verify,
        "clean",
    );
    let g = gate_at(&mut s, &env, "a1");
    assert_eq!(g.final_round.as_deref(), Some("V2"));
    assert_eq!(g.range, None);

    let open = |lands_first: bool| {
        let dir = Scratch::new("gw-open");
        let mut s = dir.store();
        let mut env = promotion_env(true);
        env.trees
            .insert(("b1", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
        env.trees
            .insert(("a1", "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
        round_done_on(
            &mut s,
            &env,
            NODE_B,
            "V1",
            ("b0", "b1"),
            None,
            RoundKind::Code,
            "clean",
        );
        if !lands_first {
            env.main = Some(vec!["c1"]);
        }
        open_over(
            &mut s,
            &env,
            &node(NODE_A),
            ("b1", "a1"),
            "m1",
            RoundKind::Code,
        )
        .expect("V1")
        .expect("a round");
        env.main = Some(vec!["a1"]);
        run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
        run_env(
            &mut s,
            &env,
            "w",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "a1"}),
        )
        .expect("fix");
        code_or_ok(run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "verify", "entry": "F1", "at": "a1"}),
        ))
    };
    assert_eq!(
        open(false),
        "entry.not_covered",
        "an open round isn't promoted"
    );
    assert_eq!(
        open(true),
        "ok",
        "an open round's stored anchor admits a verify"
    );
}

/// Every `verify_at` refusal stands under a promoted walk (the fixer, a fix
/// outside every round, `fix_absent`), and a gate read verifies nothing: a
/// fixed finding stays fixed and `fixes_unverified` stays. The reviewer's
/// verify then goes through the promoted V1.
#[test]
fn a_promoted_walk_keeps_every_verify_refusal() {
    let dir = Scratch::new("gw-verify-refusals");
    let mut s = dir.store();
    let mut env = promotion_env(true);
    for (at, oid) in [("b1", "aaa"), ("a1", "bbb"), ("a2", "aaa")] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/a.rs").into_boxed_str()),
        );
    }
    round_done_on(
        &mut s,
        &env,
        NODE_B,
        "V1",
        ("b0", "b1"),
        None,
        RoundKind::Code,
        "clean",
    );
    clean_round(&mut s, &env, "V1", ("b1", "a1"), None);
    for (f, at) in [("F1", "a1"), ("F2", "b1"), ("F3", "a1")] {
        run_env(&mut s, &env, "rev", Reviewer, finding(f)).expect("add");
        let entry = format!("F{}", &f[1..]);
        run_env(
            &mut s,
            &env,
            "w",
            Worker,
            json!({"op": "fix", "entry": entry, "sha": at}),
        )
        .expect("fix");
    }
    let verify = |s: &mut Store, who: &str, class: Class, f: &str, at: &str| {
        code_or_ok(run_env(
            s,
            &env,
            who,
            class,
            json!({"op": "verify", "entry": f, "at": at}),
        ))
    };
    assert_eq!(verify(&mut s, "w", Person, "F1", "a1"), "entry.not_allowed");
    assert_eq!(
        verify(&mut s, "rev", Reviewer, "F2", "a1"),
        "entry.not_covered"
    );
    assert_eq!(
        verify(&mut s, "rev", Reviewer, "F3", "a2"),
        "entry.fix_absent"
    );
    let g = gate_at(&mut s, &env, "a1");
    assert!(
        reasons_of(&g).contains(&"fixes_unverified"),
        "{:?}",
        g.failures
    );
    for f in ["F1", "F2", "F3"] {
        assert_eq!(state(&s, f), "fixed", "{f}");
    }
    assert_eq!(g.range, Some((sha("b1"), sha("a1"))));
    assert_eq!(verify(&mut s, "rev", Reviewer, "F1", "a1"), "ok");
    let e = s.entry(&node(NODE_A).uuid, "F1").expect("r").expect("F1");
    assert_eq!(e.data["verified"]["review"], "V1");
}

/// A promoted round never displaces a stored start sharing its range, as a
/// predecessor or as the walk's last round; and the walks share one budget.
#[test]
fn a_promoted_duplicate_never_displaces_a_stored_start() {
    let r = |id: &str, n: u64, base: &str, head: &str, anchored: Option<&str>| Round {
        id: id.into(),
        number: n,
        base: sha(base),
        head: sha(head),
        closed: true,
        anchored: anchored.map(str::to_string),
    };
    let rounds = vec![
        r("V1", 1, "c1", "c2", Some(PROMOTED)),
        r("V2", 2, "c1", "c2", Some("main")),
        r("V3", 3, "c2", "c3", None),
    ];
    let ids = |last: &Round| -> Vec<Vec<String>> {
        walks_to(&rounds, last)
            .expect("walks")
            .iter()
            .map(|w| w.iter().map(|r| r.id.clone()).collect())
            .collect()
    };
    assert_eq!(ids(&rounds[2]), vec![vec!["V2", "V3"]]);
    assert_eq!(ids(&rounds[0]), vec![vec!["V2"]]);
    let (_, used) = walks_within(&rounds, &rounds[2], WALK_WORK).expect("walks");
    let e = walks_within(&rounds, &rounds[2], used - 1).expect_err("over budget");
    assert_eq!(e.code(), Some("entry.not_covered"));
    // In the gate: a stored V1 and a promotable V2 over b1..a1 keep
    // today's final round and range.
    let dir = Scratch::new("gw-duplicate");
    let mut s = dir.store();
    let env = promotion_env(true);
    round_done_on(
        &mut s,
        &env,
        NODE_B,
        "V1",
        ("b0", "b1"),
        None,
        RoundKind::Code,
        "clean",
    );
    clean_round(&mut s, &env, "V1", ("b1", "a1"), Some("main"));
    clean_round(&mut s, &env, "V2", ("b1", "a1"), None);
    let g = gate_at(&mut s, &env, "a1");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.final_round.as_deref(), Some("V1"));
    assert_eq!(g.range, Some((sha("b1"), sha("a1"))));
}

/// With two incomparable latest heads, only the final round's head is walked.
/// V1 b1..a1 is promoted; V2 c1..e1, anchored on main, ends at the other head
/// of the merge mm and adds nothing.
#[test]
fn an_incomparable_head_adds_no_walk() {
    let dir = Scratch::new("gw-incomparable");
    let mut s = dir.store();
    let mut env = promotion_env(true);
    env.parents.insert("mm", Some("a1"));
    env.sides.insert("mm", "e1");
    env.paths.insert("e1", vec!["src/e.rs"]);
    round_done_on(
        &mut s,
        &env,
        NODE_B,
        "V1",
        ("b0", "b1"),
        None,
        RoundKind::Code,
        "clean",
    );
    clean_round(&mut s, &env, "V1", ("b1", "a1"), None);
    clean_round(&mut s, &env, "V2", ("c1", "e1"), Some("main"));
    let g = gate_at(&mut s, &env, "mm");
    assert_eq!(g.final_round.as_deref(), Some("V1"));
    assert_eq!(g.range, Some((sha("b1"), sha("a1"))));
}

/// The residual fixture: NODE_B's clean c1..b1 on main; NODE_A's V1
/// b1..a1 (stored `v1`) and V2 a1..a2 (stored unanchored), both clean;
/// main merges the lane's `side` off b1 (m1) and then edits src/x.rs, a
/// landed path, directly (n1, R4's `main_unattributed`). With `residue`,
/// the side is a3, an unreviewed commit after a2 on src/x.rs. `waives`
/// records the person's walk residual over `range` for `paths`. The
/// gate at n1.
fn residual_gate(
    name: &str,
    v1: Option<&str>,
    residue: bool,
    range: (&str, &str),
    paths: &[&str],
) -> Gate {
    let dir = Scratch::new(name);
    let mut s = dir.store();
    let mut env = Fake::new();
    for (c, p) in [("b1", "c1"), ("a1", "b1"), ("a2", "a1"), ("a3", "a2")] {
        env.parents.insert(c, Some(p));
    }
    env.paths.insert("b1", vec!["src/b.rs"]);
    env.paths.insert("a1", vec!["src/x.rs"]);
    env.paths.insert("a2", vec!["src/y.rs"]);
    env.paths.insert("a3", vec!["src/x.rs"]);
    let side = if residue { "a3" } else { "a2" };
    env.parents.insert("m1", Some("b1"));
    env.sides.insert("m1", side);
    env.paths.insert("m1", vec!["src/x.rs", "src/y.rs"]);
    env.parents.insert("n1", Some("m1"));
    env.paths.insert("n1", vec!["src/x.rs"]);
    env.main = Some(vec!["n1"]);
    env.main_log = Some(vec!["n1", "m1", "b1", "c1"]);
    env.main_line = vec!["n1", "m1", "b1", "c1"];
    clean_round_on(&mut s, &env, NODE_B, "V1", ("c1", "b1"), Some("main"));
    clean_round(&mut s, &env, "V1", ("b1", "a1"), v1);
    clean_round(&mut s, &env, "V2", ("a1", "a2"), None);
    run_env(
        &mut s,
        &env,
        "human:alice",
        Person,
        json!({"op": "residual", "range": format!("{}..{}", sha(range.0), sha(range.1)),
               "paths": paths, "text": "accepted"}),
    )
    .expect("residual");
    gate_at(&mut s, &env, "n1")
}

/// With no stored walk to the final round, its own `(base, F)` pair bound a
/// residual, and it still binds beside the promoted range (which binds too),
/// with today's checks: not for an unnamed path, not for an old walk's other
/// base, not when a landing-residue commit sits on a named path.
#[test]
fn a_legacy_walk_residual_still_binds_its_own_pair() {
    let g = residual_gate("gw-legacy", None, false, ("a1", "a2"), &["src/x.rs"]);
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.range, Some((sha("b1"), sha("a2"))));
    assert_eq!(g.waived, vec!["src/x.rs".to_string()]);
    let g = residual_gate("gw-new-range", None, false, ("b1", "a2"), &["src/x.rs"]);
    assert!(g.ok(), "{:?}", g.failures);
    let g = residual_gate("gw-unnamed", None, false, ("a1", "a2"), &["src/y.rs"]);
    assert_eq!(reasons_of(&g), vec!["not_covered"], "{:?}", g.failures);
    assert!(g.failures[0].residual);
    // A stored walk from b1 existed: only its range binds.
    let g = residual_gate(
        "gw-old-walk",
        Some("main"),
        false,
        ("a1", "a2"),
        &["src/x.rs"],
    );
    assert_eq!(reasons_of(&g), vec!["not_covered"], "{:?}", g.failures);
    let g = residual_gate(
        "gw-old-walk-range",
        Some("main"),
        false,
        ("b1", "a2"),
        &["src/x.rs"],
    );
    assert!(g.ok(), "{:?}", g.failures);
    // a3, unreviewed, is residue on a named path: nothing waives it.
    let g = residual_gate("gw-residue", None, true, ("a1", "a2"), &["src/x.rs"]);
    assert_eq!(reasons_of(&g), vec!["not_covered"], "{:?}", g.failures);
    assert!(!g.failures[0].residual);
}

/// Of competing stored main anchors, the one the arrival tip holds bounds the
/// fast-forward. V1 c2..c3 is stale (main went back to c1 before c3 arrived)
/// and V2 c1..c3 is valid.
#[test]
fn a_valid_main_anchor_bounds_beside_a_stale_one() {
    let dir = Scratch::new("gw-stale-valid");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/u.rs"]);
    env.paths.insert("c3", vec!["src/x.rs"]);
    env.main_line = vec!["c3", "c2", "c1"];
    env.main = Some(vec!["c3"]);
    env.main_log = Some(vec!["c3", "c1", "c2", "c1"]);
    clean_round(&mut s, &env, "V1", ("c2", "c3"), Some("main"));
    clean_round(&mut s, &env, "V2", ("c1", "c3"), Some("main"));
    let g = gate_at(&mut s, &env, "c3");
    assert!(g.ok(), "{:?}", g.failures);
}

/// The fast-forward bound's union, on a shape that tells the arms apart: main
/// fast-forwards c1 → a1 in one move, bringing NODE_B's b1 with NODE_A's
/// promoted V1 b1..a1. The residue is `a1 ^c1 ∪ a1 ^b1`, each arm with its
/// own lower bound: it passes when NODE_B's clean c1..b1 covers b1, and fails
/// `residue` naming d0 when NODE_B's witness is a stacked d0..b1 and d0,
/// below b1, arrived unreviewed in the same move.
#[test]
fn a_same_move_promoted_base_bounds_with_the_arrival_tip() {
    let judge = |stacked: bool| {
        let dir = Scratch::new("gw-same-move");
        let mut s = dir.store();
        let mut env = Fake::new();
        let below = if stacked { "d0" } else { "c1" };
        env.parents.insert("d0", Some("c1"));
        env.parents.insert("b1", Some(below));
        env.parents.insert("a1", Some("b1"));
        env.paths.insert("d0", vec!["src/x.rs"]);
        env.paths.insert("b1", vec!["src/b.rs"]);
        env.paths.insert("a1", vec!["src/a.rs"]);
        env.main = Some(vec!["a1"]);
        env.main_log = Some(vec!["a1", "c1"]);
        env.main_line = if stacked {
            vec!["a1", "b1", "d0", "c1"]
        } else {
            vec!["a1", "b1", "c1"]
        };
        round_done_on(
            &mut s,
            &env,
            NODE_B,
            "V1",
            (below, "b1"),
            None,
            RoundKind::Code,
            "clean",
        );
        clean_round(&mut s, &env, "V1", ("b1", "a1"), None);
        gate_at(&mut s, &env, "a1")
    };
    let g = judge(false);
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.range, Some((sha("b1"), sha("a1"))));
    assert!(evidence_names(&g, NODE_B, "V1"), "{:?}", g.rounds);
    let g = judge(true);
    assert_eq!(
        uncovered_of(&g),
        json!([{"commit": sha("d0"), "why": "residue", "paths": ["src/x.rs"]}]),
    );
}

/// Only the stored starts' bound lets a later head cover an earlier one: main
/// moves c1 → d1 → b1 → a1 → a2 (O → X → B → H1 → H2). NODE_A's V1 c1..a1 is
/// anchored on main, so today's code bounds H1 by c1 and charges d1 (X) in
/// H1's landed commits; V2 b1..a2 is stored unanchored, and NODE_B's clean
/// d1..b1 promotes it. A promoted bound fills H2, which today's code leaves
/// `Unanchored`, so promotion adds coverage there; but it never lets D3 skip
/// H1, so d1 stays charged (an earlier build skipped H1 and dropped it).
#[test]
fn a_promoted_bound_never_lets_d3_skip_an_earlier_head() {
    let dir = Scratch::new("gw-d3");
    let mut s = dir.store();
    let mut env = Fake::new();
    for (c, p) in [("d1", "c1"), ("b1", "d1"), ("a1", "b1"), ("a2", "a1")] {
        env.parents.insert(c, Some(p));
    }
    env.paths.insert("d1", vec!["src/d.rs"]);
    env.paths.insert("b1", vec!["src/b.rs"]);
    env.paths.insert("a1", vec!["src/a.rs"]);
    env.paths.insert("a2", vec!["src/a.rs"]);
    env.main = Some(vec!["a2"]);
    env.main_log = Some(vec!["a2", "a1", "b1", "d1", "c1"]);
    env.main_line = vec!["a2", "a1", "b1", "d1", "c1"];
    clean_round(&mut s, &env, "V1", ("c1", "a1"), Some("main"));
    clean_round(&mut s, &env, "V2", ("b1", "a2"), None);
    round_done_on(
        &mut s,
        &env,
        NODE_B,
        "V1",
        ("d1", "b1"),
        None,
        RoundKind::Code,
        "clean",
    );
    let landing = s
        .entry_landing(&node(NODE_A).uuid, &sha("a2"), &env)
        .expect("landing")
        .expect("a final round");
    let landed: Vec<&str> = landing.landed.iter().map(|(c, _)| c.as_str()).collect();
    assert!(landed.contains(&sha("d1").as_str()), "{landed:?}");
    assert!(landing.uncovered.is_empty(), "{:?}", landing.uncovered);
    let g = gate_at(&mut s, &env, "a2");
    assert!(g.ok(), "{:?}", g.failures);
    assert!(evidence_names(&g, NODE_B, "V1"), "{:?}", g.rounds);
    // From stored starts alone, H2 has no bound.
    let stored = s
        .entry_gate_from(&node(NODE_A).uuid, &[], &sha("a2"), &env, Starts::Stored)
        .expect("gate");
    assert_eq!(
        uncovered_of(&stored),
        json!([{
            "commit": sha("a2"),
            "why": "linear_landing",
            "paths": [],
            "note": landing::Note::Unanchored.text(),
        }]),
    );
}

/// An optional walk search past the walk bound finds nothing and never fails
/// a gate its stored walk passes. V1 c1..c3, anchored on main, bounds main's
/// fast-forward to c3 as before; two more rounds end at c3 over a branching
/// history of rounds (on commits outside c3's history) whose walks pass
/// [`WALK_WORK`]. An earlier build searched every round at c3 and failed
/// `entry.not_covered`.
#[test]
fn an_optional_walk_search_past_the_bound_finds_nothing() {
    let dir = Scratch::new("gw-walk-limit");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/a.rs"]);
    env.main = Some(vec!["c3"]);
    env.main_log = Some(vec!["c3", "c1"]);
    env.main_line = vec!["c3", "c2", "c1"];
    const LEVELS: usize = 14;
    let name = |side: &str, i: usize| -> &'static str {
        Box::leak(format!("{side}{i:02}").into_boxed_str())
    };
    // Unrelated roots k_i, m_i, n_i: the rounds over them chain only by
    // their ranges.
    for i in 0..LEVELS {
        for side in ["a", "b", "f"] {
            env.parents.insert(name(side, i), None);
        }
    }
    allow_rounds(&mut s, 4 * LEVELS + 3);
    clean_round(&mut s, &env, "V1", ("c1", "c3"), Some("main"));
    let mut n = 1;
    let mut round = |s: &mut Store, base: &'static str, head: &'static str| {
        n += 1;
        clean_round(s, &env, &format!("V{n}"), (base, head), None);
    };
    for i in 0..LEVELS {
        let k = name("f", i);
        let next = if i + 1 == LEVELS {
            "c3"
        } else {
            name("f", i + 1)
        };
        for side in ["a", "b"] {
            round(&mut s, k, name(side, i));
            round(&mut s, name(side, i), next);
        }
    }
    let g = gate_at(&mut s, &env, "c3");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.final_round.as_deref(), Some("V1"));
    assert_eq!(g.range, Some((sha("c1"), sha("c3"))));
}

/// A witness whose base this env can't read (a commit missing here) vouches
/// for nothing, and never fails a gate its stored walk passes. V1 b1..a1 and
/// V2 a1..a2 walk from main's b1; V2's base a1 is the head of NODE_B's clean
/// d9..a1, whose d9 is missing. An earlier build read that ancestry and
/// failed the gate.
#[test]
fn an_unreadable_witness_never_fails_a_gate() {
    let dir = Scratch::new("gw-missing-witness");
    let mut s = dir.store();
    let mut env = Fake::new();
    for (c, p) in [
        ("b1", Some("c1")),
        ("a1", Some("b1")),
        ("a2", Some("a1")),
        ("d9", None),
    ] {
        env.parents.insert(c, p);
    }
    env.paths.insert("a1", vec!["src/a.rs"]);
    env.paths.insert("a2", vec!["src/a.rs"]);
    env.main = Some(vec!["a2"]);
    env.main_log = Some(vec!["a2", "b1", "c1"]);
    env.main_line = vec!["a2", "a1", "b1", "c1"];
    clean_round(&mut s, &env, "V1", ("b1", "a1"), Some("main"));
    clean_round(&mut s, &env, "V2", ("a1", "a2"), None);
    clean_round_on(&mut s, &env, NODE_B, "V1", ("d9", "a1"), None);
    env.missing.push("d9");
    let g = gate_at(&mut s, &env, "a2");
    assert!(g.ok(), "{:?}", g.failures);
    assert_eq!(g.range, Some((sha("b1"), sha("a2"))));
    assert!(!evidence_names(&g, NODE_B, "V1"), "{:?}", g.rounds);
}

/// A fallback bound never clears a re-verify obligation. Main's line is
/// c1 → a5 → d1 → b1 → e7 (O → V → X → B → H), e7 a clean merge of b1
/// and f0 (S, empty, off c1); main moved c1 → f0 → c1 → b1 → e7. F1's
/// fix at a5 changes src/p.rs and is verified there; d1 edits it again.
/// V1 f0..e7 is anchored on main, stale at e7's arrival (b1); V2 b1..e7
/// is stored unanchored, and NODE_B's clean d1..b1 promotes it. The
/// promoted bound clears `StaleAnchor`, but its landed list ({e7}) no
/// longer stands in for the a5..e7 scan: d1 still needs F1 re-verified
/// on src/p.rs (an earlier build dropped it).
#[test]
fn a_fallback_bound_keeps_every_reverify_obligation() {
    let dir = Scratch::new("gw-reverify");
    let mut s = dir.store();
    let mut env = Fake::new();
    for (c, p) in [
        ("a5", "c1"),
        ("d1", "a5"),
        ("b1", "d1"),
        ("f0", "c1"),
        ("e7", "b1"),
    ] {
        env.parents.insert(c, Some(p));
    }
    env.sides.insert("e7", "f0");
    env.paths.insert("a5", vec!["src/p.rs"]);
    env.paths.insert("d1", vec!["src/p.rs"]);
    env.paths.insert("b1", vec!["src/b.rs"]);
    for (at, oid) in [("c1", "aaa"), ("a5", "bbb"), ("d1", "ccc"), ("e7", "ccc")] {
        env.trees.insert(
            (at, "src/p.rs"),
            Box::leak(format!("100644 blob {oid}\tsrc/p.rs").into_boxed_str()),
        );
    }
    env.main = Some(vec!["e7"]);
    env.main_log = Some(vec!["e7", "b1", "c1", "f0", "c1"]);
    env.main_line = vec!["e7", "b1", "d1", "a5", "c1"];
    clean_round(&mut s, &env, "V1", ("f0", "e7"), Some("main"));
    clean_round(&mut s, &env, "V2", ("b1", "e7"), None);
    round_done_on(
        &mut s,
        &env,
        NODE_B,
        "V1",
        ("d1", "b1"),
        None,
        RoundKind::Code,
        "clean",
    );
    run_env(&mut s, &env, "rev", Reviewer, finding("F")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "a5"}),
    )
    .expect("fix");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "a5"}),
    )
    .expect("verify");
    // From stored starts: e7 is stale, and F1 needs a re-verify.
    let stored = s
        .entry_gate_from(&node(NODE_A).uuid, &[], &sha("e7"), &env, Starts::Stored)
        .expect("gate");
    assert_eq!(
        reasons_of(&stored),
        vec!["needs_reverify", "not_covered"],
        "{:?}",
        stored.failures
    );
    // With the promotion: the bound holds, and the re-verify stays.
    let g = gate_at(&mut s, &env, "e7");
    assert_eq!(reasons_of(&g), vec!["needs_reverify"], "{:?}", g.failures);
    assert_eq!(g.failures[0].data["entry"], format!("{NODE_A}#F1"));
    assert_eq!(g.failures[0].data["paths"], json!(["src/p.rs"]));
}

#[derive(Clone, Copy)]
enum ReverifyLanding {
    StoredBound,
    StoredWithResidual,
    Merge,
    MixedFallback,
}

// a5 is the verified fix, d1 the edit, b1 the narrow bound and e7 the final
// head. Only the wider walk contains a5. In every case landed omits d1.
fn check_reverify_union(landing: ReverifyLanding) {
    let dir = Scratch::new("reverify-union");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.extend([
        ("a5", Some("c2")),
        ("d1", Some("a5")),
        ("b1", Some("d1")),
        ("e7", Some("b1")),
    ]);
    env.paths.insert("a5", vec!["src/p.rs"]);
    env.paths.insert("d1", vec!["src/p.rs"]);
    env.paths.insert("e7", vec!["src/q.rs"]);
    for c in ["a5", "d1", "b1", "e7"] {
        env.trees
            .insert((c, "src/p.rs"), "100644 blob bbb\tsrc/p.rs");
    }
    env.main_line = vec!["e7", "b1", "d1", "a5", "c2", "c1"];
    env.main_log = Some(vec!["e7", "b1", "c2", "c1"]);
    let at = match landing {
        ReverifyLanding::MixedFallback => {
            // The old bound anchors at f0, which main left. The promoted
            // b1..e7 bounds e7, while c1..c2 supplies a stored landing.
            env.round_cap = 3;
            env.parents.insert("f0", Some("c1"));
            env.sides.insert("e7", "f0");
            env.main_log = Some(vec!["e7", "b1", "c2", "c1", "f0", "c1"]);
            env.main = Some(vec!["e7"]);
            clean_round(&mut s, &env, "V1", ("c1", "c2"), Some("main"));
            clean_round(&mut s, &env, "V2", ("f0", "e7"), Some("main"));
            clean_round(&mut s, &env, "V3", ("b1", "e7"), None);
            clean_round_on(&mut s, &env, NODE_B, "V1", ("d1", "b1"), None);
            "e7"
        }
        _ => {
            let tip = if matches!(landing, ReverifyLanding::Merge) {
                env.parents.insert("e8", Some("b1"));
                env.sides.insert("e8", "e7");
                env.main_log = Some(vec!["e8", "b1", "c2", "c1"]);
                "e8"
            } else {
                "e7"
            };
            env.main = Some(vec![tip]);
            clean_round(&mut s, &env, "V1", ("b1", "e7"), Some("main"));
            clean_round(&mut s, &env, "V2", ("c1", "e7"), Some("main"));
            if matches!(landing, ReverifyLanding::StoredWithResidual) {
                env.parents.insert("a6", Some("a5"));
                env.parents.insert("d1", Some("a6"));
                env.main_line = vec!["e7", "b1", "d1", "a6", "a5", "c2", "c1"];
                env.paths.insert("a6", vec!["src/p.rs"]);
                env.trees
                    .insert(("a6", "src/p.rs"), "100644 blob bbb\tsrc/p.rs");
                env.round_cap = 3;
                clean_round(&mut s, &env, "V3", ("c1", "a6"), Some("main"));
            }
            tip
        }
    };
    let residue = s
        .entry_landing(&node(NODE_A).uuid, &sha(at), &env)
        .expect("landing")
        .expect("reviewed head");
    assert!(residue.landed.iter().any(|(c, _)| *c == sha("e7")));
    assert!(!residue.landed.iter().any(|(c, _)| *c == sha("d1")));
    if matches!(landing, ReverifyLanding::MixedFallback) {
        assert!(residue.landed.iter().any(|(c, _)| *c == sha("c2")));
        assert!(
            residue
                .used_rounds
                .contains(&(node(NODE_B).uuid, "V1".into()))
        );
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("Fix path")).expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op":"fix", "entry":"F1", "sha":"a5"}),
    )
    .expect("fix");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op":"verify", "entry":"F1", "at":"a5"}),
    )
    .expect("verify");

    if matches!(landing, ReverifyLanding::StoredWithResidual) {
        // The residual covers a6. Extending it to e7 must inspect d1.
        run_env(
            &mut s,
            &env,
            "human:peer",
            Person,
            json!({
                "op": "residual", "entry": "F1", "at": "a6", "text": "accept edit at a6"
            }),
        )
        .expect("bind residual");
    }
    let g = gate_at(&mut s, &env, at);
    assert_eq!(reasons_of(&g), ["needs_reverify"], "{:?}", g.failures);
    assert_eq!(g.failures[0].items, ["F1"]);
    assert_eq!(g.failures[0].data["paths"], json!(["src/p.rs"]));

    env.paths.insert("d1", vec!["src/q.rs"]);
    assert!(gate_at(&mut s, &env, at).ok());

    if matches!(landing, ReverifyLanding::StoredWithResidual) {
        env.unread_verification = Some((sha("a6"), sha("e7")));
        let gate = gate_at(&mut s, &env, at);
        assert_eq!(reasons_of(&gate), ["needs_reverify"]);
        assert!(gate.failures[0].hint.contains("history could not be read"));
    }
}

#[test]
fn reverify_union_stored_bound() {
    check_reverify_union(ReverifyLanding::StoredBound);
}

#[test]
fn reverify_union_merge() {
    check_reverify_union(ReverifyLanding::Merge);
}

#[test]
fn reverify_union_mixed_fallback() {
    check_reverify_union(ReverifyLanding::MixedFallback);
}

#[test]
fn reverify_union_extending_a_residual() {
    check_reverify_union(ReverifyLanding::StoredWithResidual);
}

/// The re-point fixture: F1's fix c2 is amended to a2, changing only its
/// identity (the same parent and tree). a2's `Fixes:` trailer declares it
/// beside c2, and the clean round over c1..a2 verifies F1 there with both. c2
/// lies outside every reviewed walk, so the gate at m1, main's merge of the
/// lane at a2, asks for a re-verify, and its hint names the re-point to a2
/// (R2).
fn amended_fix(s: &mut Store) -> Fake {
    let mut env = Fake::new();
    env.parents.insert("a2", Some("c1"));
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "a2");
    for c in ["c2", "a2", "m1"] {
        env.paths.insert(c, vec!["src/a.rs"]);
        env.trees
            .insert((c, "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
        env.tree_ids.insert(c, "e2");
    }
    run_env(s, &env, "rev", Reviewer, finding("Leaks")).expect("finding");
    run_env(
        s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    round(s, "c1", "a2", "m1");
    assert_eq!(trailer_fix(s, &env, "F1", "a2").len(), 1);
    run_env(
        s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..a2", "verdict": "clean"}),
    )
    .expect("complete");
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "verified");
    assert_eq!(
        f1.data["verified"]["fix_commits"],
        json!([sha("c2"), sha("a2")])
    );
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate");
    assert_eq!(reasons_of(&g), ["needs_reverify"], "{:?}", g.failures);
    let failure = &g.failures[0];
    assert_eq!(failure.data["outside"], json!([sha("c2")]));
    let tree = env.commit_tree(&sha("c2")).expect("tree");
    assert_eq!(
        failure.data["repoint"],
        json!([{"from": sha("c2"), "to": sha("a2"), "tree": tree}])
    );
    assert!(
        failure.hint.contains(&format!(
            "`entry fix {NODE_A} F1 --sha {} --repoint {}`",
            sha("a2"),
            sha("c2")
        )),
        "{}",
        failure.hint
    );
    env
}

fn rounds_on_a(s: &Store) -> usize {
    load_all(&s.conn, &node(NODE_A).uuid)
        .expect("entries")
        .iter()
        .filter(|e| e.kind == Kind::Review)
        .count()
}

/// The fixer re-points F1's fix from c2 to a2, whose trees are the same. Both
/// commits and the tree are recorded, F1 stays verified with no reopen and no
/// new round, c2 drops out of its fix commits, and the gate reads the fix at
/// a2 and passes.
#[test]
fn an_identity_only_amend_re_points_the_fix_and_the_gate_passes() {
    let dir = Scratch::new("repoint");
    let mut s = dir.store();
    let env = amended_fix(&mut s);
    let rounds = rounds_on_a(&s);
    let fixers = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1")
        .data["fixers"]
        .clone();
    let applied = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "a2", "repoint": "c2"}),
    )
    .expect("repoint");
    assert_eq!(applied.changed.len(), 1);
    assert_eq!(applied.changed[0].op, "repoint");
    assert_eq!(applied.changed[0].from.as_deref(), Some("verified"));
    assert_eq!(applied.changed[0].to, "verified");
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "verified");
    assert_eq!(f1.fix_sha(), Some(sha("a2").as_str()));
    assert_eq!(f1.data["fix"]["commits"], json!([sha("a2")]));
    assert_eq!(f1.data["fix_commits"], json!([sha("a2")]));
    assert_eq!(f1.data["verified"]["fix_commits"], json!([sha("a2")]));
    assert_eq!(f1.data["verified"]["sha"], json!(sha("a2")));
    assert_eq!(f1.data["superseded_commits"], json!([sha("c2")]));
    let tree = env.commit_tree(&sha("c2")).expect("tree");
    assert_eq!(
        f1.data["repoints"],
        json!([{"from": sha("c2"), "to": sha("a2"), "tree": tree, "by": "wrk", "at": 5}])
    );
    assert_eq!(f1.snapshot()["repoints"], f1.data["repoints"]);
    // A re-point makes no one a fixer.
    assert_eq!(f1.data["fixers"], fixers);
    let history = s.entry_history(&node(NODE_A).uuid, "F1").expect("history");
    let last = history.last().expect("an event");
    assert_eq!(last.op, "repoint");
    assert_eq!(last.sha.as_deref(), Some(sha("a2").as_str()));
    assert_eq!(rounds_on_a(&s), rounds, "a re-point opens no round");
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate");
    assert!(g.ok(), "{:?}", g.failures);
}

/// If the trees differ, a re-point to a commit whose tree differs is refused,
/// as is one from a commit that was never a fix commit, one to the fix
/// itself, one by a worker who didn't fix it, one with other commits, and one
/// on an open finding. Each writes nothing; a coordinator may then re-point
/// it.
#[test]
fn a_re_point_across_different_trees_is_refused() {
    let dir = Scratch::new("repoint-refused");
    let mut s = dir.store();
    let env = amended_fix(&mut s);
    let before = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    let repoint = |s: &mut Store, actor: &str, class: Class, from: &str, to: &str| {
        run_env(
            s,
            &env,
            actor,
            class,
            json!({"op": "fix", "entry": "F1", "sha": to, "repoint": from}),
        )
    };
    // c3's tree isn't c2's.
    let err = repoint(&mut s, "wrk", Worker, "c2", "c3").expect_err("other tree");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    let data = err.data();
    assert_eq!(data["why"], "tree_differs");
    assert_eq!(data["from"], json!(sha("c2")));
    assert_eq!(data["to"], json!(sha("c3")));
    assert_eq!(
        data["from_tree"],
        json!(env.commit_tree(&sha("c2")).expect("tree"))
    );
    assert_eq!(
        data["to_tree"],
        json!(env.commit_tree(&sha("c3")).expect("tree"))
    );
    for (from, to, why) in [
        ("c1", "a2", "not_a_fix_commit"),
        ("a2", "a2", "same_commit"),
    ] {
        let err = repoint(&mut s, "wrk", Worker, from, to).expect_err(why);
        assert_eq!(err.code(), Some("entry.bad_transition"));
        assert_eq!(err.data()["why"], why);
    }
    assert_eq!(
        code(repoint(&mut s, "w2", Worker, "c2", "a2")),
        "entry.not_allowed"
    );
    assert_eq!(
        code(run_env(
            &mut s,
            &env,
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "a2", "repoint": "c2", "commits": ["c3"]}),
        )),
        "entry.bad_op"
    );
    let after = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(after, before, "a refused re-point writes nothing");
    run_env(&mut s, &env, "rev", Reviewer, finding("Races")).expect("F2");
    let err = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "a2", "repoint": "c2"}),
    )
    .expect_err("open");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    assert_eq!(err.data()["state"], "open");
    // `boss` fixed nothing (the trailer's recorder, `orchestrator`, is a
    // fixer): a coordinator re-points it all the same.
    repoint(&mut s, "boss", Coordinator, "c2", "a2").expect("a coordinator re-points");
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate");
    assert_eq!(reasons_of(&g), ["findings_open"], "{:?}", g.failures);
    assert_eq!(g.failures[0].items, ["F2"]);
}

/// The hint searches the walk carrying the verification, not the final one.
/// two_landed_slices' shape, with F1 fixed first at a2 and then, by c2's
/// trailer, at c2 (the same tree): the earlier landed walk c1..c3 carries its
/// verification at c3 and holds c2, while a2 lies outside it and the final
/// walk b2..d1 holds neither. The gate names the re-point to c2, and once
/// it's made, the carried verification settles F1.
#[test]
fn the_re_point_hint_searches_the_walk_that_carries_the_verification() {
    let dir = Scratch::new("repoint-carried");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.extend([
        ("a2", Some("c1")),
        ("b1", Some("c1")),
        ("b2", Some("b1")),
        ("d1", Some("b2")),
        ("b3", Some("b2")),
    ]);
    env.sides.extend([("b1", "c3"), ("b3", "d1")]);
    for c in ["c2", "a2"] {
        env.paths.insert(c, vec!["src/a.rs"]);
        env.tree_ids.insert(c, "e2");
    }
    env.paths.insert("b2", vec![".mdkg/work/receipt.md"]);
    env.paths.insert("d1", vec!["src/b.rs"]);
    for at in ["c2", "a2", "c3", "b1", "b2", "d1", "b3"] {
        env.trees
            .insert((at, "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    }
    env.main = Some(vec!["b3"]);
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        finding("first slice finding"),
    )
    .expect("add");
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "a2"}),
    )
    .expect("fix");
    close_slice_round(&mut s, &env, "c1", "c2", "V1", Some("main"));
    assert_eq!(trailer_fix(&mut s, &env, "F1", "c2").len(), 1);
    close_slice_round(&mut s, &env, "c2", "c3", "V2", None);
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c3"}),
    )
    .expect("verify first slice");
    allow_rounds(&mut s, 1);
    close_slice_round(&mut s, &env, "b2", "d1", "V3", Some("main"));
    let gate = |s: &Store| {
        s.entry_gate(&node(NODE_A).uuid, &[], &sha("b3"), &env)
            .expect("gate")
    };
    let g = gate(&s);
    assert_eq!(reasons_of(&g), ["needs_reverify"], "{:?}", g.failures);
    assert_eq!(g.failures[0].data["outside"], json!([sha("a2")]));
    let tree = env.commit_tree(&sha("a2")).expect("tree");
    assert_eq!(
        g.failures[0].data["repoint"],
        json!([{"from": sha("a2"), "to": sha("c2"), "tree": tree}]),
        "{:?}",
        g.failures
    );
    run_env(
        &mut s,
        &env,
        "w",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "repoint": "a2"}),
    )
    .expect("repoint");
    let g = gate(&s);
    assert!(g.ok(), "{:?}", g.failures);
}

/// An existing ledger holding a finding stored `high` (a
/// word the write path has always taken) is read by this gate, which fails
/// `findings_open` on it; the open `info` one fails it too, as every open
/// finding does. The read leaves every file of the store
/// byte-identical, so nothing is migrated or rewritten.
#[test]
fn a_stored_unknown_severity_fails_the_gate_and_the_ledger_is_never_rewritten() {
    let dir = Scratch::new("rc3-ledger");
    {
        let mut s = dir.store();
        for (title, severity) in [("stored high", "high"), ("stored info", "info")] {
            run(
                &mut s,
                "rev",
                Reviewer,
                json!({"op": "add", "kind": "finding", "title": title, "severity": severity}),
            )
            .expect(title);
        }
    }
    let files = || -> Vec<(std::ffi::OsString, Vec<u8>)> {
        let mut all: Vec<_> = std::fs::read_dir(&dir.0)
            .expect("store folder")
            .map(|e| {
                let e = e.expect("entry");
                (e.file_name(), std::fs::read(e.path()).expect("store file"))
            })
            .collect();
        all.sort();
        all
    };
    let before = files();
    assert!(!before.is_empty());
    let env = Fake::new();
    {
        let mut s = dir.store();
        let gate = gate_at(&mut s, &env, "c3");
        assert_eq!(reasons_of(&gate), ["findings_open"], "{:?}", gate.failures);
        assert_eq!(gate.failures[0].items, ["F1", "F2"]);
        let stored: String = s
            .conn
            .query_row(
                "SELECT severity FROM entries WHERE entry_id = 'F1'",
                [],
                |r| r.get(0),
            )
            .expect("F1's severity");
        assert_eq!(stored, "high");
    }
    assert!(
        files() == before,
        "the gate's read changed the store's files"
    );
}

/// Where the threshold applies (rejected findings and fix checks), an unknown
/// severity word ranks as major. At the default threshold a rejected `high`
/// finding fails `findings_open` and a fixed, unverified `high` one fails
/// `fixes_unverified`, while the `minor` ones beside them don't fail either
/// condition.
#[test]
fn a_rejected_or_unverified_high_finding_blocks_at_the_default_threshold() {
    let dir = Scratch::new("gate-unknown-threshold");
    let mut s = dir.store();
    for (entry, severity, op) in [
        ("F1", "high", "reject"),
        ("F2", "minor", "reject"),
        ("F3", "high", "fix"),
        ("F4", "minor", "fix"),
    ] {
        run(
            &mut s,
            "rev",
            Reviewer,
            json!({"op": "add", "kind": "finding", "title": entry, "severity": severity}),
        )
        .expect("add");
        let change = match op {
            "reject" => json!({"op": "reject", "entry": entry, "text": "intended"}),
            _ => json!({"op": "fix", "entry": entry, "sha": "c2"}),
        };
        run(&mut s, "w", Worker, change).expect(op);
    }
    assert_eq!(state(&s, "F1"), "rejected");
    assert_eq!(state(&s, "F3"), "fixed");
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("c3"), &Fake::new())
        .expect("gate");
    let items = |reason: &str| -> Vec<String> {
        g.failures
            .iter()
            .filter(|f| f.reason == reason)
            .flat_map(|f| f.items.clone())
            .collect()
    };
    assert_eq!(items("findings_open"), ["F1"], "{:?}", g.failures);
    assert_eq!(items("fixes_unverified"), ["F3"], "{:?}", g.failures);
}

/// The per-finding scope replay fixture: c2 fixes F1 (src/a.rs),
/// F2 (src/b.rs) and F3 (src/a.rs) in one grouped commit, each fix
/// declaring its path; c3 then changes `edit`'s path to its blob. F1 is
/// verified at c2 with `confirm` as its watch scope, F2 confirming
/// src/b.rs, and F3 with none, so it keeps the full commit union. Round
/// V1 (c1..c3) closes clean and main merges the lane at c3 (m1).
fn scoped_fix(s: &mut Store, edit: (&'static str, &'static str), confirm: &[&str]) -> Fake {
    let mut env = Fake::new();
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("c3", vec![edit.0]);
    for (at, path, blob) in [
        ("c1", "src/a.rs", "aaa"),
        ("c1", "src/b.rs", "bbb"),
        ("c1", "src/c.rs", "ccc"),
        ("c2", "src/a.rs", "a22"),
        ("c2", "src/b.rs", "b22"),
        ("c2", "src/c.rs", "ccc"),
    ] {
        env.trees.insert(
            (at, path),
            Box::leak(format!("100644 blob {blob}\t{path}").into_boxed_str()),
        );
    }
    for path in ["src/a.rs", "src/b.rs", "src/c.rs"] {
        let blob = match path {
            p if p == edit.0 => edit.1,
            "src/a.rs" => "a22",
            "src/b.rs" => "b22",
            _ => "ccc",
        };
        env.trees.insert(
            ("c3", path),
            Box::leak(format!("100644 blob {blob}\t{path}").into_boxed_str()),
        );
    }
    for (id, path) in [("F1", "src/a.rs"), ("F2", "src/b.rs"), ("F3", "src/a.rs")] {
        run_env(s, &env, "rev", Reviewer, finding(id)).expect("finding");
        run_env(
            s,
            &env,
            "wrk",
            Worker,
            json!({"op": "fix", "entry": id, "sha": "c2", "paths": [path]}),
        )
        .expect("fix");
    }
    round(s, "c1", "c3", "m1");
    for (id, scope) in [
        ("F1", confirm.to_vec()),
        ("F2", vec!["src/b.rs"]),
        ("F3", vec![]),
    ] {
        run_env(
            s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "verify", "entry": id, "at": "c2", "confirm_fix_paths": scope}),
        )
        .expect("verify");
    }
    run_env(
        s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    env
}

/// The findings `needs_reverify` names at m1, each with its paths.
fn reverify_at_m1(s: &Store, env: &Fake) -> Vec<(String, Value)> {
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), env)
        .expect("gate");
    assert!(
        g.failures.iter().all(|f| f.reason == "needs_reverify"),
        "{:?}",
        g.failures
    );
    g.failures
        .iter()
        .map(|f| (f.items.join(","), f.data["paths"].clone()))
        .collect()
}

/// Replay 1: c3 edits only src/b.rs, which the grouped commit c2 also
/// changed. F1, whose reviewer confirmed src/a.rs, stays verified; F2,
/// watching src/b.rs, and F3, confirmed by no one and so watching c2's whole
/// union, are re-flagged. The verification keeps its evidence (`fix_paths`)
/// apart from the watch scope, and the store carries the narrowed marker.
#[test]
fn a_grouped_fix_s_unrelated_edit_re_flags_only_the_findings_watching_it() {
    let dir = Scratch::new("scope-grouped");
    let mut s = dir.store();
    let env = scoped_fix(&mut s, ("src/b.rs", "b33"), &["src/a.rs"]);
    assert_eq!(
        reverify_at_m1(&s, &env),
        [
            ("F2".to_string(), json!(["src/b.rs"])),
            ("F3".to_string(), json!(["src/b.rs"])),
        ]
    );
    let get = |id: &str| {
        load(&s.conn, &node(NODE_A).uuid, id)
            .expect("load")
            .expect("finding")
    };
    let (f1, f3) = (get("F1"), get("F3"));
    assert_eq!(
        f1.data["fix_declared_paths"],
        json!({sha("c2"): ["src/a.rs"]})
    );
    assert_eq!(f1.data["verified"]["fix_paths"], json!(["src/a.rs"]));
    // Confirmed, adding nothing past the declaration.
    assert_eq!(f1.data["verified"]["watch_paths"], json!([]));
    assert_eq!(
        f3.data["verified"]["fix_paths"],
        json!(["src/a.rs", "src/b.rs"])
    );
    assert!(f3.data["verified"].get("watch_paths").is_none());
    let marker: String = s
        .conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [super::fixes::NARROWED_SCOPE_META],
            |r| r.get(0),
        )
        .expect("the narrowed-scope marker");
    assert_eq!(marker, "1");
}

/// Replay 2, a widened scope: F1's reviewer widened its scope past its fix to
/// src/c.rs, a path c2 never changed. c3's edit to src/c.rs alone re-flags
/// F1, as does any edit to a confirmed path; F2 and F3 are untouched.
#[test]
fn an_edit_to_a_confirmed_path_re_flags_its_finding() {
    let dir = Scratch::new("scope-widened");
    let mut s = dir.store();
    let env = scoped_fix(&mut s, ("src/c.rs", "c33"), &["src/a.rs", "src/c.rs"]);
    assert_eq!(
        reverify_at_m1(&s, &env),
        [("F1".to_string(), json!(["src/c.rs"]))]
    );
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.data["verified"]["fix_paths"], json!(["src/a.rs"]));
    assert_eq!(f1.data["verified"]["watch_paths"], json!(["src/c.rs"]));
}

/// Replay 3, a semantic reversal: c3 puts src/a.rs back as it was before the
/// fix, reversing its semantics, while git still holds the fix commit c2. F1
/// (confirmed src/a.rs) and F3 (the union) are re-flagged; F2 is not. The
/// fixer can't settle it, and an independent reviewer's re-verify of the
/// confirmed scope at c3 finds the fix absent there, though c2's src/b.rs
/// still stands: F1 is reopened, never re-verified away.
#[test]
fn a_semantic_reversal_in_a_confirmed_path_still_reaches_a_reviewer() {
    let dir = Scratch::new("scope-reversal");
    let mut s = dir.store();
    let env = scoped_fix(&mut s, ("src/a.rs", "aaa"), &["src/a.rs"]);
    assert_eq!(
        reverify_at_m1(&s, &env),
        [
            ("F1".to_string(), json!(["src/a.rs"])),
            ("F3".to_string(), json!(["src/a.rs"])),
        ]
    );
    let again = |s: &mut Store, actor: &str, class: Class, id: &str| {
        run_env(
            s,
            &env,
            actor,
            class,
            json!({"op": "verify", "entry": id, "at": "c3", "confirm_fix_paths": ["src/a.rs"]}),
        )
    };
    assert_eq!(
        code(again(&mut s, "wrk", Worker, "F1")),
        "entry.not_allowed"
    );
    let err = again(&mut s, "rev", Reviewer, "F1").expect_err("the fix is gone");
    assert_eq!(err.code(), Some("entry.fix_absent"));
    assert_eq!(
        reverify_at_m1(&s, &env),
        [
            ("F1".to_string(), json!(["src/a.rs"])),
            ("F3".to_string(), json!(["src/a.rs"])),
        ]
    );
}

/// A declared path the fix commit didn't change, a watch scope leaving out a
/// declared path, and confirmations on a findings verdict or for no finding
/// are each refused, writing nothing.
#[test]
fn a_scope_outside_its_fix_or_short_of_its_declaration_is_refused() {
    let dir = Scratch::new("scope-refused");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    for c in ["c2", "c3"] {
        env.trees
            .insert((c, "src/a.rs"), "100644 blob a22\tsrc/a.rs");
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("One")).expect("finding");
    let err = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/c.rs"]}),
    )
    .expect_err("not in c2");
    assert_eq!(err.code(), Some("entry.bad_op"));
    assert_eq!(err.data()["path"], "src/c.rs");
    for bad in ["/src/a.rs", "src/../a.rs", "", "src//a.rs"] {
        let parsed = Op::from_object(
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": [bad]})
                .as_object()
                .expect("an object"),
        );
        assert!(
            matches!(parsed, Err(EntryError::BadOp(ref f)) if f == "paths"),
            "{bad:?}: {parsed:?}"
        );
    }
    for bad in ["src/a.rs", "F1", "X1:src/a.rs", "F1:/a.rs"] {
        let parsed = Op::from_object(
            json!({"op": "review.complete", "round": "V1", "range": "c1..c3",
                   "verdict": "clean", "confirm_fix_paths": [bad]})
            .as_object()
            .expect("an object"),
        );
        assert!(
            matches!(parsed, Err(EntryError::BadOp(ref f)) if f == "confirm_fix_paths"),
            "{bad:?}: {parsed:?}"
        );
    }
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix");
    round(&mut s, "c1", "c3", "m1");
    let err = run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c2", "confirm_fix_paths": ["src/b.rs"]}),
    )
    .expect_err("short of the declaration");
    assert_eq!(err.code(), Some("entry.bad_op"));
    assert_eq!(err.data()["field"], "confirm_fix_paths");
    assert_eq!(err.data()["path"], "src/a.rs");
    for (verdict, scope) in [("findings", "F1:src/a.rs"), ("clean", "F9:src/a.rs")] {
        assert_eq!(
            code(run_env(
                &mut s,
                &env,
                "rev",
                Reviewer,
                json!({"op": "review.complete", "round": "V1", "range": "c1..c3",
                       "verdict": verdict, "confirm_fix_paths": [scope]}),
            )),
            "entry.bad_op",
            "{verdict} {scope}"
        );
    }
    // An added watch path the verified head doesn't hold.
    let err = run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c2",
               "confirm_fix_paths": ["src/a.rs", "src/typo.rs"]}),
    )
    .expect_err("no such path");
    assert_eq!(err.data()["path"], "src/typo.rs");
    assert_eq!(err.data()["commit"], json!(sha("c2")));
    // A scoped finding whose verify is refused, or that isn't fixed,
    // fails the whole completion: the round stays open.
    run_env(&mut s, &env, "rev", Reviewer, finding("Two")).expect("F2");
    for (scope, want) in [
        ("F1:src/typo.rs", "entry.bad_op"),
        ("F2:src/a.rs", "entry.bad_transition"),
    ] {
        assert_eq!(
            code(run_env(
                &mut s,
                &env,
                "rev",
                Reviewer,
                json!({"op": "review.complete", "round": "V1", "range": "c1..c3",
                       "verdict": "clean", "confirm_fix_paths": ["F1:src/a.rs", scope]}),
            )),
            want,
            "{scope}"
        );
        let v1 = load(&s.conn, &node(NODE_A).uuid, "V1")
            .expect("load")
            .expect("V1");
        assert_ne!(v1.state, "closed", "{scope}");
    }
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "fixed");
    // A clean completion confirming F1's scope verifies it with it.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3",
               "verdict": "clean", "confirm_fix_paths": ["F1:src/a.rs"]}),
    )
    .expect("complete");
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "verified");
    assert_eq!(f1.data["verified"]["watch_paths"], json!([]));
    assert_eq!(f1.data["verified"]["fix_paths"], json!(["src/a.rs"]));
}

/// A re-point keeps a narrowed scope exact or is refused with
/// `scope_differs`, never dropping it. a2 and a3 have c2's tree; a2 changes
/// only src/b.rs, a3 what c2 did.
#[test]
fn a_re_point_that_would_change_a_narrowed_scope_is_refused() {
    let dir = Scratch::new("scope-repoint");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("a2", Some("e1"));
    env.parents.insert("a3", Some("c1"));
    env.parents.insert("a4", Some("e1"));
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("a2", vec!["src/b.rs"]);
    env.paths.insert("a3", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("a4", vec!["src/a.rs", "src/b.rs"]);
    // a4's first parent e1 held another src/a.rs than c2's (c1): the same
    // tree and paths, but another change.
    env.trees
        .insert(("c1", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("e1", "src/a.rs"), "100644 blob zzz\tsrc/a.rs");
    for c in ["c2", "a2", "a3", "a4"] {
        env.tree_ids.insert(c, "e2");
        env.trees
            .insert((c, "src/a.rs"), "100644 blob a22\tsrc/a.rs");
        env.trees
            .insert((c, "src/b.rs"), "100644 blob b22\tsrc/b.rs");
    }
    let repoint = |s: &mut Store, entry: &str, to: &str| {
        run_env(
            s,
            &env,
            "wrk",
            Worker,
            json!({"op": "fix", "entry": entry, "sha": to, "repoint": "c2"}),
        )
    };
    // F1 declared src/a.rs, which a2 doesn't change.
    run_env(&mut s, &env, "rev", Reviewer, finding("One")).expect("F1");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix");
    let before = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    let err = repoint(&mut s, "F1", "a2").expect_err("declared path dropped");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    assert_eq!(err.data()["why"], REPOINT_SCOPE);
    let after = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(after, before, "a refused re-point writes nothing");
    let err = repoint(&mut s, "F1", "a4").expect_err("another change to src/a.rs");
    assert_eq!(err.data()["why"], REPOINT_SCOPE);
    // a3 changes it: the declaration moves to a3.
    repoint(&mut s, "F1", "a3").expect("same scope");
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(
        f1.data["fix_declared_paths"],
        json!({sha("a3"): ["src/a.rs"]})
    );
    assert_eq!(
        f1.snapshot()["fix_declared_paths"],
        f1.data["fix_declared_paths"]
    );
    // The fix event keeps the declaration it made.
    let first: String = s
        .conn
        .query_row(
            "SELECT l.record FROM entry_events ev JOIN log l ON l.seq = ev.log_seq
              WHERE ev.node_uuid = ?1 AND ev.entry_id = 'F1' AND ev.op = 'fix'",
            [node(NODE_A).uuid],
            |r| r.get(0),
        )
        .expect("the fix record");
    let first: Value = serde_json::from_str(&first).expect("json");
    assert_eq!(
        first.pointer("/body/snapshot/fix_declared_paths"),
        Some(&json!({sha("c2"): ["src/a.rs"]}))
    );
    // F2 declared nothing, but its verify confirmed a watch scope: a2,
    // changing other paths than c2, is refused while it's verified.
    run_env(&mut s, &env, "rev", Reviewer, finding("Two")).expect("F2");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c2"}),
    )
    .expect("fix");
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F2", "at": "c2",
               "confirm_fix_paths": ["src/a.rs", "src/b.rs"]}),
    )
    .expect("verify");
    let err = repoint(&mut s, "F2", "a2").expect_err("watched scope");
    assert_eq!(err.data()["why"], REPOINT_SCOPE);
    let err = repoint(&mut s, "F2", "a4").expect_err("watched, another change");
    assert_eq!(err.data()["why"], REPOINT_SCOPE);
    repoint(&mut s, "F2", "a3").expect("the same paths");
    // F3, verified with no scope, re-points to a2 freely, and its
    // evidence is read again from a2.
    run_env(&mut s, &env, "rev", Reviewer, finding("Three")).expect("F3");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F3", "sha": "c2"}),
    )
    .expect("fix");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F3", "at": "c2"}),
    )
    .expect("verify");
    repoint(&mut s, "F3", "a2").expect("unscoped");
    let f3 = load(&s.conn, &node(NODE_A).uuid, "F3")
        .expect("load")
        .expect("F3");
    assert_eq!(f3.data["verified"]["fix_paths"], json!(["src/b.rs"]));
    assert!(f3.snapshot().get("fix_declared_paths").is_none());
}

/// A verification that recorded no `fix_paths` (one made before they
/// were kept) is read from its fix commits on an ordinary walk
/// too, never as watching nothing: c3's edit to the fix's src/a.rs
/// re-flags it.
#[test]
fn a_verification_without_recorded_paths_reads_them_on_every_walk() {
    let dir = Scratch::new("scope-legacy");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/a.rs"]);
    for (at, blob) in [("c1", "aaa"), ("c2", "a22"), ("c3", "a33")] {
        env.trees.insert(
            (at, "src/a.rs"),
            Box::leak(format!("100644 blob {blob}\tsrc/a.rs").into_boxed_str()),
        );
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("Legacy")).expect("finding");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix");
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c2"}),
    )
    .expect("verify");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    let mut f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    if let Some(Value::Object(v)) = f1.data.get_mut("verified") {
        v.remove("fix_paths");
    }
    super::rows::update(&s.conn, &f1).expect("an older verification");
    assert_eq!(
        reverify_at_m1(&s, &env),
        [("F1".to_string(), json!(["src/a.rs"]))]
    );
}

/// The gate's re-point hint, which never reads git, names no re-point of a
/// scoped fix commit: [`amended_fix`]'s shape, with F1's fix at c2 declaring
/// src/a.rs. The op judges such a re-point itself.
#[test]
fn the_re_point_hint_leaves_a_scoped_fix_to_the_op() {
    let dir = Scratch::new("scope-hint");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("a2", Some("c1"));
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "a2");
    for c in ["c2", "a2", "m1"] {
        env.paths.insert(c, vec!["src/a.rs"]);
        env.trees
            .insert((c, "src/a.rs"), "100644 blob bbb\tsrc/a.rs");
        env.tree_ids.insert(c, "e2");
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("Leaks")).expect("finding");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix");
    round(&mut s, "c1", "a2", "m1");
    assert_eq!(trailer_fix(&mut s, &env, "F1", "a2").len(), 1);
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..a2", "verdict": "clean"}),
    )
    .expect("complete");
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate");
    assert_eq!(reasons_of(&g), ["needs_reverify"], "{:?}", g.failures);
    assert!(
        g.failures[0].data.get("repoint").is_none(),
        "{:?}",
        g.failures
    );
    assert!(
        !g.failures[0].hint.contains("--repoint"),
        "{}",
        g.failures[0].hint
    );
}

/// A watch scope goes only with the completion that closes the round, and
/// never from one who fixed the finding. In a round naming human:peer, who
/// fixed F1, and rev, human:peer's scope is refused while rev hasn't
/// completed, and again once rev has.
#[test]
fn a_fixer_s_or_an_early_completion_s_scope_is_refused() {
    let dir = Scratch::new("scope-fixer");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    for c in ["c2", "c3"] {
        env.trees
            .insert((c, "src/a.rs"), "100644 blob a22\tsrc/a.rs");
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("One")).expect("finding");
    run_env(
        &mut s,
        &env,
        "human:peer",
        Person,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix");
    let tx = s.conn.transaction().expect("tx");
    open_review_from_mail_in(
        &tx,
        &node(NODE_A),
        "review",
        (&sha("c1"), &sha("c3")),
        &["human:peer".into(), "rev".into()],
        "orchestrator",
        "m1",
        1,
        Some("first"),
        &Default::default(),
        RoundKind::Code,
        None,
        &Fake::new(),
    )
    .expect("round");
    tx.commit().expect("commit");
    let complete = |s: &mut Store, actor: &str, class: Class, scope: &[&str]| {
        run_env(
            s,
            &env,
            actor,
            class,
            json!({"op": "review.complete", "round": "V1", "range": "c1..c3",
                   "verdict": "clean", "confirm_fix_paths": scope}),
        )
    };
    assert_eq!(
        code(complete(&mut s, "human:peer", Person, &["F1:src/a.rs"])),
        "entry.bad_op"
    );
    complete(&mut s, "rev", Reviewer, &[]).expect("rev completes");
    assert_eq!(
        code(complete(&mut s, "human:peer", Person, &["F1:src/a.rs"])),
        "entry.not_allowed"
    );
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "fixed");
}

/// A supersede replaces every declaration with only those it gives for its
/// own commit, even re-declaring the same commit.
#[test]
fn a_supersede_replaces_the_fix_s_declarations() {
    let dir = Scratch::new("scope-supersede");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    for path in ["src/a.rs", "src/b.rs"] {
        env.trees.insert(
            ("c2", path),
            Box::leak(format!("100644 blob x22\t{path}").into_boxed_str()),
        );
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("One")).expect("finding");
    let fix = |s: &mut Store, paths: &[&str], supersede: bool| {
        run_env(
            s,
            &env,
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": paths,
                   "supersede": supersede}),
        )
        .expect("fix")
    };
    let declared = |s: &Store| {
        load(&s.conn, &node(NODE_A).uuid, "F1")
            .expect("load")
            .expect("F1")
            .data
            .get("fix_declared_paths")
            .cloned()
    };
    let reopen = |s: &mut Store| {
        run_env(
            s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "reopen", "entry": "F1", "at": "c2"}),
        )
        .expect("reopen")
    };
    fix(&mut s, &["src/a.rs"], false);
    round(&mut s, "c1", "c3", "m1");
    reopen(&mut s);
    fix(&mut s, &["src/b.rs"], true);
    assert_eq!(declared(&s), Some(json!({sha("c2"): ["src/b.rs"]})));
    reopen(&mut s);
    fix(&mut s, &[], true);
    assert_eq!(declared(&s), None);
}

/// A scope path is Git's literal name, commas, globs and tabs included, never
/// split or matched; a NUL is refused; `ScopeRefused` escapes control
/// characters for display; and literal names round-trip through the SQLite
/// store (`fix`, `entry`, `verify`, `entry_gate`).
#[test]
fn a_scope_path_is_taken_literally() {
    let paths = ["a,b.rs", "src/*.rs", "t\tab.rs"];
    let o = op(json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": paths}));
    let Action::Fix { paths: got, .. } = o.action else {
        panic!("a fix")
    };
    let mut want: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
    want.sort();
    assert_eq!(got, want);
    let o = op(
        json!({"op": "review.complete", "round": "V1", "range": "a1..b2",
                      "verdict": "clean", "confirm_fix_paths": ["F1:t\tab.rs", "F1:a,b.rs"]}),
    );
    let Action::ReviewComplete {
        confirm_fix_paths, ..
    } = o.action
    else {
        panic!("a completion")
    };
    assert_eq!(
        confirm_fix_paths["F1"],
        BTreeSet::from(["t\tab.rs".to_string(), "a,b.rs".to_string()])
    );
    let parsed = Op::from_object(
        json!({"op": "verify", "entry": "F1", "at": "c2", "confirm_fix_paths": ["a\0b"]})
            .as_object()
            .expect("an object"),
    );
    assert!(matches!(parsed, Err(EntryError::BadOp(ref f)) if f == "confirm_fix_paths"));

    // Control characters in `ScopeRefused` paths are escaped for display.
    let ctrl = "t\tab\n\x1b.rs";
    for err in [
        EntryError::ScopeRefused {
            entry: "n#F1".into(),
            field: "paths",
            path: ctrl.into(),
            commit: Some(sha("c2")),
        },
        EntryError::ScopeRefused {
            entry: "n#F1".into(),
            field: "confirm_fix_paths",
            path: ctrl.into(),
            commit: Some(sha("c2")),
        },
        EntryError::ScopeRefused {
            entry: "n#F1".into(),
            field: "confirm_fix_paths",
            path: ctrl.into(),
            commit: None,
        },
    ] {
        let rendered = err.to_string();
        assert!(
            !rendered.chars().any(char::is_control),
            "unescaped control char in {rendered:?}"
        );
        assert!(rendered.contains("\\t"), "{rendered}");
        assert!(rendered.contains("\\n"), "{rendered}");
        assert!(rendered.contains("\\u{1b}"), "{rendered}");
    }

    // Real SQLite coordinator round-trip: fix, show (`entry`), verify, gate.
    let dir = Scratch::new("scope-literal-store");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    env.paths
        .insert("c2", vec!["a,b.rs", "src/*.rs", "t\tab.rs", "other.rs"]);
    env.paths.insert("c3", vec!["t\tab.rs"]);
    for (at, path, blob) in [
        ("c1", "a,b.rs", "a11"),
        ("c1", "src/*.rs", "g11"),
        ("c1", "t\tab.rs", "t11"),
        ("c1", "watch\t*.rs", "w11"),
        ("c2", "a,b.rs", "a22"),
        ("c2", "src/*.rs", "g22"),
        ("c2", "t\tab.rs", "t22"),
        ("c2", "watch\t*.rs", "w11"),
        ("c3", "a,b.rs", "a22"),
        ("c3", "src/*.rs", "g22"),
        ("c3", "t\tab.rs", "t33"),
        ("c3", "watch\t*.rs", "w11"),
    ] {
        env.trees.insert(
            (at, path),
            Box::leak(format!("100644 blob {blob}\t{path}").into_boxed_str()),
        );
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("Literal")).expect("finding");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": paths}),
    )
    .expect("fix");
    let shown = s
        .entry(&node(NODE_A).uuid, "F1")
        .expect("read")
        .expect("F1");
    assert_eq!(shown.data["fix_declared_paths"], json!({sha("c2"): want}));
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c2",
               "confirm_fix_paths": ["a,b.rs", "src/*.rs", "t\tab.rs", "watch\t*.rs"]}),
    )
    .expect("verify");
    let shown = s
        .entry(&node(NODE_A).uuid, "F1")
        .expect("read")
        .expect("F1");
    assert_eq!(shown.data["verified"]["fix_paths"], json!(want));
    assert_eq!(
        shown.data["verified"]["watch_paths"],
        json!(["watch\t*.rs"])
    );
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    assert_eq!(
        reverify_at_m1(&s, &env),
        [("F1".to_string(), json!(["t\tab.rs"]))]
    );
    env.paths.insert("c3", vec!["other.rs"]);
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate");
    assert!(g.ok(), "{:?}", g.failures);
}

/// On an ordinary walk, a legacy verification missing `fix_paths` whose fix
/// commit is unreadable fails closed per-finding as `needs_reverify`
/// (`unread`), without aborting the node gate: a major finding fails, a minor
/// finding warns, a finding verified at the final head passes without reading
/// the commit, and a residual at the final head settles it. Without a closed
/// round, it reports `not_covered` without aborting.
#[test]
fn an_unreadable_legacy_fix_commit_flags_only_its_finding_as_unread() {
    let dir = Scratch::new("scope-legacy-unread");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("m1", Some("c1"));
    env.sides.insert("m1", "c3");
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("c3", vec!["src/b.rs"]);
    for (at, path, blob) in [
        ("c1", "src/a.rs", "aaa"),
        ("c2", "src/a.rs", "a22"),
        ("c3", "src/a.rs", "a22"),
        ("c1", "src/b.rs", "bbb"),
        ("c2", "src/b.rs", "bbb"),
        ("c3", "src/b.rs", "b33"),
    ] {
        env.trees.insert(
            (at, path),
            Box::leak(format!("100644 blob {blob}\t{path}").into_boxed_str()),
        );
    }
    for (title, severity) in [("Major", "major"), ("Minor", "minor"), ("AtFinal", "major")] {
        run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "add", "kind": "finding", "title": title, "severity": severity}),
        )
        .expect("finding");
    }
    for id in ["F1", "F2", "F3"] {
        run_env(
            &mut s,
            &env,
            "wrk",
            Worker,
            json!({"op": "fix", "entry": id, "sha": "c2"}),
        )
        .expect("fix");
    }
    round(&mut s, "c1", "c3", "m1");
    for (id, at) in [("F1", "c2"), ("F2", "c2"), ("F3", "c3")] {
        run_env(
            &mut s,
            &env,
            "rev",
            Reviewer,
            json!({"op": "verify", "entry": id, "at": at}),
        )
        .expect("verify");
        let mut entry = load(&s.conn, &node(NODE_A).uuid, id)
            .expect("load")
            .expect("finding");
        if let Some(Value::Object(v)) = entry.data.get_mut("verified") {
            v.remove("fix_paths");
        }
        super::rows::update(&s.conn, &entry).expect("legacy row");
    }
    // Before any closed round: unreadable legacy commit doesn't abort;
    // findings report `not_covered`.
    env.unread_commits.insert("c2");
    let before = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate without closed round");
    assert!(
        before.failures.iter().all(|f| f.reason == "not_covered"),
        "{:?}",
        before.failures
    );

    // Close the ordinary walk c1..c3 and run the gate with unreadable c2.
    env.unread_commits.clear();
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "review.complete", "round": "V1", "range": "c1..c3", "verdict": "clean"}),
    )
    .expect("complete");
    env.unread_commits.insert("c2");
    let g = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate must not abort on unreadable legacy commit");
    assert_eq!(g.failures.len(), 1, "{:?}", g.failures);
    assert_eq!(g.failures[0].reason, "needs_reverify");
    assert_eq!(g.failures[0].items, ["F1"]);
    assert!(
        g.failures[0].hint.contains("history could not be read"),
        "{}",
        g.failures[0].hint
    );
    assert_eq!(g.warnings.len(), 1, "{:?}", g.warnings);
    assert_eq!(g.warnings[0].reason, "needs_reverify");
    assert_eq!(g.warnings[0].items, ["F2"]);
    assert!(
        g.warnings[0].hint.contains("history could not be read"),
        "{}",
        g.warnings[0].hint
    );

    // A coordinator's residual bound at the final head settles F1.
    run_env(
        &mut s,
        &env,
        "orchestrator",
        Coordinator,
        json!({"op": "residual", "entry": "F1", "at": "m1", "text": "accepted at final head"}),
    )
    .expect("residual");
    let after = s
        .entry_gate(&node(NODE_A).uuid, &[], &sha("m1"), &env)
        .expect("gate after residual");
    assert!(after.ok(), "{:?}", after.failures);
    assert_eq!(after.warnings.len(), 1);
    assert_eq!(after.warnings[0].items, ["F2"]);
}

/// Multi-commit `fix_absent` judges each fix commit strictly against its own
/// declared paths (or all its changed paths when it declared none), never
/// against the combined union of all fix commits. When c2 edits a.rs + b.rs
/// declaring only a.rs, and c4 edits b.rs declaring b.rs, reverting a.rs at
/// c5 triggers `entry.fix_absent` for c2 even though b.rs still differs from
/// c2's first parent.
#[test]
fn multi_commit_fix_absent_judges_each_commit_against_its_own_scope() {
    let dir = Scratch::new("scope-multi-fix-absent");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("c4", Some("c2"));
    env.parents.insert("c5", Some("c4"));
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("c4", vec!["src/b.rs"]);
    env.paths.insert("c5", vec!["src/a.rs"]);
    for (at, path, blob) in [
        ("c1", "src/a.rs", "aaa"),
        ("c1", "src/b.rs", "bbb"),
        ("c2", "src/a.rs", "a22"),
        ("c2", "src/b.rs", "b22"),
        ("c4", "src/a.rs", "a22"),
        ("c4", "src/b.rs", "b44"),
        ("c5", "src/a.rs", "aaa"),
        ("c5", "src/b.rs", "b44"),
    ] {
        env.trees.insert(
            (at, path),
            Box::leak(format!("100644 blob {blob}\t{path}").into_boxed_str()),
        );
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("Multi")).expect("finding");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix c2");
    round(&mut s, "c1", "c5", "m1");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c2"}),
    )
    .expect("reopen");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c4", "paths": ["src/b.rs"]}),
    )
    .expect("fix c4");
    // At c5, a.rs is reverted to c1 while b.rs stays at b44: c2 is undone.
    let err = run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c5",
               "confirm_fix_paths": ["src/a.rs", "src/b.rs"]}),
    )
    .expect_err("c2's declared fix a.rs was reverted");
    assert_eq!(err.code(), Some("entry.fix_absent"));
    assert_eq!(err.data()["commit"], json!(sha("c2")));
    // At c4, both c2's a.rs and c4's b.rs stand: verify succeeds.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c4",
               "confirm_fix_paths": ["src/a.rs", "src/b.rs"]}),
    )
    .expect("verify at c4");
}

/// `watch_paths` validation rejects directory (`040000 tree`) entries, which
/// `diff-tree -r` never emits, while accepting blobs (`100644`, `100755`),
/// symlinks (`120000`), and submodules (`160000 commit`).
#[test]
fn a_directory_watch_path_is_refused_while_leaf_entries_are_accepted() {
    let dir = Scratch::new("scope-dir-watch");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.trees
        .insert(("c1", "src/a.rs"), "100644 blob aaa\tsrc/a.rs");
    env.trees
        .insert(("c2", "src/a.rs"), "100644 blob a22\tsrc/a.rs");
    env.trees.insert(("c2", "src"), "040000 tree ddd\tsrc");
    env.trees
        .insert(("c2", "src/b.rs"), "100644 blob b22\tsrc/b.rs");
    env.trees
        .insert(("c2", "bin/run"), "100755 blob e22\tbin/run");
    env.trees
        .insert(("c2", "src/link"), "120000 blob l22\tsrc/link");
    env.trees
        .insert(("c2", "vendor/sub"), "160000 commit s22\tvendor/sub");
    run_env(&mut s, &env, "rev", Reviewer, finding("Tree")).expect("finding");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix");
    round(&mut s, "c1", "c3", "m1");
    let err = run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c2",
               "confirm_fix_paths": ["src/a.rs", "src"]}),
    )
    .expect_err("directory watch path refused");
    assert_eq!(err.code(), Some("entry.bad_op"));
    assert_eq!(err.data()["field"], "confirm_fix_paths");
    assert_eq!(err.data()["path"], "src");
    assert_eq!(err.data()["commit"], json!(sha("c2")));
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F1", "at": "c2",
               "confirm_fix_paths": ["src/a.rs", "src/b.rs", "bin/run", "src/link", "vendor/sub"]}),
    )
    .expect("blobs, symlinks and submodules accepted");
    let f1 = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(
        f1.data["verified"]["watch_paths"],
        json!(["bin/run", "src/b.rs", "src/link", "vendor/sub"])
    );
}

/// Review 1's F2 (R3 across builds): narrowed fix scope writes require
/// Schema "9", so pre-scope Schema "8" binaries cannot open a protected
/// store or run legacy `repoint` against narrowed findings.
#[test]
fn narrowed_fix_scope_writes_require_schema_9_and_older_builds_refuse_protected_store() {
    use crate::store::{SCHEMA_VERSION, StoreError, Upgrade};
    use rusqlite::OptionalExtension;

    assert_eq!(SCHEMA_VERSION, "10");
    let dir = Scratch::new("scope-schema-9");
    let db = dir.0.join("mdkg").join("coord.sqlite");
    let mut s = Store::open_with(&db, 1_000, Upgrade::Allow).expect("open schema 10");
    let mut env = Fake::new();
    env.parents.insert("a2", Some("e1"));
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("a2", vec!["src/b.rs"]);
    for c in ["c2", "a2"] {
        env.tree_ids.insert(c, "e2");
        env.trees
            .insert((c, "src/a.rs"), "100644 blob a22\tsrc/a.rs");
        env.trees
            .insert((c, "src/b.rs"), "100644 blob b22\tsrc/b.rs");
    }
    run_env(&mut s, &env, "rev", Reviewer, finding("Scoped")).expect("F1");

    // A store at Schema "8" refuses narrowed fix writes both at the
    // transaction schema check and inside `mark_narrowed`, writing nothing.
    s.conn
        .execute("UPDATE meta SET value = '8' WHERE key = 'schema'", [])
        .expect("stamp 8");
    let err = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect_err("schema 8 refuses entry write");
    assert!(
        matches!(err, EntryError::Store(StoreError::BadMeta(ref m)) if m.contains("\"8\"")),
        "expected BadMeta(schema \"8\"), got {err:?}"
    );
    {
        let a = node(NODE_A);
        let o = op(json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}));
        let tx = s.conn.transaction().expect("raw tx");
        let err = super::apply::apply_in(
            &tx,
            &Change {
                op: &o,
                actor: "wrk",
                class: Worker,
                node: Some(&a),
                message: None,
                turn: Some("turn-1"),
                now_ms: 5,
            },
            &env,
        )
        .expect_err("mark_narrowed refuses schema 8");
        assert!(
            matches!(err, EntryError::Store(StoreError::BadMeta(ref m)) if m.contains("\"8\"")),
            "expected BadMeta(schema \"8\"), got {err:?}"
        );
    }
    let marker: Option<String> = s
        .conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [super::fixes::NARROWED_SCOPE_META],
            |r| r.get(0),
        )
        .optional()
        .expect("meta");
    assert_eq!(marker, None, "refused write must not set marker");
    drop(s);

    // Reopening a Schema "8" store with Upgrade::Allow upgrades it to "10"
    // with a backup copy and permits narrowed scope writes.
    let mut s = Store::open_with(&db, 1_000, Upgrade::Allow).expect("upgrade 8->10");
    let schema: String = s
        .conn
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get(0)
        })
        .expect("schema");
    assert_eq!(schema, "10");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix on schema 10");
    let marker: String = s
        .conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [super::fixes::NARROWED_SCOPE_META],
            |r| r.get(0),
        )
        .expect("narrowed marker on schema 10");
    assert_eq!(marker, "1");
    let before = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");

    // Cross-version refusal: a store one schema ahead of an opener's build
    // (standing in for a pre-scope Schema "8" binary opening this Schema "9"
    // store) is refused on open AND on in-transaction `repoint`, leaving the
    // narrowed finding untouched.
    s.conn
        .execute("UPDATE meta SET value = '11' WHERE key = 'schema'", [])
        .expect("stamp newer");
    match Store::open_with(&db, 1_000, Upgrade::Allow) {
        Err(StoreError::Schema(v)) => assert_eq!(v, "11"),
        Err(other) => panic!("expected Schema(11), got {other:?}"),
        Ok(_) => panic!("older build opened a newer protected store"),
    }
    let err = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "a2", "repoint": "c2"}),
    )
    .expect_err("older handle must not repoint a newer protected store");
    assert!(
        matches!(err, EntryError::Store(StoreError::Schema(ref v)) if v == "11"),
        "expected Schema(11), got {err:?}"
    );
    let after = load(&s.conn, &node(NODE_A).uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(after, before, "refused cross-version repoint wrote nothing");
}

/// `entry fix` refusals across every refusal code leave the
/// ledger sequence, entries, entry_events, log head, and `meta` marker
/// strictly unchanged — including inside a direct `apply_in` transaction
/// where `--path` is combined with a later failing check (`--commit` or
/// `--supersede`).
#[test]
fn entry_fix_refusals_leave_ledger_and_meta_unchanged_atomically() {
    use rusqlite::OptionalExtension;

    let dir = Scratch::new("fb2-fix-atomic");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("c3", vec!["src/b.rs"]);
    env.paths.insert("a2", vec!["src/b.rs"]);
    env.parents.insert("a2", Some("e1"));
    for c in ["c2", "a2", "c3"] {
        env.trees
            .insert((c, "src/a.rs"), "100644 blob a22\tsrc/a.rs");
        env.trees
            .insert((c, "src/b.rs"), "100644 blob b22\tsrc/b.rs");
    }
    env.tree_ids.insert("c2", "t2");
    env.tree_ids.insert("a2", "t2");
    env.tree_ids.insert("c3", "t3");

    run_env(&mut s, &env, "rev", Reviewer, finding("Open one")).expect("F1");
    run_env(&mut s, &env, "rev", Reviewer, finding("Will verify")).expect("F2");
    run_env(&mut s, &env, "rev", Reviewer, finding("Will reopen")).expect("F3");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "add", "kind": "question", "title": "Not a finding"}),
    )
    .expect("Q1");
    round(&mut s, "c1", "c3", "m1");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c2"}),
    )
    .expect("fix F2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "verify", "entry": "F2", "at": "c3"}),
    )
    .expect("verify F2");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F3", "sha": "c2"}),
    )
    .expect("fix F3");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F3", "at": "c3"}),
    )
    .expect("reopen F3");

    let node_a = node(NODE_A);
    let snapshot = |s: &Store| {
        let entries = s
            .entries(&node_a.uuid, &Filter::default())
            .expect("entries");
        let upto = s.ledger_upto(&node_a.uuid).expect("upto");
        let log_head = crate::log::head(&s.conn).expect("log head");
        let narrowed: Option<String> = s
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [super::fixes::NARROWED_SCOPE_META],
                |r| r.get(0),
            )
            .optional()
            .expect("meta");
        (entries, upto, log_head, narrowed)
    };

    // 1. Direct `apply_in` atomicity: `--path` + later refusal must NOT write
    // `meta.narrowed_fix_scope` into the open transaction before returning Err.
    for (label, actor, class, body, want_code) in [
        (
            "path + unknown commit",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"], "commits": ["deadbeef"]}),
            "entry.unknown_commit",
        ),
        (
            "path + supersede on open finding",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"], "supersede": true}),
            "entry.bad_transition",
        ),
        (
            "path + supersede by non-fixer",
            "w2",
            Worker,
            json!({"op": "fix", "entry": "F3", "sha": "c2", "paths": ["src/a.rs"], "supersede": true}),
            "entry.not_allowed",
        ),
        (
            "path not changed by sha",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/untouched.rs"]}),
            "entry.bad_op",
        ),
    ] {
        let before = snapshot(&s);
        let parsed = op(body);
        {
            let tx = s.conn.transaction().expect("raw tx");
            let err = super::apply::apply_in(
                &tx,
                &Change {
                    op: &parsed,
                    actor,
                    class,
                    node: Some(&node_a),
                    message: None,
                    turn: None,
                    now_ms: 10,
                },
                &env,
            )
            .expect_err(label);
            assert_eq!(err.code(), Some(want_code), "{label}: {err:?}");
            // Even BEFORE rolling back `tx`, `apply_in` must not have dirtied `meta`.
            let marker: Option<String> = tx
                .query_row(
                    "SELECT value FROM meta WHERE key = ?1",
                    [super::fixes::NARROWED_SCOPE_META],
                    |r| r.get(0),
                )
                .optional()
                .expect("meta in tx");
            assert_eq!(marker, None, "{label}: apply_in wrote narrowed marker");
        }
        assert_eq!(snapshot(&s), before, "{label}: store changed");
    }

    // 2. Full negative matrix across Store::entry_apply_each (and entry_apply):
    // every refusal code leaves sequence, entries, log head, and meta unchanged.
    let cases: Vec<(&str, &str, Class, Value, &str)> = vec![
        (
            "reviewer class refused",
            "rev",
            Reviewer,
            json!({"op": "fix", "entry": "F1", "sha": "c2"}),
            "entry.not_allowed",
        ),
        (
            "other class refused",
            "observer",
            Other,
            json!({"op": "fix", "entry": "F1", "sha": "c2"}),
            "entry.not_allowed",
        ),
        (
            "non-fixer supersede refused",
            "w2",
            Worker,
            json!({"op": "fix", "entry": "F3", "sha": "c2", "supersede": true}),
            "entry.not_allowed",
        ),
        (
            "non-fixer repoint refused",
            "w2",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "a2", "repoint": "c2"}),
            "entry.not_allowed",
        ),
        (
            "non-finding entry refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "Q1", "sha": "c2"}),
            "entry.bad_transition",
        ),
        (
            "verified finding refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "c3"}),
            "entry.bad_transition",
        ),
        (
            "supersede on open finding refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "supersede": true}),
            "entry.bad_transition",
        ),
        (
            "repoint on open finding refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "a2", "repoint": "c2"}),
            "entry.bad_transition",
        ),
        (
            "repoint tree differs refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "c3", "repoint": "c2"}),
            "entry.bad_transition",
        ),
        (
            "repoint not a fix commit refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "a2", "repoint": "c1"}),
            "entry.bad_transition",
        ),
        (
            "repoint same commit refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "c2", "repoint": "c2"}),
            "entry.bad_transition",
        ),
        (
            "unknown primary sha refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "ff"}),
            "entry.unknown_commit",
        ),
        (
            "unknown additional commit refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["ff"]}),
            "entry.unknown_commit",
        ),
        (
            "unknown repoint sha refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "ff", "repoint": "c2"}),
            "entry.unknown_commit",
        ),
        (
            "path not changed by sha refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/missing.rs"]}),
            "entry.bad_op",
        ),
        (
            "repoint with commits refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "a2", "repoint": "c2", "commits": ["c3"]}),
            "entry.bad_op",
        ),
        (
            "repoint with paths refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "a2", "repoint": "c2", "paths": ["src/a.rs"]}),
            "entry.bad_op",
        ),
        (
            "repoint with supersede refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F2", "sha": "a2", "repoint": "c2", "supersede": true}),
            "entry.bad_op",
        ),
        (
            "unknown entry refused",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F99", "sha": "c2"}),
            "entry.not_found",
        ),
        (
            "unknown node refused",
            "wrk",
            Worker,
            json!({"op": "fix", "node": "unknown-node", "entry": "F1", "sha": "c2"}),
            "node.not_found",
        ),
    ];

    for (label, actor, class, body, want_code) in cases {
        let before = snapshot(&s);
        let parsed = op(body);
        let change = Change {
            op: &parsed,
            actor,
            class,
            node: Some(&node_a),
            message: None,
            turn: None,
            now_ms: 11,
        };
        let mut outcomes = s.entry_apply_each(&[change], &env).expect("apply_each");
        let err = outcomes.pop().expect("one outcome").expect_err(label);
        assert_eq!(err.code(), Some(want_code), "{label}: {err:?}");
        assert_eq!(snapshot(&s), before, "{label}: ledger mutated on refusal");
    }

    // Person inside a running turn (and an unclassed actor) are refused with
    // `entry.not_allowed` and write nothing.
    let mut classed = Classed::new();
    classed.turning.push("human:alice");
    let before = snapshot(&s);
    let err = run_env(
        &mut s,
        &classed,
        "human:alice",
        Person,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect_err("person in turn");
    assert_eq!(err.code(), Some("entry.not_allowed"));
    assert_eq!(
        snapshot(&s),
        before,
        "person-in-turn refusal mutated ledger"
    );

    classed.unclassed = true;
    let before = snapshot(&s);
    let err = run_env(
        &mut s,
        &classed,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect_err("unclassed actor");
    assert_eq!(err.code(), Some("entry.not_allowed"));
    assert_eq!(snapshot(&s), before, "unclassed refusal mutated ledger");
}

/// Retrying an authorized `entry fix` with the exact same request
/// is idempotent (at most one effective fix entry for that round and finding,
/// zero additional events or log records), while any non-identical request on
/// the fixed finding is refused with `entry.bad_transition` and zero writes.
#[test]
fn entry_fix_idempotent_retry_records_at_most_one_effective_fix() {
    let dir = Scratch::new("fb2-fix-idempotent");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("c3", vec!["src/b.rs"]);
    env.paths.insert("e1", vec!["src/a.rs"]);
    run_env(&mut s, &env, "rev", Reviewer, finding("Fix once")).expect("F1");
    round(&mut s, "c1", "c3", "m1");

    let fix_req = json!({
        "op": "fix", "entry": "F1", "sha": "c2",
        "commits": ["c3"], "paths": ["src/a.rs"],
    });
    let first = run_env(&mut s, &env, "wrk", Worker, fix_req.clone()).expect("first fix");
    assert_eq!(first.changed.len(), 1);
    assert_eq!(first.existing, None);

    let node_a = node(NODE_A);
    let history_before = s.entry_history(&node_a.uuid, "F1").expect("history");
    let upto_before = s.ledger_upto(&node_a.uuid).expect("upto");
    let log_before = crate::log::head(&s.conn).expect("log head");
    let entry_before = load(&s.conn, &node_a.uuid, "F1")
        .expect("load")
        .expect("F1");

    // Exact retry by the same authorized actor succeeds as an idempotent no-op.
    let retry = run_env(&mut s, &env, "wrk", Worker, fix_req.clone()).expect("idempotent retry");
    assert!(retry.changed.is_empty(), "retry must write nothing");
    assert_eq!(
        retry.existing.as_deref(),
        Some(entry_before.path().as_str())
    );
    assert_eq!(
        s.entry_history(&node_a.uuid, "F1").expect("history"),
        history_before
    );
    assert_eq!(s.ledger_upto(&node_a.uuid).expect("upto"), upto_before);
    assert_eq!(crate::log::head(&s.conn).expect("log head"), log_before);
    assert_eq!(
        load(&s.conn, &node_a.uuid, "F1")
            .expect("load")
            .expect("F1"),
        entry_before
    );

    // Non-identical requests on the fixed finding are refused and write nothing.
    for (label, actor, class, body, want_code) in [
        (
            "unauthorized retry",
            "rev",
            Reviewer,
            fix_req.clone(),
            "entry.not_allowed",
        ),
        (
            "different actor",
            "w2",
            Worker,
            fix_req.clone(),
            "entry.bad_transition",
        ),
        (
            "different primary sha",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c3", "commits": ["c3"], "paths": ["src/a.rs"]}),
            "entry.bad_transition",
        ),
        (
            "missing additional commit",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
            "entry.bad_transition",
        ),
        (
            "missing declared path",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["c3"]}),
            "entry.bad_transition",
        ),
        (
            "different declared path",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["c3"], "paths": ["src/b.rs"]}),
            "entry.bad_transition",
        ),
        (
            "mismatched supersede flag",
            "wrk",
            Worker,
            json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["c3"], "paths": ["src/a.rs"], "supersede": true}),
            "entry.bad_transition",
        ),
    ] {
        let err = run_env(&mut s, &env, actor, class, body).expect_err(label);
        assert_eq!(err.code(), Some(want_code), "{label}: {err:?}");
        assert_eq!(
            s.ledger_upto(&node_a.uuid).expect("upto"),
            upto_before,
            "{label}"
        );
        assert_eq!(
            crate::log::head(&s.conn).expect("log head"),
            log_before,
            "{label}"
        );
    }

    // Reopen and supersede in round 2: retrying the supersede is idempotent,
    // while retrying round 1's fix is refused.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen");
    let sup_req = json!({
        "op": "fix", "entry": "F1", "sha": "e1",
        "paths": ["src/a.rs"], "supersede": true,
    });
    let sup = run_env(&mut s, &env, "wrk", Worker, sup_req.clone()).expect("supersede");
    assert_eq!(sup.changed.len(), 1);
    let upto_r2 = s.ledger_upto(&node_a.uuid).expect("upto r2");
    let hist_r2 = s.entry_history(&node_a.uuid, "F1").expect("hist r2");
    let sup_retry = run_env(&mut s, &env, "wrk", Worker, sup_req).expect("supersede retry");
    assert!(sup_retry.changed.is_empty());
    assert_eq!(s.ledger_upto(&node_a.uuid).expect("upto"), upto_r2);
    assert_eq!(s.entry_history(&node_a.uuid, "F1").expect("hist"), hist_r2);
    // Count effective fix/supersede events across the two rounds: exactly 2 (1 per round).
    let fix_ops: Vec<&str> = hist_r2
        .iter()
        .filter(|ev| matches!(ev.op.as_str(), "fix" | "supersede"))
        .map(|ev| ev.op.as_str())
        .collect();
    assert_eq!(fix_ops, vec!["fix", "supersede"]);
    // Round 1's request no longer matches round 2's effective fix.
    let err = run_env(&mut s, &env, "wrk", Worker, fix_req).expect_err("stale round 1 retry");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    assert_eq!(s.ledger_upto(&node_a.uuid).expect("upto"), upto_r2);
}

/// FB-2 S-M1 (R3): a delayed retry of a prior fix or supersede commit cannot
/// silently undo a reopen or strip `superseded_commits`, while a genuine new
/// fix commit succeeds.
#[test]
fn entry_fix_stale_retry_cannot_undo_reopen() {
    let dir = Scratch::new("fb2-stale-reopen");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.parents.insert("e2", Some("e1"));
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("e1", vec!["src/a.rs"]);
    env.paths.insert("e2", vec!["src/a.rs"]);
    run_env(&mut s, &env, "rev", Reviewer, finding("Reopened fix")).expect("F1");
    round(&mut s, "c1", "c3", "m1");
    let node_a = node(NODE_A);

    let fix_c2 = json!({"op": "fix", "entry": "F1", "sha": "c2"});
    run_env(&mut s, &env, "wrk", Worker, fix_c2.clone()).expect("fix c2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen 1");

    // Ordinary replay while reopened must refuse with zero writes.
    let before = (
        s.ledger_upto(&node_a.uuid).expect("upto"),
        crate::log::head(&s.conn).expect("log"),
        load(&s.conn, &node_a.uuid, "F1")
            .expect("load")
            .expect("F1"),
    );
    let err = run_env(&mut s, &env, "wrk", Worker, fix_c2.clone()).expect_err("stale fix c2");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    assert_eq!(
        (
            s.ledger_upto(&node_a.uuid).expect("upto"),
            crate::log::head(&s.conn).expect("log"),
            load(&s.conn, &node_a.uuid, "F1")
                .expect("load")
                .expect("F1"),
        ),
        before
    );

    // Supersede with e1, then reopen again: neither prior c2 nor e1 (with or
    // without `--supersede`) may undo the reopen or strip `superseded_commits`.
    let sup_e1 = json!({"op": "fix", "entry": "F1", "sha": "e1", "supersede": true});
    run_env(&mut s, &env, "wrk", Worker, sup_e1.clone()).expect("supersede e1");
    round(&mut s, "c1", "e1", "m2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "e1"}),
    )
    .expect("reopen 2");
    let before2 = (
        s.ledger_upto(&node_a.uuid).expect("upto"),
        crate::log::head(&s.conn).expect("log"),
        load(&s.conn, &node_a.uuid, "F1")
            .expect("load")
            .expect("F1"),
    );
    assert_eq!(before2.2.state, "reopened");
    assert_eq!(before2.2.get_strs("superseded_commits"), vec![sha("c2")]);

    for (label, req) in [
        ("stale superseded c2", fix_c2),
        (
            "stale fix e1",
            json!({"op": "fix", "entry": "F1", "sha": "e1"}),
        ),
        ("stale supersede e1", sup_e1),
    ] {
        let err = run_env(&mut s, &env, "wrk", Worker, req).expect_err(label);
        assert_eq!(err.code(), Some("entry.bad_transition"), "{label}");
        assert_eq!(
            (
                s.ledger_upto(&node_a.uuid).expect("upto"),
                crate::log::head(&s.conn).expect("log"),
                load(&s.conn, &node_a.uuid, "F1")
                    .expect("load")
                    .expect("F1"),
            ),
            before2,
            "{label}: mutated ledger"
        );
    }

    // A genuine new commit succeeds and transitions F1 back to `fixed`.
    let applied = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "e2"}),
    )
    .expect("new fix e2");
    assert_eq!(applied.changed.len(), 1);
    let f1 = load(&s.conn, &node_a.uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "fixed");
    assert_eq!(f1.get_strs("superseded_commits"), vec![sha("c2")]);
}

/// FB-2 S-M2 (R3): idempotent retry compares against the latest fix event's
/// own requested `--path` arguments rather than inherited `fix_declared_paths`.
#[test]
fn entry_fix_idempotent_retry_tracks_latest_request_paths_not_inherited() {
    let dir = Scratch::new("fb2-inherited-paths");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("e1", vec!["src/a.rs", "src/b.rs"]);
    run_env(&mut s, &env, "rev", Reviewer, finding("Path scope")).expect("F1");
    run_env(&mut s, &env, "rev", Reviewer, finding("Supersede path")).expect("F2");
    round(&mut s, "c1", "c3", "m1");
    let node_a = node(NODE_A);

    // F1: fix at c2 with --path src/a.rs -> reopen -> fix at c2 AGAIN with a
    // new secondary commit e1 and NO --path (so declared_paths(c2) stays
    // non-empty while the latest fix event requested no paths).
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix F1 c2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen F1");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["e1"]}),
    )
    .expect("fix F1 c2+e1 without paths");

    let before = (
        s.ledger_upto(&node_a.uuid).expect("upto"),
        crate::log::head(&s.conn).expect("log"),
        load(&s.conn, &node_a.uuid, "F1")
            .expect("load")
            .expect("F1"),
    );
    // Inherited scope on c2 survives on the finding.
    assert_eq!(
        before.2.data["fix_declared_paths"][sha("c2")],
        json!(["src/a.rs"])
    );

    // Exact pathless retry on c2+e1 succeeds as an idempotent no-op.
    let retry = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["e1"]}),
    )
    .expect("exact retry without paths");
    assert!(retry.changed.is_empty());
    assert_eq!(retry.existing.as_deref(), Some(before.2.path().as_str()));
    assert_eq!(
        (
            s.ledger_upto(&node_a.uuid).expect("upto"),
            crate::log::head(&s.conn).expect("log"),
            load(&s.conn, &node_a.uuid, "F1")
                .expect("load")
                .expect("F1"),
        ),
        before
    );

    // Retry passing the inherited `--path src/a.rs` must refuse with zero writes.
    let err = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["e1"], "paths": ["src/a.rs"]}),
    )
    .expect_err("mismatched path retry");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    assert_eq!(
        (
            s.ledger_upto(&node_a.uuid).expect("upto"),
            crate::log::head(&s.conn).expect("log"),
            load(&s.conn, &node_a.uuid, "F1")
                .expect("load")
                .expect("F1"),
        ),
        before
    );

    // F2: fix at c2 with --path src/a.rs -> reopen -> supersede at c2 with NO --path.
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c2", "paths": ["src/a.rs"]}),
    )
    .expect("fix F2 c2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F2", "at": "c3"}),
    )
    .expect("reopen F2");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c2", "supersede": true}),
    )
    .expect("supersede F2 c2 without paths");
    let before_f2 = (
        s.ledger_upto(&node_a.uuid).expect("upto"),
        crate::log::head(&s.conn).expect("log"),
    );
    let sup_retry = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c2", "supersede": true}),
    )
    .expect("exact supersede retry");
    assert!(sup_retry.changed.is_empty());
    assert_eq!(
        (
            s.ledger_upto(&node_a.uuid).expect("upto"),
            crate::log::head(&s.conn).expect("log"),
        ),
        before_f2
    );
    let err = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F2", "sha": "c2", "paths": ["src/a.rs"], "supersede": true}),
    )
    .expect_err("supersede path mismatch");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    assert_eq!(
        (
            s.ledger_upto(&node_a.uuid).expect("upto"),
            crate::log::head(&s.conn).expect("log"),
        ),
        before_f2
    );
}

/// FB-2 S-m1: in `entry_apply_each`, a typed refusal rolls back only its
/// savepoint while earlier/later valid rows commit, whereas a fatal non-coded
/// store error aborts the entire batch including earlier successful rows.
#[test]
fn entry_apply_each_isolates_typed_refusals_and_aborts_on_fatal_store_error() {
    let dir = Scratch::new("fb2-apply-each-batch");
    let mut s = dir.store();
    let env = Fake::new();
    for title in ["F1", "F2", "F3", "F4", "F5"] {
        run_env(&mut s, &env, "rev", Reviewer, finding(title)).expect(title);
    }
    let node_a = node(NODE_A);

    // (a) Typed refusal AFTER an in-op SQLite write rolls back only row 2's
    // savepoint (round V1 transition + log record disappear), while rows 1
    // and 3 commit cleanly.
    round(&mut s, "c1", "c3", "m1");
    let v1_hist_before = s.entry_history(&node_a.uuid, "V1").expect("V1 hist");
    let op1 = op(json!({"op": "fix", "entry": "F1", "sha": "c2"}));
    // `review.complete` transitions V1 -> closed & logs `entry.change`, then
    // refuses because scoped finding F2 is still `open`.
    let op2 = op(json!({
        "op": "review.complete",
        "round": "V1",
        "range": "c1..c3",
        "verdict": "clean",
        "confirm_fix_paths": ["F2:src/a.rs"],
    }));
    let op3 = op(json!({"op": "fix", "entry": "F3", "sha": "c2"}));
    let batch1 = [
        Change {
            op: &op1,
            actor: "wrk",
            class: Worker,
            node: Some(&node_a),
            message: None,
            turn: None,
            now_ms: 10,
        },
        Change {
            op: &op2,
            actor: "rev",
            class: Reviewer,
            node: Some(&node_a),
            message: None,
            turn: None,
            now_ms: 10,
        },
        Change {
            op: &op3,
            actor: "wrk",
            class: Worker,
            node: Some(&node_a),
            message: None,
            turn: None,
            now_ms: 10,
        },
    ];
    let outcomes = s.entry_apply_each(&batch1, &env).expect("mixed batch");
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes[0].is_ok());
    assert_eq!(
        outcomes[1].as_ref().expect_err("row 2").code(),
        Some("entry.bad_transition")
    );
    assert!(outcomes[2].is_ok());
    assert_eq!(
        load(&s.conn, &node_a.uuid, "F1").unwrap().unwrap().state,
        "fixed"
    );
    assert_eq!(
        load(&s.conn, &node_a.uuid, "F2").unwrap().unwrap().state,
        "open"
    );
    assert_eq!(
        load(&s.conn, &node_a.uuid, "F3").unwrap().unwrap().state,
        "fixed"
    );
    assert_eq!(
        load(&s.conn, &node_a.uuid, "V1").unwrap().unwrap().state,
        "requested",
        "rolled-back review.complete must leave V1 requested"
    );
    assert_eq!(
        s.entry_history(&node_a.uuid, "V1").expect("V1 hist after"),
        v1_hist_before,
        "rolled-back review.complete must leave zero history rows"
    );
    let complete_logs: i64 = s
        .conn
        .query_row(
            "SELECT COUNT(*) FROM log WHERE record LIKE '%\"review.complete\"%'",
            [],
            |r| r.get(0),
        )
        .expect("log count");
    assert_eq!(
        complete_logs, 0,
        "rolled-back savepoint must leave zero review.complete log records"
    );

    // (b) Fatal non-coded SQLite error on row 2 aborts the entire batch,
    // rolling back row 1's committed savepoint as well.
    s.conn
        .execute_batch(
            "CREATE TEMP TRIGGER fail_f5 BEFORE UPDATE ON entries
             WHEN NEW.entry_id = 'F5'
             BEGIN SELECT RAISE(ABORT, 'injected store failure'); END;",
        )
        .expect("trigger");
    let before = (
        s.ledger_upto(&node_a.uuid).expect("upto"),
        crate::log::head(&s.conn).expect("log"),
    );
    let op4 = op(json!({"op": "fix", "entry": "F4", "sha": "c2"}));
    let op5 = op(json!({"op": "fix", "entry": "F5", "sha": "c2"}));
    let batch2 = [
        Change {
            op: &op4,
            actor: "wrk",
            class: Worker,
            node: Some(&node_a),
            message: None,
            turn: None,
            now_ms: 11,
        },
        Change {
            op: &op5,
            actor: "wrk",
            class: Worker,
            node: Some(&node_a),
            message: None,
            turn: None,
            now_ms: 11,
        },
    ];
    let err = s
        .entry_apply_each(&batch2, &env)
        .expect_err("fatal store error aborts batch");
    assert_eq!(
        err.code(),
        None,
        "expected non-coded fatal store error: {err:?}"
    );
    assert_eq!(
        load(&s.conn, &node_a.uuid, "F4").unwrap().unwrap().state,
        "open",
        "row 1 must be rolled back on fatal batch error"
    );
    assert_eq!(
        load(&s.conn, &node_a.uuid, "F5").unwrap().unwrap().state,
        "open"
    );
    assert_eq!(
        (
            s.ledger_upto(&node_a.uuid).expect("upto"),
            crate::log::head(&s.conn).expect("log"),
        ),
        before
    );
}

/// Older supersede events lacking `body.fix_paths` still carry
/// their historical `fix_declared_paths` in `body.snapshot`; replaying an
/// earlier scoped supersede after a later supersede cleared the finding's
/// current `fix_declared_paths` must still be refused without stripping
/// `superseded_commits`.
#[test]
fn entry_fix_legacy_event_without_fix_paths_cannot_undo_reopen() {
    let dir = Scratch::new("fb2-legacy-snapshot-replay");
    let mut s = dir.store();
    let mut env = Fake::new();
    // Chain c1 -> c2 -> e1 -> e2 -> c3 so one round covers all reopens.
    env.parents.insert("e1", Some("c2"));
    env.parents.insert("e2", Some("e1"));
    env.parents.insert("c3", Some("e2"));
    env.paths.insert("c2", vec!["src/a.rs"]);
    env.paths.insert("e1", vec!["src/a.rs"]);
    env.paths.insert("e2", vec!["src/b.rs"]);
    run_env(&mut s, &env, "rev", Reviewer, finding("Legacy replay")).expect("F1");
    round(&mut s, "c1", "c3", "m1");
    let node_a = node(NODE_A);

    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2"}),
    )
    .expect("fix c2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen 1");
    let sup_e1 = json!({
        "op": "fix", "entry": "F1", "sha": "e1",
        "paths": ["src/a.rs"], "supersede": true,
    });
    run_env(&mut s, &env, "wrk", Worker, sup_e1.clone()).expect("supersede e1");

    // Strip `body.fix_paths` from the supersede(e1) log row to simulate a
    // pre-Fix-1 ledger record (retaining `body.snapshot.fix_declared_paths`).
    let log_seq: i64 = s
        .conn
        .query_row(
            "SELECT log_seq FROM entry_events WHERE node_uuid = ?1 AND entry_id = 'F1' AND op = 'supersede' ORDER BY seq DESC LIMIT 1",
            rusqlite::params![node_a.uuid],
            |r| r.get(0),
        )
        .expect("supersede log_seq");
    let raw: String = s
        .conn
        .query_row("SELECT record FROM log WHERE seq = ?1", [log_seq], |r| {
            r.get(0)
        })
        .expect("log record");
    let mut rec: Value = serde_json::from_str(&raw).expect("parse log record");
    rec["body"]
        .as_object_mut()
        .expect("body")
        .remove("fix_paths");
    assert_eq!(
        rec["body"]["snapshot"]["fix_declared_paths"][sha("e1")],
        json!(["src/a.rs"])
    );
    s.conn
        .execute(
            "UPDATE log SET record = ?1 WHERE seq = ?2",
            rusqlite::params![rec.to_string(), log_seq],
        )
        .expect("rewrite legacy log record");

    // Reopen, supersede with e2 (clearing current fix_declared_paths), reopen.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen 2");
    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "e2", "supersede": true}),
    )
    .expect("supersede e2");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen 3");

    let before = (
        s.ledger_upto(&node_a.uuid).expect("upto"),
        crate::log::head(&s.conn).expect("log"),
        load(&s.conn, &node_a.uuid, "F1")
            .expect("load")
            .expect("F1"),
    );
    assert!(before.2.data.get("fix_declared_paths").is_none());
    assert!(before.2.get_strs("superseded_commits").contains(&sha("e1")));

    // Delayed replay of the legacy pre-Fix-1 supersede(e1, paths: ["src/a.rs"])
    // must be refused with zero writes and keep e1 in `superseded_commits`.
    let err = run_env(&mut s, &env, "wrk", Worker, sup_e1).expect_err("legacy stale replay");
    assert_eq!(err.code(), Some("entry.bad_transition"));
    assert_eq!(
        (
            s.ledger_upto(&node_a.uuid).expect("upto"),
            crate::log::head(&s.conn).expect("log"),
            load(&s.conn, &node_a.uuid, "F1")
                .expect("load")
                .expect("F1"),
        ),
        before
    );
}

/// On a reopened multi-commit finding, an ordinary `fix` supplying a
/// new valid path scope for one already-declared commit succeeds while
/// retaining the other declared commits, whereas replaying a prior scope is
/// refused.
#[test]
fn entry_fix_reopened_allows_deliberate_ordinary_rescope_preserving_other_commits() {
    let dir = Scratch::new("fb2-ordinary-rescope");
    let mut s = dir.store();
    let mut env = Fake::new();
    env.paths.insert("c2", vec!["src/a.rs", "src/b.rs"]);
    env.paths.insert("c3", vec!["src/c.rs"]);
    run_env(&mut s, &env, "rev", Reviewer, finding("Multi-commit")).expect("F1");
    round(&mut s, "c1", "c3", "m1");
    let node_a = node(NODE_A);

    run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "commits": ["c3"], "paths": ["src/a.rs"]}),
    )
    .expect("initial multi-commit fix");
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen 1");

    // Deliberate ordinary re-scope of c2 to src/b.rs must succeed and retain c3.
    let rescoped = run_env(
        &mut s,
        &env,
        "wrk",
        Worker,
        json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/b.rs"]}),
    )
    .expect("ordinary re-scope of c2");
    assert_eq!(rescoped.changed.len(), 1);
    let f1 = load(&s.conn, &node_a.uuid, "F1")
        .expect("load")
        .expect("F1");
    assert_eq!(f1.state, "fixed");
    assert_eq!(f1.get_strs("fix_commits"), vec![sha("c2"), sha("c3")]);
    assert_eq!(
        f1.data["fix_declared_paths"][sha("c2")],
        json!(["src/b.rs"])
    );

    // Reopen again: replaying the previous scope (src/b.rs) or empty-path c2 is refused.
    run_env(
        &mut s,
        &env,
        "rev",
        Reviewer,
        json!({"op": "reopen", "entry": "F1", "at": "c3"}),
    )
    .expect("reopen 2");
    let before = (
        s.ledger_upto(&node_a.uuid).expect("upto"),
        crate::log::head(&s.conn).expect("log"),
    );
    for (label, req) in [
        (
            "replay current scope",
            json!({"op": "fix", "entry": "F1", "sha": "c2", "paths": ["src/b.rs"]}),
        ),
        (
            "replay pathless c2",
            json!({"op": "fix", "entry": "F1", "sha": "c2"}),
        ),
    ] {
        let err = run_env(&mut s, &env, "wrk", Worker, req).expect_err(label);
        assert_eq!(err.code(), Some("entry.bad_transition"), "{label}");
        assert_eq!(
            (
                s.ledger_upto(&node_a.uuid).expect("upto"),
                crate::log::head(&s.conn).expect("log"),
            ),
            before,
            "{label}"
        );
    }
}

/// `Store::open_fix_preflight` preserves `UpgradeRefused`,
/// `UpgradeHeld`, and `UpgradeManaged` without mutating the store, and
/// recovers a hot rollback journal on a `0o600` `RecoveryCopy` beside the
/// store (cleaned up on drop) leaving live store + `-journal` byte-identical.
#[test]
fn open_fix_preflight_preserves_upgrade_policies_and_recovers_hot_journal_on_0600_copy() {
    use crate::store::{StoreError, Upgrade};
    use std::os::unix::fs::PermissionsExt;

    let dir = Scratch::new("fb2-preflight-policies");
    let db = dir.0.join("coord.sqlite");
    let mut s = Store::open_with(&db, 100, Upgrade::Allow).expect("open");
    let env = Fake::new();
    run_env(&mut s, &env, "rev", Reviewer, finding("Policy check")).expect("F1");
    drop(s);

    // 1. Downgrade to Schema 8 and verify Refuse, Held, and Managed policies.
    {
        let raw = rusqlite::Connection::open(&db).expect("raw");
        raw.execute_batch(
            "DROP TABLE IF EXISTS session_boot_dispositions;
             DROP INDEX IF EXISTS queue_items_due;
             DROP INDEX IF EXISTS queue_items_due_all;
             UPDATE meta SET value = '8' WHERE key = 'schema';
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .expect("downgrade");
    }
    let db_before = std::fs::read(&db).expect("read s8");
    let recover_files = |d: &std::path::Path| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(d)
            .expect("read_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.contains(".recover-"))
            })
            .collect()
    };

    assert!(matches!(
        Store::open_fix_preflight(&db, 100, Upgrade::Refuse),
        Err(StoreError::UpgradeRefused { .. })
    ));
    assert!(matches!(
        Store::open_fix_preflight(&db, 100, Upgrade::Held),
        Err(StoreError::UpgradeHeld { .. })
    ));
    let local_cfg = dir.0.join("config.local.json");
    std::fs::write(&local_cfg, r#"{"coordination":{"store":{"managed":true}}}"#).expect("cfg");
    assert!(matches!(
        Store::open_fix_preflight(&db, 100, Upgrade::Standalone),
        Err(StoreError::UpgradeManaged { .. })
    ));
    assert_eq!(std::fs::read(&db).expect("read s8 after"), db_before);
    assert!(recover_files(&dir.0).is_empty());
    std::fs::remove_file(&local_cfg).expect("rm cfg");

    // 2. Restore Schema 9 and synthesize a real hot rollback journal.
    let s = Store::open_with(&db, 100, Upgrade::Allow).expect("re-upgrade");
    drop(s);
    let src = dir.0.join("src.sqlite");
    std::fs::copy(&db, &src).expect("copy src");
    let writer = rusqlite::Connection::open(&src).expect("writer");
    writer
        .pragma_update(None, "journal_mode", "DELETE")
        .expect("delete mode");
    writer
        .execute_batch("PRAGMA cache_size=1; BEGIN IMMEDIATE;")
        .expect("begin");
    for seq in 0..200_i64 {
        writer
            .execute(
                "INSERT INTO events(seq, event) VALUES (?1, ?2)",
                rusqlite::params![seq, "x".repeat(4000)],
            )
            .expect("spill");
    }
    let journal = dir.0.join("coord.sqlite-journal");
    std::fs::copy(&src, &db).expect("copy crashed db");
    std::fs::copy(dir.0.join("src.sqlite-journal"), &journal).expect("copy crashed journal");
    writer.execute_batch("ROLLBACK;").expect("rollback");
    drop(writer);
    let _ = std::fs::remove_file(&src);
    let _ = std::fs::remove_file(dir.0.join("coord.sqlite-wal"));
    let _ = std::fs::remove_file(dir.0.join("coord.sqlite-shm"));

    let hot_db_before = std::fs::read(&db).expect("read hot db");
    let hot_journal_before = std::fs::read(&journal).expect("read hot journal");
    assert!(!hot_journal_before.is_empty());
    assert!(matches!(
        Store::open_read_only(&db),
        Err(StoreError::ReadRecoveryRequired(_))
    ));

    // Preflight opens on a `0o600` RecoveryCopy beside `db`, never mutating
    // the live store, and removes the recovery copy on drop.
    {
        let pre = Store::open_fix_preflight(&db, 100, Upgrade::Standalone)
            .expect("hot preflight")
            .expect("some");
        let copies = recover_files(&dir.0);
        let main_copy = copies
            .iter()
            .find(|p| p.to_string_lossy().ends_with(".sqlite"))
            .expect("recovery copy beside store");
        let mode = std::fs::metadata(main_copy)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "recovery copy must be owner-only 0o600");
        let node_a = node(NODE_A);
        let parsed = op(json!({"op": "fix", "entry": "F1", "sha": "c2"}));
        let ch = Change {
            op: &parsed,
            actor: "rev",
            class: Reviewer,
            node: Some(&node_a),
            message: None,
            turn: None,
            now_ms: 20,
        };
        let outcomes = pre
            .store
            .entry_preflight_fix(&[ch], &env)
            .expect("preflight")
            .expect("refused");
        assert_eq!(
            outcomes[0].as_ref().expect_err("rev refused").code(),
            Some("entry.not_allowed")
        );
    }
    assert!(
        recover_files(&dir.0).is_empty(),
        "recovery copy must be removed after preflight drops"
    );
    assert_eq!(std::fs::read(&db).expect("hot db after"), hot_db_before);
    assert_eq!(
        std::fs::read(&journal).expect("hot journal after"),
        hot_journal_before
    );
}
