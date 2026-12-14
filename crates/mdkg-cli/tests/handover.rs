//! Handover through installed checkout graphs, the shared coordinator, and
//! the actual recipient's CLI. Every repository and home is disposable.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use mdkg_coord_sqlite::mail::{DecisionGrant, Outgoing, Retention, To};
use mdkg_format::Digest;
use serde_json::{Value, json};

mod common;

const OUTGOING: &str = "orch-outgoing";
const INCOMING: &str = "orch-incoming";
const ROLE: &str = "role:orchestrator";
const ACTIVE: &str = "goal-01920000-0000-7000-8000-000000000001";
const TIE: &str = "goal-01920000-0000-7000-8000-000000000002";
const LOWER: &str = "goal-01920000-0000-7000-8000-000000000003";
const DONE: &str = "goal-01920000-0000-7000-8000-000000000004";
const ARCHIVED: &str = "goal-01920000-0000-7000-8000-000000000005";
const DECISION: &str = "dec-01920000-0000-7000-8000-000000000006";
const RULE: &str = "rule-01920000-0000-7000-8000-000000000007";

struct Fixture {
    dir: PathBuf,
    notes: PathBuf,
    summaries: PathBuf,
    cli_name: &'static str,
    live_stores: RefCell<Vec<rusqlite::Connection>>,
    /// Extra environment for every mdkg invocation.
    env: RefCell<Vec<(&'static str, String)>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.live_stores.get_mut().clear();
        fs::remove_dir_all(&self.dir).ok();
    }
}

impl Fixture {
    fn new() -> Self {
        let dir = fs::canonicalize(common::temp::dir("mdkg-handover")).expect("scratch");
        let fixture = Self {
            notes: dir.join("notes"),
            summaries: dir.join("summaries"),
            cli_name: mdkg_format::program::DEFAULT,
            live_stores: RefCell::default(),
            env: RefCell::default(),
            dir,
        };
        for path in [
            &fixture.notes,
            &fixture.summaries,
            &fixture.dir.join("home"),
        ] {
            fs::create_dir_all(path).expect("fixture directory");
        }
        fs::write(
            fixture.summaries.join("next.md"),
            "- Verify the first job.\n",
        )
        .expect("first jobs");
        fixture
    }

    fn command(&self, program: &str) -> Command {
        let mut command = Command::new(program);
        let home = self.dir.join("home");
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Handover Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Handover Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
        command
    }

    fn forbid_git_children(&self) {
        use std::os::unix::fs::PermissionsExt;
        let dir = self.dir.join("probe");
        fs::create_dir_all(&dir).expect("create Git probe directory");
        let git = dir.join("git");
        fs::write(
            &git,
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$HANDOVER_GIT_LOG\"\nexit 77\n",
        )
        .expect("write Git spawn probe");
        fs::set_permissions(&git, fs::Permissions::from_mode(0o755))
            .expect("make Git probe executable");
    }

    fn assert_no_git_children(&self) {
        let calls = fs::read_to_string(self.dir.join("git-spawns")).unwrap_or_default();
        assert!(
            calls.is_empty(),
            "Git children during handover or orient: {calls}"
        );
    }

    fn git(&self, repo: &Path, args: &[&str]) -> String {
        let output = self
            .command("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .expect("git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout)
            .expect("git output")
            .trim()
            .to_owned()
    }

    fn cli(&self, repo: &Path, actor: &str, args: &[&str], fault: Option<&str>) -> Output {
        let mut command = self.command(env!("CARGO_BIN_EXE_mdkg"));
        command
            .arg0(self.cli_name)
            .current_dir(repo)
            .arg("--root")
            .arg(repo)
            .args(["--as", actor])
            .args(args);
        let handover_or_orient = args
            .first()
            .is_some_and(|arg| matches!(*arg, "handover" | "orient"));
        if handover_or_orient {
            // The identity given to the fixture's own `git` isn't the
            // caller's: a checkpoint commits as the repository's config
            // unless a test sets it explicitly through `self.env`.
            for var in [
                "GIT_AUTHOR_NAME",
                "GIT_AUTHOR_EMAIL",
                "GIT_COMMITTER_NAME",
                "GIT_COMMITTER_EMAIL",
            ] {
                command.env_remove(var);
            }
        }
        for (key, value) in self.env.borrow().iter() {
            command.env(key, value);
        }
        if handover_or_orient {
            let probe = self.dir.join("probe");
            if probe.is_dir() {
                let path = std::env::join_paths(std::iter::once(probe).chain(
                    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
                ))
                .expect("prepend Git probe to PATH");
                command
                    .env("PATH", path)
                    .env("HANDOVER_GIT_LOG", self.dir.join("git-spawns"));
            }
        }
        if let Some(fault) = fault {
            command.env("MDKG_FAIL_AFTER", fault);
        }
        command.output().expect("mdkg")
    }

    fn run(&self, repo: &Path, actor: &str, args: &[&str]) -> (bool, Value) {
        self.run_with(repo, actor, args, None)
    }

    fn run_with(
        &self,
        repo: &Path,
        actor: &str,
        args: &[&str],
        fault: Option<&str>,
    ) -> (bool, Value) {
        let mut argv = args.to_vec();
        argv.push("--json");
        let output = self.cli(repo, actor, &argv, fault);
        let envelope: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|e| panic!("{argv:?}: {e}: {output:?}"));
        if let Some(id @ ("mdkg.handover.v1" | "mdkg.orient.v1")) = envelope["schema"].as_str() {
            use mdkg_api::handover::{HandoverData, OrientData};
            let schema = if id == "mdkg.orient.v1" {
                mdkg_api::envelope::schema::<OrientData>(id)
            } else {
                mdkg_api::envelope::schema::<HandoverData>(id)
            };
            let mut errors = Vec::new();
            let schema = serde_json::to_value(schema).expect("schema JSON");
            common::check(&schema, &schema, &envelope, "$", &mut errors);
            assert!(errors.is_empty(), "{errors:?}");
        }
        let success = output.status.success();
        assert_eq!(envelope["ok"], success, "{argv:?}: {envelope}");
        (success, envelope)
    }

    fn ok(&self, repo: &Path, actor: &str, args: &[&str]) -> Value {
        let (success, envelope) = self.run(repo, actor, args);
        assert!(success, "{args:?}: {envelope}");
        envelope["data"].clone()
    }

    fn repo(&self, relative: &str, goals: bool) -> PathBuf {
        let repo = self.install_repo(relative, goals);
        self.live_stores
            .borrow_mut()
            .push(common::hold_store(&store(&repo)));
        repo
    }

    fn repo_without_store(&self, relative: &str, goals: bool) -> PathBuf {
        let repo = self.install_repo(relative, goals);
        // Install initializes a coordinator. Model a clone whose
        // coordinator has never been opened.
        match fs::remove_file(store(&repo)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("remove fixture store: {e}"),
        }
        repo
    }

    fn install_repo(&self, relative: &str, goals: bool) -> PathBuf {
        let repo = self.dir.join(relative);
        fs::create_dir_all(&repo).expect("repository directory");
        common::test_git::init(&repo, "main");
        self.ok(&repo, OUTGOING, &["init", "--work", "shared"]);
        if goals {
            fs::create_dir_all(repo.join(".mdkg/work")).expect("work nodes");
            for (id, title, priority, status) in [
                (ACTIVE, "Winning active goal", 2, "todo"),
                (TIE, "Another tied goal", 2, "todo"),
                (LOWER, "Lower priority goal", 5, "todo"),
                (DONE, "Finished goal", 1, "done"),
                (ARCHIVED, "Archived goal", 1, "archived"),
            ] {
                fs::write(
                    repo.join(format!(".mdkg/work/{id}.md")),
                    node(
                        id, "goal", title,
                        &format!(
                            "status: {status}\npriority: {priority}\ngoal_state: active\ngoal_condition: Complete the work\n"
                        ),
                        &format!("Live objective for {title}."),
                    ),
                )
                .expect("goal");
            }
        }
        fs::create_dir_all(repo.join(".mdkg/agents")).expect("agents");
        fs::write(
            repo.join(".mdkg/agents/fixture-worker.json"),
            json!({
                "schema": "mdkg.agent.v1",
                "harness": "codex",
                "role": "worker",
                "reports_to": OUTGOING,
                "mode": "auto",
            })
            .to_string(),
        )
        .expect("committed coordinator authority");
        self.git(&repo, &["add", ".mdkg"]);
        self.git(&repo, &["commit", "-qm", "fixture graph"]);
        self.ok(&repo, OUTGOING, &["install"]);
        assert!(graph(&repo).join(".mdkg").is_dir());
        self.summary(
            &repo,
            &format!("# Brief for {}\n\nDurable summary body.\n", name(&repo)),
        );
        repo
    }

    fn summary_path(&self, repo: &Path) -> PathBuf {
        self.summaries.join(format!("{}.md", name(repo)))
    }

    fn summary(&self, repo: &Path, text: &str) {
        fs::write(self.summary_path(repo), text).expect("summary");
    }

    fn handover(&self, root: &Path, repos: &[&Path], flags: &[&str]) -> (bool, Value) {
        self.handover_with(root, repos, flags, None)
    }

    fn handover_with(
        &self,
        root: &Path,
        repos: &[&Path],
        flags: &[&str],
        fault: Option<&str>,
    ) -> (bool, Value) {
        let mut args = vec!["handover", "--to", INCOMING, "--notes", path(&self.notes)];
        for repo in repos {
            args.extend(["--repo", path(repo)]);
        }
        args.extend(flags);
        args.push(path(&self.summaries));
        self.run_with(root, OUTGOING, &args, fault)
    }

    fn claim(&self, repo: &Path, actor: &str, scope: &str) -> Value {
        self.ok(repo, actor, &["claim", scope])["lease"].clone()
    }

    fn lease(&self, repo: &Path, scope: &str) -> Option<Value> {
        self.ok(repo, OUTGOING, &["status", "--no-observe"])["leases"]
            .as_array()
            .expect("leases")
            .iter()
            .find(|lease| lease["scope"] == scope && lease["status"] == "active")
            .cloned()
    }

    fn head(&self, repo: &Path) -> String {
        self.git(repo, &["rev-parse", "HEAD"])
    }

    fn graph_clean(&self, repo: &Path) {
        assert_eq!(self.git(&graph(repo), &["status", "--porcelain=v1"]), "");
        assert_eq!(
            self.git(repo, &["status", "--porcelain=v1", "--", ".mdkg"]),
            ""
        );
    }

    fn markdown(&self, repo: &Path, actor: &str, flags: &[&str]) -> String {
        let mut args = vec!["orient"];
        args.extend(flags);
        let data = self.ok(repo, actor, &args);
        field(&data, "markdown").to_owned()
    }
}

fn path(path: &Path) -> &str {
    path.to_str().expect("UTF-8 fixture path")
}

fn name(repo: &Path) -> &str {
    repo.file_name()
        .and_then(|name| name.to_str())
        .expect("repository name")
}

fn graph(repo: &Path) -> PathBuf {
    repo.join(".worktrees/graph")
}

fn store(repo: &Path) -> PathBuf {
    repo.join(".git/mdkg/coord.sqlite")
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key}: {value}"))
}

fn rows(envelope: &Value) -> &[Value] {
    envelope["data"]["repositories"]
        .as_array()
        .expect("repository receipts")
}

fn node(id: &str, kind: &str, title: &str, extra: &str, body: &str) -> String {
    format!(
        "---\nid: {id}\ntype: {kind}\ntitle: {title}\n{extra}created: 2024-07-01T00:00:00.000Z\nupdated: 2024-07-01T00:00:00.000Z\n---\n\n{body}\n"
    )
}

fn published_checkpoint(f: &Fixture, repo: &Path, id: &str) -> String {
    // In a registered checkout, this ref is the authoritative graph
    // commit even if main and other code checkouts have not synced.
    let graph = graph(repo);
    let commit = f.head(&graph);
    let expected_id = format!("id: {id}");
    let files = f.git(
        &graph,
        &["ls-tree", "-r", "--name-only", &commit, ".mdkg/work"],
    );
    files
        .lines()
        .filter(|file| file.contains("/checkpoint-"))
        .map(|file| f.git(&graph, &["show", &format!("{commit}:{file}")]))
        .find(|text| text.lines().any(|line| line == expected_id))
        .unwrap_or_else(|| panic!("{id} was not committed at {commit} in {}", graph.display()))
}

/// Compare paths and raw bytes without dumping pages of binary data on
/// failure. SQLite may touch a WAL reader slot, so track SHM presence only.
type Contents = BTreeMap<PathBuf, Option<(usize, Digest)>>;

fn contents(dir: &Path) -> Contents {
    fixture_tree(dir, |path| {
        if path.file_name()?.to_string_lossy().ends_with("-shm") {
            return None;
        }
        let data = fs::read(path).expect("file");
        Some((data.len(), Digest::of_bytes(&data)))
    })
}

fn fixture_tree(root: &Path, file: impl Fn(&Path) -> Option<(usize, Digest)>) -> Contents {
    let mut snapshot = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).expect("fixture directory") {
            let entry = entry.expect("directory entry");
            let path = entry.path();
            let kind = entry.file_type().expect("file type");
            let bytes = if kind.is_file() { file(&path) } else { None };
            snapshot.insert(path.strip_prefix(root).expect("relative").to_owned(), bytes);
            if kind.is_dir() {
                dirs.push(path);
            }
        }
    }
    snapshot
}

fn handoff_count(repo: &Path) -> i64 {
    rusqlite::Connection::open_with_flags(store(repo), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open store")
        .query_row(
            "SELECT COUNT(*) FROM msg_messages WHERE kind = 'handoff'",
            [],
            |row| row.get(0),
        )
        .expect("handoff count")
}

fn diagnostic_mentions(envelope: &Value, expected: &str) {
    let diagnostics = envelope["diagnostics"].to_string();
    assert!(
        diagnostics.contains(expected),
        "missing {expected}: {envelope}"
    );
}

#[test]
fn a_preview_and_multi_repo_handover_reach_the_named_recipient() {
    let f = Fixture::new();
    let first = f.repo("actual kernel", true);
    let second = f.repo("actual-desktop", true);
    let repos: [&Path; 2] = [&first, &second];
    let leases = repos.map(|repo| f.claim(repo, OUTGOING, ROLE));
    f.claim(&first, OUTGOING, "role:unrelated");

    let state = |repo: &Path| (f.head(&graph(repo)), contents(&repo.join(".git/mdkg")));
    let before = repos.map(state);
    let (success, preview) = f.handover(&first, &repos, &["--dry-run"]);
    assert!(success, "{preview}");
    assert_eq!(preview["data"]["recipient"], INCOMING);
    assert_eq!(preview["data"]["dry_run"], true);
    assert_eq!(rows(&preview).len(), 2);
    for ((repo, row), lease) in repos.into_iter().zip(rows(&preview)).zip(leases) {
        assert_eq!(row["repo"], path(repo));
        assert_eq!(row["title"], format!("Brief for {}", name(repo)));
        assert_eq!(row["prior_pin"], Value::Null);
        assert_eq!(row["release"], "pending", "{row}");
        assert_eq!(row["role_lease"], lease["id"]);
    }
    let after = repos.map(state);
    assert_eq!(before, after, "dry run changed graph or coordinator state");
    assert!(contents(&f.notes).is_empty());

    let (success, handover) = f.handover(&first, &repos, &[]);
    assert!(success, "{handover}");
    assert!(!field(&handover["data"], "request_id").is_empty());
    let note_path = Path::new(field(&handover["data"], "note"));
    assert!(note_path.starts_with(&f.notes));
    let note = fs::read_to_string(note_path).expect("start note");
    assert!(note.contains("Verify the first job."), "{note}");
    assert!(
        note.contains("orient") && note.contains("claim role:orchestrator"),
        "{note}"
    );
    assert_eq!(rows(&handover).len(), 2);
    for (repo, row) in repos.into_iter().zip(rows(&handover)) {
        assert_eq!(row["repo"], path(repo));
        let id = field(row, "checkpoint");
        assert_eq!(row["pin"], id);
        assert_eq!(row["release"], "released");
        assert!(
            note.contains(id) && note.contains(path(repo)) && note.contains(field(row, "title"))
        );

        let checkpoint = published_checkpoint(&f, repo, id);
        for expected in [
            "type: checkpoint",
            "kind: handoff",
            "status: done",
            "priority: 9",
            "handover",
            "checkpoint",
            "orchestrator",
            "Durable summary body.",
        ] {
            assert!(
                checkpoint.contains(expected),
                "missing {expected}: {checkpoint}"
            );
        }
        f.graph_clean(repo);
        assert!(f.lease(repo, ROLE).is_none());

        let inbox = f.ok(
            repo,
            INCOMING,
            &["msg", "inbox", "--kind", "handoff", "--no-mark"],
        );
        let messages = inbox["messages"].as_array().expect("recipient inbox");
        assert_eq!(messages.len(), 1, "{inbox}");
        let message = &messages[0];
        assert_eq!(message["messageId"], row["message_id"]);
        assert_eq!(message["sender"], OUTGOING);
        assert_eq!(message["kind"], "handoff");
        let before = state(repo);
        let dated = f.markdown(repo, INCOMING, &[]);
        assert!(
            dated.contains(id) && dated.contains("Durable summary body."),
            "{dated}"
        );
        let stored = note_path
            .parent()
            .expect("pack folder")
            .join(format!("pack-{}.md", name(repo)));
        let saved = fs::read(stored).expect("dated pack bytes");
        assert!(
            saved == dated.as_bytes(),
            "saved and JSON orientation packs differ for {}",
            repo.display()
        );
        let (authorized, error) = f.run(repo, "unrelated-reader", &["orient"]);
        assert!(!authorized, "{error}");
        let plain = f.cli(repo, INCOMING, &["orient"], None);
        assert!(plain.status.success(), "{plain:?}");
        assert!(
            plain.stdout == saved,
            "text orientation changed pack bytes for {}",
            repo.display()
        );
        assert_eq!(
            before,
            state(repo),
            "orientation wrote to {}",
            repo.display()
        );
        assert!(
            message["parts"]
                .as_array()
                .expect("message parts")
                .iter()
                .any(|p| p["text"] == dated),
            "recipient received a different pack: {message}"
        );
        assert_eq!(message["nodes"], json!([id]), "mail has no checkpoint link");
    }
    assert_eq!(
        f.lease(&first, "role:unrelated").expect("unrelated lease")["owner"],
        OUTGOING
    );

    // A subsequent handover defaults to the root and chains from its
    // previous pin. Both pins and packs stay visible across worktrees.
    let old = field(&rows(&handover)[0], "checkpoint");
    f.claim(&first, OUTGOING, ROLE);
    f.summary(&first, "# Follow-on handover\n\nNew summary body.\n");
    let (success, again) = f.handover(&graph(&first), &[], &[]);
    assert!(success, "{again}");
    let row = &rows(&again)[0];
    assert_eq!(row["prior_pin"], old);
    assert_ne!(row["checkpoint"], old);
    let id = field(row, "checkpoint");
    assert!(published_checkpoint(&f, &first, id).contains(&format!("refs: [{old}]")));
    let worker = f.dir.join("other checkout");
    f.git(
        &first,
        &["worktree", "add", "-qb", "other", path(&worker), "main"],
    );
    let linked = f.markdown(&worker, INCOMING, &[]);
    assert!(linked.contains(id) && linked.contains(old));
    assert!(linked.contains("Durable summary body."));
    assert!(f.markdown(&first, INCOMING, &["--live"]).contains(id));
    let explicit = f.markdown(&first, INCOMING, &["--goal", LOWER]);
    assert!(
        explicit.contains(LOWER) && !explicit.contains(id),
        "{explicit}"
    );
}

fn pin(repo: &Path) -> PathBuf {
    repo.join(".git/mdkg/handovers/pin.json")
}

#[test]
fn retry_keeps_the_original_program_in_both_start_note_commands() {
    let mut f = Fixture::new();
    let repo = f.repo("kernel", true);
    for (writer, reader, legacy) in [("mdkg-beta", "mdkg", false), ("mdkg", "mdkg-beta", true)] {
        f.cli_name = writer;
        f.claim(&repo, OUTGOING, ROLE);
        let (success, handover) = f.handover(&repo, &[], &[]);
        assert!(success, "{handover}");
        let data = &handover["data"];
        let request = field(data, "request_id");
        let note_path = Path::new(field(data, "note"));
        let note = fs::read_to_string(note_path).expect("start note");
        let root = mdkg_format::shell::quote_posix(path(&repo));
        for command in ["orient", "claim role:orchestrator"] {
            assert!(
                note.contains(&format!(
                    "`{writer} --root {root} {command} --as={INCOMING}`"
                )),
                "{note}"
            );
        }
        if legacy {
            let journal_path = pin(&repo).with_file_name(format!("request-{request}.json"));
            let mut journal: Value =
                serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
            journal.as_object_mut().unwrap().remove("program");
            fs::write(journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
        }
        f.cli_name = reader;
        let (success, replay) = f.handover(&repo, &[], &["--request-id", request]);
        assert!(success, "{replay}");
        assert_eq!(data, &replay["data"]);
        assert_eq!(note, fs::read_to_string(note_path).unwrap());
    }
}

#[test]
fn preflight_rejects_bad_inputs_before_any_destination_changes() {
    let f = Fixture::new();
    let first = f.repo("first", true);
    let second = f.repo("second", true);
    let repos: [&Path; 2] = [&first, &second];
    f.claim(&first, OUTGOING, ROLE);
    let unchanged = |expected: &str| {
        let state = |repo: &Path| (f.head(&graph(repo)), contents(&repo.join(".git/mdkg")));
        let before = repos.map(state);
        let (success, error) = f.handover(&first, &repos, &[]);
        assert!(!success, "{error}");
        diagnostic_mentions(&error, expected);
        assert_eq!(before, repos.map(state), "preflight wrote with {expected}");
        assert!(contents(&f.notes).is_empty());
    };
    unchanged("second");
    f.claim(&second, "other-owner", ROLE);
    unchanged("second");
    f.ok(&second, "other-owner", &["release", ROLE]);
    f.claim(&second, OUTGOING, ROLE);
    fs::remove_file(f.summary_path(&second)).expect("remove summary");
    unchanged("second.md");
    for wrong in [
        "Not a title\n",
        "# \n\nMissing title\n",
        "# A title\n\nUnresolved {KEY}\n",
    ] {
        f.summary(&second, wrong);
        unchanged("second.md");
    }
    f.summary(&second, "# A title\n\nComplete summary.\n");
    fs::create_dir_all(pin(&second).parent().expect("pin folder")).expect("pin folder");
    fs::write(pin(&second), "non-JSON pin\n").expect("corrupt pin");
    unchanged("second");
    fs::remove_file(pin(&second)).expect("remove corrupt pin");

    #[cfg(unix)]
    {
        let leaf = pin(&second);
        let folder = leaf.parent().expect("pin folder");
        let missing = f.dir.join("missing-pin-target");
        for link in [leaf.as_path(), folder] {
            if link == folder {
                fs::remove_dir(folder).expect("remove pin folder");
            }
            std::os::unix::fs::symlink(&missing, link).expect("dangling pin link");
            unchanged("pin.json");
            let (success, error) = f.run(&second, INCOMING, &["orient"]);
            assert!(!success, "{error}");
            diagnostic_mentions(&error, "pin.json");
            assert_eq!(fs::read_link(link).expect("preserved link"), missing);
            assert!(!missing.exists());
            fs::remove_file(link).expect("remove dangling pin link");
        }
    }

    for recipient in ["bad/recipient", OUTGOING] {
        let (success, error) = f.run(
            &first,
            OUTGOING,
            &[
                "handover",
                "--to",
                recipient,
                "--notes",
                path(&f.notes),
                path(&f.summaries),
            ],
        );
        assert!(!success, "{error}");
        diagnostic_mentions(&error, "--to");
    }
    fs::write(f.summaries.join("next.md"), "Review {KEY} first.").unwrap();
    unchanged("next.md");
    fs::write(f.summaries.join("next.md"), "Review first.").unwrap();
    let missing_notes = f.dir.join("missing-notes");
    let (success, refusal) = f.run(
        &first,
        OUTGOING,
        &[
            "handover",
            "--to",
            INCOMING,
            "--notes",
            path(&missing_notes),
            path(&f.summaries),
        ],
    );
    assert!(!success, "{refusal}");
    diagnostic_mentions(&refusal, "missing-notes");
    assert!(!missing_notes.exists());
    let ambiguous = f.repo("other/second", true);
    let (success, error) = f.handover(&first, &[&second, &ambiguous], &["--dry-run"]);
    assert!(!success, "{error}");
    diagnostic_mentions(&error, "second");

    let (success, error) = f.run(&first, INCOMING, &["orient", "--goal", "missing-goal"]);
    assert!(!success, "{error}");
    diagnostic_mentions(&error, "node.not_found");
    let no_goal = f.repo_without_store("no-goal", false);
    assert!(!store(&no_goal).exists());
    let (success, error) = f.run(&no_goal, INCOMING, &["orient"]);
    assert!(!success, "{error}");
    assert!(
        !error["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .is_empty()
    );
    assert!(!store(&no_goal).exists());
}

fn assert_idle(repo: &Path) {
    for end in ["-wal", "-shm"] {
        let side = store(repo).with_file_name(format!("coord.sqlite{end}"));
        assert!(
            !side.exists(),
            "fixture coordinator is still live: {}",
            side.display()
        );
    }
}

/// A query against an idle WAL store may initialize SQLite's reader index
/// and an empty WAL. A WAL frame would mean the command changed the database.
fn after_idle_read(repo: &Path) -> Contents {
    let mut files = contents(&repo.join(".git/mdkg"));
    if let Some(wal) = files.remove(Path::new("coord.sqlite-wal")) {
        assert_eq!(wal, Some((0, Digest::of_bytes(&[]))), "WAL was written");
    }
    files.remove(Path::new("coord.sqlite-shm"));
    files
}

#[test]
fn dry_run_previews_an_idle_coordinator_without_changing_its_data() {
    let f = Fixture::new();
    let repo = f.install_repo("idle-preview", true);
    let lease = f.claim(&repo, OUTGOING, ROLE);
    assert_idle(&repo);
    let before = contents(&repo.join(".git/mdkg"));
    let graph_head = f.head(&graph(&repo));
    let (success, error) = f.handover(&repo, &[], &["--dry-run", "--read-only"]);
    assert!(!success, "{error}");
    diagnostic_mentions(&error, "store.read_idle_wal");
    diagnostic_mentions(&error, path(&repo));
    assert_eq!(before, contents(&repo.join(".git/mdkg")));
    assert_idle(&repo);

    let (success, preview) = f.handover(&repo, &[], &["--dry-run"]);
    assert!(success, "{preview}");
    assert_eq!(preview["data"]["dry_run"], true);
    assert_eq!(preview["data"]["recipient"], INCOMING);
    let row = &rows(&preview)[0];
    assert_eq!(row["repo"], path(&repo));
    assert_eq!(row["title"], "Brief for idle-preview");
    assert_eq!(row["role_lease"], lease["id"]);
    assert_eq!(row["release"], "pending");
    assert_eq!(before, after_idle_read(&repo));
    assert_eq!(graph_head, f.head(&graph(&repo)));
    f.graph_clean(&repo);
    assert!(contents(&f.notes).is_empty());
}

#[test]
fn a_writable_handover_reads_a_coordinator_without_a_holder() {
    let f = Fixture::new();
    let repo = f.install_repo("idle", true);
    let lease = f.claim(&repo, OUTGOING, ROLE);
    assert_idle(&repo);
    let (success, report) = f.handover(&repo, &[], &[]);
    assert!(success, "{report}");
    let row = &rows(&report)[0];
    assert_eq!(row["role_lease"], lease["id"]);
    assert_eq!(row["release"], "released");
    let saved = f.markdown(&repo, INCOMING, &[]);
    assert!(saved.contains(field(&lease, "id")), "{saved}");
    assert!(!saved.contains("unavailable"), "{saved}");
    assert_eq!(handoff_count(&repo), 1);
}

#[cfg(debug_assertions)]
#[test]
fn a_retry_reads_prior_delivery_with_no_coordinator_holder() {
    let f = Fixture::new();
    let repo = f.install_repo("idle-retry", true);
    f.claim(&repo, OUTGOING, ROLE);
    assert_idle(&repo);
    let (success, failed) = f.handover_with(&repo, &[], &[], Some("handover.mail_receipt"));
    assert!(!success, "{failed}");
    let request = field(&failed["data"], "request_id");
    let row = &rows(&failed)[0];
    let message = field(row, "message_id");
    assert_eq!(row["release"], "failed");
    // Drain the ordinary SQLite side files without holding a connection
    // for the retry. The persisted message has no durable handover receipt.
    drop(common::hold_store(&store(&repo)));
    assert_idle(&repo);
    let (success, retried) = f.handover(&repo, &[], &["--request-id", request]);
    assert!(success, "{retried}");
    let row = &rows(&retried)[0];
    assert_eq!(row["message_id"], message);
    assert_eq!(row["release"], "released");
    assert_eq!(handoff_count(&repo), 1);
}

#[test]
fn roleless_handover_requires_coordinator_authority_and_a_vacant_role() {
    let f = Fixture::new();
    let repo = f.repo("vacant", true);
    let (success, error) = f.run(
        &repo,
        "fixture-worker",
        &[
            "handover",
            "--roleless",
            "--to",
            INCOMING,
            "--notes",
            path(&f.notes),
            path(&f.summaries),
        ],
    );
    assert!(!success, "{error}");
    assert!(!pin(&repo).exists());

    let marked = f
        .command(env!("CARGO_BIN_EXE_mdkg"))
        .env("MDKG_RUN_TURN", "1")
        .current_dir(&repo)
        .arg("--root")
        .arg(&repo)
        .args([
            "--as",
            OUTGOING,
            "handover",
            "--roleless",
            "--to",
            INCOMING,
            "--notes",
            path(&f.notes),
            path(&f.summaries),
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!marked.status.success(), "{marked:?}");
    assert!(!pin(&repo).exists());

    f.claim(&repo, OUTGOING, ROLE);
    let (success, error) = f.handover(&repo, &[], &["--roleless", "--dry-run"]);
    assert!(!success, "{error}");
    assert!(!pin(&repo).exists());

    f.ok(&repo, OUTGOING, &["release", ROLE]);
    let (success, data) = f.handover(&repo, &[], &["--roleless"]);
    assert!(success, "{data}");
    let row = &rows(&data)[0];
    assert!(row["message_id"].is_string(), "{row}");
    assert_eq!(row["release"], "not applicable");
    assert!(f.lease(&repo, ROLE).is_none());
    let note = fs::read_to_string(field(&data["data"], "note")).expect("start note");
    assert!(!note.contains("claim role:orchestrator"), "{note}");
}

fn open_message(f: &Fixture, repo: &Path, id: &str, kind: &str, mailbox: &str, text: &str) {
    let mut conn = mdkg_coord_sqlite::Store::open_with(
        &store(repo),
        mdkg_coord_sqlite::DEFAULT_TTL_MS,
        mdkg_coord_sqlite::Upgrade::Allow,
    )
    .expect("fixture store");
    let message = Outgoing {
        message_id: id.into(),
        context_id: None,
        kind: kind.into(),
        sender: if kind == "receipt" {
            "mdkg:receipts"
        } else {
            "reporting-agent"
        }
        .into(),
        via: None,
        sender_mailboxes: vec![],
        to: To::Mailboxes(vec![mailbox.into()]),
        reference_ids: vec![],
        parts: json!([{"kind": "text", "text": text}]),
        retention: Retention::Durable,
        human_hold_days: 7,
        now_ms: 1_780_000_000_000,
    };
    if kind == "decision" {
        // Model an already-recorded decision. Delegation authority checks
        // are exercised by the decision integration tests.
        let graph = graph(repo);
        let node_path = format!(".mdkg/design/{DECISION}.md");
        let bytes = fs::read(graph.join(&node_path)).expect("decision file");
        let digest = Digest::of_bytes(&bytes);
        conn.send_decision(
            &message,
            &DecisionGrant {
                human: "human:fixture".into(),
                source_file: "fixture user settings".into(),
                action: "implement".into(),
                node_ref: format!("{DECISION}@{digest}"),
                node_commit: f.head(&graph),
                node_path,
                node_digest: digest.to_string(),
                graph_config_path: ".mdkg/config.json".into(),
            },
        )
    } else {
        conn.send(&message)
    }
    .expect("seed message");
}

struct LiveWork {
    repo: PathBuf,
    role: Value,
    turn: Value,
    queue_ids: Vec<String>,
}

fn idle_repo_with_work(f: &Fixture) -> LiveWork {
    let repo = f.install_repo("actual-live", true);
    let g = graph(&repo);
    let design = g.join(".mdkg/design");
    fs::create_dir_all(&design).expect("design");
    fs::write(
        design.join(format!("{DECISION}.md")),
        node(
            DECISION,
            "dec",
            "Pinned context decision",
            "status: accepted\n",
            "The practice is effective.",
        ),
    )
    .expect("decision");
    let core = g.join(".mdkg/core");
    fs::create_dir_all(&core).expect("core");
    fs::write(
        core.join(format!("{RULE}.md")),
        node(
            RULE,
            "rule",
            "Fixture graph rule",
            "",
            "The graph rule body is visible.",
        ),
    )
    .expect("rule");
    f.git(&g, &["add", ".mdkg"]);
    f.git(&g, &["commit", "-qm", "graph context"]);
    f.ok(&repo, OUTGOING, &["graph", "sync-checkout", "--only-mdkg"]);
    f.ok(
        &g,
        OUTGOING,
        &["context", "pin", DECISION, "--by", OUTGOING, "--permanent"],
    );

    let role = f.claim(&repo, OUTGOING, ROLE);
    let turn = f.claim(&repo, "worker-launcher", "run:running-fixture");
    let incarnation = f.ok(
        &repo,
        OUTGOING,
        &[
            "session",
            "boot",
            "--boot-id",
            "handover-boot",
            "--pid",
            "100",
        ],
    );
    let incarnation = incarnation["incarnation"]
        .as_u64()
        .expect("incarnation")
        .to_string();
    let mut queue_ids = Vec::new();
    for key in ["open-fixture", "claimed-fixture"] {
        let data = f.ok(
            &repo,
            OUTGOING,
            &[
                "queue",
                "enqueue",
                "--incarnation",
                &incarnation,
                "--key",
                key,
                "--kind",
                "review_requested",
                "--class",
                "review",
                "--subject",
                ACTIVE,
                "--handler",
                if key == "open-fixture" {
                    "escalate"
                } else {
                    "rule"
                },
            ],
        );
        queue_ids.push(field(&data["item"], "item").to_owned());
    }
    let data = f.ok(
        &repo,
        OUTGOING,
        &[
            "queue",
            "claim",
            "--incarnation",
            &incarnation,
            "--by",
            OUTGOING,
            "--limit",
            "1",
        ],
    );
    assert_eq!(data["items"][0]["state"], "claimed", "{data}");

    for (id, kind, mailbox) in [
        ("reader-question", "question", INCOMING),
        ("reader-decision", "decision", INCOMING),
        ("reader-escalation", "fault", INCOMING),
        ("reader-receipt", "receipt", INCOMING),
        ("outgoing-private", "question", OUTGOING),
        ("private-receipt", "receipt", OUTGOING),
    ] {
        open_message(f, &repo, id, kind, mailbox, id);
    }
    assert_idle(&repo);
    LiveWork {
        repo,
        role,
        turn,
        queue_ids,
    }
}

#[test]
fn live_orientation_reads_an_idle_coordinators_leases_mail_and_queue() {
    let f = Fixture::new();
    let work = idle_repo_with_work(&f);
    let repo = &work.repo;
    let g = graph(repo);
    let before = (
        f.head(repo),
        f.head(&g),
        contents(&repo.join(".git/mdkg")),
        contents(&f.dir.join("home")),
        contents(&f.notes),
    );
    let strict = f.markdown(repo, INCOMING, &["--live", "--read-only"]);
    for source in [
        "Live leases and turns",
        "Unanswered mail",
        "Pending work queue",
    ] {
        assert!(
            strict.contains(&format!("{source} unavailable (`store.read_idle_wal`)")),
            "{strict}"
        );
    }
    assert_eq!(before.2, contents(&repo.join(".git/mdkg")));
    assert_idle(repo);
    let live = f.markdown(repo, INCOMING, &["--live"]);
    assert_visible_work(&work, &live);
    assert!(f.markdown(repo, INCOMING, &[]).contains(ACTIVE));
    assert_eq!(
        before,
        (
            f.head(repo),
            f.head(&g),
            after_idle_read(repo),
            contents(&f.dir.join("home")),
            contents(&f.notes),
        ),
        "live orientation wrote to the graph, store or a cache"
    );
}

fn assert_visible_work(work: &LiveWork, live: &str) {
    assert!(!live.contains("unavailable"), "{live}");
    for expected in [
        ACTIVE,
        DECISION,
        RULE,
        "The graph rule body is visible.",
        "reader-question",
        "reader-decision",
        "reader-receipt",
        "reader-escalation",
        "handler escalate",
        ROLE,
        "run:running-fixture",
        field(&work.role, "id"),
        field(&work.turn, "id"),
        &work.queue_ids[0],
        &work.queue_ids[1],
    ] {
        assert!(live.contains(expected), "missing {expected} in {live}");
    }
    for unexpected in [
        TIE,
        LOWER,
        DONE,
        ARCHIVED,
        "outgoing-private",
        "private-receipt",
    ] {
        assert!(
            !live.contains(unexpected),
            "unexpected {unexpected} in {live}"
        );
    }
}

fn assert_release_preview(f: &Fixture, work: &LiveWork, flags: &[&str]) {
    let (ok, report) = f.handover(&work.repo, &[], flags);
    assert!(ok, "{report}");
    assert_eq!(report["data"]["dry_run"], true);
    assert_eq!(report["data"]["recipient"], INCOMING);
    let row = &rows(&report)[0];
    assert_eq!(row["repo"], path(&work.repo));
    assert_eq!(row["role_lease"], work.role["id"]);
    assert_eq!(row["release"], "pending");
}

#[test]
fn strict_reads_return_the_full_plan_and_live_work_with_a_connection_open() {
    let f = Fixture::new();
    let work = idle_repo_with_work(&f);
    let db = store(&work.repo);
    let held = common::hold_store(&db);
    // This question is newer than the checkpointed main database.
    open_message(
        &f,
        &work.repo,
        "wal-question",
        "question",
        INCOMING,
        "New question",
    );
    let wal_len = fs::metadata(db.with_file_name("coord.sqlite-wal"))
        .expect("live WAL")
        .len();
    assert!(wal_len > 32, "expected WAL frames from the new message");
    assert!(db.with_file_name("coord.sqlite-shm").is_file());
    // List paths without opening the database through a second descriptor
    // while this process holds SQLite's locks.
    let paths = || fixture_tree(&f.dir, |_| None);
    let data_version = || {
        held.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .expect("data_version")
    };
    let before = (paths(), data_version());
    assert_release_preview(&f, &work, &["--dry-run", "--read-only"]);
    assert_eq!(before, (paths(), data_version()));
    let live = f.markdown(&work.repo, INCOMING, &["--live", "--read-only"]);
    assert_visible_work(&work, &live);
    assert!(live.contains("wal-question"), "{live}");
    assert_eq!(before, (paths(), data_version()));
}

#[test]
fn strict_reads_leave_both_missing_side_files_absent() {
    let f = Fixture::new();
    let work = idle_repo_with_work(&f);
    let repo = &work.repo;
    let before = contents(&f.dir);
    let (ok, refusal) = f.handover(repo, &[], &["--dry-run", "--read-only"]);
    assert!(!ok, "{refusal}");
    diagnostic_mentions(&refusal, "store.read_idle_wal");
    assert_idle(repo);
    assert_eq!(before, contents(&f.dir));
    let live = f.markdown(repo, INCOMING, &["--live", "--read-only"]);
    assert!(live.contains(ACTIVE), "{live}");
    for source in [
        "Live leases and turns",
        "Unanswered mail",
        "Open escalations",
        "Newest receipts",
        "Pending work queue",
    ] {
        assert!(
            live.contains(&format!("{source} unavailable (`store.read_idle_wal`)")),
            "{live}"
        );
    }
    assert_idle(repo);
    assert_eq!(before, contents(&f.dir));

    // A dated pack is readable even when strict live sources are unavailable.
    let (ok, report) = f.handover(repo, &[], &[]);
    assert!(ok, "{report}");
    drop(common::hold_store(&store(repo)));
    assert_idle(repo);
    let note = Path::new(field(&report["data"], "note"));
    let saved = fs::read_to_string(note.with_file_name(format!("pack-{}.md", name(repo))))
        .expect("dated pack");
    let before = contents(&f.dir);
    assert_eq!(saved, f.markdown(repo, INCOMING, &["--read-only"]));
    assert_eq!(saved, f.markdown(repo, INCOMING, &[]));
    assert_idle(repo);
    assert_eq!(before, contents(&f.dir));
}

#[test]
fn default_idle_reads_return_live_rows_and_preserve_the_database() {
    // Each command starts on its own closed, checkpointed coordinator.
    for preview in [true, false] {
        let f = Fixture::new();
        let work = idle_repo_with_work(&f);
        let db = store(&work.repo);
        let user_version = |conn: &rusqlite::Connection| {
            conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))
                .expect("user_version")
        };
        let version = {
            let conn = common::hold_store(&db);
            conn.pragma_update(None, "user_version", 37)
                .expect("seed a nonzero user_version");
            user_version(&conn)
        };
        assert_eq!(version, 37);
        assert_idle(&work.repo);
        // An old timestamp makes even a same-byte rewrite detectable.
        fs::File::open(&db)
            .expect("main file")
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .expect("set fixture mtime");
        let mtime = || {
            fs::metadata(&db)
                .expect("main file metadata")
                .modified()
                .expect("mtime")
        };
        let before = contents(&work.repo.join(".git/mdkg"));
        let modified = mtime();

        if preview {
            assert_release_preview(&f, &work, &["--dry-run"]);
        } else {
            assert_visible_work(&work, &f.markdown(&work.repo, INCOMING, &["--live"]));
        }
        assert_eq!(
            before,
            after_idle_read(&work.repo),
            "database bytes or application files changed"
        );
        assert_eq!(modified, mtime(), "main database mtime changed");
        // Inspect through SQLite only after checking the files the command left.
        let conn =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .expect("inspect store");
        assert_eq!(version, user_version(&conn));
    }
}

#[test]
fn an_unreadable_coordination_source_is_reported_without_repair() {
    let f = Fixture::new();
    let repo = f.repo_without_store("read-only", true);
    assert!(!store(&repo).exists());
    let empty = f.markdown(&repo, INCOMING, &["--live"]);
    assert!(!store(&repo).exists(), "first orientation created a store");
    let db = store(&repo);
    fs::create_dir_all(db.parent().expect("store folder")).expect("store folder");
    fs::write(&db, "unreadable fixture database").expect("bad store");
    let unavailable = f.markdown(&repo, INCOMING, &["--live"]);
    assert!(unavailable.contains(ACTIVE), "{unavailable}");
    assert!(
        unavailable.to_ascii_lowercase().contains("unavailable")
            && !empty.to_ascii_lowercase().contains("unavailable"),
        "{empty}\n{unavailable}"
    );
    assert_eq!(
        fs::read(&db).expect("store bytes"),
        b"unreadable fixture database"
    );
}

#[test]
fn the_pack_bounds_rule_bodies_escalations_and_the_serialized_mail() {
    let f = Fixture::new();
    let repo = f.repo("budgeted", true);
    let g = graph(&repo);
    let core = g.join(".mdkg/core");
    fs::create_dir_all(&core).expect("core");
    fs::write(
        core.join(format!("{RULE}.md")),
        node(
            RULE,
            "rule",
            "Oversized graph rule title",
            "",
            &"omitted-rule-body ".repeat(1500),
        ),
    )
    .expect("rule");
    f.git(&g, &["add", ".mdkg"]);
    f.git(&g, &["commit", "-qm", "large graph rule"]);
    f.ok(&repo, OUTGOING, &["graph", "sync-checkout", "--only-mdkg"]);
    f.claim(&repo, OUTGOING, ROLE);
    for number in 0..42 {
        let id = format!("budget-escalation-{number:02}");
        open_message(&f, &repo, &id, "fault", OUTGOING, &id);
    }
    let live = common::hold_store(&store(&repo));
    let orient = f.markdown(&repo, OUTGOING, &["--live"]);
    for expected in [
        "Oversized graph rule title",
        RULE,
        "budget-escalation-02",
        "budget-escalation-41",
    ] {
        assert!(orient.contains(expected), "missing {expected}: {orient}");
    }
    for unexpected in [
        "omitted-rule-body",
        "budget-escalation-00",
        "budget-escalation-01",
    ] {
        assert!(
            !orient.contains(unexpected),
            "unexpected {unexpected}: {orient}"
        );
    }
    assert!(orient.to_ascii_lowercase().contains("omitt"), "{orient}");
    assert!(
        f.markdown(&repo, OUTGOING, &["--live", "--budget", "21000"])
            .contains(ACTIVE)
    );
    let smaller = f.markdown(&repo, OUTGOING, &["--live", "--budget", "1000"]);
    assert!(
        smaller.len() <= 4_000,
        "small budget produced {} bytes",
        smaller.len()
    );
    drop(live);

    // Backslashes expand in serialized JSON even though they are one byte
    // in the Markdown. A raw-length-only cap can still produce invalid mail.
    let line = format!("{}\n", "\\\\".repeat(100));
    let body = format!("# Large handover\n\n{}", line.repeat(280));
    f.summary(&repo, &body);
    let (success, handover) = f.handover(&repo, &[], &[]);
    assert!(success, "{handover}");
    let pack = f.markdown(&repo, INCOMING, &[]);
    assert!(pack.len() <= 20_000 * 4, "long pack: {} bytes", pack.len());
    let inbox = f.ok(
        &repo,
        INCOMING,
        &["msg", "inbox", "--kind", "handoff", "--no-mark"],
    );
    let parts = &inbox["messages"][0]["parts"];
    assert!(
        serde_json::to_vec(parts).expect("serialized parts").len() <= 64 * 1024,
        "oversized serialized parts"
    );
    assert!(
        parts
            .as_array()
            .expect("parts")
            .iter()
            .any(|part| part["text"] == pack)
    );
    assert!(pack.contains("Large handover"));
    assert!(pack.to_ascii_lowercase().contains("omitt"), "{pack}");
}

#[cfg(debug_assertions)]
#[test]
fn a_failure_preparing_the_second_repository_blocks_all_mail_and_releases() {
    let f = Fixture::new();
    for (case, step) in [
        "handover.checkpoint.2",
        "handover.pin.2",
        "handover.pin_sync.2",
    ]
    .into_iter()
    .enumerate()
    {
        let fail_pin = case > 0;
        let first = f.repo(&format!("prepared-{case}"), true);
        let second = f.repo(&format!("failed-{case}"), true);
        let repos: [&Path; 2] = [&first, &second];
        let (old_pin, old_mail) = if fail_pin {
            f.claim(&second, OUTGOING, ROLE);
            let (success, old) = f.handover(&second, &[], &[]);
            assert!(success, "{old}");
            (Some(fs::read(pin(&second)).expect("old pin")), 1)
        } else {
            (None, 0)
        };
        let leases = repos.map(|repo| f.claim(repo, OUTGOING, ROLE));
        let second_head = f.head(&graph(&second));
        let (success, failed) = f.handover_with(&first, &repos, &[], Some(step));
        assert!(!success, "{failed}");
        let request = field(&failed["data"], "request_id");
        let first_row = &rows(&failed)[0];
        let checkpoint = field(first_row, "checkpoint");
        assert_eq!(first_row["pin"], checkpoint, "{failed}");
        assert!(published_checkpoint(&f, &first, checkpoint).contains("Durable summary body."));
        assert_eq!(fs::read(pin(&second)).ok(), old_pin);
        let second_checkpoint = rows(&failed)[1]["checkpoint"].as_str();
        if let Some(id) = second_checkpoint.filter(|_| fail_pin) {
            assert!(published_checkpoint(&f, &second, id).contains("Durable summary body."));
        } else {
            assert!(
                !fail_pin,
                "failed pin did not report its durable checkpoint: {failed}"
            );
            assert_eq!(f.head(&graph(&second)), second_head);
        }
        for (repo, expected) in repos.into_iter().zip(leases) {
            assert_eq!(
                handoff_count(repo),
                if repo == second { old_mail } else { 0 }
            );
            assert_eq!(
                f.lease(repo, ROLE).expect("unchanged live role")["id"],
                expected["id"]
            );
        }

        let (success, retry) = f.handover(&first, &repos, &["--request-id", request]);
        assert!(success, "{retry}");
        assert_eq!(rows(&retry)[0]["checkpoint"], checkpoint);
        if fail_pin {
            assert_eq!(rows(&retry)[1]["checkpoint"].as_str(), second_checkpoint);
        }
        assert_eq!(handoff_count(&first), 1);
        assert_eq!(handoff_count(&second), old_mail + 1);
        for repo in repos {
            assert!(f.lease(repo, ROLE).is_none());
        }
    }
}

#[cfg(debug_assertions)]
#[test]
fn first_handover_requires_directory_barriers_before_mail_and_release() {
    let f = Fixture::new();
    for (case, step) in [
        "handover.state_parent_sync",
        "handover.pin_sync.1",
        "handover.notes_parent_sync",
    ]
    .into_iter()
    .enumerate()
    {
        let repo = f.repo(&format!("first-sync-{case}"), true);
        let lease = f.claim(&repo, OUTGOING, ROLE);
        let (success, failed) = f.handover_with(&repo, &[], &[], Some(step));
        assert!(!success, "{failed}");
        diagnostic_mentions(&failed, step);
        assert_eq!(handoff_count(&repo), 0);
        assert_eq!(
            f.lease(&repo, ROLE).expect("original role")["id"],
            lease["id"]
        );
        assert_eq!(pin(&repo).exists(), case == 2, "{step}");

        let row = &rows(&failed)[0];
        assert_eq!(row["checkpoint"].is_string(), case != 0, "{failed}");
        assert_eq!(row["pin"].is_string(), case == 2, "{failed}");
        let request = field(&failed["data"], "request_id");
        let (success, retry) = f.handover(&repo, &[], &["--request-id", request]);
        assert!(success, "{retry}");
        let retried = &rows(&retry)[0];
        if case != 0 {
            assert_eq!(row["checkpoint"], retried["checkpoint"]);
        }
        assert_eq!(retried["checkpoint"], retried["pin"]);
        assert!(
            f.markdown(&repo, INCOMING, &[])
                .contains(field(retried, "pin"))
        );
        assert_eq!(handoff_count(&repo), 1);
        assert!(f.lease(&repo, ROLE).is_none());
    }
}

#[cfg(debug_assertions)]
#[test]
fn snapshot_and_note_failures_preserve_checkpoints_without_sending_or_releasing() {
    for step in ["handover.snapshot.2", "handover.note"] {
        let f = Fixture::new();
        let first = f.repo("first", true);
        let second = f.repo("second", true);
        let repos: [&Path; 2] = [&first, &second];
        let leases = repos.map(|repo| f.claim(repo, OUTGOING, ROLE));
        let (ok, failed) = f.handover_with(&first, &repos, &[], Some(step));
        assert!(!ok, "{failed}");
        let request = field(&failed["data"], "request_id");
        for ((repo, row), lease) in repos.into_iter().zip(rows(&failed)).zip(leases) {
            let id = field(row, "checkpoint");
            assert!(published_checkpoint(&f, repo, id).contains("Durable summary"));
            assert_eq!(f.lease(repo, ROLE).unwrap()["id"], lease["id"]);
            assert_eq!(handoff_count(repo), 0);
            if repo == second && step == "handover.snapshot.2" {
                assert!(!pin(repo).exists());
            } else {
                assert_eq!(row["pin"], id);
                assert!(f.markdown(repo, INCOMING, &[]).contains(id));
            }
        }
        assert!(!Path::new(field(&failed["data"], "note")).exists());
        let (ok, retried) = f.handover(&first, &repos, &["--request-id", request]);
        assert!(ok, "{retried}");
        for (before, after) in rows(&failed).iter().zip(rows(&retried)) {
            assert_eq!(before["checkpoint"], after["checkpoint"]);
        }
    }
}

#[test]
fn delivery_failure_keeps_the_role_held_until_retry() {
    let f = Fixture::new();
    let repo = f.repo("delivery", true);
    let lease = f.claim(&repo, OUTGOING, ROLE);
    let sql = |source: &str| {
        rusqlite::Connection::open(store(&repo))
            .expect("fixture store")
            .execute_batch(source)
            .expect("fault injection");
    };
    sql("CREATE TRIGGER deny_handoff BEFORE INSERT ON msg_messages
         WHEN NEW.kind = 'handoff'
         BEGIN SELECT RAISE(ABORT, 'injected handoff mail failure'); END;");
    let (success, failed) = f.handover(&repo, &[], &[]);
    assert!(!success, "{failed}");
    let request = field(&failed["data"], "request_id");
    let checkpoint = field(&rows(&failed)[0], "checkpoint");
    let pack = f.markdown(&repo, INCOMING, &[]);
    assert!(pack.contains(checkpoint), "{pack}");
    assert_eq!(handoff_count(&repo), 0);
    assert_eq!(f.lease(&repo, ROLE).expect("live role")["id"], lease["id"]);

    // Fresh mail cannot change the saved pack or the idempotent message.
    open_message(
        &f,
        &repo,
        "question-after-failure",
        "question",
        OUTGOING,
        "new live content",
    );
    let live = common::hold_store(&store(&repo));
    assert!(
        f.markdown(&repo, OUTGOING, &["--live"])
            .contains("question-after-failure")
    );
    drop(live);
    sql("DROP TRIGGER deny_handoff");
    let (success, retry) = f.handover(&repo, &[], &["--request-id", request]);
    assert!(success, "{retry}");
    assert_eq!(rows(&retry)[0]["checkpoint"], checkpoint);
    let inbox = f.ok(
        &repo,
        INCOMING,
        &["msg", "inbox", "--kind", "handoff", "--no-mark"],
    );
    assert!(
        inbox["messages"][0]["parts"]
            .as_array()
            .expect("parts")
            .iter()
            .any(|part| part["text"] == pack),
        "{inbox}"
    );
    assert_eq!(handoff_count(&repo), 1);
    assert!(f.lease(&repo, ROLE).is_none());
}

#[cfg(debug_assertions)]
#[test]
fn retry_after_delivery_keeps_its_message_id_and_spares_a_changed_lease() {
    let f = Fixture::new();
    for changed in [false, true] {
        let repo = f.repo(if changed { "successor" } else { "same-holder" }, true);
        let lease = f.claim(&repo, OUTGOING, ROLE);
        let step = if changed {
            "handover.mail_receipt"
        } else {
            "handover.release"
        };
        let (success, failed) = f.handover_with(&repo, &[], &[], Some(step));
        assert!(!success, "{failed}");
        let request = field(&failed["data"], "request_id");
        let row = &rows(&failed)[0];
        let message = field(row, "message_id");
        assert_eq!(row["release"], "failed", "{row}");
        assert_eq!(handoff_count(&repo), 1);
        assert_eq!(f.lease(&repo, ROLE).expect("live role")["id"], lease["id"]);
        let old_summary = fs::read_to_string(f.summary_path(&repo)).expect("summary");
        f.summary(&repo, "# Changed summary\n\nDifferent input.\n");
        let (success, refusal) = f.handover(&repo, &[], &["--request-id", request]);
        assert!(!success, "{refusal}");
        assert_eq!(handoff_count(&repo), 1);
        assert_eq!(f.lease(&repo, ROLE).expect("live role")["id"], lease["id"]);
        f.summary(&repo, &old_summary);

        if changed {
            // Same actor, different lease. Comparing only the actor would
            // release the successor's lease.
            f.ok(&repo, OUTGOING, &["release", ROLE]);
            let successor = f.claim(&repo, OUTGOING, ROLE);
            assert_ne!(lease["id"], successor["id"]);
            let (success, retry) = f.handover(&repo, &[], &["--request-id", request]);
            assert!(success, "{retry}");
            let new = &rows(&retry)[0];
            assert_eq!(new["message_id"], message);
            assert_eq!(new["release"], "original lease ended", "{new}");
            assert_eq!(
                f.lease(&repo, ROLE).expect("successor role")["id"],
                successor["id"]
            );
        } else {
            let (success, retry) = f.handover(&repo, &[], &["--request-id", request]);
            assert!(success, "{retry}");
            let new = &rows(&retry)[0];
            assert_eq!(new["message_id"], message);
            assert_eq!(new["release"], "released", "{new}");
            assert!(f.lease(&repo, ROLE).is_none());
        }
        assert_eq!(handoff_count(&repo), 1);
    }
}

#[test]
fn overlapping_retries_publish_one_checkpoint_in_a_standalone_checkout() {
    use std::process::Stdio;

    let f = Fixture::new();
    let repo = f.dir.join("standalone");
    fs::create_dir(&repo).unwrap();
    common::test_git::init(&repo, "main");
    f.git(&repo, &["config", "user.name", "Handover Fixture"]);
    f.git(&repo, &["config", "user.email", "fixture@example.invalid"]);
    f.ok(&repo, OUTGOING, &["init", "--work", "shared"]);
    f.git(&repo, &["add", ".mdkg"]);
    f.git(&repo, &["commit", "-qm", "standalone graph"]);
    let base = f.head(&repo);
    f.summary(
        &repo,
        "# Standalone handover\n\nPublish one durable checkpoint.\n",
    );
    f.claim(&repo, OUTGOING, ROLE);
    let _live = common::hold_store(&store(&repo));
    let flags = ["--request-id", "concurrent-request"];
    let start = || {
        f.command(env!("CARGO_BIN_EXE_mdkg"))
            .current_dir(&repo)
            .args([
                "--as",
                OUTGOING,
                "handover",
                "--to",
                INCOMING,
                "--notes",
                path(&f.notes),
            ])
            .args(flags)
            .arg(&f.summaries)
            .arg("--json")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let children = [start(), start()];
    let results = children.map(|child| child.wait_with_output().unwrap());
    assert!(
        results.iter().any(|out| out.status.success()),
        "{results:?}"
    );
    let (success, replay) = f.handover(&repo, &[], &flags);
    assert!(success, "{replay}");
    let id = field(&rows(&replay)[0], "checkpoint");
    assert_eq!(
        f.git(&repo, &["rev-list", "--count", &format!("{base}..HEAD")]),
        "1"
    );
    let files = f.git(&repo, &["diff", "--name-only", &base, "HEAD"]);
    assert_eq!(files.lines().count(), 1);
    assert!(
        f.git(&repo, &["show", &format!("HEAD:{files}")])
            .contains(id)
    );
    assert!(f.markdown(&repo, INCOMING, &[]).contains(id));
    assert_eq!(handoff_count(&repo), 1);
    assert!(f.lease(&repo, ROLE).is_none());
}

#[test]
fn checkout_handover_uses_configured_identity_without_spawning_git() {
    let f = Fixture::new();
    let repo = f.repo("checkout", true);
    f.git(&repo, &["config", "committer.name", "Handover Committer"]);
    f.git(
        &repo,
        &["config", "committer.email", "configured@example.invalid"],
    );
    f.claim(&repo, OUTGOING, ROLE);
    f.forbid_git_children();
    let (ok, report) = f.handover(&repo, &[], &[]);
    f.assert_no_git_children();
    assert!(ok, "{report}");
    assert_eq!(
        f.git(&graph(&repo), &["show", "-s", "--format=%cn <%ce>", "HEAD"]),
        "Handover Committer <configured@example.invalid>"
    );
    assert!(
        f.markdown(&repo, INCOMING, &[])
            .contains("Durable summary body")
    );
    f.assert_no_git_children();
}

/// Refuse the whole batch while the second repository can't commit, then
/// show the same batch completes once it can.
fn assert_batch_refused_without_writes(
    f: &Fixture,
    repos: [&Path; 2],
    expected: &str,
    fix: impl FnOnce(),
) {
    let state = |repo: &Path| {
        (
            f.git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"]),
            repo.join(".git/mdkg/handovers").exists(),
        )
    };
    let before = repos.map(state);
    let (success, preview) = f.handover(repos[0], &repos, &["--dry-run"]);
    assert!(!success, "{preview}");
    diagnostic_mentions(&preview, expected);
    diagnostic_mentions(&preview, path(repos[1]));
    let (success, error) = f.handover(repos[0], &repos, &[]);
    assert!(!success, "{error}");
    assert_eq!(before, repos.map(state), "a refused batch wrote: {error}");
    for repo in repos {
        assert!(!pin(repo).exists(), "{}", repo.display());
    }
    assert!(contents(&f.notes).is_empty());
    diagnostic_mentions(&error, expected);
    diagnostic_mentions(&error, path(repos[1]));
    fix();
    let (success, report) = f.handover(repos[0], &repos, &[]);
    assert!(success, "{report}");
    for repo in repos {
        assert!(pin(repo).exists(), "{}", repo.display());
    }
}

#[test]
fn a_batch_whose_second_repository_lacks_an_identity_writes_nothing() {
    let f = Fixture::new();
    let first = f.repo("first", true);
    let second = f.repo("second", true);
    for repo in [&first, &second] {
        f.claim(repo, OUTGOING, ROLE);
    }
    f.git(&second, &["config", "--local", "--unset", "user.email"]);
    assert_batch_refused_without_writes(&f, [&first, &second], "graph.identity_unset", || {
        f.git(
            &second,
            &["config", "--local", "user.email", "test@example.invalid"],
        );
    });
}

#[test]
fn a_batch_with_a_graph_ref_refuses_inline_git_config_before_any_write() {
    let f = Fixture::new();
    let first = f.repo("first", true);
    let (second, _cache_cleanup) = ref_repo(&f, "second", "shared");
    for repo in [&first, &second] {
        f.claim(repo, OUTGOING, ROLE);
    }
    f.summary(&second, "# Graph-ref brief\n\nDurable summary body.\n");
    f.env
        .borrow_mut()
        .push(("GIT_CONFIG_PARAMETERS", "'core.abbrev'='12'".into()));
    assert_batch_refused_without_writes(&f, [&first, &second], "inline Git configuration", || {
        f.env.borrow_mut().clear();
    });
}

// Ref caches are read-only. Restore write access in scratch even if
// an assertion fails, so Fixture can clean up its whole directory.
struct WritableCache<'a>(&'a Fixture, PathBuf);
impl Drop for WritableCache<'_> {
    fn drop(&mut self) {
        if self.1.exists() {
            self.0
                .command("chmod")
                .args(["-R", "u+w"])
                .arg(&self.1)
                .status()
                .ok();
        }
    }
}

/// A repository whose graph lives on `refs/heads/mdkg-graph`, with its
/// coordinator held open.
fn ref_repo<'a>(f: &'a Fixture, relative: &str, work: &str) -> (PathBuf, WritableCache<'a>) {
    let repo = f.dir.join(relative);
    fs::create_dir(&repo).expect("repository");
    common::test_git::init(&repo, "main");
    f.git(&repo, &["commit", "--allow-empty", "-qm", "code"]);
    f.git(
        &repo,
        &[
            "config",
            "--local",
            "mdkg.graph.ref",
            "refs/heads/mdkg-graph",
        ],
    );
    let cache = WritableCache(f, repo.join(".git/mdkg/graph"));
    f.ok(&repo, OUTGOING, &["init", "--work", work]);
    f.live_stores
        .borrow_mut()
        .push(common::hold_store(&store(&repo)));
    (repo, cache)
}

#[test]
fn graph_ref_handover_publishes_shared_checkpoints() {
    ref_handover("shared");
}

#[test]
fn graph_ref_handover_keeps_profile_c_checkpoints_local() {
    ref_handover("local");
}

fn ref_handover(work: &str) {
    const REF: &str = "refs/heads/mdkg-graph";
    const NEW_RULE: &str = "rule-01920000-0000-7000-8000-00000000000a";
    const BODY: &str = "The checkpoint is readable through its configured storage.";
    const RULE_BODY: &str = "This rule first appeared after the handover.";

    let f = Fixture::new();
    let repo = f.dir.join(format!("ref-{work}"));
    fs::create_dir(&repo).expect("repository");
    common::test_git::init(&repo, "main");
    f.git(
        &repo,
        &["config", "--local", "user.name", "Graph Handover Fixture"],
    );
    f.git(
        &repo,
        &["config", "--local", "user.email", "fixture@example.invalid"],
    );
    f.git(&repo, &["commit", "--allow-empty", "-qm", "code"]);
    let code = f.head(&repo);
    f.git(&repo, &["config", "--local", "mdkg.graph.ref", REF]);
    let graph_dir = repo.join(".git/mdkg/graph");
    let _cache_cleanup = WritableCache(&f, graph_dir.clone());
    f.ok(&repo, OUTGOING, &["init", "--work", work]);
    let initial = f.git(&repo, &["rev-parse", REF]);
    f.claim(&repo, OUTGOING, ROLE);
    let _store = common::hold_store(&store(&repo));
    f.summary(&repo, &format!("# Graph-ref handover\n\n{BODY}\n"));

    f.forbid_git_children();
    let (success, result) = f.handover(&repo, &[], &[]);
    f.assert_no_git_children();
    assert!(success, "{result}");
    let row = &rows(&result)[0];
    let id = field(row, "checkpoint");
    assert_eq!(row["pin"], id);
    assert_eq!(row["release"], "released");
    assert_eq!(f.head(&repo), code);
    let published = f.git(&repo, &["rev-parse", REF]);
    if work == "local" {
        assert_eq!(
            published, initial,
            "Profile C must leave the graph ref unchanged"
        );
        let files = fs::read_dir(repo.join(".git/mdkg/work/root")).expect("local work");
        assert!(files.filter_map(Result::ok).any(|entry| {
            fs::read_to_string(entry.path())
                .is_ok_and(|body| body.contains(id) && body.contains(BODY))
        }));
    } else {
        assert_ne!(
            published, initial,
            "shared checkpoint must advance the graph ref"
        );
        let path = f.git(
            &repo,
            &[
                "grep",
                "--fixed-strings",
                "--name-only",
                &format!("id: {id}"),
                REF,
                "--",
                ".mdkg/work",
            ],
        );
        assert!(f.git(&repo, &["show", &path]).contains(BODY));
    }

    let saved = f.markdown(&repo, INCOMING, &[]);
    assert!(saved.contains(id) && saved.contains(BODY), "{saved}");
    let mail = f.ok(
        &repo,
        INCOMING,
        &["msg", "inbox", "--kind", "handoff", "--no-mark"],
    );
    assert_eq!(mail["messages"][0]["messageId"], row["message_id"]);
    assert_eq!(mail["messages"][0]["parts"][0]["text"], saved);

    // Move the graph ref outside mdkg, so its warm cache is provably old.
    let editor = f.dir.join("graph-editor");
    f.git(
        &repo,
        &["worktree", "add", "--detach", path(&editor), &published],
    );
    let core = editor.join(".mdkg/core");
    fs::create_dir_all(&core).expect("core");
    fs::write(
        core.join(format!("{NEW_RULE}.md")),
        node(NEW_RULE, "rule", "Rule on the new tip", "", RULE_BODY),
    )
    .expect("new rule");
    f.git(&editor, &["add", ".mdkg/core"]);
    f.git(&editor, &["commit", "-qm", "advance graph ref"]);
    let newer = f.head(&editor);
    f.git(&repo, &["update-ref", REF, &newer, &published]);
    f.git(&repo, &["worktree", "remove", path(&editor)]);
    let cache = graph_dir.join("cache");
    let manifest = graph_dir.join("cache.json");
    let cached: Value = serde_json::from_slice(&fs::read(&manifest).expect("warm manifest"))
        .expect("cache manifest");
    assert_eq!(cached["commit"], published);

    let check_orient = || {
        let before = contents(&repo.join(".git"));
        let live = f.markdown(&repo, INCOMING, &["--live"]);
        assert!(live.contains(id) && live.contains(BODY), "{live}");
        assert!(
            live.contains(NEW_RULE) && live.contains(RULE_BODY),
            "{live}"
        );
        assert_eq!(f.markdown(&repo, INCOMING, &[]), saved);
        assert_eq!(
            contents(&repo.join(".git")),
            before,
            "orientation changed Git, cache or store state"
        );
    };
    check_orient();
    fs::rename(&cache, graph_dir.join("cache-withheld")).expect("withhold cache directory");
    fs::rename(&manifest, graph_dir.join("cache-withheld.json")).expect("withhold manifest");
    check_orient();
    assert!(
        !cache.exists() && !manifest.exists(),
        "cold orientation populated the cache"
    );
    f.assert_no_git_children();
    #[cfg(unix)]
    if work == "shared" {
        orient_reads_pin_before_binding_the_graph(&f, &repo, REF, &initial, &newer, &saved);
    }
}

#[cfg(unix)]
fn orient_reads_pin_before_binding_the_graph(
    f: &Fixture,
    repo: &Path,
    graph_ref: &str,
    before: &str,
    after: &str,
    saved: &str,
) {
    use rustix::fs::{Mode, OFlags};
    use std::io::Write as _;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    // Advance the ref while orient is reading the pin. A FIFO gives a
    // rendezvous before any pin bytes can reach the orient process.
    f.git(repo, &["update-ref", graph_ref, before, after]);
    let path = pin(repo);
    let bytes = fs::read(&path).expect("published pin");
    fs::remove_file(&path).expect("replace test pin");
    let fifo = f.command("mkfifo").arg(&path).status().expect("mkfifo");
    assert!(fifo.success());
    let mut orient = f
        .command(env!("CARGO_BIN_EXE_mdkg"))
        .current_dir(repo)
        .arg("--root")
        .arg(repo)
        .args(["--as", INCOMING, "orient", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start orient");
    let deadline = Instant::now() + Duration::from_secs(5);
    let fd = loop {
        match rustix::fs::open(
            &path,
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => break fd,
            Err(rustix::io::Errno::NXIO)
                if Instant::now() < deadline
                    && orient.try_wait().expect("poll orient").is_none() =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => {
                orient.kill().ok();
                let output = orient.wait_with_output().expect("failed orient");
                panic!("orient did not read the pin: {e}: {output:?}");
            }
        }
    };
    f.git(repo, &["update-ref", graph_ref, after, before]);
    fs::File::from(fd)
        .write_all(&bytes)
        .expect("supply pin bytes");
    let result = orient.wait_with_output().expect("orient");
    assert!(result.status.success(), "{result:?}");
    let result: Value = serde_json::from_slice(&result.stdout).expect("orient JSON");
    assert_eq!(result["data"]["markdown"], saved);
}
