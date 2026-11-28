//! R1's check (P3TRACE): each trace's kernel calls, applied to a scratch
//! store through the store's own writes, reach the trace's recorded final
//! state, and each recorded read answers, at its point in the chain, what
//! it answered when recorded. Kernel calls only: no launcher, no harness,
//! no mdkg process.

use std::path::PathBuf;

use mdkg_launcher_traces::{self as traces, Trace};

/// The scenarios R1 names, one trace each.
const SCENARIOS: &[&str] = &[
    "worker-turn",
    "reviewer-turn",
    "orchestrator-woken-by-mail",
    "rate-limit-retry",
    "loop-guard",
    "crash-and-restart",
    "drain",
    "resume",
];

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mdkg-launcher-traces-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("scratch");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn corpus() -> Vec<(&'static str, Trace)> {
    traces::corpus().expect("the corpus reads")
}

/// The corpus built into the crate is every file in `traces/`, so a file
/// recorded but not listed in `CORPUS` (or listed and deleted) fails here.
#[test]
fn the_built_in_corpus_is_the_traces_folder() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("traces");
    let mut files: Vec<String> = std::fs::read_dir(&dir)
        .expect("the traces folder")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    let built: Vec<String> = traces::CORPUS
        .iter()
        .map(|(name, _)| format!("{name}.json"))
        .collect();
    assert_eq!(files, built);
    for (name, text) in traces::CORPUS {
        let on_disk = std::fs::read_to_string(dir.join(format!("{name}.json"))).expect("a trace");
        assert_eq!(&on_disk, text, "{name}");
    }
}

#[test]
fn every_scenario_has_one_trace_with_its_oracle_terms() {
    let corpus = corpus();
    let names: Vec<&str> = corpus.iter().map(|(_, t)| t.scenario.as_str()).collect();
    let mut want = SCENARIOS.to_vec();
    want.sort_unstable();
    assert_eq!(names, want, "one trace per scenario, by file name");
    for (name, t) in &corpus {
        assert_eq!(*name, t.scenario, "a trace's name is its scenario");
        assert_eq!(t.schema, traces::SCHEMA, "{name}");
        assert_eq!(t.oracle.owner, traces::OWNER, "{name}");
        assert_eq!(t.oracle.expires, traces::EXPIRES, "{name}");
        let sha = &t.oracle.recorded_from;
        assert!(
            sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
            "{name}: recorded_from {sha} isn't a commit"
        );
        assert_eq!(
            sha, &corpus[0].1.oracle.recorded_from,
            "every trace comes from the one pinned commit"
        );
        assert!(!t.kernel_calls.is_empty(), "{name}");
        assert!(
            t.harness_calls
                .iter()
                .any(|c| c.argv.first().is_some_and(|a| a != "auth")),
            "{name}: no harness turn"
        );
    }
}

/// An expired oracle fails here, so it is deleted (or renewed by a maintainer)
/// rather than outliving its migration.
#[test]
fn the_corpus_has_not_expired() {
    let days = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        / 86_400;
    let today = civil(i64::try_from(days).expect("days"));
    assert!(
        today.as_str() < traces::EXPIRES,
        "the launcher trace corpus expired on {}: delete crates/mdkg-launcher-traces with mdkg-run (owner {})",
        traces::EXPIRES,
        traces::OWNER
    );
}

/// `YYYY-MM-DD` for a day count since 1970-01-01 (Howard Hinnant's
/// civil-from-days).
fn civil(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

#[test]
fn civil_dates() {
    assert_eq!(civil(0), "1970-01-01");
    assert_eq!(civil(20_513), "2026-03-01");
    assert_eq!(civil(20_776), "2026-11-19");
}

#[test]
fn each_traces_kernel_calls_replay_to_its_recorded_state() {
    for (name, trace) in corpus() {
        let scratch = Scratch::new(&trace.scenario);
        let store = scratch.0.join("coord.sqlite");
        let reached = traces::replay(&trace, &store)
            .unwrap_or_else(|e| panic!("{name}: the replay failed: {e}"));
        assert_eq!(
            reached.log.len(),
            trace.final_state.log.len(),
            "{name}: the replay wrote another number of records"
        );
        for (got, want) in reached.log.iter().zip(&trace.final_state.log) {
            assert_eq!(got, want, "{name}: a record differs");
        }
        let got: Vec<&String> = reached.tables.keys().collect();
        let want: Vec<&String> = trace.final_state.tables.keys().collect();
        assert_eq!(got, want, "{name}: the tables holding rows");
        for (table, rows) in &trace.final_state.tables {
            assert_eq!(
                &reached.tables[table], rows,
                "{name}: table {table} differs"
            );
        }
    }
}

/// The replay checks what it applies: a changed outcome or an unknown call
/// is refused, never skipped.
#[test]
fn a_tampered_trace_does_not_replay() {
    let (_, trace) = corpus()
        .into_iter()
        .find(|(_, t)| t.scenario == "worker-turn")
        .expect("the worker trace");
    let claim = trace
        .kernel_calls
        .iter()
        .position(|c| c.kind == "lease.claim")
        .expect("a claim");
    let mut changed = trace.clone();
    changed.kernel_calls[claim].body["outcome"] = serde_json::json!({"result": "refused"});
    let scratch = Scratch::new("tampered");
    let e = traces::replay(&changed, &scratch.0.join("a.sqlite")).expect_err("refused");
    assert!(e.contains("lease.claim"), "{e}");

    let mut unknown = trace.clone();
    unknown.kernel_calls[claim].kind = "made.up".into();
    let e = traces::replay(&unknown, &scratch.0.join("b.sqlite")).expect_err("refused");
    assert!(e.contains("knows no kernel call"), "{e}");

    // A changed body: the next read that lists it answers another digest
    // (or, with none, the state reached differs).
    let send = trace
        .kernel_calls
        .iter()
        .position(|c| c.kind == "msg.send" && !c.effect)
        .expect("a send");
    let mut body = trace.clone();
    let input = body.kernel_calls[send].input.as_mut().expect("input");
    input["outgoing"]["parts"] = serde_json::json!([{"kind": "text", "text": "another body"}]);
    match traces::replay(&body, &scratch.0.join("c.sqlite")) {
        Err(e) => assert!(e.contains(traces::READ_KIND), "{e}"),
        Ok(reached) => assert_ne!(reached, trace.final_state),
    }
}

fn trace(name: &str) -> Trace {
    corpus()
        .into_iter()
        .find(|(_, t)| t.scenario == name)
        .map(|(_, t)| t)
        .expect("the trace")
}

fn replays(trace: &Trace, name: &str) -> Result<traces::State, String> {
    let scratch = Scratch::new(name);
    traces::replay(trace, &scratch.0.join("s.sqlite"))
}

/// Every trace holds the launcher's mail reads, and every send what the
/// store was given: its sender's mailboxes and the context it named, not
/// a stand-in.
#[test]
fn every_trace_holds_its_reads_and_each_sends_whole_input() {
    for (name, t) in corpus() {
        let reads: Vec<_> = t.kernel_calls.iter().filter(|c| c.read).collect();
        assert!(!reads.is_empty(), "{name}: no reads");
        for r in &reads {
            assert_eq!(r.kind, traces::READ_KIND, "{name}");
            assert!(r.result.is_some(), "{name}: a read with no answer");
        }
        for c in t
            .kernel_calls
            .iter()
            .filter(|c| c.kind == "msg.send" && !c.read)
        {
            let out = &c.input.as_ref().expect("a send's input")["outgoing"];
            assert_eq!(out["message_id"], c.body["message_id"], "{name}");
            assert!(out["sender_mailboxes"].is_array(), "{name}");
        }
        // An import is the launcher writing for the agent: its mailboxes
        // are the launcher's, as the kernel was given them.
        if let Some(import) = t
            .kernel_calls
            .iter()
            .find(|c| c.kind == "msg.send" && c.body["via"] == "launcher" && !c.read)
        {
            let out = &import.input.as_ref().expect("input")["outgoing"];
            assert_ne!(out["sender_mailboxes"], serde_json::json!([]), "{name}");
        }
    }
}

/// F1's plant: a recorded read whose answer the store doesn't give at that
/// point fails the replay, though the final state still matches.
#[test]
fn a_read_whose_answer_differs_does_not_replay() {
    let t = trace("worker-turn");
    let at = t
        .kernel_calls
        .iter()
        .position(|c| {
            c.read
                && c.result
                    .as_ref()
                    .is_some_and(|r| r["messages"].as_array().is_some_and(|m| !m.is_empty()))
        })
        .expect("a read that found mail");
    // It found nothing, say.
    let mut empty = t.clone();
    empty.kernel_calls[at].result.as_mut().expect("answer")["messages"] = serde_json::json!([]);
    let e = replays(&empty, "read-empty").expect_err("refused");
    assert!(e.contains(traces::READ_KIND), "{e}");
    // It read at another point: before the mail it lists was sent.
    let mut early = t.clone();
    early.kernel_calls[at].seq = 1;
    let read = early.kernel_calls.remove(at);
    early.kernel_calls.insert(1, read);
    assert!(replays(&early, "read-early").is_err());
    // Another clock: a later look sees what an earlier one didn't.
    let mut answer = t.clone();
    answer.kernel_calls[at].result.as_mut().expect("answer")["cursor"] = serde_json::json!(0);
    assert!(replays(&answer, "read-cursor").is_err());
}

/// F1's plant: a send replayed with other sender mailboxes than the kernel
/// was given doesn't reach the recorded state.
#[test]
fn a_send_with_other_sender_mailboxes_does_not_replay() {
    let t = trace("orchestrator-woken-by-mail");
    // The orchestrator's handoff to w, sent as the orchestrator and so
    // skipping its own mailbox: given as w's, w is skipped instead.
    let at = t
        .kernel_calls
        .iter()
        .position(|c| {
            c.kind == "msg.send"
                && !c.read
                && c.body["sender"] == "orchestrator"
                && c.body["via"].is_null()
        })
        .expect("the handoff");
    let mut other = t.clone();
    other.kernel_calls[at].input.as_mut().expect("input")["outgoing"]["sender_mailboxes"] =
        serde_json::json!(["w"]);
    match replays(&other, "mailboxes") {
        Err(_) => {}
        Ok(state) => assert_ne!(state, t.final_state),
    }
}

/// F2: the orchestrator was waiting, idle, when the worker's reply reached
/// it, and that reply woke it: its turn shows it, after the send's record.
#[test]
fn the_waiting_orchestrator_wakes_for_the_reply() {
    let t = trace("orchestrator-woken-by-mail");
    let id = traces::woken_by_mail(&t, "orchestrator").expect("woken by the reply");
    let send = t
        .kernel_calls
        .iter()
        .find(|c| c.kind == "msg.send" && !c.read && c.body["message_id"] == id.as_str())
        .expect("its send");
    assert_eq!(send.body["sender"], "w", "the worker's reply");
    let shown = t
        .kernel_calls
        .iter()
        .find(|c| c.kind == "msg.shown" && c.actor == "orchestrator")
        .expect("the orchestrator's turn");
    assert!(
        shown.seq > send.seq,
        "its turn starts after the reply's record"
    );
}

/// F2's plant: a trace whose orchestrator was started for mail already in
/// its inbox (a `--once` pass after the fact), or never seen waiting, is
/// not a wake by mail.
#[test]
fn an_orchestrator_started_after_the_fact_is_not_woken_by_mail() {
    let t = trace("orchestrator-woken-by-mail");
    let mut once = t.clone();
    let step = once
        .steps
        .iter_mut()
        .find(|s| s.argv.iter().any(|a| a == "up") && s.argv.iter().any(|a| a == "orchestrator"))
        .expect("the orchestrator's supervisor");
    step.argv.push("--once".into());
    assert!(traces::woken_by_mail(&once, "orchestrator").is_err());
    // Never seen waiting: its empty looks gone.
    let mut awake = t.clone();
    awake.kernel_calls.retain(|c| {
        !(c.read
            && c.actor == "orchestrator"
            && c.result
                .as_ref()
                .is_some_and(|r| r["messages"].as_array().is_some_and(Vec::is_empty)))
    });
    assert!(traces::woken_by_mail(&awake, "orchestrator").is_err());
    // Its turn before the reply arrived.
    let mut early = t.clone();
    let shown = early
        .kernel_calls
        .iter()
        .position(|c| c.kind == "msg.shown" && c.actor == "orchestrator")
        .expect("shown");
    let call = early.kernel_calls.remove(shown);
    early.kernel_calls.insert(1, call);
    assert!(traces::woken_by_mail(&early, "orchestrator").is_err());
}
