//! Real ledger transitions. Small synthetic Git histories keep every
//! event on the same clock tick, so timing must use sequence numbers.
use super::*;
use crate::entries::{Change, GateQuery, RangeCommits, ReflogMoves, op::Op, rounds::RoundKind};
use crate::ledger::NodeLink;
use crate::store::Store;
use serde_json::json;
use std::collections::BTreeMap;

const TASK: &str = "task-0192f3a4-0000-7000-8000-000000000401";

fn sha(i: u8) -> String {
    format!("{i:040x}")
}
fn num(s: &str) -> u8 {
    u8::from_str_radix(s, 16).unwrap()
}

struct Git {
    parents: BTreeMap<u8, Vec<u8>>,
    paths: BTreeMap<u8, &'static str>,
    parent_paths: BTreeMap<(u8, u8), &'static str>,
    tips: Vec<u8>,
    severity: &'static str,
    broken: bool,
    dirty: bool,
    head: u8,
    concurrent: std::cell::RefCell<Option<std::path::PathBuf>>,
}

impl Git {
    fn history(&self, head: u8, first: bool) -> BTreeSet<u8> {
        let mut todo = vec![head];
        let mut seen = BTreeSet::new();
        while let Some(n) = todo.pop() {
            if seen.insert(n) {
                todo.extend(
                    self.parents[&n]
                        .iter()
                        .take(if first { 1 } else { usize::MAX }),
                );
            }
        }
        seen
    }
}

impl Env for Git {
    fn node(&self, s: &str) -> Result<NodeLink, EntryError> {
        Ok(NodeLink::of(s).unwrap())
    }
    fn commit(&self, s: &str) -> Result<String, EntryError> {
        if full_oid(s) && self.parents.contains_key(&num(s)) {
            Ok(s.into())
        } else {
            Err(EntryError::UnknownCommit(s.into()))
        }
    }
    fn contains(&self, c: &str, h: &str) -> Result<bool, EntryError> {
        Ok(self.history(num(h), false).contains(&num(c)))
    }
    fn main_tips(&self) -> Result<Option<Vec<String>>, EntryError> {
        if self.broken {
            return Err(EntryError::Git("tips".into()));
        }
        Ok(Some(self.tips.iter().copied().map(sha).collect()))
    }
    fn holds(&self, actor: &str, role: &str) -> bool {
        matches!(
            (actor, role),
            ("rev" | "rev2", "role:reviewer") | ("rev", "role:second")
        )
    }
    fn checkout_head(&self) -> Result<String, EntryError> {
        Ok(sha(self.head))
    }
    fn definitions(&self, actor: &str) -> Result<Option<(Class, Vec<String>)>, EntryError> {
        if let Some(path) = self.concurrent.take() {
            // This hook fires after gate evaluation, before proof reads.
            let mut writer = Store::open(&path, 60_000).unwrap();
            let repoint = json!({"op":"fix","entry":"F1","repoint":sha(3),"sha":sha(4)});
            writer
                .entry_apply(
                    &Change {
                        op: &Op::from_object(repoint.as_object().unwrap()).unwrap(),
                        actor: "lane",
                        class: Class::Worker,
                        node: Some(&NodeLink::of(TASK).unwrap()),
                        message: None,
                        turn: None,
                        now_ms: 6,
                    },
                    self,
                )
                .unwrap();
        }
        Ok(Some((
            match actor {
                "lane" | "other" => Class::Worker,
                "human:peer" => Class::Person,
                _ => Class::Reviewer,
            },
            vec![],
        )))
    }
    fn blocking_severity(&self) -> Result<&'static str, EntryError> {
        Ok(self.severity)
    }
    fn main_reflog(&self) -> Result<Option<ReflogMoves>, EntryError> {
        Ok(Some(vec![(None, sha(1))]))
    }
    fn latest_heads(&self, heads: &[String], at: &str) -> Result<Vec<String>, EntryError> {
        Ok(heads
            .iter()
            .filter(|h| self.contains(h, at).unwrap())
            .max()
            .cloned()
            .into_iter()
            .collect())
    }
    fn range_commits(
        &self,
        base: &str,
        at: &str,
        first: bool,
    ) -> Result<Option<RangeCommits>, EntryError> {
        let excluded = self.history(num(base), false);
        Ok(Some(
            self.history(num(at), first)
                .into_iter()
                .rev()
                .filter(|n| !excluded.contains(n))
                .map(|n| (sha(n), self.parents[&n].iter().copied().map(sha).collect()))
                .collect(),
        ))
    }
    fn commit_paths(&self, c: &str) -> Result<(BTreeSet<String>, Option<String>), EntryError> {
        let p = *self.paths.get(&num(c)).unwrap_or(&"code");
        Ok((
            (!p.is_empty()).then(|| p.to_string()).into_iter().collect(),
            self.parents[&num(c)].first().copied().map(sha),
        ))
    }
    fn commit_tree(&self, _: &str) -> Result<String, EntryError> {
        Ok(sha(1))
    }
    fn diff_paths(&self, parent: &str, c: &str) -> Result<BTreeSet<String>, EntryError> {
        if let Some(path) = self.parent_paths.get(&(num(parent), num(c))) {
            return Ok(BTreeSet::from([path.to_string()]));
        }
        Ok(self.commit_paths(c)?.0)
    }
    fn clean_remerge(&self, _: &str, _: &[String]) -> Result<bool, EntryError> {
        Ok(!self.dirty)
    }
    fn graph_root(&self) -> Option<String> {
        Some(".mdkg/".into())
    }
    fn on_first_parent_line(&self, c: &str, at: &str) -> Result<bool, EntryError> {
        Ok(self.history(num(at), true).contains(&num(c)))
    }
}

struct Case {
    dir: std::path::PathBuf,
    s: Store,
    git: Git,
    node: NodeLink,
}
impl Drop for Case {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

impl Case {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("mdkg-pending-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = Store::open(&dir.join("coord.sqlite"), 60_000).unwrap();
        let git = Git {
            parents: (1..=9)
                .map(|n| (n, if n == 1 { vec![] } else { vec![n - 1] }))
                .collect(),
            paths: BTreeMap::new(),
            parent_paths: BTreeMap::new(),
            tips: vec![1],
            severity: "major",
            broken: false,
            dirty: false,
            head: 2,
            concurrent: Default::default(),
        };
        Self {
            dir,
            s,
            git,
            node: NodeLink::of(TASK).unwrap(),
        }
    }
    fn open(&mut self, id: &str, reviewers: &[&str], kind: RoundKind<'_>) {
        self.s
            .entry_open_round(
                &self.node,
                "review",
                (&sha(1), &sha(self.git.head)),
                &reviewers.iter().map(|r| r.to_string()).collect::<Vec<_>>(),
                "lane",
                id,
                5,
                kind,
                &self.git,
            )
            .unwrap()
            .unwrap();
    }
    fn act(&mut self, actor: &str, obj: Value) {
        let op = Op::from_object(obj.as_object().unwrap()).unwrap();
        self.s
            .entry_apply(
                &Change {
                    op: &op,
                    actor,
                    class: self.git.definitions(actor).unwrap().unwrap().0,
                    node: Some(&self.node),
                    message: None,
                    turn: None,
                    now_ms: 5,
                },
                &self.git,
            )
            .unwrap();
    }
    fn add(&mut self, actor: &str, title: &str, severity: &str) {
        self.act(
            actor,
            json!({"op":"add","kind":"finding","title":title,"severity":severity}),
        );
    }
    fn complete(&mut self, actor: &str, id: &str, v: &str) {
        self.act(actor,json!({"op":"review.complete","round":id,"range":format!("{}..{}",sha(1),sha(self.git.head)),"verdict":v}));
    }
    fn fix(&mut self, id: &str, n: u8) {
        self.act("lane", json!({"op":"fix","entry":id,"sha":sha(n)}));
    }
    fn attest(&mut self, id: &str, n: u8) {
        self.act("lane", json!({"op":"attest","entry":id,"at":sha(n)}));
    }
    fn reviewed() -> Self {
        let mut c = Self::new();
        c.open("one", &["rev"], RoundKind::Code);
        c.add("rev", "bug", "major");
        c.complete("rev", "V1", "findings");
        c
    }
    fn ready() -> Self {
        let mut c = Self::reviewed();
        c.fix("F1", 3);
        c.attest("F1", 3);
        c
    }
    fn proof(&self, n: u8) -> Result<Vec<PendingFix>, Refusal> {
        self.at(n, 1)
    }
    fn at(&self, n: u8, base: u8) -> Result<Vec<PendingFix>, Refusal> {
        self.bound_proof(n, base).map(|proof| proof.fixes)
    }
    fn bound_proof(&self, n: u8, base: u8) -> Result<Proof, Refusal> {
        let at = sha(n);
        let q = GateQuery {
            node_uuid: &self.node.uuid,
            requirements: &[],
            at: &at,
        };
        let r = Request {
            lane: "lane",
            base: &sha(base),
            at: Some(&at),
        };
        let ordinary = self
            .s
            .entry_gate(&self.node.uuid, &[], &at, &self.git)
            .unwrap();
        let mut batch = self
            .s
            .entry_gate_with_pending_wave(q, None, &self.git, r)
            .unwrap();
        let gate = batch.gates.pop().unwrap();
        assert_eq!(gate.gate, ordinary);
        gate.pending_wave.unwrap()
    }
    fn sql(&self, sql: &str) {
        self.s.conn.execute_batch(sql).unwrap();
    }
}

#[test]
fn reviewer_verdict_before_peers_finish_and_blocking_thresholds() {
    let mut c = Case::new();
    c.open("one", &["role:reviewer", "peer"], RoundKind::Code);
    for sev in ["blocker", "major", "minor", "info"] {
        c.add("rev", sev, sev);
    }
    c.complete("rev", "V1", "findings");
    for id in ["F1", "F2", "F3", "F4"] {
        c.fix(id, 3);
        c.attest(id, 3);
    }
    assert!(c.proof(3).is_err());
    c.complete("peer", "V1", "clean");
    for (threshold, count) in [("major", 2), ("minor", 3), ("info", 4)] {
        c.git.severity = threshold;
        let fixes = c.proof(3).unwrap();
        assert_eq!(fixes.len(), 4);
        assert_eq!(fixes.iter().filter(|f| f.blocking).count(), count);
    }
}

#[test]
fn verify_findings_leave_earlier_fixes_out_even_at_info() {
    for scoped in [true, false] {
        let mut c = Case::ready();
        c.git.severity = "info";
        c.git.head = 3;
        let scope = ["F1".to_owned()];
        c.open(
            "two",
            &["rev"],
            if scoped {
                RoundKind::ScopedVerify(&scope)
            } else {
                RoundKind::Verify
            },
        );
        c.add("rev", "more", "minor");
        c.add("rev", "again", "info");
        c.complete("rev", "V2", "findings");
        c.fix("F2", 4);
        c.fix("F3", 5);
        c.attest("F2", 5);
        c.attest("F3", 5);
        let fixes = c.proof(5).unwrap();
        assert_eq!(
            fixes.iter().map(|f| f.entry.as_str()).collect::<Vec<_>>(),
            ["F2", "F3"]
        );
        assert!(fixes.iter().all(|f| f.blocking));
        let g = c.s.entry_gate(&c.node.uuid, &[], &sha(5), &c.git).unwrap();
        assert_eq!(g.final_round.as_deref(), Some("V2"));
        assert_eq!(
            g.failures
                .iter()
                .find(|f| f.reason == "fixes_unverified")
                .unwrap()
                .items,
            ["F1", "F2", "F3"]
        );
    }
}

#[test]
fn all_active_commits_require_attestation_and_candidate_containment() {
    let mut c = Case::reviewed();
    c.act(
        "lane",
        json!({"op":"fix","entry":"F1","sha":sha(3),"commits":[sha(4)]}),
    );
    assert_eq!(c.proof(4), Err(Refusal::Attest("F1".into())));
    c.attest("F1", 3);
    assert_eq!(c.proof(4), Err(Refusal::Attest("F1".into())));
    c.act("other", json!({"op":"attest","entry":"F1","at":sha(4)}));
    assert_eq!(c.proof(4), Err(Refusal::Attest("F1".into())));
    c.attest("F1", 4);
    assert_eq!(
        c.proof(3),
        Err(Refusal::MissingCommit {
            entry: "F1".into(),
            commit: sha(4)
        })
    );
    assert_eq!(c.proof(4).unwrap()[0].commits, [sha(3), sha(4)]);
    c.git.tips.push(4);
    assert!(c.proof(4).is_err());
    c.git.broken = true;
    assert!(c.proof(4).is_err());
}

#[test]
fn graph_or_unmarked_round_and_wrong_node_cannot_prove() {
    for sql in [
        "UPDATE entries SET data=json_set(data,'$.graph',json('true')) WHERE entry_id='V1'",
        "UPDATE entries SET data=json_remove(data,'$.graph') WHERE entry_id='V1'",
        "UPDATE entry_events SET node_uuid='other' WHERE entry_id='F1'",
    ] {
        let c = Case::ready();
        c.sql(sql);
        assert!(c.proof(3).is_err(), "{sql}");
    }
}

#[test]
fn extra_code_graph_and_side_commits_need_coverage_even_when_unanchored() {
    let mut c = Case::ready();
    c.git.tips = vec![1];
    c.git.parents.insert(9, vec![]);
    c.sql("UPDATE entries SET data=json_remove(data,'$.anchored') WHERE entry_id='V1'");
    assert!(c.proof(3).is_ok());
    for path in ["code", ".mdkg/work/other.md"] {
        c.git.paths.insert(4, path);
        assert!(c.proof(4).is_err());
    }
    c.git.paths.insert(4, "");
    assert!(c.proof(4).is_ok());
    c.git.parents.insert(5, vec![4, 9]);
    assert!(c.proof(5).is_err());
    assert!(c.at(5, 9).is_ok());
    c.git.dirty = true;
    assert!(c.at(5, 9).is_err());
    c.git.paths.insert(3, ".mdkg/work/task.md");
    assert!(c.proof(3).is_err());
}

#[test]
fn actor_role_assignment_must_be_unique_at_report_time() {
    for (name, other) in [
        ("rev", "rev"),
        ("role:reviewer", "rev"),
        ("role:reviewer", "role:reviewer"),
    ] {
        let mut c = Case::new();
        c.open("one", &[name], RoundKind::Code);
        c.open("two", &[other], RoundKind::Code);
        c.add("rev", "ambiguous", "major");
        c.complete("rev", "V1", "findings");
        c.complete("rev", "V2", "findings");
        c.fix("F1", 3);
        c.attest("F1", 3);
        assert!(c.proof(3).is_err());
    }
    let mut c = Case::new();
    c.add("peer", "second", "info");
    c.open("one", &["rev"], RoundKind::Code);
    c.add("rev", "second", "info");
    c.open("two", &["rev"], RoundKind::Code);
    c.complete("rev", "V1", "findings");
    c.fix("F1", 3);
    c.attest("F1", 3);
    assert_eq!(c.proof(3).unwrap()[0].entry, "F1");
}

#[test]
fn wrong_fixer_pre_verdict_and_out_of_window_reports_do_not_count() {
    let mut c = Case::new();
    c.open("one", &["rev"], RoundKind::Code);
    c.add("rev", "too early", "major");
    c.fix("F1", 3);
    c.complete("rev", "V1", "findings");
    c.attest("F1", 3);
    assert!(matches!(c.proof(3), Err(Refusal::Review(_))));

    let mut c = Case::reviewed();
    c.act("other", json!({"op":"fix","entry":"F1","sha":sha(3)}));
    c.attest("F1", 3);
    assert!(matches!(c.proof(3), Err(Refusal::Review(_))));
    let mut c = Case::new();
    c.add("rev", "earlier", "minor");
    c.open("one", &["rev"], RoundKind::Code);
    c.add("rev", "during", "major");
    c.complete("rev", "V1", "findings");
    c.fix("F1", 3);
    c.attest("F1", 3);
    c.add("rev", "late", "minor");
    c.fix("F3", 4);
    c.attest("F3", 4);
    c.fix("F2", 5);
    c.attest("F2", 5);
    assert!(c.proof(5).is_err());
}

#[test]
fn pending_wave_retained_fix_can_be_superseded_without_another_round() {
    for head in [3, 4] {
        // The old fix is the reviewed head or its ancestor.
        let mut c = Case::ready();
        c.git.head = head;
        c.open("two", &["rev"], RoundKind::Code);
        c.act("rev", json!({"op":"reopen","entry":"F1","at":sha(head)}));
        c.complete("rev", "V2", "findings");
        let new = head + 1;
        c.fix("F1", new);
        c.attest("F1", new);
        assert_eq!(
            c.proof(new),
            Err(Refusal::Supersede {
                entry: "F1".into(),
                commit: sha(3),
            })
        );

        c.act("rev", json!({"op":"reopen","entry":"F1","at":sha(new)}));
        c.act(
            "lane",
            json!({"op":"fix","entry":"F1","sha":sha(new),"supersede":true}),
        );
        c.attest("F1", new);
        assert_eq!(c.proof(new).unwrap()[0].commits, [sha(new)]);
    }
}

#[test]
fn supersede_after_reopen_replaces_old_declarations() {
    let mut c = Case::new();
    c.add("rev", "first", "minor");
    c.fix("F1", 2);
    c.open("one", &["rev"], RoundKind::Code);
    c.act("rev", json!({"op":"reopen","entry":"F1","at":sha(2)}));
    c.complete("rev", "V1", "findings");
    c.act(
        "lane",
        json!({"op":"fix","entry":"F1","sha":sha(3),"supersede":true,"commits":[sha(4)]}),
    );
    c.attest("F1", 4);
    assert_eq!(c.proof(4).unwrap()[0].commits, [sha(3), sha(4)]);
}

#[test]
fn repoint_requires_every_worker_link_and_never_covers_old_sha() {
    for middle in ["lane", "human:peer"] {
        let mut c = Case::reviewed();
        c.git.parents.insert(7, vec![2]);
        c.git.parents.insert(8, vec![2]);
        c.fix("F1", 7);
        c.act(
            middle,
            json!({"op":"fix","entry":"F1","repoint":sha(7),"sha":sha(8)}),
        );
        c.act(
            "lane",
            json!({"op":"fix","entry":"F1","repoint":sha(8),"sha":sha(3)}),
        );
        c.attest("F1", 3);
        if middle == "lane" {
            assert_eq!(c.proof(3).unwrap()[0].commits, [sha(3)]);
            c.git.parents.insert(3, vec![8]);
        }
        assert!(c.proof(3).is_err());
    }
}

#[test]
fn legacy_sha_fallback_but_no_trailers_or_self_reports() {
    let c = Case::ready();
    c.sql("UPDATE log SET record=json_remove(record,'$.body.snapshot.fix.commits') WHERE seq IN (SELECT log_seq FROM entry_events WHERE op='fix')");
    assert_eq!(c.proof(3).unwrap()[0].commits, [sha(3)]);
    c.sql("UPDATE log SET record=json_set(record,'$.body.snapshot.fix.from','trailer') WHERE seq IN (SELECT log_seq FROM entry_events WHERE op='fix')");
    assert!(c.proof(3).is_err());

    let mut c = Case::ready();
    c.act(
        "lane",
        json!({"op":"attest","title":"self","at":sha(4),"commits":[sha(4)]}),
    );
    assert!(c.proof(4).is_err());
    c.act("human:peer", json!({"op":"confirm","entry":"F2"}));
    assert!(c.proof(4).is_err());
}

#[path = "tests/evidence.rs"]
mod evidence;
