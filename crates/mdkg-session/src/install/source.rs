//! Where a worktree's skills come from ([`skills_source`]): its own
//! `.mdkg/skills`, or, in a linked worktree that isn't on the settle
//! branch, that branch's commit of them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::{CODE_READ, skill_md};
use crate::error::RunError;

/// Where a checkout-mode worktree's skills come from: [`skills_source`]'s
/// answer.
#[derive(Debug)]
pub struct SkillsSource {
    /// The graph's folder on disk, also the root for relative paths.
    pub dir: PathBuf,
    /// The graph the skills' includes are filled from: the worktree's own,
    /// or the graph committed with the skills.
    pub graph: skill_md::Graph,
    /// The settle branch's commit the skills were read from, or `None`
    /// for the worktree's own files.
    pub committed: Option<CommittedSkills>,
}

impl SkillsSource {
    /// Skills and include targets already available in a graph's files.
    pub fn worktree(top: &Path) -> Self {
        Self {
            dir: top.to_path_buf(),
            graph: skill_md::Graph::at(top),
            committed: None,
        }
    }
}

/// Skills and their source commit when the worktree uses the settle branch.
#[derive(Debug)]
pub struct CommittedSkills {
    /// The branch work settles on (`mdkg.mainRef`, then `main`).
    pub branch: String,
    /// Its commit, a full id.
    pub commit: String,
    /// Files grouped by skill folder, using exact Git path names.
    pub folders: BTreeMap<String, SkillFiles>,
    /// Links directly under .mdkg/skills, which may stand for managed folders.
    pub linked_folders: BTreeSet<String>,
}

/// The files in a committed skill folder, by their paths below it.
pub type SkillFiles = BTreeMap<PathBuf, SkillBlob>;

/// A Git tree entry. Link targets are discarded when reading the tree.
#[derive(Debug)]
pub enum SkillBlob {
    Regular { data: Vec<u8>, executable: bool },
    Symlink,
}

impl SkillBlob {
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Regular { data, .. } => Some(data),
            Self::Symlink => None,
        }
    }
}

impl CommittedSkills {
    /// "the skills committed on main at <commit>", as sync's note and
    /// show's text put it.
    pub fn describe(&self) -> String {
        format!("the skills committed on {} at {}", self.branch, self.commit)
    }
}

/// The folder whose `.mdkg/skills/` a checkout-mode worktree at `top`
/// projects its skill mirrors from, and lists and shows its skills from,
/// with the graph their includes are filled from: one rule for `skills
/// sync`, the mirror check, `skills list` and `skills show`. The repository's primary checkout uses its own files on
/// any branch, edits not yet committed included; so does a linked worktree on
/// the branch work settles on
/// (`mdkg.mainRef` in the repository's config, then `main`; never the
/// environment), and any worktree of a repository without that branch, or
/// whose branch has no skills folder. Any other linked worktree, such as a
/// lane's on a task branch, reads the settle branch's
/// committed skills and fills their includes from the graph of that same
/// commit, so a stale or candidate-edited copy never reaches the mirrors
/// agents read. The skills are read directly from Git objects.
pub fn skills_source(top: &Path) -> Result<SkillsSource, RunError> {
    let own = || Ok(SkillsSource::worktree(top));
    let Ok(checkout) = mdkg_git::checked_worktree(top) else {
        return own();
    };
    // The primary checkout (its git folder is the common one) keeps its
    // own files on any branch: only a linked worktree reads the settle
    // branch's commit.
    let real = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    if real(&checkout.git_dir) == real(&checkout.common) {
        return own();
    }
    // A graph below the worktree's top keeps its own files: the settle
    // branch's skills folder is at the top.
    if fs::canonicalize(&checkout.top).ok() != fs::canonicalize(top).ok() {
        return own();
    }
    let settle = mdkg_git::configured_main_ref(top);
    // An unborn branch has nothing committed to compare.
    let Ok((_, branch)) = mdkg_git::head(top) else {
        return own();
    };
    if branch == settle {
        return own();
    }
    let cant = |e: std::io::Error| {
        RunError::failure(
            CODE_READ,
            format!("can't read the skills committed on {settle}: {e}"),
        )
    };
    let Some(commit) =
        mdkg_git::rev_verify(top, &format!("refs/heads/{settle}^{{commit}}")).map_err(cant)?
    else {
        return own();
    };
    let Some(tree) = mdkg_git::subtree(top, &commit, ".mdkg/skills").map_err(cant)? else {
        return own();
    };
    let files = mdkg_git::tree_files(top, &tree).map_err(cant)?;
    let graph = skill_md::Graph::committed(top, &commit);
    let committed = CommittedSkills::from_tree(settle.clone(), commit, files).map_err(cant)?;
    Ok(SkillsSource {
        dir: top.to_path_buf(),
        graph,
        committed: Some(committed),
    })
}

impl CommittedSkills {
    fn from_tree(
        branch: String,
        commit: String,
        files: Vec<mdkg_git::TreeFile>,
    ) -> std::io::Result<Self> {
        use mdkg_git::FileKind;

        let refuse = |what| std::io::Error::new(std::io::ErrorKind::InvalidData, what);
        for file in &files {
            // These paths may later be written into the skill mirrors.
            if file.path.split('/').any(|part| {
                part.is_empty() || matches!(part, "." | "..") || part.eq_ignore_ascii_case(".git")
            }) || file.path.contains('\\')
            {
                return Err(refuse(format!("the tree names {:?}", file.path)));
            }
        }
        if let Some((a, b)) = colliding_paths(&files) {
            return Err(refuse(format!(
                "the tree names {a:?} and {b:?}, one file where case or Unicode normalization is ignored"
            )));
        }
        let mut folders = BTreeMap::<String, SkillFiles>::new();
        let mut linked_folders = BTreeSet::new();
        for file in files {
            let Some((name, path)) = file.path.split_once('/') else {
                if file.kind == FileKind::Link {
                    linked_folders.insert(file.path);
                }
                continue;
            };
            let blob = match file.kind {
                FileKind::Link => SkillBlob::Symlink,
                FileKind::File | FileKind::Executable => SkillBlob::Regular {
                    data: file.data,
                    executable: file.kind == FileKind::Executable,
                },
            };
            folders
                .entry(name.to_owned())
                .or_default()
                .insert(PathBuf::from(path), blob);
        }
        Ok(Self {
            branch,
            commit,
            folders,
            linked_folders,
        })
    }
}

/// This user's private folder for journals of syncs that can't write the
/// usual undo record. Refuse links and folders owned by another user.
pub(crate) fn private_skills_state(create: bool) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        let uid = rustix::process::geteuid().as_raw();
        let dir = std::env::temp_dir().join(format!("mdkg-skills-{uid}"));
        if create {
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{} isn't a private folder of this user's", dir.display()),
            ));
        }
        Ok(dir)
    }
    #[cfg(not(unix))]
    {
        let dir = std::env::temp_dir().join("mdkg-skills");
        if create {
            fs::create_dir_all(&dir)?;
        }
        Ok(dir)
    }
}

/// A name used to check for aliases on case- or normalization-insensitive filesystems.
pub(crate) fn fold_skill_path(path: &str) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    let lower = path.nfd().collect::<String>().to_lowercase();
    lower.nfc().collect()
}

/// Two of `files`' paths, or a path and a folder above another, that name
/// one entry once case and Unicode normalization are ignored: `X` and
/// `x/a`, or a composed and a decomposed `é`.
pub(crate) fn colliding_paths(files: &[mdkg_git::TreeFile]) -> Option<(String, String)> {
    // Each folded name, with the name as written and whether it's a folder.
    let mut seen: std::collections::HashMap<String, (String, bool)> =
        std::collections::HashMap::new();
    for f in files {
        let parts: Vec<&str> = f.path.split('/').collect();
        for end in 1..=parts.len() {
            let name = parts[..end].join("/");
            let folder = end < parts.len();
            let folded = fold_skill_path(&name);
            match seen.get(&folded) {
                Some((other, was_folder)) if *other == name && *was_folder && folder => {}
                Some((other, _)) => return Some((other.clone(), name)),
                None => {
                    seen.insert(folded, (name, folder));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree_file(path: &str, kind: mdkg_git::FileKind, data: &[u8]) -> mdkg_git::TreeFile {
        mdkg_git::TreeFile {
            path: path.to_owned(),
            kind,
            data: data.to_vec(),
        }
    }

    /// Paths that name one file where case or Unicode normalization is
    /// ignored collide, a name and a folder above another included; one
    /// folder named twice doesn't.
    #[test]
    fn colliding_skill_paths_are_found() {
        use mdkg_git::FileKind::{File, Link};
        let pair = |a: &str, b: &str| {
            colliding_paths(&[tree_file(a, Link, b"t"), tree_file(b, File, b"")])
        };
        assert!(pair("X", "x/post-checkout").is_some());
        assert!(pair("a/B.md", "a/b.md").is_some());
        assert!(pair("caf\u{e9}/SKILL.md", "cafe\u{301}/SKILL.md").is_some());
        assert!(pair("a", "a/b").is_some());
        assert!(pair("a/one.md", "a/two.md").is_none());
        assert!(pair("x/a", "y/a").is_none());
    }

    #[test]
    fn committed_links_have_no_readable_content() {
        use mdkg_git::FileKind::Link;
        let committed = CommittedSkills::from_tree(
            "main".into(),
            "commit".into(),
            vec![
                tree_file("linked-folder", Link, b"outside"),
                tree_file("linked-file/SKILL.md", Link, b"outside"),
            ],
        )
        .expect("read tree");
        assert!(committed.linked_folders.contains("linked-folder"));
        let link = &committed.folders["linked-file"][Path::new("SKILL.md")];
        assert!(matches!(link, SkillBlob::Symlink));
        assert!(link.bytes().is_none());
    }
}
