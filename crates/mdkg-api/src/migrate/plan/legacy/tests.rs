use super::super::tests::{source, task};
use super::super::{ForeignNode, mint, plan};
use super::*;

const G: &str = "0192f4c2-1b2a-7c3d-8e4f-0123456789ab";

fn file(path: &str, content: &str) -> NodeFile {
    NodeFile {
        path: path.into(),
        content: content.into(),
        ws: "root".into(),
    }
}

#[test]
fn a_sidecar_s_node_is_a_new_file_and_workflow_fields_name_new_ids() {
    let sidecar = ".mdkg/archive/archive.a/a.txt.md";
    let s = source(vec![
        task(1, "", ""),
        file(
            sidecar,
            "---\nid: archive.a\ntype: archive\ntitle: A\nartifacts: []\nrelates: [task-1]\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\n# Archive Entry\n",
        ),
        file(
            ".mdkg/work/order.a.md",
            "---\nid: order.a\ntype: work_order\ntitle: O\nwork_id: root:task-1\nrequest_ref: archive.a\nrequester: user.a\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\n",
        ),
    ]);
    let p = plan(&s).expect("plan");
    let new = |legacy: &str, ty: &str, path: &str| {
        format!(
            "{ty}-{}",
            mint::node_uuid(G, legacy, "2026-10-24", path).unwrap()
        )
    };
    let (task1, archive) = (
        new("task-1", "task", "work/task-1-t.md"),
        new("archive.a", "archive", "archive/archive.a/a.txt.md"),
    );
    assert!(!p.files.iter().any(|f| f.path == sidecar), "{:?}", p.files);
    let node = p
        .files
        .iter()
        .find(|f| f.path == ".mdkg/work/archive/archive.a/a.txt.md")
        .expect("the archive's node");
    assert_eq!(node.before, "", "a new file");
    let text = node.content.as_deref().expect("content");
    assert!(
        text.contains(&format!("\nid: {archive}\nlegacy_id: archive.a\n")),
        "{text}"
    );
    assert!(
        text.contains("\nartifacts: [.mdkg/archive/archive.a/]\n"),
        "{text}"
    );
    assert!(text.contains(&format!("\nrelates: [{task1}]\n")), "{text}");
    let order = p
        .files
        .iter()
        .find(|f| f.path == ".mdkg/work/order.a.md")
        .and_then(|f| f.content.as_deref())
        .expect("order");
    assert!(order.contains(&format!("\nwork_id: {task1}\n")), "{order}");
    assert!(
        order.contains(&format!("\nrequest_ref: {archive}\n")),
        "{order}"
    );
    assert!(order.contains("\nrequester: user.a\n"), "{order}");
}

#[test]
fn an_artifact_is_added_once_to_a_list_or_a_new_key() {
    let with = "---\nid: a\nartifacts: [x]\ntags: []\n---\nBody\n";
    let out = with_artifact(with, "a.md", "dir/").expect("added");
    assert_eq!(
        out,
        "---\nid: a\nartifacts: [x, dir/]\ntags: []\n---\nBody\n"
    );
    assert_eq!(with_artifact(&out, "a.md", "dir/").expect("same"), out);
    let scalar = "---\nid: a\nartifacts: x\n---\n";
    assert_eq!(with_artifact(scalar, "a.md", "dir/").expect("kept"), scalar);
    let without = "---\r\nid: a\r\n---\r\nBody\r\n";
    assert_eq!(
        with_artifact(without, "a.md", "dir/").expect("added"),
        "---\r\nid: a\r\nartifacts: [dir/]\r\n---\r\nBody\r\n"
    );
}

#[test]
fn only_strings_that_may_name_nodes_are_rewritten() {
    for (key, node_type) in [
        ("agent_id", "work"),
        ("work_id", "work_order"),
        ("work_order_id", "receipt"),
        ("work_order_id", "dispute"),
        ("receipt_id", "dispute"),
        ("target_id", "feedback"),
        ("target_id", "proposal"),
        ("request_ref", "work_order"),
    ] {
        assert!(is_relationship_key(key, node_type), "{node_type}.{key}");
    }
    for (key, node_type) in [
        ("target_id", "task"),
        ("legacy_id", "work"),
        ("x_acme_owner_id", "work"),
        ("x-acme.owner_id", "work"),
        ("work_version", "work_order"),
    ] {
        assert!(!is_relationship_key(key, node_type), "{node_type}.{key}");
    }
    assert!(is_opaque_refs_key("scope_refs", "loop"));
    assert!(!is_opaque_refs_key("scope_refs", "goal"));
    assert!(!is_opaque_refs_key("x_acme_refs", "loop"));
}

fn new_id(legacy: &str, ty: &str, path: &str) -> String {
    format!(
        "{ty}-{}",
        mint::node_uuid(G, legacy, "2026-10-24", path).unwrap()
    )
}

fn content<'a>(p: &'a super::super::Plan, path: &str) -> &'a str {
    p.files
        .iter()
        .find(|f| f.path == path)
        .and_then(|f| f.content.as_deref())
        .unwrap_or_else(|| panic!("no {path} in {:?}", p.files))
}

/// An archive folder whose path the list syntax would split or trim stops
/// the plan; one it can hold reads back as exactly that one item.
#[test]
fn an_archive_folder_reads_back_as_one_artifact_or_stops_the_plan() {
    let sidecar = "---\nid: archive.a\ntype: archive\ntitle: A\nartifacts: [notes.txt]\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\n";
    for dir in ["a,b", "a]b", "a[b", "a\rb", "a\nb"] {
        let item = format!(".mdkg/archive/{dir}/");
        let e = with_artifact(sidecar, "a.md", &item).expect_err(dir);
        assert!(
            e.message.contains("can't be listed"),
            "{dir}: {}",
            e.message
        );
    }
    for item in ["", " .mdkg/archive/a/", ".mdkg/archive/a/\u{feff}"] {
        with_artifact(sidecar, "a.md", item).expect_err(item);
    }
    let comma = source(vec![file(".mdkg/archive/a,b/a.md", sidecar)]);
    let e = plan(&comma).expect_err("a comma");
    assert_eq!(e.path, ".mdkg/archive/a,b/a.md");

    let p = plan(&source(vec![file(".mdkg/archive/archive.a/a.md", sidecar)])).expect("plan");
    let node = content(&p, ".mdkg/work/archive/archive.a/a.md");
    let parsed = mdkg_format::frontmatter::parse(node, "a.md").expect("reads back");
    assert_eq!(
        parsed
            .frontmatter
            .get("artifacts")
            .and_then(|v| v.as_list()),
        Some(
            &[
                "notes.txt".to_string(),
                ".mdkg/archive/archive.a/".to_string()
            ][..]
        )
    );
}

/// Relationship values in any case, qualified or not, in lists and in a
/// template's own keys (renamed `x-local.*` after they're rewritten); a
/// URI or an id no node has stays; an unqualified id two workspaces share
/// names the writing node's own; a node that left git or that only
/// another branch holds goes to the body.
#[test]
fn relationship_values_name_new_ids_in_any_case_and_template_keys() {
    let aux_task = NodeFile {
        path: "aux/.mdkg/work/task-1-t.md".into(),
        content: "---\nid: task-1\ntype: task\ntitle: Aux\nstatus: todo\npriority: 1\ntags: []\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\n".into(),
        ws: "aux".into(),
    };
    let chk = file(
        ".mdkg/work/chk-1-c.md",
        "---\nid: chk-1\ntype: checkpoint\ntitle: Did\nstatus: done\nscope: [task-1]\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\nDone.\n",
    );
    let work = file(
        ".mdkg/work/work.a.md",
        "---\nid: work.a\ntype: work\ntitle: W\nagent_id: TASK-1\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\n",
    );
    let order = file(
        ".mdkg/work/order.a.md",
        "---\nid: order.a\ntype: work_order\ntitle: O\nwork_id: ROOT:WORK.A\nvalidation_policy_ref: AUX:TASK-1\n\
         trigger_ref: chk-1\nrequest_ref: task-9\napproval_ref: task-1\n\
         reviewer_id: [Task-1, https://example.invalid/x, archive://archive.a, nope-9, aux:nope-1]\n\
         created: 2026-10-24\nupdated: 2026-10-24\n---\n# Overview\n\nO.\n",
    );
    let aux_work = NodeFile {
        path: "aux/.mdkg/work/work.b.md".into(),
        content: "---\nid: work.b\ntype: work\ntitle: B\nagent_id: task-1\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\n".into(),
        ws: "aux".into(),
    };
    let mut s = source(vec![task(1, "", ""), chk, work, order, aux_task, aux_work]);
    s.workspaces = vec!["root".into(), "aux".into()];
    s.folders.insert("aux".into(), "aux/.mdkg/".into());
    const NF: &str = "0192f3a4-0000-7000-8000-000000000009";
    s.foreign = vec![ForeignNode {
        legacy_id: "task-9".into(),
        id: Some(format!("task-{NF}")),
        node_id: None,
        node_type: "task".into(),
        status: Some("todo".into()),
        created: "2026-10-24".into(),
        path: "work/task-9-x.md".into(),
        ws: "root".into(),
    }];
    let p = plan(&s).expect("plan");
    let id_in = |path: &str| {
        content(&p, path)
            .lines()
            .find_map(|l| l.strip_prefix("id: "))
            .expect("id")
            .to_string()
    };
    let (task1, aux1) = (
        id_in(".mdkg/work/task-1-t.md"),
        id_in("aux/.mdkg/work/task-1-t.md"),
    );
    assert_ne!(task1, aux1);
    let work_a = new_id("work.a", "work", "work/work.a.md");
    let w = content(&p, ".mdkg/work/work.a.md");
    assert!(w.contains(&format!("\nagent_id: {task1}\n")), "{w}");
    let b = content(&p, "aux/.mdkg/work/work.b.md");
    assert!(b.contains(&format!("\nagent_id: {aux1}\n")), "{b}");

    let o = content(&p, ".mdkg/work/order.a.md");
    for line in [
        format!("work_id: {work_a}"),
        format!("validation_policy_ref: {aux1}"),
        format!("x-local.approval_ref: {task1}"),
        format!(
            "x-local.reviewer_id: [{task1}, https://example.invalid/x, archive://archive.a, nope-9, aux:nope-1]"
        ),
    ] {
        assert!(o.contains(&format!("\n{line}\n")), "{line}: {o}");
    }
    // Left the frontmatter for the body, by what each names.
    assert!(
        !o.contains("\ntrigger_ref:") && !o.contains("\nrequest_ref:"),
        "{o}"
    );
    assert!(
        o.contains("request_ref: task-0192f3a4-0000-7000-8000-000000000009 (task-9, on another branch); trigger_ref: chk-1 (a checkpoint or finished test, now a log record)"),
        "{o}"
    );
    assert!(
        p.warnings
            .iter()
            .any(|w| w.code == "migrate.key_converted" && w.message.contains("approval_ref")),
        "{:?}",
        p.warnings
    );
}

#[test]
fn moved_records_only_what_this_branch_holds_no_node_for() {
    let mut removed = Vec::new();
    for (target, kept) in [
        (Target::Node("task-x".into()), false),
        (Target::Unknown, false),
        (Target::Converted("root:chk-1".into()), true),
        (Target::Elsewhere("task-y".into()), true),
        (Target::ElsewhereRecord, true),
    ] {
        assert_eq!(moved("k", "i", &target, &mut removed), kept, "{target:?}");
    }
    assert_eq!(
        removed,
        [
            (
                "k".to_string(),
                "i (a checkpoint or finished test, now a log record)".to_string()
            ),
            ("k".to_string(), "task-y (i, on another branch)".to_string()),
            (
                "k".to_string(),
                "i (a checkpoint or finished test on another branch)".to_string()
            ),
        ]
    );
}
