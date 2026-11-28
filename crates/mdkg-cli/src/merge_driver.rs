//! `mdkg merge-driver node %O %A %B %L %P`: what git runs to merge one node
//! file, once `install` or `init` registered the driver. It merges the
//! three temporary files git names (`mdkg_git::merge::node`), writes the
//! result over ours (`%A`), and exits 0 when it's clean and 1 when it
//! holds conflict markers, as git expects. It needs no graph and opens no
//! store. A file it can't read or write leaves ours as it was, and the
//! exit (2) marks the file conflicted, so nothing is lost.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use mdkg_format::program::BIN;
use mdkg_git::merge;

#[derive(Debug, Args)]
pub struct MergeDriverArgs {
    #[command(subcommand)]
    pub kind: MergeDriverKind,
}

#[derive(Debug, Subcommand)]
pub enum MergeDriverKind {
    /// A node file: both sides' appends after the ancestor's end are kept,
    /// ours first.
    Node(NodeArgs),
}

#[derive(Debug, Args)]
pub struct NodeArgs {
    /// The common ancestor's version (git's `%O`).
    pub ancestor: PathBuf,
    /// Ours (git's `%A`): the merge is written here.
    pub ours: PathBuf,
    /// Theirs (git's `%B`).
    pub theirs: PathBuf,
    /// The conflict marker size (git's `%L`).
    pub marker_size: Option<usize>,
    /// The file's path in the repository (git's `%P`), for messages.
    pub path: Option<String>,
}

/// The most a version may hold: a node file is far smaller, and git's
/// own merge takes over a file this driver refuses.
const MAX_BYTES: u64 = 64 << 20;

pub fn run(a: &MergeDriverArgs) -> u8 {
    let MergeDriverKind::Node(n) = &a.kind;
    let shown = n.path.as_deref().unwrap_or("a node file");
    let read = |p: &Path| -> Result<Vec<u8>, String> {
        let meta = std::fs::metadata(p).map_err(|e| format!("can't read {}: {e}", p.display()))?;
        if meta.len() > MAX_BYTES {
            return Err(format!("{} is larger than {MAX_BYTES} bytes", p.display()));
        }
        std::fs::read(p).map_err(|e| format!("can't read {}: {e}", p.display()))
    };
    let merged = (|| {
        let ancestor = read(&n.ancestor)?;
        let ours = read(&n.ours)?;
        let theirs = read(&n.theirs)?;
        let size = n
            .marker_size
            .filter(|s| (1..=1024).contains(s))
            .unwrap_or(merge::DEFAULT_MARKER_SIZE);
        let m = merge::node(&ancestor, &ours, &theirs, size);
        // A file beside ours, renamed over it: a failed write leaves ours
        // whole.
        mdkg_api::migration_fs::write_atomic(&n.ours, &m.bytes)
            .map_err(|e| format!("can't write {}: {e}", n.ours.display()))?;
        Ok::<_, String>(m.conflicts)
    })();
    match merged {
        Ok(0) => 0,
        Ok(_) => 1,
        Err(e) => {
            eprintln!(
                "{BIN} merge-driver: {}: {}; ours is left as it was, marked conflicted",
                crate::output::shown(shown),
                crate::output::shown(&e)
            );
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(dir: &Path) -> MergeDriverArgs {
        MergeDriverArgs {
            kind: MergeDriverKind::Node(NodeArgs {
                ancestor: dir.join("base"),
                ours: dir.join("ours"),
                theirs: dir.join("theirs"),
                marker_size: Some(7),
                path: Some(".mdkg/work/fix-login.md".into()),
            }),
        }
    }

    #[cfg(unix)]
    #[test]
    fn both_appends_are_written_over_ours_and_a_failed_write_leaves_ours_whole() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-merge-driver-cli-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("base"), "# Notes\n").unwrap();
        std::fs::write(dir.join("ours"), "# Notes\nours\n").unwrap();
        std::fs::write(dir.join("theirs"), "# Notes\ntheirs\n").unwrap();
        assert_eq!(run(&args(&dir)), 0);
        assert_eq!(
            std::fs::read_to_string(dir.join("ours")).unwrap(),
            "# Notes\nours\ntheirs\n"
        );

        // A folder nothing can be written in: the merge can't be saved.
        std::fs::write(dir.join("ours"), "# Notes\nours\n").unwrap();
        let mut perms = std::fs::metadata(&dir).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
        std::fs::set_permissions(&dir, perms.clone()).unwrap();
        let code = run(&args(&dir));
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&dir, perms).unwrap();
        assert_eq!(code, 2);
        assert_eq!(
            std::fs::read_to_string(dir.join("ours")).unwrap(),
            "# Notes\nours\n"
        );
        let left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 3, "{left:?}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
