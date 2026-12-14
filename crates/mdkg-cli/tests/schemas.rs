//! The schemas in `schemas/` match what the code generates. After changing an
//! output type, regenerate them: `cargo run -p mdkg -- schema --out schemas`.

mod common;

use std::path::Path;
use std::process::Command;

const COMMANDS: &[&str] = &[
    "list",
    "search",
    "index.rebuild",
    "index.status",
    "graph.refs",
    "graph.backrefs",
    "graph.ready",
    "graph.critical-path",
    "graph.changed-paths",
    "graph.remote.approve",
    "graph.sync",
    "graph.conflicts",
    "graph.resolve",
    "graph.commit",
    "graph.sync-checkout",
    "graph.migrate-ref",
    "scratch.path",
    "main.observe",
    "main.contains",
    "main.wave",
    "main.receipt",
    "session.list",
    "session.show",
    "session.turns",
    "session.events",
    "session.boot",
    "session.clear-boot-disposition",
    "session.open",
    "session.transition",
    "session.touch",
    "queue.list",
    "queue.show",
    "queue.summary",
    "queue.due",
    "queue.enqueue",
    "queue.claim",
    "queue.complete",
    "queue.cancel",
    "work.localize",
    "config.show",
    "config.metadata",
    "config.set",
    "config.unset",
    "context.show",
    "context.pin",
    "context.unpin",
    "context.prune",
    "context.render",
    "pack",
    "handover",
    "orient",
    "refs",
    "show",
    "validate",
    "claim",
    "release",
    "renew",
    "holds",
    "lease.request",
    "lease.stats",
    "status",
    "sync",
    "abandon",
    "new",
    "serve",
    "serve.status",
    "machine.show",
    "machine.join",
    "node.edit",
    "node.save",
    "done",
    "batch",
    "update",
    "next",
    "goal.current",
    "goal.next",
    "goal.activate",
    "goal.pause",
    "goal.done",
    "format",
    "retype",
    "agent",
    "hook.event",
    "hook.decision",
    "agents.add",
    "agents.edit",
    "agents.rm",
    "agents.up",
    "agents.prepare",
    "agents.stop",
    "agents.logs",
    "agents.turns",
    "agents.events",
    "agents.status",
    "agents.list",
    "agents.resume",
    "agents.use-key",
    "install",
    "cli",
    "msg.send",
    "msg.inbox",
    "msg.pending",
    "msg.answered",
    "msg.digest",
    "msg.wait",
    "msg.watch",
    "events.wait",
    "msg.ack",
    "msg.forward",
    "msg.thread",
    "msg.import",
    "msg.relay-in",
    "msg.decisions",
    "msg.list",
    "msg.health",
    "msg.stats",
    "channel.create",
    "channel.join",
    "channel.leave",
    "channel.list",
    "room.create",
    "room.join",
    "room.leave",
    "room.list",
    "store.snapshot",
    "store.verify",
    "store.snapshots",
    "store.restore",
    "anchor",
    "export",
    "verify",
    "guard",
    "version",
    "init",
    "doctor",
    "skills.list",
    "skills.show",
    "skills.validate",
    "skills.sync",
    "skills.add",
    "source.add",
    "source.status",
    "source.diff",
    "source.fetch",
    "source.outdated",
    "source.update",
    "migrate",
    "req.list",
    "run.fault",
    "run.supervisor_counts",
    "entry.list",
    "entry.show",
    "entry.gate",
    "entry.gate-many",
    "entry.standing",
    "entry.landing",
    "entry.landing-order",
    "review.rounds",
    "entry.update",
    "entry.add",
    "entry.ask",
    "entry.answer",
    "entry.decide",
    "entry.propose",
    "entry.complete",
    "entry.finding",
    "entry.fix",
    "entry.verify",
    "entry.attest",
    "entry.reopen",
    "entry.reject",
    "entry.dispute",
    "entry.residual",
    "entry.duplicate",
    "entry.outdated",
    "entry.withdraw",
    "entry.close",
    "entry.confirm",
    "entry.resolve",
    "entry.move",
    "entry.req",
];

#[test]
fn checked_in_schemas_match_the_code() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas");
    let mut stale = Vec::new();
    for command in COMMANDS {
        let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .args(["schema", command])
            .output()
            .expect("run mdkg schema");
        assert!(out.status.success(), "schema {command} failed");
        let file = dir.join(format!("mdkg.{command}.v1.json"));
        let on_disk = std::fs::read(&file).unwrap_or_default();
        if on_disk != out.stdout {
            stale.push(file.display().to_string());
        }
    }
    assert!(
        stale.is_empty(),
        "stale schemas (run `cargo run -p mdkg -- schema --out schemas`): {stale:?}"
    );
}

#[test]
fn every_command_lists_its_schema() {
    let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
        .arg("schema")
        .output()
        .expect("run mdkg schema");
    assert!(out.status.success(), "schema listing failed");
    // Exactly the same schema ids both ways.
    let mut got: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    let mut expected: Vec<String> = COMMANDS.iter().map(|c| format!("mdkg.{c}.v1")).collect();
    expected.sort();
    got.sort();
    assert_eq!(
        got, expected,
        "the CLI's schema list and this test's differ"
    );
}

/// Every checked-in schema is one the list above checks, so none drifts
/// unnoticed.
#[test]
fn every_checked_in_schema_is_checked() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas");
    for entry in std::fs::read_dir(&dir).expect("schemas") {
        let name = entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .into_owned();
        // Only schemas: an editor's or the desktop's files (`.DS_Store`,
        // `._x.json`, `.#x.json`, swap files) don't count.
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let command = name
            .strip_prefix("mdkg.")
            .and_then(|n| n.strip_suffix(".v1.json"))
            .unwrap_or(&name)
            .to_string();
        assert!(COMMANDS.contains(&command.as_str()), "{name} isn't checked");
    }
}

#[test]
fn agent_schema_agrees_with_required_execution_fields_and_reserved_extends() {
    let schema = common::schema("agent");
    for (value, valid) in [
        (serde_json::json!({"schema":"mdkg.agent.v1"}), false),
        (
            serde_json::json!({"schema":"mdkg.agent.v1", "harness":"claude"}),
            false,
        ),
        (
            serde_json::json!({"schema":"mdkg.agent.v1", "harness":null, "role":"worker"}),
            false,
        ),
        (
            serde_json::json!({"schema":"mdkg.agent.v1", "extends":""}),
            false,
        ),
        (
            serde_json::json!({"schema":"mdkg.agent.v1", "extends":null}),
            false,
        ),
        (
            serde_json::json!({"schema":"mdkg.agent.v1", "extends":"https://example.invalid/agent.json"}),
            true,
        ),
        (
            serde_json::json!({"schema":"mdkg.agent.v1", "harness":"codex", "role":"worker"}),
            true,
        ),
        (
            serde_json::json!({"schema":"mdkg.agent.v1", "harness":"codex", "role":"worker", "mode":"other"}),
            false,
        ),
    ] {
        let mut errors = Vec::new();
        common::check(&schema, &schema, &value, "$", &mut errors);
        assert_eq!(errors.is_empty(), valid, "{value}: {errors:?}");
        assert_eq!(
            mdkg_run::orchestration::agent::parse("writer", value.clone()).is_ok(),
            valid,
            "{value}"
        );
    }
}

/// The commands a lease authority runs say which contract this build speaks,
/// with no repository needed.
#[test]
fn authority_commands_carry_the_contract_marker() {
    for command in ["claim", "release", "renew", "holds", "status"] {
        let out = common::without_launcher_env(&mut Command::new(env!("CARGO_BIN_EXE_mdkg")))
            .current_dir(std::env::temp_dir())
            .args(["schema", command])
            .output()
            .expect("run mdkg schema");
        assert!(out.status.success(), "schema {command} failed");
        let schema: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
        let marker = &schema["x-mdkg-lease-authority"];
        if command == "status" {
            assert!(marker.is_null(), "{command}");
        } else {
            assert_eq!(marker, &serde_json::json!(1), "{command}");
        }
    }
}

/// `mdkg.run.supervisor_counts.v1` is what a supervisor's record carries:
/// this process's counts conform, and an unknown field breaks them.
#[test]
fn a_supervisor_records_counts_conform_to_their_schema() {
    let schema = common::schema("run.supervisor_counts");
    let check = |data: &serde_json::Value| {
        let mut errors = Vec::new();
        common::api_schema::check_emitted(&schema, &schema, data, "$", &mut errors);
        errors
    };
    let mut counts = mdkg_run::supervise::registry::Counts::now(1);
    let data = serde_json::to_value(&counts).unwrap();
    assert_eq!(data["schema"], "mdkg.run.supervisor_counts.v1");
    assert_eq!(check(&data), Vec::<String>::new(), "{data}");
    counts.wakes.mode = Some(mdkg_run::supervise::registry::WakeMode::Polling);
    counts.wakes.mode_reason = Some("the folder isn't private".into());
    let data = serde_json::to_value(&counts).unwrap();
    assert_eq!(check(&data), Vec::<String>::new(), "{data}");
    let mut extra = data.clone();
    extra["spawns"]["harness"]["nope"] = serde_json::json!(1);
    assert!(!check(&extra).is_empty(), "{extra}");
}

/// `mdkg.run.fault.v1` is the data part a fault send emits: every field
/// `Fault::parts` writes is declared and of its type, with or without a
/// turn and a worktree, and one it doesn't write breaks it.
#[test]
fn a_faults_data_part_conforms_to_its_schema() {
    use mdkg_run::fault::{CLEARS_TURN, Fault, Worktree};
    let schema = common::schema("run.fault");
    let check = |data: &serde_json::Value| {
        let mut errors = Vec::new();
        common::api_schema::check_emitted(&schema, &schema, data, "$", &mut errors);
        errors
    };
    let mut turn = Fault::new(
        "lane",
        "run.agent_failed",
        "0193",
        vec!["orchestrator".into()],
        CLEARS_TURN,
        "mdkg agents status lane".into(),
    );
    turn.turn_id = Some("01a19078-d386-7ef9-b864-3230f0e22f00".into());
    turn.nodes = vec!["task-0192f3a4-0000-7000-8000-00000000c104".into()];
    turn.worktree = Some(Worktree {
        path: "/w/lane".into(),
        dirty: true,
        changed: 3,
    });
    let plain = Fault::new(
        "lane",
        "msg.secret_refused",
        "0194",
        vec!["orchestrator".into(), "lane".into()],
        "the agent's next reply imports",
        "mdkg agents status lane".into(),
    );
    for fault in [&turn, &plain] {
        let parts = fault.parts(2, "2026-10-30T00:00:00.000Z");
        let data = &parts[1]["data"];
        assert_eq!(data["schema"], "mdkg.run.fault.v1");
        assert_eq!(check(data), Vec::<String>::new(), "{data}");
    }
    let data = turn.parts(1, "2026-10-30T00:00:00.000Z")[1]["data"].clone();
    for (key, value) in [
        ("count", serde_json::json!(0)),
        ("worktree", serde_json::json!({"path": "/w", "dirty": true})),
        ("nodes", serde_json::json!("task-1")),
        ("paths", serde_json::json!(["src/lib.rs"])),
    ] {
        let mut broken = data.clone();
        broken[key] = value;
        assert!(!check(&broken).is_empty(), "{key} conformed");
    }
}

#[test]
fn an_earlier_v1_session_list_still_conforms_and_counts() {
    use serde_json::json;

    let row = |id: u64, state: &str| {
        json!({
            "session": format!("01920000-0000-7000-8000-{id:012}"),
            "type": "worker", "owner": "external", "state": state,
            "turn": 1, "open_key": state, "created_ms": 1, "updated_ms": 2
        })
    };
    let earlier = json!({"sessions": [
        row(1, "starting"), row(2, "running"), row(3, "interrupted"),
        row(4, "held"), row(5, "done")
    ]});
    common::conforms(
        "session.list",
        &json!({"schema": "mdkg.session.list.v1", "ok": true, "data": earlier, "diagnostics": []}),
    );
    let data: mdkg_api::session::ListData =
        serde_json::from_value(earlier.clone()).expect("earlier v1 list");
    assert_eq!((data.running, data.unresolved), (None, None));
    assert_eq!(data.counts(), (2, 2));
    assert_eq!(serde_json::to_value(data).expect("encode"), earlier);
}

/// A pack from an earlier v1 producer, whose source
/// rows carry no pointer-read receipt fields, still conforms to the v1
/// schema, still reads as `PackData`, and writes back byte for byte: the
/// same fields, in the order the released serializer wrote them (`state`
/// between `anchor` and `detail`, `digest` after `detail`); a read today
/// gives the receipt's fields too, after those.
#[test]
fn an_earlier_v1_pack_still_conforms_and_reads() {
    // The released (625e8eea) serializer's bytes for this pack's data.
    const EARLIER: &str = r##"{"profile":"standard","budget":8000,"tokens":40,"nodes":[{"qid":"root:edd-0192f3a4-0000-7000-8000-000000000001","score":1.0,"tokens":40}],"omitted":0,"markdown":"# mdkg pack\n","requirements":[],"sources":[{"qid":"root:edd-0192f3a4-0000-7000-8000-000000000001","name":".","path":"docs/guide.md","anchor":"guide","state":"drift","detail":"the text changed since the node recorded sha256:1111111111111111111111111111111111111111111111111111111111111111","digest":"sha256:0000000000000000000000000000000000000000000000000000000000000000","lines":[1,2],"total_lines":2,"cut":true,"untrusted_text":"# Guide\nintro\n"}]}"##;
    let earlier: serde_json::Value = serde_json::from_str(EARLIER).expect("JSON");
    common::conforms(
        "pack",
        &serde_json::json!({"schema": "mdkg.pack.v1", "ok": true, "data": earlier, "diagnostics": []}),
    );
    let data: mdkg_api::pack::PackData =
        serde_json::from_str(EARLIER).expect("an earlier v1 pack reads");
    let read = data.sources[0].pointer_read();
    assert_eq!(read.state, mdkg_api::pack::SourceState::Drift);
    assert_eq!(read.path.as_deref(), Some("docs/guide.md"));
    assert_eq!(read.worktree_dirty, None, "not reported, not claimed clean");
    assert_eq!(read.origin, None);
    assert!(read.pointer_id.is_empty());
    assert!(data.omitted_pointer_reads.is_empty());
    // It writes back exactly as it was read, byte for byte.
    assert_eq!(
        serde_json::to_string(&data).expect("encode"),
        EARLIER,
        "an earlier v1 pack round-trips unchanged"
    );
}
