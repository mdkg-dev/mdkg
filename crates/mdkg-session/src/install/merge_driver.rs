//! The node-file merge driver's registration, which `install` and `init`
//! share: `merge.mdkg-node.driver` in the repository's own git config, and
//! a line in the graph's committed `.mdkg/.gitattributes` giving its node
//! files that driver. The config is the clone's, shared by its worktrees;
//! the attribute line is committed, so `git merge` in every checkout reads
//! it. A clone with the line but no driver in its config merges node files
//! as git always has, since git falls back to its own merge for a driver it
//! doesn't know. mdkg's own git commands read attributes from the empty
//! tree, never from committed files, so none of them runs the driver.
//!
//! Registering again changes nothing once both are there. The config comes
//! first: one stopped between the two leaves a driver no file selects.

use std::io::{Read as _, Write as _};
use std::path::Path;

use mdkg_git::merge::{DRIVER, driver_command};

use super::local_config;
use crate::error::RunError;

/// The attributes file, from the graph's root.
pub const ATTRIBUTES_PATH: &str = ".mdkg/.gitattributes";

/// The line giving the node files the driver; its pattern is relative to
/// `.mdkg/`, where the file is.
pub const ATTRIBUTE_LINE: &str = "/work/*.md merge=mdkg-node";

/// What a new attributes file holds: a comment, then [`ATTRIBUTE_LINE`].
pub const ATTRIBUTES_TEXT: &str = "# mdkg: node files keep both sides' appended sections in a merge\n/work/*.md merge=mdkg-node\n";

/// The most of an existing attributes file read to find the line.
const ATTRIBUTES_CAP: u64 = 1 << 20;

/// Registers the driver for the graph at `root`, with `program` as the
/// mdkg git runs. `None` when it was already registered, or when `root`
/// has no graph in a git checkout (a graph on the graph ref settles
/// through mdkg's own commits); otherwise a note saying what it did, or
/// what a dry run would.
pub fn register(root: &Path, program: &str, dry_run: bool) -> Result<Option<String>, RunError> {
    if !root.join(".mdkg").is_dir() {
        return Ok(None);
    }
    let Ok(top) = mdkg_git::toplevel(root) else {
        return Ok(None);
    };
    let common =
        mdkg_git::common_dir(&top).map_err(|e| RunError::io("can't find the git common dir", e))?;
    let key = format!("merge.{DRIVER}.driver");
    let command = driver_command(program);
    let attributes = root.join(ATTRIBUTES_PATH);
    let text = read_attributes(&attributes)?;
    let listed = text.lines().any(|l| l.trim() == ATTRIBUTE_LINE);
    let configured = local_config(&top, &common, &["--get", &key])?.as_deref() == Some(&command);
    if listed && configured {
        return Ok(None);
    }
    let what = format!(
        "merge driver: git merges node files with `{program} merge-driver node`, which keeps \
         both sides' appended sections ({key}, and {ATTRIBUTES_PATH} to commit with the graph)"
    );
    if dry_run {
        return Ok(Some(format!("dry run: {what}")));
    }
    // Only the driver key: git refuses every merge of a file whose driver
    // has a `name` but no `driver` (a hand-removed one, say).
    if !configured {
        local_config(&top, &common, &[&key, &command])?;
    }
    if !listed {
        append_line(&attributes, &text)?;
    }
    Ok(Some(what))
}

fn read_attributes(path: &Path) -> Result<String, RunError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(e) => return Err(RunError::io("can't read .mdkg/.gitattributes", e)),
    };
    if !meta.is_file() || meta.len() > ATTRIBUTES_CAP {
        return Err(RunError::io(
            ".mdkg/.gitattributes isn't a plain file of at most 1 MiB, so the merge driver \
             wasn't registered",
            std::io::Error::other(path.display().to_string()),
        ));
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(ATTRIBUTES_CAP).read_to_string(&mut text))
        .map_err(|e| RunError::io("can't read .mdkg/.gitattributes", e))?;
    Ok(text)
}

fn append_line(path: &Path, text: &str) -> Result<(), RunError> {
    let failed = |e| RunError::io("can't write .mdkg/.gitattributes", e);
    let mut add = String::new();
    if !text.is_empty() && !text.ends_with('\n') {
        add.push('\n');
    }
    add.push_str(ATTRIBUTES_TEXT);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(failed)?;
    f.write_all(add.as_bytes()).map_err(failed)?;
    f.sync_all().map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mdkg-merge-driver-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        std::fs::canonicalize(dir).unwrap()
    }

    fn config(top: &Path, key: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(top)
            .args(["config", "--local", "--get", key])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    }

    #[test]
    fn registering_twice_writes_once_and_a_dry_run_writes_nothing() {
        let top = repo();
        std::fs::create_dir_all(top.join(".mdkg")).unwrap();
        let attributes = top.join(ATTRIBUTES_PATH);
        std::fs::write(&attributes, "*.bin binary").unwrap();
        let note = register(&top, "/opt/my tools/mdkg", true).unwrap();
        assert!(note.unwrap().starts_with("dry run: "));
        assert_eq!(config(&top, "merge.mdkg-node.driver"), None);
        assert_eq!(
            std::fs::read_to_string(&attributes).unwrap(),
            "*.bin binary"
        );

        assert!(
            register(&top, "/opt/my tools/mdkg", false)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            config(&top, "merge.mdkg-node.driver").unwrap(),
            "'/opt/my tools/mdkg' merge-driver node %O %A %B %L %P"
        );
        let text = std::fs::read_to_string(&attributes).unwrap();
        assert!(text.starts_with("*.bin binary\n# mdkg:"), "{text}");
        assert!(text.ends_with("\n/work/*.md merge=mdkg-node\n"), "{text}");

        assert_eq!(register(&top, "/opt/my tools/mdkg", false).unwrap(), None);
        assert_eq!(std::fs::read_to_string(&attributes).unwrap(), text);
        // Another program: the config follows it, the line stays one.
        assert!(register(&top, "mdkg", false).unwrap().is_some());
        assert_eq!(
            config(&top, "merge.mdkg-node.driver").unwrap(),
            "mdkg merge-driver node %O %A %B %L %P"
        );
        assert_eq!(std::fs::read_to_string(&attributes).unwrap(), text);
        std::fs::remove_dir_all(&top).ok();
    }

    #[test]
    fn a_new_attributes_file_holds_the_comment_and_the_line() {
        assert!(ATTRIBUTES_TEXT.ends_with(&format!("\n{ATTRIBUTE_LINE}\n")));
        let top = repo();
        std::fs::create_dir_all(top.join(".mdkg")).unwrap();
        register(&top, "mdkg", false).unwrap();
        assert_eq!(
            std::fs::read_to_string(top.join(ATTRIBUTES_PATH)).unwrap(),
            ATTRIBUTES_TEXT
        );
        std::fs::remove_dir_all(&top).ok();
    }

    #[test]
    fn a_folder_with_no_graph_in_the_checkout_registers_nothing() {
        let top = repo();
        assert_eq!(register(&top, "mdkg", false).unwrap(), None);
        assert_eq!(config(&top, "merge.mdkg-node.driver"), None);
        assert!(!top.join(".mdkg").exists());
        // A graph below the top keeps its attributes in its own `.mdkg/`.
        let sub = top.join("docs/graph");
        std::fs::create_dir_all(sub.join(".mdkg")).unwrap();
        assert!(register(&sub, "mdkg", false).unwrap().is_some());
        assert!(
            std::fs::read_to_string(sub.join(ATTRIBUTES_PATH))
                .unwrap()
                .ends_with("\n/work/*.md merge=mdkg-node\n")
        );
        std::fs::remove_dir_all(&top).ok();
    }
}
