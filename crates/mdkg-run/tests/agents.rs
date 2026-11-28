//! The launcher's agents operations on a kernel call, as every interface
//! runs them (the CLI, MCP and serve dispatch to these rows of
//! `mdkg_run::ops::OPS`). Moved from mdkg-api's kernel tests with the
//! operations (C16).

#![cfg(test)]

use std::path::{Path, PathBuf};

use mdkg_api::{Code, Kernel, OpenOptions, Options};

struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-run-agents-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        let fx = Self(std::fs::canonicalize(dir).unwrap());
        std::fs::write(fx.0.join(".mdkg/config.json"), "{}\n").unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&fx.0)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git init");
        fx
    }

    fn root(&self) -> &Path {
        &self.0
    }

    /// Gives the fixture a 0.7 graph with an id, committed, as the agents
    /// operations that read the graph's config need.
    fn commit_graph(&self) {
        std::fs::write(
            self.0.join(".mdkg/config.json"),
            format!(
                "{{\"schema_version\": 3, \"format_version\": \"0.7\", \"graph_id\": \"{}\"}}\n",
                uuid::Uuid::now_v7()
            ),
        )
        .unwrap();
        for args in [
            &["add", ".mdkg"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "graph",
            ],
        ] {
            let ok = std::process::Command::new("git")
                .args(args)
                .current_dir(&self.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        }
    }

    fn store(&self) -> PathBuf {
        self.0.join(".git/mdkg/coord.sqlite")
    }

    /// A raw connection holding the store, as a running supervisor's
    /// does: a read-only graph opens only a held store.
    fn hold(&self) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(self.store()).unwrap();
        conn.query_row("PRAGMA schema_version", [], |_| Ok(()))
            .unwrap();
        conn
    }

    /// The store's bytes, and whether its `-wal` and `-shm` are there.
    fn snapshot(&self) -> (Vec<u8>, bool, bool) {
        let side = |end: &str| self.0.join(format!(".git/mdkg/coord.sqlite{end}")).exists();
        (
            std::fs::read(self.store()).unwrap(),
            side("-wal"),
            side("-shm"),
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A kernel whose registry holds the launcher's rows, as the CLI's does.
fn kernel() -> Kernel {
    let mut options = Options::default();
    options.launcher_ops = mdkg_run::ops::OPS;
    Kernel::new(options)
}

fn request(body: serde_json::Value) -> mdkg_api::Request {
    mdkg_api::Request {
        op: mdkg_run::ops::OPS[0].name,
        body,
    }
}

/// This process as the caller, acting as `actor`.
fn me(actor: Option<&str>) -> mdkg_api::Caller {
    mdkg_api::Caller {
        actor: actor.map(str::to_owned),
        ..mdkg_api::Caller::this_process()
    }
}

/// `agents stop` writes outside the store, so a read-only graph refuses
/// it before anything is made (moved from mdkg-api's
/// `a_read_only_graph_writes_nothing_and_creates_nothing`).
#[test]
fn a_read_only_graph_refuses_agents_stop_before_anything_is_made() {
    let fx = Fixture::new("stop-read-only");
    std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
    drop(mdkg_api::store::Store::open(&fx.store(), 1000).unwrap());
    let kernel = kernel();
    let _live = fx.hold();
    let held = fx.snapshot();
    let graph = kernel
        .open(fx.root(), OpenOptions::default().read_only(true))
        .unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();

    // agents stop writes outside the store (a stop request and a
    // lifecycle event in the run folder), so a read-only graph refuses it
    // before anything is made, for named agents and for all.
    let stop = mdkg_run::ops::OPS
        .iter()
        .find(|op| op.name == "agents.stop")
        .unwrap();
    let report = call.run(
        stop.name,
        &mdkg_api::Request {
            op: stop.name,
            body: serde_json::json!({"agents": ["lane-b"], "drain": true}),
        },
    );
    assert_eq!(report.failure, Some(mdkg_api::ErrorKind::Usage));
    assert_eq!(report.diagnostics[0].code, Code::StoreReadOnly);
    let report = call.run(
        stop.name,
        &mdkg_api::Request {
            op: stop.name,
            body: serde_json::json!({"all": true, "drain": true}),
        },
    );
    assert_eq!(report.diagnostics[0].code, Code::StoreReadOnly);
    assert!(!fx.root().join(".git/mdkg/run").exists(), "no run folder");
    assert_eq!(fx.snapshot(), held, "nothing written or created");
}

/// `agents turns` is one operation on a call: a page of an agent's turns
/// newest first, one turn by number, and its refusals, the same on every
/// interface (the CLI, MCP and serve run its registry row).
#[test]
fn agents_turns_pages_an_agents_turns_on_a_call() {
    let fx = Fixture::new("turns");
    // A committed graph: the agents config is read from commits.
    for args in [
        &["add", ".mdkg"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "graph",
        ],
    ] {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(fx.root())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }
    let index = fx.root().join(".git/mdkg/run/cx/turns.jsonl");
    std::fs::create_dir_all(index.parent().unwrap()).unwrap();
    let mut lines = String::new();
    for n in 1..=3u64 {
        let id = format!("0192{n:04}-0000-7000-8000-000000000000");
        for line in [
            serde_json::json!({"line": "start", "turn_id": id, "number": n,
                "files": format!("turn-{n}"), "started_at": format!("2026-10-30T00:00:0{n}Z"),
                "supervisor_id": null, "host": "elsewhere", "pid": 1, "pid_started_at": "never"}),
            serde_json::json!({"line": "end", "turn_id": id,
                "ended_at": format!("2026-10-30T00:01:0{n}Z"), "outcome": "idle"}),
        ] {
            lines.push_str(&format!("{line}\n"));
        }
    }
    std::fs::write(&index, lines).unwrap();
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let op = mdkg_run::ops::OPS
        .iter()
        .find(|op| op.name == "agents.turns")
        .unwrap();
    let ask = |limit: Option<u64>, before: Option<u64>, turn: Option<u64>| serde_json::json!({"agent": "cx", "limit": limit, "before": before, "turn": turn});
    // Through the registry, the only public entry (TYPEDPRIVATE).
    let handle = |call: &mdkg_api::Call, body: &serde_json::Value| {
        let r = call.run(op.name, &request(body.clone()));
        mdkg_api::Report {
            data: r.data.map(|d| {
                serde_json::from_value::<mdkg_run::agents::turns::TurnsData>(d)
                    .expect("turns' data")
            }),
            diagnostics: r.diagnostics,
            failure: r.failure,
            busy: r.busy,
        }
    };
    let numbers = |r: &mdkg_api::Report<mdkg_run::agents::turns::TurnsData>| {
        let data = r.data.as_ref().expect("data");
        (
            data.turns.iter().map(|t| t.number).collect::<Vec<_>>(),
            data.next_before,
        )
    };
    let page = handle(&call, &ask(Some(2), None, None));
    assert_eq!(page.failure, None, "{:?}", page.diagnostics);
    assert_eq!(numbers(&page), (vec![3, 2], Some(2)));
    let rest = handle(&call, &ask(Some(2), Some(2), None));
    assert_eq!(numbers(&rest), (vec![1], None));
    let one = handle(&call, &ask(None, None, Some(2)));
    assert_eq!(numbers(&one), (vec![2], None));
    let turn = &one.data.as_ref().unwrap().turns[0];
    assert_eq!(
        (turn.state.as_str(), turn.outcome.as_deref(), &turn.ended),
        (
            "ended",
            Some("idle"),
            &Some("2026-10-30T00:01:02Z".to_owned())
        )
    );

    // Its refusals, whichever interface asks.
    for (req, code) in [
        (ask(None, Some(2), Some(1)), Code::UsageInvalidArguments),
        (ask(Some(0), None, None), Code::UsageBadValue),
        (ask(Some(501), None, None), Code::UsageBadValue),
        (ask(None, None, Some(9)), Code::ApiUnknownResource),
    ] {
        let refused = handle(&call, &req);
        assert!(refused.failure.is_some(), "{req:?}");
        assert_eq!(refused.diagnostics[0].code, code, "{req:?}");
    }
    let unknown = handle(&call, &serde_json::json!({"agent": "nobody"}));
    assert_eq!(unknown.failure, Some(mdkg_api::ErrorKind::NotFound));
    assert_eq!(unknown.diagnostics[0].code, Code::RunUnknownAgent);

    // The registry's row takes a query's text form too, as serve gives it.
    let report = call.run(
        op.name,
        &request(serde_json::json!({"agent": "cx", "limit": "1"})),
    );
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(report.data.unwrap()["turns"][0]["number"], 3);
}

/// `agents resume` is one typed operation on a call: the registry's row
/// runs it for the CLI (its only interface: no tool, no route) and any
/// host linking the launcher, refusing a read-only graph before anything
/// is written and an agent nothing knows (P2CLI-AGENTS).
#[test]
fn agents_resume_runs_on_a_call_and_refuses_before_writing() {
    let fx = Fixture::new("resume");
    fx.commit_graph();
    let op = mdkg_run::ops::OPS
        .iter()
        .find(|op| op.name == "agents.resume")
        .unwrap();
    let resume = |body: serde_json::Value, read_only: bool| {
        let kernel = kernel();
        let graph = kernel
            .open(fx.root(), OpenOptions::default().read_only(read_only))
            .unwrap();
        let call = graph.call(me(Some("launcher"))).unwrap();
        call.run(op.name, &mdkg_api::Request { op: op.name, body })
    };

    let refused = resume(serde_json::json!({"agent": "rev"}), true);
    assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage));
    assert_eq!(refused.diagnostics[0].code, Code::StoreReadOnly);
    assert!(!fx.root().join(".git/mdkg/run").exists(), "no run folder");

    let unknown = resume(serde_json::json!({"agent": "rev"}), false);
    assert_eq!(unknown.failure, Some(mdkg_api::ErrorKind::NotFound));
    assert_eq!(unknown.diagnostics[0].code, Code::RunUnknownAgent);

    let both = resume(
        serde_json::json!({"agent": "rev", "thread": "t", "archive_context": true}),
        false,
    );
    assert_eq!(both.failure, Some(mdkg_api::ErrorKind::Usage));
    assert!(
        both.diagnostics[0]
            .message
            .contains("--thread cannot recover durable progress"),
        "{:?}",
        both.diagnostics
    );
}

/// `agents prepare` and `agents use-key` are typed operations on a call
/// (P2CLI-AGENTS-2): the registry's rows run them for the CLI, and
/// use-key's for its MCP tool. A read-only graph refuses both before
/// anything is written. use-key judges the call's caller: one carrying a
/// turn's mark is refused before any agent is looked up, and outside a
/// turn an agent nothing knows is refused. prepare runs the interface
/// calls its process registered, and refuses where none were.
#[test]
fn agents_prepare_and_use_key_run_on_a_call_and_refuse_before_writing() {
    let fx = Fixture::new("prepare-use-key");
    fx.commit_graph();
    let op = |name: &str| {
        mdkg_run::ops::OPS
            .iter()
            .find(|op| op.name == name)
            .unwrap()
    };
    let run = |name: &str, caller: mdkg_api::Caller, read_only: bool| {
        let kernel = kernel();
        let graph = kernel
            .open(fx.root(), OpenOptions::default().read_only(read_only))
            .unwrap();
        let call = graph.call(caller).unwrap();
        let op = op(name);
        call.run(
            op.name,
            &mdkg_api::Request {
                op: op.name,
                body: serde_json::json!({"agent": "rev"}),
            },
        )
    };
    // A person outside any turn: no mark, whatever this process carries.
    let person = || mdkg_api::Caller {
        mark: None,
        ..me(Some("launcher"))
    };

    for name in ["agents.prepare", "agents.use_key"] {
        let refused = run(name, person(), true);
        assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage), "{name}");
        assert_eq!(refused.diagnostics[0].code, Code::StoreReadOnly, "{name}");
    }
    assert!(!fx.root().join(".git/mdkg/run").exists(), "no run folder");

    let marked = run(
        "agents.use_key",
        mdkg_api::Caller {
            mark: Some("turn-1".into()),
            ..person()
        },
        false,
    );
    assert_eq!(marked.failure, Some(mdkg_api::ErrorKind::Usage));
    assert!(
        marked.diagnostics[0]
            .message
            .contains("use-key is refused in an agent turn: the turn's mark is in the environment"),
        "{:?}",
        marked.diagnostics
    );

    let unknown = run("agents.use_key", person(), false);
    assert_eq!(unknown.failure, Some(mdkg_api::ErrorKind::NotFound));
    assert_eq!(unknown.diagnostics[0].code, Code::RunUnknownAgent);

    // No interface registered its calls in this process.
    let unhosted = run("agents.prepare", person(), false);
    assert_eq!(unhosted.diagnostics[0].code, Code::ApiUnsupported);
    assert!(
        unhosted.diagnostics[0].message.contains(&format!(
            "can't run `{} agents prepare`",
            mdkg_format::program::BIN
        )),
        "{:?}",
        unhosted.diagnostics
    );
}
