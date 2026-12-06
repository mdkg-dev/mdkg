//! The 0.6 graphs the tests migrate.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::common;
use crate::helpers::{Scratch, commit, copy_tree, git};

pub(crate) const TASK: &str = "---
id: task-1
type: task
title: First task
status: todo
priority: 1
created: 2026-10-18
updated: 2026-10-18
---
# Overview

Body.

# Requirements

- R1: The migration shall keep this task.

# Out of scope

Other graphs.

# Done when

It migrates.
";

pub(crate) const CHK: &str = "---
id: chk-1
type: checkpoint
title: First checkpoint
checkpoint_kind: implementation
status: done
scope: [task-1]
created: 2026-10-19
updated: 2026-10-19
---
# Summary

Did task-1.
";

pub(crate) const SIDECAR: &str = "---
id: archive.fixture
type: archive
title: Fixture notes
archive_kind: source
source_path: external:notes.txt
stored_path: source/notes.txt
compressed_path: notes.txt.zip
mime_type: text/plain
byte_size: 5
sha256: sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
compressed_sha256: sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
visibility: private
provenance: local-copy
ingest_status: compressed
tags: []
owners: []
links: []
artifacts: []
relates: []
refs: []
aliases: []
created: 2026-06-24
updated: 2026-07-13
---
# Archive Entry

Archived source: notes.txt

# Provenance

Copied by hand.
";

/// Bytes no UTF-8 reader would keep: a ZIP's header and a stray byte.
pub(crate) const ZIP: &[u8] = b"PK\x03\x04\x14\x00\x00\x00\xff\xfe notes";

/// One 0.6 agent workflow node: `id`, `type`, then `extra` keys.
pub(crate) fn workflow(id: &str, node_type: &str, extra: &str) -> String {
    format!(
        "---\nid: {id}\ntype: {node_type}\ntitle: The {id} node\nversion: 0.1.0\n{extra}tags: []\nrelates: []\nrefs: []\ncreated: 2026-10-18\nupdated: 2026-10-18\n---\n# Overview\n\nA {node_type}.\n"
    )
}

/// Each workflow relationship the fixture writes: file, key, 0.6 target.
pub(crate) const RELATIONSHIPS: &[(&str, &str, &str)] = &[
    ("work.fixture.md", "agent_id", "agent.fixture"),
    ("order.fixture.md", "work_id", "work.fixture"),
    ("receipt.fixture.md", "work_order_id", "order.fixture"),
    ("feedback.fixture.md", "target_id", "work.fixture"),
    ("dispute.fixture.md", "work_order_id", "order.fixture"),
    ("dispute.fixture.md", "receipt_id", "receipt.fixture"),
    ("proposal.fixture.md", "target_id", "root:work.fixture"),
];

/// A 0.6 graph on main: a task and its checkpoint, an archive (its sidecar and ZIP in their
/// own folder, as 0.6 kept them) and a chain of agent workflow nodes.
pub(crate) fn repo(dir: &Scratch, name: &str) -> PathBuf {
    let repo = dir.0.join(name);
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    fs::create_dir_all(repo.join(".mdkg/work")).expect("work");
    fs::create_dir_all(repo.join(".mdkg/archive/archive.fixture")).expect("archive");
    copy_tree(&conformance.join("base"), &repo);
    let files: Vec<(&str, String)> = vec![
        (".mdkg/work/task-1-first.md", TASK.into()),
        (".mdkg/work/chk-1-first.md", CHK.into()),
        (".mdkg/archive/archive.fixture/notes.txt.md", SIDECAR.into()),
        (
            ".mdkg/work/agent.fixture.md",
            workflow("agent.fixture", "spec", "spec_kind: agent\n"),
        ),
        (
            ".mdkg/work/work.fixture.md",
            workflow("work.fixture", "work", "agent_id: agent.fixture\n"),
        ),
        (
            ".mdkg/work/order.fixture.md",
            workflow(
                "order.fixture",
                "work_order",
                "work_id: work.fixture\nwork_version: 0.1.0\nrequester: user.example\n",
            ),
        ),
        (
            ".mdkg/work/receipt.fixture.md",
            workflow(
                "receipt.fixture",
                "receipt",
                "work_order_id: order.fixture\ncost_ref: cost.redacted\n",
            ),
        ),
        (
            ".mdkg/work/feedback.fixture.md",
            workflow("feedback.fixture", "feedback", "target_id: work.fixture\n"),
        ),
        (
            ".mdkg/work/dispute.fixture.md",
            workflow(
                "dispute.fixture",
                "dispute",
                "work_order_id: order.fixture\nreceipt_id: receipt.fixture\n",
            ),
        ),
        (
            ".mdkg/work/proposal.fixture.md",
            workflow(
                "proposal.fixture",
                "proposal",
                "target_id: root:work.fixture\nevidence_refs: [receipt.fixture]\n",
            ),
        ),
        (
            ".gitignore",
            ".mdkg/index/\n.mdkg/archive/**/source/\n".into(),
        ),
    ];
    for (path, text) in files {
        fs::write(repo.join(path), text).expect("write");
    }
    fs::write(
        repo.join(".mdkg/archive/archive.fixture/notes.txt.zip"),
        ZIP,
    )
    .expect("zip");
    common::test_git::init(&repo, "main");
    git(&repo, &["add", "."]);
    commit(&repo, "init");
    repo
}

/// A graph of two workspaces, `root` and `aux`, each with its own `task-1`,
/// and a root task whose title holds qualified handles.
pub(crate) fn two_ws_repo(dir: &Scratch, name: &str) -> PathBuf {
    let repo = dir.0.join(name);
    let conformance = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../conformance");
    fs::create_dir_all(repo.join(".mdkg/work")).expect("work");
    fs::create_dir_all(repo.join("aux/.mdkg/work")).expect("aux");
    copy_tree(&conformance.join("base"), &repo);
    let config = repo.join(".mdkg/config.json");
    let mut cfg: Value =
        serde_json::from_str(&fs::read_to_string(&config).expect("config")).expect("json");
    cfg["workspaces"]["aux"] = serde_json::json!({
        "path": "aux", "enabled": true, "mdkg_dir": ".mdkg", "visibility": "private"
    });
    fs::write(&config, serde_json::to_string_pretty(&cfg).expect("json")).expect("config");
    fs::write(repo.join(".mdkg/work/task-1-first.md"), TASK).expect("root task");
    fs::write(
        repo.join("aux/.mdkg/work/task-1-aux.md"),
        TASK.replace("First task", "Aux task")
            .replace("priority: 1\n", "priority: 1\nrelates: [root:task-1]\n"),
    )
    .expect("aux task");
    // A title that holds qualified handles names no node by them.
    fs::write(
        repo.join(".mdkg/work/task-2-titled.md"),
        TASK.replace("id: task-1", "id: task-2")
            .replace("First task", "Follow up nope:task-1 and aux:task-2"),
    )
    .expect("titled task");
    fs::write(repo.join(".gitignore"), ".mdkg/index/\n").expect("ignore");
    common::test_git::init(&repo, "main");
    git(&repo, &["add", "."]);
    commit(&repo, "init");
    repo
}
