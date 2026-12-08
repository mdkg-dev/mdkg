//! The shared lease context uses explicit caller inputs, including when
//! a long-lived server has a different main ref in its own environment.

use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use mdkg_api::hook::live::Budget;
use mdkg_api::host::WorktreeTrust;
use mdkg_api::leases::repo::Repo;
use mdkg_api::leases::{CheckoutChanges, Layout, Limit, Refusal, Tracked};
use mdkg_api::{
    Call, CallInputs, GraphRef, Kernel, OpenOptions, Options, Report, Request, Transport,
};
use serde_json::{Value, json};

const CHILD: &str = "MDKG_API_TEST_LEASE_MAIN_REF";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("mdkg-api-lease-ref-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&root).expect("fixture folder");
        let root = std::fs::canonicalize(root).expect("fixture path");
        std::fs::create_dir_all(root.join(".mdkg")).expect("graph folder");
        std::fs::write(root.join(".mdkg/config.json"), "{}\n").expect("graph config");
        test_git::init(&root, "integration");
        git(
            &root,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
        git(&root, &["config", "mdkg.mainRef", "refs/heads/integration"]);
        git(&root, &["config", "mdkg.graph.ref", "refs/heads/memory"]);
        Self(root)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(root: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_shared_lease_context_ignores_a_servers_main_ref_environment() {
    if std::env::var_os(CHILD).is_some() {
        let fx = Fixture::new();
        let kernel = kernel();
        let graph = kernel.open(&fx.0, OpenOptions::default()).unwrap();
        let op = probe_op();
        for transport in [Transport::Mcp, Transport::Http, Transport::Library] {
            let call = graph.call_via(caller(), None, transport, None).unwrap();
            let expected = json!({"observe":"integration", "settle":"integration", "base":"refs/heads/integration"});
            let json = call.run(
                op.name,
                &Request {
                    op: op.name,
                    body: json!({}),
                },
            );
            assert_eq!(json.failure, None, "{:?}", json.diagnostics);
            assert_eq!(json.data, Some(expected.clone()));
            let typed = call.run_as::<_, serde_json::Value>(op.name, json!({}));
            assert_eq!(typed.failure, None, "{:?}", typed.diagnostics);
            assert_eq!(typed.data, Some(expected));
            assert_eq!(
                mdkg_git::main_ref_override().as_deref(),
                Some("refs/heads/server-only")
            );
        }
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_shared_lease_context_ignores_a_servers_main_ref_environment",
        ])
        .env(CHILD, "1")
        .env("MDKG_MAIN_REF", "refs/heads/server-only")
        .env("MDKG_TRUSTED_COMMON_DIR", "/server-only/common")
        .env("MDKG_TRUSTED_WORKTREE", "/server-only/worktree")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}

#[test]
fn an_explicit_cli_override_keeps_its_existing_normalization() {
    let fx = Fixture::new();
    git(&fx.0, &["branch", "other"]);
    git(&fx.0, &["branch", "main"]);
    mdkg_git::with_worktree_trust(&Default::default(), || {
        let repo = Repo::open(&fx.0, None, None).unwrap();
        for (input, expected) in [
            ("other", "other"),
            (" refs/heads/other ", "other"),
            ("", "main"),
            ("  ", "main"),
        ] {
            mdkg_git::with_main_ref(Some(input), || {
                assert_eq!(repo.observation_ref().unwrap().as_deref(), Some(expected));
                assert_eq!(repo.graph_git().settle_ref(), expected);
            });
        }
    });
}

fn caller() -> mdkg_api::Caller {
    mdkg_api::Caller {
        actor: Some("lane-a".into()),
        ..mdkg_api::Caller::this_process()
    }
}

// A registry-shaped observation probe exercises Call's shared scope
// independently of the lease handlers that will consume it.
static PROBE_OPS: std::sync::LazyLock<&'static [mdkg_api::OpSpec]> =
    std::sync::LazyLock::new(|| {
        Box::leak(Box::new([mdkg_api::OpSpec {
            name: "test.probe",
            handler: Some(mdkg_api::op!(probe)),
            ..*mdkg_api::find("coordination.status").expect("status op")
        }]))
    });

/// [`probe`]'s row, registered as a host registers its launcher's
/// operations: `Call::run` runs only a registry row (TYPEDPRIVATE F1).
fn probe_op() -> &'static mdkg_api::OpSpec {
    &PROBE_OPS[0]
}

/// A kernel that registers [`probe_op`].
fn kernel() -> Kernel {
    let mut options = Options::default();
    options.launcher_ops = &PROBE_OPS;
    Kernel::new(options)
}

fn probe(call: &Call, _: &Value) -> Report<Value> {
    let result = (|| -> Result<Value, mdkg_api::GraphError> {
        let repo = Repo::open(call.root(), None, None)?;
        let graph = mdkg_graph::graphref::resolve(call.root())
            .expect("graph ref config")
            .expect("graph ref");
        Ok(json!({
            "observe":repo.observation_ref()?,
            "settle":repo.graph_git().settle_ref(),
            "base":graph.main_ref_base,
        }))
    })();
    match result {
        Ok(data) => Report::ok(data),
        Err(e) => Report::refused(e.kind, *e.diagnostic),
    }
}

#[test]
fn explicit_call_inputs_reach_the_same_resolver_and_clock() {
    let fx = Fixture::new();
    git(&fx.0, &["branch", "other"]);
    let mut inputs = CallInputs::default();
    inputs.main_ref = Some("refs/heads/other".into());
    inputs.clock = Some(mdkg_ops::Clock {
        now_ms: 123,
        lease_ttl_ms: 456,
    });
    let kernel = kernel();
    let graph = kernel
        .open_with(&fx.0, OpenOptions::default(), &inputs)
        .unwrap();
    let call = graph
        .call_via_with(caller(), None, Transport::Cli, None, inputs)
        .unwrap();
    let op = probe_op();
    let report = call.run(
        op.name,
        &Request {
            op: op.name,
            body: json!({}),
        },
    );
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(
        report.data,
        Some(json!({"observe":"other", "settle":"other", "base":"refs/heads/other"}))
    );
    assert_eq!(call.clock().now_ms, 123);
    assert_eq!(call.clock().lease_ttl_ms, 456);
}

#[test]
fn a_subscription_retains_its_call_inputs_after_the_open_returns() {
    struct Source(PathBuf);
    impl mdkg_api::sub::Source for Source {
        type Event = String;
        fn read(&mut self, _: Option<&str>) -> Result<Vec<String>, Report<()>> {
            let repo = Repo::open(&self.0, None, None)
                .map_err(|e| Report::refused(e.kind, *e.diagnostic))?;
            Ok(vec![repo.graph_git().settle_ref()])
        }
        fn cursor(&self, _: &String) -> String {
            "1".into()
        }
    }
    let fx = Fixture::new();
    let mut inputs = CallInputs::default();
    inputs.main_ref = Some("subscription".into());
    let graph = kernel().open(&fx.0, OpenOptions::default()).unwrap();
    let call = graph
        .call_via_with(caller(), None, Transport::Library, None, inputs)
        .unwrap();
    let mut sub = mdkg_api::Subscription::new(&call, None, None, Source(fx.0.clone()));
    mdkg_git::with_main_ref(Some("outside"), || {
        assert_eq!(
            sub.next(std::time::Instant::now() + std::time::Duration::from_secs(1))
                .unwrap(),
            Some(mdkg_api::Item::Event("subscription".into()))
        );
        assert_eq!(mdkg_git::main_ref_override().as_deref(), Some("outside"));
    });
}

#[test]
fn explicit_worktree_trust_is_checked_for_the_call() {
    let fx = Fixture::new();
    let graph = kernel().open(&fx.0, OpenOptions::default()).unwrap();
    let mut inputs = CallInputs::default();
    inputs.trust.common = Some(fx.0.join("another-common"));
    let call = graph
        .call_via_with(caller(), None, Transport::Library, None, inputs)
        .unwrap();
    let op = probe_op();
    let report = call.run(
        op.name,
        &Request {
            op: op.name,
            body: json!({}),
        },
    );
    assert!(report.failure.is_some());
    assert!(report.data.is_none());
}

/// A role or a turn keeps its own lease: a claim naming a session for one
/// is refused before anything is claimed, not only the environment's
/// default session passed over.
#[test]
fn a_role_or_a_turn_is_never_held_by_a_session() {
    let fx = Fixture::new();
    // Checkout mode: a claim here needs no graph ref bound to the call.
    git(&fx.0, &["config", "--unset", "mdkg.graph.ref"]);
    let inputs = CallInputs::default();
    let kernel = kernel();
    let graph = kernel
        .open_with(&fx.0, OpenOptions::default(), &inputs)
        .unwrap();
    for target in ["role:reviewer", "run:lane-a"] {
        let call = graph
            .call_via_with(caller(), None, Transport::Cli, None, inputs.clone())
            .unwrap();
        let op = mdkg_api::find("lease.claim").expect("claim op");
        let report = call.run(
            op.name,
            &Request {
                op: op.name,
                body: json!({"target": target, "session": "01a1e500-0000-7000-8000-000000000001"}),
            },
        );
        assert!(report.failure.is_some(), "{target}: {:?}", report.data);
        let d = &report.diagnostics[0];
        assert_eq!(
            d.code.as_str(),
            "usage.invalid_arguments",
            "{target}: {d:?}"
        );
        assert!(d.message.contains("held by a session"), "{target}: {d:?}");
    }
}

/// LEASESESSION: two sessions of one actor, through the library's
/// registry handlers. A lease session A holds is released, renewed and
/// claimed again only by A; session B is refused with
/// `coord.held_by_session`, and its `renew` and `release --all` leave A's
/// lease alone. A caller in no session (a person or a coordinator acting
/// as the actor) still releases it, and a lease no session holds keeps
/// the actor's rule.
#[test]
fn a_session_bound_lease_is_released_or_claimed_again_only_by_its_session() {
    let fx = Fixture::new();
    // Checkout mode: a claim here needs no graph ref bound to the call.
    git(&fx.0, &["config", "--unset", "mdkg.graph.ref"]);
    let kernel = kernel();
    let graph = kernel
        .open_with(&fx.0, OpenOptions::default(), &CallInputs::default())
        .unwrap();
    let run = |session: Option<&str>, op: &str, body: Value| -> Report<Value> {
        let mut inputs = CallInputs::default();
        inputs.env.session = session.map(str::to_string);
        let call = graph
            .call_via_with(caller(), None, Transport::Library, None, inputs)
            .unwrap();
        let op = mdkg_api::find(op).expect(op);
        call.run(op.name, &Request { op: op.name, body })
    };
    let ok = |r: Report<Value>| -> Value {
        assert_eq!(r.failure, None, "{:?}", r.diagnostics);
        r.data.expect("data")
    };
    let open = |key: &str| -> String {
        let d = ok(run(
            None,
            "session.open",
            json!({"key": key, "type": "worker", "owner": "external"}),
        ));
        d["session"]["session"].as_str().expect("id").to_string()
    };
    let (a, b) = (open("a"), open("b"));
    let refused = |r: &Report<Value>| {
        assert!(r.failure.is_some(), "{:?}", r.data);
        assert_eq!(
            r.diagnostics[0].code.as_str(),
            "coord.held_by_session",
            "{:?}",
            r.diagnostics
        );
    };
    let lease_of = |session: Option<&str>, target: &str| -> Value {
        let d = ok(run(
            session,
            "lease.claim",
            json!({"target": target, "new": true}),
        ));
        d["lease"].clone()
    };

    let held = lease_of(Some(&a), "src/a.rs");
    assert_eq!(held["session"], a.as_str(), "{held}");

    // The journal as it stands: no refusal below records anything, so
    // every build replays it the same (review 1 F4).
    let journal = || {
        mdkg_git::with_worktree_trust(&Default::default(), || {
            let store = Repo::open(&fx.0, None, None)
                .unwrap()
                .store_with_ttl(mdkg_coord_sqlite::DEFAULT_TTL_MS)
                .unwrap();
            store.verify().expect("the journal replays");
            store.journal().unwrap().len()
        })
    };
    let before = journal();

    // B releases it, claims it again, or takes it over: refused.
    refused(&run(
        Some(&b),
        "lease.release",
        json!({"target": "src/a.rs"}),
    ));
    refused(&run(
        Some(&b),
        "lease.claim",
        json!({"target": "src/a.rs", "new": true}),
    ));
    // Naming A as the holder doesn't make B's call A's (review 1 F3): the
    // caller's session comes from the call, never from the request.
    refused(&run(
        Some(&b),
        "lease.claim",
        json!({"target": "src/a.rs", "new": true, "session": a}),
    ));
    // B can't end, park or resume A, which would move A's leases (F2).
    for (to, reason) in [
        ("done", "merge_ready"),
        ("waiting", "review"),
        ("starting", ""),
    ] {
        let mut body = json!({"session": a, "to": to, "key": "k"});
        if !reason.is_empty() {
            body["reason"] = json!(reason);
        }
        refused(&run(Some(&b), "session.transition", body));
    }
    assert_eq!(journal(), before, "a refusal journals nothing");
    // B's renew and `release --all` leave it alone, and say so.
    let renewed = ok(run(Some(&b), "lease.renew", json!({})));
    assert!(
        renewed["renewed"]
            .as_array()
            .is_none_or(|r| r.iter().all(|l| l["scope"] != "src/a.rs")),
        "{renewed}"
    );
    let all = run(Some(&b), "lease.release", json!({"all": true}));
    assert_eq!(all.failure, None, "{:?}", all.diagnostics);
    assert!(
        all.diagnostics
            .iter()
            .any(|d| d.code.as_str() == "coord.held_by_session"),
        "{:?}",
        all.diagnostics
    );
    assert_eq!(
        all.data.as_ref().unwrap()["released"],
        json!([]),
        "{:?}",
        all.data
    );

    // A itself renews, claims again (a renewal) and releases.
    ok(run(Some(&a), "lease.renew", json!({})));
    let again = ok(run(
        Some(&a),
        "lease.claim",
        json!({"target": "src/a.rs", "new": true}),
    ));
    assert_eq!(again["renewed"], true, "{again}");
    assert_eq!(again["lease"]["id"], held["id"], "{again}");
    let released = ok(run(
        Some(&a),
        "lease.release",
        json!({"target": "src/a.rs"}),
    ));
    assert_eq!(released["lease"]["status"], "released", "{released}");

    // A caller in no session keeps the actor's rule: an override.
    lease_of(Some(&a), "src/b.rs");
    let released = ok(run(None, "lease.release", json!({"target": "src/b.rs"})));
    assert_eq!(released["lease"]["status"], "released", "{released}");

    // A lease no session holds: any session of the actor releases it.
    let ttl = lease_of(None, "src/c.rs");
    assert!(ttl.get("session").is_none_or(Value::is_null), "{ttl}");
    let released = ok(run(
        Some(&b),
        "lease.release",
        json!({"target": "src/c.rs"}),
    ));
    assert_eq!(released["lease"]["status"], "released", "{released}");
}

/// LEASECLEAN R1: the edit guard's read, `lease.holds` on a held path
/// (its strict clean test included), and a clean release past the
/// lease's first quarter, start no process on a plain checkout: no `git
/// status`, no `ls-files` and no hook-config read.
#[test]
fn holds_and_a_clean_release_on_a_held_path_start_no_process() {
    let fx = Fixture::new();
    git(&fx.0, &["config", "--unset", "mdkg.graph.ref"]);
    std::fs::create_dir_all(fx.0.join("src")).unwrap();
    std::fs::write(fx.0.join("src/lib.rs"), "\n").unwrap();
    std::fs::write(fx.0.join(".gitignore"), "*.draft\n").unwrap();
    git(&fx.0, &["add", "-A"]);
    git(
        &fx.0,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "source",
        ],
    );
    let kernel = kernel();
    let graph = kernel
        .open_with(&fx.0, OpenOptions::default(), &CallInputs::default())
        .unwrap();
    let ttl = mdkg_coord_sqlite::DEFAULT_TTL_MS;
    let start = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    let run = |at: u64, op: &str, body: Value| -> (Report<Value>, u64) {
        let mut inputs = CallInputs::default();
        inputs.clock = Some(mdkg_ops::Clock {
            now_ms: at,
            lease_ttl_ms: ttl,
        });
        let call = graph
            .call_via_with(caller(), None, Transport::Library, None, inputs)
            .unwrap();
        let op = mdkg_api::find(op).expect(op);
        let before = mdkg_git::children::spawned_here();
        let report = call.run(op.name, &Request { op: op.name, body });
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        (report, mdkg_git::children::spawned_here() - before)
    };
    run(start, "lease.claim", json!({"target": "src/lib.rs"}));
    let clean = |at: u64| {
        let (held, spawned) = run(at, "lease.holds", json!({"scope": "src/lib.rs"}));
        let data = held.data.expect("data");
        assert_eq!(data["holds"], true, "{data}");
        assert_eq!(spawned, 0, "the edit guard's read started a process");
        data["lease"]["clean"].clone()
    };
    assert_eq!(clean(start), true);
    // An edit, then an ignored draft beside it: open work, still read in
    // process.
    std::fs::write(fx.0.join("src/lib.rs"), "edited\n").unwrap();
    assert_eq!(clean(start), false);
    git(&fx.0, &["checkout", "--", "src/lib.rs"]);
    std::fs::write(fx.0.join("src/lib.rs.draft"), "draft\n").unwrap();
    assert_eq!(
        clean(start),
        true,
        "a sibling's draft isn't under the lease"
    );
    std::fs::remove_file(fx.0.join("src/lib.rs.draft")).unwrap();
    // Past the first quarter, `release --clean` frees it, in process.
    let later = start + ttl / 2;
    let (released, spawned) = run(later, "lease.release", json!({"clean": true}));
    assert_eq!(spawned, 0, "a clean release started a process");
    let data = released.data.expect("data");
    assert_eq!(data["released"][0]["scope"], "src/lib.rs", "{data}");
}

/// The lease inputs an in-process host captures
/// for `actor` at its own edge: no environment read.
fn host_inputs(actor: &str) -> mdkg_api::leases::inputs::Inputs {
    mdkg_api::leases::inputs::Inputs {
        actor: Some(actor.into()),
        actor_named: true,
        clock: mdkg_ops::Clock {
            now_ms: 0,
            lease_ttl_ms: mdkg_coord_sqlite::DEFAULT_TTL_MS,
        },
        env: mdkg_api::config::CallerEnv::default(),
        git_config_files: Some(Vec::new()),
        own_merge_driver: None,
        ref_context: None,
        admission: mdkg_api::leases::inputs::Admission::default(),
        local_store_failure: None,
        trust: WorktreeTrust::default(),
        git_discovery_overridden: false,
    }
}

fn now_ms() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after the epoch");
    u64::try_from(since.as_millis()).expect("milliseconds that fit")
}

/// 1a04 R5's consumer fixture, shaped like a host hook route: it reaches
/// the checkout walker only through mdkg-api's two exports. `changes` gives
/// each class; `audit` gives the changed paths no lease of the actor's
/// covers (an ignored folder never counts), opens nothing it needn't, and
/// starts no process; a layout the in-process read doesn't answer is a
/// typed refusal with its own stop-audit kind, never a git fallback.
#[test]
fn the_checkout_export_answers_through_mdkg_api_only() {
    let fx = Fixture::new();
    git(&fx.0, &["config", "--unset", "mdkg.graph.ref"]);
    std::fs::create_dir_all(fx.0.join("src")).unwrap();
    std::fs::write(fx.0.join("src/lib.rs"), "\n").unwrap();
    std::fs::write(fx.0.join(".gitignore"), "/target/\n").unwrap();
    git(&fx.0, &["add", "-A"]);
    git(
        &fx.0,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "source",
        ],
    );
    std::fs::write(fx.0.join("src/lib.rs"), "changed\n").unwrap();
    std::fs::write(fx.0.join("src/new.rs"), "new\n").unwrap();
    std::fs::create_dir_all(fx.0.join("target/debug")).unwrap();
    std::fs::write(fx.0.join("target/debug/out"), "built\n").unwrap();
    let budget = Budget::DEFAULT;
    let before = mdkg_git::children::spawned_here();
    let found: CheckoutChanges =
        mdkg_api::leases::changes(&fx.0, &budget).expect("a plain checkout");
    let tracked: &Tracked = &found.tracked;
    assert_eq!(tracked.unstaged, [PathBuf::from("src/lib.rs")]);
    assert_eq!(found.untracked, [PathBuf::from("src/new.rs")]);
    assert_eq!(found.ignored, [PathBuf::from("target")]);
    assert!(found.nested.is_empty() && tracked.staged.is_empty());

    let inputs = host_inputs("lane-a");
    let unleased = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap();
    assert_eq!(unleased, ["src/lib.rs", "src/new.rs"]);
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "the export started a process"
    );

    // A lease of the actor's covers its path; another actor's doesn't.
    let kernel = kernel();
    let graph = kernel
        .open_with(&fx.0, OpenOptions::default(), &CallInputs::default())
        .unwrap();
    let call = graph
        .call_via_with(
            caller(),
            None,
            Transport::Library,
            None,
            CallInputs::default(),
        )
        .unwrap();
    let claim = mdkg_api::find("lease.claim").expect("lease.claim");
    let claimed = call.run(
        claim.name,
        &Request {
            op: claim.name,
            body: json!({"target": "src/lib.rs"}),
        },
    );
    assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
    let unleased = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap();
    assert_eq!(unleased, ["src/new.rs"]);
    let other = mdkg_api::leases::audit(&fx.0, &host_inputs("lane-b"), now_ms, &budget).unwrap();
    assert_eq!(other, ["src/lib.rs", "src/new.rs"]);

    // A budget the checkout is larger than: a refusal, never a partial list.
    let small = Budget { names: 1, ..budget };
    let refused = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &small).unwrap_err();
    assert_eq!(refused.refusal().kind, "budget_names");

    // Layouts the in-process read doesn't answer: each its own kind.
    git(&fx.0, &["config", "core.excludesFile", "/dev/null"]);
    mdkg_git::fresh_reads();
    let refused = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap_err();
    assert_eq!(refused.refusal().kind, "excludes_file");
    git(&fx.0, &["config", "--unset", "core.excludesFile"]);
    let head = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(&fx.0)
        .output()
        .unwrap();
    let head = String::from_utf8(head.stdout).unwrap();
    git(
        &fx.0,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},vendor", head.trim()),
        ],
    );
    mdkg_git::fresh_reads();
    let refused = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap_err();
    assert_eq!(refused.refusal().kind, "submodule");
    assert!(matches!(
        mdkg_api::leases::changes(&fx.0, &budget),
        Err(Refusal::Unanswered {
            layout: Layout::Submodule,
            ..
        })
    ));
}

/// R5 and R3 at the export's scale (review 1 F17): exactly the default
/// 10,000 changed paths are answered, each once, and one more refuses as
/// `budget_names`, never a partial list. A repository whose leases a lease
/// authority holds refuses as `leases_delegated` before anything would
/// start it (review 1 F3). A name that isn't UTF-8, where the filesystem
/// takes one, refuses as `name_not_utf8` instead of merging into another
/// (review 1 F6).
#[test]
fn the_audit_answers_its_whole_budget_and_refuses_past_it() {
    let fx = Fixture::new();
    git(&fx.0, &["config", "--unset", "mdkg.graph.ref"]);
    git(&fx.0, &["add", "-A"]);
    git(
        &fx.0,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "graph",
        ],
    );
    let many = fx.0.join("many");
    std::fs::create_dir_all(&many).unwrap();
    for i in 0..10_000 {
        std::fs::write(many.join(format!("f{i:05}")), "").unwrap();
    }
    let budget = mdkg_git::Budget::DEFAULT;
    let inputs = host_inputs("lane-a");
    let before = mdkg_git::children::spawned_here();
    let unleased = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap();
    assert_eq!(unleased.len(), 10_000);
    assert_eq!(unleased.first().map(String::as_str), Some("many/f00000"));
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "the audit started a process"
    );
    std::fs::write(many.join("one-more"), "").unwrap();
    let refused = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap_err();
    assert_eq!(refused.refusal().kind, "budget_names");
    std::fs::remove_dir_all(&many).unwrap();

    // A configured lease authority: the audit can't ask it in process.
    let config = fx.0.with_extension("config");
    let common = std::fs::canonicalize(fx.0.join(".git")).unwrap();
    let common = common.to_str().unwrap();
    let folder = config.join("mdkg/lease-authority");
    std::fs::create_dir_all(&folder).unwrap();
    for dir in [&config, &config.join("mdkg"), &folder] {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let file = folder.join(format!(
        "{}.json",
        mdkg_format::Digest::of_bytes(common.as_bytes()).hex()
    ));
    std::fs::write(
        &file,
        json!({"common_dir": common, "command": ["/usr/bin/false"]}).to_string(),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::write(fx.0.join("new.rs"), "").unwrap();
    let mut delegated = host_inputs("lane-a");
    delegated.env.xdg_config_home = Some(config.clone());
    let refused = mdkg_api::leases::audit(&fx.0, &delegated, now_ms, &budget).unwrap_err();
    assert_eq!(refused.refusal().kind, "leases_delegated");
    std::fs::remove_dir_all(&config).unwrap();

    // Two names a lossy conversion would merge.
    let raw = |bytes: &[u8]| fx.0.join(std::ffi::OsStr::from_bytes(bytes));
    if std::fs::write(raw(b"odd-\xff"), "").is_ok() && std::fs::write(raw(b"odd-\xfe"), "").is_ok()
    {
        let refused = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap_err();
        assert_eq!(refused.refusal().kind, "name_not_utf8");
    }
}

/// One folder lease covering several changed paths (review V2 F18,
/// FOLDERLEASE): the audit answers each held with no process started, and
/// reads the folder once. A graph's config untracked in the folder makes
/// the lease one no claim would be granted now, as `git ls-files --others
/// --exclude-standard` lists it: every path in it is unheld.
#[test]
fn a_folder_lease_covers_its_paths_with_no_process_started() {
    let fx = Fixture::new();
    git(&fx.0, &["config", "--unset", "mdkg.graph.ref"]);
    std::fs::create_dir_all(fx.0.join("src")).unwrap();
    std::fs::write(fx.0.join("src/lib.rs"), "\n").unwrap();
    git(&fx.0, &["add", "-A"]);
    git(
        &fx.0,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "source",
        ],
    );
    let kernel = kernel();
    let graph = kernel
        .open_with(&fx.0, OpenOptions::default(), &CallInputs::default())
        .unwrap();
    let call = graph
        .call_via_with(
            caller(),
            None,
            Transport::Library,
            None,
            CallInputs::default(),
        )
        .unwrap();
    let claim = mdkg_api::find("lease.claim").expect("lease.claim");
    let claimed = call.run(
        claim.name,
        &Request {
            op: claim.name,
            body: json!({"target": "src"}),
        },
    );
    assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
    std::fs::write(fx.0.join("src/lib.rs"), "changed\n").unwrap();
    for name in ["a.rs", "b.rs", "c.rs"] {
        std::fs::write(fx.0.join("src").join(name), "new\n").unwrap();
    }
    std::fs::write(fx.0.join("outside.rs"), "new\n").unwrap();
    let budget = mdkg_git::Budget::DEFAULT;
    let inputs = host_inputs("lane-a");
    let before = mdkg_git::children::spawned_here();
    let unleased = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap();
    assert_eq!(unleased, ["outside.rs"]);
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "a folder lease's check started a process"
    );
    std::fs::create_dir_all(fx.0.join("src/deep/.mdkg")).unwrap();
    std::fs::write(fx.0.join("src/deep/.mdkg/config.json"), "{}\n").unwrap();
    let unleased = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &budget).unwrap();
    assert_eq!(
        unleased,
        [
            "outside.rs",
            "src/a.rs",
            "src/b.rs",
            "src/c.rs",
            "src/deep/.mdkg/config.json",
            "src/lib.rs"
        ]
    );
    assert_eq!(mdkg_git::children::spawned_here(), before);
}

/// A checkout with `src/lib.rs` committed, its graph read from the
/// worktree, and `lane-a`'s claim of `target` made: the claim's call.
fn claimed_folder(target: &str, before_claim: impl FnOnce(&Path)) -> (Fixture, Report) {
    let fx = Fixture::new();
    git(&fx.0, &["config", "--unset", "mdkg.graph.ref"]);
    std::fs::create_dir_all(fx.0.join("src")).expect("src");
    std::fs::write(fx.0.join("src/lib.rs"), "\n").expect("src/lib.rs");
    git(&fx.0, &["add", "-A"]);
    git(
        &fx.0,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-q",
            "-m",
            "source",
        ],
    );
    before_claim(&fx.0);
    let kernel = kernel();
    let graph = kernel
        .open_with(&fx.0, OpenOptions::default(), &CallInputs::default())
        .expect("the graph opens");
    let call = graph
        .call_via_with(
            caller(),
            None,
            Transport::Library,
            None,
            CallInputs::default(),
        )
        .expect("a call");
    let claim = mdkg_api::find("lease.claim").expect("lease.claim");
    let claimed = call.run(
        claim.name,
        &Request {
            op: claim.name,
            body: json!({"target": target}),
        },
    );
    (fx, claimed)
}

/// A folder lease's folder is read under the audit's own budget, never the
/// default's: a change 70 folders down is answered at a depth of 70 with no
/// process started, and refused, typed, one folder short of it, with still
/// none started (1a04 review V3 F18).
#[test]
fn a_folder_lease_is_read_under_the_audits_depth() {
    let (fx, claimed) = claimed_folder("src", |_| {});
    assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
    let mut deep = fx.0.join("src");
    for level in 1..70 {
        deep.push(format!("d{level}"));
    }
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(deep.join("x.rs"), "new\n").unwrap();
    let inputs = host_inputs("lane-a");
    let before = mdkg_git::children::spawned_here();
    let deep_enough = mdkg_git::Budget {
        depth: 70,
        ..mdkg_git::Budget::DEFAULT
    };
    let unleased = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &deep_enough).unwrap();
    assert!(unleased.is_empty(), "{unleased:?}");
    let short = mdkg_git::Budget {
        depth: 69,
        ..mdkg_git::Budget::DEFAULT
    };
    let refused = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &short).unwrap_err();
    assert!(
        matches!(
            refused,
            mdkg_api::leases::AuditError::Refused(Refusal::Incomplete {
                limit: Limit::Depth,
                ..
            })
        ),
        "{refused:?}"
    );
    assert_eq!(
        mdkg_git::children::spawned_here(),
        before,
        "a folder lease's check started a process"
    );
}

/// The audit's folder reads draw on what its checkout read left of the one
/// budget, never a fresh allowance each: with exactly the entries the
/// checkout read needs, a change a folder lease covers refuses, typed,
/// with no process started (codex-5 V4 #1).
#[test]
fn a_folder_lease_draws_on_the_audits_one_budget() {
    let (fx, claimed) = claimed_folder("src", |_| {});
    assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
    std::fs::write(fx.0.join("src/a.rs"), "new\n").unwrap();
    let checkout = mdkg_git::checked_worktree(&fx.0).unwrap();
    let with = |entries| mdkg_git::Budget {
        entries,
        ..mdkg_git::Budget::DEFAULT
    };
    let needed = (1..10_000)
        .find(|n| {
            mdkg_git::walk::changes(
                &checkout,
                mdkg_git::Conversion::Changed,
                &[
                    mdkg_git::walk::Class::Untracked,
                    mdkg_git::walk::Class::Nested,
                ],
                &with(*n),
            )
            .is_ok()
        })
        .expect("the checkout read fits a budget");
    let inputs = host_inputs("lane-a");
    let before = mdkg_git::children::spawned_here();
    let refused = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &with(needed)).unwrap_err();
    assert!(
        matches!(
            refused,
            mdkg_api::leases::AuditError::Refused(mdkg_git::Refusal::Incomplete {
                limit: mdkg_git::Limit::Entries,
                ..
            })
        ),
        "{refused:?}"
    );
    let unleased = mdkg_api::leases::audit(&fx.0, &inputs, now_ms, &with(needed * 2)).unwrap();
    assert!(unleased.is_empty(), "{unleased:?}");
    assert_eq!(mdkg_git::children::spawned_here(), before);
}

/// A nested repository in the folder counts in the case checks as git's
/// listing shows it, its folder with a trailing `/`: one spelled as a
/// staged deletion's file in another case refuses the claim with the old
/// listing's text (codex-5 V4 #2). Only where the file system folds case.
#[test]
fn a_folder_claim_sees_a_nested_repository_in_its_case_checks() {
    let (fx, claimed) = claimed_folder("src", |top| {
        if top.join("SRC").exists() {
            git(top, &["rm", "-q", "src/lib.rs"]);
            std::fs::create_dir_all(top.join("src/Lib.rs")).expect("src/Lib.rs");
            test_git::init(&top.join("src/Lib.rs"), "main");
        }
    });
    if !fx.0.join("SRC").exists() {
        return;
    }
    let text = format!("{:?} {:?}", claimed.failure, claimed.diagnostics);
    assert!(claimed.failure.is_some(), "{text}");
    assert!(
        text.contains("a rename of src/lib.rs to src/Lib.rs/, differing only in case, is staged"),
        "{text}"
    );
}

/// A case-only rename staged inside the folder refuses its claim, as the
/// git listing did (1a04 review V3 F23). Where the file system tells the
/// two spellings apart the rename isn't case-only to it, so the check is
/// on a folder that folds case.
#[test]
fn a_folder_claim_refuses_a_staged_case_only_rename() {
    let (fx, claimed) = claimed_folder("src", |top| {
        if top.join("SRC").exists() {
            git(top, &["mv", "src/lib.rs", "src/Lib.rs"]);
        }
    });
    if !fx.0.join("SRC").exists() {
        return;
    }
    let text = format!("{:?} {:?}", claimed.failure, claimed.diagnostics);
    assert!(claimed.failure.is_some(), "{text}");
    assert!(
        text.contains("a rename of src/lib.rs to src/Lib.rs, differing only in case, is staged"),
        "{text}"
    );
}

fn k6_repo() -> Fixture {
    let root =
        std::env::temp_dir().join(format!("mdkg-api-k6-events-{}", mdkg_format::Uuid7::now()));
    std::fs::create_dir_all(root.join(".mdkg")).expect("graph folder");
    std::fs::create_dir_all(root.join("src")).expect("src folder");
    let root = std::fs::canonicalize(root).expect("fixture path");
    std::fs::write(
        root.join(".mdkg/config.json"),
        serde_json::to_vec_pretty(&json!({
            "schema_version": 3,
            "format_version": "0.7",
            "graph_id": "0192f3a4-0000-7000-8000-000000000606"
        }))
        .expect("serialize config"),
    )
    .expect("graph config");
    for name in ["a.rs", "b.rs", "c.rs", "d.rs", "e.rs"] {
        std::fs::write(root.join("src").join(name), format!("// {name}\n")).expect("src file");
    }
    std::fs::write(root.join("top.rs"), "// top.rs\n").expect("top file");
    test_git::init(&root, "main");
    git(&root, &["add", "."]);
    git(
        &root,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-q",
            "-m",
            "fixture",
        ],
    );
    Fixture(root)
}

fn read_all_events(store_path: &Path) -> Vec<mdkg_coord_sqlite::events::Event> {
    let mut reader = mdkg_coord_sqlite::events::Reader::open(
        store_path,
        "0192f3a4-0000-7000-8000-000000000606",
        Some("start"),
    )
    .expect("event reader");
    let mut out = Vec::new();
    loop {
        let page = reader.poll(64).expect("poll events");
        out.extend(page.events);
        if !page.more {
            return out;
        }
    }
}

fn k6_call(
    kernel: &Kernel,
    root: &Path,
    actor: &str,
    now_ms: u64,
    ttl_ms: u64,
    session: Option<&str>,
) -> Call {
    let mut inputs = CallInputs::default();
    inputs.clock = Some(mdkg_ops::Clock {
        now_ms,
        lease_ttl_ms: ttl_ms,
    });
    if let Some(s) = session {
        inputs.env.session = Some(s.to_owned());
    }
    let graph = kernel
        .open_with(root, OpenOptions::default(), &inputs)
        .expect("open graph");
    graph
        .call_via_with(
            mdkg_api::Caller {
                actor: Some(actor.to_owned()),
                ..mdkg_api::Caller::this_process()
            },
            None,
            Transport::Library,
            None,
            inputs,
        )
        .expect("call")
}

#[test]
fn per_grant_lease_events_for_multi_claim_renew_release_expire_and_readonly_status() {
    let fx = k6_repo();
    let store_path = fx.0.join(".git/mdkg/coord.sqlite");
    let kernel = Kernel::new(Options::default());

    // Multi-grant claim (N = 2).
    let claim = k6_call(&kernel, &fx.0, "lane-a", 100, 1000, None).run(
        "lease.claim",
        &Request {
            op: "lease.claim",
            body: json!({"target": "src/a.rs", "more": ["src/b.rs"]}),
        },
    );
    assert_eq!(claim.failure, None, "{:?}", claim.diagnostics);
    let events = read_all_events(&store_path);
    let claimed: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "mdkg.lease.claimed")
        .collect();
    assert_eq!(claimed.len(), 2, "{claimed:?}");
    let claimed_scopes: Vec<_> = claimed
        .iter()
        .map(|e| {
            assert_eq!(e.data["lease"]["owner"], "lane-a");
            assert_eq!(e.data["lease"]["status"], "active");
            let id = e.data["lease"]["id"].as_str().expect("lease id");
            assert!(e.subjects.contains(&format!("/v1/leases/{id}")));
            assert!(e.subjects.contains(&"/v1/agents/lane-a".to_owned()));
            e.data["lease"]["scope"]
                .as_str()
                .expect("claimed scope")
                .to_owned()
        })
        .collect();
    assert_eq!(claimed_scopes, vec!["src/a.rs", "src/b.rs"]);

    // Modify both files so renew extends both path leases (N = 2).
    std::fs::write(fx.0.join("src/a.rs"), "// dirty a\n").expect("dirty a");
    std::fs::write(fx.0.join("src/b.rs"), "// dirty b\n").expect("dirty b");
    let renew = k6_call(&kernel, &fx.0, "lane-a", 500, 1000, None).run(
        "lease.renew",
        &Request {
            op: "lease.renew",
            body: json!({}),
        },
    );
    assert_eq!(renew.failure, None, "{:?}", renew.diagnostics);
    let events = read_all_events(&store_path);
    let renewed: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "mdkg.lease.renewed")
        .collect();
    assert_eq!(renewed.len(), 2, "{renewed:?}");
    for e in &renewed {
        assert_eq!(e.data["lease"]["owner"], "lane-a");
        assert_eq!(e.data["lease"]["status"], "active");
        assert_eq!(e.data["lease"]["deadline_ms"], 1500);
    }

    // Multi-grant release (N = 2).
    let release = k6_call(&kernel, &fx.0, "lane-a", 600, 1000, None).run(
        "lease.release",
        &Request {
            op: "lease.release",
            body: json!({"target": "src/a.rs", "more": ["src/b.rs"]}),
        },
    );
    assert_eq!(release.failure, None, "{:?}", release.diagnostics);
    let events = read_all_events(&store_path);
    let released: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "mdkg.lease.released")
        .collect();
    assert_eq!(released.len(), 2, "{released:?}");
    let released_scopes: Vec<_> = released
        .iter()
        .map(|e| {
            assert_eq!(e.data["lease"]["owner"], "lane-a");
            assert_eq!(e.data["lease"]["status"], "released");
            e.data["lease"]["scope"]
                .as_str()
                .expect("released scope")
                .to_owned()
        })
        .collect();
    assert_eq!(released_scopes, vec!["src/a.rs", "src/b.rs"]);

    // Negative 4: repeated release emits 0 duplicate released events or new log records.
    let before_repeat_release = events.len();
    let repeat_release = k6_call(&kernel, &fx.0, "lane-a", 650, 1000, None).run(
        "lease.release",
        &Request {
            op: "lease.release",
            body: json!({"target": "src/a.rs", "more": ["src/b.rs"]}),
        },
    );
    assert_eq!(
        repeat_release.failure, None,
        "{:?}",
        repeat_release.diagnostics
    );
    assert_eq!(read_all_events(&store_path).len(), before_repeat_release);

    // Claim 2 leases that will expire (c.rs, d.rs at t=1000 -> deadline 2000),
    // 1 unexpired lease (e.rs at t=1500 -> deadline 2500),
    // and 1 session-held lease (a.rs held by session "run-1").
    let c_and_d = k6_call(&kernel, &fx.0, "lane-a", 1000, 1000, None).run(
        "lease.claim",
        &Request {
            op: "lease.claim",
            body: json!({"target": "src/c.rs", "more": ["src/d.rs"]}),
        },
    );
    assert_eq!(c_and_d.failure, None, "{:?}", c_and_d.diagnostics);
    let unexpired = k6_call(&kernel, &fx.0, "lane-b", 1500, 1000, None).run(
        "lease.claim",
        &Request {
            op: "lease.claim",
            body: json!({"target": "src/e.rs"}),
        },
    );
    assert_eq!(unexpired.failure, None, "{:?}", unexpired.diagnostics);
    let mut store = mdkg_coord_sqlite::Store::open(&store_path, 1000).expect("open store");
    let held_id = match store
        .execute(&mdkg_coord::Command::Claim {
            owner: "lane-c".into(),
            scope: mdkg_coord::Scope::new("src/a.rs"),
            mode: mdkg_coord::Mode::Exclusive,
            now: 1000,
            request: None,
            node: None,
            branch: None,
        })
        .expect("claim held")
    {
        mdkg_coord::Outcome::Lease { lease } => lease,
        other => panic!("expected lease, got {other:?}"),
    };
    store
        .execute(&mdkg_coord::Command::Hold {
            owner: "lane-c".into(),
            lease: held_id.clone(),
            session: "run-1".into(),
        })
        .expect("hold lease");
    drop(store);

    // Read-only `status` past deadline emits 0 expired events and 0 log writes.
    let before_status = read_all_events(&store_path).len();
    let status = k6_call(&kernel, &fx.0, "lane-a", 2100, 1000, None).run(
        "coordination.status",
        &Request {
            op: "coordination.status",
            body: json!({}),
        },
    );
    assert_eq!(status.failure, None, "{:?}", status.diagnostics);
    let after_status = read_all_events(&store_path);
    assert_eq!(after_status.len(), before_status);
    assert_eq!(
        after_status
            .iter()
            .filter(|e| e.kind == "mdkg.lease.expired")
            .count(),
        0
    );

    // Multi-grant expiry via `repo::expire_due`: emits 2 per-grant expired events
    // in deterministic BTreeMap lease-id order; unexpired and session-held emit 0.
    let mut store = mdkg_coord_sqlite::Store::open(&store_path, 1000).expect("open store");
    mdkg_api::leases::repo::expire_due(&mut store, 2100).expect("expire_due");
    let after_expire = read_all_events(&store_path);
    let expired: Vec<_> = after_expire
        .iter()
        .filter(|e| e.kind == "mdkg.lease.expired")
        .collect();
    assert_eq!(expired.len(), 2, "{expired:?}");
    let expired_ids: Vec<String> = expired
        .iter()
        .map(|e| {
            assert!(e.data.get("lease").is_none(), "{e:?}");
            let leases = e.data["leases"]
                .as_array()
                .expect("per-grant leases singleton");
            assert_eq!(leases.len(), 1, "{e:?}");
            assert_eq!(leases[0]["owner"], "lane-a");
            assert_eq!(leases[0]["status"], "expired");
            let id = leases[0]["id"]
                .as_str()
                .expect("expired lease id")
                .to_owned();
            assert!(e.subjects.contains(&format!("/v1/leases/{id}")));
            assert!(e.subjects.contains(&"/v1/agents/lane-a".to_owned()));
            id
        })
        .collect();
    let mut sorted_ids = expired_ids.clone();
    sorted_ids.sort();
    assert_eq!(
        expired_ids, sorted_ids,
        "deterministic BTreeMap lease-id order"
    );
    let expired_scopes: Vec<_> = expired
        .iter()
        .map(|e| {
            e.data["leases"][0]["scope"]
                .as_str()
                .expect("expired scope")
        })
        .collect();
    assert_eq!(expired_scopes, vec!["src/c.rs", "src/d.rs"]);

    // Negative 6: unexpired and session-held leases remain active and un-expired.
    let state = store.coordinator().expect("coordinator");
    assert_eq!(
        state.lease(&held_id).expect("held lease").status,
        mdkg_coord::Status::Active
    );
    assert!(
        state
            .leases()
            .any(|l| l.scope.as_str() == "src/e.rs" && l.status == mdkg_coord::Status::Active)
    );

    // Negative 5a: repeated expire_due emits 0 additional events or journal entries.
    mdkg_api::leases::repo::expire_due(&mut store, 2100).expect("second expire_due");
    assert_eq!(read_all_events(&store_path).len(), after_expire.len());
}

#[test]
fn negative_claim_many_rollback_and_raced_expire_due_emit_no_duplicates_or_error_records() {
    let fx = k6_repo();
    let store_path = fx.0.join(".git/mdkg/coord.sqlite");
    let kernel = Kernel::new(Options::default());
    let store_counts = |path: &Path| -> (i64, i64) {
        let conn = rusqlite::Connection::open(path).expect("sqlite");
        let j: i64 = conn
            .query_row("SELECT count(*) FROM journal", [], |r| r.get(0))
            .expect("journal count");
        let l: i64 = conn
            .query_row("SELECT count(*) FROM log", [], |r| r.get(0))
            .expect("log count");
        (j, l)
    };

    // lane-b holds src/b.rs; lane-a holds src/a.rs.
    let hold_b = k6_call(&kernel, &fx.0, "lane-b", 100, 1000, None).run(
        "lease.claim",
        &Request {
            op: "lease.claim",
            body: json!({"target": "src/b.rs"}),
        },
    );
    assert_eq!(hold_b.failure, None, "{:?}", hold_b.diagnostics);
    let hold_a = k6_call(&kernel, &fx.0, "lane-a", 100, 1000, None).run(
        "lease.claim",
        &Request {
            op: "lease.claim",
            body: json!({"target": "src/a.rs"}),
        },
    );
    assert_eq!(hold_a.failure, None, "{:?}", hold_a.diagnostics);

    // Negative 1a (preflight refusal on another actor's lease): emits 0 claimed events and 0 writes.
    let (j_before, l_before) = store_counts(&store_path);
    let preflight_refused = k6_call(&kernel, &fx.0, "lane-a", 110, 1000, None).run(
        "lease.claim",
        &Request {
            op: "lease.claim",
            body: json!({"target": "top.rs", "more": ["src/b.rs"]}),
        },
    );
    assert!(
        preflight_refused.failure.is_some(),
        "claim_many must be refused"
    );
    assert_eq!(store_counts(&store_path), (j_before, l_before));

    // Negative 1b (true mid-transaction claim_many rollback): target 1 (`top.rs`) is free
    // and staged inside the IMMEDIATE transaction, then target 2 (`src/`) fails the
    // same-owner nested-scope check against lane-a's existing `src/a.rs` lease, rolling
    // back the entire transaction with zero journal/log delta and zero claimed events.
    let (j_before, l_before) = store_counts(&store_path);
    let claimed_before = read_all_events(&store_path)
        .iter()
        .filter(|e| e.kind == "mdkg.lease.claimed")
        .count();
    let mid_tx_rollback = k6_call(&kernel, &fx.0, "lane-a", 115, 1000, None).run(
        "lease.claim",
        &Request {
            op: "lease.claim",
            body: json!({"target": "top.rs", "more": ["src/"]}),
        },
    );
    assert!(
        mid_tx_rollback.failure.is_some(),
        "mid-tx same-owner nested overlap must roll back"
    );
    assert_eq!(
        store_counts(&store_path),
        (j_before, l_before),
        "rolled-back mid-tx claim_many leaves journal and log heads unchanged"
    );
    assert_eq!(
        read_all_events(&store_path)
            .iter()
            .filter(|e| e.kind == "mdkg.lease.claimed")
            .count(),
        claimed_before
    );

    // Negative 5b (raced expire_due with BOTH stores opened before the lock/race):
    let mut store1 = mdkg_coord_sqlite::Store::open(&store_path, 1000).expect("store1");
    let mut store2 = mdkg_coord_sqlite::Store::open(&store_path, 1000).expect("store2");
    let claim_at = |owner: &str, scope: &str| mdkg_coord::Command::Claim {
        owner: owner.into(),
        scope: mdkg_coord::Scope::new(scope),
        mode: mdkg_coord::Mode::Exclusive,
        now: 100,
        request: None,
        node: None,
        branch: None,
    };
    let l1 = match store1
        .execute(&claim_at("lane-a", "src/c.rs"))
        .expect("claim c")
    {
        mdkg_coord::Outcome::Lease { lease } => lease,
        other => panic!("{other:?}"),
    };
    let l2 = match store1
        .execute(&claim_at("lane-a", "src/d.rs"))
        .expect("claim d")
    {
        mdkg_coord::Outcome::Lease { lease } => lease,
        other => panic!("{other:?}"),
    };
    let due_ids: Vec<mdkg_coord::LeaseId> = store1
        .coordinator()
        .expect("coordinator")
        .leases()
        .filter(|l| l.confirmed && l.status == mdkg_coord::Status::Active)
        .map(|l| l.id.clone())
        .collect();
    assert_eq!(due_ids.len(), 4);
    assert!(due_ids.contains(&l1) && due_ids.contains(&l2));

    let (j_before, l_before) = store_counts(&store_path);
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let racer = std::thread::spawn(move || {
        locked_rx.recv().expect("wait for write lock");
        mdkg_api::leases::repo::expire_due(&mut store2, 5000)
    });

    let mut rest = due_ids[1..].iter().cloned();
    let chain = store1
        .execute_with_chain(
            |_| {
                locked_tx.send(()).expect("signal locked");
                // Both stores are already open; give racer time to finish its
                // unlocked WAL read (seeing due leases) and block on BEGIN IMMEDIATE.
                std::thread::sleep(std::time::Duration::from_millis(60));
                Ok(mdkg_coord::Command::Expire {
                    lease: due_ids[0].clone(),
                    now: 5000,
                })
            },
            |_, _| {
                rest.next()
                    .map(|lease| mdkg_coord::Command::Expire { lease, now: 5000 })
            },
            None,
        )
        .expect("winner chain");
    assert!(chain.recorded);
    racer
        .join()
        .expect("racer thread")
        .expect("losing racer returns Ok(())");

    let (j_after, l_after) = store_counts(&store_path);
    assert_eq!(j_after - j_before, 4, "exact total journal delta");
    assert_eq!(l_after - l_before, 4, "exact total log delta");
    let events = read_all_events(&store_path);
    let expired: Vec<_> = events
        .iter()
        .filter(|e| e.kind == "mdkg.lease.expired")
        .collect();
    assert_eq!(expired.len(), 4, "{expired:?}");
    assert!(
        events
            .iter()
            .all(|e| e.data.get("refused") != Some(&json!(true))),
        "zero losing-racer error records: {events:?}"
    );
    let conn = rusqlite::Connection::open(&store_path).expect("sqlite");
    let expire_journal_rows: i64 = conn
        .query_row(
            "SELECT count(*) FROM journal WHERE seq > ?1 AND json_extract(command, '$.op') = 'expire'",
            [j_before],
            |r| r.get(0),
        )
        .expect("journal count");
    assert_eq!(expire_journal_rows, 4);

    // Negative 5c (multi-thread barrier race with all 4 stores opened beforehand):
    let fx2 = k6_repo();
    let store_path2 = fx2.0.join(".git/mdkg/coord.sqlite");
    let mut setup = mdkg_coord_sqlite::Store::open(&store_path2, 1000).expect("setup store");
    for scope in ["src/a.rs", "src/b.rs", "src/c.rs"] {
        setup
            .execute(&claim_at("lane-a", scope))
            .expect("setup claim");
    }
    drop(setup);
    let (j2_before, l2_before) = store_counts(&store_path2);
    let stores: Vec<_> = (0..4)
        .map(|_| mdkg_coord_sqlite::Store::open(&store_path2, 1000).expect("worker store"))
        .collect();

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let handles: Vec<_> = stores
        .into_iter()
        .map(|mut s| {
            let b = barrier.clone();
            std::thread::spawn(move || {
                b.wait();
                mdkg_api::leases::repo::expire_due(&mut s, 5000)
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread").expect("expire_due ok");
    }
    let (j2_after, l2_after) = store_counts(&store_path2);
    assert_eq!(j2_after - j2_before, 3, "exact total journal delta");
    assert_eq!(l2_after - l2_before, 3, "exact total log delta");
    let race_events = read_all_events(&store_path2);
    assert_eq!(
        race_events
            .iter()
            .filter(|e| e.kind == "mdkg.lease.expired")
            .count(),
        3
    );
    assert!(
        race_events
            .iter()
            .all(|e| e.data.get("refused") != Some(&json!(true))),
        "zero error records from concurrent racers: {race_events:?}"
    );
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
