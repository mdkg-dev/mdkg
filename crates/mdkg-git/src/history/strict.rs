use super::{Output, cat_file, mode, parents, read_error, replaced, tree_of};
use crate::failure;
use std::{io, path::Path};

fn strict_history(common: &Path) -> io::Result<gix::Repository> {
    crate::plumbing::repo(common)?.ok_or_else(|| {
        failure("in-process history does not support shallow, grafted or reftable repositories")
    })
}

fn full_oid(repo: &gix::Repository, name: &str) -> io::Result<gix::ObjectId> {
    if name.len() == repo.object_hash().len_in_hex()
        && let Ok(id) = gix::ObjectId::from_hex(name.as_bytes())
    {
        return Ok(id);
    }
    Err(failure(format!(
        "{name:?} is not a full object id for this repository"
    )))
}

/// A contiguous first-parent chain of `(parent, child)` pairs, oldest
/// first. Both ends must exist as commits, and the chain must reach `base`.
pub fn first_parent_ranges(
    common: &Path,
    base: &str,
    head: &str,
) -> io::Result<Vec<(String, String)>> {
    let repo = strict_history(common)?;
    if replaced(&repo)? {
        return Err(failure("in-process ancestry does not follow replace refs"));
    }
    let stop = full_oid(&repo, base)?;
    repo.find_commit(stop).map_err(|e| read_error(base, e))?;
    let chain = first_parent_chain(&repo, stop, full_oid(&repo, head)?, &[])?;
    Ok(chain
        .into_iter()
        .rev()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect())
}

fn first_parent_chain(
    repo: &gix::Repository,
    base: gix::ObjectId,
    head: gix::ObjectId,
    boundary: &[gix::ObjectId],
) -> io::Result<Vec<(gix::ObjectId, gix::ObjectId)>> {
    let mut child = head;
    let mut chain = Vec::new();
    while child != base {
        if boundary.binary_search(&child).is_ok() {
            return Err(failure("a shallow boundary cuts the first-parent chain"));
        }
        let Some(parent) = parents(repo, child)?.first().copied() else {
            return Err(failure(format!(
                "{base} is not on {head}'s first-parent chain"
            )));
        };
        chain.push((parent, child));
        child = parent;
    }
    Ok(chain)
}

/// A non-directory tree entry, including symlinks and gitlinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Repository-relative path in Git's native bytes.
    pub path: Vec<u8>,
    /// Git's six-digit octal mode.
    pub mode: &'static str,
    /// Full object ID. A gitlink names a commit of its submodule.
    pub oid: String,
}

/// Every non-directory entry under a commit's tree in tree order.
pub fn tree_entries(common: &Path, commit: &str) -> io::Result<Vec<TreeEntry>> {
    let repo = strict_history(common)?;
    let tree = tree_of(&repo, full_oid(&repo, commit)?)?;
    let mut files = Vec::new();
    crate::plumbing::walk_files(&repo, tree, b"", None, &mut files)?;
    Ok(files
        .into_iter()
        .map(|(path, kind, oid)| TreeEntry {
            path,
            mode: mode(kind).0,
            oid: oid.to_string(),
        })
        .collect())
}

/// Reads an existing blob by full ID, checking the cap before reading its body.
pub fn bounded_blob(common: &Path, oid: &str, max_bytes: usize) -> io::Result<Vec<u8>> {
    let repo = strict_history(common)?;
    full_oid(&repo, oid)?;
    cat_file(&repo, "blob", oid, Some(max_bytes))?
        .filter(Output::success)
        .map(|out| out.stdout)
        .filter(|bytes| bytes.len() <= max_bytes)
        .ok_or_else(|| failure(format!("{oid} names no readable blob")))
}

/// Reads up to `max_bytes` from the start of an existing blob by full ID
/// without inflating the rest of a loose object.
pub fn blob_prefix(common: &Path, oid: &str, max_bytes: usize) -> io::Result<Vec<u8>> {
    let repo = strict_history(common)?;
    let id = full_oid(&repo, oid)?;
    crate::objects::blob_prefix(&repo, id, max_bytes)
}

pub(super) fn stored_ancestor(
    repo: &gix::Repository,
    ancestor: gix::ObjectId,
    head: gix::ObjectId,
) -> io::Result<bool> {
    let bases = repo
        .merge_bases_many(head, &[ancestor])
        .map_err(|e| read_error("a merge base", e))?;
    Ok(bases.iter().any(|id| *id == ancestor))
}

/// gix computes merge bases from the object graph. Only a base reachable
/// from both parents in the shallow history can justify a clean remerge.
pub(super) fn remerge_bases(
    repo: &gix::Repository,
    ours: gix::ObjectId,
    theirs: gix::ObjectId,
) -> io::Result<Vec<gix::Id<'_>>> {
    let bases = repo
        .merge_bases_many(ours, &[theirs])
        .map_err(|e| read_error("a merge base", e))?;
    if let [base] = bases[..]
        && repo
            .is_shallow()
            .map_err(|e| read_error("the shallow boundary", e))?
        && !(super::is_ancestor(repo, base.detach(), ours)?
            && super::is_ancestor(repo, base.detach(), theirs)?)
    {
        return Err(failure("the shallow boundary hides the remerge base"));
    }
    Ok(bases)
}

/// Object-ID reads for a verified finding. Ref storage and grafts do not
/// change stored objects. A shallow boundary cuts the available ancestry.
#[derive(Debug)]
pub struct VerificationHistory(gix::Repository);

impl VerificationHistory {
    pub fn open(common: &Path) -> io::Result<Self> {
        crate::objects::kept(common).map(Self)
    }

    /// First-parent commits in `base..head`, with every stored parent.
    /// A listed shallow boundary would hide the diff against its parent.
    pub fn range(&self, base: &str, head: &str) -> io::Result<Vec<(String, Vec<String>)>> {
        let repo = &self.0;
        let base = full_oid(repo, base)?;
        let head = full_oid(repo, head)?;
        repo.find_commit(base)
            .map_err(|e| read_error("the verification base", e))?;
        let shallow = repo
            .shallow_commits()
            .map_err(|e| read_error("the shallow boundary", e))?;
        let boundary = shallow
            .iter()
            .flat_map(|ids| ids.iter().copied())
            .collect::<Vec<_>>();
        let mut walk = super::Limited::new(repo);
        walk.boundary = &boundary;
        // Excluding base's ancestors can encounter a missing object older than
        // base. A direct chain ending at base still proves the entire interval.
        let mut ids = walk.run(head, &[base], true).or_else(|error| {
            first_parent_chain(repo, base, head, &boundary)
                .map(|chain| chain.into_iter().map(|(_, child)| child).collect())
                .map_err(|_| error)
        })?;
        // If V is on a side, a cut on its ancestry can leave older commits
        // in the visible first-parent list. Exclude them when the stored
        // ancestry proves it. An included shallow edge remains unreadable.
        if !boundary.is_empty()
            && let Some(&last) = ids.last()
        {
            let last_parents = parents(repo, last)?;
            if last_parents.first() != Some(&base) {
                match super::Limited::new(repo).run(head, &[base], true) {
                    Ok(stored) => ids = stored,
                    // At a root or cut the bounded walk has no proof it
                    // converged on a visible ancestor of V.
                    Err(error)
                        if last_parents.is_empty() || boundary.binary_search(&last).is_ok() =>
                    {
                        return Err(error);
                    }
                    Err(_) => (),
                }
            }
        }
        ids.into_iter()
            .map(|id| {
                let stored = parents(repo, id)?;
                if !stored.is_empty() && boundary.binary_search(&id).is_ok() {
                    return Err(failure("a shallow boundary cuts the verification interval"));
                }
                let parents = stored.into_iter().map(|p| p.to_string()).collect();
                Ok((id.to_string(), parents))
            })
            .collect()
    }

    /// The landing can include an older commit whose objects are still
    /// present behind a shallow boundary. Prove its relation to the
    /// verification by stored parents before charging its paths again.
    pub fn contains(&self, ancestor: &str, head: &str) -> io::Result<bool> {
        let ancestor = full_oid(&self.0, ancestor)?;
        let head = full_oid(&self.0, head)?;
        stored_ancestor(&self.0, ancestor, head).or_else(|error| {
            // Older objects can be physically absent. A visible ancestry
            // path in either direction still settles the comparison.
            if self
                .0
                .is_shallow()
                .map_err(|e| read_error("the shallow boundary", e))?
            {
                if super::is_ancestor(&self.0, ancestor, head)? {
                    return Ok(true);
                }
                if super::is_ancestor(&self.0, head, ancestor)? {
                    return Ok(false);
                }
            }
            Err(error)
        })
    }

    /// Changed path names by tree identity. A root is compared with the empty tree.
    pub fn paths(
        &self,
        parent: Option<&str>,
        commit: &str,
    ) -> io::Result<std::collections::BTreeSet<String>> {
        let tree = |name| tree_of(&self.0, full_oid(&self.0, name)?);
        super::changed(&self.0, parent.map(tree).transpose()?, Some(tree(commit)?))?
            .into_iter()
            .map(|p| String::from_utf8(p.into()).map_err(|e| read_error("a changed path", e)))
            .collect()
    }

    pub fn clean_remerge(&self, commit: &str, paths: &[String]) -> io::Result<bool> {
        super::clean_remerge_in(&self.0, full_oid(&self.0, commit)?, paths)
    }
}
