//! `msg answered`: whether reviewers answered requests, for any number of
//! (request, reviewer, after_seq) asks in one call and one store query
//! ([`mdkg_coord_sqlite::mail::answered`]), with no thread read and no
//! process. It replaces one paged `msg thread` read per reviewer slot.
//!
//! - A request is a message id (its conversation is used) or a
//!   conversation (context) id, as `msg thread` takes it.
//! - An ask is answered by a message from the reviewer, of one of the
//!   asked kinds (`findings` unless the call names others), in that
//!   conversation, with a seq greater than `after_seq`. Its `seq` is the
//!   earliest such message's.
//! - A request the store has never seen is `known: false` and never
//!   answered, so a caller can tell it from one that is still open.
//! - It marks and writes nothing, so it runs under `--read-only` too.

use mdkg_coord_sqlite::mail::answered::{Answered, Ask as StoreAsk};
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::super::mail_error;
use super::{actor, check_kind, check_message_id, list, report, report_store, usage};
use crate::Call;
use crate::actor::check_mailbox;

/// The most asks one call answers.
pub const MAX_ASKS: usize = 10_000;

/// The kind that answers a review request unless the call names others.
pub const DEFAULT_KIND: &str = "findings";

/// One ask: did `reviewer` answer `request` after `after_seq`?
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Ask {
    /// A message id (its conversation is used) or a conversation id.
    pub request: String,
    /// The answering mailbox: a message's sender.
    pub reviewer: String,
    /// Only messages with a greater store-wide seq answer.
    #[serde(deserialize_with = "whole")]
    #[schemars(with = "u64")]
    pub after_seq: u64,
}

impl Ask {
    pub fn new(request: impl Into<String>, reviewer: impl Into<String>, after_seq: u64) -> Self {
        Self {
            request: request.into(),
            reviewer: reviewer.into(),
            after_seq,
        }
    }

    /// The CLI's and a query's text form, `<request>,<reviewer>,<after_seq>`:
    /// neither an id nor a mailbox can hold a comma.
    fn parse(text: &str) -> Result<Self, String> {
        let mut fields = text.split(',');
        match (fields.next(), fields.next(), fields.next(), fields.next()) {
            (Some(request), Some(reviewer), Some(after), None) => Ok(Self::new(
                request.trim(),
                reviewer.trim(),
                after
                    .trim()
                    .parse()
                    .map_err(|_| format!("`{text}`: after_seq is a whole number"))?,
            )),
            _ => Err(format!(
                "`{text}`: an ask is <request>,<reviewer>,<after_seq>"
            )),
        }
    }
}

/// An ask as a request gives it: its text form or its fields. For the
/// schema only.
#[derive(JsonSchema)]
#[serde(untagged)]
#[allow(dead_code)]
enum AskForm {
    /// `<request>,<reviewer>,<after_seq>`.
    Text(String),
    Fields(Ask),
}

/// `msg answered`'s request: the CLI's arguments, by their long names.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnsweredRequest {
    /// The asks, answered in this order: at most [`MAX_ASKS`].
    #[serde(default, deserialize_with = "asks")]
    #[schemars(with = "Vec<AskForm>")]
    pub ask: Vec<Ask>,
    /// The message kinds that answer (default `findings`).
    #[serde(default, deserialize_with = "list")]
    pub kind: Vec<String>,
}

impl AnsweredRequest {
    /// The request from the CLI's texts: each ask as
    /// `<request>,<reviewer>,<after_seq>`, and the kinds as given. A
    /// malformed ask is a usage error.
    pub fn from_texts(ask: &[String], kind: &[String]) -> Result<Self, GraphError> {
        let ask = ask
            .iter()
            .map(|text| Ask::parse(text).map_err(|why| usage(Code::UsageInvalidArguments, why)))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            ask,
            kind: kind.to_vec(),
        })
    }
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Answer {
    pub request: String,
    pub reviewer: String,
    pub after_seq: u64,
    /// Whether the request names a message or a conversation the store
    /// holds. An unknown one is never answered.
    pub known: bool,
    pub answered: bool,
    /// The earliest answering message's seq.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AnsweredData {
    /// The kinds that answered.
    pub kinds: Vec<String>,
    /// One per ask, in the asks' order.
    pub answers: Vec<Answer>,
}

/// `after_seq` as a number or as its digits.
fn whole<'de, D>(d: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    crate::op::count(d)?.ok_or_else(|| D::Error::custom("after_seq is a whole number"))
}

/// The asks as one text, a list of texts, or a list of objects.
fn asks<'de, D>(d: D) -> Result<Vec<Ask>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    use serde_json::Value;
    let one = |item: Value| -> Result<Ask, D::Error> {
        match item {
            Value::String(s) => Ask::parse(&s).map_err(D::Error::custom),
            Value::Object(_) => serde_json::from_value(item).map_err(D::Error::custom),
            _ => Err(D::Error::custom(
                "an ask is <request>,<reviewer>,<after_seq> or an object with those fields",
            )),
        }
    };
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items.into_iter().map(one).collect(),
        Some(item) => Ok(vec![one(item)?]),
    }
}

/// `msg.answered`: each ask's answer, from one read of the store.
pub(crate) fn answered(call: &Call, req: &AnsweredRequest) -> Report<AnsweredData> {
    let read = || {
        if req.ask.len() > MAX_ASKS {
            return Err(usage(
                Code::UsageInvalidArguments,
                format!("one call answers at most {MAX_ASKS} asks"),
            )
            .with_hint("split the asks across calls"));
        }
        for ask in &req.ask {
            check_message_id(&ask.request)?;
            check_mailbox(&ask.reviewer)?;
        }
        let mut kinds: Vec<String> = Vec::new();
        for kind in &req.kind {
            check_kind(kind)?;
            if !kinds.contains(kind) {
                kinds.push(kind.clone());
            }
        }
        if kinds.is_empty() {
            kinds.push(DEFAULT_KIND.to_owned());
        }
        // Anyone reads threads; a human must still be one.
        actor::human_actor(call)?;
        let asks: Vec<StoreAsk> = req
            .ask
            .iter()
            .map(|a| StoreAsk {
                request: a.request.clone(),
                reviewer: a.reviewer.clone(),
                after_seq: a.after_seq,
            })
            .collect();
        let found = report_store(call, |store| {
            store.answered(&asks, &kinds).map_err(mail_error)
        })?
        .unwrap_or_else(|| {
            vec![
                Answered {
                    known: false,
                    seq: None,
                };
                asks.len()
            ]
        });
        let answers = req
            .ask
            .iter()
            .zip(found)
            .map(|(ask, found)| Answer {
                request: ask.request.clone(),
                reviewer: ask.reviewer.clone(),
                after_seq: ask.after_seq,
                known: found.known,
                answered: found.seq.is_some(),
                seq: found.seq,
            })
            .collect();
        Ok(AnsweredData { kinds, answers })
    };
    report(read())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &std::path::Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}");
    }

    /// A folder removed when the test ends.
    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    /// The budget, end to end: one `msg.answered` call of 1,000 asks
    /// through the registry ([`crate::Call::run_as`]: the row's admission,
    /// the request's checks, the store open, one query against 12,000
    /// messages, the answer built), with no process started.
    #[test]
    fn a_thousand_asks_through_the_operation_fit_the_budget() {
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!(
            "mdkg-api-answered-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(dir.join(".mdkg")).expect("dir");
        let scratch = Scratch(std::fs::canonicalize(&dir).expect("canonical"));
        let root = scratch.0.clone();
        std::fs::write(root.join(".mdkg/config.json"), "{}\n").expect("config");
        crate::test_git::init(&root, "main");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "init"]);
        let path = root.join(".git/mdkg/coord.sqlite");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("store dir");
        drop(
            mdkg_coord_sqlite::Store::open_with(
                &path,
                7_200_000,
                mdkg_coord_sqlite::Upgrade::Allow,
            )
            .expect("store"),
        );
        // 1,000 requests, each in its own conversation, 18 reviewers, every
        // other one answered, and 10,000 notes as noise.
        let asks: Vec<Ask> = {
            let mut db = rusqlite::Connection::open(&path).expect("store");
            let tx = db.transaction().expect("tx");
            let insert = |id: &str, context: &str, kind: &str, sender: &str| -> u64 {
                tx.execute(
                    "INSERT INTO msg_messages (message_id, context_id, kind, sender, \
                     reference_ids, digest, request_digest, size, retention, sent_ms) \
                     VALUES (?1, ?2, ?3, ?4, '[]', '', '', 0, 'durable', 0)",
                    [id, context, kind, sender],
                )
                .expect("message row");
                tx.last_insert_rowid() as u64
            };
            let mut asks = Vec::new();
            for i in 0..1_000u32 {
                let context = format!("rr-{i}");
                let reviewer = format!("reviewer-{}", i % 18);
                let seq = insert(&context, &context, "review_request", "orchestrator");
                for n in 0..10 {
                    insert(&format!("{context}-n{n}"), &context, "note", &reviewer);
                }
                if i % 2 == 0 {
                    insert(&format!("{context}-f"), &context, "findings", &reviewer);
                }
                asks.push(Ask::new(context, reviewer, seq));
            }
            tx.commit().expect("commit");
            asks
        };
        let kernel = crate::Kernel::new(crate::Options::default());
        let graph = kernel
            .open(&root, crate::OpenOptions::default())
            .expect("graph");
        let call = graph
            .call(crate::Caller {
                actor: Some("tester".into()),
                ..crate::Caller::this_process()
            })
            .expect("call");
        let graph = call.graph().expect("graph");
        // Seed the scratch key outside the timed region. This open also
        // consumes the graph's one-use upgrade check before either timer.
        let (store, writable) = graph.open_store_or_read_only().expect("durable open");
        assert!(writable);
        store
            .expect("store")
            .check_alone(&mut |tx| {
                tx.execute_batch(
                    "CREATE TABLE calibration_messages (
                        seq INTEGER PRIMARY KEY,
                        message_id TEXT NOT NULL UNIQUE
                    );
                    INSERT INTO calibration_messages SELECT seq, message_id FROM msg_messages;",
                )?;
                Ok(true)
            })
            .expect("calibration table");
        let req = AnsweredRequest {
            ask: asks,
            kind: Vec::new(),
        };
        let calibration = || {
            let started = Instant::now();
            let (store, writable) = graph
                .open_store_or_read_only()
                .expect("calibration durable open");
            assert!(writable);
            let mut store = store.expect("calibration store");
            store
                .check_alone(&mut |tx| {
                    let mut seek =
                        tx.prepare("SELECT seq FROM calibration_messages WHERE message_id = ?1")?;
                    for _ in 0..16 {
                        for ask in &req.ask {
                            let seq = seek.query_row([&ask.request], |row| row.get::<_, i64>(0))?;
                            assert_eq!(seq, ask.after_seq as i64);
                        }
                    }
                    Ok(true)
                })
                .expect("calibration immediate transaction");
            drop(store);
            started.elapsed()
        };

        let spawned = mdkg_git::children::spawned_here();
        let mut before = calibration();
        let mut runs: [_; 15] = std::array::from_fn(|_| {
            let req = req.clone();
            let started = Instant::now();
            let found = call.run_as::<_, AnsweredData>("msg.answered", req);
            let operation = started.elapsed();
            let after = calibration();
            let reference = (before + after) / 2;
            before = after;
            let data = found.data.as_ref().expect("answered");
            assert_eq!(data.answers.len(), 1_000);
            for (i, answer) in data.answers.iter().enumerate() {
                assert!(answer.known);
                assert_eq!(answer.answered, i % 2 == 0, "{answer:?}");
            }
            (operation.div_duration_f64(reference), operation, reference)
        });
        assert_eq!(mdkg_git::children::spawned_here(), spawned);
        runs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (median, operation, reference) = runs[runs.len() / 2];
        eprintln!(
            "msg.answered: {} ratios, median {median:.3} ({operation:?} / {reference:?}), \
             range {:.3} to {:.3}",
            runs.len(),
            runs[0].0,
            runs[runs.len() - 1].0
        );
        // Divide each call by the mean of the durable scratch lookups on
        // either side. Across 20 runs, including runs under load, medians
        // ranged from 0.821 to 1.156. The limit is below twice the minimum
        // (1.642).
        let limit = 1.45;
        assert!(median < limit, "median ratio {median:.3} >= {limit}");
    }

    fn request(value: serde_json::Value) -> Result<AnsweredRequest, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn asks_come_as_text_lists_or_objects() {
        let one = request(serde_json::json!({"ask": "req-1,rev,7"})).expect("one");
        assert_eq!(one.ask, vec![Ask::new("req-1", "rev", 7)]);
        let many = request(serde_json::json!({
            "ask": ["req-1,role:reviewer,0", {"request": "ctx", "reviewer": "rev", "after_seq": "3"}],
            "kind": "findings,note",
        }))
        .expect("many");
        assert_eq!(
            many.ask,
            vec![
                Ask::new("req-1", "role:reviewer", 0),
                Ask::new("ctx", "rev", 3)
            ]
        );
        assert_eq!(many.kind, vec!["findings", "note"]);
        for bad in [
            serde_json::json!({"ask": "req-1,rev"}),
            serde_json::json!({"ask": "req-1,rev,7,8"}),
            serde_json::json!({"ask": "req-1,rev,-1"}),
            serde_json::json!({"ask": [7]}),
            serde_json::json!({"ask": {"request": "r", "reviewer": "v"}}),
        ] {
            assert!(request(bad.clone()).is_err(), "{bad}");
        }
    }
}
