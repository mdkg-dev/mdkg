//! Settled reads (A29, "A done file that didn't settle reads as
//! unsettled"): how `show`, `list` and every read derived from done count
//! a node whose effective status is `done`.

use std::path::Path;

use mdkg_coord_sqlite::entries::{self, EntryError, Env};
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_graph::IndexNode;
use serde_json::Value;

use crate::git_env::{GitEnv, HISTORY_LIMIT, git_error, git_read};

/// Where a graph's settled reads look: how a node file is read (by its
/// path from the graph root: from disk, or at the graph ref's tip), the
/// worktree's top, the root's path inside it (`""` or `sub/dir/`), and
/// whether a graph path is a store-folder node (profile C, read from the
/// store, never from git).
pub struct Place<'a> {
    pub read: &'a dyn Fn(&str) -> Option<Vec<u8>>,
    pub top: &'a Path,
    pub prefix: &'a str,
    pub store_local: &'a dyn Fn(&str) -> bool,
}

impl std::fmt::Debug for Place<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Place")
            .field("top", &self.top)
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

/// How a read reports a node whose effective status is `done` (A29, "A
/// done file that didn't settle reads as unsettled"). A node without a
/// ledger reads as in 0.7.0.
pub const UNSETTLED: &str = "done (unsettled)";
/// Without the coordinator: a git-work file whose `status: done` comes
/// with a `# Ledger` section, since only the store can say it settled.
pub const UNKNOWN: &str = "done (unknown)";

/// Settled reads (A29, "A done file that didn't settle reads as
/// unsettled", with the orchestrator's call on #10251): for each node
/// whose effective status is `done`, `None` when it reads as done (no
/// ledger, or settled), else [`UNSETTLED`], or [`UNKNOWN`] when git
/// can't answer.
///
/// A revision is settled when a `ledger.settle` record has its revision
/// digest and, in git work when the record has a range, the revision
/// sits on a tree holding the reviewed content:
/// - fast: the record's `at` is in HEAD's history, where the settle's own
///   gate passed on that revision;
/// - otherwise, at the commit where the done revision arrived (the newest
///   in HEAD's first-parent history whose file says done with this
///   revision while its first parent's doesn't; `status: done` is
///   stripped from the revision, so a revision alone would arrive before
///   the work did), the record's landings must be in its history, or its
///   tree must hold the settled content of the walk's paths
///   ([`record_landed`], GATELAND R5). So later commits elsewhere never
///   unsettle a node, a squash carrying the work keeps it settled, and a
///   cherry-pick onto a tree without the landed work unsettles it;
/// - a node done by the coordinator's mark alone (the file here isn't
///   done) is settled when a record settled the mark's changeset.
///
/// Whether a record's `at` is in HEAD's history is read in process, a
/// shallow clone as git reads it, with no bound. The first-parent history
/// is read once per command, bounded at 10,000 commits.
/// The arrival search's bound is shared: one path-limited log for every
/// node the command reads lists at most 10,000 commits touching any of
/// them, so with many nodes a node's arrival can fall past it sooner.
/// Past the bound a revision that matches reads settled (a residual:
/// reads aren't authority, and `done`'s gate re-checks content; Terra's
/// #10508, 2). Results are cached per record and commit.
pub fn unsettled(
    place: &Place<'_>,
    reads: &entries::reads::LedgerReads,
    nodes: &[(&IndexNode, Option<String>)],
) -> Vec<Option<&'static str>> {
    let mut out: Vec<Option<&'static str>> = vec![None; nodes.len()];
    // Each git-work node still to judge: its index, top-relative path,
    // revision and the matching records with a range.
    let mut pending: Vec<(usize, String, String, Vec<&Value>)> = Vec::new();
    for (i, (node, mark)) in nodes.iter().enumerate() {
        let Ok(link) = NodeLink::of(&node.id) else {
            continue;
        };
        if !reads.has_ledger(&link.uuid) {
            continue;
        }
        let Some(bytes) = (place.read)(&node.path) else {
            out[i] = Some(UNKNOWN);
            continue;
        };
        // Done by the coordinator's mark alone (the file here isn't, as
        // in another worktree before the merge): settled when a record
        // settled that mark's changeset, as `done` writes them together.
        if !file_says_done(&bytes) {
            let settled = mark.as_deref().is_some_and(|m| {
                reads
                    .settles(&link.uuid)
                    .iter()
                    .any(|r| r.get("changeset").and_then(Value::as_str) == Some(m))
            });
            if !settled {
                out[i] = Some(UNSETTLED);
            }
            continue;
        }
        let revision = mdkg_format::Digest::of_bytes(&entries::section::node_revision_text(&bytes))
            .to_string();
        let matching: Vec<&Value> = reads
            .settles(&link.uuid)
            .iter()
            .filter(|r| r.get("revision").and_then(Value::as_str) == Some(revision.as_str()))
            .collect();
        if matching.is_empty() {
            out[i] = Some(UNSETTLED);
            continue;
        }
        let local = (place.store_local)(&node.path);
        let ranged: Vec<&Value> = matching
            .iter()
            .copied()
            .filter(|r| record_range(r).is_some())
            .collect();
        if local || ranged.len() < matching.len() {
            continue;
        }
        pending.push((
            i,
            format!("{}{}", place.prefix, node.path),
            revision,
            ranged,
        ));
    }
    if pending.is_empty() {
        return out;
    }
    let judged = (|| -> Result<Vec<(usize, bool)>, EntryError> {
        let env = GitEnv::new(place.top).map_err(|e| git_error(e.diagnostic.message))?;
        let head = mdkg_git::commit_of(place.top, "HEAD").map_err(git_error)?;
        let limit = format!("--max-count={HISTORY_LIMIT}");
        // In HEAD's history, read in process (a shallow clone as git reads
        // it), starting no git. An `at` this repository doesn't have isn't
        // in it.
        let in_history = |at: &str| {
            let at = at.to_ascii_lowercase();
            matches!(at.len(), 40 | 64)
                && at.bytes().all(|b| b.is_ascii_hexdigit())
                && crate::git_env::is_ancestor(place.top, &at, &head).unwrap_or(false)
        };
        let mut judged = Vec::new();
        let mut slow = Vec::new();
        for (i, path, revision, records) in &pending {
            let fast = records
                .iter()
                .any(|r| r.get("at").and_then(Value::as_str).is_some_and(in_history));
            if fast {
                judged.push((*i, true));
            } else {
                slow.push((*i, path, revision, records));
            }
        }
        if slow.is_empty() {
            return Ok(judged);
        }
        // One first-parent history read for every node still to judge:
        // the commits touching each path, newest first.
        let mut args = vec![
            "--literal-pathspecs".to_string(),
            "log".into(),
            "--first-parent".into(),
            "--no-renames".into(),
            "--ignore-submodules=none".into(),
            "--no-show-signature".into(),
            limit.clone(),
            "--format=%x01%H".into(),
            "-z".into(),
            "--name-only".into(),
            head.clone(),
            "--".into(),
        ];
        args.extend(slow.iter().map(|(_, p, _, _)| (*p).clone()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let listed = git_read(env.common(), &args)?
            .ok_or_else(|| git_error("can't read HEAD's first-parent history"))?;
        let mut touching: std::collections::HashMap<String, Vec<String>> = Default::default();
        let mut commits = 0usize;
        for chunk in listed.split(|b| *b == 1).filter(|c| !c.is_empty()) {
            let mut parts = chunk.split(|b| *b == 0);
            let sha = String::from_utf8_lossy(parts.next().unwrap_or_default()).to_string();
            commits += 1;
            for p in parts {
                let p = String::from_utf8_lossy(p);
                let p = p.trim_start_matches('\n');
                if !p.is_empty() {
                    touching.entry(p.to_string()).or_default().push(sha.clone());
                }
            }
        }
        let bounded = commits >= HISTORY_LIMIT;
        // By record and commit.
        let mut checked: std::collections::HashMap<(String, String), bool> = Default::default();
        // The node file's revision at `c` when it says done there.
        let revision_at = |c: &str, path: &str| -> Result<Option<String>, EntryError> {
            let Some(entry) = env.tree_entry(c, path)? else {
                return Ok(None);
            };
            let Some(oid) = entry
                .split('\t')
                .next()
                .and_then(|head| head.split(' ').nth(2))
            else {
                return Ok(None);
            };
            let bytes = env.blob(oid)?;
            Ok(file_says_done(&bytes).then(|| {
                mdkg_format::Digest::of_bytes(&entries::section::node_revision_text(&bytes))
                    .to_string()
            }))
        };
        for (i, path, revision, records) in slow {
            let list = touching.get(path.as_str()).cloned().unwrap_or_default();
            // Where the done revision arrived: the oldest of the newest
            // run of commits whose file says done with this revision (a
            // `status` or `updated` change keeps the run; the commit
            // before it had another revision or wasn't done). None when
            // HEAD's file isn't it (a working-tree revision), which is
            // checked at HEAD.
            let mut arrived: Option<&str> = None;
            let mut whole_run = true;
            for c in &list {
                if revision_at(c, path)?.as_deref() == Some(revision.as_str()) {
                    arrived = Some(c);
                } else {
                    whole_run = false;
                    break;
                }
            }
            if whole_run && bounded {
                // The arrival lies past the bound: revision equality
                // alone (a residual).
                judged.push((i, true));
                continue;
            }
            let at = arrived.unwrap_or(&head).to_string();
            let mut ok = false;
            for r in records {
                let key = (r.to_string(), at.clone());
                let landed = match checked.get(&key) {
                    Some(l) => *l,
                    None => {
                        let l = record_landed(&env, r, &at)?;
                        checked.insert(key, l);
                        l
                    }
                };
                if landed {
                    ok = true;
                    break;
                }
            }
            judged.push((i, ok));
        }
        Ok(judged)
    })();
    match judged {
        Ok(judged) => {
            for (i, ok) in judged {
                if !ok {
                    out[i] = Some(UNSETTLED);
                }
            }
        }
        Err(_) => {
            for (i, ..) in &pending {
                out[*i] = Some(UNKNOWN);
            }
        }
    }
    out
}

/// Whether a node file's front matter says `status: done`.
fn file_says_done(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return false;
    }
    lines
        .take_while(|l| l.trim_end() != "---")
        .filter_map(|l| l.strip_prefix("status:"))
        .any(|v| v.trim().trim_matches(['"', '\'']) == "done")
}

/// A settle record's walk `{base, head}`, when it has one.
fn record_range(record: &Value) -> Option<(&str, &str)> {
    let range = record.get("range")?;
    Some((range.get("base")?.as_str()?, range.get("head")?.as_str()?))
}

/// Whether a settle record's reviewed work is in commit `at`'s history
/// (GATELAND R5): every landing it recorded (`landings`, each landing's
/// merge), or, for a record an earlier build wrote without them, its
/// walk's final SHA. Otherwise (a squash or a rebase, which keeps no
/// ancestry), whether `at`'s tree holds what the settle's commit held at
/// every path its landings changed (each `diff(first, merge)`, so a file a
/// landing's resolution added counts; for a record without landings, the
/// walk's), apart from those a walk residual accepted (`waived`). Read
/// in-process: a done revision cherry-picked onto a tree without the
/// landed work reads unsettled.
fn record_landed(env: &GitEnv, record: &Value, at: &str) -> Result<bool, EntryError> {
    if record_ancestry(env, record, at)? {
        return Ok(true);
    }
    let (Some((base, f)), Some(settled)) = (
        record_range(record),
        record.get("at").and_then(Value::as_str),
    ) else {
        return Ok(false);
    };
    let waived: Vec<&str> = record
        .get("waived")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut paths = std::collections::BTreeSet::new();
    let landings: Vec<(&str, &str)> = record
        .get("landings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| Some((l.get("first")?.as_str()?, l.get("merge")?.as_str()?)))
        .collect();
    if landings.is_empty() {
        paths.extend(env.diff_paths(base, f)?);
    }
    for (first, merge) in landings {
        paths.extend(env.diff_paths(first, merge)?);
    }
    for p in paths {
        if waived.contains(&p.as_str()) {
            continue;
        }
        if env.tree_entry(settled, &p)? != env.tree_entry(at, &p)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether every landing a settle record names, or (with none) its walk's
/// final SHA, is in `at`'s history.
fn record_ancestry(env: &GitEnv, record: &Value, at: &str) -> Result<bool, EntryError> {
    let merges: Vec<&str> = record
        .get("landings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|l| l.get("merge").and_then(Value::as_str))
        .collect();
    if merges.is_empty() {
        return match record_range(record) {
            Some((_, f)) => env.contains(f, at),
            None => Ok(false),
        };
    }
    for m in merges {
        if !env.contains(m, at)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Without the coordinator (a read that skipped a store it couldn't
/// read): whether a node whose file says `status: done` reads
/// [`UNKNOWN`], a git-work file with a `# Ledger` heading line.
pub fn unknown_without_store(node: &IndexNode) -> bool {
    node.status.as_deref() == Some("done")
        && !mdkg_graph::store_work::is_store_path(&node.path)
        && node.body.lines().any(|l| l.trim_end() == "# Ledger")
}
