//! A committed reviewer agent's first `session.open` on a task, end to end:
//! its lane is its name, which takes the whole agent-name grammar (`.`, `:`,
//! up to 120 characters), and a second live session in that lane is refused.

use std::path::{Path, PathBuf};

use mdkg_api::session::{MovedData, OpenRequest};
use mdkg_api::{Caller, Code, ErrorKind, Kernel, OpenOptions, Options, Report, Transport};
use serde_json::json;

const NODE: &str = "task-0192f3a4-0000-7000-8000-00000000c1a6";
const GRAPH: &str = "0192f3a0-0000-7000-8000-000000000000";

/// A git repository holding a format 0.7 graph with one task node and the
/// reviewer agents `names`, committed on main.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(names: &[&str]) -> Self {
        let root =
            std::env::temp_dir().join(format!("mdkg-api-lane-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir_all(root.join(".mdkg/work")).expect("fixture");
        std::fs::create_dir_all(root.join(".mdkg/agents")).expect("fixture");
        let root = std::fs::canonicalize(root).expect("fixture");
        let write = |path: &str, text: &str| std::fs::write(root.join(path), text).expect(path);
        write(
            ".mdkg/config.json",
            &json!({
                "schema_version": 3, "format_version": "0.7", "graph_id": GRAPH,
                "work": {"location": "git"}
            })
            .to_string(),
        );
        for name in names {
            write(
                &format!(".mdkg/agents/{name}.json"),
                &json!({
                    "schema": "mdkg.agent.v1", "harness": "codex", "role": "reviewer",
                    "reports_to": "orchestrator", "mode": "auto"
                })
                .to_string(),
            );
        }
        write(
            ".mdkg/work/task-lane.md",
            &format!(
                "---\nid: {NODE}\ntype: task\ntitle: Fixture lane\nstatus: todo\n\
                 created: 2026-12-11T00:00:00.000Z\nupdated: 2026-12-11T00:00:00.000Z\n---\nBody.\n"
            ),
        );
        test_git::init(&root, "main");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "fixture"]);
        Self { root }
    }

    /// `session.open` of a reviewer session on NODE as `actor`, under
    /// `key`, naming `lane` or none.
    fn open(&self, actor: &str, key: &str, lane: Option<&str>) -> Report<MovedData> {
        let caller = Caller {
            actor: None,
            ..Caller::this_process()
        };
        let call = Kernel::new(Options::default())
            .open(&self.root, OpenOptions::default())
            .expect("the graph")
            .call_via_with(
                caller,
                Some(actor.to_owned()),
                Transport::Library,
                None,
                Default::default(),
            )
            .expect("a call");
        let req = OpenRequest {
            key: key.into(),
            kind: "reviewer".into(),
            owner: Some("external".into()),
            task: Some(NODE.into()),
            lane: lane.map(Into::into),
            ..OpenRequest::default()
        };
        call.run_as("session.open", req)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn git(root: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(["-c", "core.hooksPath=/dev/null"])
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

/// The lane an open recorded, which must have succeeded.
fn opened(report: Report<MovedData>, what: &str) -> Option<String> {
    assert_eq!(report.failure, None, "{what}: {:?}", report.diagnostics);
    report.data.expect("data").session.lane
}

/// F6 (V3): a legal reviewer name outside the short-token grammar, with a
/// `.` and a `:` or 100 characters long, opens its first session on a free
/// task, its lane left out or named; a second live one in its lane is
/// refused as busy, and another lane as not its own.
#[test]
fn a_reviewer_named_outside_the_short_token_grammar_opens_its_first_session() {
    let long = format!("rev-{}", "a".repeat(96));
    assert_eq!(long.len(), 100);
    let fx = Fixture::new(&["rev.one:x", &long]);
    for (name, named) in [("rev.one:x", false), (long.as_str(), true)] {
        let lane = named.then_some(name);
        let first = opened(fx.open(name, &format!("{name}/1"), lane), name);
        assert_eq!(first.as_deref(), Some(name), "its lane is its name");
        // The duplicate: its own lane again, left out or named.
        for again in [None, Some(name)] {
            let busy = fx.open(name, &format!("{name}/2"), again);
            assert_eq!(busy.failure, Some(ErrorKind::Conflict), "{name}: {again:?}");
            assert_eq!(busy.diagnostics[0].code, Code::SessionTaskBusy);
        }
        let other = fx.open(name, &format!("{name}/3"), Some("r-neon-1"));
        assert_eq!(other.diagnostics[0].code, Code::ApiActorNotAllowed);
    }
    // Each lane holds one live session: both reviewers are open at once.
}

#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
