//! Ref mode's graph access for this program's commands: the kernel's binding
//! of a command to the graph cache ([`mdkg_api::leases::bind`]), run with
//! this command's git config files, write effects and output, and the names
//! the CLI's modules reach ref mode's graph access by.
//!
//! - **Binding.** In ref mode (`mdkg.graph.ref` set) a command runs against
//!   the graph cache, `<common>/mdkg/graph/cache/`, never a checkout.
//!   [`bind`] hands the command the cache as its graph root. `Repo::open`
//!   of that root is the ref-mode `Repo`: `root` is the cache, `top` the
//!   invoking checkout (code paths, the store, worktrees).
//! - **`GraphGit`.** Every graph-file git question goes through
//!   [`mdkg_api::leases::graph::GraphGit`], bound to the cache and its
//!   manifest commit C. Checkout mode forwards to today's
//!   `git::…(&repo.top, …)`.
//! - **The guard.** Writers import [`git`], which refuses
//!   (`graph.checkout_read`) a call whose path is under a graph folder
//!   while ref mode is bound: a panic in debug builds, so tests catch a
//!   missed site, and an error in release.
//! - **Writes.** [`with_effects`] gives a write session
//!   ([`mdkg_api::record::publish::prepare_record_publish`]) this
//!   command's fault steps, lease length, request ids and clock.

use std::path::{Path, PathBuf};

use mdkg_api::GraphError;
use mdkg_api::record::publish::{Effects, RequestIds};

#[cfg(test)]
pub(crate) use mdkg_api::leases::graph::git;
#[cfg(test)]
pub(crate) use mdkg_api::leases::graph::graph_error;
pub(crate) use mdkg_api::leases::graph::{RefMode, bound, for_root, unbind};

/// Whether `e` carries `code`: as its registered code, or named in its
/// message while the registry lacks it ([`graph_error`]).
#[cfg(test)]
pub(crate) fn has_code(e: &GraphError, code: &str) -> bool {
    e.diagnostic.code.as_str() == code || e.diagnostic.message.contains(code)
}

/// Binds this command to the graph ref when the clone is in ref mode, and
/// returns the graph root it runs against (the cache); `None` in checkout
/// mode ([`mdkg_api::leases::bind::bind`]).
pub(crate) fn bind(checkout: &Path) -> Result<Option<PathBuf>, GraphError> {
    bind_with(checkout, false)
}

/// Status never replays an intent or writes the coordinator. The derived
/// cache can still refresh without opening a coordinator connection.
pub(crate) fn bind_status(checkout: &Path) -> Result<Option<PathBuf>, GraphError> {
    bind_with(checkout, true)
}

/// Reports bind the committed tip without replaying writes or refreshing
/// the cache ([`mdkg_api::leases::bind::bind_report`]).
pub(crate) fn bind_report(checkout: &Path) -> Result<Option<PathBuf>, GraphError> {
    let files = crate::coord::git_config_files();
    let temp = std::env::temp_dir();
    let host = host(files.as_deref(), &temp);
    with_effects(|fx| mdkg_api::leases::bind::bind_report(checkout, &host, fx))
}

fn bind_with(checkout: &Path, status: bool) -> Result<Option<PathBuf>, GraphError> {
    let files = crate::coord::git_config_files();
    let temp = std::env::temp_dir();
    let host = host(files.as_deref(), &temp);
    with_effects(|fx| mdkg_api::leases::bind::bind(checkout, &host, status, fx))
}

/// What a binding takes from this process ([`mdkg_api::leases::bind::Host`]):
/// `config_files`, the temporary folder `temp`, and the refused-open
/// probe's time limit, `$MDKG_GIT_TIMEOUT_MS` when that is shorter than
/// the probe's own.
fn host<'a>(
    config_files: Option<&'a [PathBuf]>,
    temp: &'a Path,
) -> mdkg_api::leases::bind::Host<'a> {
    let probe_limit = std::env::var("MDKG_GIT_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(mdkg_git::probe::PROBE_LIMIT, |ms| {
            std::time::Duration::from_millis(ms).min(mdkg_git::probe::PROBE_LIMIT)
        });
    mdkg_api::leases::bind::Host {
        config_files,
        temp,
        probe_limit,
    }
}

/// [`bind`] for a `--read-only` read, which writes nothing in the clone
/// ([`mdkg_api::leases::bind::bind_read_only`]); its warnings are this
/// command's.
pub(crate) fn bind_read_only(
    checkout: &Path,
    assigns: bool,
) -> Result<Option<PathBuf>, GraphError> {
    let mut notices = Vec::new();
    let files = crate::coord::git_config_files();
    let temp = std::env::temp_dir();
    let bound = mdkg_api::leases::bind::bind_read_only(
        checkout,
        &host(files.as_deref(), &temp),
        assigns,
        &mut notices,
    );
    notices.into_iter().for_each(crate::output::notice);
    bound
}

/// Runs `f` with this command's write effects ([`Effects`]): its fault
/// steps ([`fault`]), lease length and request ids (taken from the
/// command's sequence and put back after); the notices raised go to the
/// command's output.
pub(crate) fn with_effects<R>(f: impl FnOnce(&mut Effects<'_>) -> R) -> R {
    let mut fx = Effects {
        fault: &fault,
        notices: Vec::new(),
        lease_ttl_ms: crate::coord::ttl_ms(),
        requests: REQUEST.with(|r| r.borrow().clone()),
        clock: &crate::coord::now_ms,
        session: crate::config_cmd::caller_env().session,
    };
    let r = f(&mut fx);
    REQUEST.with(|r| *r.borrow_mut() = fx.requests.clone());
    fx.notices.into_iter().for_each(crate::output::notice);
    r
}

// A test's injected failure, on this thread only.
#[cfg(test)]
thread_local! {
    static FAIL_AFTER: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
}

/// The write path's fault steps (`session`, `prepared`, `recorded`,
/// `published`), as [`crate::write::fault`] runs them.
fn fault(step: &str) -> Result<(), GraphError> {
    #[cfg(test)]
    if FAIL_AFTER.with(|f| *f.borrow() == Some(step)) {
        return Err(GraphError::failure(
            mdkg_api::Code::IoWriteFailed,
            format!("a write failed after `{step}` (injected)"),
        ));
    }
    crate::write::fault(step)
}

// The command's publish request ids ([`RequestIds`]): one sequence per
// command, which each write's effects carry in and back out.
thread_local! {
    static REQUEST: std::cell::RefCell<RequestIds> = std::cell::RefCell::new(RequestIds::default());
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use mdkg_api::leases::graph::{from_write, unclassified_hint};
    use mdkg_api::record::publish::{self, Publish, Writing, Wrote};
    use mdkg_coord::{Command, Mode, Outcome};
    use mdkg_coord::{Scope, Source};
    use mdkg_coord_sqlite::Store;
    use mdkg_format::Code;
    use mdkg_graph::graphref;
    use mdkg_graph::intent::Journal;
    use mdkg_graph::refwrite::{self, LockMode, Prepared};
    use std::process::Command as Process;

    /// [`publish::prepare_record_publish`], with this command's effects.
    pub(crate) fn prepare_record_publish<T>(
        mode: &RefMode,
        store: &mut Store,
        request: (&str, &str, &str),
        edit: impl FnOnce(&mut Writing<'_, '_>, &mut Store) -> Result<(Publish, T), GraphError>,
        record: impl FnOnce(&mut Store, &Prepared) -> Result<(), GraphError>,
    ) -> Result<Wrote<T>, GraphError> {
        with_effects(|fx| publish::prepare_record_publish(mode, store, request, edit, record, fx))
    }

    const GRAPH: &str = "refs/heads/mdkg-graph";
    pub(crate) const TASK: &str = "task-01918900-0000-7000-8000-000000000001";

    /// A set-aside folder's newline stays escaped in the hint.
    #[test]
    fn a_set_aside_folder_prints_escaped() {
        let hint = unclassified_hint(Path::new("/repo/.git/mdkg/aside/a\nrun this forged step"));
        assert!(
            !hint
                .lines()
                .any(|line| line.trim_start().starts_with("run this forged step")),
            "{hint}"
        );
        assert!(hint.contains("a\\u{a}run this forged step"), "{hint}");
    }

    /// The graph moving under a write is a conflict (exit 5): stale and
    /// contended alike, whichever way the error is made; other graph errors
    /// stay failures.
    #[test]
    fn stale_and_contended_writes_exit_5() {
        let stale = refwrite::Error::Stale {
            path: ".mdkg/work/x.md".into(),
        };
        for e in [
            from_write(stale),
            from_write(refwrite::Error::RetryLimit),
            graph_error("graph.write_stale", "moved"),
            graph_error("graph.write_contended", "kept moving"),
        ] {
            assert_eq!(e.exit_code(), 5, "{e:?}");
        }
        assert_eq!(from_write(refwrite::Error::NoChange).exit_code(), 4);
        assert_eq!(graph_error("graph.io", "disk").exit_code(), 4);
    }

    /// A clone in ref mode: a code commit on `trunk`, and a graph ref
    /// holding a 0.7 config and one task, with no `.mdkg` in the checkout.
    pub(crate) struct Clone {
        pub(crate) dir: PathBuf,
        graph_id: String,
    }

    impl Drop for Clone {
        fn drop(&mut self) {
            unbind();
            Process::new("chmod")
                .args(["-R", "u+w"])
                .arg(&self.dir)
                .status()
                .ok();
            std::fs::remove_dir_all(&self.dir).ok();
        }
    }

    impl Clone {
        pub(crate) fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-graphgit-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(&dir).expect("fixture");
            let dir = dir.canonicalize().expect("canonical");
            let graph_id = uuid::Uuid::now_v7().hyphenated().to_string();
            let clone = Self { dir, graph_id };
            crate::test_git::init(&clone.dir, "trunk");
            clone.git(&["config", "user.name", "Graph Test"]);
            clone.git(&["config", "user.email", "graph@example.invalid"]);
            std::fs::write(clone.dir.join("code.rs"), "fn main() {}\n").expect("code");
            clone.git(&["add", "code.rs"]);
            clone.git(&["commit", "-q", "-m", "code"]);
            let config = serde_json::json!({
                "schema_version": mdkg_graph::config::V07_SCHEMA_VERSION,
                "format_version": mdkg_graph::config::FORMAT_VERSION_07,
                "graph_id": clone.graph_id,
                "work": {"location": "git"},
            });
            // As init creates a graph: the graph ref configured, a
            // creator for the new id, then the identity records.
            clone.git(&["config", "mdkg.graph.ref", GRAPH]);
            let graph = graphref::resolve(&clone.dir)
                .expect("resolve")
                .expect("ref mode");
            let writer = graph
                .creator(&clone.dir, LockMode::Local, &clone.graph_id, "")
                .expect("creator");
            writer
                .write(&refwrite::Request {
                    id: "seed".into(),
                    base: None,
                    changes: vec![
                        refwrite::Change::Put {
                            path: ".mdkg/config.json".into(),
                            bytes: serde_json::to_vec_pretty(&config).expect("json"),
                        },
                        refwrite::Change::Put {
                            path: format!(".mdkg/work/{TASK}.md"),
                            bytes: node("todo").into_bytes(),
                        },
                    ],
                    message: "seed".into(),
                    trailers: vec![],
                })
                .expect("seed");
            graph
                .complete_creation(&clone.dir)
                .expect("identity records");
            clone
        }

        fn git(&self, args: &[&str]) -> String {
            let out = self.git_output(args);
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        }

        fn git_output(&self, args: &[&str]) -> std::process::Output {
            let mut cmd = Process::new("git");
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("GIT_") {
                    cmd.env_remove(key);
                }
            }
            cmd.current_dir(&self.dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("git")
        }

        fn tip(&self) -> String {
            self.git(&["rev-parse", GRAPH])
        }

        fn store(&self) -> Store {
            Store::open_for_repo(&self.dir, 60 * 60 * 1000).expect("store")
        }
    }

    fn node(status: &str) -> String {
        format!(
            "---\nid: {TASK}\ntype: task\ntitle: A\nstatus: {status}\ncreated: \
             2026-10-24T00:00:00.000Z\nupdated: 2026-10-24T00:00:00.000Z\n---\n# Overview\n{}",
            include_str!("../tests/common/active-task.md").replace("R7:", "R7 (retired):")
        )
    }

    fn leaf() -> String {
        format!(".mdkg/work/{TASK}.md")
    }

    /// Claims the task's leaf, as `record` needs a lease to commit under.
    fn claim(store: &mut Store) -> String {
        // As every command does: observe the graph ref first, so the
        // lease's base is the graph's content.
        let mode = bound().expect("bound");
        store
            .observe_main(&mode.checkout, &mode.graph.name, ".mdkg")
            .expect("observe");
        match store
            .execute(&Command::Claim {
                owner: "tester".into(),
                scope: Scope::new(leaf()),
                mode: Mode::Exclusive,
                now: 1,
                request: None,
                node: None,
                branch: None,
            })
            .expect("claim")
        {
            Outcome::Lease { lease } => lease.to_string(),
            other => panic!("claim: {other:?}"),
        }
    }

    /// The op's edit: the task's status, written in the cache.
    fn set_status<'a>(
        status: &'a str,
    ) -> impl FnOnce(&mut Writing<'_, '_>, &mut Store) -> Result<(Publish, ()), GraphError> + 'a
    {
        move |w, _| {
            w.write(&leaf(), node(status).as_bytes())?;
            Ok((
                Publish {
                    message: format!("update {TASK}"),
                    leases: vec![],
                    allowed: vec![Scope::new(leaf())],
                    trailers: vec![],
                },
                (),
            ))
        }
    }

    /// Records the request's changeset under `lease`, sourced at P.
    fn commit_under(
        lease: String,
        status: &'static str,
    ) -> impl FnOnce(&mut Store, &Prepared) -> Result<(), GraphError> {
        move |store, prepared| {
            let mut changes = mdkg_coord::Changes::new();
            changes.insert(
                Scope::new(leaf()),
                Some(mdkg_format::Digest::of_bytes(node(status).as_bytes()).to_string()),
            );
            let outcome = store
                .execute(&Command::Commit {
                    owner: "tester".into(),
                    lease: mdkg_coord::LeaseId(lease),
                    changes,
                    source: Some(Source {
                        commit: prepared.commit.clone(),
                        branch: GRAPH.into(),
                    }),
                    now: 2,
                    landed: false,
                })
                .map_err(crate::coord::store_error)?;
            match outcome {
                Outcome::Committed { .. } => Ok(()),
                other => Err(GraphError::failure(
                    Code::CoordStoreFailed,
                    format!("{other:?}"),
                )),
            }
        }
    }

    #[test]
    fn a_folder_outside_git_binds_nothing() {
        let dir = std::env::temp_dir().join(format!("mdkg-nogit-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(&dir).expect("dir");
        assert_eq!(bind(&dir).expect("bind"), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn checkout_mode_binds_nothing() {
        let clone = Clone::new();
        clone.git(&["config", "--unset", "mdkg.graph.ref"]);
        assert_eq!(bind(&clone.dir).expect("bind"), None);
        assert!(bound().is_none());
    }

    #[test]
    fn a_bound_repo_reads_the_graph_tip_from_the_cache() {
        let clone = Clone::new();
        assert!(
            !clone.dir.join(".mdkg").exists(),
            "the checkout holds no graph"
        );
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        assert!(root.join(leaf()).is_file());
        let repo = crate::coord::Repo::open(&root).expect("repo");
        assert_eq!(repo.top, clone.dir);
        assert_eq!(repo.root, root);
        let seam = repo.graph_git();
        assert_eq!(seam.files_under(".mdkg/work").expect("files"), vec![leaf()]);
        assert_eq!(seam.disk_spelling(&leaf().to_uppercase()), leaf());
        assert!(seam.unchanged_since_head(&leaf()).expect("unchanged"));
        assert_eq!(
            seam.file_digest(&leaf()).expect("digest"),
            Some(mdkg_format::Digest::of_bytes(node("todo").as_bytes()).to_string())
        );
        let head = seam.head().expect("head");
        assert_eq!(head.commit, clone.tip());
        assert_eq!(head.branch, GRAPH);
        assert_eq!(seam.settle_ref(), GRAPH);
        // Code paths stay in the checkout.
        assert_eq!(repo.disk_base("code.rs"), clone.dir.as_path());
        assert_eq!(repo.disk_base(&leaf()), root.as_path());
        // Observation reads the graph ref.
        let mut store = clone.store();
        repo.observe(&mut store, 1).expect("observe");
        let state = store.coordinator().expect("state");
        assert!(state.leaves().contains_key(&Scope::new(leaf())));
    }

    #[test]
    fn comparing_a_cache_file_to_its_commit_starts_no_git() {
        use std::os::unix::fs::PermissionsExt as _;

        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let seam = repo.graph_git();
        let leaf = leaf();

        let before = mdkg_git::git_runs();
        assert!(!seam.unchanged_since_head(".mdkg/missing.md").unwrap());
        let lookup_runs = mdkg_git::git_runs() - before;

        let before = mdkg_git::git_runs();
        assert!(seam.unchanged_since_head(&leaf).unwrap());
        let comparison_runs = mdkg_git::git_runs() - before;
        assert_eq!(
            (lookup_runs, comparison_runs),
            (0, 0),
            "(missing entry, unchanged file) Git launches"
        );

        let file = root.join(&leaf);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&file, format!("{}extra\n", node("todo"))).unwrap();
        let before = mdkg_git::git_runs();
        assert!(!seam.unchanged_since_head(&leaf).unwrap());
        assert_eq!(mdkg_git::git_runs(), before, "changed file started git");
    }

    #[test]
    fn comparing_a_cache_file_in_a_shallow_clone_starts_no_git() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        std::fs::write(clone.dir.join(".git/shallow"), format!("{}\n", clone.tip())).unwrap();

        let before = mdkg_git::git_runs();
        assert!(repo.graph_git().unchanged_since_head(&leaf()).unwrap());
        assert_eq!(
            mdkg_git::git_runs(),
            before,
            "shallow comparison started git"
        );
    }

    #[test]
    fn comparing_a_cache_file_with_reftable_refuses_without_git() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let migrated = clone.git_output(&["refs", "migrate", "--ref-format=reftable"]);
        if !migrated.status.success() {
            let why = String::from_utf8_lossy(&migrated.stderr);
            // Older Git versions cannot create the fixture.
            assert!(
                why.contains("is not a git command") || why.starts_with("usage:"),
                "{why}"
            );
            return;
        }
        assert!(clone.dir.join(".git/reftable").is_dir());

        let before = mdkg_git::git_runs();
        let compared = repo.graph_git().unchanged_since_head(&leaf());
        assert_eq!(
            mdkg_git::git_runs(),
            before,
            "reftable comparison started git"
        );
        let error = compared.expect_err("the strict reader refuses reftable");
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert!(error.to_string().contains("reftable"), "{error}");
    }

    #[test]
    fn comparing_a_cache_file_with_a_missing_tree_or_commit_returns_false() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let tip = clone.tip();
        let tree = clone.git(&["rev-parse", &format!("{tip}:.mdkg/work")]);
        for oid in [tree, tip] {
            let (prefix, rest) = oid.split_at(2);
            std::fs::remove_file(clone.dir.join(".git/objects").join(prefix).join(rest)).unwrap();
            assert!(root.join(leaf()).is_file(), "the cached file still exists");

            let before = mdkg_git::git_runs();
            assert!(!repo.graph_git().unchanged_since_head(&leaf()).unwrap());
            assert_eq!(
                mdkg_git::git_runs(),
                before,
                "missing object {oid} started git"
            );
        }
    }

    /// Moves the graph ref past the cache, as another clone's write that
    /// arrived by sync, or another process's write, leaves it.
    fn write_behind_the_cache(clone: &Clone, status: &str) {
        let graph = graphref::resolve(&clone.dir)
            .expect("resolve")
            .expect("ref mode");
        let writer = graph.writer(&clone.dir, LockMode::Local).expect("writer");
        writer
            .write(&refwrite::Request {
                id: format!("behind-{status}"),
                base: Some(writer.snapshot().expect("snapshot")),
                changes: vec![refwrite::Change::Put {
                    path: leaf(),
                    bytes: node(status).into_bytes(),
                }],
                message: format!("update {TASK}"),
                trailers: vec![],
            })
            .expect("write");
    }

    /// Binding the graph cache starts no git process, whether the cache is
    /// empty (a clone's first command) or behind the graph ref's tip (the
    /// first read after a graph write). The clone's config is rewritten
    /// before each bind, so nothing kept from an earlier read answers.
    #[test]
    fn binding_a_stale_cache_starts_no_git() {
        let clone = Clone::new();
        clone.git(&["config", "mdkg.test.touched", "1"]);
        let before = mdkg_git::git_runs();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        assert_eq!(mdkg_git::git_runs(), before, "an empty cache's bind");
        assert!(root.join(leaf()).is_file());
        unbind();
        write_behind_the_cache(&clone, "blocked");
        clone.git(&["config", "mdkg.test.touched", "2"]);
        let before = mdkg_git::git_runs();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        assert_eq!(mdkg_git::git_runs(), before, "a stale cache's bind");
        assert!(
            std::fs::read_to_string(root.join(leaf()))
                .expect("cache")
                .contains("status: blocked"),
            "the bind caught the cache up"
        );
        assert_eq!(bound().expect("bound").commit(), clone.tip());
    }

    /// An interface that supplies a Git discovery override gets Git's
    /// discovery. Without that input the kernel binds in process.
    #[test]
    fn a_call_s_binding_takes_discovery_from_its_inputs() {
        use mdkg_api::{CallInputs, Kernel, OpenOptions, Options, Transport};

        let clone = Clone::new();
        let kernel = Kernel::new(Options::default());
        let graph = kernel.open(&clone.dir, OpenOptions::default()).unwrap();
        let bind = |inputs| {
            graph
                .bind_call_files(inputs, Transport::Cli, &mut Vec::new())
                .unwrap()
                .unwrap()
        };
        let mut inputs = CallInputs::default();
        inputs.git_discovery_overridden = true;
        let before = mdkg_git::git_runs();
        let binding = bind(&inputs);
        assert!(mdkg_git::git_runs() > before, "git found the repository");
        drop(binding);

        write_behind_the_cache(&clone, "blocked");
        let before = mdkg_git::git_runs();
        let _binding = bind(&CallInputs::default());
        assert_eq!(mdkg_git::git_runs(), before, "the default inputs' bind");
        let call = graph.call(mdkg_api::Caller::this_process()).unwrap();
        assert!(
            std::fs::read_to_string(call.files().unwrap().join(leaf()))
                .unwrap()
                .contains("status: blocked")
        );
    }

    /// A graph branch with an upstream can't be written, and the binding
    /// no longer checks it up front: a read binds, and the write is
    /// refused before anything is prepared, as an opened writer refuses.
    #[test]
    fn a_graph_branch_with_an_upstream_binds_and_refuses_the_write() {
        let clone = Clone::new();
        clone.git(&["config", "branch.mdkg-graph.remote", "origin"]);
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        assert!(root.join(leaf()).is_file(), "the read binds");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let lease = claim(&mut store);
        let before = clone.tip();
        let e = prepare_record_publish(
            &mode,
            &mut store,
            ("req-up", "update", "tester"),
            set_status("progress"),
            commit_under(lease, "progress"),
        )
        .expect_err("refused");
        assert!(e.diagnostic.message.contains("upstream"), "{e:?}");
        assert_eq!(clone.tip(), before);
        assert!(
            Journal::open(&mode.graph.common)
                .expect("journal")
                .pending()
                .expect("pending")
                .is_empty()
        );
    }

    /// A replay moves the graph ref: a binding with an intent to replay
    /// on a graph branch that gained an upstream is refused whole, as
    /// opening the writer refused it, and the intent stays.
    #[test]
    fn a_replay_on_a_graph_branch_with_an_upstream_is_refused() {
        let clone = Clone::new();
        bind(&clone.dir).expect("bind");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let lease = claim(&mut store);
        let before = clone.tip();
        {
            let _fault = FaultAfter::set("recorded");
            prepare_record_publish(
                &mode,
                &mut store,
                ("req-up2", "update", "tester"),
                set_status("blocked"),
                commit_under(lease, "blocked"),
            )
            .expect_err("injected");
        }
        drop(store);
        unbind();
        clone.git(&["config", "branch.mdkg-graph.merge", "refs/heads/elsewhere"]);
        let e = bind(&clone.dir).expect_err("refused");
        assert!(e.diagnostic.message.contains("upstream"), "{e:?}");
        assert_eq!(clone.tip(), before, "nothing published");
        assert!(
            !Journal::open(&mode.graph.common)
                .expect("journal")
                .pending()
                .expect("pending")
                .is_empty(),
            "the intent waits for a writable graph ref"
        );
    }

    #[test]
    fn a_graph_id_the_clone_does_not_record_is_refused() {
        let clone = Clone::new();
        clone.git(&[
            "config",
            "--unset",
            &format!("mdkg.graph.{}.ref", clone.graph_id),
        ]);
        let other = uuid::Uuid::now_v7().hyphenated().to_string();
        clone.git(&["config", &format!("mdkg.graph.{other}.ref"), GRAPH]);
        let e = bind(&clone.dir).expect_err("refused");
        assert!(
            crate::coord::graph_git::has_code(&e, "graph.identity_mismatch"),
            "{e:?}"
        );
        assert!(bound().is_none());
    }

    #[test]
    #[should_panic(expected = "graph.checkout_read")]
    fn a_raw_git_call_on_a_graph_path_is_refused_in_ref_mode() {
        let clone = Clone::new();
        bind(&clone.dir).expect("bind");
        // A code path is fine.
        git::files_under(&clone.dir, "code.rs").expect("code path");
        let _ = git::files_under(&clone.dir, ".mdkg/work");
    }

    #[test]
    fn a_raw_git_call_is_unguarded_in_checkout_mode() {
        let clone = Clone::new();
        assert!(
            git::files_under(&clone.dir, ".mdkg/work")
                .expect("files")
                .is_empty()
        );
    }

    #[test]
    fn a_write_prepares_records_then_publishes() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let lease = claim(&mut store);
        let before = clone.tip();
        let Wrote::Done((), written) = prepare_record_publish(
            &mode,
            &mut store,
            ("req-1", "update", "tester"),
            set_status("progress"),
            commit_under(lease, "progress"),
        )
        .expect("write") else {
            panic!("a first run is done, not already applied");
        };
        let written = written.expect("published");
        let tip = clone.tip();
        assert_ne!(tip, before);
        assert_eq!(written.receipt.commit, tip);
        assert_eq!(clone.git(&["rev-parse", &format!("{tip}^")]), before);
        let body = clone.git(&["show", &format!("{tip}:{}", leaf())]);
        assert!(body.contains("status: progress"));
        let message = clone.git(&["log", "-1", "--format=%B", GRAPH]);
        assert!(
            message.starts_with(&format!("mdkg: update {TASK}")),
            "{message}"
        );
        assert!(message.contains("Mdkg-Actor: tester"), "{message}");
        assert!(message.contains("Mdkg-Clone: "), "{message}");
        // The store's changeset names P on the graph ref; nothing pending
        // is left behind.
        let state = store.coordinator().expect("state");
        assert!(state.changesets().any(|c| {
            c.source
                .as_ref()
                .is_some_and(|s| s.commit == written.prepared && s.branch == GRAPH)
        }));
        assert!(
            Journal::open(&mode.graph.common)
                .expect("journal")
                .pending()
                .expect("pending")
                .is_empty()
        );
        assert!(
            clone
                .git(&["for-each-ref", "refs/mdkg/pending/"])
                .is_empty()
        );
        assert!(mode.cache.session_record().expect("record").is_none());
        assert_eq!(mode.commit(), written.prepared);
        assert!(
            std::fs::read_to_string(root.join(leaf()))
                .expect("cache")
                .contains("status: progress")
        );
        // The checkout is untouched.
        assert!(!clone.dir.join(".mdkg").exists());
        assert!(clone.git(&["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn a_rerun_with_the_same_request_id_returns_the_original_receipt() {
        let clone = Clone::new();
        bind(&clone.dir).expect("bind");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let lease = claim(&mut store);
        let Wrote::Done((), first) = prepare_record_publish(
            &mode,
            &mut store,
            ("req-r41", "update", "tester"),
            set_status("progress"),
            commit_under(lease.clone(), "progress"),
        )
        .expect("write") else {
            panic!("first run");
        };
        let first = first.expect("published");
        let tip = clone.tip();
        let changesets = store.coordinator().expect("state").changesets().count();
        // The same request again: nothing is edited, recorded or published.
        let again = prepare_record_publish(
            &mode,
            &mut store,
            ("req-r41", "update", "tester"),
            |_, _| -> Result<(Publish, ()), GraphError> { panic!("the op doesn't run again") },
            |_, _| panic!("nothing is recorded again"),
        )
        .expect("rerun");
        let Wrote::Already(receipt) = again else {
            panic!("already applied");
        };
        assert_eq!(receipt.receipt.commit, first.receipt.commit);
        assert!(receipt.receipt.already_applied);
        assert_eq!(clone.tip(), tip);
        assert_eq!(
            store.coordinator().expect("state").changesets().count(),
            changesets
        );
    }

    #[test]
    fn a_rerun_after_a_failed_publish_finds_the_replayed_request() {
        let clone = Clone::new();
        bind(&clone.dir).expect("bind");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let lease = claim(&mut store);
        {
            let _fault = FaultAfter::set("recorded");
            prepare_record_publish(
                &mode,
                &mut store,
                ("req-r41b", "new", "tester"),
                set_status("blocked"),
                commit_under(lease, "blocked"),
            )
            .expect_err("injected");
        }
        // The rerun's replay publishes the recorded request, and the rerun
        // itself applies nothing more.
        let again = prepare_record_publish(
            &mode,
            &mut store,
            ("req-r41b", "new", "tester"),
            |_, _| -> Result<(Publish, ()), GraphError> { panic!("no second node") },
            |_, _| panic!("nothing is recorded again"),
        )
        .expect("rerun");
        assert!(matches!(again, Wrote::Already(_)));
        assert!(
            clone
                .git(&["show", &format!("{GRAPH}:{}", leaf())])
                .contains("status: blocked")
        );
        assert_eq!(clone.git(&["rev-list", "--count", GRAPH]), "2");
    }

    #[test]
    fn a_refused_op_restores_its_files_and_publishes_nothing() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let before = clone.tip();
        let e = prepare_record_publish(
            &mode,
            &mut store,
            ("req-2", "done", "tester"),
            set_status("done"),
            |_, _| {
                Err(GraphError::failure(
                    Code::CoordStoreFailed,
                    "the gate failed",
                ))
            },
        )
        .expect_err("refused");
        assert!(e.diagnostic.message.contains("the gate failed"));
        assert_eq!(clone.tip(), before);
        assert!(
            std::fs::read_to_string(root.join(leaf()))
                .expect("cache")
                .contains("status: todo")
        );
        assert!(mode.cache.session_record().expect("record").is_none());
        assert!(mode.cache.verify().expect("verify"));
        assert!(
            Journal::open(&mode.graph.common)
                .expect("journal")
                .pending()
                .expect("pending")
                .is_empty()
        );
        assert!(
            clone
                .git(&["for-each-ref", "refs/mdkg/pending/"])
                .is_empty()
        );
        // Nothing was rescued: a refused session's edits are never hand edits.
        assert!(!mode.graph.common.join("mdkg/graph/rescued").exists());
    }

    #[test]
    fn an_edit_outside_the_leases_is_refused_and_rescued() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let before = clone.tip();
        let e = prepare_record_publish(
            &mode,
            &mut store,
            ("req-3", "update", "tester"),
            |w, _| {
                w.write(".mdkg/config.json", b"{}")?;
                Ok((
                    Publish {
                        message: "update".into(),
                        leases: vec![],
                        allowed: vec![Scope::new(leaf())],
                        trailers: vec![],
                    },
                    (),
                ))
            },
            |_, _| panic!("nothing is recorded"),
        )
        .expect_err("refused");
        assert!(
            crate::coord::graph_git::has_code(&e, "graph.unleased_edit"),
            "{e:?}"
        );
        assert_eq!(clone.tip(), before);
        assert_ne!(
            std::fs::read(root.join(".mdkg/config.json")).expect("config"),
            b"{}"
        );
        let rescued = mode.graph.common.join("mdkg/graph/rescued");
        assert!(rescued.is_dir(), "the stray file is rescued");
    }

    #[test]
    fn a_supervisor_tag_read_leaves_the_recorded_intent_for_the_next_writer() {
        let clone = Clone::new();
        bind(&clone.dir).expect("bind").expect("ref mode");
        let mode = bound().expect("bound");
        let tasks = [TASK.to_owned()];
        let mut store = clone.store();
        let lease = claim(&mut store);
        let before = clone.tip();
        let staged_status = "blocked\ntags: [computer-use]";
        let e = {
            let _fault = FaultAfter::set("recorded");
            prepare_record_publish(
                &mode,
                &mut store,
                ("req-4", "update", "tester"),
                set_status(staged_status),
                commit_under(lease, staged_status),
            )
            .expect_err("injected")
        };
        assert!(
            e.diagnostic
                .hint
                .as_deref()
                .unwrap_or("")
                .contains("recorded"),
            "{e:?}"
        );
        assert_eq!(clone.tip(), before, "nothing published yet");
        drop(store);
        unbind();
        let common = clone.dir.join(".git");
        let pending = || mdkg_graph::intent::pending_count_read_only(&common).expect("pending");
        assert_eq!(pending(), 1);
        let mut mail = mdkg_run::CliMail::new("unused".into(), clone.dir.clone(), "lane".into());
        mail.trusted_common = Some(common.clone());
        mail.trusted_worktree = Some(clone.dir.clone());
        let held = [mdkg_session::mail::HeldNode {
            key: format!(".mdkg#{TASK}"),
            scope: leaf(),
        }];
        let lookup = || {
            mdkg_run::turn::receipt::tasks::graph::tasks_have_tag(
                &mail,
                &tasks,
                &held,
                "computer-use",
            )
        };
        let git_before = mdkg_git::git_runs();
        assert_eq!(lookup(), mdkg_session::mail::TaskTags::default());
        assert_eq!(mdkg_git::git_runs(), git_before, "the lookup is in-process");
        assert_eq!(clone.tip(), before, "the tag read published nothing");
        assert_eq!(pending(), 1, "the recorded intent still awaits replay");
        // The next writer replays the intent the store recorded.
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let tip = clone.tip();
        assert_ne!(tip, before);
        assert!(
            clone
                .git(&["show", &format!("{tip}:{}", leaf())])
                .contains("status: blocked")
        );
        assert!(
            std::fs::read_to_string(root.join(leaf()))
                .expect("cache")
                .contains("status: blocked")
        );
        let mode = bound().expect("bound");
        assert!(mode.cache.session_record().expect("record").is_none());
        assert!(
            Journal::open(&mode.graph.common)
                .expect("journal")
                .pending()
                .expect("pending")
                .is_empty()
        );
        assert_eq!(
            lookup(),
            mdkg_session::mail::TaskTags {
                matched: true,
                unreadable: Vec::new(),
            },
            "the tag is visible after publication"
        );
    }

    #[test]
    fn a_failure_before_the_record_leaves_nothing() {
        let clone = Clone::new();
        bind(&clone.dir).expect("bind");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let before = clone.tip();
        // A session that wrote and journaled, then failed before the store
        // recorded anything: its files, intent and pending ref all go.
        {
            let _fault = FaultAfter::set("prepared");
            prepare_record_publish(
                &mode,
                &mut store,
                ("req-5", "update", "tester"),
                set_status("blocked"),
                |_, _| panic!("not reached"),
            )
            .expect_err("injected");
        }
        assert!(mode.cache.session_record().expect("record").is_none());
        assert!(
            clone
                .git(&["for-each-ref", "refs/mdkg/pending/"])
                .is_empty()
        );
        assert_eq!(clone.tip(), before);
        drop(store);
        unbind();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        assert_eq!(clone.tip(), before);
        assert!(
            std::fs::read_to_string(root.join(leaf()))
                .expect("cache")
                .contains("status: todo")
        );
    }

    #[test]
    fn status_reports_the_graph_ref_and_hand_edits_without_reading_them() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let status = crate::coord::graph_status(&repo).expect("ref mode");
        assert_eq!(status.name.as_deref(), Some(GRAPH));
        assert_eq!(status.tip, clone.tip());
        assert!(status.hand_edits.is_empty());
        // A stale .mdkg written into the checkout is reported, not read.
        std::fs::create_dir_all(clone.dir.join(".mdkg/work")).expect("dir");
        std::fs::write(clone.dir.join(leaf()), node("done")).expect("hand edit");
        let status = crate::coord::graph_status(&repo).expect("ref mode");
        assert_eq!(status.hand_edits.len(), 1, "{:?}", status.hand_edits);
        assert_eq!(status.hand_edits[0].source, "checkout");
        assert!(
            std::fs::read_to_string(root.join(leaf()))
                .expect("cache")
                .contains("status: todo")
        );
    }

    #[test]
    fn a_published_changeset_is_held_by_the_graph_ref() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let mode = bound().expect("bound");
        let mut store = clone.store();
        let lease = claim(&mut store);
        prepare_record_publish(
            &mode,
            &mut store,
            ("req-6", "update", "tester"),
            set_status("progress"),
            commit_under(lease, "progress"),
        )
        .expect("write");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        repo.observe(&mut store, 3).expect("observe");
        let state = store.coordinator().expect("state");
        let c = state
            .changesets()
            .find(|c| c.scope == Scope::new(leaf()))
            .expect("changeset");
        assert!(mdkg_api::leases::changeset::published(&repo, &mode, c).expect("published"));
    }

    #[test]
    fn decision_grants_read_the_node_at_the_graph_tip() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        assert_eq!(repo.graph_git().head().expect("head").commit, clone.tip());
        assert_eq!(
            repo.disk_base(&leaf()).join(leaf()),
            root.join(leaf()),
            "the node's bytes are the cache's"
        );
    }

    /// The writers this lane has moved onto the seam import the guarded
    /// facade, never `mdkg_coord_sqlite::git` itself, so a graph path they
    /// pass by mistake is refused instead of read from the checkout.
    #[test]
    fn converted_writers_use_only_the_guarded_git() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for file in [
            "coord.rs",
            "../../mdkg-api/src/mail/decision.rs",
            "init.rs",
            "../../mdkg-api/src/record/copy.rs",
        ] {
            let text = std::fs::read_to_string(src.join(file)).expect("source");
            let raw = text.lines().any(|l| {
                let l = l.trim();
                !l.starts_with("//")
                    && (l.contains("mdkg_coord_sqlite::git")
                        || (l.starts_with("use mdkg_coord_sqlite::{") && l.contains("git")))
            });
            assert!(!raw, "{file} imports the raw git module");
        }
    }

    /// `node edit` and `node save`'s writes, with this command's effects
    /// and the CLI's caller environment, as the tests below call them.
    mod node_edit {
        use std::path::{Path, PathBuf};

        use mdkg_api::record::copy::{EditData, EditRequest, SaveData, SaveRequest};
        use mdkg_graph::{ErrorKind, GraphError, IndexNode};

        pub(super) use mdkg_api::record::copy::EXCLUDE_LINE;

        /// What `node edit` answered.
        #[derive(Debug)]
        pub(super) struct Edited {
            pub(super) copy: PathBuf,
            pub(super) preimage: Option<String>,
            pub(super) kept: bool,
        }

        /// What `node save` answered.
        #[derive(Debug)]
        pub(super) struct Saved {
            pub(super) commit: Option<String>,
        }

        /// The CLI's dispatch of `name` on the bound graph at `repo`, as
        /// `actor`: the registry's handler, as `node_edit::run_moved` runs
        /// it.
        fn global<'a>(repo: &'a crate::coord::Repo, actor: &str) -> crate::dispatch::Global<'a> {
            crate::dispatch::Global {
                root: &repo.root,
                actor: Some(actor.to_owned()),
                actor_named: true,
                actor_override: true,
                caller: crate::caller().clone(),
                json: true,
                options: crate::dispatch::options(
                    mdkg_coord_sqlite::Upgrade::for_this_process(),
                    false,
                ),
            }
        }

        /// A report's data, or its failure as the error it reports.
        fn result<T>(report: crate::output::Report<T>) -> Result<T, GraphError> {
            match (report.data, report.failure) {
                (Some(data), None) => Ok(data),
                (_, kind) => Err(GraphError::new(
                    kind.unwrap_or(ErrorKind::Failure),
                    report.diagnostics.into_iter().next().expect("a refusal"),
                )),
            }
        }

        pub(super) fn edit(
            repo: &crate::coord::Repo,
            actor: &str,
            node: &IndexNode,
            dir: Option<&Path>,
            discard: bool,
        ) -> Result<Edited, GraphError> {
            let op = mdkg_api::find("node.edit").expect("node.edit");
            let req = EditRequest {
                id: node.id.clone(),
                dir: dir.map(|d| d.to_str().expect("unicode").to_owned()),
                discard,
            };
            let d = result(crate::dispatch::typed::<EditData>(
                op,
                crate::dispatch::body_report(
                    op,
                    crate::dispatch::body_of(&req),
                    global(repo, actor),
                ),
            ))?;
            Ok(Edited {
                copy: PathBuf::from(d.copy),
                preimage: d.preimage,
                kept: d.kept,
            })
        }

        pub(super) fn save(
            repo: &crate::coord::Repo,
            actor: &str,
            node: &IndexNode,
            request_id: &str,
            dir: Option<&Path>,
            content: Option<(&[u8], Option<&str>)>,
        ) -> Result<Saved, GraphError> {
            let op = mdkg_api::find("node.save").expect("node.save");
            let req = SaveRequest {
                id: node.id.clone(),
                dir: dir.map(|d| d.to_str().expect("unicode").to_owned()),
                content: content.map(|(c, _)| String::from_utf8(c.to_vec()).expect("utf-8")),
                preimage: content.and_then(|(_, p)| p.map(str::to_owned)),
                request_id: Some(request_id.to_owned()),
            };
            let d = result(crate::dispatch::typed::<SaveData>(
                op,
                crate::dispatch::body_report(
                    op,
                    crate::dispatch::body_of(&req),
                    global(repo, actor),
                ),
            ))?;
            Ok(Saved { commit: d.commit })
        }
    }

    fn task_node(root: &Path) -> mdkg_graph::IndexNode {
        let config = mdkg_graph::config::load(root).expect("config");
        let index = mdkg_graph::index::build(root, &config).expect("index");
        index
            .nodes
            .iter()
            .find(|n| n.id == TASK)
            .cloned()
            .expect("task")
    }

    #[test]
    fn node_edit_writes_an_excluded_copy_outside_git() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let edited = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        assert_eq!(edited.copy, clone.dir.join(".mdkg-edit").join(leaf()));
        assert!(!edited.copy.starts_with(clone.dir.join(".git")));
        assert_eq!(
            std::fs::read_to_string(&edited.copy).expect("copy"),
            node("todo")
        );
        assert!(!edited.kept);
        let exclude =
            std::fs::read_to_string(clone.dir.join(".git/info/exclude")).expect("exclude");
        assert!(
            exclude.lines().any(|l| l == node_edit::EXCLUDE_LINE),
            "{exclude}"
        );
        assert!(
            clone.git(&["status", "--porcelain"]).is_empty(),
            "the copy is excluded"
        );
        // The node's lease is the actor's.
        let state = clone.store().coordinator().expect("state");
        assert!(
            state
                .leases()
                .any(|l| l.owner == "tester" && l.scope == Scope::new(leaf()))
        );
    }

    #[test]
    fn node_edit_keeps_a_modified_copy_and_discard_starts_over() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let first = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let notes = format!("{}\nmy notes\n", node("todo"));
        std::fs::write(&first.copy, &notes).expect("notes");
        // Interrupted, then run again: the notes survive.
        let again = node_edit::edit(&repo, "tester", &task, None, false).expect("again");
        assert!(again.kept);
        assert_eq!(again.preimage, first.preimage);
        assert_eq!(std::fs::read_to_string(&again.copy).expect("copy"), notes);
        let fresh = node_edit::edit(&repo, "tester", &task, None, true).expect("discard");
        assert!(!fresh.kept);
        assert_eq!(
            std::fs::read_to_string(&fresh.copy).expect("copy"),
            node("todo")
        );
    }

    #[test]
    fn node_edit_refuses_a_linked_copy_folder() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let elsewhere = clone.dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("target");
        std::os::unix::fs::symlink(&elsewhere, clone.dir.join(".mdkg-edit")).expect("link");
        let e = node_edit::edit(&repo, "tester", &task, None, false).expect_err("refused");
        assert!(
            crate::coord::graph_git::has_code(&e, "graph.edit_path_unsafe"),
            "{e:?}"
        );
        // A link on a parent folder inside it, too.
        std::fs::remove_file(clone.dir.join(".mdkg-edit")).expect("unlink");
        std::fs::create_dir_all(clone.dir.join(".mdkg-edit")).expect("dir");
        std::os::unix::fs::symlink(&elsewhere, clone.dir.join(".mdkg-edit/.mdkg")).expect("link");
        let e = node_edit::edit(&repo, "tester", &task, None, false).expect_err("refused");
        assert!(
            crate::coord::graph_git::has_code(&e, "graph.edit_path_unsafe"),
            "{e:?}"
        );
        assert!(std::fs::read_dir(&elsewhere).expect("dir").next().is_none());
    }

    /// The actor's active leases in the clone's store.
    fn leases_of(clone: &Clone, actor: &str) -> usize {
        let state = clone.store().coordinator().expect("state");
        state
            .leases()
            .filter(|l| l.owner == actor && l.status == mdkg_coord::lease::Status::Active)
            .count()
    }

    /// e2e N2: a refusal of the copy folder leaves no lease. (A local
    /// work node's refusal before any lease is mdkg_api::record::copy's
    /// unit test, and graph_ref_writes' end to end.)
    #[test]
    fn node_edit_refuses_an_unsafe_copy_folder_and_leaves_no_lease() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let elsewhere = clone.dir.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).expect("target");
        std::os::unix::fs::symlink(&elsewhere, clone.dir.join(".mdkg-edit")).expect("link");
        let e = node_edit::edit(&repo, "tester", &task, None, false).expect_err("refused");
        assert!(
            crate::coord::graph_git::has_code(&e, "graph.edit_path_unsafe"),
            "{e:?}"
        );
        assert_eq!(leases_of(&clone, "tester"), 0);
    }

    /// e2e N2: a content save refused after it took the lease fresh
    /// releases it; one under `node edit`'s lease keeps that lease.
    #[test]
    fn node_save_refused_releases_only_a_lease_it_took() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let text = node("todo");
        let stale = Some("0".repeat(40));
        let content = Some((text.as_bytes(), stale.as_deref()));
        node_edit::save(&repo, "other", &task, "save-s1", None, content).expect_err("stale");
        assert_eq!(leases_of(&clone, "other"), 0);
        node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        node_edit::save(&repo, "tester", &task, "save-s2", None, content).expect_err("stale");
        assert_eq!(leases_of(&clone, "tester"), 1);
    }

    /// A save releases only a lease it acquired itself; a lease held before
    /// it started (node edit's, a claim made since an earlier save, a broader
    /// claim) stays held.
    #[test]
    fn a_save_releases_only_a_lease_it_acquired() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let release_all = |actor: &str| {
            let state = clone.store().coordinator().expect("state");
            let ids: Vec<_> = state
                .leases()
                .filter(|l| l.owner == actor && l.status == mdkg_coord::lease::Status::Active)
                .map(|l| l.id.clone())
                .collect();
            for id in ids {
                clone
                    .store()
                    .execute(&Command::Release {
                        owner: actor.into(),
                        lease: id,
                        now: crate::coord::now_ms(),
                    })
                    .expect("release");
            }
        };
        let claim = |scope: &str| {
            clone
                .store()
                .execute(&Command::Claim {
                    owner: "tester".into(),
                    scope: Scope::new(scope),
                    mode: Mode::Exclusive,
                    now: crate::coord::now_ms(),
                    request: None,
                    node: None,
                    branch: None,
                })
                .expect("claim");
        };
        // Unchanged copy: node edit's lease, held before the save, stays.
        node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let saved = node_edit::save(&repo, "tester", &task, "same-1", None, None).expect("save");
        assert_eq!(saved.commit, None);
        assert_eq!(leases_of(&clone, "tester"), 1);
        release_all("tester");
        // A published content save, then its retry by request id: the
        // retry's own fresh lease is released.
        let text = format!("{}\nnotes\n", node("todo"));
        let edited = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let content = Some((text.as_bytes(), edited.preimage.as_deref()));
        let first = node_edit::save(&repo, "tester", &task, "pub-1", None, content).expect("save");
        assert!(first.commit.is_some());
        assert_eq!(leases_of(&clone, "tester"), 0);
        let again = node_edit::save(&repo, "tester", &task, "pub-1", None, content).expect("retry");
        assert_eq!(again.commit, first.commit);
        assert_eq!(leases_of(&clone, "tester"), 0);
        // A claim taken after the save, for new work, survives a retry.
        claim(&task.path);
        let again = node_edit::save(&repo, "tester", &task, "pub-1", None, content).expect("retry");
        assert_eq!(again.commit, first.commit);
        assert_eq!(leases_of(&clone, "tester"), 1);
        release_all("tester");
        // A folder claim covering the node is kept.
        claim(".mdkg/work");
        let task = task_node(&root);
        node_edit::edit(&repo, "tester", &task, None, true).expect("edit");
        node_edit::save(&repo, "tester", &task, "same-2", None, None).expect("save");
        assert_eq!(leases_of(&clone, "tester"), 1);
    }

    /// A replay is read-only even after an intervening save: an edit based on
    /// that later save keeps its record and copy, whether its copy differs
    /// from the replayed save or changes back to it.
    #[test]
    fn a_replay_after_a_later_save_touches_nothing() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let a = format!("{}\nA\n", node("todo"));
        let b = format!("{}\nB\n", node("todo"));
        let task = task_node(&root);
        let e1 = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let r1_content = Some((a.as_bytes(), e1.preimage.as_deref()));
        let r1 = node_edit::save(&repo, "tester", &task, "r1", None, r1_content).expect("r1");
        let task = task_node(&root);
        let e2 = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let r2_content = Some((b.as_bytes(), e2.preimage.as_deref()));
        let r2 = node_edit::save(&repo, "tester", &task, "r2", None, r2_content).expect("r2");
        assert_ne!(r1.commit, r2.commit);
        // An edit based on B, its copy modified.
        let task = task_node(&root);
        let e3 = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let c = format!("{}\nC\n", node("todo"));
        std::fs::write(&e3.copy, &c).expect("write copy");
        // The replay neither renews the edit's lease nor takes one of its
        // own. The store's event head (any lease write, a heartbeat included,
        // appends an event) and its leases are unchanged, whatever the clock
        // says.
        let store_state = || {
            let (state, cursor) = clone.store().coordinator_with_cursor().expect("state");
            let mut all: Vec<_> = state
                .leases()
                .map(|l| (l.id.0.clone(), format!("{:?}", l.status), l.deadline))
                .collect();
            all.sort();
            (cursor, all)
        };
        let before = store_state();
        let again =
            node_edit::save(&repo, "tester", &task, "r1", None, r1_content).expect("replay");
        assert_eq!(again.commit, r1.commit);
        assert_eq!(std::fs::read_to_string(&e3.copy).expect("copy"), c);
        assert_eq!(store_state(), before);
        // Its copy changed back to A: a copy-based replay of r1 still
        // touches nothing.
        std::fs::write(&e3.copy, &a).expect("write copy");
        let again = node_edit::save(&repo, "tester", &task, "r1", None, None).expect("replay");
        assert_eq!(again.commit, r1.commit);
        assert_eq!(std::fs::read_to_string(&e3.copy).expect("copy"), a);
        assert_eq!(store_state(), before);
        // The edit's record survived: its copy saves as a new request.
        let r3 = node_edit::save(&repo, "tester", &task, "r3", None, None).expect("r3");
        assert!(r3.commit.is_some() && r3.commit != r2.commit);
    }

    /// Publishing one node under a folder claim would commit (end) the whole
    /// claim, so it's refused with nothing published; the folder claim and
    /// the copy stay.
    #[test]
    fn a_folder_claim_survives_a_save_in_it() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        clone
            .store()
            .execute(&Command::Claim {
                owner: "tester".into(),
                scope: Scope::new(".mdkg/work"),
                mode: Mode::Exclusive,
                now: crate::coord::now_ms(),
                request: None,
                node: None,
                branch: None,
            })
            .expect("claim");
        let task = task_node(&root);
        let edited = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let text = format!("{}\nnotes\n", node("todo"));
        std::fs::write(&edited.copy, &text).expect("write copy");
        let before = clone.git(&["rev-parse", GRAPH]);
        let e = node_edit::save(&repo, "tester", &task, "f-1", None, None).expect_err("refused");
        assert!(
            e.diagnostic.message.contains(".mdkg/work"),
            "{}",
            e.diagnostic.message
        );
        assert_eq!(clone.git(&["rev-parse", GRAPH]), before);
        assert_eq!(leases_of(&clone, "tester"), 1);
        let state = clone.store().coordinator().expect("state");
        assert!(state.leases().any(|l| l.owner == "tester"
            && l.scope == Scope::new(".mdkg/work")
            && l.status == mdkg_coord::lease::Status::Active));
        assert_eq!(std::fs::read_to_string(&edited.copy).expect("copy"), text);
        let hint = e.diagnostic.hint.as_deref().expect("hint");
        assert!(hint.contains("your copy is kept"), "{hint}");
        // A content save (`--stdin`) has no copy to keep.
        let content = Some((text.as_bytes(), edited.preimage.as_deref()));
        let e = node_edit::save(&repo, "tester", &task, "f-2", None, content).expect_err("refused");
        let hint = e.diagnostic.hint.as_deref().expect("hint");
        assert!(hint.contains("nothing was saved"), "{hint}");
        assert_eq!(clone.git(&["rev-parse", GRAPH]), before);
        assert_eq!(leases_of(&clone, "tester"), 1);
    }

    /// A replay of a published save leaves an edit begun after it alone: its
    /// record and modified copy stay, and saving that copy under a new
    /// request id publishes it.
    #[test]
    fn a_replay_leaves_a_later_edit_alone() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let text = format!("{}\nfirst\n", node("todo"));
        let edited = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let content = Some((text.as_bytes(), edited.preimage.as_deref()));
        let first = node_edit::save(&repo, "tester", &task, "r1", None, content).expect("save");
        assert!(first.commit.is_some());
        // A later edit, its copy modified.
        let task = task_node(&root);
        let later = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let newer = format!("{}\nfirst\nsecond\n", node("todo"));
        std::fs::write(&later.copy, &newer).expect("write copy");
        // The delayed retry of r1 returns its receipt and changes nothing.
        let again = node_edit::save(&repo, "tester", &task, "r1", None, content).expect("retry");
        assert_eq!(again.commit, first.commit);
        assert_eq!(std::fs::read_to_string(&later.copy).expect("copy"), newer);
        assert_eq!(leases_of(&clone, "tester"), 1);
        let second = node_edit::save(&repo, "tester", &task, "r2", None, None).expect("save copy");
        assert!(second.commit.is_some() && second.commit != first.commit);
    }

    #[test]
    fn node_save_publishes_the_copy_and_removes_it() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let dir = clone.dir.join("scratch");
        std::fs::create_dir_all(&dir).expect("dir");
        let edited = node_edit::edit(&repo, "tester", &task, Some(&dir), false).expect("edit");
        assert!(edited.copy.starts_with(&dir));
        let body = format!("{}\nprogress notes\n", node("todo"));
        std::fs::write(&edited.copy, &body).expect("notes");
        let before = clone.tip();
        let saved =
            node_edit::save(&repo, "tester", &task, "save-1", Some(&dir), None).expect("save");
        let tip = clone.tip();
        assert_ne!(tip, before);
        assert_eq!(saved.commit.as_deref(), Some(tip.as_str()));
        assert!(
            clone
                .git(&["show", &format!("{tip}:{}", leaf())])
                .contains("progress notes")
        );
        assert!(!edited.copy.exists());
        assert!(
            std::fs::read_to_string(root.join(leaf()))
                .expect("cache")
                .contains("progress notes")
        );
    }

    #[test]
    fn node_save_is_refused_as_stale_and_keeps_the_copy() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        // The default folder, then a `--dir` one: the hint's recovery command
        // names that folder.
        let custom = clone.dir.join("edits");
        std::fs::create_dir_all(&custom).expect("edit folder");
        for (round, dir) in [(0, None), (1, Some(custom.as_path()))] {
            let edited = node_edit::edit(&repo, "tester", &task, dir, true).expect("edit");
            std::fs::write(&edited.copy, format!("{}\nmine\n", node("todo"))).expect("notes");
            // Someone publishes a change to the node meantime (as a sync
            // would).
            let writer = bound().expect("bound").writer().expect("writer");
            writer
                .write(&refwrite::Request {
                    id: format!("other-{round}"),
                    base: Some(writer.snapshot().expect("tip")),
                    changes: vec![refwrite::Change::Put {
                        path: leaf(),
                        bytes: node(["blocked", "todo"][round]).into_bytes(),
                    }],
                    message: "sync".into(),
                    trailers: vec![],
                })
                .expect("other write");
            let tip = clone.tip();
            let e = node_edit::save(&repo, "tester", &task, &format!("save-{round}"), dir, None)
                .expect_err("stale");
            assert!(
                crate::coord::graph_git::has_code(&e, "graph.write_stale"),
                "{e:?}"
            );
            // A conflict, re-read and retry (exit 5), not a failure (4).
            assert_eq!(e.exit_code(), 5, "{e:?}");
            // The hint says to move the edits out before `--discard`
            // overwrites the copy, names it, and gives the whole command:
            // root, actor, node and folder (e2e UX).
            let hint = e.diagnostic.hint.as_deref().expect("hint");
            assert!(hint.contains("move your edits out of it first"), "{hint}");
            assert!(
                hint.contains(&*edited.copy.file_name().expect("name").to_string_lossy()),
                "{hint}"
            );
            assert!(
                hint.contains(&format!("--as=tester node edit {} ", task.id)),
                "{hint}"
            );
            assert!(hint.contains(" --discard`"), "{hint}");
            assert_eq!(
                hint.contains(&format!("--dir={}", custom.display())),
                dir.is_some(),
                "{hint}"
            );
            assert_eq!(clone.tip(), tip);
            assert!(
                std::fs::read_to_string(&edited.copy)
                    .expect("copy")
                    .contains("mine")
            );
        }
    }

    #[test]
    fn node_save_takes_content_with_its_preimage() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let body = format!("{}\nfrom MCP\n", node("todo"));
        // Content alone carries no preimage: refused.
        let e = node_edit::save(
            &repo,
            "tester",
            &task,
            "save-3",
            None,
            Some((body.as_bytes(), None)),
        )
        .expect_err("no preimage");
        assert!(e.diagnostic.message.contains("preimage"), "{e:?}");
        // The preimage the content was based on.
        let pre = clone.git(&["rev-parse", &format!("{GRAPH}:{}", leaf())]);
        node_edit::save(
            &repo,
            "tester",
            &task,
            "save-3",
            None,
            Some((body.as_bytes(), Some(pre.as_str()))),
        )
        .expect("save");
        assert!(
            clone
                .git(&["show", &format!("{GRAPH}:{}", leaf())])
                .contains("from MCP")
        );
        assert!(!clone.dir.join(".mdkg-edit").join(leaf()).exists());
        // Content based on a preimage the graph has moved past is stale.
        let later = format!("{}\nlater\n", node("todo"));
        let e = node_edit::save(
            &repo,
            "tester",
            &task,
            "save-4",
            None,
            Some((later.as_bytes(), Some(pre.as_str()))),
        )
        .expect_err("stale");
        assert!(
            crate::coord::graph_git::has_code(&e, "graph.write_stale"),
            "{e:?}"
        );
    }

    #[test]
    fn a_crash_between_copy_and_record_fails_closed() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        // An unmodified copy of A.
        let first = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        // Nothing but the copy sits beside it: the preimage is mdkg's own.
        let beside: Vec<_> = std::fs::read_dir(first.copy.parent().expect("parent"))
            .expect("dir")
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(beside.len(), 1, "{beside:?}");
        // The graph moves to B.
        let writer = bound().expect("bound").writer().expect("writer");
        writer
            .write(&refwrite::Request {
                id: "move".into(),
                base: Some(writer.snapshot().expect("tip")),
                changes: vec![refwrite::Change::Put {
                    path: leaf(),
                    bytes: node("blocked").into_bytes(),
                }],
                message: "sync".into(),
                trailers: vec![],
            })
            .expect("move");
        unbind();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        // A refresh wrote B to the copy, then crashed before its record:
        // the record still says A.
        std::fs::write(&first.copy, node("blocked")).expect("copy B");
        let again = node_edit::edit(&repo, "tester", &task, None, false).expect("again");
        assert!(again.kept, "a copy the record doesn't describe is kept");
        assert_eq!(again.preimage, first.preimage, "with the old preimage");
        // Saving it can't pass as current: refused as stale.
        let tip = clone.tip();
        let e = node_edit::save(&repo, "tester", &task, "save-5", None, None).expect_err("stale");
        assert!(
            crate::coord::graph_git::has_code(&e, "graph.write_stale"),
            "{e:?}"
        );
        assert_eq!(clone.tip(), tip);
    }

    #[test]
    fn a_save_reusing_a_request_id_keeps_the_newer_copy() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let repo = crate::coord::Repo::open(&root).expect("repo");
        let task = task_node(&root);
        let first = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let saved = format!("{}\nfirst save\n", node("todo"));
        std::fs::write(&first.copy, &saved).expect("notes");
        let one = node_edit::save(&repo, "tester", &task, "save-r", None, None).expect("save");
        // A retry of that same save (same id, same bytes) is the receipt.
        let pre = first.preimage.clone().expect("preimage");
        let again = node_edit::save(
            &repo,
            "tester",
            &task,
            "save-r",
            None,
            Some((saved.as_bytes(), Some(pre.as_str()))),
        )
        .expect("retry");
        assert_eq!(again.commit, one.commit);
        // Edited again, then saved under the used id: refused, nothing
        // applied, and the newer copy and its record kept.
        let second = node_edit::edit(&repo, "tester", &task, None, false).expect("edit");
        let newer = format!("{}\nnewer notes\n", node("todo"));
        std::fs::write(&second.copy, &newer).expect("newer");
        let tip = clone.tip();
        let e = node_edit::save(&repo, "tester", &task, "save-r", None, None).expect_err("reused");
        assert!(has_code(&e, "graph.request_reused"), "{e:?}");
        assert_eq!(clone.tip(), tip);
        assert_eq!(std::fs::read_to_string(&second.copy).expect("kept"), newer);
        // The record is kept too: a save with a fresh id publishes it.
        node_edit::save(&repo, "tester", &task, "save-r2", None, None).expect("fresh id");
        assert!(
            clone
                .git(&["show", &format!("{GRAPH}:{}", leaf())])
                .contains("newer notes")
        );
    }

    /// Every `graph.*` or `coord.*` code the lane's files name is in the
    /// registry, so none reaches the `io.git_failed` fallback.
    #[test]
    fn every_code_named_is_registered() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for file in [
            "graph_git.rs",
            "../../mdkg-api/src/leases/bind.rs",
            "../../mdkg-api/src/record/copy.rs",
            "coord.rs",
            "init.rs",
            "read.rs",
            "anchor.rs",
            "../../mdkg-api/src/work/mod.rs",
            "../../mdkg-api/src/work/plan.rs",
        ] {
            let text = std::fs::read_to_string(src.join(file)).expect("source");
            for (i, _) in text.match_indices('"') {
                let rest = &text[i + 1..];
                let Some(end) = rest.find('"') else { continue };
                let word = &rest[..end];
                let named = (word.starts_with("graph.") || word.starts_with("coord."))
                    && word.len() > 6
                    && word
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_');
                if named && !word.ends_with(".rs") && !word.ends_with(".sqlite") {
                    assert!(
                        Code::parse(word).is_some(),
                        "{file}: {word} isn't registered"
                    );
                }
            }
        }
    }

    /// The kernel's anchor write, as `goal done` runs it: the command's
    /// bound ref mode and effects (its injected fault included).
    fn anchor(root: &Path, store: &mut Store) -> Result<(), GraphError> {
        let mode = for_root(root);
        with_effects(|fx| {
            mdkg_api::record::anchor::write(
                root,
                mode.as_deref(),
                store,
                false,
                "mdkg",
                crate::coord::now_ms(),
                fx,
            )
        })
        .map(drop)
    }

    /// A stale anchor intent at the chain's seq (the graph changed the
    /// anchor after the intent was recorded, and no record came since)
    /// doesn't refuse every rerun: the retry adds the graph's tip to the
    /// request id, and that publishes.
    #[test]
    fn a_stale_anchor_intent_at_the_same_seq_retries_with_the_tip() {
        let clone = Clone::new();
        let root = bind(&clone.dir).expect("bind").expect("ref mode");
        let mut store = clone.store();
        claim(&mut store);
        {
            let _fault = FaultAfter::set("recorded");
            anchor(&root, &mut store).expect_err("fault");
        }
        let journal = Journal::open(&clone.dir.join(".git")).expect("journal");
        let pending = journal.pending().expect("pending");
        assert_eq!(pending.len(), 1, "{pending:?}");
        let first = pending[0].id().to_owned();
        let (store_id, _) = first
            .strip_prefix("anchor-")
            .and_then(|r| r.rsplit_once('-'))
            .expect("anchor-<store>-<seq>");
        let rel = format!("{}/{store_id}.json", mdkg_api::chain::ANCHOR_DIR);
        // The graph changes the anchor meantime, to a valid one (the same
        // anchor at another time, canonical, as another clone's would be):
        // the intent is stale.
        let prepared = clone.git(&["show", &format!("{}:{rel}", pending[0].prepared.commit)]);
        let mut value: serde_json::Value = serde_json::from_str(&prepared).expect("anchor");
        value["ts"] = "2026-01-01T00:00:00.000Z".into();
        let foreign = format!("{}\n", serde_json::to_string(&value).expect("json"));
        assert_ne!(foreign.trim_end(), prepared.trim_end());
        let writer = bound().expect("bound").writer().expect("writer");
        writer
            .write(&refwrite::Request {
                id: "elsewhere".into(),
                base: Some(writer.snapshot().expect("tip")),
                changes: vec![refwrite::Change::Put {
                    path: rel.clone(),
                    bytes: foreign.clone().into_bytes(),
                }],
                message: "another anchor".into(),
                trailers: vec![],
            })
            .expect("other write");
        let tip = clone.tip();
        anchor(&root, &mut store).expect("retried");
        let after = clone.tip();
        assert_ne!(after, tip, "published under the new id");
        let text = clone.git(&["show", &format!("{after}:{rel}")]);
        assert_ne!(text, foreign.trim_end(), "{text}");
        assert!(
            clone
                .git(&["log", "-1", "--format=%B", &after])
                .contains("anchor"),
            "{after}"
        );
        // The stale one is kept for recovery, as before.
        assert!(journal.load(&first).expect("load").is_some());
    }

    /// Fails the write path after `step`, on this thread, while held.
    struct FaultAfter;
    impl FaultAfter {
        fn set(step: &'static str) -> Self {
            FAIL_AFTER.with(|f| *f.borrow_mut() = Some(step));
            Self
        }
    }
    impl Drop for FaultAfter {
        fn drop(&mut self) {
            FAIL_AFTER.with(|f| *f.borrow_mut() = None);
        }
    }
}
