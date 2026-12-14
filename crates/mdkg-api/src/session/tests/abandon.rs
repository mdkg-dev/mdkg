//! Exercise the same admission and receipt projection as a linked host.
use super::*;
use crate::{CallInputs, Transport};

#[test]
fn people_outside_turns_can_abandon_and_both_reads_keep_cause_after_close() {
    let (scratch, _kernel, graph) = fixture("abandon-actors");
    let run = |op: &'static str, body| {
        let result = call(&graph).run(op, &Request { op, body });
        assert!(result.failure.is_none(), "{result:?}");
        result.data.unwrap()
    };
    run("session.boot", json!({"boot_id":"a"}));
    let id = run(
        "session.open",
        json!({"key":"a","type":"worker","incarnation":1}),
    )["session"]["session"]
        .clone();
    let request = Request {
        op: "session.transition",
        body: json!({
            "session":id,"incarnation":1,"to":"done","reason":"abandoned",
            "expected_from":"planned","expected_turn":0,"cause":"superseded",
            "attestation":"Operator confirmed a replacement"
        }),
    };
    let caller = Caller {
        actor: None,
        pid: std::process::id(),
        cwd: Some(scratch.0.clone()),
        mark: None,
    };
    let as_person = |marked: bool, inputs: CallInputs| {
        let mut caller = caller.clone();
        caller.mark = marked.then(|| "turn".into());
        graph
            .call_via_with(
                caller,
                Some("human:op".into()),
                Transport::Library,
                None,
                inputs,
            )
            .unwrap()
    };
    for denied in [
        call_as(&graph, "lane"),
        graph.call_as(caller.clone(), Some("svc".into())).unwrap(),
        as_person(true, CallInputs::default()),
        as_person(
            false,
            CallInputs {
                caller_unidentified: true,
                ..Default::default()
            },
        ),
    ] {
        let err = denied.run(request.op, &request);
        assert_eq!(err.diagnostics[0].code, Code::ApiActorNotAllowed, "{err:?}");
    }
    let mut cross = CallInputs::default();
    cross.env.session = Some("different".into());
    let err = as_person(false, cross).run(request.op, &request);
    assert_eq!(err.diagnostics[0].code, Code::CoordHeldBySession, "{err:?}");
    let person = as_person(false, CallInputs::default());
    let ordinary = Request {
        op: request.op,
        body: json!({"session":id,"incarnation":1,"to":"done","reason":"report"}),
    };
    assert_eq!(
        person.run(ordinary.op, &ordinary).diagnostics[0].code,
        Code::ApiActorNotAllowed
    );
    let first = person.run(request.op, &request);
    assert!(first.failure.is_none(), "{first:?}");
    let first = first.data.unwrap();
    assert_eq!(first["receipt"]["actor"], "human:op");
    assert_eq!(first["receipt"]["log_seq"], first["seq"]);
    assert_eq!(first["receipt"]["turn"], 0);
    for state in ["done", "closed"] {
        if state == "closed" {
            run(
                "session.transition",
                json!({"session":id,"incarnation":1,"to":"closed"}),
            );
        }
        let shown = run("session.show", json!({"session":id}));
        let listed = run("session.list", json!({}));
        assert_eq!(shown["session"]["state"], state);
        assert_eq!(shown["session"]["abandonment_cause"], "superseded");
        assert_eq!(listed["sessions"][0], shown["session"]);
        let again = person.run(request.op, &request).data.unwrap();
        assert_eq!(again["receipt"], first["receipt"]);
        assert_eq!(again["replayed"], true);
        assert!(again.get("seq").is_none());
    }
    let mut changed = request;
    changed.body["cause"] = json!("launcher_lost");
    assert_eq!(
        person.run(changed.op, &changed).diagnostics[0].code,
        Code::SessionAbandonConflict
    );
}

#[test]
fn only_outside_turns_can_the_coordinator_abandon_and_release_a_parked_sessions_work() {
    let (scratch, _kernel, graph) = fixture("abandon-lease");
    git_add_commit(&scratch.0, "file", "data", "add file");
    let run = |op: &'static str, body| {
        let report = call(&graph).run(op, &Request { op, body });
        assert!(report.failure.is_none(), "{report:?}");
        report.data.unwrap()
    };
    run("session.boot", json!({"boot_id":"a"}));
    let id = run(
        "session.open",
        json!({"key":"worker","type":"worker","incarnation":1}),
    )["session"]["session"]
        .clone();
    let lease = Request {
        op: "lease.claim",
        body: json!({"target":"file","session":id}),
    };
    let worker = call_as(&graph, "worker");
    let claimed = worker.run(lease.op, &lease);
    assert!(claimed.failure.is_none(), "{claimed:?}");
    run(
        "session.transition",
        json!({"session":id,"incarnation":1,"to":"parked","reason":"stop"}),
    );
    let queued = run(
        "queue.enqueue",
        json!({
            "incarnation":1,"key":"resume","kind":"interrupted","class":"resume",
            "subject":id,"handler":"turn-resume"
        }),
    );
    let item = &queued["item"]["item"];
    let request = Request {
        op: "session.transition",
        body: json!({
            "session":id, "expected_from":"parked", "expected_turn":0,
            "incarnation":1, "to":"done","reason":"abandoned",
            "cause":"launcher_lost","attestation":"No launcher remains"
        }),
    };
    let coordinator = Caller {
        actor: Some("svc".into()),
        pid: std::process::id(),
        cwd: Some(scratch.0.clone()),
        mark: None,
    };
    let store = || graph.state.open_store().unwrap().unwrap();
    let before = store().log_head().unwrap();
    for caller in [
        Caller {
            mark: Some("turn".into()),
            ..coordinator.clone()
        },
        Caller {
            cwd: None,
            ..coordinator.clone()
        },
    ] {
        let err = graph.call(caller).unwrap().run(request.op, &request);
        assert_eq!(err.diagnostics[0].code, Code::ApiActorNotAllowed, "{err:?}");
        assert_eq!(
            err.diagnostics[0].message,
            "abandonment requires a named person outside a turn or the current coordinator acting as itself"
        );
        assert!(err.data.is_none());
        assert_eq!(store().log_head().unwrap(), before);
        let leases = store().coordinator().unwrap();
        assert_eq!(leases.session_leases(id.as_str().unwrap()).count(), 1);
        let shown = run("session.show", json!({"session":id}));
        assert_eq!(shown["session"]["state"], "parked");
        assert!(shown["session"]["abandonment_cause"].is_null());
        assert_eq!(
            run("queue.show", json!({"item":item}))["item"]["state"],
            "open"
        );
    }
    let outside = graph.call(coordinator).unwrap();
    let moved = outside.run(request.op, &request).data.unwrap();
    assert_eq!(moved["replayed"], false);
    assert_eq!(moved["receipt"]["actor"], "svc");
    assert_eq!(moved["receipt"]["from"], "parked");
    assert_eq!(moved["receipt"]["log_seq"], moved["seq"]);
    assert_eq!(moved["receipt"]["cancelled"], json!([item]));
    assert_eq!(moved["released"].as_array().unwrap().len(), 1);
    assert_eq!(moved["receipt"]["released"], moved["released"]);
    let replay = outside.run(request.op, &request).data.unwrap();
    assert_eq!(replay["receipt"], moved["receipt"]);
    let late = worker.run(lease.op, &lease);
    assert_eq!(late.diagnostics[0].code, Code::SessionEnded, "{late:?}");
}
