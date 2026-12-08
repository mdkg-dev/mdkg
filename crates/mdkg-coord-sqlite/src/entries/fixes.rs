//! A finding's fixes and their verifies: fix records, `Fixes:` trailers
//! and the checks that a fix is still present at the head verified.

use super::op::Action;
use super::rounds::{Round, node_rounds, present_rounds, rounds_now, walk_base};
use super::rows::{Step, bad_transition, load, load_all, plain, transition};
use super::{
    Change, Changed, Class, Entry, EntryError, Env, Kind, REPOINT_NOT_FIX, REPOINT_SAME,
    REPOINT_SCOPE, REPOINT_TREE, RepointRefusal,
};
use crate::ledger::NodeLink;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// A finding's declared fix commits and its fixers, reconciled with its
/// history every time: what the entry records, together with every `fix`
/// and `supersede` event's actor and the commits its record's snapshot
/// named (else its SHA), less the commits a supersede withdrew
/// (`superseded_commits`). So a finding fixed before these fields were
/// kept, or one whose fields an earlier build filled from its last fix
/// only, loses no fixer, who could then verify, and no commit, which would
/// drop out of the checks.
pub(super) fn fix_record(
    tx: &Connection,
    e: &Entry,
) -> Result<(Vec<String>, Vec<String>), EntryError> {
    let mut declared = e.get_strs("fix_commits");
    let mut fixers = e.get_strs("fixers");
    let superseded = e.get_strs("superseded_commits");
    let push = |list: &mut Vec<String>, v: &str| {
        if !v.is_empty() && !list.iter().any(|d| d == v) {
            list.push(v.to_string());
        }
    };
    let mut fixes: Vec<(String, Option<String>, Option<Value>)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT ev.actor, ev.sha, l.record FROM entry_events ev
             LEFT JOIN log l ON l.seq = ev.log_seq
             WHERE ev.node_uuid = ?1 AND ev.entry_id = ?2 AND ev.op IN ('fix', 'supersede')
             ORDER BY ev.seq",
        )?;
        let rows = stmt.query_map(params![e.node.uuid, e.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (actor, sha, record) = row?;
            let fix = record
                .and_then(|r| serde_json::from_str::<Value>(&r).ok())
                .and_then(|r| r.pointer("/body/snapshot/fix").cloned());
            fixes.push((actor, sha, fix));
        }
    }
    if let Some(last) = e.data.get("fix") {
        fixes.push((
            last.get("by")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            last.get("sha").and_then(Value::as_str).map(str::to_string),
            Some(last.clone()),
        ));
    }
    for (actor, sha, fix) in &fixes {
        let listed = fix
            .as_ref()
            .and_then(|f| f.get("commits"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str);
        for commit in listed {
            push(&mut declared, commit);
        }
        if let Some(sha) = sha {
            push(&mut declared, sha);
        }
        push(&mut fixers, actor);
    }
    declared.retain(|c| !superseded.contains(c));
    Ok((declared, fixers))
}

/// The store's additive meta marker that it holds a fix scope: a
/// fix's declared paths or a verifier's watch scope. Written once,
/// lazily, never removed; the schema `9` bump keeps an older build,
/// whose `repoint` doesn't know the scope, off the store.
pub const NARROWED_SCOPE_META: &str = "narrowed_fix_scope";

/// Minimum coordinator store schema version required before persisting
/// narrowed fix scopes (`fix_declared_paths` / `verified.watch_paths`).
/// Schema 9 fences pre-scope schema-8 binaries off the store so legacy
/// `repoint` cannot rewrite narrowed records.
const NARROWED_SCOPE_MIN_SCHEMA: u32 = 9;

fn mark_narrowed(tx: &Connection) -> Result<(), EntryError> {
    crate::store::check_schema(tx)?;
    let version = tx
        .query_row("SELECT value FROM meta WHERE key = 'schema'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .unwrap_or_default();
    if version
        .parse::<u32>()
        .ok()
        .is_none_or(|v| v < NARROWED_SCOPE_MIN_SCHEMA)
    {
        return Err(crate::store::StoreError::BadMeta(format!("schema {version:?}")).into());
    }
    tx.execute(
        "INSERT OR IGNORE INTO meta (key, value) VALUES (?1, '1')",
        [NARROWED_SCOPE_META],
    )?;
    Ok(())
}

/// The paths finding `e` declared for fix commit `sha`
/// (`fix_declared_paths`), empty when it declared none.
fn declared_paths(e: &Entry, sha: &str) -> BTreeSet<String> {
    e.data
        .get("fix_declared_paths")
        .and_then(|d| d.get(sha))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect()
}

/// Whether finding `e`'s verification holds a reviewer-confirmed scope
/// (`watch_paths`) while it's verified.
pub(super) fn watched(e: &Entry) -> bool {
    e.state == "verified"
        && e.data
            .get("verified")
            .is_some_and(|v| v.get("watch_paths").is_some())
}

/// Whether finding `e` holds a scope a re-point of fix commit `from`
/// must keep: paths declared for `from`, or a confirmed scope.
pub(super) fn scoped(e: &Entry, from: &str) -> bool {
    !declared_paths(e, from).is_empty() || watched(e)
}

/// Whether re-pointing `e`'s fix commit `from` to `to` (the same tree) keeps
/// its scope exact: `to` changes every path declared for `from`; with a
/// confirmed scope, `to` changes just the paths `from` did; and each such
/// path reads the same at both first parents, so the two commits make the
/// same change there.
fn scope_holds(e: &Entry, from: &str, to: &str, env: &dyn Env) -> Result<bool, EntryError> {
    if !scoped(e, from) {
        return Ok(true);
    }
    let declared = declared_paths(e, from);
    let (from_paths, from_parent) = env.commit_paths(from)?;
    let (to_paths, to_parent) = env.commit_paths(to)?;
    if !declared.is_subset(&to_paths) || (watched(e) && from_paths != to_paths) {
        return Ok(false);
    }
    let entry = |parent: &Option<String>, path: &str| match parent {
        Some(p) => env.tree_entry(p, path),
        None => Ok(None),
    };
    let relevant = if watched(e) { &from_paths } else { &declared };
    for path in relevant {
        if entry(&from_parent, path)? != entry(&to_parent, path)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Checks that `paths` are all changed by `sha`, and when `write` is true
/// persists `fix_declared_paths` and the `narrowed_fix_scope` meta marker.
pub(super) fn declare_paths(
    tx: &Connection,
    e: &mut Entry,
    sha: &str,
    paths: &[String],
    env: &dyn Env,
    write: bool,
) -> Result<(), EntryError> {
    if paths.is_empty() {
        return Ok(());
    }
    let changed = env.commit_paths(sha)?.0;
    if let Some(path) = paths.iter().find(|p| !changed.contains(*p)) {
        return Err(EntryError::ScopeRefused {
            entry: e.path(),
            field: "paths",
            path: path.clone(),
            commit: Some(sha.to_string()),
        });
    }
    if !write {
        return Ok(());
    }
    mark_narrowed(tx)?;
    let mut declared = match e.data.get("fix_declared_paths") {
        Some(Value::Object(m)) => m.clone(),
        _ => serde_json::Map::new(),
    };
    declared.insert(sha.to_string(), json!(paths));
    e.data
        .insert("fix_declared_paths".into(), Value::Object(declared));
    Ok(())
}

type FixEvent = (String, String, Option<String>, Option<String>);

fn log_strs(record: Option<&str>, ptr: &str) -> Option<Vec<String>> {
    let val: Value = serde_json::from_str(record?).ok()?;
    let arr = val.pointer(ptr)?.as_array()?;
    Some(
        arr.iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
    )
}

pub(super) fn resolve_fix_commits(
    env: &dyn Env,
    sha: &str,
    commits: &[String],
) -> Result<(String, Vec<String>), EntryError> {
    let sha = env.commit(sha)?;
    let mut named = vec![sha.clone()];
    for commit in commits {
        let full = env.commit(commit)?;
        if !named.contains(&full) {
            named.push(full);
        }
    }
    Ok((sha, named))
}

fn fix_events(tx: &Connection, e: &Entry, limit: i64) -> Result<Vec<FixEvent>, EntryError> {
    let mut stmt = tx.prepare(
        "SELECT ev.op, ev.actor, ev.sha, l.record FROM entry_events ev \
         LEFT JOIN log l ON l.seq = ev.log_seq \
         WHERE ev.node_uuid = ?1 AND ev.entry_id = ?2 \
           AND ev.op IN ('fix', 'supersede', 'repoint') ORDER BY ev.seq DESC LIMIT ?3",
    )?;
    let rows = stmt.query_map(params![e.node.uuid, e.id, limit], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn event_matches(
    (op, actor, ev_sha, rec): &FixEvent,
    c: &Change<'_>,
    sha: &str,
    named: &[String],
    e: &Entry,
) -> bool {
    let Action::Fix {
        supersede, paths, ..
    } = &c.op.action
    else {
        return false;
    };
    let rec_paths: BTreeSet<String> = match rec.as_deref() {
        Some(r) => log_strs(Some(r), "/body/fix_paths")
            .or_else(|| log_strs(Some(r), &format!("/body/snapshot/fix_declared_paths/{sha}")))
            .unwrap_or_default()
            .into_iter()
            .collect(),
        None => declared_paths(e, sha),
    };
    let rec_commits = log_strs(rec.as_deref(), "/body/snapshot/fix/commits")
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| ev_sha.clone().into_iter().collect());
    op == if *supersede { "supersede" } else { "fix" }
        && actor == c.actor
        && ev_sha.as_deref() == Some(sha)
        && rec_commits == named
        && rec_paths == paths.iter().cloned().collect()
}

pub(super) fn repeated_fix(
    tx: &Connection,
    e: &Entry,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Option<String>, EntryError> {
    let Action::Fix { sha, commits, .. } = &c.op.action else {
        return Ok(None);
    };
    let Some(fix) = e.data.get("fix").and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(sha0) = fix.get("sha").and_then(Value::as_str) else {
        return Ok(None);
    };
    if fix.get("by").and_then(Value::as_str) != Some(c.actor) || fix.get("from").is_some() {
        return Ok(None);
    }
    let (sha, named) = match resolve_fix_commits(env, sha, commits) {
        Ok(pair) if pair.0 == sha0 => pair,
        Ok(_) | Err(EntryError::UnknownCommit(_)) => return Ok(None),
        Err(other) => return Err(other),
    };
    let ok = fix_events(tx, e, 1)?
        .first()
        .is_some_and(|ev| event_matches(ev, c, &sha, &named, e));
    Ok(ok.then(|| e.path()))
}

pub(super) fn stale_reopen_fix(
    tx: &Connection,
    e: &Entry,
    sha: &str,
    named: &[String],
    declared: &[String],
    c: &Change<'_>,
) -> Result<bool, EntryError> {
    let Action::Fix {
        supersede, paths, ..
    } = &c.op.action
    else {
        return Ok(false);
    };
    if e.state != "reopened" {
        return Ok(false);
    }
    let gone = e.get_strs("superseded_commits");
    let all_known = named
        .iter()
        .all(|cm| declared.contains(cm) || gone.contains(cm));
    let wanted: BTreeSet<String> = paths.iter().cloned().collect();
    if !*supersede {
        let rescoping = !paths.is_empty()
            && named.iter().all(|cm| !gone.contains(cm))
            && declared_paths(e, sha) != wanted;
        return Ok(all_known
            && (!rescoping
                || fix_events(tx, e, -1)?
                    .iter()
                    .any(|ev| event_matches(ev, c, sha, named, e))));
    }
    Ok(
        (all_known && declared == named && declared_paths(e, sha) == wanted)
            || fix_events(tx, e, -1)?
                .iter()
                .any(|ev| event_matches(ev, c, sha, named, e)),
    )
}

/// Records finding `e` (open or reopened) fixed at `sha`, declaring
/// `named` (`sha` first) beside every fix commit it declared before
/// (decided 2026-10-29: every one counts, across reopens), with `c.actor`
/// among its fixers, which never verify. A commit
/// declared again is no longer superseded. `trailer` marks a fix read
/// from a commit's `Fixes:` line ([`record_trailer_fixes`]).
pub(super) fn fix_with(
    tx: &Connection,
    e: &mut Entry,
    sha: String,
    named: Vec<String>,
    trailer: Option<&str>,
    c: &Change<'_>,
) -> Result<Changed, EntryError> {
    // A finding fixed before `fix_commits` and `fixers` were recorded
    // carries them forward from every fix its history holds.
    let (mut declared, fixers) = fix_record(tx, e)?;
    for commit in &named {
        if !declared.contains(commit) {
            declared.push(commit.clone());
        }
    }
    let mut gone = e.get_strs("superseded_commits");
    if gone.iter().any(|c| named.contains(c)) {
        gone.retain(|c| !named.contains(c));
        e.data.insert("superseded_commits".into(), json!(gone));
    }
    fixed_at(tx, e, (sha, named), declared, fixers, "fix", trailer, c)
}

/// [`fix_with`]'s and a supersede's record: `fix`, `fix_commits` and
/// `fixers` (with `c.actor`), then the transition to `fixed`.
#[allow(clippy::too_many_arguments)]
pub(super) fn fixed_at(
    tx: &Connection,
    e: &mut Entry,
    (sha, named): (String, Vec<String>),
    declared: Vec<String>,
    mut fixers: Vec<String>,
    op_name: &str,
    trailer: Option<&str>,
    c: &Change<'_>,
) -> Result<Changed, EntryError> {
    if !fixers.iter().any(|f| f == c.actor) {
        fixers.push(c.actor.to_string());
    }
    let mut fix = json!({"sha": sha, "commits": named, "by": c.actor, "at": c.now_ms});
    if let Some(how) = trailer {
        fix["from"] = how.into();
    }
    e.data.insert("fix".into(), fix);
    e.data.insert("fix_commits".into(), json!(declared));
    e.data.insert("fixers".into(), json!(fixers));
    let fix_paths = match &c.op.action {
        Action::Fix { paths, .. } if trailer.is_none() => Some(paths.clone()),
        _ => None,
    };
    let step = Step {
        sha: Some(sha),
        fix_paths,
        ..plain(op_name, None)
    };
    transition(tx, e, "fixed", step, c)
}

/// Re-points fixed or verified finding `e`'s fix commit `from` to `to`, for
/// one of its fixers, a coordinator or a person, when the two commits have
/// the same tree. When `write` is false (preflight), runs every check and
/// returns `Ok(None)` without mutating `e` or writing to the store.
pub(super) fn repoint(
    tx: &Connection,
    e: &mut Entry,
    from: &str,
    to: &str,
    c: &Change<'_>,
    env: &dyn Env,
    write: bool,
) -> Result<Option<Changed>, EntryError> {
    if !matches!(e.state.as_str(), "fixed" | "verified") {
        return Err(bad_transition(e, "repoint"));
    }
    let (declared, fixers) = fix_record(tx, e)?;
    if !matches!(c.class, Class::Coordinator | Class::Person)
        && !fixers.iter().any(|f| f == c.actor)
    {
        return Err(EntryError::NotAllowed {
            class: c.class,
            op: "repoint".into(),
        });
    }
    let (from, to) = (env.commit(from)?, env.commit(to)?);
    let refused = |why, trees| {
        EntryError::RepointRefused(Box::new(RepointRefusal {
            entry: e.path(),
            from: from.clone(),
            to: to.clone(),
            why,
            trees,
        }))
    };
    if !declared.contains(&from) {
        return Err(refused(REPOINT_NOT_FIX, None));
    }
    if from == to {
        return Err(refused(REPOINT_SAME, None));
    }
    let tree = env.commit_tree(&from)?;
    let other = env.commit_tree(&to)?;
    if tree != other {
        return Err(refused(REPOINT_TREE, Some((tree, other))));
    }
    if !scope_holds(e, &from, &to, env)? {
        return Err(refused(REPOINT_SCOPE, None));
    }
    // `to` in `from`'s place, once.
    let swap = |list: Vec<String>| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for commit in list {
            let commit = if commit == from { to.clone() } else { commit };
            if !out.contains(&commit) {
                out.push(commit);
            }
        }
        out
    };
    let strs = |v: Option<&Value>| -> Vec<String> {
        v.and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    // An unscoped verification's evidence is its fix commits' paths: read
    // before preflight returns so unavailable commit trees refuse read-only.
    let rebuilt_paths = if e.state == "verified" && !watched(e) {
        e.data
            .get("verified")
            .and_then(|v| v.get("fix_paths").map(|_| strs(v.get("fix_commits"))))
            .map(|commits| {
                let mut paths = BTreeSet::new();
                for commit in swap(commits) {
                    paths.extend(env.commit_paths(&commit)?.0);
                }
                Ok::<_, EntryError>(paths)
            })
            .transpose()?
    } else {
        None
    };
    if !write {
        return Ok(None);
    }
    let declared_from = declared_paths(e, &from);
    if !declared_from.is_empty()
        && let Some(Value::Object(d)) = e.data.get_mut("fix_declared_paths")
        && let Some(paths) = d.remove(&from)
    {
        d.insert(to.clone(), paths);
    }
    if let Some(Value::Object(fix)) = e.data.get_mut("fix") {
        if fix.get("sha").and_then(Value::as_str) == Some(from.as_str()) {
            fix.insert("sha".into(), json!(to));
        }
        let commits = swap(strs(fix.get("commits")));
        fix.insert("commits".into(), json!(commits));
    }
    if let Some(Value::Object(verified)) = e.data.get_mut("verified") {
        if verified.contains_key("fix_commits") {
            let commits = swap(strs(verified.get("fix_commits")));
            verified.insert("fix_commits".into(), json!(commits));
        }
        if let Some(paths) = rebuilt_paths {
            verified.insert("fix_paths".into(), json!(paths));
        }
    }
    e.data.insert("fix_commits".into(), json!(swap(declared)));
    let mut gone = e.get_strs("superseded_commits");
    gone.retain(|g| *g != to);
    if !gone.contains(&from) {
        gone.push(from.clone());
    }
    e.data.insert("superseded_commits".into(), json!(gone));
    let mut repoints = e
        .data
        .get("repoints")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    repoints.push(json!({
        "from": from, "to": to, "tree": tree, "by": c.actor, "at": c.now_ms,
    }));
    e.data.insert("repoints".into(), json!(repoints));
    let state = e.state.clone();
    let step = Step {
        sha: Some(to),
        ..plain("repoint", None)
    };
    Ok(Some(transition(tx, e, &state, step, c)?))
}

/// The fixes `fixes` (a range's `Fixes:` trailers for `node`, by finding
/// id, each with the commits naming it; [`crate::ledger::trailers`])
/// record, as `c.actor`, the one recording them: each finding of
/// `node` that's open, reopened or fixed is fixed at the first of its
/// commits it hasn't declared or had superseded, declaring all of those,
/// so a trailer already recorded, or withdrawn by a supersede, fixes
/// nothing again after a reopen. A fixed finding is fixed again at such a
/// commit, declaring it beside the fix it holds: that's an empty backfill
/// commit naming a fix that landed outside the round's range, or another
/// fix commit, and a clean round over the range then verifies it
/// ([`verify_round_fixes`](super::rounds::verify_round_fixes)). A commit the finding's head already holds (the
/// head of the last round opened before it, [`raised_against`]) came
/// before the finding and fixes nothing: reviews number their findings
/// from F1 each time, so an older trailer can name a later finding's id.
/// A head that can't be read fixes nothing. Findings in any other state, and ids `node` has no finding for, are
/// skipped.
pub(crate) fn record_trailer_fixes(
    tx: &Connection,
    node: &NodeLink,
    fixes: Option<&BTreeMap<String, Vec<String>>>,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Vec<Changed>, EntryError> {
    let mut changed = Vec::new();
    for (id, commits) in fixes.into_iter().flatten() {
        let Some(mut e) = load(tx, &node.uuid, id)? else {
            continue;
        };
        if e.kind != Kind::Finding || !matches!(e.state.as_str(), "open" | "reopened" | "fixed") {
            continue;
        }
        let known = fix_record(tx, &e)?.0;
        let gone = e.get_strs("superseded_commits");
        let bound = raised_against(tx, node, id)?;
        let mut new: Vec<String> = Vec::new();
        for sha in commits {
            if known.contains(sha) || gone.contains(sha) {
                continue;
            }
            // A head that can't be read (a dropped branch's) can't show
            // the commit came after: it fixes nothing (fails closed).
            if let Some(head) = &bound
                && env.contains(sha, head).unwrap_or(true)
            {
                continue;
            }
            new.push(sha.clone());
        }
        let Some(sha) = new.first().cloned() else {
            continue;
        };
        changed.push(fix_with(tx, &mut e, sha, new, Some("trailer"), c)?);
    }
    Ok(changed)
}

/// The head finding `id` of `node` was raised against: that of the last
/// review round opened before it, in the ledger's own event order (an
/// entry's first event), or `None` when no round came before it.
fn raised_against(
    tx: &Connection,
    node: &NodeLink,
    id: &str,
) -> Result<Option<String>, EntryError> {
    let mut stmt = tx.prepare(
        "SELECT e.data FROM entries e
         JOIN (SELECT entry_id, MIN(seq) AS first FROM entry_events
               WHERE node_uuid = ?1 GROUP BY entry_id) o ON o.entry_id = e.entry_id
         WHERE e.node_uuid = ?1 AND e.kind = 'review'
           AND o.first < (SELECT MIN(seq) FROM entry_events
                          WHERE node_uuid = ?1 AND entry_id = ?2)
         ORDER BY o.first DESC",
    )?;
    let rows = stmt.query_map(params![node.uuid, id], |r| r.get::<_, String>(0))?;
    for data in rows {
        let data: Value = serde_json::from_str(&data?)?;
        if let Some(head) = data.pointer("/range/sha").and_then(Value::as_str) {
            return Ok(Some(head.to_string()));
        }
    }
    Ok(None)
}

/// Verifies fixed (or, as `reverify`, verified) finding `e` at `at`, a
/// full commit id, for `verifier`, through its fix commit
/// `fix`: the op's is the finding's last fix, a clean round's the one
/// its range holds ([`verify_round_fixes`](super::rounds::verify_round_fixes)). `verify`'s checks and
/// record, shared by the op and a clean round's completion
/// ([`verify_round_fixes`](super::rounds::verify_round_fixes)). A fixer is never the verifier; the actor
/// recording a round's verify (the launcher attesting a reviewer's
/// verdict) only records it, so it may be a fixer, such as the round's
/// sender a `Fixes:` trailer names. Writes nothing when refused.
#[allow(clippy::too_many_arguments)]
pub(super) fn verify_at(
    tx: &Connection,
    e: &mut Entry,
    fix: &str,
    at: &str,
    op_name: &str,
    verifier: &str,
    confirm: &BTreeSet<String>,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Changed, EntryError> {
    // The fixer never verifies: every recorded fixer, and the last
    // fix's `by` for a finding fixed before `fixers` was recorded. The verify
    // op's verifier is its actor.
    if fix_record(tx, e)?.1.iter().any(|f| f == verifier) {
        return Err(EntryError::NotAllowed {
            class: c.class,
            op: "verify".to_string(),
        });
    }
    let fix = fix.to_string();
    let not_covered = || EntryError::NotCovered {
        entry: e.path(),
        fix: fix.clone(),
        at: at.to_string(),
    };
    if fix.is_empty() || !env.contains(&fix, at)? {
        return Err(not_covered());
    }
    // Inside a round on the node, open or closed.
    // Less a round a pruned head left.
    let rounds = present_rounds(node_rounds(tx, &e.node, false)?, env)?;
    let holding = |sha: &str| -> Result<Vec<&Round>, EntryError> {
        let mut out = Vec::new();
        for r in &rounds {
            if env.contains(sha, &r.head)? && !env.contains(sha, &r.base)? {
                out.push(r);
            }
        }
        Ok(out)
    };
    let covering = holding(&fix)?;
    if covering.is_empty() {
        return Err(not_covered());
    }
    // Every declared fix commit, rebuilt from the history for a
    // finding recorded before they were kept.
    let mut fix_commits = fix_record(tx, e)?.0;
    if fix_commits.is_empty() {
        fix_commits.push(fix.clone());
    }
    // The fix's evidence first: each commit's paths, or, with a verifier's
    // watch scope, the paths it declared. A fix is judged present per commit
    // against its own evidence, and re-verify watches the union.
    let mut fix_paths = BTreeSet::new();
    let mut changes = Vec::new();
    for commit in &fix_commits {
        let (paths, parent) = env.commit_paths(commit)?;
        let declared = declared_paths(e, commit);
        let own = if confirm.is_empty() || declared.is_empty() {
            paths.clone()
        } else {
            declared
        };
        fix_paths.extend(own.iter().cloned());
        changes.push(CommitChange {
            commit: commit.clone(),
            paths,
            own,
            parent,
        });
    }
    let mut watch_paths = BTreeSet::new();
    if !confirm.is_empty() {
        let refused = |path: &String, commit: Option<String>| EntryError::ScopeRefused {
            entry: e.path(),
            field: "confirm_fix_paths",
            path: path.clone(),
            commit,
        };
        if let Some(path) = fix_paths.difference(confirm).next() {
            return Err(refused(path, None));
        }
        // A path the reviewer adds is a blob, symlink or submodule the
        // verified head holds, never missing or a directory, so a
        // misspelt or tree path never watches nothing.
        for path in confirm.difference(&fix_paths) {
            if !env
                .tree_entry(at, path)?
                .as_deref()
                .is_some_and(watchable_tree_entry)
            {
                return Err(refused(path, Some(at.to_string())));
            }
            watch_paths.insert(path.clone());
        }
    }
    if let Some(commit) = fix_absent(e, env, &changes, at)? {
        return Err(EntryError::FixAbsent {
            entry: e.path(),
            commit,
            at: at.to_string(),
        });
    }
    // The verify's walk: the lowest-numbered round holding V that
    // has an anchored walk (else the lowest such covering the fix),
    // then its longest walk. Without one, verify is refused.
    let at_rounds = holding(at)?;
    let mut chosen = None;
    for r in at_rounds.iter().chain(covering.iter()) {
        if walk_base(&rounds, r)?.is_some() {
            chosen = Some(r.id.clone());
            break;
        }
    }
    // Only when no stored start gives one: the same rounds with gate-time
    // starts ([`rounds_now`]), so a stacked round whose base has since landed
    // under another task's clean round can carry a reviewer's verify. Every
    // check above still applies.
    if chosen.is_none() {
        let (now, witnesses) = rounds_now(tx, &load_all(tx, &e.node.uuid)?, false, env)?;
        if !witnesses.is_empty() {
            for r in at_rounds.iter().chain(covering.iter()) {
                // An optional search: past the walk bound it finds
                // nothing, and the refusal stands.
                if let Some(r) = now.iter().find(|n| n.id == r.id)
                    && matches!(walk_base(&now, r), Ok(Some(_)))
                {
                    chosen = Some(r.id.clone());
                    break;
                }
            }
        }
    }
    let Some(round) = chosen else {
        return Err(not_covered());
    };
    // Re-verify fires on the task's own later commits that touch the
    // evidence (`fix_paths`) or a path only the verifier's scope adds
    // (`watch_paths`, present whenever a scope was confirmed).
    let mut verified = json!({
        "sha": at, "by": verifier, "at": c.now_ms, "review": round,
        "fix_commits": fix_commits, "fix_paths": fix_paths,
    });
    if !confirm.is_empty() {
        verified["watch_paths"] = json!(watch_paths);
        mark_narrowed(tx)?;
    }
    e.data.insert("verified".into(), verified);
    let step = Step {
        at_sha: Some(at.to_string()),
        ..plain(op_name, None)
    };
    transition(tx, e, "verified", step, c)
}

/// Whether a `git ls-tree` entry (`<mode> <type> <oid>\t<path>`) names a
/// leaf entry (`diff-tree -r` reports): a blob (`100644`/`100755`),
/// symlink (`120000`), or submodule/gitlink (`160000 commit`), never a
/// directory (`040000 tree`).
fn watchable_tree_entry(entry: &str) -> bool {
    let Some((meta, _)) = entry.split_once('\t') else {
        return false;
    };
    let mut parts = meta.split(' ');
    let (Some(mode), Some(kind)) = (parts.next(), parts.next()) else {
        return false;
    };
    matches!(
        (mode, kind),
        ("100644" | "100755" | "120000", "blob") | ("160000", "commit")
    )
}

struct CommitChange {
    commit: String,
    paths: BTreeSet<String>,
    own: BTreeSet<String>,
    parent: Option<String>,
}

/// The first fix commit `at` undoes, judged per commit against its own first
/// parent and its own evidence (its declared paths, or all its changed paths
/// when it declared none or no scope was confirmed; `entry.fix_absent`). A
/// commit whose paths are empty is never judged undone; one whose changes its
/// own evidence leaves out entirely is refused, as the scope no longer
/// describes it.
fn fix_absent(
    e: &Entry,
    env: &dyn Env,
    changes: &[CommitChange],
    at: &str,
) -> Result<Option<String>, EntryError> {
    for c in changes {
        if c.paths.is_empty() {
            continue;
        }
        let judged: Vec<&String> = c.paths.intersection(&c.own).collect();
        if judged.is_empty() {
            return Err(EntryError::ScopeRefused {
                entry: e.path(),
                field: "fix_paths",
                path: String::new(),
                commit: Some(c.commit.clone()),
            });
        }
        let mut undone = true;
        for path in judged {
            let before = match &c.parent {
                Some(p) => env.tree_entry(p, path)?,
                None => None,
            };
            if env.tree_entry(at, path)? != before {
                undone = false;
                break;
            }
        }
        if undone {
            return Ok(Some(c.commit.clone()));
        }
    }
    Ok(None)
}
