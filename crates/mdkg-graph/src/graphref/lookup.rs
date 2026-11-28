use super::{
    Absent, Error, Lookup, Read, authority_with, checked_root, committed, common_config, dir_for,
    head_entry, normalize_root, resolve_from, rev, unborn,
};
use std::collections::BTreeMap;
use std::path::Path;

pub(super) fn lookup_with(repo: &Path, graph_root: &str, read: Read) -> Result<Lookup, Error> {
    lookup(repo, graph_root, read).map(|(found, _, _)| found)
}

/// The config at the selected graph authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommittedGraphConfig {
    /// The pinned commit that supplied the config.
    pub commit: String,
    /// The blob's original bytes.
    pub bytes: Vec<u8>,
}

/// Read the selected authority and its config in process. The graph root,
/// folder and authority come from one clone-local config snapshot.
pub fn lookup_config_file_in(
    repo: &Path,
    graph_root: &str,
) -> Result<Option<CommittedGraphConfig>, Error> {
    mdkg_git::children::without_spawn(|| {
        let (found, root, dir) = lookup(repo, graph_root, Read::ConfigOnly)?;
        let Lookup::Found(authority) = found else {
            return Ok(None);
        };
        let file = committed::config_file_dir(repo, &authority.commit, &root, &dir)?;
        Ok(Some(CommittedGraphConfig {
            commit: authority.commit,
            bytes: file.bytes,
        }))
    })?
}

fn lookup(repo: &Path, graph_root: &str, read: Read) -> Result<(Lookup, String, String), Error> {
    // The root is checked before any probe: a bad spelling is an error,
    // never absence. One config snapshot for the whole lookup (Terra
    // #8516, #8551).
    let root = checked_root(graph_root)?;
    let common = mdkg_git::common_dir(repo)?;
    let keys = common_config(repo, &common)?;
    // The folder at this root is settled before any absence is decided
    // (Terra #9705).
    let dir = dir_for(&keys, &root)?;
    let found = lookup_snapshot(repo, &root, &common, &keys, &dir, read)?;
    Ok((found, root, dir))
}

fn lookup_snapshot(
    repo: &Path,
    root: &str,
    common: &Path,
    keys: &BTreeMap<String, String>,
    dir: &str,
    read: Read,
) -> Result<Lookup, Error> {
    if resolve_from(repo, common.to_owned(), keys)?.is_none() {
        // A checkout record anywhere registers the clone; a `.root` record
        // only for the root it names (Opus #8729), so a partial record is a
        // refusal at its own root and never hides absence elsewhere.
        let registered = keys.iter().any(|(k, v)| {
            k.starts_with("mdkg.graph.")
                && (k.ends_with(".worktree") || (k.ends_with(".root") && normalize_root(v) == root))
        });
        if !registered {
            let Some(head) = rev(repo, "HEAD")? else {
                // Unborn only when proven: HEAD is a symbolic ref to a
                // branch that doesn't exist yet (Terra #6964). A HEAD
                // naming a missing or unreadable commit is an error.
                return if unborn(repo)? {
                    Ok(Lookup::Absent(Absent::Unborn))
                } else {
                    Err(Error::new("graph.io", "HEAD names a commit git can't read"))
                };
            };
            // Every folder on the way to the graph folder must be a real
            // folder at HEAD: a committed link or file there is an error,
            // never "no graph" (Terra #7885).
            let mut path = String::new();
            let graph = if root.is_empty() {
                dir.to_owned()
            } else {
                format!("{root}/{dir}")
            };
            for part in graph.split('/') {
                if !path.is_empty() {
                    path.push('/');
                }
                path.push_str(part);
                match head_entry(repo, &head, &path)? {
                    None => return Ok(Lookup::Absent(Absent::NoGraphConfig)),
                    Some(kind) if kind == "tree" => {}
                    Some(kind) => {
                        return Err(Error::new(
                            "graph.config_invalid",
                            format!("{path} is a {kind} at HEAD, not a folder"),
                        ));
                    }
                }
            }
            let config = head_entry(repo, &head, &format!("{graph}/config.json"))?;
            let v2 = head_entry(repo, &head, &format!("{graph}/graph.json"))?;
            if config.is_none() && v2.is_none() {
                return Ok(Lookup::Absent(Absent::NoGraphConfig));
            }
        }
    }
    authority_with(repo, root, common, keys, read).map(Lookup::Found)
}
