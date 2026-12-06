use std::fs;
use std::path::PathBuf;

use super::*;

const SIDECAR: &str = "---\nid: archive.a\ntype: archive\ntitle: A\n---\n# Archive Entry\n";

struct Top(PathBuf);

impl Drop for Top {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

/// A scratch repository top holding `files` (path, bytes).
fn top(files: &[(&str, &[u8])]) -> Top {
    let dir = std::env::temp_dir().join(format!(
        "mdkg-migrate-archives-{}",
        mdkg_format::Uuid7::now()
    ));
    fs::create_dir_all(&dir).expect("top");
    let dir = fs::canonicalize(&dir).expect("canonical");
    for (path, bytes) in files {
        let full = dir.join(path);
        fs::create_dir_all(full.parent().expect("parent")).expect("folder");
        fs::write(full, bytes).expect("file");
    }
    Top(dir)
}

fn root() -> Vec<(String, String)> {
    vec![("root".into(), ".mdkg".into())]
}

fn paths(files: &[(&str, &[u8])]) -> Vec<String> {
    files.iter().map(|(p, _)| (*p).to_string()).collect()
}

/// `sidecars` over `files`, all tracked, in the workspaces `dirs`, with
/// the graph's nodes `taken`.
fn run(
    files: &[(&str, &[u8])],
    dirs: &[(String, String)],
    taken: &[&str],
) -> Result<Vec<NodeFile>, GraphError> {
    let t = top(files);
    let taken = taken.iter().map(|k| (*k).to_string()).collect();
    sidecars(&t.0, &paths(files), dirs, &taken, &[])
}

/// The refusal `sidecars` gives `files`: `migrate.unsupported`, naming
/// what's wrong.
fn refused(files: &[(&str, &[u8])], taken: &[&str], says: &str) {
    let e = run(files, &root(), taken).expect_err(says);
    assert_eq!(e.code(), Code::MigrateUnsupported, "{e:?}");
    let message = &e.diagnostic.message;
    assert!(message.contains(says), "{message}");
}

#[test]
fn a_sidecar_s_node_mirrors_its_path_under_work() {
    assert_eq!(
        node_path(".mdkg/archive/archive.a/notes.txt.md", ".mdkg/").as_deref(),
        Some(".mdkg/work/archive/archive.a/notes.txt.md")
    );
    assert_eq!(
        node_path("aux/.mdkg/archive/archive.a/a.md", "aux/.mdkg/").as_deref(),
        Some("aux/.mdkg/work/archive/archive.a/a.md")
    );
    // Not a sidecar: the ZIP, a file directly under archive/, one
    // nested deeper, or another workspace's.
    for path in [
        ".mdkg/archive/archive.a/notes.txt.zip",
        ".mdkg/archive/notes.md",
        ".mdkg/archive/archive.a/deeper/notes.md",
        ".mdkg/archive/archive.a/.md",
        "aux/.mdkg/archive/archive.a/a.md",
    ] {
        assert_eq!(node_path(path, ".mdkg/"), None, "{path}");
    }
    assert_eq!(
        folder_of(".mdkg/archive/archive.a/a.md"),
        ".mdkg/archive/archive.a/"
    );
    let dirs = [".mdkg".to_string(), "aux/.mdkg".to_string()];
    assert!(in_archive(".mdkg/archive/a/AGENTS.md", &dirs));
    assert!(in_archive("aux/.mdkg/archive/AGENTS.md", &dirs));
    assert!(!in_archive(".mdkg/work/archive/a/a.md", &dirs));
    assert!(!in_archive("AGENTS.md", &dirs));
}

/// One archive in each workspace, its ZIP and a payload nested deeper
/// (an archived markdown file among them) beside its one sidecar.
#[test]
fn each_workspace_s_archive_folders_give_one_sidecar_each() {
    let dirs = vec![
        ("root".to_string(), ".mdkg".to_string()),
        ("aux".to_string(), "aux/.mdkg".to_string()),
    ];
    let files: &[(&str, &[u8])] = &[
        (".mdkg/archive/archive.a/a.txt.md", SIDECAR.as_bytes()),
        (".mdkg/archive/archive.a/a.txt.zip", b"PK\x03\x04\xff"),
        (".mdkg/archive/archive.a/source/notes.md", b"# notes\n"),
        ("aux/.mdkg/archive/archive.a/b.md", SIDECAR.as_bytes()),
        (".mdkg/archive/README.txt", b"loose\n"),
    ];
    let found = run(files, &dirs, &["root:task-1", "aux:task-1"]).expect("sidecars");
    let got: Vec<(&str, &str)> = found
        .iter()
        .map(|n| (n.path.as_str(), n.ws.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (".mdkg/archive/archive.a/a.txt.md", "root"),
            ("aux/.mdkg/archive/archive.a/b.md", "aux"),
        ]
    );
}

#[test]
fn an_archive_folder_needs_exactly_one_sidecar() {
    let zip: &[(&str, &[u8])] = &[(".mdkg/archive/archive.a/a.txt.zip", b"PK")];
    refused(zip, &[], "holds no sidecar");
    let two: &[(&str, &[u8])] = &[
        (".mdkg/archive/archive.a/a.txt.md", SIDECAR.as_bytes()),
        (".mdkg/archive/archive.a/AGENTS.md", b"# Agents\n"),
    ];
    refused(two, &[], "holds 2 markdown files");
}

#[test]
fn a_sidecar_must_be_utf8_with_an_archive_s_frontmatter_and_id() {
    for (bytes, says) in [
        (
            &b"---\nid: archive.a\ntype: archive\ntitle: \xff\n---\n"[..],
            "isn't UTF-8",
        ),
        (b"no frontmatter\n", "frontmatter can't be read"),
        (
            b"---\nid: task-1\ntype: task\ntitle: T\n---\n",
            "type is `task`",
        ),
        (b"---\nid: a\ntitle: T\n---\n", "type is missing"),
        (b"---\ntype: archive\ntitle: T\n---\n", "has no id"),
    ] {
        refused(&[(".mdkg/archive/archive.a/a.md", bytes)], &[], says);
    }
}

#[test]
fn an_archive_id_is_unique_in_its_workspace_ignoring_case() {
    let (upper, task) = (
        SIDECAR.replace("archive.a", "Archive.A"),
        SIDECAR.replace("archive.a", "TASK-1"),
    );
    let twice: &[(&str, &[u8])] = &[
        (".mdkg/archive/archive.a/a.md", SIDECAR.as_bytes()),
        (".mdkg/archive/archive.b/b.md", upper.as_bytes()),
    ];
    refused(twice, &[], "already has its id, Archive.A");
    let node: &[(&str, &[u8])] = &[(".mdkg/archive/task.x/a.md", task.as_bytes())];
    refused(node, &["root:task-1"], "the node root:task-1");
    // Another workspace's node of that id is no clash.
    let t = top(node);
    let taken = ["aux:task-1".to_string()].into();
    sidecars(&t.0, &paths(node), &root(), &taken, &[]).expect("another workspace's");
}

#[test]
fn a_node_path_something_already_has_is_refused() {
    let sidecar: (&str, &[u8]) = (".mdkg/archive/archive.a/a.md", SIDECAR.as_bytes());
    // On disk, untracked: the same path, or another spelling of it.
    for (there, says) in [
        (".mdkg/work/archive/archive.a/a.md", "is already there"),
        (".mdkg/work/Archive/x.md", "clashes with .mdkg/work/Archive"),
        (".mdkg/work/archive/archive.a/A.md", "clashes with"),
        (
            ".mdkg/work/archive",
            "has a link or a file at .mdkg/work/archive",
        ),
    ] {
        let t = top(&[sidecar, (there, b"x")]);
        let e =
            sidecars(&t.0, &paths(&[sidecar]), &root(), &BTreeSet::new(), &[]).expect_err(there);
        assert_eq!(e.code(), Code::MigrateUnsupported, "{there}: {e:?}");
        assert!(e.diagnostic.message.contains(says), "{e:?}");
    }
    // Tracked, or a node's, ignoring case.
    let tracked: &[(&str, &[u8])] = &[sidecar, (".mdkg/work/archive/ARCHIVE.A/a.md", b"x")];
    refused(tracked, &[], "another node's or file's");
    let t = top(&[sidecar]);
    let nodes = [NodeFile {
        path: ".mdkg/work/Archive/archive.a/a.md".into(),
        content: String::new(),
        ws: "root".into(),
    }];
    let e = sidecars(&t.0, &paths(&[sidecar]), &root(), &BTreeSet::new(), &nodes)
        .expect_err("a node's path");
    assert!(
        e.diagnostic.message.contains("another node's or file's"),
        "{e:?}"
    );
    // Two archives whose nodes would meet.
    let other = SIDECAR.replace("archive.a", "archive.b");
    let other_path = ".mdkg/archive/ARCHIVE.A/A.md";
    let path = t.0.join(other_path);
    fs::create_dir_all(path.parent().expect("archive folder")).expect("archive folder");
    // Probe the exact case variants without overwriting the first sidecar.
    // The planner reads both sidecars from disk, even if tracked in Git.
    let mut file = match fs::File::create_new(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            println!(
                "skipped: two archive sidecars differing only in case alias on this filesystem"
            );
            return;
        }
        Err(e) => panic!("create second sidecar: {e}"),
    };
    std::io::Write::write_all(&mut file, other.as_bytes()).expect("second sidecar");
    let tracked = [sidecar.0.to_owned(), other_path.to_owned()];
    let e = sidecars(&t.0, &tracked, &root(), &BTreeSet::new(), &[])
        .expect_err("two archives' node paths clash");
    assert_eq!(e.code(), Code::MigrateUnsupported, "{e:?}");
    assert!(
        e.diagnostic.message.contains("another node's or file's"),
        "{e:?}"
    );
}

/// A link is never followed: not the sidecar, not a folder above it, though
/// what it names is a sidecar that would plan.
#[cfg(unix)]
#[test]
fn a_sidecar_behind_a_link_is_refused_unread() {
    let outside = top(&[("real/a.md", SIDECAR.as_bytes())]);
    let t = top(&[]);
    fs::create_dir_all(t.0.join(".mdkg/archive/archive.a")).expect("folder");
    std::os::unix::fs::symlink(
        outside.0.join("real/a.md"),
        t.0.join(".mdkg/archive/archive.a/a.md"),
    )
    .expect("link");
    let tracked = [".mdkg/archive/archive.a/a.md".to_string()];
    let e = sidecars(&t.0, &tracked, &root(), &BTreeSet::new(), &[]).expect_err("a link");
    assert_eq!(e.code(), Code::MigrateUnsupported, "{e:?}");
    assert!(
        e.diagnostic
            .message
            .contains(".mdkg/archive/archive.a/a.md is a symbolic link"),
        "{e:?}"
    );

    let t = top(&[]);
    fs::create_dir_all(t.0.join(".mdkg/archive")).expect("folder");
    std::os::unix::fs::symlink(outside.0.join("real"), t.0.join(".mdkg/archive/archive.a"))
        .expect("link");
    let e = sidecars(&t.0, &tracked, &root(), &BTreeSet::new(), &[]).expect_err("a link");
    assert_eq!(e.code(), Code::MigrateUnsupported, "{e:?}");
    assert!(
        e.diagnostic
            .message
            .contains(".mdkg/archive/archive.a is a symbolic link"),
        "{e:?}"
    );
}
