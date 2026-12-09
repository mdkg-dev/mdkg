//! The tree scan: every file of a tree, its entry name and its text, or
//! for a pinned binary fixture its hash.
//!
//! - A Git checkout (a `.git` entry at the top) is read as committed:
//!   HEAD's tree, through mdkg-git's in-process reads (no `git` starts,
//!   nothing in the working tree is read).
//! - Any other folder (the public export's projected tree) is walked by
//!   handle with `mdkg_session::install::at`, never through a link.
//!
//! Special entries fail the scan, including symbolic links, submodules,
//! and Git metadata in a plain folder. Files must be UTF-8 or match a
//! binary fixture pin, and must be within [`MAX_FILE`].

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use mdkg_api::git_env::StrictRead;
use mdkg_session::install::at::{self, Folder, Kind};
use rustix::fs::{Mode, OFlags};
use sha2::{Digest as _, Sha256};

use super::LeakError;
use super::rules::{Finding, Rules};

/// The largest file the scan reads.
pub const MAX_FILE: usize = 64 << 20;

/// Lowercase hex SHA-256 of `bytes`.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Whether `root` is a Git checkout's top (it has a `.git` entry).
pub fn is_checkout(root: &Path) -> bool {
    std::fs::symlink_metadata(root.join(".git")).is_ok()
}

/// Scans the tree at `root`: a checkout's commit `head` (HEAD when
/// `None`), or a plain folder.
pub fn scan(rules: &Rules, root: &Path, head: Option<&str>) -> Result<Vec<Finding>, LeakError> {
    let top = open_folder(root)?;
    if is_checkout(root) {
        let mut found = Vec::new();
        committed(rules, root, head, &mut found)?;
        Ok(found)
    } else if head.is_some() {
        Err(unreadable(root, "not a Git checkout"))
    } else {
        let mut used_allows = vec![false; rules.allows.len()];
        scan_open_folder(rules, &top, &mut used_allows).map(|(found, _)| found)
    }
}

/// Walks a plain folder and returns the findings and file inventory.
pub fn scan_folder(
    rules: &Rules,
    root: &Path,
) -> Result<(Vec<Finding>, BTreeSet<Vec<u8>>), LeakError> {
    let mut used_allows = vec![false; rules.allows.len()];
    scan_open_folder(rules, &open_folder(root)?, &mut used_allows)
}

/// The result of scanning a plain folder with allow-usage tracking.
#[derive(Debug)]
pub struct FolderScan {
    pub findings: Vec<Finding>,
    pub paths: BTreeSet<Vec<u8>>,
    pub stale_allows: Vec<String>,
}

/// Walks a plain folder, returning the findings, file inventory, and any
/// `[[allow]]` entry paths that matched nothing during the scan.
pub fn scan_folder_with_allows(rules: &Rules, root: &Path) -> Result<FolderScan, LeakError> {
    let mut used_allows = vec![false; rules.allows.len()];
    let (findings, paths) = scan_open_folder(rules, &open_folder(root)?, &mut used_allows)?;
    let stale_allows = rules
        .allows
        .iter()
        .zip(used_allows)
        .filter(|&(_, used)| !used)
        .map(|(allow, _)| allow.path.clone())
        .collect();
    Ok(FolderScan {
        findings,
        paths,
        stale_allows,
    })
}

fn open_folder(root: &Path) -> Result<Folder, LeakError> {
    // Rejoin the final component so a trailing slash does not bypass NOFOLLOW.
    let path = match (root.parent(), root.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => root.to_owned(),
    };
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| unreadable(root, &e.to_string()))?;
    Ok(Folder {
        fd,
        rel: PathBuf::new(),
    })
}

fn scan_open_folder(
    rules: &Rules,
    top: &Folder,
    used_allows: &mut [bool],
) -> Result<(Vec<Finding>, BTreeSet<Vec<u8>>), LeakError> {
    let mut found = Vec::new();
    let mut paths = BTreeSet::new();
    walk(rules, top, "", &mut found, &mut paths, used_allows)?;
    Ok((found, paths))
}

fn unreadable(path: &Path, why: &str) -> LeakError {
    LeakError::Unreadable {
        surface: path.display().to_string(),
        why: why.to_owned(),
    }
}

fn strict<T>(read: StrictRead<T>, surface: &str) -> Result<T, LeakError> {
    match read {
        StrictRead::Available(value) => Ok(value),
        StrictRead::Unavailable(why) => Err(LeakError::Unreadable {
            surface: surface.to_owned(),
            why,
        }),
    }
}

fn committed(
    rules: &Rules,
    root: &Path,
    head: Option<&str>,
    found: &mut Vec<Finding>,
) -> Result<(), LeakError> {
    let head = match head {
        Some(head) => head.to_owned(),
        None => mdkg_git::children::without_spawn(|| {
            mdkg_git::source::SourceRepo::at_checkout_root(root).and_then(|repo| repo.head_commit())
        })
        .and_then(|found| found)
        .map_err(|e| unreadable(root, &format!("HEAD: {e}")))?
        .ok_or_else(|| unreadable(root, "HEAD names no commit"))?,
    };
    let where_ = root.display().to_string();
    let mut used_allows = vec![false; rules.allows.len()];
    for entry in strict(mdkg_api::git_env::tree_entries(root, &head), &where_)? {
        let path = String::from_utf8(entry.path)
            .map_err(|_| unreadable(root, "a committed path isn't UTF-8"))?;
        match entry.mode {
            "120000" => return Err(special(&path, "a symbolic link")),
            "160000" => return Err(special(&path, "a submodule")),
            _ => {}
        }
        let bytes = strict(mdkg_api::git_env::blob(root, &entry.oid, MAX_FILE), &path)?;
        file(rules, &path, &bytes, found, &mut used_allows)?;
    }
    Ok(())
}

fn special(path: &str, what: &'static str) -> LeakError {
    LeakError::Special {
        path: path.to_owned(),
        what,
    }
}

fn walk(
    rules: &Rules,
    folder: &Folder,
    rel: &str,
    found: &mut Vec<Finding>,
    paths: &mut BTreeSet<Vec<u8>>,
    used_allows: &mut [bool],
) -> Result<(), LeakError> {
    let here = |why: String| LeakError::Unreadable {
        surface: if rel.is_empty() {
            ".".into()
        } else {
            rel.to_owned()
        },
        why,
    };
    for (name, kind) in at::entries(folder).map_err(|e| here(e.to_string()))? {
        let name_str = name
            .to_str()
            .ok_or_else(|| here("an entry name isn't UTF-8".into()))?;
        let path = if rel.is_empty() {
            name_str.to_owned()
        } else {
            format!("{rel}/{name_str}")
        };
        if name_str == ".git" {
            return Err(special(&path, "unexpected Git metadata"));
        }
        match kind {
            Kind::Dir => {
                let child = at::child(folder, &name).map_err(|e| here(e.to_string()))?;
                let files_before = paths.len();
                walk(rules, &child, &path, found, paths, used_allows)?;
                if paths.len() == files_before {
                    found.extend(rules.scan(&format!("{path} (entry name)"), None, &path));
                }
            }
            Kind::File => {
                let mut bytes = Vec::new();
                at::open_file(&folder.fd, &name)
                    .and_then(|f| f.take(MAX_FILE as u64 + 1).read_to_end(&mut bytes))
                    .map_err(|e| LeakError::Unreadable {
                        surface: path.clone(),
                        why: e.to_string(),
                    })?;
                if bytes.len() > MAX_FILE {
                    return Err(LeakError::Unreadable {
                        surface: path,
                        why: format!("over {MAX_FILE} bytes"),
                    });
                }
                file(rules, &path, &bytes, found, used_allows)?;
                paths.insert(path.into_bytes());
            }
            Kind::Link => return Err(special(&path, "a symbolic link")),
            Kind::Other => return Err(special(&path, "not a regular file or folder")),
        }
    }
    Ok(())
}

/// One file: its entry name, then its pin or its text.
fn file(
    rules: &Rules,
    path: &str,
    bytes: &[u8],
    found: &mut Vec<Finding>,
    used_allows: &mut [bool],
) -> Result<(), LeakError> {
    found.extend(rules.scan(&format!("{path} (entry name)"), None, path));
    if super::tar_check::is_tar_archive(path) {
        let Some(pin) = rules.fixtures.get(path) else {
            return Err(LeakError::Unpinned {
                path: path.to_owned(),
            });
        };
        if sha256_hex(bytes) != *pin {
            return Err(LeakError::FixtureMismatch {
                path: path.to_owned(),
            });
        }
        found.extend(super::tar_check::scan_archive(path, bytes)?);
        return Ok(());
    }
    if let Some(pin) = rules.fixtures.get(path) {
        if sha256_hex(bytes) != *pin {
            return Err(LeakError::FixtureMismatch {
                path: path.to_owned(),
            });
        }
        return Ok(());
    }
    match std::str::from_utf8(bytes) {
        Ok(text) if !text.contains('\0') => {
            found.extend(rules.scan_tracking(path, Some(path), text, used_allows));
            Ok(())
        }
        _ => Err(LeakError::Unpinned {
            path: path.to_owned(),
        }),
    }
}
