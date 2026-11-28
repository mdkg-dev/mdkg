//! `graph resolve`: settles graph sync conflicts by publishing the local or
//! the remote version of each path on the graph ref, in one commit.

use std::path::Path;

use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_graph::sync;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{call_outside_turn, from_ref, ref_mode, tip, unbind, usage};
use crate::leases::graph::graph_error;
use crate::shown::shown_path;
use crate::{Call, Report};

/// Which side `graph resolve` takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Take {
    Local,
    Remote,
}

/// `graph resolve`'s request.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    /// The conflicted paths, as `graph conflicts` lists them. Paths of one
    /// change (a rename's old and new path) settle together. Each is one
    /// path, whole: a filename may hold a comma.
    #[serde(deserialize_with = "crate::op::one_or_many")]
    pub paths: Vec<String>,
    /// Which version to keep.
    pub take: Take,
    /// The merge commit whose conflicts to settle (at least 7 hex digits),
    /// as `graph conflicts` lists it. Needed when a path has more than one
    /// open conflict.
    #[serde(default)]
    pub merge: Option<String>,
}

/// `graph resolve`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ResolveData {
    /// The conflicted paths settled, in one graph commit.
    pub paths: Vec<String>,
    /// `local` or `remote`.
    pub took: String,
    /// The graph commit that published the choice; `null` when the graph
    /// already held it.
    pub commit: Option<String>,
    /// Conflict entries cleared.
    pub cleared: usize,
}

/// The `graph.resolve` operation. The call's actor is the one whose own
/// lease doesn't block the resolution. Several paths settle together, in
/// one commit (a remote rename and a local edit are two paths of one
/// change), and the result passes the same strict validation a sync's
/// merge does before the graph moves (DECISION 18 (V)): a duplicate id or
/// a broken definition is refused, and every conflict stays open.
pub(crate) fn resolve_op(call: &Call, req: &ResolveRequest) -> Report<ResolveData> {
    let mut notices = Vec::new();
    let ran = resolve(call, req, &mut notices);
    let mut report = ran.map_or_else(crate::op::failed, Report::ok);
    report.diagnostics.extend(notices);
    report
}

fn resolve(
    call: &Call,
    req: &ResolveRequest,
    notices: &mut Vec<Diagnostic>,
) -> Result<ResolveData, GraphError> {
    if req.paths.is_empty() {
        return Err(usage("graph resolve takes the conflicted paths"));
    }
    if let Some(m) = &req.merge
        && !(m.len() >= 7 && m.len() <= 64 && m.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(usage(
            "--merge takes a merge commit's id, at least 7 hex digits",
        ));
    }
    let merge = req.merge.as_deref().map(str::to_ascii_lowercase);
    let (top, graph) = ref_mode(call, call.folder())?;
    call_outside_turn(call, &top, &graph, "graph.sync_in_turn")?;
    unbind();
    // Held from reading the entries to clearing them, so no sync in
    // between records or drops one (design review, Astra 2).
    let sync_lock = sync::lock(&graph.common).map_err(from_ref)?;
    let list = sync::conflicts(&graph.common, tip(&graph).as_deref()).map_err(from_ref)?;
    // Each path as the conflict records it: one typed as `graph
    // conflicts` shows it, hidden characters escaped, settles the same
    // conflict as the original (Terra #19906).
    let mut picked: Vec<&sync::Conflict> = req
        .paths
        .iter()
        .map(|p| select(&list, p, merge.as_deref()))
        .collect::<Result<_, _>>()?;
    picked.sort_by(|a, b| (&a.path, &a.merge).cmp(&(&b.path, &b.merge)));
    picked.dedup_by(|a, b| a.path == b.path && a.merge == b.merge);
    let paths: Vec<&String> = picked.iter().map(|c| &c.path).collect();
    let writer = graph
        .writer(&top, mdkg_graph::refwrite::LockMode::Local)
        .map_err(from_ref)?;
    let base = writer.snapshot().map_err(|e| from_ref(e.into()))?;
    let mut entries = Vec::new();
    let mut changes = Vec::new();
    // Each version's blob (`cat-file blob`), read in-process by a reader
    // opened for the first one.
    let mut objects: Option<mdkg_git::ObjectReader> = None;
    for (path, c) in paths.iter().zip(&picked) {
        let oid = match req.take {
            Take::Local => c.local.clone(),
            Take::Remote => c.remote.clone(),
        };
        let bytes = match &oid {
            Some(oid) => {
                let failed =
                    |e: std::io::Error| GraphError::failure(Code::IoGitFailed, e.to_string());
                let reader = match &mut objects {
                    Some(reader) => reader,
                    None => objects.insert(mdkg_git::ObjectReader::open(&top).map_err(failed)?),
                };
                match reader.contents(oid, u64::MAX).map_err(failed)? {
                    Some((info, bytes)) if info.kind == "blob" => Some(bytes),
                    _ => {
                        return Err(graph_error(
                            "graph.git",
                            format!("the {:?} version {oid} isn't in this clone", req.take),
                        ));
                    }
                }
            }
            None => None,
        };
        let held = writer.read(&base, path).map_err(|e| from_ref(e.into()))?;
        not_leased(
            call,
            &top,
            path,
            [held.as_deref(), bytes.as_deref()],
            notices,
        )?;
        if held != bytes {
            changes.push(match bytes {
                Some(bytes) => mdkg_graph::refwrite::Change::Put {
                    path: (*path).clone(),
                    bytes,
                },
                None => mdkg_graph::refwrite::Change::Delete {
                    path: (*path).clone(),
                },
            });
        }
        entries.push(((*path).clone(), c.merge.clone()));
    }
    let commit = if changes.is_empty() {
        None
    } else {
        let shown: Vec<String> = paths.iter().map(|p| shown_path(p)).collect();
        let request = mdkg_graph::refwrite::Request {
            id: format!("sync-resolve-{}", mdkg_format::Uuid7::now()),
            base: Some(base),
            changes,
            message: format!("resolve sync conflict on {}", shown.join(", ")),
            trailers: vec![],
        };
        let lock = writer
            .lock(mdkg_graph::refwrite::LockKind::Exclusive)
            .map_err(|e| from_ref(e.into()))?;
        let prepared = writer
            .prepare(&lock, &request)
            .map_err(|e| from_ref(e.into()))?;
        let folder = graph.folder("").map_err(from_ref)?;
        let graph_id = prepared
            .parent
            .as_deref()
            .map(|p| writer.graph_id_at(p))
            .transpose()
            .map_err(|e| from_ref(e.into()))?
            .flatten()
            .unwrap_or_default();
        let definitions = super::definition_check(call);
        if let Err(e) = sync::validate_tip(&top, &folder, &graph_id, &prepared.commit, &definitions)
        {
            writer.unpin(&lock, &prepared).ok();
            return Err(from_ref(e).with_hint(
                "nothing was published and the conflicts stay open; settle the paths that \
                 belong together (a rename's old and new path) in one `graph resolve`"
                    .to_owned(),
            ));
        }
        let receipt = writer
            .publish(&lock, &prepared)
            .map_err(|e| from_ref(e.into()))?;
        writer
            .unpin(&lock, &prepared)
            .map_err(|e| from_ref(e.into()))?;
        Some(receipt.commit)
    };
    // All in one write (Terra #19565): a retry after a crash here selects
    // the same entries and publishes nothing new.
    let cleared = sync::clear_conflicts(&graph.common, &sync_lock, &entries).map_err(from_ref)?;
    let took = match req.take {
        Take::Local => "local",
        Take::Remote => "remote",
    };
    Ok(ResolveData {
        paths: entries.into_iter().map(|(p, _)| p).collect(),
        took: took.into(),
        commit,
        cleared,
    })
}

/// The one open conflict on `path` a resolution settles (DECISION 20,
/// Terra #19640): the only one, or the one in `merge` (a commit id
/// prefix). With several and no `merge`, it refuses and lists them, so a
/// retry after an uncertain outcome never settles an older conflict in
/// place of the one the person chose.
fn select<'a>(
    list: &'a [sync::Conflict],
    path: &str,
    merge: Option<&str>,
) -> Result<&'a sync::Conflict, GraphError> {
    let mut open: Vec<&sync::Conflict> = list.iter().filter(|c| c.path == path).collect();
    if open.is_empty() {
        // Not recorded as typed: the escaped form `graph conflicts` shows
        // for a path with hidden characters. An exact match always wins.
        open = list
            .iter()
            .filter(|c| c.path != path && shown_path(&c.path) == path)
            .collect();
    }
    let shown = shown_path(path);
    let found: Vec<&sync::Conflict> = match merge {
        Some(m) => open
            .iter()
            .copied()
            .filter(|c| c.merge.starts_with(m))
            .collect(),
        None => open.clone(),
    };
    match (found.as_slice(), merge) {
        ([c], _) => Ok(c),
        ([], None) => Err(GraphError::not_found(
            Code::NodeNotFound,
            format!("no recorded sync conflict for {shown}"),
        )),
        ([], Some(m)) => Err(GraphError::not_found(
            Code::NodeNotFound,
            format!("no recorded sync conflict for {shown} in merge {m}"),
        )),
        (several, _) => {
            let merges: Vec<String> = several
                .iter()
                .map(|c| c.merge[..c.merge.len().min(12)].to_owned())
                .collect();
            Err(GraphError::usage(
                Code::UsageInvalidArguments,
                format!(
                    "{shown} has {} open sync conflicts (merges {}); name one with --merge",
                    several.len(),
                    merges.join(", ")
                ),
            )
            .with_hint(format!(
                "`{} graph conflicts` lists them; settle the newest first",
                mdkg_format::program::BIN
            )))
        }
    }
}

/// Refuses a resolution of a node someone else holds a lease on (Terra
/// #17687): a worker's lease protects the graph version it works from,
/// and a person's resolution would overwrite it. The lease is looked up
/// by path and by the node's id in either version. A store that can't be
/// read refuses too, as every lease-checking operation does.
fn not_leased<'a>(
    call: &Call,
    top: &Path,
    path: &str,
    versions: impl IntoIterator<Item = Option<&'a [u8]>>,
    notices: &mut Vec<Diagnostic>,
) -> Result<(), GraphError> {
    let clock = call.clock();
    let driver = call
        .host()
        .merge_driver
        .as_deref()
        .and_then(Path::to_str)
        .map(mdkg_git::merge::driver_command);
    let at = crate::view::Opening {
        config_files: call.inputs.git_config_files.as_deref(),
        own_merge_driver: driver.as_deref(),
        ttl_ms: clock.lease_ttl_ms,
        now_ms: clock.now_ms,
    };
    let Some(view) = crate::view::open_at(top, at, notices)? else {
        return Ok(());
    };
    let repo = crate::leases::repo::Repo::open(
        top,
        call.inputs.git_config_files.as_deref(),
        driver.clone(),
    )?;
    let actor = repo.actor(
        call.actor()
            .map(str::to_owned)
            .or_else(|| call.caller().and_then(|c| c.actor.clone())),
    );
    let ids: Vec<Option<String>> = versions
        .into_iter()
        .flatten()
        .flat_map(frontmatter_ids)
        .map(Some)
        .chain([None])
        .collect();
    for id in &ids {
        if let Some(lease) = view.holder(path, id.as_deref())
            && lease.owner != actor
        {
            let owner = lease.owner.clone();
            let mut e = GraphError::conflict(
                Code::CoordLeaseHeld,
                format!(
                    "{} is leased by {owner}; resolve it once their lease ends, or ask them to",
                    shown_path(path)
                ),
            );
            *e.diagnostic = e.diagnostic.as_ref().clone().held_by([owner]);
            return Err(e);
        }
    }
    Ok(())
}

/// The ids a node file's front matter may name: what the format's parser
/// reads (either lexical rule), and a tolerant scan beside it (CRLF lines,
/// spaces around the key), so a lookup never misses a valid spelling
/// (Terra #17986). Extra candidates only mean extra lease lookups.
fn frontmatter_ids(bytes: &[u8]) -> Vec<String> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for lex in [
        mdkg_format::frontmatter::Lexical::Js,
        mdkg_format::frontmatter::Lexical::Ascii,
    ] {
        if let Ok(parsed) = mdkg_format::frontmatter::parse_with(text, "node.md", lex)
            && let Some(id) = parsed.frontmatter.get("id").and_then(|v| v.as_str())
        {
            ids.push(id.trim().trim_matches(['"', '\'']).trim().to_owned());
        }
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines().map(|l| l.trim_end_matches('\r'));
    if lines.next().map(str::trim_end) == Some("---") {
        for line in lines {
            if line.trim_end() == "---" {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && key.trim() == "id"
            {
                ids.push(value.trim().trim_matches(['"', '\'']).trim().to_owned());
            }
        }
    }
    ids.retain(|id| !id.is_empty());
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::{ResolveRequest, frontmatter_ids};

    /// P2CLI-GRAPH review 1 F1: a path is never split at a comma, from an
    /// array (the CLI's positionals) or one text (an MCP tool's).
    #[test]
    fn each_path_is_kept_whole() {
        let req = |v: serde_json::Value| -> Vec<String> {
            serde_json::from_value::<ResolveRequest>(v)
                .expect("request")
                .paths
        };
        assert_eq!(
            req(serde_json::json!({"paths": [".mdkg/a,b.txt", ".mdkg/c"], "take": "local"})),
            [".mdkg/a,b.txt", ".mdkg/c"]
        );
        assert_eq!(
            req(serde_json::json!({"paths": ".mdkg/a,b.txt", "take": "remote"})),
            [".mdkg/a,b.txt"]
        );
    }

    #[test]
    fn every_valid_spelling_of_the_id_is_found() {
        let id = "task-01a1a432-0827-7632-851d-9a4435c3ef63";
        for text in [
            format!("---\nid: {id}\ntype: task\n---\nbody\n"),
            format!("---\r\nid: {id}\r\ntype: task\r\n---\r\nbody\r\n"),
            format!("---\nid :  {id}  \n---\n"),
            format!("---\n  id: \"{id}\"\n---\n"),
        ] {
            assert_eq!(frontmatter_ids(text.as_bytes()), [id], "{text:?}");
        }
        assert!(frontmatter_ids(b"no front matter\nid: x\n").is_empty());
    }
}
