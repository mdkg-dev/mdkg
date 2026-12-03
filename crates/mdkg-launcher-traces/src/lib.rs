//! The launcher trace corpus: what the frozen launcher (mdkg-run, run as
//! `mdkg agents up`) did in each scenario, recorded once at a pinned commit
//! against the fake harness (`mdkg-fake-harness`). The replacement launcher
//! must reproduce it. It is a migration oracle (DKERNELFIRST): frozen,
//! owned by one task, with an expiry, and deleted with mdkg-run at the
//! cutover. No test ever runs mdkg-run against it.
//!
//! A trace ([`Trace`]) holds:
//! - the launcher invocations and what they printed ([`Step`]);
//! - each harness invocation: its argv, working folder, environment
//!   (allowlisted names, paths as placeholders) and stdin ([`HarnessCall`]);
//! - every kernel call, in order ([`KernelCall`]):
//!   - each write as the store's own record chain holds it: the call's
//!     record (its actor, kind, subjects and body, which carries a
//!     coordinator command's outcome) and the inputs the record leaves out,
//!     such as a send's parts and the sender's mailboxes;
//!   - each mail read (a wake look, an inbox read) with what it was asked
//!     and what it answered, at the point in the chain it read;
//! - the final store state ([`State`]).
//!
//! [`replay`] applies a trace's kernel calls to a scratch store through the
//! store's own write functions, asks each recorded read again of the store
//! as it stands at that point (a read that answers otherwise fails it),
//! //! and returns the state it reaches, which must equal the recorded one.
//! [`state_of`] reads a store's state the same way, so a later launcher's
//! run can be compared with a trace.
//!
//! The recorder, and the debug-build call journal it read the launcher's
//! reads and send inputs from, ran once at the pinned commit
//! (`oracle.recorded_from`) and were then deleted: an oracle has no
//! product caller (P3TRACE amendment 2). They stay in that commit's
//! history.

#![deny(dead_code, unused)]

use std::collections::BTreeMap;
use std::path::Path;

use mdkg_coord::Command;
use mdkg_coord_sqlite::mail::{
    CLEAR_RECORD, FAULT_SENDER, FaultOut, FaultSent, InboxQuery, Outgoing, Retention, Shown, To,
};
use mdkg_coord_sqlite::mail::{Inbox, Message};
use mdkg_coord_sqlite::{Store, lifecycle, log};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// The trace format.
pub const SCHEMA: &str = "mdkg.launcher-trace.v1";

/// The task that owns the corpus, and deletes it at the cutover.
pub const OWNER: &str = "task-01a1f4db-f5b5-76d7-b847-3c1cdca26227";

/// The day the corpus expires (DECISION in its task): the replay test
/// fails from then on, so the oracle can't outlive its migration unseen.
pub const EXPIRES: &str = "2027-03-01";

/// A mail read's kind in a trace: one of the store's inbox reads (a wake
/// look, `msg wait`, `msg inbox`, a pending or receipt read), all one
/// function in the store.
pub const READ_KIND: &str = "mail.inbox";

/// The placeholder for the scenario's scratch folder in a trace.
pub const SCRATCH: &str = "${scratch}";

/// Where every scenario was recorded, each in `<root>/<scenario>`: a fixed
/// folder naming no user, so the store's own data (a fault's body names
/// the agent's worktree, and its digest covers it) can be written as
/// `${scratch}` in a trace and put back exactly by the replay.
pub const RECORDING_ROOT: &str = "/private/tmp/mdkg-launcher-traces";

/// The folder `scenario` was recorded in, which `${scratch}` stands for.
pub fn scratch_of(scenario: &str) -> String {
    format!("{RECORDING_ROOT}/{scenario}")
}

/// Every string in `v` with `from` written as `to`.
pub fn rewrite(v: &mut Value, from: &str, to: &str) {
    match v {
        Value::String(s) if s.contains(from) => *s = s.replace(from, to),
        Value::Array(a) => a.iter_mut().for_each(|x| rewrite(x, from, to)),
        Value::Object(m) => {
            let old = std::mem::take(m);
            for (k, mut x) in old {
                rewrite(&mut x, from, to);
                m.insert(
                    if k.contains(from) {
                        k.replace(from, to)
                    } else {
                        k
                    },
                    x,
                );
            }
        }
        _ => {}
    }
}

/// `state` with its scenario's folder written as `${scratch}`, as a trace
/// holds it.
pub fn placehold(state: &State, scenario: &str) -> Result<State, String> {
    let mut v = serde_json::to_value(state).map_err(|e| e.to_string())?;
    rewrite(&mut v, &scratch_of(scenario), SCRATCH);
    serde_json::from_value(v).map_err(|e| e.to_string())
}

/// The record kinds that are a call's own effect, not a call: the replay
/// expects them back from the call that makes them. The genesis comes
/// with the store; a send records what it answers; an ack or a send
/// purges what it ends; a limit fault's send records the limit.
pub const EFFECT_KINDS: &[&str] = &["log.genesis", "msg.answered", "msg.purge", "limit.reached"];

/// The `via` of an ack the store makes itself inside another call: a fault
/// send acks the faults it supersedes, a fault clear the copies it ends.
pub const EFFECT_ACKS: &[&str] = &["supersede", "clear"];

/// Whether the record of `kind` with `body` is an effect of the call that
/// wrote the record before it, rather than a call ([`EFFECT_KINDS`],
/// [`EFFECT_ACKS`]).
pub fn is_effect(kind: &str, body: &Map<String, Value>) -> bool {
    EFFECT_KINDS.contains(&kind)
        || (kind == "msg.ack"
            && body["by"] == mdkg_coord_sqlite::log::SYSTEM_ACTOR
            && body["via"]
                .as_str()
                .is_some_and(|v| EFFECT_ACKS.contains(&v)))
}

/// One recorded scenario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trace {
    pub schema: String,
    /// The scenario's name, also the file's stem.
    pub scenario: String,
    /// What the scenario drives, in a sentence or two.
    pub summary: String,
    pub oracle: Oracle,
    /// What the scenario could not drive through the fake harness, each
    /// with its DECISION.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gaps: Vec<String>,
    /// The graph's agents config and the store's lease TTL.
    pub setup: Value,
    /// The commands run, in order: the setup's mail and the launcher's
    /// invocations, with their exit codes and output.
    pub steps: Vec<Step>,
    pub harness_calls: Vec<HarnessCall>,
    pub kernel_calls: Vec<KernelCall>,
    pub final_state: State,
    /// The launcher's own files after the scenario (its run folder: agent
    /// state, loop guard, retries, progress), for the launcher that
    /// replaces it. Not kernel state: the replay doesn't read it.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub launcher_state: Value,
}

/// The oracle's terms (DKERNELFIRST): what it records, who owns it, when
/// it expires, and what replaces it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oracle {
    /// The task that owns the corpus.
    pub owner: String,
    /// `YYYY-MM-DD`.
    pub expires: String,
    /// The commit the launcher was built from (40 hex digits).
    pub recorded_from: String,
    /// The implementation recorded.
    pub implementation: String,
    /// What must reproduce it.
    pub replacement: String,
    /// When and how the corpus is deleted.
    pub deletion: String,
    /// The decision that approved it.
    pub approved: String,
}

/// One command a scenario ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// `mdkg` and its arguments (`${mdkg}` is the binary); or a signal the
    /// recorder sent (`kill -KILL <process group>`).
    pub argv: Vec<String>,
    /// Its exit code; `null` for one killed or still running when the
    /// step ended.
    pub exit: Option<i32>,
    /// What it printed on stdout: one JSON value per line it printed as
    /// JSON, else the line as a string.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stdout: Vec<Value>,
    /// What the step is for.
    pub note: String,
}

/// One harness invocation, as the fake harness recorded it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessCall {
    /// The program the launcher ran (`${fake}` for the fake harness).
    pub program: String,
    /// Its arguments, with the working folder as `${cwd}` (the agent's
    /// folder: its state in `launcher_state` names it).
    pub argv: Vec<String>,
    /// The variables the fake's allowlist keeps (never a credential-shaped
    /// name), values with paths as placeholders.
    pub env: BTreeMap<String, String>,
    pub stdin: String,
}

/// One kernel call: a write, as the record the store wrote for it and the
/// inputs the record doesn't carry; or a read ([`READ_KIND`]), as what it
/// was asked and what it answered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KernelCall {
    /// Its place in the store's record chain: a write's own record; for a
    /// read, the last record it saw.
    pub seq: u64,
    pub actor: String,
    pub kind: String,
    pub subject: Vec<String>,
    /// The record's body: a coordinator command and its outcome, or what a
    /// mail write did.
    pub body: Map<String, Value>,
    /// An effect of the call before it ([`is_effect`]), not a call of its
    /// own.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub effect: bool,
    /// A read: it wrote nothing, and its `result` is what it answered.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read: bool,
    /// What the call was given that its record leaves out: a send's whole
    /// input as the store was given it, an ack's outcome, a listing's
    /// time; a read's selection and clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    /// A read's answer, as [`answer`] writes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// A store's state, as [`state_of`] reads it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// The record chain, without what a replay can't reproduce: each
    /// record's time and hash links, and the genesis record's store id and
    /// actor.
    pub log: Vec<Value>,
    /// Every other table but `meta` (the store's id and chain head), each
    /// row as an object, in key order. The coordinator's state is parsed.
    pub tables: BTreeMap<String, Vec<Value>>,
}

/// The corpus, built into the crate so a caller needs no path to it: each
/// scenario's name and its trace file's text, in name order. A trace file
/// not named here fails the replay test.
pub const CORPUS: &[(&str, &str)] = &[
    (
        "crash-and-restart",
        include_str!("../traces/crash-and-restart.json"),
    ),
    ("drain", include_str!("../traces/drain.json")),
    ("loop-guard", include_str!("../traces/loop-guard.json")),
    (
        "orchestrator-woken-by-mail",
        include_str!("../traces/orchestrator-woken-by-mail.json"),
    ),
    (
        "rate-limit-retry",
        include_str!("../traces/rate-limit-retry.json"),
    ),
    ("resume", include_str!("../traces/resume.json")),
    (
        "reviewer-turn",
        include_str!("../traces/reviewer-turn.json"),
    ),
    ("worker-turn", include_str!("../traces/worker-turn.json")),
];

/// Every trace in the corpus, with its scenario's name, in name order.
pub fn corpus() -> Result<Vec<(&'static str, Trace)>, String> {
    CORPUS
        .iter()
        .map(|(name, text)| {
            let trace: Trace =
                serde_json::from_str(text).map_err(|e| format!("{name} is no trace: {e}"))?;
            Ok((*name, trace))
        })
        .collect()
}

/// A number the trace's setup names.
fn setup_number(trace: &Trace, key: &str) -> Result<u64, String> {
    trace.setup[key]
        .as_u64()
        .ok_or_else(|| format!("the setup names no {key}"))
}

/// Applies `trace`'s kernel calls, in order, to a new store at `store`,
/// each as its recorded actor, with `${scratch}` put back as the folder it
/// was recorded in, and returns the state reached, as a trace holds it
/// ([`placehold`]). A coordinator command must give its recorded outcome,
/// and a read its recorded answer, asked of the store as the replay has it
/// then and writing nothing; a kind the replay doesn't know is refused, so
/// a trace can't hold a call nothing checks.
pub fn replay(trace: &Trace, store: &Path) -> Result<State, String> {
    if store.exists() {
        return Err(format!(
            "{} exists: replay into a new store",
            store.display()
        ));
    }
    let mut opened =
        Store::open(store, setup_number(trace, "store_ttl_ms")?).map_err(|e| e.to_string())?;
    // As each mail call sets it from the graph's config.
    let grace = u32::try_from(setup_number(trace, "ack_grace_days")?).map_err(|e| e.to_string())?;
    opened.set_ack_grace_days(grace);
    let folder = scratch_of(&trace.scenario);
    for call in &trace.kernel_calls {
        if call.effect {
            continue;
        }
        let mut v = serde_json::to_value(call).map_err(|e| e.to_string())?;
        rewrite(&mut v, SCRATCH, &folder);
        let call: KernelCall = serde_json::from_value(v).map_err(|e| e.to_string())?;
        let applied = if call.read {
            check_read(store, &call)
        } else {
            log::with_call_record(&call.actor, None, || apply(&mut opened, store, &call))
        };
        applied.map_err(|e| format!("seq {} ({} by {}): {e}", call.seq, call.kind, call.actor))?;
    }
    drop(opened);
    placehold(&state_of(store)?, &trace.scenario)
}

fn apply(store: &mut Store, path: &Path, call: &KernelCall) -> Result<(), String> {
    let input = || call.input.as_ref().ok_or("the call has no input");
    let num = |v: &Value, k: &str| v[k].as_u64().ok_or(format!("input names no {k}"));
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    match call.kind.as_str() {
        k if log::COORDINATOR_KINDS.contains(&k) => {
            let command: Command = serde_json::from_value(call.body["command"].clone())
                .map_err(|e| format!("not a command: {e}"))?;
            let outcome = store.execute(&command).map_err(|e| e.to_string())?;
            let outcome = serde_json::to_value(outcome).map_err(|e| e.to_string())?;
            if outcome != call.body["outcome"] {
                return Err(format!(
                    "the command gave {outcome}, the trace {}",
                    call.body["outcome"]
                ));
            }
            Ok(())
        }
        "msg.send" if call.body["sender"] == FAULT_SENDER => {
            let input = input()?;
            let text = |k: &str| input[k].as_str().ok_or(format!("input names no {k}"));
            let to = strings(&call.body["to"]);
            let parts = input["outgoing"]["parts"].clone();
            let fault = FaultOut {
                fault_id: text("fault_id")?,
                agent: text("agent")?,
                code: text("code")?,
                to: &to,
                human_hold_days: u32::try_from(num(&input["outgoing"], "human_hold_days")?)
                    .map_err(|e| e.to_string())?,
                now_ms: num(&input["outgoing"], "now_ms")?,
            };
            match store
                .send_fault(&fault, |_| {
                    Ok::<_, mdkg_coord_sqlite::mail::MailError>(parts)
                })
                .map_err(|e| e.to_string())?
            {
                FaultSent::Sent { .. } => Ok(()),
                other => Err(format!("the fault wasn't sent: {other:?}")),
            }
        }
        CLEAR_RECORD => {
            let input = input()?;
            let agent = call.body["agent"].as_str().ok_or("no agent")?;
            let condition = input["condition"]
                .as_str()
                .ok_or("input names no condition")?;
            store
                .clear_faults(agent, condition, num(input, "now_ms")?)
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        "msg.send" => {
            let out = outgoing(input()?)?;
            if out.message_id != call.body["message_id"] {
                return Err("the send's input is another message's".into());
            }
            store.send(&out).map_err(|e| e.to_string())?;
            Ok(())
        }
        "msg.shown" => {
            let now = num(input()?, "now_ms")?;
            let mut listed = Vec::new();
            let mut mailboxes = Vec::new();
            for shown in call.body["shown"].as_array().into_iter().flatten() {
                let id = shown["message_id"].as_str().ok_or("no message id")?;
                let (seq, digest) = message_digest(path, id)?;
                if !listed.iter().any(|s: &Shown| s.message_id == id) {
                    listed.push(Shown {
                        seq,
                        message_id: id.into(),
                        digest,
                    });
                }
                let mailbox = shown["mailbox"].as_str().ok_or("no mailbox")?.to_owned();
                if !mailboxes.contains(&mailbox) {
                    mailboxes.push(mailbox);
                }
            }
            store
                .mark_shown(&listed, &mailboxes, now)
                .map_err(|e| e.to_string())
        }
        "msg.ack" => {
            let input = input()?;
            let b = &call.body;
            let mut ids = Vec::new();
            let mut mailboxes = Vec::new();
            for acked in b["acked"].as_array().into_iter().flatten() {
                let id = acked["message_id"]
                    .as_str()
                    .ok_or("no message id")?
                    .to_owned();
                let mailbox = acked["mailbox"].as_str().ok_or("no mailbox")?.to_owned();
                if !ids.contains(&id) {
                    ids.push(id);
                }
                if !mailboxes.contains(&mailbox) {
                    mailboxes.push(mailbox);
                }
            }
            let by = b["by"].as_str().ok_or("no acking actor")?;
            store
                .ack(
                    &ids,
                    &mailboxes,
                    by,
                    b["via"].as_str(),
                    input["outcome"].as_str(),
                    num(input, "now_ms")?,
                )
                .map_err(|e| e.to_string())?;
            Ok(())
        }
        lifecycle::KIND => {
            let body = call.body.clone();
            lifecycle::append(path, call.subject.clone(), || body).map_err(|e| e.to_string())?;
            Ok(())
        }
        other => Err(format!("the replay knows no kernel call `{other}`")),
    }
}

/// The message that woke `agent` while it waited, as `trace` shows it,
/// kernel calls and steps alone. In order:
/// - a read by `agent` that found nothing: it was waiting;
/// - a send to `agent` (not a receipt, which never wakes it) after it;
/// - a read by `agent`, after the send's record, that lists the message;
/// - `agent`'s turn showing the message (its `msg.shown`), after the send.
///
/// The agent must also have run only under a supervisor started before
/// (no `--once` pass for it), so nothing but the mail's arrival can have
/// started its turn.
pub fn woken_by_mail(trace: &Trace, agent: &str) -> Result<String, String> {
    let runs_agent =
        |s: &Step| s.argv.iter().any(|a| a == "up") && s.argv.iter().any(|a| a == agent);
    if trace
        .steps
        .iter()
        .any(|s| runs_agent(s) && s.argv.iter().any(|a| a == "--once"))
    {
        return Err(format!("a `--once` pass runs {agent}"));
    }
    if !trace.steps.iter().any(runs_agent) {
        return Err(format!("no supervisor runs {agent}"));
    }
    let by_agent = |c: &KernelCall| c.read && c.actor == agent;
    let lists = |c: &KernelCall, id: &str| {
        c.result.as_ref().is_some_and(|r| {
            r["messages"]
                .as_array()
                .is_some_and(|m| m.iter().any(|m| m["message_id"] == id))
        })
    };
    let calls = &trace.kernel_calls;
    let waiting = calls
        .iter()
        .position(|c| {
            by_agent(c)
                && c.result
                    .as_ref()
                    .is_some_and(|r| r["messages"].as_array().is_some_and(Vec::is_empty))
        })
        .ok_or(format!("no read shows {agent} waiting with no mail"))?;
    let (at, send) = calls
        .iter()
        .enumerate()
        .skip(waiting + 1)
        .find(|(_, c)| {
            !c.read
                && !c.effect
                && c.kind == "msg.send"
                && c.body["kind"] != "receipt"
                && c.body["to"]
                    .as_array()
                    .is_some_and(|to| to.iter().any(|t| t == agent))
        })
        .ok_or(format!("no mail reaches {agent} while it waits"))?;
    let id = send.body["message_id"]
        .as_str()
        .ok_or("the send names no message")?
        .to_string();
    let woke = calls[at + 1..]
        .iter()
        .position(|c| by_agent(c) && c.seq >= send.seq && lists(c, &id))
        .ok_or(format!("no read by {agent} after the send lists {id}"))?;
    calls[at + 1 + woke..]
        .iter()
        .find(|c| {
            !c.read
                && c.kind == "msg.shown"
                && c.actor == agent
                && c.body["shown"]
                    .as_array()
                    .is_some_and(|s| s.iter().any(|s| s["message_id"] == id.as_str()))
        })
        .ok_or(format!("{agent}'s turn never shows {id}"))?;
    Ok(id)
}

/// A send's input as the store was given it (the recorded `Outgoing`).
/// A send the journal says carried a decision's grant or a flow isn't one
/// [`Store::send`] makes, and is refused rather than replayed otherwise.
fn outgoing(input: &Value) -> Result<Outgoing, String> {
    if input["decision"] != json!(false) || !input["flow"].is_null() {
        return Err("the replay replays no decision's or flow's send".into());
    }
    let o = &input["outgoing"];
    let text = |k: &str| o[k].as_str().map(str::to_owned);
    let num = |k: &str| {
        o[k].as_u64()
            .ok_or(format!("the send's input names no {k}"))
    };
    let to = match (&o["to"]["room"], &o["to"]["mailboxes"]) {
        (Value::String(room), _) => To::Room(room.clone()),
        (_, Value::Array(m)) => To::Mailboxes(texts(m)),
        _ => return Err("the send's input names no recipients".into()),
    };
    Ok(Outgoing {
        message_id: text("message_id").ok_or("the send's input names no message")?,
        context_id: text("context_id"),
        kind: text("kind").ok_or("the send's input names no kind")?,
        sender: text("sender").ok_or("the send's input names no sender")?,
        via: text("via"),
        sender_mailboxes: o["sender_mailboxes"]
            .as_array()
            .map(|a| texts(a))
            .unwrap_or_default(),
        to,
        reference_ids: o["reference_ids"]
            .as_array()
            .map(|a| texts(a))
            .unwrap_or_default(),
        parts: o["parts"].clone(),
        retention: o["retention"]
            .as_str()
            .and_then(Retention::parse)
            .ok_or("the send's input names no retention")?,
        human_hold_days: u32::try_from(num("human_hold_days")?).map_err(|e| e.to_string())?,
        now_ms: num("now_ms")?,
    })
}

fn texts(a: &[Value]) -> Vec<String> {
    a.iter()
        .filter_map(|s| s.as_str().map(str::to_owned))
        .collect()
}

/// Asks `call`'s read again of the store at `path` as it stands, read-only
/// (no purge, no mark, no record), with the read's own selection and
/// clock, and fails unless it answers what the trace recorded.
fn check_read(path: &Path, call: &KernelCall) -> Result<(), String> {
    if call.kind != READ_KIND {
        return Err(format!("the replay knows no read `{}`", call.kind));
    }
    let input = call.input.as_ref().ok_or("the read has no input")?;
    let q = &input["query"];
    let list = |v: &Value| v.as_array().map(|a| texts(a)).unwrap_or_default();
    let now = input["now_ms"].as_u64().ok_or("the read names no clock")?;
    let query = InboxQuery {
        mailboxes: list(&q["mailboxes"]),
        room: q["room"].as_str().map(str::to_owned),
        kinds: list(&q["kinds"]),
        room_kinds: list(&q["room_kinds"]),
        after: q["after"].as_u64(),
        all: q["all"].as_bool().unwrap_or_default(),
        limit: q["limit"]
            .as_u64()
            .map(|l| usize::try_from(l).unwrap_or(usize::MAX)),
        now_ms: now,
        ..InboxQuery::default()
    };
    let senders = list(&input["senders"]);
    let mut store = Store::open_read_only(path)
        .map_err(|e| e.to_string())?
        .ok_or("no store to read")?;
    let mailbox = input["mailbox"].as_str();
    let (inbox, mailboxes) = match (input["actor"].as_str(), input["unanswered"].as_bool()) {
        (Some(actor), Some(true)) => store.pending_for_actor(
            actor,
            query.after.unwrap_or_default(),
            query.limit.unwrap_or(usize::MAX),
            || now,
        ),
        (Some(actor), _) => store.peek_inbox_for_actor(&query, &senders, actor, mailbox, || now),
        (None, _) => store
            .inbox_from(&query, &senders)
            .map(|inbox| (inbox, query.mailboxes.clone())),
    }
    .map_err(|e| e.to_string())?;
    let got = answer(&inbox, &mailboxes);
    let want = call
        .result
        .as_ref()
        .ok_or("the read has no recorded answer")?;
    if &got != want {
        return Err(format!("the store answers {got}, the trace {want}"));
    }
    Ok(())
}

/// A message's number and body digest in the store at `path`.
fn message_digest(path: &Path, id: &str) -> Result<(u64, String), String> {
    let conn = read_only(path)?;
    conn.query_row(
        "SELECT seq, digest FROM msg_messages WHERE message_id = ?1",
        [id],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )
    .map(|(seq, digest)| (u64::try_from(seq).unwrap_or_default(), digest))
    .map_err(|e| format!("no message {id}: {e}"))
}

/// The store at `path`, opened read-only through the store's own guard
/// for persisted-store reads (a non-regular file or a dangling link is
/// refused; a missing or empty one is no store).
fn read_only(path: &Path) -> Result<Connection, String> {
    Store::open_raw_read_only(path)
        .map_err(|e| format!("can't open {}: {e}", path.display()))?
        .ok_or_else(|| format!("no store at {}", path.display()))
}

/// The record chain at `path`, each record parsed, oldest first.
pub fn records(path: &Path) -> Result<Vec<Map<String, Value>>, String> {
    let conn = read_only(path)?;
    let mut stmt = conn
        .prepare("SELECT record FROM log ORDER BY seq")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    rows.map(|text| {
        let text = text.map_err(|e| e.to_string())?;
        serde_json::from_str(&text).map_err(|e| format!("a record isn't JSON: {e}"))
    })
    .collect()
}

/// The state of the store at `path`.
pub fn state_of(path: &Path) -> Result<State, String> {
    let log = records(path)?
        .into_iter()
        .map(|mut r| {
            for k in ["ts", "prev", "v"] {
                r.remove(k);
            }
            // The genesis comes with whichever process made the store.
            if r.get("kind").and_then(Value::as_str) == Some("log.genesis") {
                r.insert("actor".into(), json!(""));
                r.insert("body".into(), json!({}));
                r.insert("subject".into(), json!([]));
            }
            if let Some(Value::Object(body)) = r.get_mut("body") {
                body.remove(log::TRACEPARENT_KEY);
            }
            Value::Object(r)
        })
        .collect();
    let conn = read_only(path)?;
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND name NOT LIKE 'sqlite_%' AND name NOT IN ('log', 'meta') ORDER BY name",
        )
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<_, _>>()
        })
        .map_err(|e| e.to_string())?;
    let mut tables = BTreeMap::new();
    for name in names {
        let rows = table(&conn, &name)?;
        if !rows.is_empty() {
            tables.insert(name, rows);
        }
    }
    Ok(State { log, tables })
}

/// Every row of `name`, in its primary key's order (rowid order for one
/// with none), each as an object of its columns; JSON text columns parsed.
fn table(conn: &Connection, name: &str) -> Result<Vec<Value>, String> {
    let quoted = format!("\"{}\"", name.replace('"', "\"\""));
    let keys: Vec<String> = conn
        .prepare(&format!(
            "SELECT name, pk FROM pragma_table_info({})",
            sql_text(name)
        ))
        .and_then(|mut s| {
            let mut keyed: Vec<(i64, String)> = s
                .query_map([], |r| Ok((r.get::<_, i64>(1)?, r.get::<_, String>(0)?)))?
                .collect::<Result<_, _>>()?;
            keyed.retain(|(pk, _)| *pk > 0);
            keyed.sort();
            Ok(keyed.into_iter().map(|(_, n)| n).collect())
        })
        .map_err(|e| e.to_string())?;
    let order = if keys.is_empty() {
        "rowid".to_string()
    } else {
        keys.iter()
            .map(|k| format!("\"{}\"", k.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut stmt = conn
        .prepare(&format!("SELECT * FROM {quoted} ORDER BY {order}"))
        .map_err(|e| e.to_string())?;
    let columns: Vec<String> = stmt.column_names().iter().map(|c| c.to_string()).collect();
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let mut obj = Map::new();
        for (i, column) in columns.iter().enumerate() {
            let value = match row.get_ref(i).map_err(|e| e.to_string())? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => json!(n),
                ValueRef::Real(f) => json!(f),
                ValueRef::Text(t) => {
                    let text = String::from_utf8_lossy(t).into_owned();
                    match serde_json::from_str::<Value>(&text) {
                        Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
                        _ => Value::String(text),
                    }
                }
                ValueRef::Blob(b) => json!({ "blob_bytes": b.len() }),
            };
            obj.insert(column.clone(), value);
        }
        out.push(Value::Object(obj));
    }
    Ok(out)
}

/// `s` as an SQL string literal.
fn sql_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// What a read answered, as a trace holds it: the mailboxes it read and
/// each message it listed. A body is its digest (and whether it was
/// purged): the digest covers it.
pub fn answer(inbox: &Inbox, mailboxes: &[String]) -> Value {
    json!({
        "mailboxes": mailboxes,
        "messages": inbox.messages.iter().map(message).collect::<Vec<_>>(),
        "cursor": inbox.cursor,
        "more": inbox.more,
    })
}

fn message(m: &Message) -> Value {
    json!({
        "seq": m.seq,
        "message_id": m.message_id,
        "context_id": m.context_id,
        "kind": m.kind,
        "sender": m.sender,
        "via": m.via,
        "room": m.room,
        "reference_ids": m.reference_ids,
        "digest": m.digest,
        "size": m.size,
        "purged": m.parts.is_none(),
        "retention": m.retention,
        "sent_ms": m.sent_ms,
        "decision": m.decision,
        "deliveries": m.deliveries.iter().map(|d| json!({
            "mailbox": d.mailbox,
            "state": d.state,
            "acked_by": d.acked_by,
            "acked_via": d.acked_via,
            "acked_ms": d.acked_ms,
            "outcome": d.outcome,
        })).collect::<Vec<_>>(),
    })
}
