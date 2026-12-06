//! Agent workflow relationships and the dry run's text.

use std::collections::BTreeMap;
use std::fs;

use crate::fixture::{RELATIONSHIPS, repo};
use crate::helpers::{apply, field, id_of, mdkg, run, scratch, shown};

#[test]
fn workflow_relationship_fields_name_the_migrated_nodes() {
    let dir = scratch();
    let repo = repo(&dir, "workflow");
    apply(&repo, &[]);
    let work = repo.join(".mdkg/work");
    let read = |file: &str| fs::read_to_string(work.join(file)).expect(file);
    let id_by_legacy: BTreeMap<String, String> = [
        "agent.fixture.md",
        "work.fixture.md",
        "order.fixture.md",
        "receipt.fixture.md",
    ]
    .iter()
    .map(|f| {
        let text = read(f);
        (field(&text, "legacy_id").to_string(), id_of(&text))
    })
    .collect();
    for (file, key, target) in RELATIONSHIPS {
        let text = read(file);
        let legacy = target.trim_start_matches("root:");
        let id = &id_by_legacy[legacy];
        assert_eq!(field(&text, key), id, "{file}: {key}");
        // The id names the node, as a handle and by its 0.6 id.
        assert_eq!(shown(&repo, id).as_ref(), Ok(id), "{file}: {key}");
        assert_eq!(shown(&repo, legacy).as_ref(), Ok(id), "{file}: {key}");
    }
    // A string naming no node stays as written, and opaque `*_refs` as
    // before.
    assert_eq!(
        field(&read("receipt.fixture.md"), "cost_ref"),
        "cost.redacted"
    );
    assert_eq!(
        field(&read("order.fixture.md"), "requester"),
        "user.example"
    );
    assert_eq!(
        field(&read("proposal.fixture.md"), "evidence_refs"),
        format!("[{}]", id_by_legacy["receipt.fixture"])
    );
    let (code, out) = run(&repo, &["validate"]);
    assert_eq!(code, 0, "{out}");
}

#[test]
fn the_dry_run_s_text_says_which_nodes_are_kept_as_plain_nodes() {
    let dir = scratch();
    let repo = repo(&dir, "text");
    let out = mdkg(&repo, &["migrate", "--dry-run"]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(
            "  nodes: 10 keep their place with new ids (8 loops, archives and agent \
             workflow nodes kept as plain nodes)\n"
        ),
        "{text}"
    );
    let lower = text.to_lowercase();
    assert!(
        !lower.contains("tier c") && !lower.contains("tier-c"),
        "{text}"
    );
    // JSON keeps its names.
    let (code, out) = run(&repo, &["migrate", "--dry-run"]);
    assert_eq!(code, 0, "{out}");
    assert_eq!(out["data"]["counts"]["tier_c"], 8, "{out}");
    assert!(
        out["data"]["warnings"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|w| w["code"] == "migrate.tier_c_kept"),
        "{out}"
    );
}
