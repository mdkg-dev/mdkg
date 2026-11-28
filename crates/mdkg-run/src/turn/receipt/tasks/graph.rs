//! The launcher's task evidence for advisory receipts: the span's immutable
//! [`Snapshot`], read through the kernel's receipt graph interpretation
//! ([`mdkg_api::records::receipt::TaskGraphs`]), and the named tasks' tag
//! lookup. Snapshot capture has its own 30 s/16 MiB budget; the graph
//! interpretation's limits are the kernel's.

use std::collections::BTreeSet;
use std::path::Path;

use mdkg_api::records::receipt::{Captured, TaskGraphs};
use mdkg_session::RunError;
use mdkg_session::mail::{HeldNode, TaskTags};
use mdkg_session::state::Pinned;

use super::snapshot::Snapshot;
use super::{Evidence, Metadata, Resolver, Task};
use crate::turn::receipt::GitSpan;

impl Captured for Snapshot {
    fn policy_roots(&self) -> BTreeSet<String> {
        Snapshot::policy_roots(self)
    }
    fn config(&self, graph_root: &str) -> Result<&[u8], String> {
        Snapshot::config(self, graph_root)
    }
    fn directory(&self, path: &str) -> Result<(), String> {
        Snapshot::directory(self, path)
    }
    fn paths(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        Box::new(Snapshot::paths(self))
    }
}

/// The span's snapshot and the graphs it holds below the selected root.
struct Adapter {
    snapshot: Snapshot,
    graphs: TaskGraphs,
}

impl Adapter {
    fn new(snapshot: Snapshot, selected_root: &str) -> Result<Self, String> {
        let graphs = TaskGraphs::new(&snapshot, selected_root)?;
        Ok(Self { snapshot, graphs })
    }
}

impl Resolver for Adapter {
    fn validate(&self, span: &GitSpan) -> Result<(), String> {
        self.snapshot.validate(span)
    }
    fn roots(&self) -> &[String] {
        self.graphs.roots()
    }
    fn candidate(&self, path: &str) -> bool {
        self.graphs.candidate(path)
    }
    fn resolve(&self, path: &str, bytes: &[u8]) -> Result<Option<Task>, String> {
        Ok(self.graphs.resolve(path, bytes)?.map(|doc| Task {
            key: doc.key,
            done: doc.done,
            metadata: Metadata {
                node_type: doc.node_type,
                title: doc.title,
            },
        }))
    }
    fn unique_identities(&self, path: &str, bytes: &[u8]) -> Result<Vec<String>, String> {
        self.graphs.unique_identities(path, bytes)
    }
}

/// The task evidence of `span` in the graph at `graph_root`
/// (repository-relative), from the span's immutable objects only.
pub fn collect(pin: &Pinned, span: &GitSpan, graph_root: &str) -> Result<Evidence, RunError> {
    let snapshot = Snapshot::capture(pin, span)?;
    let adapter = Adapter::new(snapshot, graph_root).map_err(|reason| {
        RunError::failure(
            mdkg_session::error::CODE_AGENT_FAILED,
            format!("receipt task evidence unavailable: {reason}"),
        )
    })?;
    super::collect(pin, span, &adapter)
}

// DECISION: An assignment without a held node lease cannot opt the turn
// into helpers. The turn journal names the unreadable task.
/// Whether any of `tasks`, each read at the node lease `held` names for it,
/// carries `tag`; a task with no held lease or no readable node is named
/// unreadable.
pub fn tasks_have_tag(
    mail: &crate::CliMail,
    tasks: &[String],
    held: &[HeldNode],
    tag: &str,
) -> TaskTags {
    if tasks.is_empty() {
        return TaskTags::default();
    }
    let trust = mdkg_git::WorktreeTrust {
        common: mail.trusted_common.clone(),
        worktree: mail.trusted_worktree.clone(),
    };
    mdkg_git::with_worktree_trust(&trust, || {
        let Ok(reader) = mdkg_api::records::TaskTagReader::open(&mail.root) else {
            return TaskTags {
                matched: false,
                unreadable: tasks.to_vec(),
            };
        };
        let mut result = TaskTags::default();
        for id in tasks {
            let found = held
                .iter()
                .filter(|node| {
                    node.key
                        .rsplit_once('#')
                        .map_or(node.key.as_str(), |(_, key)| key)
                        == id
                })
                .find_map(|node| reader.has_tag(id, Path::new(&node.scope), tag));
            match found {
                Some(tagged) => result.matched |= tagged,
                None => result.unreadable.push(id.clone()),
            }
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::receipt::harvest;
    use mdkg_format::node::WORK_TYPES;
    use mdkg_graph::config;
    use serde_json::{Value, json};
    use std::{fs, path::PathBuf, process::Command};

    const ID: &str = "task-0192f3a4-0000-7000-8000-000000000001";
    const FILE: &str = ".mdkg/work/any-name.md";
    struct Repo(PathBuf);
    impl Repo {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("mdkg-receipt-adapter-{}", uuid::Uuid::now_v7()));
            fs::create_dir(&dir).unwrap();
            let repo = Self(fs::canonicalize(dir).unwrap());
            repo.git(&["init", "-q", "-b", "main"]);
            repo
        }
        fn git(&self, args: &[&str]) -> String {
            let mut cmd = Command::new("git");
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("GIT_") {
                    cmd.env_remove(key);
                }
            }
            let out = cmd
                .current_dir(&self.0)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout)
                .unwrap()
                .trim_end()
                .to_string()
        }
        fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        fn commit(&self) -> String {
            self.git(&["add", "--all"]);
            self.git(&["commit", "--quiet", "--allow-empty", "-m", "fixture"]);
            self.git(&["rev-parse", "HEAD"])
        }
        fn pin(&self) -> Pinned {
            Pinned {
                top: self.0.clone(),
                git_dir: self.0.join(".git"),
            }
        }
        fn evidence(&self, start: &str) -> Result<Evidence, RunError> {
            collect(&self.pin(), &harvest(&self.pin(), Some(start))?, "")
        }
    }
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config() -> Value {
        json!({"schema_version":3,"format_version":"0.7","graph_id":"0192f3a4-0000-7000-8000-000000000099"})
    }
    fn node(status: &str) -> String {
        format!(
            "---\nid: {ID}\ntype: task\ntitle: Fixture\nstatus: {status}\ncreated: 2026-10-24\nupdated: 2026-10-24\n---\nBody\n"
        )
    }

    #[test]
    fn supervisor_tag_lookup_reads_only_named_tasks() {
        let repo = Repo::new();
        repo.write(config::CONFIG_PATH, config().to_string());
        let mut mail = crate::CliMail::new("unused".into(), repo.0.clone(), "lane".into());
        mail.trusted_common = Some(repo.0.join(".git"));
        mail.trusted_worktree = Some(repo.0.clone());
        let named = [ID.to_owned()];
        let held = [HeldNode {
            key: format!(".mdkg#{ID}"),
            scope: FILE.to_owned(),
        }];
        repo.write(FILE, node("todo"));
        repo.commit();
        assert_eq!(
            tasks_have_tag(&mail, &named, &held, "computer-use"),
            TaskTags::default()
        );
        repo.write(FILE, node("todo\ntags: [computer-use]"));
        repo.write(".mdkg/work/unrelated.md", b"not a node");
        let unreadable = TaskTags {
            matched: false,
            unreadable: named.to_vec(),
        };
        assert_eq!(
            tasks_have_tag(&mail, &named, &[], "computer-use"),
            unreadable
        );
        let unknown = "task-0192f3a4-0000-7000-8000-000000000002".to_owned();
        let tasks = [named[0].clone(), unknown.clone()];
        assert_eq!(
            tasks_have_tag(&mail, &tasks, &held, "computer-use"),
            TaskTags {
                matched: true,
                unreadable: vec![unknown]
            },
        );
        assert_eq!(
            tasks_have_tag(&mail, &[], &[], "computer-use"),
            TaskTags::default()
        );
        for body in [
            node("todo\ntags: [computer-use]").replace(ID, &tasks[1]),
            "not a node either".to_owned(),
        ] {
            repo.write(FILE, body);
            assert_eq!(
                tasks_have_tag(&mail, &named, &held, "computer-use"),
                unreadable
            );
        }
    }

    fn setup() -> (Repo, String) {
        let r = Repo::new();
        r.write(config::CONFIG_PATH, config().to_string());
        r.write(FILE, node("todo"));
        let start = r.commit();
        r.write(FILE, node("done"));
        r.commit();
        (r, start)
    }

    #[test]
    fn every_work_type_is_collected_from_its_actual_type() {
        let r = Repo::new();
        r.write(config::CONFIG_PATH, config().to_string());
        let mut nodes = Vec::new();
        for (i, kind) in mdkg_format::node::WORK_TYPES.iter().enumerate() {
            // Deliberately retain a task prefix: a filename or ID hint is
            // not the node's actual type.
            let id = format!("task-0192f3a4-0000-7000-8000-{:012x}", i + 1);
            let mut text = node("todo")
                .replace(ID, &id)
                .replace("type: task", &format!("type: {kind}"))
                .replace("title: Fixture", &format!("title: Fixture {kind}"));
            if *kind == "goal" {
                text = text.replace(
                    "status: todo",
                    "status: todo\ngoal_state: active\ngoal_condition: fixture",
                );
            }
            let path = format!(".mdkg/work/{kind}.md");
            r.write(&path, &text);
            nodes.push((path, text, format!(".mdkg#{id}")));
        }
        let start = r.commit();
        for (path, text, _) in &nodes {
            r.write(path, text.replace("status: todo", "status: done"));
        }
        r.commit();
        let actual = r.evidence(&start).unwrap();
        let keys: BTreeSet<_> = nodes.iter().map(|(_, _, key)| key.clone()).collect();
        assert_eq!(actual.touched.into_iter().collect::<BTreeSet<_>>(), keys);
        assert_eq!(
            actual
                .completed
                .iter()
                .map(|c| c.node.clone())
                .collect::<BTreeSet<_>>(),
            keys
        );
        for (i, kind) in WORK_TYPES.iter().enumerate() {
            let key = &nodes[i].2;
            let completion = actual.completed.iter().find(|c| &c.node == key).unwrap();
            assert_eq!(actual.metadata[completion].node_type, *kind);
            assert_eq!(actual.metadata[completion].title, format!("Fixture {kind}"));
        }
    }

    #[test]
    fn retyped_ids_retain_distinct_coordinator_keys() {
        let r = Repo::new();
        r.write(config::CONFIG_PATH, config().to_string());
        r.write(FILE, node("done"));
        let start = r.commit();
        let id = ID.replacen("task-", "bug-", 1);
        r.write(
            FILE,
            node("done")
                .replace(ID, &id)
                .replace("type: task", "type: bug"),
        );
        r.commit();
        let actual = r.evidence(&start).unwrap();
        // The coordinator key contains the typed id. Preserve that contract;
        // this is an observed new done key, not a claim of new authorship.
        assert_eq!(
            actual.touched,
            [format!(".mdkg#{id}"), format!(".mdkg#{ID}")]
        );
        assert_eq!(actual.completed.len(), 1);
        assert_eq!(actual.completed[0].node, format!(".mdkg#{id}"));
        assert_eq!(actual.metadata[&actual.completed[0]].node_type, "bug");
    }

    #[test]
    fn committed_graph_ignores_current_checkout_config_and_node_bytes() {
        let (r, start) = setup();
        r.write(config::CONFIG_PATH, b"invalid current configuration");
        r.write(FILE, b"invalid current node");
        let e = r.evidence(&start).unwrap();
        assert_eq!(e.touched, [format!(".mdkg#{ID}")]);
        assert_eq!(e.completed.len(), 1);
        assert_eq!(e.metadata[&e.completed[0]].title, "Fixture");
        assert_eq!(
            e.completed[0].revision,
            mdkg_format::Digest::of_bytes(node("done").as_bytes()).to_string()
        );
    }

    #[test]
    fn adapter_workspace_and_document_capacity_boundaries_refuse_explicitly() {
        for (count, enabled, expected) in [
            (1024, false, None),
            (1025, false, Some("too many captured workspaces")),
            (341, true, None),
            (342, true, Some("too many captured document roots")),
        ] {
            let r = Repo::new();
            let mut c = config();
            let mut workspaces = serde_json::Map::from_iter([("root".into(), json!({"path":"."}))]);
            for i in 1..count {
                workspaces.insert(
                    format!("workspace_{i}"),
                    json!({"path":format!("area-{i}"),"enabled":enabled}),
                );
            }
            c["workspaces"] = Value::Object(workspaces);
            r.write(config::CONFIG_PATH, c.to_string());
            r.write(FILE, node("todo"));
            let start = r.commit();
            r.write(FILE, node("done"));
            r.commit();
            let span = harvest(&r.pin(), Some(&start)).unwrap();
            let snapshot = Snapshot::capture(&r.pin(), &span).unwrap();
            // Test construction itself: capture succeeds, and no later
            // collection can disguise refusal as an empty evidence result.
            match (Adapter::new(snapshot, ""), expected) {
                (Ok(adapter), None) => {
                    assert_eq!(
                        adapter.graphs.roots().len(),
                        if enabled { count * 3 } else { 3 }
                    );
                }
                (Err(reason), Some(expected)) => assert_eq!(reason, expected),
                (Err(reason), None) => panic!("boundary should fit: {reason}"),
                (Ok(_), Some(expected)) => panic!("expected refusal: {expected}"),
            }
        }
    }

    #[test]
    fn changed_then_restored_configuration_is_unavailable() {
        let (r, start) = setup();
        let mut changed = config();
        changed["workspaces"] = json!({});
        r.write(config::CONFIG_PATH, changed.to_string());
        r.commit();
        r.write(config::CONFIG_PATH, config().to_string());
        r.commit();
        assert!(
            r.evidence(&start)
                .unwrap_err()
                .message
                .contains("configuration changed")
        );
    }

    #[test]
    fn unrelated_legacy_fixture_graphs_and_their_changes_are_not_active_policy() {
        let r = Repo::new();
        r.write(config::CONFIG_PATH, config().to_string());
        r.write(FILE, node("todo"));
        r.write(
            "conformance/identity-v2/.mdkg/graph.json",
            b"legacy fixture",
        );
        r.write("conformance/legacy/.mdkg/config.json", b"{}");
        let start = r.commit();
        r.write(FILE, node("done"));
        r.write(
            "conformance/legacy/.mdkg/config.json",
            b"not even valid JSON",
        );
        r.commit();
        assert_eq!(
            r.evidence(&start).unwrap().completed[0].node,
            format!(".mdkg#{ID}")
        );
    }

    #[test]
    fn overlapping_enabled_workspace_discovery_is_unavailable() {
        let r = Repo::new();
        let mut c = config();
        c["workspaces"] =
            json!({"root":{"path":"."},"deep":{"path":".mdkg/work/deep","mdkg_dir":"nodes"}});
        r.write(config::CONFIG_PATH, c.to_string());
        let file = ".mdkg/work/deep/nodes/work/task.md";
        r.write(file, node("todo"));
        let start = r.commit();
        r.write(file, node("done"));
        r.commit();
        assert!(
            r.evidence(&start)
                .unwrap_err()
                .message
                .contains("overlapping enabled")
        );
    }

    #[test]
    fn case_folded_document_roots_cannot_silently_omit_current_or_removed_nodes() {
        for remove_before_end in [false, true] {
            let r = Repo::new();
            let mut c = config();
            c["workspaces"] = json!({"root":{"path":"."},"other":{"path":"Areas/Project"}});
            r.write(config::CONFIG_PATH, c.to_string());
            let path = "areas/project/.mdkg/work/task.md";
            r.write(path, node("todo"));
            let start = r.commit();
            if remove_before_end {
                fs::remove_file(r.0.join(path)).unwrap();
            } else {
                r.write(path, node("done"));
            }
            r.commit();
            assert!(
                r.evidence(&start)
                    .unwrap_err()
                    .message
                    .contains("spelling differs")
            );
        }
    }

    #[test]
    fn removed_nested_configuration_cannot_change_earlier_identity() {
        let r = Repo::new();
        let mut c = config();
        c["workspaces"] = json!({"root":{"path":"."},"nested":{"path":"nested"}});
        r.write(config::CONFIG_PATH, c.to_string());
        r.write("nested/.mdkg/config.json", config().to_string());
        r.write("nested/.mdkg/work/task.md", node("todo"));
        let start = r.commit();
        fs::remove_file(r.0.join("nested/.mdkg/config.json")).unwrap();
        r.write("nested/.mdkg/work/task.md", node("done"));
        r.commit();
        assert!(
            r.evidence(&start)
                .unwrap_err()
                .message
                .contains("configuration changed")
        );
    }

    #[test]
    fn custom_enabled_workspace_uses_coordinator_folder_and_ignores_other_markdown() {
        let r = Repo::new();
        let mut c = config();
        c["workspaces"] = json!({"root":{"path":"."},"project":{"path":"Areas/Project","mdkg_dir":"Graph"},"off":{"path":"off","enabled":false}});
        c["work"] = json!({"location":"local"});
        r.write(config::CONFIG_PATH, c.to_string());
        let file = "Areas/Project/Graph/work/not-an-id.md";
        r.write(file, node("todo"));
        for ignored in [
            "off/.mdkg/work/bad.md",
            "Areas/Project/Graph/core/core.md",
            "Areas/Project/Graph/notes/bad.md",
            "Areas/Project/Graph/work/UPPER.MD",
        ] {
            r.write(ignored, b"not a node");
        }
        let start = r.commit();
        r.write(file, node("done"));
        r.commit();
        let e = r.evidence(&start).unwrap();
        assert_eq!(e.completed[0].node, format!("areas/project/graph#{ID}"));
    }

    #[test]
    fn nested_graph_identity_uses_nearest_config_and_innermost_folder() {
        let r = Repo::new();
        let mut outer = config();
        outer["workspaces"] =
            json!({"root":{"path":"."},"nested":{"path":"nested","mdkg_dir":".mdkg"}});
        r.write(config::CONFIG_PATH, outer.to_string());
        let mut inner = config();
        inner["workspaces"] = json!({"root":{"path":"."},"deep":{"path":".mdkg/work/deep","mdkg_dir":"nodes","enabled":false}});
        r.write("nested/.mdkg/config.json", inner.to_string());
        let file = "nested/.mdkg/work/deep/nodes/work/file.md";
        r.write(file, node("todo"));
        let start = r.commit();
        r.write(file, node("done"));
        r.commit();
        assert_eq!(
            r.evidence(&start).unwrap().completed[0].node,
            format!("nested/.mdkg/work/deep/nodes#{ID}")
        );
    }

    #[test]
    fn duplicate_uuid_across_workspaces_and_types_refuses_all_task_evidence() {
        let r = Repo::new();
        let mut c = config();
        c["workspaces"] = json!({"root":{"path":"."},"other":{"path":"other"}});
        r.write(config::CONFIG_PATH, c.to_string());
        r.write(FILE, node("todo"));
        r.write(
            "other/.mdkg/work/collision.md",
            node("todo").replace("task", "bug"),
        );
        let start = r.commit();
        r.write(FILE, node("done"));
        r.commit();
        assert!(
            r.evidence(&start)
                .unwrap_err()
                .message
                .contains("graph-wide node identity")
        );
    }

    #[test]
    fn separate_graphs_may_use_the_same_node_uuid() {
        let r = Repo::new();
        for root in ["one", "two"] {
            r.write(&format!("{root}/.mdkg/config.json"), config().to_string());
            r.write(&format!("{root}/{FILE}"), node("todo"));
        }
        let start = r.commit();
        r.write(&format!("one/{FILE}"), node("done"));
        r.commit();
        assert_eq!(
            collect(&r.pin(), &harvest(&r.pin(), Some(&start)).unwrap(), "one")
                .unwrap()
                .completed[0]
                .node,
            format!("one/.mdkg#{ID}")
        );
    }

    #[test]
    fn snapshot_refuses_legacy_config_manifest_and_duplicate_json_keys() {
        for bytes in [
            "{}".to_owned(),
            config().to_string().replacen(
                "\"schema_version\":3",
                "\"schema_version\":3,\"schema_version\":3",
                1,
            ),
        ] {
            let r = Repo::new();
            r.write(config::CONFIG_PATH, bytes);
            r.write(FILE, node("todo"));
            let start = r.commit();
            r.write(FILE, node("done"));
            r.commit();
            assert!(r.evidence(&start).is_err());
        }
        let (r, start) = setup();
        r.write(".mdkg/graph.json", b"{}");
        r.commit();
        assert!(r.evidence(&start).is_err());
    }

    #[test]
    fn snapshot_refuses_linked_config_and_obstructed_workspace() {
        use std::os::unix::fs::symlink;
        for linked_config in [true, false] {
            let r = Repo::new();
            if linked_config {
                r.write("real-config", config().to_string());
                fs::create_dir(r.0.join(".mdkg")).unwrap();
                symlink("../real-config", r.0.join(config::CONFIG_PATH)).unwrap();
            } else {
                let mut c = config();
                c["workspaces"] = json!({"root":{"path":"."},"bad":{"path":"linked"}});
                r.write(config::CONFIG_PATH, c.to_string());
                symlink("outside", r.0.join("linked")).unwrap();
            }
            let start = r.commit();
            r.write("README", b"change");
            r.commit();
            let error = r.evidence(&start).unwrap_err();
            assert!(
                error.message.contains(if linked_config {
                    "not a regular blob"
                } else {
                    "obstructed"
                }),
                "{}",
                error.message
            );
        }
    }
}
