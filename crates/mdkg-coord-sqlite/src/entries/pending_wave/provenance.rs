//! Attribution uses ledger order. Wall clocks, current role leases and
//! commit trailers cannot tell which assignment produced a finding.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use serde_json::Value;

use super::{Entry, EntryError, Kind, Refusal, full_oid};

struct Event {
    seq: i64,
    op: String,
    actor: String,
    message: Option<String>,
    sha: Option<String>,
    closed: bool,
    record: Option<String>,
    linked: bool,
}

pub(super) struct History<'a> {
    entries: &'a [Entry],
    round: &'a Entry,
    events: BTreeMap<String, Vec<Event>>,
}

impl<'a> History<'a> {
    pub(super) fn read(
        tx: &Connection,
        entries: &'a [Entry],
        round: &'a Entry,
    ) -> Result<Self, EntryError> {
        let mut stmt = tx.prepare(
            "SELECT ev.entry_id, ev.seq, ev.op, ev.actor, ev.message_id, ev.sha,
                    ev.to_state = 'closed', l.record, ev.log_seq IS NOT NULL
             FROM entry_events ev LEFT JOIN log l ON l.seq = ev.log_seq
                AND ev.op IN ('fix','supersede','repoint')
             WHERE ev.node_uuid = ?1 AND (ev.entry_id LIKE 'V%' OR ev.entry_id LIKE 'F%')
             ORDER BY ev.seq",
        )?;
        let mut events = BTreeMap::<String, Vec<Event>>::new();
        let mut rows = stmt.query([&round.node.uuid])?;
        while let Some(row) = rows.next()? {
            events.entry(row.get(0)?).or_default().push(Event {
                seq: row.get(1)?,
                op: row.get(2)?,
                actor: row.get(3)?,
                message: row.get(4)?,
                sha: row.get(5)?,
                closed: row.get(6)?,
                record: row.get(7)?,
                linked: row.get(8)?,
            });
        }
        Ok(Self {
            entries,
            round,
            events,
        })
    }

    fn events(&self, e: &Entry) -> &[Event] {
        self.events.get(&e.id).map_or(&[], Vec::as_slice)
    }

    /// Completions are appended in event order, once per assignment.
    /// An assignment ends at its own verdict even while peers are active.
    fn overlaps(&self, seq: i64, actor: &str, reviewer: &str) -> bool {
        self.entries
            .iter()
            .filter(|r| r.kind == Kind::Review && r.id != self.round.id)
            .any(|r| {
                let events = self.events(r);
                if events
                    .iter()
                    .any(|ev| (ev.op == "open" && ev.seq >= seq) || (ev.closed && ev.seq < seq))
                {
                    return false;
                }
                let done = r.data.get("completed").and_then(Value::as_array);
                r.reviewers().iter().any(|name| {
                    let completion = done
                        .into_iter()
                        .flatten()
                        .enumerate()
                        .find(|(_, c)| c["reviewer"] == *name);
                    // Events do not retain the role holder at report time.
                    // Even a different eventual holder cannot disambiguate it.
                    let overlaps = name.starts_with("role:")
                        || name == actor
                        || name == reviewer
                        || completion
                            .is_some_and(|(_, c)| c.get("message").is_none() && c["by"] == actor);
                    overlaps
                        && !completion.is_some_and(|(idx, _)| {
                            events
                                .iter()
                                .filter(|ev| ev.op == "review.complete")
                                .nth(idx)
                                .is_some_and(|ev| ev.seq < seq)
                        })
                })
            })
    }

    /// Earliest findings verdict that actually names this finding, or
    /// bounds an unambiguous direct report by its completing actor.
    pub(super) fn verdict(&self, e: &Entry) -> Result<Option<i64>, Refusal> {
        let r = self.round;
        if e.data.get("recorded").is_some_and(|p| p["via"] == "attest") {
            return Ok(None);
        }
        let invalid = || Refusal::Review(format!("{} has incomplete verdict evidence", r.id));
        let events = self.events(r);
        let opened = events
            .first()
            .filter(|ev| ev.op == "open")
            .ok_or_else(invalid)?
            .seq;
        let done = r
            .data
            .get("completed")
            .and_then(Value::as_array)
            .ok_or_else(invalid)?;
        let completions = events.iter().filter(|ev| ev.op == "review.complete");
        if done.len() != completions.clone().count() {
            return Err(invalid());
        }
        for (row, verdict) in done.iter().zip(completions) {
            if row["verdict"] != "findings" {
                continue;
            }
            let reviewer = row["reviewer"].as_str().ok_or_else(invalid)?;
            let actor = row["by"].as_str().ok_or_else(invalid)?;
            if !r.reviewers().iter().any(|name| name == reviewer)
                || verdict.actor != actor
                || verdict.seq <= opened
            {
                return Err(invalid());
            }
            let mut reports = self
                .events(e)
                .iter()
                .filter(|ev| ev.seq > opened && ev.seq < verdict.seq);
            if let Some(message) = row.get("message") {
                let message = message.as_str().ok_or_else(invalid)?;
                if verdict.message.as_deref() == Some(message)
                    && reports.any(|ev| {
                        ev.actor == reviewer
                            && ev.message.as_deref() == Some(message)
                            && imported(e, r, reviewer, message, &ev.op)
                    })
                {
                    return Ok(Some(verdict.seq));
                }
            } else if (reviewer == actor || reviewer.starts_with("role:"))
                && reports.any(|ev| {
                    ev.actor == actor
                        && ev.message.is_none()
                        && matches!(ev.op.as_str(), "open" | "reopen" | "second")
                        && !self.overlaps(ev.seq, actor, reviewer)
                })
            {
                return Ok(Some(verdict.seq));
            }
        }
        Ok(None)
    }

    /// Replay explicit declarations in order. A repoint transfers proof
    /// from a still-live source only, never from an unrelated earlier link.
    pub(super) fn explicit(
        &self,
        e: &Entry,
        lane: &str,
        verdict: i64,
    ) -> Result<BTreeSet<String>, Refusal> {
        let mut proven = BTreeSet::new();
        let mut links = e
            .data
            .get("repoints")
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        let invalid = || Refusal::Review(format!("{} has incomplete fix history", e.id));
        for ev in self.events(e) {
            let worker = ev.actor == lane && ev.seq > verdict;
            match ev.op.as_str() {
                "fix" | "supersede" => {
                    if ev.op == "supersede" {
                        proven.clear();
                    }
                    if !worker {
                        continue;
                    }
                    let sha = ev
                        .sha
                        .as_deref()
                        .filter(|s| full_oid(s))
                        .ok_or_else(invalid)?;
                    let record = ev
                        .record
                        .as_deref()
                        .map(serde_json::from_str::<Value>)
                        .transpose()
                        .map_err(|_| invalid())?;
                    // Only an unlinked legacy event can stand on its own.
                    // A linked record must contain the matching fix snapshot.
                    let fix = record
                        .as_ref()
                        .and_then(|r| r.pointer("/body/snapshot/fix"));
                    let Some(fix) = fix else {
                        if ev.linked
                            || e.data
                                .get("fix")
                                .is_some_and(|f| f["sha"] == sha && f.get("from").is_some())
                        {
                            return Err(invalid());
                        }
                        proven.insert(sha.to_owned());
                        continue;
                    };
                    if fix["sha"] != sha || fix["by"] != lane {
                        return Err(invalid());
                    }
                    if fix.get("from").is_some() {
                        continue;
                    }
                    if let Some(commits) = fix.get("commits") {
                        let list = commits.as_array().ok_or_else(invalid)?;
                        if !list.iter().any(|s| s == sha) {
                            return Err(invalid());
                        }
                        for c in list {
                            proven.insert(
                                c.as_str()
                                    .filter(|s| full_oid(s))
                                    .ok_or_else(invalid)?
                                    .to_owned(),
                            );
                        }
                    } else {
                        // Single-commit snapshots predate the commits list.
                        proven.insert(fix["sha"].as_str().ok_or_else(invalid)?.to_owned());
                    }
                }
                "repoint" => {
                    let link = links.next().ok_or_else(invalid)?;
                    let from = link["from"].as_str().ok_or_else(invalid)?;
                    let to = link["to"].as_str().ok_or_else(invalid)?;
                    if ev.sha.as_deref() != Some(to) || link["by"] != ev.actor {
                        return Err(invalid());
                    }
                    if proven.remove(from) && worker {
                        proven.insert(to.to_owned());
                    } else {
                        proven.remove(to);
                    }
                }
                _ => {}
            }
        }
        if links.next().is_some() {
            return Err(invalid());
        }
        Ok(proven)
    }
}

fn imported(e: &Entry, round: &Entry, reviewer: &str, message: &str, op: &str) -> bool {
    let Some(import) = round
        .data
        .get("review_imports")
        .and_then(|m| m.get(message))
    else {
        return false;
    };
    if import["message"] != message || import["reviewer"] != reviewer {
        return false;
    }
    let matches = |p: &Value| {
        p["via"] == "import"
            && p["round"] == round.id
            && p["message"] == message
            && p["label"].is_string()
            && import["findings"]["opened"].as_array().is_some_and(|rows| {
                rows.iter().any(|f| {
                    f["entry"] == e.id
                        && f["label"] == p["label"]
                        && (f["seconded"] == true) == (op == "second")
                })
            })
    };
    match op {
        "open" => e.opened_by() == Some(reviewer) && e.data.get("recorded").is_some_and(matches),
        "second" => e
            .data
            .get("seconds")
            .and_then(Value::as_array)
            .is_some_and(|list| list.iter().any(|p| p["by"] == reviewer && matches(p))),
        _ => false,
    }
}
