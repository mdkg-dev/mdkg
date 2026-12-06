//! Workspace-qualified legacy handles, as `show` and `context pin` read
//! them.

use std::fs;
use std::process::Command;

use serde_json::Value;

use crate::fixture::two_ws_repo;
use crate::helpers::{apply, codes, field, id_of, isolated, run, scratch, shown};

#[test]
fn workspace_qualified_legacy_handles_resolve_to_each_workspace_s_node() {
    let dir = scratch();
    let repo = two_ws_repo(&dir, "qualified");
    // On the 0.6 graph, as 0.6 reads them.
    for handle in ["root:task-1", "aux:task-1"] {
        assert_eq!(shown(&repo, handle), Ok("task-1".to_string()), "{handle}");
    }

    apply(&repo, &[]);
    let root = id_of(&fs::read_to_string(repo.join(".mdkg/work/task-1-first.md")).expect("root"));
    let aux_text = fs::read_to_string(repo.join("aux/.mdkg/work/task-1-aux.md")).expect("aux");
    let aux = id_of(&aux_text);
    assert_ne!(root, aux);
    assert_eq!(field(&aux_text, "relates"), format!("[{root}]"));
    for (handle, id) in [
        ("root:task-1", &root),
        ("aux:task-1", &aux),
        ("ROOT:TASK-1", &root),
        (&format!("root:{root}"), &root),
    ] {
        assert_eq!(shown(&repo, handle).as_ref(), Ok(id), "{handle}");
    }
    // Unqualified, task-1 is either workspace's: ambiguous, as before.
    let (code, out) = shown(&repo, "task-1").expect_err("two task-1s");
    assert_eq!(code, 7, "{out}");
    assert!(codes(&out).contains(&"node.ambiguous".to_string()), "{out}");
    // A workspace the graph doesn't have, or one without that id, names
    // nothing.
    for handle in ["nope:task-1", "aux:task-2"] {
        let (code, out) = shown(&repo, handle).expect_err(handle);
        assert_eq!(code, 3, "{handle}: {out}");
        assert!(codes(&out).contains(&"node.not_found".to_string()), "{out}");
    }
    let (code, out) = run(&repo, &["validate"]);
    assert_eq!(code, 0, "{out}");
}

/// `context pin` takes a workspace-qualified legacy id and pins that
/// workspace's node; a workspace the graph doesn't have names nothing.
#[test]
fn a_qualified_legacy_id_pins_that_workspace_s_node() {
    let dir = scratch();
    let repo = two_ws_repo(&dir, "pin");
    apply(&repo, &[]);
    let aux = id_of(&fs::read_to_string(repo.join("aux/.mdkg/work/task-1-aux.md")).expect("aux"));
    // A pin commits, which a commit date set in the environment stops.
    let pin = |handle: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd)
            .env_remove("GIT_AUTHOR_DATE")
            .env_remove("GIT_COMMITTER_DATE")
            .arg("--root")
            .arg(&repo)
            .args(["--as", "a-worker", "context", "pin", handle])
            .args(["--by", "a-worker", "--permanent", "--json"]);
        let out = cmd.output().expect("run mdkg");
        let envelope: Value = serde_json::from_slice(&out.stdout).expect("JSON");
        (out.status.code().unwrap_or(-1), envelope)
    };
    let (code, out) = pin("aux:task-1");
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["pin"]["id"], aux.as_str(), "{out}");
    for handle in ["nope:task-1", "aux:task-9"] {
        let (code, out) = pin(handle);
        assert_ne!(code, 0, "{handle}: {out}");
        assert!(
            codes(&out).contains(&"context.foreign_pin".to_string()),
            "{out}"
        );
    }
}
