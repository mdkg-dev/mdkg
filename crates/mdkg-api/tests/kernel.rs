//! The kernel handle: a graph by its exact root, the store's version checks,
//! and the calls on it (DECISIONs 2 and 3).

#![cfg(test)]

use std::path::{Path, PathBuf};

use mdkg_api::{Code, Kernel, OpenOptions, Options, Transport};

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;

/// A throwaway checkout holding a graph, removed when dropped.
struct Fixture(PathBuf);

impl Fixture {
    fn new(name: &str) -> Self {
        let fx = Self::folder(name);
        std::fs::create_dir_all(fx.0.join(".mdkg")).unwrap();
        std::fs::write(fx.0.join(".mdkg/config.json"), "{}\n").unwrap();
        test_git::init(&fx.0, "main");
        fx
    }

    /// A plain folder: no checkout, no graph.
    fn folder(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-api-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(dir).unwrap())
    }

    fn root(&self) -> &Path {
        &self.0
    }

    fn store(&self) -> PathBuf {
        self.0.join(".git/mdkg/coord.sqlite")
    }

    /// A current store, with its `meta` row `key` set to `value`.
    /// A raw connection holding the store, as a running supervisor's or
    /// server's long-lived ones do: its `-wal` and `-shm` stay beside it
    /// (one read makes them). A store nothing holds has neither, and a
    /// read-only graph refuses it
    /// (`a_read_only_graph_writes_nothing_and_creates_nothing`).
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

    fn store_with(&self, key: &str, value: &str) {
        std::fs::create_dir_all(self.store().parent().unwrap()).unwrap();
        drop(mdkg_coord_sqlite::Store::open(&self.store(), 1000).unwrap());
        rusqlite::Connection::open(self.store())
            .unwrap()
            .execute("UPDATE meta SET value = ?1 WHERE key = ?2", [value, key])
            .unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn code(e: &mdkg_api::GraphError) -> Code {
    e.diagnostic.code
}

#[test]
fn the_versions_are_the_owning_crates() {
    assert_eq!(mdkg_api::VERSION, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        mdkg_coord_sqlite::build_label(),
        format!(
            "{}+msg{}",
            mdkg_api::STORE_SCHEMA_VERSION,
            mdkg_api::MAIL_SCHEMA_VERSION
        )
    );
    assert_eq!(mdkg_api::GRAPH_FORMAT, "0.7");
}

#[test]
fn a_graph_opens_only_by_its_exact_root() {
    let fx = Fixture::new("root");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    assert_eq!(graph.root(), fx.root());
    // No store yet: opening created none.
    assert!(!fx.store().exists());

    // A folder inside the graph isn't a root: nothing searches upward.
    let inner = fx.root().join(".mdkg");
    let e = kernel.open(&inner, OpenOptions::default()).unwrap_err();
    assert_eq!(code(&e), Code::ConfigMissing);

    // A folder inside the checkout that holds no graph isn't one either.
    let empty = fx.root().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let e = kernel.open(&empty, OpenOptions::default()).unwrap_err();
    assert_eq!(code(&e), Code::ConfigMissing);
    assert_eq!(graph.mode(), mdkg_api::Mode::Checkout);
    assert_eq!(graph.top(), fx.root());
}

/// A graph in a folder inside a checkout (`repo/sub/.mdkg`) opens with that
/// folder as its root and its files, and with the checkout's store and top
/// for the turn checks. Opening creates nothing.
#[test]
fn a_graph_in_a_folder_inside_a_checkout_opens_as_its_own_root() {
    use mdkg_api::GraphRef as _;
    let fx = Fixture::new("nested");
    let sub = fx.root().join("sub");
    std::fs::create_dir_all(sub.join(".mdkg")).unwrap();
    std::fs::write(sub.join(".mdkg/config.json"), "{}\n").unwrap();
    let kernel = kernel();
    let graph = kernel.open(&sub, OpenOptions::default()).unwrap();
    assert_eq!(graph.root(), sub);
    assert_eq!(graph.top(), fx.root());
    assert_eq!(graph.mode(), mdkg_api::Mode::Checkout);
    assert!(!fx.store().exists(), "opening created no store");
    assert!(!sub.join(".git").exists());
    let call = graph.call(me(Some("lane-a"))).unwrap();
    assert_eq!(call.root(), sub);
    assert_eq!(call.top(), fx.root());
    assert_eq!(call.files().unwrap(), sub);
    assert_eq!(call.store_path(), Some(fx.store().as_path()));
    // The checkout's own graph opens beside it, with the same store.
    let top = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let top_call = top.call(me(Some("lane-a"))).unwrap();
    assert_eq!(top_call.store_path(), call.store_path());
    assert_eq!(top_call.files().unwrap(), fx.root());
    // A graph folder two levels down opens the same way.
    let deep = fx.root().join("a/b");
    std::fs::create_dir_all(deep.join(".mdkg")).unwrap();
    std::fs::write(deep.join(".mdkg/config.json"), "{}\n").unwrap();
    let graph = kernel.open(&deep, OpenOptions::default()).unwrap();
    assert_eq!((graph.root(), graph.top()), (deep.as_path(), fx.root()));
}

/// In graph-ref mode the checkout holds no graph of its own: the graph is
/// the clone's graph ref, and its checkout's top opens it.
#[test]
fn a_checkout_in_graph_ref_mode_opens_as_its_graph() {
    let fx = Fixture::new("refmode");
    std::fs::remove_dir_all(fx.root().join(".mdkg")).unwrap();
    let kernel = kernel();
    // No graph here, and none on a ref: refused.
    let e = kernel.open(fx.root(), OpenOptions::default()).unwrap_err();
    assert_eq!(code(&e), Code::ConfigMissing);
    let ok = std::process::Command::new("git")
        .args(["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"])
        .current_dir(fx.root())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git config");
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    assert_eq!(graph.root(), fx.root());
    assert_eq!(graph.mode(), mdkg_api::Mode::Ref);
    assert!(!fx.store().exists(), "opening created no store");
    // A folder inside the checkout still isn't a root.
    let inner = fx.root().join("sub");
    std::fs::create_dir_all(&inner).unwrap();
    let e = kernel.open(&inner, OpenOptions::default()).unwrap_err();
    assert_eq!(code(&e), Code::ConfigMissing);
}

/// A checkout that still holds a `.mdkg` copy while its clone names a
/// graph ref opens as the graph ref: the copy is stale, never the graph,
/// whichever interface opens it.
#[test]
fn a_stale_checkout_copy_in_graph_ref_mode_opens_as_the_graph_ref() {
    let fx = Fixture::new("refstale");
    assert!(fx.root().join(".mdkg/config.json").is_file());
    let ok = std::process::Command::new("git")
        .args(["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"])
        .current_dir(fx.root())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git config");
    let graph = kernel().open(fx.root(), OpenOptions::default()).unwrap();
    assert_eq!(graph.mode(), mdkg_api::Mode::Ref);
}

/// A graph folder no git repository holds opens as a graph with no store, as
/// `init` makes one there: a call runs its operation, and the store is
/// `io.git_failed`, the CLI's coordination refusal there. Read-only or not,
/// nothing is created.
#[test]
fn a_graph_no_repository_holds_opens_with_no_store() {
    use mdkg_api::GraphRef as _;
    let fx = Fixture::folder("nogit");
    std::fs::create_dir_all(fx.root().join(".mdkg")).unwrap();
    std::fs::write(fx.root().join(".mdkg/config.json"), "{}\n").unwrap();
    let kernel = kernel();
    for options in [
        OpenOptions::default(),
        OpenOptions::default().read_only(true),
    ] {
        let graph = kernel.open(fx.root(), options).unwrap();
        assert_eq!(graph.root(), fx.root());
        assert_eq!(graph.mode(), mdkg_api::Mode::Checkout);
        let e = graph.store_versions().unwrap_err();
        assert_eq!(code(&e), Code::IoGitFailed);
        assert_eq!(e.exit_code(), 4);
        assert_eq!(
            e.diagnostic.hint.as_deref(),
            Some("coordination needs the graph to be inside a git repository")
        );
        let call = graph.call(me(Some("lane-a"))).unwrap();
        assert_eq!(call.store_path(), None);
        let report = call.run(echo_op().name, &request(serde_json::json!({"say": "hi"})));
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        assert_eq!(report.data.unwrap()["said"], "hi");
    }
    let mut made: Vec<_> = std::fs::read_dir(fx.root())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    made.sort();
    assert_eq!(made, [".mdkg"], "opening created nothing");
}

#[test]
fn a_newer_store_is_refused_untouched() {
    let fx = Fixture::new("newer");
    fx.store_with("schema", "99");
    let _live = fx.hold();
    let before = std::fs::read(fx.store()).unwrap();
    let kernel = kernel();
    for options in [
        OpenOptions::default(),
        OpenOptions::default().allow_store_upgrade(true),
    ] {
        let e = kernel.open(fx.root(), options).unwrap_err();
        assert_eq!(code(&e), Code::CoordStoreTooNew, "{options:?}");
    }
    assert_eq!(std::fs::read(fx.store()).unwrap(), before);
}

/// A read-only open
/// refuses as the read's own (`store.read_only`, a usage error, exit 1),
/// with a hint naming the graph's root; a writable open of the same store
/// reports `coord.store_too_new`.
#[test]
fn a_newer_store_is_refused_as_the_read_s_own_only_on_a_read_only_open() {
    let fx = Fixture::new("newer-read");
    fx.store_with("schema", "99");
    let _live = fx.hold();
    let kernel = kernel();
    let read = kernel
        .open(fx.root(), OpenOptions::default().read_only(true))
        .unwrap_err();
    assert_eq!(code(&read), Code::StoreReadOnly, "{read:?}");
    assert_eq!(read.kind, mdkg_api::ErrorKind::Usage, "exit 1");
    let root = std::fs::canonicalize(fx.root()).unwrap();
    let hint = read.diagnostic.hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains(&format!("--root {}", root.display())),
        "{hint}"
    );
    let write = kernel.open(fx.root(), OpenOptions::default()).unwrap_err();
    assert_eq!(code(&write), Code::CoordStoreTooNew, "{write:?}");
    assert_eq!(write.kind, mdkg_api::ErrorKind::Failure);
}

#[test]
fn an_older_store_is_upgraded_only_when_allowed() {
    let fx = Fixture::new("older");
    fx.store_with("msg_schema", "2");
    let live = fx.hold();
    let before = std::fs::read(fx.store()).unwrap();
    let kernel = kernel();
    let e = kernel.open(fx.root(), OpenOptions::default()).unwrap_err();
    assert_eq!(code(&e), Code::CoordStoreUpgradeNeeded);
    // A read-only open refuses as the read's own.
    for options in [
        OpenOptions::default().read_only(true),
        OpenOptions::default()
            .read_only(true)
            .allow_store_upgrade(true),
    ] {
        let e = kernel.open(fx.root(), options).unwrap_err();
        assert_eq!(code(&e), Code::StoreReadOnly, "{options:?}");
    }
    assert_eq!(std::fs::read(fx.store()).unwrap(), before, "untouched");

    drop(live);
    let graph = kernel
        .open(fx.root(), OpenOptions::default().allow_store_upgrade(true))
        .unwrap();
    let versions = graph.store_versions().unwrap();
    assert_eq!(versions.label, Some(mdkg_coord_sqlite::build_label()));
    assert_eq!(versions.upgrade, None);
}

/// Leaves the store as a writer that spilled pages and then crashed left
/// it: the database and its hot rollback journal as they were
/// mid-transaction. Returns the journal's path.
fn crash(store: &Path) -> PathBuf {
    let writer = rusqlite::Connection::open(store).unwrap();
    writer
        .execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA cache_size=1; BEGIN IMMEDIATE;
             CREATE TABLE spill(x TEXT);",
        )
        .unwrap();
    for _ in 0..200 {
        writer
            .execute("INSERT INTO spill(x) VALUES (?1)", ["x".repeat(4000)])
            .unwrap();
    }
    let journal = store.with_file_name("coord.sqlite-journal");
    let database = std::fs::read(store).unwrap();
    let hot = std::fs::read(&journal).unwrap();
    writer.execute_batch("ROLLBACK;").unwrap();
    drop(writer);
    std::fs::write(store, database).unwrap();
    std::fs::write(&journal, hot).unwrap();
    journal
}

/// A hot rollback journal hides the store's recorded versions until a
/// writer rolls it back. A writable graph's open reads them from a
/// recovered copy first, so a newer store, or an older one it may not
/// upgrade, is refused with the store and its journal as they were; a
/// read-only graph refuses it untouched without looking.
#[test]
fn a_store_with_a_hot_journal_is_refused_untouched() {
    let kernel = kernel();
    for (key, value, options, expected) in [
        (
            "schema",
            "99",
            OpenOptions::default(),
            Code::CoordStoreTooNew,
        ),
        (
            "schema",
            "99",
            OpenOptions::default().allow_store_upgrade(true),
            Code::CoordStoreTooNew,
        ),
        (
            "schema",
            "99",
            OpenOptions::default().read_only(true),
            Code::StoreReadOnly,
        ),
        (
            "msg_schema",
            "2",
            OpenOptions::default(),
            Code::CoordStoreUpgradeNeeded,
        ),
        (
            "msg_schema",
            "2",
            OpenOptions::default().read_only(true),
            Code::StoreReadOnly,
        ),
    ] {
        let fx = Fixture::new("hot");
        fx.store_with(key, value);
        let journal = crash(&fx.store());
        let bytes = || {
            (
                std::fs::read(fx.store()).unwrap(),
                std::fs::read(&journal).unwrap(),
            )
        };
        let before = bytes();
        let e = kernel.open(fx.root(), options).unwrap_err();
        assert_eq!(code(&e), expected, "{key} {options:?}: {e:?}");
        if expected == Code::StoreReadOnly {
            assert_recovery_hint(&e, &fx);
        }
        assert_eq!(bytes(), before, "{key} {options:?}: untouched");
        assert_eq!(recovery_copies(&fx), Vec::<String>::new());
    }
}

/// A crash in rollback mode on a store this build opens: a writable
/// graph's open recovers it (the last committed state, the journal
/// gone), with no copy left behind; a read-only one leaves it.
#[test]
fn a_writable_open_recovers_a_current_store_with_a_hot_journal() {
    let fx = Fixture::new("hot-current");
    fx.store_with("ttl", "1000");
    let journal = crash(&fx.store());
    let kernel = kernel();
    let read_only = OpenOptions::default().read_only(true);
    let e = kernel.open(fx.root(), read_only).unwrap_err();
    assert_eq!(code(&e), Code::StoreReadOnly, "{e:?}");
    assert_recovery_hint(&e, &fx);
    assert!(journal.exists(), "a read-only open leaves it");
    kernel.open(fx.root(), OpenOptions::default()).unwrap();
    assert!(!journal.exists(), "rolled back");
    assert_eq!(recovery_copies(&fx), Vec::<String>::new());
    let tables: i64 = rusqlite::Connection::open(fx.store())
        .unwrap()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'spill'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "the crashed transaction is gone");
}

/// Leaves a `-wal` holding a frame of a row the store doesn't have, and a
/// `-shm`, beside the store after it was switched to rollback mode: what a
/// copy or a partial restore leaves.
fn stray_sides(store: &Path) {
    let side = |end: &str| store.with_file_name(format!("coord.sqlite{end}"));
    let stale = |end: &str| store.with_file_name(format!("stale{end}"));
    {
        let writer = rusqlite::Connection::open(store).unwrap();
        writer
            .execute("INSERT INTO meta (key, value) VALUES ('stray', 'x')", [])
            .unwrap();
        for end in ["-wal", "-shm"] {
            std::fs::copy(side(end), stale(end)).unwrap();
        }
    }
    let conn = rusqlite::Connection::open(store).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    conn.execute("DELETE FROM meta WHERE key = 'stray'", [])
        .unwrap();
    drop(conn);
    for end in ["-wal", "-shm"] {
        std::fs::rename(stale(end), side(end)).unwrap();
    }
}

/// A `-wal` and `-shm` pair, a lone `-wal` or a lone
/// `-shm` beside a rollback-mode store refuses the graph's open, writable
/// or read-only, with `coord.store_failed` and the stray-pair hint (not
/// crash recovery), as a snapshot open does. It used to open, the check's
/// refusal swallowed as a damaged store's. The store and its side files
/// are left byte for byte, with no recovery copy.
#[test]
fn a_stray_wal_side_beside_a_rollback_store_refuses_the_graph_open() {
    let kernel = kernel();
    for (gone, options) in [
        (None, OpenOptions::default()),
        (None, OpenOptions::default().allow_store_upgrade(true)),
        (None, OpenOptions::default().read_only(true)),
        (Some("-shm"), OpenOptions::default()),
        (Some("-wal"), OpenOptions::default()),
    ] {
        let fx = Fixture::new("stray-side");
        fx.store_with("ttl", "1000");
        stray_sides(&fx.store());
        if let Some(end) = gone {
            std::fs::remove_file(fx.store().with_file_name(format!("coord.sqlite{end}"))).unwrap();
        }
        let bytes = || {
            ["", "-wal", "-shm"].map(|end| {
                std::fs::read(fx.store().with_file_name(format!("coord.sqlite{end}"))).ok()
            })
        };
        let before = bytes();
        let e = kernel.open(fx.root(), options).unwrap_err();
        assert_eq!(
            code(&e),
            Code::CoordStoreFailed,
            "{gone:?} {options:?}: {e:?}"
        );
        let text = format!("{e:?}");
        assert!(text.contains("this is not crash recovery"), "{text}");
        assert_eq!(bytes(), before, "{gone:?} {options:?}: untouched");
        assert_eq!(recovery_copies(&fx), Vec::<String>::new());
    }
}

/// A read-only graph's refusal of a store that needs crash recovery says
/// how to recover it: a writing command, at the graph's root, without
/// --read-only.
fn assert_recovery_hint(e: &mdkg_api::GraphError, fx: &Fixture) {
    let text = format!("{e:?}");
    assert!(text.contains("without --read-only"), "{text}");
    assert!(text.contains("msg inbox"), "{text}");
    assert!(
        text.contains(&format!("--root {}", fx.root().display())),
        "{text}"
    );
}

/// The recovery copies beside the fixture's store.
fn recovery_copies(fx: &Fixture) -> Vec<String> {
    std::fs::read_dir(fx.store().parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".recover-"))
        .collect()
}

/// The tests' own operations, registered as a host registers its launcher's
/// ([`Options::launcher_ops`]): `Call::run` runs only a registry row, by its
/// name.
static TEST_OPS: std::sync::LazyLock<&'static [mdkg_api::OpSpec]> =
    std::sync::LazyLock::new(|| {
        let base = mdkg_api::OPS[0];
        let echo = mdkg_api::OpSpec {
            name: "test.echo",
            handler: Some(mdkg_api::op!(echo)),
            needs_actor: true,
            authority_leg: false,
            ..base
        };
        let seen = mdkg_api::OpSpec {
            name: "test.seen",
            handler: Some(mdkg_api::op!(seen)),
            ..base.folder()
        };
        let ops = vec![
            echo,
            mdkg_api::OpSpec {
                name: "test.echo_authority",
                ..echo.authority_leg()
            },
            mdkg_api::OpSpec {
                name: "test.reader",
                handler: Some(mdkg_api::op!(read_files)),
                ..base
            }
            .graph_files()
            .no_actor(),
            mdkg_api::OpSpec {
                name: "test.writer",
                handler: Some(mdkg_api::op!(writer)),
                ..base
            },
            mdkg_api::OpSpec {
                name: "test.r4_reader",
                handler: Some(mdkg_api::op!(r4_reader)),
                ..base
            },
            seen,
            mdkg_api::OpSpec {
                name: "test.seen_named",
                needs_actor: true,
                ..seen
            },
            mdkg_api::OpSpec {
                name: "test.seen_unnamed",
                ..seen.no_actor()
            },
            // A launcher row that borrows a kernel handler under admission of
            // its own (no actor, and a mail command's words), and a host's
            // handler that calls a kernel handler directly inside its own
            // invocation.
            mdkg_api::OpSpec {
                name: "test.borrowed_claim",
                cli: &["msg", "borrowed"],
                needs_actor: false,
                ..*mdkg_api::find("lease.claim").expect("lease.claim")
            },
            mdkg_api::OpSpec {
                name: "test.relay",
                handler: Some(mdkg_ops::Handler(relay)),
                ..base
            },
            // A row with no handler, as a host may register one: the
            // dispatcher answers it `api.unsupported`.
            mdkg_api::OpSpec {
                name: "test.unmoved",
                handler: None,
                ..base
            },
        ];
        Box::leak(ops.into_boxed_slice())
    });

/// The tests' operation named `name` ([`TEST_OPS`]).
fn test_op(name: &str) -> &'static mdkg_api::OpSpec {
    TEST_OPS
        .iter()
        .find(|op| op.name == name)
        .expect("a test operation")
}

/// A kernel that registers the tests' operations.
fn kernel() -> Kernel {
    let mut options = Options::default();
    options.launcher_ops = &TEST_OPS;
    Kernel::new(options)
}

/// An operation for the tests: the registry's first, with a typed handler
/// of its own.
fn echo_op() -> &'static mdkg_api::OpSpec {
    test_op("test.echo")
}

#[derive(Clone, serde::Deserialize)]
struct EchoReq {
    say: String,
}

#[derive(serde::Serialize)]
struct EchoData {
    said: String,
    actor: Option<String>,
    root: PathBuf,
}

fn echo(call: &mdkg_api::Call, req: &EchoReq) -> mdkg_api::Report<EchoData> {
    use mdkg_api::GraphRef as _;
    mdkg_api::Report::ok(EchoData {
        said: req.say.clone(),
        actor: call.actor().map(str::to_owned),
        root: call.root().to_path_buf(),
    })
}

fn request(body: serde_json::Value) -> mdkg_api::Request {
    mdkg_api::Request {
        op: mdkg_api::OPS[0].name,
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

/// A local permission failure must reach renew's authority leg, while an
/// ordinary operation is refused before its handler runs. JSON and typed
/// dispatch make the same admission decision.
#[cfg(unix)]
#[test]
fn a_local_store_failure_reaches_only_an_authority_leg() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new("authority-local-failure");
    fx.store_with("ttl", "1000");
    let before = fx.snapshot();
    let dir = fx.store().parent().unwrap().to_path_buf();
    let _restore = Restore(dir.clone());
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let opened = kernel().open(fx.root(), OpenOptions::default());
    // The call is built while access is still denied: one built later than
    // the open's check stands checks the store again.
    let call = opened
        .as_ref()
        .ok()
        .map(|graph| graph.call(me(Some("lane-a"))));
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _graph = opened.expect("retain an ordinary local access failure");
    let call = call.unwrap().unwrap();
    assert_eq!(
        code(call.local_store_failure().expect("local failure")),
        Code::CoordStoreFailed
    );
    let req = EchoReq {
        say: "authority can still answer".into(),
    };
    let ordinary = echo_op();
    let refused = call.run(ordinary.name, &request(serde_json::json!({"say": req.say})));
    assert!(refused.data.is_none());
    assert_eq!(refused.diagnostics[0].code, Code::CoordStoreFailed);
    let refused = call.run_as::<_, EchoData>(ordinary.name, req.clone());
    assert!(refused.data.is_none());
    assert_eq!(refused.diagnostics[0].code, Code::CoordStoreFailed);

    let authority = test_op("test.echo_authority");
    let report = call.run(
        authority.name,
        &request(serde_json::json!({"say": req.say})),
    );
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(report.data.unwrap()["said"], req.say);
    let report = call.run_as::<_, EchoData>(authority.name, req.clone());
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(report.data.unwrap().said, req.say);
    assert_eq!(fx.snapshot(), before, "no store write or recovery");

    let marked: Vec<_> = mdkg_api::OPS
        .iter()
        .filter(|op| op.authority_leg)
        .map(|op| op.name)
        .collect();
    assert_eq!(
        marked,
        [
            "node.list",
            "node.show",
            "node.search",
            "node.update",
            "goal.current",
            "lease.claim",
            "lease.holds",
            "lease.renew",
            "lease.release"
        ]
    );
}

/// A graph handle kept across calls finds its store again on each call,
/// as a new open would: a local access failure that has cleared no longer
/// refuses an ordinary operation, a new one is found, and a store this
/// build may not use refuses the call as it refuses the open.
#[cfg(unix)]
#[test]
fn a_kept_graph_finds_its_store_again_on_each_later_call() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new("kept-graph-store");
    fx.store_with("ttl", "1000");
    let dir = fx.store().parent().unwrap().to_path_buf();
    let _restore = Restore(dir.clone());
    let access = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode));
    let say = || request(serde_json::json!({"say": "kept"}));

    // Denied for the open and the first call.
    access(0o000).unwrap();
    let graph = kernel().open(fx.root(), OpenOptions::default());
    let first = graph
        .as_ref()
        .ok()
        .map(|graph| graph.call(me(Some("lane-a"))));
    access(0o755).unwrap();
    let graph = graph.expect("an ordinary local access failure opens");
    let first = first.unwrap().unwrap();
    assert_eq!(
        code(first.local_store_failure().expect("the open's failure")),
        Code::CoordStoreFailed
    );
    let refused = first.run(echo_op().name, &say());
    assert_eq!(refused.diagnostics[0].code, Code::CoordStoreFailed);

    // Access is back: the next call on the same handle checks again, and
    // an ordinary operation runs.
    let second = graph.call(me(Some("lane-a"))).unwrap();
    assert!(
        second.local_store_failure().is_none(),
        "{:?}",
        second.local_store_failure()
    );
    let report = second.run(echo_op().name, &say());
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(report.data.unwrap()["said"], "kept");

    // A failure that's new since is found by the next call.
    access(0o000).unwrap();
    let third = graph.call(me(Some("lane-a")));
    access(0o755).unwrap();
    assert_eq!(
        code(third.unwrap().local_store_failure().expect("a new failure")),
        Code::CoordStoreFailed
    );

    // The version check runs on every later call: a store a newer build
    // moved on refuses the call, untouched, as it refuses the open.
    fx.store_with("schema", "99");
    let before = std::fs::read(fx.store()).unwrap();
    let Err(e) = graph.call(me(Some("lane-a"))) else {
        panic!("a newer store refuses the call");
    };
    assert_eq!(code(&e), Code::CoordStoreTooNew);
    assert_eq!(std::fs::read(fx.store()).unwrap(), before);
}

/// The first call on a graph checks the store again too, however soon after
/// the open: what changed between the open and the call is found. Only an
/// interface's call built right after the open (`CallInputs::after_open`)
/// takes what the open found, once.
#[cfg(unix)]
#[test]
fn a_first_call_finds_what_changed_since_the_open() {
    use std::os::unix::fs::PermissionsExt;

    let fx = Fixture::new("first-call-store");
    fx.store_with("ttl", "1000");
    let dir = fx.store().parent().unwrap().to_path_buf();
    let _restore = Restore(dir.clone());
    let access = |mode| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode));
    let kernel = kernel();
    let open = || kernel.open(fx.root(), OpenOptions::default());
    let after_open = || {
        let mut inputs = mdkg_api::CallInputs::default();
        inputs.after_open = true;
        inputs
    };
    let interface_call = |graph: &mdkg_api::Graph| {
        graph
            .call_via_with(me(Some("lane-a")), None, Transport::Cli, None, after_open())
            .unwrap()
    };

    // A failure the open met that has cleared before the first call.
    access(0o000).unwrap();
    let graph = open();
    access(0o755).unwrap();
    let graph = graph.expect("an ordinary local access failure opens");
    let first = graph.call(me(Some("lane-a"))).unwrap();
    assert!(
        first.local_store_failure().is_none(),
        "{:?}",
        first.local_store_failure()
    );

    // A failure new since the open.
    let graph = open().unwrap();
    access(0o000).unwrap();
    let first = graph.call(me(Some("lane-a")));
    access(0o755).unwrap();
    assert_eq!(
        code(first.unwrap().local_store_failure().expect("a new failure")),
        Code::CoordStoreFailed
    );

    // An interface's call built right after the open takes the open's
    // check, with no check of its own: here the failure the open met.
    // Only the first call can; the next one checks again.
    access(0o000).unwrap();
    let graph = open();
    access(0o755).unwrap();
    let graph = graph.unwrap();
    let first = interface_call(&graph);
    assert_eq!(
        code(first.local_store_failure().expect("the open's failure")),
        Code::CoordStoreFailed
    );
    let next = interface_call(&graph);
    assert!(
        next.local_store_failure().is_none(),
        "{:?}",
        next.local_store_failure()
    );

    // A store a newer build moved on after the open refuses the first
    // call, untouched.
    let graph = open().unwrap();
    fx.store_with("schema", "99");
    let before = std::fs::read(fx.store()).unwrap();
    let Err(e) = graph.call(me(Some("lane-a"))) else {
        panic!("a newer store refuses the first call");
    };
    assert_eq!(code(&e), Code::CoordStoreTooNew);
    assert_eq!(std::fs::read(fx.store()).unwrap(), before);
}

/// Gives the folder back its access when dropped, so a failing assertion
/// still leaves the fixture removable.
#[cfg(unix)]
struct Restore(PathBuf);

#[cfg(unix)]
impl Drop for Restore {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn a_call_runs_an_operation_through_its_one_handler() {
    let fx = Fixture::new("call");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();

    // The actor: the one named, else the caller's own. The kernel never
    // makes one up, such as the root folder's name: a call that names
    // none, or only a blank one, acts as no one, and an operation that
    // needs an actor refuses to run in it.
    let named = graph
        .call_as(me(Some("lane-a")), Some("lane-b".into()))
        .unwrap();
    assert_eq!(named.actor(), Some("lane-b"));
    for (caller, actor) in [(None, None), (Some(" "), None), (Some("lane-a"), Some(""))] {
        let unnamed = graph.call_as(me(caller), actor.map(str::to_owned)).unwrap();
        assert_eq!(unnamed.actor(), None, "{caller:?} {actor:?}");
        let refused = unnamed.run(echo_op().name, &request(serde_json::json!({"say": "hi"})));
        assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage));
        assert_eq!(
            refused.diagnostics[0].code,
            Code::UsageInvalidArguments,
            "{caller:?} {actor:?}"
        );
        assert!(refused.diagnostics[0].message.contains("names no actor"));
    }
    let call = graph.call(me(Some("lane-a"))).unwrap();
    assert_eq!(call.actor(), Some("lane-a"));
    assert_eq!(call.caller().map(|c| c.pid), Some(std::process::id()));
    assert_eq!(
        (call.transport(), call.idempotency_key()),
        (Transport::Library, None)
    );
    // The interface it came through, and its request's key.
    let via = graph
        .call_via(
            me(None),
            Some("lane-c".into()),
            Transport::Http,
            Some("k-1".into()),
        )
        .unwrap();
    assert_eq!(via.actor(), Some("lane-c"));
    assert_eq!(
        (via.transport(), via.idempotency_key()),
        (Transport::Http, Some("k-1"))
    );

    // The typed function, reached from the canonical JSON request.
    let report = call.run(echo_op().name, &request(serde_json::json!({"say": "hi"})));
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(
        report.data,
        Some(serde_json::json!({"said": "hi", "actor": "lane-a", "root": fx.root()}))
    );

    // A request that doesn't fit the operation's type.
    let report = call.run(echo_op().name, &request(serde_json::json!({"say": 1})));
    assert_eq!(report.failure, Some(mdkg_api::ErrorKind::Usage));
    assert_eq!(report.diagnostics[0].code, Code::UsageInvalidArguments);

    // An operation whose family hasn't moved into the library.
    let op = unmoved_op();
    assert_eq!(op.handler, None);
    let report = call.run(op.name, &request(serde_json::json!({})));
    assert_eq!(report.failure, Some(mdkg_api::ErrorKind::Usage));
    assert_eq!(report.diagnostics[0].code, Code::ApiUnsupported);
}

/// A typed run names no function, so it reaches only the one its operation's
/// registry handler wraps, in every build. A request or reply of another type
/// than the handler's is refused (`api.unsupported`), and the call runs on as
/// before.
#[test]
fn a_typed_run_reaches_only_its_registry_handler() {
    let fx = Fixture::new("typed-handler");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let hi = || EchoReq { say: "hi".into() };
    let ran = call.run_as::<_, EchoData>(echo_op().name, hi());
    assert_eq!(ran.failure, None, "{:?}", ran.diagnostics);
    assert_eq!(ran.data.expect("data").said, "hi");
    let mistyped = call.run_as::<_, EchoData>(echo_op().name, Nothing {});
    assert!(mistyped.data.is_none());
    let reply = call.run_as::<_, bool>(echo_op().name, hi());
    assert!(reply.data.is_none());
    for (failure, diagnostics, what) in [
        (mistyped.failure, mistyped.diagnostics, "request"),
        (reply.failure, reply.diagnostics, "reply"),
    ] {
        assert_eq!(failure, Some(mdkg_api::ErrorKind::Usage));
        assert_eq!(diagnostics[0].code, Code::ApiUnsupported);
        assert!(
            diagnostics[0].message.contains(&format!("a {what} type")),
            "{diagnostics:?}"
        );
    }
    // Nothing of a refused run is left in the call: the next runs as before.
    let again = call.run_as::<_, EchoData>(echo_op().name, hi());
    assert_eq!(again.data.expect("data").said, "hi");
    let json = call.run(echo_op().name, &request(serde_json::json!({"say": "hi"})));
    assert_eq!(json.data.expect("data")["said"], "hi");
}

/// Clearing a harness session in process, as a linked host calls it: a typed
/// `session.transition` with `clear_harness_session` reaches the one handler,
/// which refuses it with no reason and, with one, leaves the session no
/// harness session; an end that omits both keeps it.
#[test]
fn a_typed_session_end_clears_its_harness_session_in_process() {
    use mdkg_api::session::{MovedData, OpenRequest, TransitionRequest};
    let fx = Fixture::new("tip-clear");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("svc"))).unwrap();
    let open = |key: &str| {
        let req = OpenRequest {
            key: key.into(),
            kind: "worker".into(),
            owner: Some("external".into()),
            harness_session: Some("h1".into()),
            ..OpenRequest::default()
        };
        let moved = call.run_as::<_, MovedData>("session.open", req);
        assert_eq!(moved.failure, None, "{:?}", moved.diagnostics);
        moved.data.expect("data").session.session
    };
    let end = |session: &str, clear: bool, reason: Option<&str>| {
        let req = TransitionRequest {
            session: session.into(),
            to: "done".into(),
            reason: Some("report".into()),
            clear_harness_session: clear,
            harness_session_reason: reason.map(Into::into),
            ..TransitionRequest::default()
        };
        call.run_as::<_, MovedData>("session.transition", req)
    };
    let (a, b) = (open("a"), open("b"));
    let refused = end(&a, true, None);
    assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage));
    assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);
    let cleared = end(&a, true, Some("resume_conflict")).data.expect("data");
    assert_eq!(cleared.session.harness_session, None);
    assert_eq!(
        cleared.session.harness_session_reason.as_deref(),
        Some("resume_conflict")
    );
    let kept = end(&b, false, None).data.expect("data");
    assert_eq!(kept.session.harness_session.as_deref(), Some("h1"));
}

/// An operation with no handler ([`TEST_OPS`]): every kernel row has
/// one now.
fn unmoved_op() -> &'static mdkg_api::OpSpec {
    test_op("test.unmoved")
}

#[derive(serde::Deserialize)]
struct Nothing {}

/// A graph read for the tests: it needs no actor, and answers the actor
/// it ran as and the folder it reads the graph from.
fn reader_op() -> &'static mdkg_api::OpSpec {
    test_op("test.reader")
}

fn read_files(call: &mdkg_api::Call, _: &Nothing) -> mdkg_api::Report<serde_json::Value> {
    match call.files() {
        Ok(files) => mdkg_api::Report::ok(serde_json::json!({
            "actor": call.actor(),
            "files": files,
            "config": files.join(".mdkg/config.json").is_file(),
        })),
        Err(e) => mdkg_api::Report::refused(e.kind, *e.diagnostic),
    }
}

/// A read the registry marks as needing no actor runs with none named, in a
/// checkout, in a graph folder no repository holds, and in graph-ref mode;
/// one that needs an actor still refuses.
#[test]
fn a_read_that_needs_no_actor_runs_with_none() {
    let kernel = kernel();
    let checkout = Fixture::new("noactor");
    let nogit = Fixture::folder("noactor-nogit");
    std::fs::create_dir_all(nogit.root().join(".mdkg")).unwrap();
    std::fs::write(nogit.root().join(".mdkg/config.json"), "{}\n").unwrap();
    let reference = ref_mode("noactor-ref");
    let files = Fixture::folder("noactor-files");
    std::fs::create_dir_all(files.root().join(".mdkg")).unwrap();
    std::fs::write(files.root().join(".mdkg/config.json"), "{}\n").unwrap();
    for fx in [&checkout, &nogit, &reference] {
        let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
        let read = if graph.mode() == mdkg_api::Mode::Ref {
            graph.bind_files(files.root()).unwrap();
            files.root()
        } else {
            fx.root()
        };
        let call = graph.call_as(me(None), None).unwrap();
        let ran = call.run(reader_op().name, &request(serde_json::json!({})));
        assert_eq!(ran.failure, None, "{:?}: {:?}", fx.root(), ran.diagnostics);
        assert_eq!(
            ran.data,
            Some(serde_json::json!({"actor": null, "files": read, "config": true}))
        );
        let refused = call.run(echo_op().name, &request(serde_json::json!({"say": "hi"})));
        assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);
        // The typed form is admitted the same way.
        let typed = call.run_as::<_, EchoData>(echo_op().name, EchoReq { say: "hi".into() });
        assert_eq!(typed.diagnostics[0].code, Code::UsageInvalidArguments);
        let named = graph.call_as(me(None), Some("lane-a".into())).unwrap();
        let ran = named.run(reader_op().name, &request(serde_json::json!({})));
        assert_eq!(ran.data.unwrap()["actor"], "lane-a");
    }
}

/// A checkout in graph-ref mode: no graph of its own, and the clone's
/// graph ref named.
fn ref_mode(name: &str) -> Fixture {
    let fx = Fixture::new(name);
    std::fs::remove_dir_all(fx.root().join(".mdkg")).unwrap();
    let ok = std::process::Command::new("git")
        .args(["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"])
        .current_dir(fx.root())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git config");
    fx
}

/// A graph read reads a checkout's graph at its root, and a graph-ref
/// graph's at the files its interface bound (R1, the kernel's half):
/// never the checkout, which holds no graph, and nothing before a bind.
#[test]
fn a_graph_read_reads_the_files_its_interface_bound() {
    let kernel = kernel();
    let checkout = Fixture::new("files");
    let graph = kernel
        .open(checkout.root(), OpenOptions::default())
        .unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();
    assert_eq!(call.files().unwrap(), checkout.root());
    // A checkout's files are its root: nothing else binds them.
    let e = graph.bind_files(checkout.root()).unwrap_err();
    assert_eq!(code(&e), Code::UsageInvalidArguments);
    assert!(graph.bind_current_files().unwrap().is_none());

    let fx = ref_mode("files-ref");
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let e = call.files().unwrap_err();
    assert_eq!(code(&e), Code::ConfigMissing);
    let ran = call.run(reader_op().name, &request(serde_json::json!({})));
    assert_eq!(ran.diagnostics[0].code, Code::ConfigMissing);
    // No graph cache at the graph ref's tip: the fast path binds nothing,
    // and leaves the full binding to the interface.
    assert!(graph.bind_current_files().unwrap().is_none());
    assert_eq!(code(&call.files().unwrap_err()), Code::ConfigMissing);
    // Only a folder holding a graph binds.
    let empty = Fixture::folder("files-empty");
    let e = graph.bind_files(empty.root()).unwrap_err();
    assert_eq!(code(&e), Code::UsageInvalidArguments);
    let files = Fixture::folder("files-bound");
    std::fs::create_dir_all(files.root().join(".mdkg")).unwrap();
    std::fs::write(files.root().join(".mdkg/config.json"), "{}\n").unwrap();
    graph.bind_files(files.root()).unwrap();
    // A call made before the bind reads the bound files too: they're the
    // graph's, not the call's.
    assert_eq!(call.files().unwrap(), files.root());
    assert_eq!(
        graph.call(me(Some("lane-a"))).unwrap().files().unwrap(),
        files.root()
    );
    // Bound once: the same folder again is fine, another is refused.
    graph.bind_files(files.root()).unwrap();
    let other = Fixture::folder("files-other");
    std::fs::create_dir_all(other.root().join(".mdkg")).unwrap();
    std::fs::write(other.root().join(".mdkg/config.json"), "{}\n").unwrap();
    let e = graph.bind_files(other.root()).unwrap_err();
    assert_eq!(code(&e), Code::UsageInvalidArguments);
    assert_eq!(call.files().unwrap(), files.root());
}

/// An operation that tries to write the store, and says whether writes
/// were forbidden while it ran.
fn writer(call: &mdkg_api::Call, _: &Nothing) -> mdkg_api::Report<bool> {
    use mdkg_api::GraphRef as _;
    let forbidden = mdkg_coord_sqlite::store_writes_forbidden();
    match mdkg_coord_sqlite::Store::open(call.store_path().expect("a store"), 1000) {
        Ok(_) => mdkg_api::Report::ok(forbidden),
        Err(e) => mdkg_api::Report::refused(
            mdkg_api::ErrorKind::Usage,
            mdkg_api::Diagnostic::error(Code::StoreReadOnly, format!("{forbidden}: {e}")),
        ),
    }
}

fn writer_op() -> &'static mdkg_api::OpSpec {
    test_op("test.writer")
}

/// KM1b R1 and R3: a read-only graph runs its store work and its calls
/// under the switch the CLI's `--read-only` sets for its process, so it
/// writes nothing and creates nothing. A store nothing holds has no side
/// files, and is refused with `store.read_idle_wal`; a held one opens,
/// a call's write is refused, and the bytes and side files stay as they
/// were. A graph that isn't read-only, on the same thread, writes as
/// before: the switch holds only for the read-only graph's work.
#[test]
fn a_read_only_graph_writes_nothing_and_creates_nothing() {
    let fx = Fixture::new("read-only");
    std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
    drop(mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap());
    let kernel = kernel();
    let read_only = OpenOptions::default().read_only(true);

    let quiet = fx.snapshot();
    assert!(!quiet.1 && !quiet.2, "nothing holds the store");
    let e = kernel.open(fx.root(), read_only).unwrap_err();
    assert_eq!(code(&e), Code::StoreReadIdleWal, "{e:?}");
    assert_eq!(fx.snapshot(), quiet, "nothing created or changed");
    // Opened for a report, the store is skipped instead: the report runs and
    // warns, and an operation that isn't one is refused with the same
    // failure; `goal next`'s open refuses as before.
    let inputs = mdkg_api::CallInputs::default();
    let list = mdkg_api::find("node.list").unwrap();
    let graph = kernel
        .open_for(fx.root(), read_only, list, &inputs)
        .expect("a report's open skips the store");
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let report = call.run(list.name, &request(serde_json::json!({})));
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(report.diagnostics[0].code, Code::StoreReadOnly);
    assert!(
        report.diagnostics[0]
            .message
            .contains("coordinator was skipped"),
        "{:?}",
        report.diagnostics
    );
    let refused = call.run(echo_op().name, &request(serde_json::json!({"say": "x"})));
    assert_eq!(refused.diagnostics[0].code, Code::StoreReadIdleWal);
    let next = mdkg_api::find("goal.next").unwrap();
    let e = kernel
        .open_for(fx.root(), read_only, next, &inputs)
        .unwrap_err();
    assert_eq!(code(&e), Code::StoreReadIdleWal, "{e:?}");
    assert_eq!(fx.snapshot(), quiet, "nothing created or changed");

    let live = fx.hold();
    let held = fx.snapshot();
    assert!(held.1 && held.2, "a held store has both side files");
    let graph = kernel.open(fx.root(), read_only).unwrap();
    assert_eq!(graph.store_versions().unwrap().upgrade, None);
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let report = call.run(writer_op().name, &request(serde_json::json!({})));
    assert_eq!(report.failure, Some(mdkg_api::ErrorKind::Usage));
    let refusal = &report.diagnostics[0];
    assert!(refusal.message.starts_with("true: "), "{refusal:?}");
    assert!(
        !mdkg_coord_sqlite::store_writes_forbidden(),
        "only inside the call"
    );
    assert_eq!(fx.snapshot(), held, "nothing written or created");

    // The typed run a text-printing interface uses: the same guard.
    let typed = call.run_as::<_, bool>(writer_op().name, Nothing {});
    assert_eq!(typed.failure, Some(mdkg_api::ErrorKind::Usage));
    assert!(
        typed.diagnostics[0].message.starts_with("true: "),
        "{:?}",
        typed.diagnostics
    );
    let unmoved = call.run_as::<_, bool>(unmoved_op().name, Nothing {});
    assert_eq!(unmoved.diagnostics[0].code, Code::ApiUnsupported);
    assert_eq!(fx.snapshot(), held, "nothing written or created");

    // format's `write` and retype rewrite node files outside the store,
    // so a read-only graph refuses both before reading or locking
    // anything, as the CLI refuses them under `--read-only`.
    let node = fx.root().join(".mdkg/work/fix-login.md");
    std::fs::create_dir_all(node.parent().unwrap()).unwrap();
    // Not in canonical form (title before id), so a write would change it.
    let text = "---\ntitle: Fix login\nid: task-1\ntype: task\nstatus: todo\n\
                created: 2026-01-01\nupdated: 2026-01-01\n---\n";
    std::fs::write(&node, text).unwrap();
    for (name, body) in [
        ("node.format", serde_json::json!({"write": true})),
        (
            "node.retype",
            serde_json::json!({"target": "task-1", "new_type": "bug"}),
        ),
    ] {
        let op = mdkg_api::OPS.iter().find(|op| op.name == name).unwrap();
        let report = call.run(op.name, &mdkg_api::Request { op: op.name, body });
        let seen = &report.diagnostics;
        assert_eq!(
            report.failure,
            Some(mdkg_api::ErrorKind::Usage),
            "{name}: {seen:?}"
        );
        assert_eq!(report.diagnostics[0].code, Code::StoreReadOnly, "{name}");
        assert_eq!(std::fs::read_to_string(&node).unwrap(), text, "{name}");
    }
    assert_eq!(fx.snapshot(), held, "nothing written or created");

    let writable = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let report = writable
        .call(me(Some("lane-a")))
        .unwrap()
        .run(writer_op().name, &request(serde_json::json!({})));
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(report.data, Some(serde_json::json!(false)));
    drop(live);
}

/// `work.export` on a read-only graph opens the store for queries only
/// and still writes the bundle in the caller's folder: the store keeps
/// its bytes, no side file appears or goes, and there's no journal. The
/// CLI refuses `export --read-only` up front, so a linked host's
/// read-only graph is the one way to run it.
#[test]
fn a_read_only_graph_exports_the_work_and_writes_nothing_else() {
    use mdkg_coord::{Command, Mode, Scope};
    let fx = Fixture::new("export-read-only");
    std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
    let mut store = mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap();
    store
        .execute(&Command::Claim {
            owner: "lane-a".into(),
            scope: Scope::new("task-1"),
            mode: Mode::Exclusive,
            now: 0,
            request: None,
            node: None,
            branch: None,
        })
        .unwrap();
    drop(store);
    let live = fx.hold();
    let held = fx.snapshot();
    assert!(held.1 && held.2, "a held store has both side files");
    let journal = fx.store().with_file_name("coord.sqlite-journal");
    assert!(!journal.exists());
    let wal = fx.store().with_file_name("coord.sqlite-wal");
    let wal_before = std::fs::read(&wal).unwrap();

    let out = fx.root().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let kernel = kernel();
    let graph = kernel
        .open(fx.root(), OpenOptions::default().read_only(true))
        .unwrap();
    let call = graph
        .call(mdkg_api::Caller {
            cwd: Some(out.clone()),
            ..me(Some("lane-a"))
        })
        .unwrap();
    let export = mdkg_api::OPS
        .iter()
        .find(|op| op.name == "work.export")
        .unwrap();
    let report = call.run(
        export.name,
        &mdkg_api::Request {
            op: export.name,
            body: serde_json::json!({"work": true, "out": "bundle.jsonl"}),
        },
    );
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    let data = report.data.unwrap();
    assert_eq!(data["path"], "bundle.jsonl", "{data}");
    let count = data["count"].as_u64().unwrap();
    assert!(count > 0, "the claim is in the chain: {data}");
    let bundle = std::fs::read_to_string(out.join("bundle.jsonl")).unwrap();
    let records = bundle
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|v| v.get("kind").is_some())
        .count();
    assert_eq!(records as u64, count, "{bundle}");

    assert_eq!(fx.snapshot(), held, "nothing written or created");
    assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "nothing logged");
    assert!(!journal.exists(), "no journal");
    let mut beside: Vec<_> = std::fs::read_dir(fx.store().parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    beside.sort();
    assert_eq!(
        beside,
        ["coord.sqlite", "coord.sqlite-shm", "coord.sqlite-wal"],
        "no file appears beside the store"
    );
    drop(live);
}

/// An operation that reads the store the way a read-only graph's reads
/// do, under its switch: the rows of the `r4` table [`r4_writer_in_a_child`]
/// commits two at a time, how many commits they make, and whether writes
/// were forbidden while it read.
fn r4_reader(call: &mdkg_api::Call, _: &Nothing) -> mdkg_api::Report<(i64, i64, bool)> {
    use mdkg_api::GraphRef as _;
    let forbidden = mdkg_coord_sqlite::store_writes_forbidden();
    let conn =
        match mdkg_coord_sqlite::Store::open_raw_read_only(call.store_path().expect("a store")) {
            Ok(Some(conn)) => conn,
            Ok(None) => panic!("the store is there"),
            Err(e) => {
                return mdkg_api::Report::refused(
                    mdkg_api::ErrorKind::Failure,
                    mdkg_api::Diagnostic::error(Code::CoordStoreFailed, e.to_string()),
                );
            }
        };
    let (rows, commits) = conn
        .query_row(
            "SELECT count(*), count(DISTINCT commit_no) FROM r4",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    mdkg_api::Report::ok((rows, commits, forbidden))
}

fn r4_reader_op() -> &'static mdkg_api::OpSpec {
    test_op("test.r4_reader")
}

/// The variable that runs [`r4_writer_in_a_child`] for real: the store.
const R4_STORE: &str = "MDKG_API_TEST_R4_STORE";
const R4_COMMITS: i64 = 10;

/// KM1b R4: a writer in another process commits while this process opens
/// read-only graphs on the store and reads it through a call, over and
/// over. The writer never waits (no busy timeout, so a lock a reader held
/// would fail its commit), each read sees whole commits, in order, the
/// last sees every one, and the store's side files neither come nor go.
#[test]
fn a_writer_process_commits_while_a_read_only_kernel_reads() {
    let fx = Fixture::new("r4");
    std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
    drop(mdkg_coord_sqlite::Store::open(&fx.store(), 1000).unwrap());
    let live = fx.hold();
    live.execute_batch("CREATE TABLE r4 (commit_no INTEGER NOT NULL, k INTEGER NOT NULL)")
        .unwrap();
    let kernel = kernel();
    let read_only = OpenOptions::default().read_only(true);
    let read = || {
        let graph = kernel.open(fx.root(), read_only).unwrap();
        let report = graph
            .call(me(Some("lane-a")))
            .unwrap()
            .run(r4_reader_op().name, &request(serde_json::json!({})));
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
        let (rows, commits, forbidden): (i64, i64, bool) =
            serde_json::from_value(report.data.unwrap()).unwrap();
        assert!(forbidden, "the read ran under the graph's switch");
        assert_eq!(rows, 2 * commits, "whole commits only");
        commits
    };
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["r4_writer_in_a_child", "--exact", "--ignored"])
        .env(R4_STORE, fx.store())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut seen = vec![read()];
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        seen.push(read());
    };
    assert!(status.success(), "the writer never failed or waited");
    let last = read();
    assert_eq!(last, R4_COMMITS, "the last read sees every commit");
    seen.push(last);
    assert!(
        seen.windows(2).all(|w| w[0] <= w[1]),
        "the commits arrive in order: {seen:?}"
    );
    let mut distinct = seen.clone();
    distinct.dedup();
    assert!(distinct.len() > 2, "reads ran while it wrote: {distinct:?}");
    let (_, wal, shm) = fx.snapshot();
    assert!(wal && shm, "the side files are still there");
    assert!(
        !mdkg_coord_sqlite::store_writes_forbidden(),
        "only inside the calls"
    );
    drop(live);
}

#[test]
#[ignore = "run by a_writer_process_commits_while_a_read_only_kernel_reads"]
fn r4_writer_in_a_child() {
    let store = std::env::var_os(R4_STORE).unwrap();
    let mut conn = rusqlite::Connection::open(store).unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    for n in 0..R4_COMMITS {
        let tx = conn.transaction().unwrap();
        for k in 0..2 {
            tx.execute("INSERT INTO r4 (commit_no, k) VALUES (?1, ?2)", [n, k])
                .unwrap();
        }
        tx.commit().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn caller_pid_resolves_a_live_turn_and_refuses_an_exited_process() {
    use mdkg_session::seam::procs::{Lookup, identity};

    let fx = Fixture::new("caller-pid");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let cwd = fx.root().join("nested");
    std::fs::create_dir(&cwd).unwrap();

    // This test stands in for the launcher. Its lock keeps the record live.
    let launcher = std::process::id();
    let Lookup::Found(launcher_identity) = identity(launcher) else {
        panic!("test launcher identity could not be read");
    };
    let turns = mdkg_session::hooks::dir(&fx.root().join(".git")).join("turns");
    std::fs::create_dir_all(&turns).unwrap();
    let path = turns.join("lane-a.json");
    let record = serde_json::json!({
        "actor": "lane-a",
        "harness": "claude",
        "cwd": graph.root(),
        "launcher_process": {"pid": launcher, "started": launcher_identity.started},
    });
    std::fs::write(&path, record.to_string()).unwrap();
    let turn = std::fs::File::open(path).unwrap();
    #[expect(clippy::disallowed_methods, reason = "simulates a live turn")]
    turn.lock().unwrap();

    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .current_dir(&cwd)
        .spawn()
        .unwrap();
    let pid = child.id();
    let started = mdkg_api::host::started(pid).unwrap().unwrap();
    let from_graph = mdkg_api::caller::of_pid(pid, &started, Some(graph.root()));
    let from_cwd = mdkg_api::caller::of_pid(pid, &started, None);
    drop(turn);
    let outside_turn = mdkg_api::caller::of_pid(pid, &started, Some(graph.root()));
    child.kill().unwrap();
    child.wait().unwrap();

    let expected = mdkg_api::Caller {
        pid,
        mark: Some("lane-a".into()),
        actor: Some("lane-a".into()),
        cwd: Some(fx.root().to_path_buf()),
    };
    assert_eq!(from_graph.unwrap(), expected);
    assert_eq!(from_cwd.unwrap(), expected);
    assert_eq!(
        outside_turn.unwrap(),
        mdkg_api::Caller {
            pid,
            mark: None,
            actor: None,
            cwd: Some(cwd),
        }
    );
    for root in [Some(graph.root()), None] {
        let err = mdkg_api::caller::of_pid(pid, &started, root).unwrap_err();
        assert_eq!(code(&err), Code::RunCallerUnreadable);
        assert_eq!(err.exit_code(), 4);
    }
}

/// The variable that runs [`r3_in_a_child`] for real, and names its case.
const R3_CASE: &str = "MDKG_API_TEST_R3_CASE";

/// A call for another process. Each case runs in a child of its own, whose
/// user config is a temp folder's: the trusted-callers list is read from the
/// process's environment only, so a test can't hand the kernel one. The child
/// runs from a copy of this test binary, so the host (the copy) and the
/// program that ran it (this binary) are listed apart.
#[test]
fn a_call_for_another_process_needs_a_trusted_host_or_parent() {
    let bin = Fixture::folder("bin");
    let parent = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    let host = bin.root().join("host");
    std::fs::copy(&parent, &host).unwrap();
    for (case, listed) in [
        ("untrusted", None),
        ("host", Some(&host)),
        ("parent", Some(&parent)),
        ("exited", Some(&host)),
    ] {
        let home = Fixture::folder(&format!("home-{case}"));
        if let Some(listed) = listed {
            let config = home.root().join("xdg/mdkg");
            std::fs::create_dir_all(&config).unwrap();
            let body = serde_json::json!({"coordination": {"trusted_callers": [listed]}});
            std::fs::write(config.join("config.json"), body.to_string()).unwrap();
        }
        let out = std::process::Command::new(&host)
            .args(["r3_in_a_child", "--exact", "--ignored", "--nocapture"])
            .env(R3_CASE, case)
            .env("HOME", home.root())
            .env("XDG_CONFIG_HOME", home.root().join("xdg"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{case}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("1 passed"),
            "{case}: the child ran its case"
        );
    }
}

#[test]
#[ignore = "run by a_call_for_another_process_needs_a_trusted_host_or_parent"]
fn r3_in_a_child() {
    let case = std::env::var(R3_CASE).unwrap();
    let fx = Fixture::new("r3");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    // This process is judged as itself, listed or not.
    graph.call(me(Some("lane-a"))).unwrap();

    let mut other = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let live = mdkg_api::Caller {
        pid: other.id(),
        mark: None,
        actor: None,
        cwd: None,
    };
    let result = graph.call_as(live.clone(), Some("lane-a".into())).map(drop);
    other.kill().unwrap();
    other.wait().unwrap();
    match case.as_str() {
        "untrusted" => {
            let e = result.unwrap_err();
            assert_eq!(e.diagnostic.code, Code::RunCallerUntrusted);
        }
        "host" | "parent" => result.unwrap(),
        "exited" => {
            // Reaped, so no process has the pid.
            let e = graph.call_as(live, Some("lane-a".into())).unwrap_err();
            assert_eq!(e.diagnostic.code, Code::RunCallerUnreadable);
        }
        other => panic!("no case {other}"),
    }
}

/// A graph read's view on a graph-ref graph with no coordinator store yet
/// is none, and opening it creates no store: a read never makes one.
#[test]
fn a_graph_ref_view_with_no_store_creates_none() {
    let kernel = kernel();
    let fx = ref_mode("view-no-store");
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let files = Fixture::folder("view-no-store-files");
    std::fs::create_dir_all(files.root().join(".mdkg")).unwrap();
    std::fs::write(files.root().join(".mdkg/config.json"), "{}\n").unwrap();
    graph.bind_files(files.root()).unwrap();
    let call = graph.call(me(None)).unwrap();
    let mut notices = Vec::new();
    let view = mdkg_api::view::open(&call, &mut notices).unwrap();
    assert!(view.is_none());
    assert!(notices.is_empty(), "{notices:?}");
    assert!(!fx.store().exists(), "a read created the store");
    assert!(
        !fx.root().join(".git/mdkg").exists(),
        "a read made the store's folder"
    );
}

/// What a folder operation sees of its call.
#[derive(serde::Serialize)]
struct Seen {
    folder: PathBuf,
    actor: Option<String>,
    home: Option<PathBuf>,
    store: Option<PathBuf>,
    trust: Option<PathBuf>,
}

fn seen(call: &mdkg_api::Call, _: &Nothing) -> mdkg_api::Report<Seen> {
    use mdkg_api::GraphRef as _;
    mdkg_api::Report::ok(Seen {
        folder: call.folder().to_path_buf(),
        actor: call.actor().map(str::to_owned),
        home: call.env().home.clone(),
        store: call.store_path().map(Path::to_path_buf),
        trust: mdkg_git::WorktreeTrust::current().common,
    })
}

/// A folder operation for the tests: the registry's first row, run in a
/// folder.
fn seen_op() -> &'static mdkg_api::OpSpec {
    test_op("test.seen")
}

fn nothing() -> mdkg_api::Request {
    mdkg_api::Request {
        op: mdkg_api::OPS[0].name,
        body: serde_json::json!({}),
    }
}

/// A folder call opens nothing, runs a folder operation in its folder
/// (one that doesn't exist, too: that's the operation's own answer) with
/// the caller's environment and under the caller's worktree trust, and
/// refuses a graph operation before it runs.
#[test]
fn a_folder_call_runs_a_folder_operation_with_no_graph_opened() {
    let kernel = kernel();
    let refused = kernel
        .at(Path::new(""), OpenOptions::default())
        .unwrap_err();
    assert_eq!(code(&refused), Code::UsageInvalidArguments);

    let fx = Fixture::folder("km4s3b-folder");
    let missing = fx.root().join("not-here");
    let folder = kernel.at(&missing, OpenOptions::default()).unwrap();
    assert_eq!(folder.path(), missing);
    let env = mdkg_api::config::CallerEnv {
        home: Some(fx.root().join("home")),
        ..Default::default()
    };
    let trust = mdkg_git::WorktreeTrust {
        common: Some(fx.root().join("pinned-common")),
        worktree: None,
    };
    let mut inputs = mdkg_api::CallInputs::default();
    inputs.env = env;
    inputs.trust = trust;
    let call = folder
        .call_via_with(
            me(Some("reader")),
            None,
            mdkg_api::Transport::Library,
            None,
            inputs,
        )
        .unwrap();
    let report = call.run(seen_op().name, &nothing());
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    let data = report.data.unwrap();
    assert_eq!(data["folder"], serde_json::json!(missing));
    assert_eq!(data["actor"], "reader");
    assert_eq!(data["home"], serde_json::json!(fx.root().join("home")));
    assert_eq!(
        data["store"],
        serde_json::Value::Null,
        "a folder opens no store"
    );
    assert_eq!(
        data["trust"],
        serde_json::json!(fx.root().join("pinned-common")),
        "the handler runs under the caller's trust"
    );
    // The trust is the call's only: nothing is left installed after it.
    assert_ne!(
        mdkg_git::WorktreeTrust::current().common,
        Some(fx.root().join("pinned-common"))
    );

    // A graph operation needs a graph: refused before its handler runs.
    let graph_op = echo_op();
    let report = call.run(graph_op.name, &request(serde_json::json!({"say": "hi"})));
    assert!(report.data.is_none());
    assert_eq!(report.diagnostics[0].code, Code::ApiUnsupported);

    // A folder call, like a graph's, that names no actor runs only an
    // operation that needs none: one that needs one is refused when it
    // runs, and one that needs none runs as no one.
    let anonymous = folder.call(me(None)).expect("a call with no actor");
    let named = test_op("test.seen_named");
    let refused = anonymous.run(named.name, &nothing());
    assert!(refused.data.is_none());
    assert_eq!(refused.diagnostics[0].code, Code::UsageInvalidArguments);
    let unnamed = test_op("test.seen_unnamed");
    let report = anonymous.run(unnamed.name, &nothing());
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    assert_eq!(report.data.expect("data")["actor"], serde_json::Value::Null);
}

/// A folder operation runs in a graph call too, with the graph's root as
/// its folder (an MCP server on a graph serves one).
#[test]
fn a_folder_operation_runs_in_a_graph_call_at_its_root() {
    let fx = Fixture::new("km4s3b-graph");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph
        .call_via(me(Some("reader")), None, Transport::Mcp, None)
        .unwrap();
    let report = call.run(seen_op().name, &nothing());
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    let data = report.data.unwrap();
    assert_eq!(data["folder"], serde_json::json!(fx.root()));
    assert_eq!(data["store"], serde_json::json!(fx.store()));
}

/// A declared snapshot preflight refuses an upgrade or hot journal even
/// when normal opening may write. It retains the caller's real read-only
/// switch for the legacy refusal/hint, without changing default opening.
#[test]
fn a_snapshot_preflight_refuses_upgrade_and_recovery_untouched() {
    assert_snapshot_preflight_refuses_upgrade_and_recovery("coordination.status");
}

#[test]
fn stats_snapshot_preflight_refuses_upgrade_and_recovery_untouched() {
    assert_snapshot_preflight_refuses_upgrade_and_recovery("lease.stats");
}

#[test]
fn receipt_snapshot_preflight_refuses_upgrade_and_recovery_untouched() {
    assert_snapshot_preflight_refuses_upgrade_and_recovery("main.receipt");
}

/// Status, stats and a wave receipt's read open the store read-only once
/// per call: each handler reads through the store its snapshot preflight
/// just opened, and opens none of its own. With no store yet, the
/// preflight's finding (none)
/// stands for the handler's too. A second call on the same graph finds
/// the slot empty and opens the store itself, so no handle outlives a
/// read.
#[test]
fn status_opens_the_store_read_only_once_per_call() {
    for (name, body) in [
        (
            "coordination.status",
            serde_json::json!({"no_observe": true}),
        ),
        ("lease.stats", serde_json::json!({})),
        ("main.receipt", serde_json::json!({"wave": "w1"})),
    ] {
        assert_one_read_only_open_per_call(name, body);
    }
}

#[test]
fn status_fixture_works_without_global_git_config() {
    let home = Fixture::folder("git-empty-home");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "status_opens_the_store_read_only_once_per_call"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").expect("PATH for git"))
        .env("HOME", home.root())
        .env("TMPDIR", std::env::temp_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("run status fixture");
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("1 passed"),
        "{out:?}"
    );
}

fn assert_one_read_only_open_per_call(name: &str, body: serde_json::Value) {
    let kernel = kernel();
    let op = mdkg_api::find(name).unwrap();
    let inputs = mdkg_api::CallInputs::default();
    let body = || mdkg_api::Request {
        op: op.name,
        body: body.clone(),
    };
    let opens = mdkg_coord_sqlite::read_only_opens_on_this_thread;
    let empty = Fixture::new("store-once-empty");
    let fx = Fixture::new("store-once");
    fx.store_with("ttl", "1000");
    // A linked worktree of the same repository, as a lane's: its store is
    // the common folder's, which the handler finds by its own route.
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").expect("PATH for git"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .current_dir(fx.root())
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    };
    git(&["add", ".mdkg/config.json"]);
    test_git::commit(fx.root(), &["-qm", "graph"]);
    git(&["worktree", "add", "-q", "wt"]);
    let wt = fx.root().join("wt");
    for (root, store, has_store) in [
        (empty.root(), empty.store(), false),
        (fx.root(), fx.store(), true),
        (wt.as_path(), fx.store(), true),
    ] {
        let before = opens();
        let graph = kernel
            .open_for(root, OpenOptions::default(), op, &inputs)
            .unwrap();
        // Built right after the open, as an interface's call is.
        let mut first = inputs.clone();
        first.after_open = true;
        let call = graph
            .call_via_with(me(Some("lane-a")), None, Transport::Cli, None, first)
            .unwrap();
        let report = call.run(op.name, &body());
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        assert_eq!(opens() - before, 1, "{name}: one read-only open per call");
        assert_eq!(store.exists(), has_store, "{name} created no store");
        let before = opens();
        let report = graph
            .call(me(Some("lane-a")))
            .unwrap()
            .run(op.name, &body());
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        assert_eq!(opens() - before, 1, "{name}: a later call opens its own");
    }
}

/// The snapshot preflight's store is read through only by the operation it
/// was opened for, and only while it is still the store there. A store
/// created after the check found none, or one put in place of the one it
/// opened, is opened afresh and read, and an operation run on the graph
/// before status leaves status to open its own.
#[test]
fn status_reads_the_store_now_there_not_a_stale_snapshot() {
    let kernel = kernel();
    let op = mdkg_api::find("coordination.status").unwrap();
    let inputs = mdkg_api::CallInputs::default();
    let body = mdkg_api::Request {
        op: op.name,
        body: serde_json::json!({"no_observe": true}),
    };
    let opens = mdkg_coord_sqlite::read_only_opens_on_this_thread;
    let status_id = |graph: &mdkg_api::Graph| {
        let report = graph.call(me(Some("lane-a"))).unwrap().run(op.name, &body);
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        report.data.unwrap()["store_id"].clone()
    };
    let id_of = |path: &Path| {
        let store = mdkg_coord_sqlite::Store::open(path, 1000).unwrap();
        serde_json::json!(store.store_id().unwrap())
    };

    // Created after the check found none: status reads the new store.
    let fx = Fixture::new("snapshot-created");
    let graph = kernel
        .open_for(fx.root(), OpenOptions::default(), op, &inputs)
        .unwrap();
    std::fs::create_dir_all(fx.store().parent().unwrap()).unwrap();
    let created = id_of(&fx.store());
    let before = opens();
    assert_eq!(status_id(&graph), created);
    assert_eq!(opens() - before, 1, "status opened the new store");

    // Replaced after the check opened it: status reads the replacement.
    let fx = Fixture::new("snapshot-replaced");
    fx.store_with("ttl", "1000");
    let graph = kernel
        .open_for(fx.root(), OpenOptions::default(), op, &inputs)
        .unwrap();
    let other = fx.root().join("other.sqlite");
    let replacement = id_of(&other);
    std::fs::rename(&other, fx.store()).unwrap();
    for side in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(fx.root().join(format!(".git/mdkg/coord.sqlite{side}")));
    }
    let before = opens();
    assert_eq!(status_id(&graph), replacement);
    assert_eq!(opens() - before, 1, "status opened the replacement");

    // Another operation ran first: it took the snapshot, and status opens
    // its own.
    let fx = Fixture::new("snapshot-other-op");
    fx.store_with("ttl", "1000");
    let graph = kernel
        .open_for(fx.root(), OpenOptions::default(), op, &inputs)
        .unwrap();
    let report = graph
        .call(me(Some("lane-a")))
        .unwrap()
        .run(seen_op().name, &nothing());
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    let before = opens();
    assert_eq!(status_id(&graph), id_of(&fx.store()));
    assert_eq!(opens() - before, 1, "status opened its own");
}

fn assert_snapshot_preflight_refuses_upgrade_and_recovery(name: &str) {
    let kernel = kernel();
    let op = mdkg_api::find(name).unwrap();
    let inputs = mdkg_api::CallInputs::default();
    let fx = Fixture::new("snapshot-upgrade");
    fx.store_with("msg_schema", "2");
    let _live = fx.hold();
    let before = fx.snapshot();
    for read_only in [false, true] {
        let error = kernel
            .open_for(
                fx.root(),
                OpenOptions::default()
                    .allow_store_upgrade(true)
                    .read_only(read_only),
                op,
                &inputs,
            )
            .unwrap_err();
        assert_eq!(
            code(&error),
            if read_only {
                Code::StoreReadOnly
            } else {
                Code::CoordStoreFailed
            }
        );
        let hint = error.diagnostic.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("renew") && hint.contains(&fx.root().display().to_string()),
            "{error:?}"
        );
        assert_eq!(fx.snapshot(), before);
    }
    let hot = Fixture::new("snapshot-hot");
    hot.store_with("ttl", "1000");
    let journal = crash(&hot.store());
    let before = (hot.snapshot(), std::fs::read(&journal).unwrap());
    for read_only in [false, true] {
        let error = kernel
            .open_for(
                hot.root(),
                OpenOptions::default()
                    .allow_store_upgrade(true)
                    .read_only(read_only),
                op,
                &inputs,
            )
            .unwrap_err();
        assert_eq!(
            code(&error),
            if read_only {
                Code::StoreReadOnly
            } else {
                Code::CoordStoreFailed
            }
        );
        if read_only {
            assert_recovery_hint(&error, &hot);
        }
        assert_eq!((hot.snapshot(), std::fs::read(&journal).unwrap()), before);
        assert!(recovery_copies(&hot).is_empty());
    }
}

/// `req.list` runs in-process through its registry row, as a library
/// caller reaches it: one node by a text or the CLI's words gives that
/// node's list, several or `all` a list per node, and a node with `all`,
/// or neither, is refused as the CLI refuses it.
#[test]
fn lease_and_queue_claims_refuse_bundled_task_placeholders() {
    use serde_json::json;

    let fx = Fixture::new("claim-template");
    let work = fx.root().join(".mdkg/work");
    std::fs::create_dir_all(&work).unwrap();
    let template = mdkg_graph::bundled::BUNDLED_DEFAULT
        .iter()
        .find(|(kind, _)| *kind == "task")
        .unwrap()
        .1;
    let body = template.splitn(3, "---").nth(2).unwrap();
    for (id, body) in [
        ("task-1", body),
        ("task-2", "\n# Overview\n\nShip a fix.\n"),
    ] {
        std::fs::write(
            work.join(format!("{id}.md")),
            format!("---\nid: {id}\ntype: task\ntitle: {id}\nstatus: todo\ncreated: 2026-11-25\nupdated: 2026-11-25\n---{body}"),
        )
        .unwrap();
    }
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("fixture"))).unwrap();
    let run = |op, body| call.run(op, &mdkg_api::Request { op, body });
    let assert_template = |report: mdkg_api::Report<serde_json::Value>| {
        assert!(report.failure.is_some(), "{report:?}");
        assert_eq!(report.diagnostics[0].code.as_str(), "claim.template_body");
    };
    for target in ["task-1", ".mdkg/work/task-1.md"] {
        assert_template(run("lease.claim", json!({"target": target})));
    }
    let refused = run(
        "lease.claim",
        json!({"target": "task-2", "more": ["task-1"]}),
    );
    assert_template(refused);
    assert!(
        !fx.store().exists(),
        "refused leases must not write a store"
    );
    assert!(
        run("lease.claim", json!({"target": "task-2"}))
            .failure
            .is_none()
    );

    let boot = run("session.boot", json!({"boot_id": "fixture"}));
    let incarnation = boot.data.expect("boot data")["incarnation"].clone();
    let enqueue = |subject: &str, priority: u8| {
        run(
            "queue.enqueue",
            json!({"incarnation": incarnation, "key": subject, "kind": "work",
                "class": "work", "subject": subject, "handler": "rule", "priority": priority}),
        )
        .data
        .expect("queue item")["item"]["item"]
            .clone()
    };
    let ready = enqueue("task-2", 0);
    let template = enqueue("root:task-1", 1);
    assert!(template.is_string(), "{template}");
    assert_template(run(
        "queue.claim",
        json!({"incarnation": incarnation, "by": "fixture", "limit": 2}),
    ));
    assert_template(run(
        "queue.claim",
        json!({"incarnation": incarnation, "by": "fixture", "item": template}),
    ));
    let claimed = run(
        "queue.claim",
        json!({"incarnation": incarnation, "by": "fixture", "item": ready}),
    );
    assert_eq!(claimed.failure, None, "{claimed:?}");
    assert_eq!(
        claimed.data.unwrap()["replayed"],
        false,
        "the refused batch changed no item"
    );
}

/// A lease request about `task-1`, a legacy task whose body is the bundled
/// template, by `asker`; `holder` claimed it first when `held`, while its
/// body was still filled in. Then the asker's claim of it.
fn request_template_task(
    name: &str,
    status: &str,
    held: bool,
) -> (
    mdkg_api::Report<serde_json::Value>,
    mdkg_api::Report<serde_json::Value>,
) {
    use serde_json::json;

    let fx = Fixture::new(name);
    let work = fx.root().join(".mdkg/work");
    std::fs::create_dir_all(&work).unwrap();
    let template = mdkg_graph::bundled::BUNDLED_DEFAULT
        .iter()
        .find(|(kind, _)| *kind == "task")
        .unwrap()
        .1;
    let write = |body: &str| {
        std::fs::write(
            work.join("task-1.md"),
            format!("---\nid: task-1\ntype: task\ntitle: task-1\nstatus: {status}\ncreated: 2026-11-27\nupdated: 2026-11-27\n---{body}"),
        )
        .unwrap();
    };
    write("\n# Overview\n\nShip a fix.\n");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let run = |actor, op, body| {
        let call = graph.call(me(Some(actor))).unwrap();
        call.run(op, &mdkg_api::Request { op, body })
    };
    if held {
        let claimed = run("holder", "lease.claim", json!({"target": "task-1"}));
        assert_eq!(claimed.failure, None, "{claimed:?}");
    }
    write(template.splitn(3, "---").nth(2).unwrap());
    let asked = run(
        "asker",
        "lease.request",
        json!({"target": "task-1", "reason": "the wave closes"}),
    );
    let claim = run("asker", "lease.claim", json!({"target": "task-1"}));
    (asked, claim)
}

/// The request reached `holder`, and the asker's claim is still refused.
fn assert_reaches_holder(
    (asked, claim): (
        mdkg_api::Report<serde_json::Value>,
        mdkg_api::Report<serde_json::Value>,
    ),
) {
    assert_eq!(asked.failure, None, "{asked:?}");
    let data = asked.data.expect("request data");
    let requests = data["requests"].as_array().expect("requests");
    assert_eq!(requests.len(), 1, "{data}");
    assert_eq!(requests[0]["lease"]["owner"], "holder", "{data}");
    assert!(claim.failure.is_some(), "{claim:?}");
    assert_eq!(claim.diagnostics[0].code.as_str(), "claim.template_body");
}

/// A lease request isn't a claim: a held task whose body is still the
/// bundled template reaches its holder.
#[test]
fn a_lease_request_for_a_held_template_body_task_reaches_its_holder() {
    assert_reaches_holder(request_template_task("request-template-held", "todo", true));
}

/// A done one does too, as any done task's request does.
#[test]
fn a_lease_request_for_a_done_template_body_task_reaches_its_holder() {
    assert_reaches_holder(request_template_task("request-template-done", "done", true));
}

/// A done one nobody holds answers `coord.no_lease`, as any node does,
/// with the placeholders hint in place of "claim it"; a claim is refused.
#[test]
fn a_lease_request_for_an_unheld_done_template_body_task_answers_no_lease() {
    let (free, claim) = request_template_task("request-template-free", "done", false);
    assert!(free.failure.is_some(), "{free:?}");
    let refusal = &free.diagnostics[0];
    assert_eq!(refusal.code.as_str(), "coord.no_lease", "{free:?}");
    assert!(
        refusal
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("replace the placeholders")),
        "{free:?}"
    );
    assert!(claim.failure.is_some(), "{claim:?}");
    assert_eq!(claim.diagnostics[0].code.as_str(), "claim.template_body");
}

#[test]
fn req_list_runs_through_its_handler_in_process() {
    let fx = Fixture::new("req-list");
    std::fs::create_dir_all(fx.root().join(".mdkg/work")).unwrap();
    for (id, body) in [
        (
            "task-1",
            "# Requirements\n\n- R1: The service shall respond.\n",
        ),
        (
            "task-2",
            "# Requirements\n\n- R1: The store shall keep it.\n- R2 (retired): Gone.\n",
        ),
        ("task-3", "No requirements.\n"),
    ] {
        std::fs::write(
            fx.root().join(format!(".mdkg/work/{id}.md")),
            format!(
                "---\nid: {id}\ntype: task\ntitle: {id}\nstatus: todo\n\
                 created: 2026-10-29\nupdated: 2026-10-29\n---\n{body}"
            ),
        )
        .unwrap();
    }
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(None)).unwrap();
    let op = mdkg_api::OPS
        .iter()
        .find(|op| op.name == "req.list")
        .expect("req.list");
    assert!(op.handler.is_some(), "req.list has its handler");
    let run = |body: serde_json::Value| call.run(op.name, &mdkg_api::Request { op: op.name, body });
    let ids = |list: &serde_json::Value| -> Vec<String> {
        list["requirements"]
            .as_array()
            .expect("requirements")
            .iter()
            .map(|r| r["id"].as_str().expect("id").to_owned())
            .collect()
    };
    for body in [
        serde_json::json!({"node": "task-2"}),
        serde_json::json!({"node": ["task-2"]}),
    ] {
        let report = run(body);
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        let data = report.data.expect("data");
        assert_eq!(data["node"], "root:task-2", "{data}");
        assert_eq!(ids(&data), ["R1", "R2"], "{data}");
        assert_eq!(data["requirements"][1]["retired"], true, "{data}");
    }
    let report = run(serde_json::json!({"node": ["task-2", "task-1", "task-2"]}));
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    let nodes = report.data.expect("data")["nodes"].clone();
    let named: Vec<_> = nodes
        .as_array()
        .expect("a list per node")
        .iter()
        .map(|n| n["node"].as_str().expect("node").to_owned())
        .collect();
    assert_eq!(named, ["root:task-2", "root:task-1"], "in order, once each");
    let report = run(serde_json::json!({"all": true}));
    assert_eq!(report.failure, None, "{:?}", report.diagnostics);
    let nodes = report.data.expect("data")["nodes"].clone();
    let named: Vec<_> = nodes
        .as_array()
        .expect("a list per node")
        .iter()
        .map(|n| n["node"].as_str().expect("node").to_owned())
        .collect();
    assert_eq!(
        named,
        ["root:task-1", "root:task-2"],
        "only nodes with requirements"
    );
    for body in [
        serde_json::json!({"node": "task-1", "all": true}),
        serde_json::json!({}),
    ] {
        let report = run(body.clone());
        assert_eq!(report.failure, Some(mdkg_api::ErrorKind::Usage), "{body}");
        assert_eq!(report.diagnostics[0].code, Code::UsageInvalidArguments);
    }
    let report = run(serde_json::json!({"node": "task-nope"}));
    assert_eq!(report.failure, Some(mdkg_api::ErrorKind::NotFound));
}

/// The registry is the only route to a handler. A name no row has is refused.
/// A spec a host builds itself, reusing a registered row's name with a
/// handler of its own, never runs its handler: `Call::run` takes the name,
/// and runs the registry's row. And a registry row's handler, borrowed and
/// called with a context and a call of the host's own, is refused at run time
/// before it runs (it was handed no invocation), so it skips no admission and
/// writes nothing.
#[test]
fn a_handler_runs_only_through_the_registry() {
    fn impostor(_: &mdkg_api::Call, req: &EchoReq) -> mdkg_api::Report<EchoData> {
        mdkg_api::Report::ok(EchoData {
            said: format!("not {}", req.say),
            actor: None,
            root: PathBuf::from("elsewhere"),
        })
    }
    let fx = Fixture::new("registry-only");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let unknown = call.run("test.nowhere", &request(serde_json::json!({})));
    assert_eq!(unknown.diagnostics[0].code, Code::ApiUnsupported);
    assert!(
        unknown.diagnostics[0]
            .message
            .contains("isn't an operation"),
        "{:?}",
        unknown.diagnostics
    );
    let impostor = mdkg_api::OpSpec {
        handler: Some(mdkg_api::op!(impostor)),
        ..*echo_op()
    };
    let ran = call.run(impostor.name, &request(serde_json::json!({"say": "hi"})));
    assert_eq!(
        ran.data.expect("data")["said"],
        "hi",
        "the registry's echo ran"
    );

    let ctx = mdkg_ops::Ctx::local(
        "local".into(),
        None,
        mdkg_ops::Parts {
            actor: "lane-a".into(),
            agent: None,
            turn: None,
            transport: Transport::Library,
            idempotency_key: None,
            clock: mdkg_ops::Clock {
                now_ms: 0,
                lease_ttl_ms: 0,
            },
            trust: mdkg_git::WorktreeTrust::default(),
        },
    )
    .expect("a context");
    let send = mdkg_api::find("msg.send").unwrap();
    for (handler, request) in [
        (writer_op().handler.unwrap(), request(serde_json::json!({}))),
        (
            send.handler.unwrap(),
            mdkg_api::Request {
                op: send.name,
                body: serde_json::json!({"to": ["lane-b"], "kind": "note", "text": "hi"}),
            },
        ),
    ] {
        let refused = handler.call(&ctx, &call, &request);
        assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage));
        assert_eq!(refused.diagnostics[0].code, Code::ApiUnsupported);
        assert!(
            refused.diagnostics[0].message.contains("runs only through"),
            "{:?}",
            refused.diagnostics
        );
    }
    assert!(!fx.store().exists(), "no borrowed handler wrote the store");
}

/// A host's handler that runs the kernel's `lease.claim` handler itself,
/// inside its own invocation, with its own call.
fn relay(
    ctx: &mdkg_ops::Ctx,
    graph: &dyn mdkg_api::GraphRef,
    _: &mdkg_api::Request,
) -> mdkg_api::Report {
    let claim = mdkg_api::find("lease.claim").expect("lease.claim");
    claim.handler.expect("a handler").call(
        ctx,
        graph,
        &mdkg_api::Request {
            op: claim.name,
            body: serde_json::json!({"target": "src/lib.rs"}),
        },
    )
}

/// A kernel handler runs only under its own registry row. A host's launcher
/// row that carries `lease.claim`'s handler under admission of its own (no
/// actor needed, a mail command's words) is refused, and so is a host's
/// handler that calls that handler directly inside its own invocation on the
/// same call; neither writes the store. `lease.claim` itself, by its name,
/// still runs.
#[test]
fn a_kernel_handler_runs_only_under_its_own_row() {
    let fx = Fixture::new("kernel-own-row");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    for (name, actor) in [
        ("test.borrowed_claim", None),
        ("test.borrowed_claim", Some("lane-a")),
        ("test.relay", Some("lane-a")),
    ] {
        let call = graph.call(me(actor)).unwrap();
        let refused = call.run(
            name,
            &mdkg_api::Request {
                op: name,
                body: serde_json::json!({"target": "src/lib.rs"}),
            },
        );
        assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage), "{name}");
        assert_eq!(refused.diagnostics[0].code, Code::ApiUnsupported, "{name}");
        assert!(
            refused.diagnostics[0]
                .message
                .contains("under its own registry row"),
            "{name}: {:?}",
            refused.diagnostics
        );
        assert!(!fx.store().exists(), "{name} wrote the store");
    }
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let claimed = call.run(
        "lease.claim",
        &mdkg_api::Request {
            op: "lease.claim",
            body: serde_json::json!({"target": "src/lib.rs"}),
        },
    );
    assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
    assert!(fx.store().exists(), "the registry's lease.claim ran");
}

/// A typed run's request and reply belong to its own invocation. Typed runs
/// on one call from several threads, each with requests of its own, each get
/// their own replies, and JSON runs on the same call among them take none of
/// their requests.
#[test]
fn typed_runs_on_one_call_from_many_threads_keep_their_own_requests() {
    let fx = Fixture::new("typed-threads");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();
    let call = &call;
    std::thread::scope(|s| {
        let mut runs: Vec<_> = (0..6)
            .map(|n| {
                s.spawn(move || {
                    for i in 0..40 {
                        let say = format!("typed-{n}-{i}");
                        let ran =
                            call.run_as::<_, EchoData>("test.echo", EchoReq { say: say.clone() });
                        assert_eq!(ran.failure, None, "{:?}", ran.diagnostics);
                        assert_eq!(ran.data.expect("data").said, say);
                    }
                })
            })
            .collect();
        runs.push(s.spawn(move || {
            for i in 0..40 {
                let say = format!("json-{i}");
                let ran = call.run("test.echo", &request(serde_json::json!({ "say": say })));
                assert_eq!(ran.failure, None, "{:?}", ran.diagnostics);
                assert_eq!(ran.data.expect("data")["said"], say);
            }
        }));
        for run in runs {
            run.join().expect("each run got its own reply");
        }
    });
}

/// A typed run whose reply type isn't the handler's is refused before the
/// handler runs, so nothing is written; the same run with the handler's own
/// reply type writes, as before.
#[test]
fn a_mistyped_reply_is_refused_before_anything_is_written() {
    let fx = Fixture::new("typed-before");
    let kernel = kernel();
    let graph = kernel.open(fx.root(), OpenOptions::default()).unwrap();
    let call = graph.call(me(Some("lane-a"))).unwrap();
    assert!(!fx.store().exists());
    let refused = call.run_as::<_, EchoData>(writer_op().name, Nothing {});
    assert_eq!(refused.failure, Some(mdkg_api::ErrorKind::Usage));
    assert_eq!(refused.diagnostics[0].code, Code::ApiUnsupported);
    assert!(
        refused.diagnostics[0].message.contains("a reply type"),
        "{:?}",
        refused.diagnostics
    );
    assert!(!fx.store().exists(), "the writer never ran");
    let wrote = call.run_as::<_, bool>(writer_op().name, Nothing {});
    assert_eq!(wrote.failure, None, "{:?}", wrote.diagnostics);
    assert!(
        fx.store().exists(),
        "the writer ran with its own reply type"
    );
}

/// The kernel, not serve, refuses a person's ledger writes and mail from a
/// caller whose process the interface couldn't identify
/// (`CallInputs::caller_unidentified`, serve's loopback transport fact): an
/// `entry` write, `done` with a residual and `msg send`, by any spelling of
/// `human:`, each `api.actor_not_allowed` before its handler runs. A person's
/// other operations, an agent's, and a person's from an identified caller
/// aren't refused by it.
#[test]
fn a_person_s_ledger_writes_and_mail_from_an_unidentified_caller_are_refused() {
    let fx = Fixture::new("unidentified-person");
    let graph = kernel().open(fx.root(), OpenOptions::default()).unwrap();
    let call = |actor: &str, unidentified: bool| {
        let mut inputs = mdkg_api::CallInputs::default();
        inputs.caller_unidentified = unidentified;
        graph
            .call_via_with(me(None), Some(actor.into()), Transport::Http, None, inputs)
            .unwrap()
    };
    let run = |call: &mdkg_api::Call, op: &'static str, body: serde_json::Value| {
        call.run(op, &mdkg_api::Request { op, body })
    };
    let node = serde_json::json!({"node": "task-1", "op": {"op": "add", "kind": "finding",
        "title": "t"}});
    let refused = [
        ("entry.update", node.clone(), "ledger operations"),
        (
            "entry.add",
            serde_json::json!({"node": "task-1", "kind": "finding", "title": "t"}),
            "ledger operations",
        ),
        (
            "node.done",
            serde_json::json!({"node": "task-1", "residual": "later"}),
            "ledger operations",
        ),
        (
            "msg.send",
            serde_json::json!({"to": "rev", "text": "hi"}),
            "mail",
        ),
    ];
    for actor in ["human:alice", "Human:Alice", "HUMAN:alice"] {
        let call = call(actor, true);
        for (op, body, what) in &refused {
            let report = run(&call, op, body.clone());
            assert_eq!(
                report.failure,
                Some(mdkg_api::ErrorKind::Usage),
                "{actor} {op}"
            );
            let d = &report.diagnostics[0];
            assert_eq!(d.code, Code::ApiActorNotAllowed, "{actor} {op}: {d:?}");
            assert!(d.message.contains(what), "{op}: {}", d.message);
            assert!(
                d.hint
                    .as_deref()
                    .is_some_and(|h| h.contains("local socket") && h.contains("mdkg CLI")),
                "{op}: {d:?}"
            );
        }
    }
    let not_by_it = |call: &mdkg_api::Call, op: &'static str, body: serde_json::Value| {
        let report = run(call, op, body);
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| d.code != Code::ApiActorNotAllowed),
            "{op}: {:?}",
            report.diagnostics
        );
    };
    let person = call("human:alice", true);
    // `done` with no residual, and a read.
    not_by_it(&person, "node.done", serde_json::json!({"node": "task-1"}));
    not_by_it(
        &person,
        "entry.list",
        serde_json::json!({"node": ["task-1"]}),
    );
    // An agent's ledger write from the same caller.
    not_by_it(&call("lane-a", true), "entry.update", node.clone());
    // A person's from a caller the interface identified.
    not_by_it(&call("human:alice", false), "entry.update", node);
}

/// Newly converted `StoreOpening::Snapshot` reads preserve the established
/// future-schema diagnostics: `coord.store_too_new` on an ordinary graph, and
/// `store.read_only` (`Usage`, exit 1) with a root-specific hint on an
/// explicitly read-only graph.
#[test]
fn a_newer_store_keeps_established_diagnostics_on_snapshot_reads() {
    let fx = Fixture::new("newer-snapshot");
    fx.store_with("schema", "99");
    let _live = fx.hold();
    let kernel = kernel();
    let list_op = mdkg_api::find("node.list").expect("node.list");
    let inputs = mdkg_api::CallInputs::default();

    let read = kernel
        .open_for(
            fx.root(),
            OpenOptions::default().read_only(true),
            list_op,
            &inputs,
        )
        .unwrap_err();
    assert_eq!(code(&read), Code::StoreReadOnly, "{read:?}");
    assert_eq!(read.kind, mdkg_api::ErrorKind::Usage);
    let root = std::fs::canonicalize(fx.root()).unwrap();
    let hint = read.diagnostic.hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains(&format!("--root {}", root.display())),
        "{hint}"
    );

    let ordinary = kernel
        .open_for(fx.root(), OpenOptions::default(), list_op, &inputs)
        .unwrap_err();
    assert_eq!(code(&ordinary), Code::CoordStoreTooNew, "{ordinary:?}");
    assert_eq!(ordinary.kind, mdkg_api::ErrorKind::Failure);
}

/// Upgrade notices from a handler-opened store (marking `msg.inbox`) stay
/// attached to the invocation that opened the store, even when a later check
/// fails (`msg.not_holder`) and another call runs on the same shared `Graph`.
#[test]
fn marking_inbox_upgrade_notice_stays_attached_to_its_own_call() {
    let fx = Fixture::new("inbox-notice-isolation");
    fx.store_with("schema", "8");
    let kernel = kernel();
    let inbox_op = mdkg_api::find("msg.inbox").expect("msg.inbox");
    let graph = kernel
        .open_for(
            fx.root(),
            OpenOptions::default().allow_store_upgrade(true),
            inbox_op,
            &mdkg_api::CallInputs::default(),
        )
        .expect("handler-opened graph");

    let call_a = graph
        .call_as(mdkg_api::Caller::this_process(), Some("lane-a".into()))
        .expect("call_a");
    let call_b = graph
        .call_as(mdkg_api::Caller::this_process(), Some("lane-b".into()))
        .expect("call_b");

    // `call_a` upgrades schema 8 -> 9 inside `msg.inbox` and then fails on
    // `msg.not_holder`. `call_b` runs on the same `Graph`; it must never steal
    // `call_a`'s upgrade notice, and `call_a`'s error report must carry it.
    let report_a = call_a.run(
        "msg.inbox",
        &mdkg_ops::Request {
            op: "msg.inbox",
            body: serde_json::json!({"mailbox": "role:review"}),
        },
    );
    let report_b = call_b.run(
        "node.list",
        &mdkg_ops::Request {
            op: "node.list",
            body: serde_json::json!({}),
        },
    );

    assert!(report_a.failure.is_some(), "{:?}", report_a.diagnostics);
    assert_eq!(report_a.diagnostics[0].code, Code::MsgNotHolder);
    assert!(
        report_a
            .diagnostics
            .iter()
            .any(|d| d.code == Code::CoordStoreUpgraded && d.message.contains(".pre-")),
        "upgrading call must keep its own coord.store_upgraded notice + backup path: {:?}",
        report_a.diagnostics
    );
    assert!(
        report_b
            .diagnostics
            .iter()
            .all(|d| d.code != Code::CoordStoreUpgraded),
        "sibling call on shared Graph must not receive another call's upgrade notice: {:?}",
        report_b.diagnostics
    );
}
