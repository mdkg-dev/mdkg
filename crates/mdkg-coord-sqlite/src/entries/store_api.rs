//! The [`Store`]'s ledger methods: the transactions every interface
//! reaches the ledger through.

use super::apply::apply_in;
use super::fixes::record_trailer_fixes;
use super::gate::{
    Containment, Filter, Gate, NodeEntries, NodeSet, OpenCounts, decisions_in_force, evaluate_gate,
    input_required,
};
use super::op::{Action, Fields, Op};
use super::reads::{LedgerReads, ReviewRounds, RoundHead, round_data};
use super::rounds::{
    RoundCount, RoundKind, Starts, complete_round, message_text, node_rounds, open_round_in,
    round_count, stated_verdict,
};
use super::rows::{Step, load, load_all, plain, row_of, transition};
use super::rules::{Who, check_name, class_of, full_commit};
use super::section::{LedgerBy, render_ledger_section};
use super::settle::{import_findings, settle_records, visit_settle_records};
use super::withdraw::{WITHDRAW_CHAIN, importable};
use super::{
    Applied, Change, Changed, Class, Entry, EntryError, EntryRef, Env, Event, Kind, New,
    ReviewImportEvidence, Verdict, landing, ms,
};
use crate::ledger::NodeLink;
use crate::store::Store;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

fn settle_node(body: &Value) -> Option<NodeLink> {
    NodeLink::of(body["node"].as_str()?).ok()
}

impl Store {
    fn entry_tx(&mut self) -> Result<Transaction<'_>, EntryError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // A ledger entry shows no one mail, unless it delivers some: its
        // commit rings the watchers and those mailboxes' waiters only.
        crate::wake::attribute(&tx);
        crate::store::check_mail_schema(&tx)?;
        Ok(tx)
    }

    /// Installed-launcher callback only. Public imports and entry ops have no
    /// path to this operation. The expected digest is computed from the final
    /// output captured by the runner, not from a claimed sender or a body flag.
    /// A reply that states a verdict ([`stated_verdict`]) and answers
    /// exactly one review request completes that request's round for its
    /// reviewer: a clean one as it is, a non-clean one with its findings
    /// recorded as the reviewer first ([`import_findings`]), all or none;
    /// `env` reads the commits a clean round's verifies check.
    pub fn entry_attest_review_import(
        &mut self,
        proof: &ReviewImportEvidence<'_>,
        env: &dyn Env,
    ) -> Result<(), EntryError> {
        check_name("reviewer", proof.reviewer)?;
        check_name("launcher", proof.launcher)?;
        check_name("turn", proof.turn)?;
        if proof.requests.len() > 1000 {
            return Err(Fields::bad("requests"));
        }
        let tx = self.entry_tx()?;
        let source: Option<(String, String, String, Option<String>, String)> = tx.query_row(
            "SELECT sender, digest, reference_ids, via, kind FROM msg_messages WHERE message_id = ?1",
            params![proof.message], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)),
        ).optional()?;
        let (sender, digest, refs, via, kind) = source.ok_or_else(|| Fields::bad("message"))?;
        if sender != proof.reviewer
            || digest != proof.digest
            || via.is_none()
            || !matches!(kind.as_str(), "findings" | "note" | "notice")
        {
            return Err(Fields::bad("message"));
        }
        let refs: Vec<String> = serde_json::from_str(&refs)?;
        // Whether the reply answers exactly one review request, one of the
        // turn's: only such a reply's verdict completes a round. Every
        // review request it references counts, attested or not.
        let mut answered = Vec::new();
        for r in &refs {
            let request: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM msg_messages
                                WHERE message_id = ?1 AND kind = 'review_request')",
                params![r],
                |row| row.get(0),
            )?;
            if request && !answered.contains(&r) {
                answered.push(r);
            }
        }
        let single = matches!(answered.as_slice(), [one] if proof.requests.contains(one));
        let text = message_text(&tx, proof.message)?.unwrap_or_default();
        let verdict = stated_verdict(&text);
        for request in proof.requests {
            if !refs.contains(request) {
                continue;
            }
            let row: Option<(String,String)> = tx.query_row(
                "SELECT node_uuid, entry_id FROM entries WHERE kind = 'review' AND json_extract(data, '$.request') = ?1",
                params![request], |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional()?;
            let Some((uuid, id)) = row else {
                continue;
            };
            let mut e = load(&tx, &uuid, &id)?.ok_or_else(|| Fields::bad("round"))?;
            if !e.reviewers().iter().any(|r| r == proof.reviewer) {
                continue;
            }
            importable(&e)?;
            let bound: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM msg_messages request JOIN msg_links link ON link.seq = request.seq
                 JOIN msg_deliveries delivery ON delivery.seq = request.seq
                 WHERE request.message_id = ?1 AND request.kind = 'review_request'
                   AND link.node_uuid = ?2 AND delivery.mailbox = ?3)",
                params![request, e.node.uuid, proof.reviewer], |r| r.get(0),
            )?;
            if !bound {
                return Err(Fields::bad("request"));
            }
            let (_, head) = e.range().ok_or_else(|| Fields::bad("round"))?;
            let value = json!({"message":proof.message, "digest":proof.digest,
                "reviewer":proof.reviewer, "turn":proof.turn, "sha":head,
                "launcher":proof.launcher});
            let imports = e
                .data
                .entry("review_imports")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .ok_or_else(|| Fields::bad("review_imports"))?;
            if let Some(previous) = imports.get(proof.message) {
                if previous["digest"] != proof.digest
                    || previous["reviewer"] != proof.reviewer
                    || previous["sha"] != head
                {
                    return Err(Fields::bad("review_imports"));
                }
                continue;
            }
            imports.insert(proof.message.into(), value);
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
                actor: proof.launcher,
                class: Class::Other,
                node: None,
                message: Some(proof.message),
                turn: Some(proof.turn),
                now_ms: proof.now_ms,
            };
            let state = e.state.clone();
            transition(
                &tx,
                &mut e,
                &state,
                Step {
                    at_sha: Some(head.clone()),
                    ..plain("review.import", None)
                },
                &c,
            )?;
            // A reply that states a verdict and answers this one review
            // request completes its round for this reviewer, at the
            // round's range, unless the round is closed or the reviewer
            // already completed it (`review.complete` in its turn). A
            // reply answering several requests completes none: its one
            // verdict line can't say which it covers (decided on review,
            // 2026-11-14). Nor does one stating no verdict.
            if !single || e.is_terminal() || e.completed_by().iter().any(|r| r == proof.reviewer) {
                continue;
            }
            match verdict {
                Some("clean") => {
                    let record = json!({
                        "reviewer": proof.reviewer,
                        "by": proof.launcher,
                        "verdict": Verdict::Clean.as_str(),
                        "at": proof.now_ms,
                        "message": proof.message,
                    });
                    complete_round(
                        &tx,
                        &mut e,
                        proof.reviewer,
                        record,
                        &head,
                        &Default::default(),
                        &c,
                        env,
                    )?;
                }
                Some(stated) => import_findings(&tx, &mut e, proof, stated, &text, &head, &c, env)?,
                None => {}
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Applies one op in its own transaction.
    /// Opens the review round a `review_request` bound to `node` opens (A27
    /// rule 8), anchored through [`anchored_in`](super::apply::anchored_in) in the same transaction;
    /// `None` when the request already opened its round. `kind` marks a
    /// round on a graph range (a design node's text) or a verify round
    /// ([`RoundKind`]). For the mail send's call site, and for tests that
    /// need a round. The range is resolved
    /// through [`Env::commit`] to full lowercase commit ids, and one that
    /// doesn't resolve is refused (Terra's code review #10220, major 4).
    #[allow(clippy::too_many_arguments)]
    pub fn entry_open_round(
        &mut self,
        node: &NodeLink,
        title: &str,
        range: (&str, &str),
        reviewers: &[String],
        sender: &str,
        message_id: &str,
        now_ms: u64,
        kind: RoundKind,
        env: &dyn Env,
    ) -> Result<Option<Changed>, EntryError> {
        let (base, head) = (full_commit(env, range.0)?, full_commit(env, range.1)?);
        let tx = self.entry_tx()?;
        let opened = open_round_in(
            &tx,
            node,
            title,
            (&base, &head),
            reviewers,
            sender,
            message_id,
            now_ms,
            kind,
            env,
        )?;
        tx.commit()?;
        Ok(opened.map(|r| r.changed))
    }

    /// `node`'s review rounds as the round cap counts them
    /// ([`round_count`]), in one read: the `review.rounds` read.
    pub fn entry_round_count(
        &self,
        node: &NodeLink,
        env: &dyn Env,
    ) -> Result<RoundCount, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        round_count(&load_all(&tx, &node.uuid)?, env)
    }

    /// The fixes `done` records as it judges `node` at `at` (a full SHA),
    /// in one transaction: the `Fixes:` trailers for `node` of the
    /// commits from its latest review round's base to `at`
    /// ([`Env::trailers`]), recorded by `actor` ([`record_trailer_fixes`]).
    /// A node with no round records none.
    pub fn entry_record_trailer_fixes(
        &mut self,
        node: &NodeLink,
        at: &str,
        actor: &str,
        now_ms: u64,
        env: &dyn Env,
    ) -> Result<Vec<Changed>, EntryError> {
        let tx = self.entry_tx()?;
        let Some(base) = node_rounds(&tx, node, false)?.pop().map(|r| r.base) else {
            return Ok(Vec::new());
        };
        let trailers = env.trailers(&base, at)?;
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
            actor,
            class: Class::Other,
            node: Some(node),
            message: None,
            turn: None,
            now_ms,
        };
        let fixed = record_trailer_fixes(
            &tx,
            node,
            trailers.fixes.get(&node.uuid.to_ascii_lowercase()),
            &c,
            env,
        )?;
        tx.commit()?;
        Ok(fixed)
    }

    /// Whether `actor` may record a residual on `node` now, judged as the
    /// op would be (A27 rule 4): a coordinator on the node, or a person
    /// outside a turn. `class` is the actor's class before the node's
    /// leases are read, as a [`Change`] carries it. Writes nothing.
    pub fn may_record_residual(
        &mut self,
        actor: &str,
        class: Class,
        node: &NodeLink,
        env: &dyn Env,
        now_ms: u64,
    ) -> Result<bool, EntryError> {
        let tx = self.entry_tx()?;
        let who = Who {
            actor,
            class,
            turn: None,
            now_ms,
        };
        let class = class_of(&tx, &who, env, Some(node))?;
        if class == Class::Person && env.in_turn(actor)? {
            return Ok(false);
        }
        Ok(matches!(class, Class::Person | Class::Coordinator))
    }

    pub fn entry_apply(&mut self, c: &Change<'_>, env: &dyn Env) -> Result<Applied, EntryError> {
        let tx = self.entry_tx()?;
        let applied = apply_in(&tx, c, env)?;
        tx.commit()?;
        Ok(applied)
    }

    /// Applies ops in order, in one transaction. A refused op doesn't stop
    /// the others and leaves nothing behind (each runs in a savepoint), as
    /// a ledger block's lines do (A32).
    pub fn entry_apply_each(
        &mut self,
        changes: &[Change<'_>],
        env: &dyn Env,
    ) -> Result<Vec<Result<Applied, EntryError>>, EntryError> {
        let mut tx = self.entry_tx()?;
        let mut out = Vec::new();
        for c in changes {
            let sp = tx.savepoint()?;
            let result = apply_in(&sp, c, env);
            match result {
                Ok(a) => {
                    sp.commit()?;
                    out.push(Ok(a));
                }
                Err(e) => {
                    drop(sp);
                    out.push(Err(e));
                }
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// Applies ops in order, all or none: the first refusal refuses the
    /// whole set (`done --residual`, A29's step 2).
    pub fn entry_apply_all(
        &mut self,
        changes: &[Change<'_>],
        env: &dyn Env,
    ) -> Result<Vec<Applied>, EntryError> {
        let tx = self.entry_tx()?;
        let mut out = Vec::new();
        for c in changes {
            out.push(apply_in(&tx, c, env)?);
        }
        tx.commit()?;
        Ok(out)
    }

    /// One entry.
    pub fn entry(&self, node_uuid: &str, id: &str) -> Result<Option<Entry>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        load(&tx, node_uuid, id)
    }

    /// A node's entries that match `filter`, by kind letter and number.
    pub fn entries(&self, node_uuid: &str, filter: &Filter) -> Result<Vec<Entry>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        Ok(load_all(&tx, node_uuid)?
            .into_iter()
            .filter(|e| filter.matches(e))
            .collect())
    }

    /// The ledger listing of `nodes` ([`NodeSet`]): each node's entries
    /// that match `filter`, and its input-required and decisions-in-force
    /// ids over all its entries. Unfiltered listings also show its latest
    /// recorded completion reason. Links carry the node's current id even
    /// after a retype. The whole listing uses one read transaction.
    pub fn entry_lists(
        &self,
        nodes: NodeSet<'_>,
        filter: &Filter,
    ) -> Result<Vec<NodeEntries>, EntryError> {
        let given = match nodes {
            NodeSet::Named(l) | NodeSet::Of(l) => l,
        };
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let uuids: Vec<&str> = given.iter().map(|n| n.uuid.as_str()).collect();
        let mut by_node: HashMap<String, Vec<Entry>> = HashMap::new();
        // A whole graph is read whole and kept to its nodes, rather than
        // bound as thousands of parameters.
        let read = match nodes {
            NodeSet::Named(_) => Self::entries_of(&tx, Some(&uuids))?,
            NodeSet::Of(_) => Self::entries_of(&tx, None)?,
        };
        for e in read {
            by_node.entry(e.node.uuid.clone()).or_default().push(e);
        }
        let mut done_reasons = HashMap::new();
        if filter.is_empty() && !uuids.is_empty() {
            let given: HashSet<&str> = uuids.into_iter().collect();
            visit_settle_records(&tx, |record| {
                let body = &record["body"];
                let Some(reason) = body["reason"].as_str() else {
                    return;
                };
                let Some(link) =
                    settle_node(body).filter(|link| given.contains(link.uuid.as_str()))
                else {
                    return;
                };
                done_reasons
                    .entry(link.uuid)
                    .or_insert_with(|| reason.to_owned());
            })?;
        }
        let listing = |node: NodeLink, all: Vec<Entry>, done_reason| NodeEntries {
            input_required: input_required(&all).iter().map(|e| e.id.clone()).collect(),
            decisions_in_force: decisions_in_force(&all)
                .iter()
                .map(|e| e.id.clone())
                .collect(),
            entries: all.into_iter().filter(|e| filter.matches(e)).collect(),
            node,
            done_reason,
        };
        let mut out: Vec<NodeEntries> = Vec::new();
        for link in given {
            // Each node once, even when named twice.
            let all = by_node.remove(&link.uuid);
            let reason = done_reasons.remove(&link.uuid);
            if all.is_some()
                || reason.is_some()
                || (matches!(nodes, NodeSet::Named(_))
                    && !out.iter().any(|n| n.node.uuid == link.uuid))
            {
                out.push(listing(link.clone(), all.unwrap_or_default(), reason));
            }
        }
        if matches!(nodes, NodeSet::Of(_)) {
            out.retain(|n| !n.entries.is_empty() || n.done_reason.is_some());
            out.sort_by(|a, b| a.node.id.cmp(&b.node.id));
        }
        Ok(out)
    }

    /// The entries of several nodes (`Some` of their uuids), or of every
    /// node (`None`), in one SELECT: by node uuid, then kind letter and
    /// number.
    fn entries_of(conn: &Connection, nodes: Option<&[&str]>) -> Result<Vec<Entry>, EntryError> {
        let select = "SELECT entry_id, kind, state, severity, slot, blocking, title, text, data,
                             opened_ms, updated_ms, node_uuid
                      FROM entries";
        let order = "ORDER BY node_uuid, substr(entry_id, 1, 1),
                              CAST(substr(entry_id, 2) AS INTEGER)";
        let sql = match nodes {
            None => format!("{select} {order}"),
            Some([]) => return Ok(Vec::new()),
            Some(list) => format!(
                "{select} WHERE node_uuid IN ({}) {order}",
                vec!["?"; list.len()].join(", ")
            ),
        };
        let mut stmt = conn.prepare(&sql)?;
        let args = nodes.unwrap_or(&[]);
        let rows = stmt.query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let uuid: String = r.get(11)?;
            row_of(&uuid, r)
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// An entry's transitions, oldest first.
    pub fn entry_history(&self, node_uuid: &str, id: &str) -> Result<Vec<Event>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let mut stmt = tx.prepare(
            "SELECT seq, op, from_state, to_state, actor, at_ms, sha, message_id, turn_id, note,
                    log_seq
             FROM entry_events WHERE node_uuid = ?1 AND entry_id = ?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![node_uuid, id], |r| {
            Ok(Event {
                seq: ms(r.get(0)?),
                op: r.get(1)?,
                from: r.get(2)?,
                to: r.get(3)?,
                by: r.get(4)?,
                at_ms: ms(r.get(5)?),
                sha: r.get(6)?,
                message: r.get(7)?,
                turn: r.get(8)?,
                note: r.get(9)?,
                log_seq: r.get::<_, Option<i64>>(10)?.map(ms),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// `S`: the node's highest `entry_events` seq, 0 with none (A29).
    pub fn ledger_upto(&self, node_uuid: &str) -> Result<u64, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let top: Option<i64> = tx.query_row(
            "SELECT MAX(seq) FROM entry_events WHERE node_uuid = ?1",
            params![node_uuid],
            |r| r.get(0),
        )?;
        Ok(top.map(ms).unwrap_or(0))
    }

    /// The node's `# Ledger` section as `done` writes it into the node
    /// (A31), read in one transaction: every entry, the node's
    /// `requirements`, and `upto`, the ledger's `S` as of this read.
    /// `None` for a node with no ledger (no entry and no requirement),
    /// which `done` leaves as 0.7.0 did.
    pub fn ledger_section(
        &self,
        node: &NodeLink,
        requirements: &[String],
    ) -> Result<Option<String>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let entries = load_all(&tx, &node.uuid)?;
        if entries.is_empty() && requirements.is_empty() {
            return Ok(None);
        }
        let mut by = std::collections::HashMap::new();
        let mut upto = 0;
        {
            // The last transition into each entry's state: one that
            // changed it, or opened it.
            let mut stmt = tx.prepare(
                "SELECT seq, entry_id, actor, note, from_state, to_state FROM entry_events
                 WHERE node_uuid = ?1 ORDER BY seq",
            )?;
            let rows = stmt.query_map(params![node.uuid], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?;
            for row in rows {
                let (seq, id, actor, note, from, to) = row?;
                upto = upto.max(ms(seq));
                if from.as_deref() != Some(to.as_str()) {
                    by.insert(id, LedgerBy { by: actor, note });
                }
            }
        }
        Ok(Some(render_ledger_section(
            &node.id,
            upto,
            &entries,
            &by,
            requirements,
        )))
    }

    /// A node's open entries, counted.
    pub fn entries_open(&self, node_uuid: &str) -> Result<OpenCounts, EntryError> {
        let mut counts = OpenCounts::default();
        for e in self.entries(node_uuid, &Filter::default())? {
            if e.is_terminal() {
                continue;
            }
            match (e.kind, e.state.as_str()) {
                (Kind::Finding, _) => counts.finding += 1,
                (Kind::Question, "open") => counts.question += 1,
                (Kind::Issue, _) => counts.issue += 1,
                (Kind::Req, "unverified" | "unmet") => counts.req += 1,
                _ => {}
            }
        }
        Ok(counts)
    }

    /// The node's `ledger.settle` record bodies, newest first (A31).
    pub fn ledger_settles(&self, node: &NodeLink) -> Result<Vec<Value>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        settle_records(&tx, node)
    }

    /// Every node's review rounds, by lowercase UUID, in one read: each
    /// node with a review entry, whether one is open, and the head its
    /// latest round names.
    pub fn review_rounds(
        &self,
    ) -> Result<std::collections::BTreeMap<String, ReviewRounds>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let mut stmt = tx.prepare(
            "SELECT lower(node_uuid), state, data FROM entries WHERE kind = 'review'
             ORDER BY node_uuid, CAST(substr(entry_id, 2) AS INTEGER)",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = std::collections::BTreeMap::<String, ReviewRounds>::new();
        for row in rows {
            let (uuid, state, data) = row?;
            // A round whose data doesn't decode fails the read: its head
            // would be lost, and what it holds read as nothing (READYHOLD).
            let data = round_data(&data)?;
            let rounds = out.entry(uuid).or_default();
            rounds.open |= !Kind::Review.is_terminal(&state);
            // Rows come oldest round first, so the last sha read is the
            // latest round's.
            let sha = data
                .pointer("/range/sha")
                .and_then(Value::as_str)
                .map(str::to_string);
            if sha.is_some() {
                rounds.head = sha;
                rounds.abandoned = data.get("abandoned").is_some_and(|a| !a.is_null());
            }
        }
        Ok(out)
    }

    /// Every review round with a head that no abandon has closed and no
    /// withdrawal withdrew yet, in one read.
    pub fn round_heads(&self) -> Result<Vec<RoundHead>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let mut stmt = tx.prepare(
            "SELECT lower(node_uuid), entry_id, data FROM entries WHERE kind = 'review'
             ORDER BY node_uuid, CAST(substr(entry_id, 2) AS INTEGER)",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (node_uuid, id, data) = row?;
            // A round whose data doesn't decode fails the read, as in
            // `review_rounds` (READYHOLD).
            let data = round_data(&data)?;
            let set = |key: &str| data.get(key).is_some_and(|a| !a.is_null());
            // A withdrawn round holds nothing: its successor holds its head.
            if set("abandoned") || set("withdrawn") {
                continue;
            }
            let head = data
                .pointer("/range/sha")
                .and_then(Value::as_str)
                .map(str::to_string);
            let tasks = Some(&data)
                .and_then(|d| d.get("tasks"))
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_ascii_lowercase)
                        .collect()
                });
            if let Some(head) = head {
                out.push(RoundHead {
                    node_uuid,
                    id,
                    head,
                    tasks,
                });
            }
        }
        Ok(out)
    }

    /// Closes the review rounds `abandon --branch` orphans (their heads are
    /// only on the dropped branch), in one transaction: each records an
    /// `abandon` transition to `closed` with `reason`, and keeps
    /// `abandoned` (the branch) in its data, so it holds no task in `goal
    /// next` and covers nothing at `done`. A round already marked is
    /// skipped, so a rerun changes nothing. A round withdrawn since the
    /// caller read it keeps its disposition, and the round it went to
    /// (over the same range, so on the same dropped head) is closed in its
    /// place, followed in this transaction to the live end of its chain:
    /// no successor stays open on dropped work (REVIEWWITHDRAW).
    pub fn abandon_rounds(
        &mut self,
        rounds: &[RoundHead],
        branch: &str,
        reason: &str,
        actor: &str,
        now_ms: u64,
    ) -> Result<Vec<Changed>, EntryError> {
        let tx = self.entry_tx()?;
        let mut changed = Vec::new();
        for r in rounds {
            let Some(mut e) = load(&tx, &r.node_uuid, &r.id)? else {
                continue;
            };
            // A withdrawn round keeps its first disposition; its successor
            // is the round to close.
            let mut hops = 0;
            while e.kind == Kind::Review && e.is_withdrawn() && hops < WITHDRAW_CHAIN {
                let next = e
                    .data
                    .get("withdrawn")
                    .and_then(|w| w.get("successor_round"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let Some(next) = next.map(|id| load(&tx, &r.node_uuid, &id)).transpose()? else {
                    break;
                };
                let Some(next) = next else {
                    break;
                };
                e = next;
                hops += 1;
            }
            if e.kind != Kind::Review || e.data.contains_key("abandoned") || e.is_withdrawn() {
                continue;
            }
            let op = Op {
                node: None,
                action: Action::Close {
                    entry: EntryRef {
                        node: None,
                        id: e.id.clone(),
                    },
                },
                delegation: None,
            };
            let node = e.node.clone();
            let c = Change {
                op: &op,
                actor,
                class: Class::Coordinator,
                node: Some(&node),
                message: None,
                turn: None,
                now_ms,
            };
            e.data
                .insert("abandoned".into(), json!({"branch": branch, "at": now_ms}));
            let step = plain("abandon", Some(reason.to_string()));
            changed.push(transition(&tx, &mut e, "closed", step, &c)?);
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Every node's ledger presence and settle records, in one read
    /// transaction: one pass over the entries and the log's settlement
    /// index. An older store without the index answers with a full scan;
    /// only a writable open installs the index.
    pub fn ledger_reads(&self) -> Result<LedgerReads, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let mut reads = LedgerReads::default();
        {
            let mut stmt = tx.prepare("SELECT DISTINCT lower(node_uuid) FROM entries")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                reads.ledger.insert(row?);
            }
        }
        visit_settle_records(&tx, |record| {
            let body = &record["body"];
            if let Some(link) = settle_node(body) {
                reads
                    .settles
                    .entry(link.uuid)
                    .or_default()
                    .push(body.clone());
            }
        })?;
        Ok(reads)
    }

    /// The task's landing check at full SHA `at` (GATELAND R1-R4), the
    /// one condition 2 runs, over the entries read in one transaction:
    /// `None` when no closed review round's head is in `at`'s history.
    /// The `entry.landing` read op answers it.
    pub fn entry_landing(
        &self,
        node_uuid: &str,
        at: &str,
        env: &dyn Env,
    ) -> Result<Option<landing::LandingResidue>, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let entries = load_all(&tx, node_uuid)?;
        Containment::new(&entries, at, env, &tx, Starts::AtGate)?.landed()
    }

    /// A29's gate, conditions 1 to 4, at full SHA `at`, with `S` read in
    /// the same transaction as the entries.
    pub fn entry_gate(
        &self,
        node_uuid: &str,
        requirements: &[String],
        at: &str,
        env: &dyn Env,
    ) -> Result<Gate, EntryError> {
        self.entry_gate_from(node_uuid, requirements, at, env, Starts::AtGate)
    }

    /// [`Self::entry_gate`] with the walks taking `starts`: with
    /// [`Starts::Stored`], the verdict `done` and `entry gate --at` choose
    /// where to judge by (GATEWALK review 1's F1).
    pub fn entry_gate_from(
        &self,
        node_uuid: &str,
        requirements: &[String],
        at: &str,
        env: &dyn Env,
        starts: Starts,
    ) -> Result<Gate, EntryError> {
        let tx = self.conn.unchecked_transaction()?;
        crate::store::check_mail_schema(&tx)?;
        let entries = load_all(&tx, node_uuid)?;
        let top: Option<i64> = tx.query_row(
            "SELECT MAX(seq) FROM entry_events WHERE node_uuid = ?1",
            params![node_uuid],
            |r| r.get(0),
        )?;
        evaluate_gate(
            &entries,
            requirements,
            at,
            top.map(ms).unwrap_or(0),
            env,
            &tx,
            starts,
        )
    }
}
