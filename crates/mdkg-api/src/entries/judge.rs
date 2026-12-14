//! The gate judged for a node, the head `done` judges it at, and the
//! residuals and review-round nodes recorded against it.

use mdkg_coord_sqlite::entries::{self, Change, Class, EntryError, Env, op::Op, rounds::Starts};
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_format::Code;
use mdkg_graph::{GraphError, IndexNode};
use serde_json::{Map, Value, json};

use super::env::{Inputs, RepoEnv};
use crate::entries::entry_failure;
use crate::entries::gate::{gate_failed, refused, requirement_keys};
use crate::entries::ledger::{check_secrets, node_link};
use crate::git_env::{HISTORY_LIMIT, git_error};
use crate::leases::repo::Repo;

/// The gate's conditions 1 to 4 for `node` at `at`. Condition 5, design edits
/// checked by content, comes with P4's requirement parser.
pub fn gate_of(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    at: Option<&str>,
) -> Result<(String, entries::gate::Gate), GraphError> {
    gate_from(repo, inputs, node, at, Starts::AtGate)
}

/// [`gate_of`] with the walks taking `starts`. Where `done` and
/// `entry gate --at` judge is chosen from [`Starts::Stored`]'s gate, the gate
/// as it was before gate-time starts, so a gate-time start changes the
/// verdict at a target and never the target.
fn gate_from(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    at: Option<&str>,
    starts: Starts,
) -> Result<(String, entries::gate::Gate), GraphError> {
    gate_in(repo, inputs, node, at, starts, Reads::Open)
}

/// Where the gate's ledger reads go: the store [`Inputs`] opens, under
/// the graph's read lock, or one the caller holds read-only, through a
/// preview env that takes no lock, so the read writes nothing.
#[derive(Clone, Copy)]
enum Reads<'s> {
    Open,
    Held(&'s mdkg_coord_sqlite::Store),
}

/// [`gate_from`], its ledger read through `reads`.
fn gate_in(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    at: Option<&str>,
    starts: Starts,
    reads: Reads<'_>,
) -> Result<(String, entries::gate::Gate), GraphError> {
    let link = node_link(node)?;
    let opened;
    let (store, mut env) = match reads {
        Reads::Open => {
            opened = (inputs.open_store)()?;
            (&opened, RepoEnv::new(repo, inputs)?)
        }
        Reads::Held(store) => (store, RepoEnv::preview(repo, inputs)?),
    };
    env.store = Some(store);
    // `--at` names a SHA, checked like every other (never a fallback to
    // HEAD on a typo or an unfetched commit); without it, this checkout's
    // HEAD.
    let at = match at {
        Some(sha) => env.commit(sha),
        None => mdkg_git::commit_of(&repo.top, "HEAD").map_err(git_error),
    }
    .map_err(entry_failure)?;
    let mut gate = store
        .entry_gate_from(&link.uuid, &requirement_keys(&node.body), &at, &env, starts)
        .map_err(entry_failure)?;
    // A round may predate a node retype. Its final-round id is scoped to
    // the current node in the reply; the UUID is what joins the two.
    for round in &mut gate.rounds {
        if round.node.uuid == link.uuid {
            round.node.id.clone_from(&link.id);
        }
    }
    Ok((at, gate))
}

/// Scalar landing check for `node` at `at` (default this checkout's HEAD).
/// The batch reader's results are checked against this single ledger query.
pub fn landing_residue(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    at: Option<&str>,
) -> Result<(String, Option<entries::landing::LandingResidue>), GraphError> {
    let link = node_link(node)?;
    let store = (inputs.open_store)()?;
    let mut env = RepoEnv::new(repo, inputs)?;
    env.store = Some(&store);
    let at = match at {
        Some(sha) => env.commit(sha),
        None => mdkg_git::commit_of(&repo.top, "HEAD").map_err(git_error),
    }
    .map_err(entry_failure)?;
    let found = store
        .entry_landing(&link.uuid, &at, &env)
        .map_err(entry_failure)?;
    Ok((at, found))
}

/// The commit `done` judges the gate at: the merge that brought the
/// task's head into HEAD's history, so later commits of other tasks on
/// the same files don't count against it while that merge's own
/// resolution still does. The
/// head is `--at`'s commit, which HEAD must already hold and which must
/// hold the final round's head the gate at HEAD finds, checked like every
/// other SHA and never a fallback to HEAD on a typo. Without `--at`, a
/// gate that passes at HEAD keeps HEAD, and
/// otherwise the head is the final round's, as the gate at HEAD finds it
/// (a squash or rebase merge holds none, so HEAD stays as before).
///
/// The merges are those in HEAD's history whose first parent lacks the head
/// while another parent holds it, oldest first: a lane merged into an
/// integration branch that main then merged gives both. The first where the
/// gate passes is taken; with `--residual`, else the first whose failures it
/// may all accept; else the oldest. A head `--at` names that no merge brought
/// in (one on HEAD's own first-parent line, such as the landing merge or a
/// later main commit) is judged itself, with a residual's authority; one the
/// gate found keeps HEAD, judged from its walk's main base, and its refusal
/// says the head has no landing (`linear_landing`) when no such walk bounds
/// it. None judges HEAD: nothing to find, HEAD itself, or a node without a
/// ledger.
pub fn judged_head(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    at: Option<&str>,
    residual: Option<&str>,
) -> Result<Judged, GraphError> {
    judge(repo, inputs, node, at, residual).map(|(head, straight, itself)| Judged {
        head,
        straight,
        itself,
    })
}

/// What [`judged_head`] found.
#[derive(Debug, Default)]
pub struct Judged {
    /// The commit the gate is judged at; none judges HEAD.
    pub head: Option<String>,
    /// The final round's head the gate found when no merge brought it into
    /// HEAD, and whether main holds it (a fast-forward): HEAD is judged, from
    /// the walk's main base when one bounds it, and a refusal says the head
    /// has no landing when none does (`linear_landing`), or, before main
    /// holds it, that the commits after it need a review.
    pub straight: Option<(String, bool)>,
    /// `--at` named a head no merge brought in, one on HEAD's own
    /// first-parent line: main holds it (checked here), and judging there
    /// takes a residual's authority, which `done` checks.
    pub itself: bool,
}

type Found = (Option<String>, Option<(String, bool)>, bool);

/// Whether the anchoring main ref, or its upstream, holds `head`: false
/// with no main ref.
fn main_holds(repo: &Repo, inputs: &Inputs<'_>, head: &str) -> Result<bool, GraphError> {
    let env = RepoEnv::git_only(repo, inputs)?;
    let Some(tips) = env.main_tips().map_err(entry_failure)? else {
        return Ok(false);
    };
    for tip in &tips {
        if env.contains(head, tip).map_err(entry_failure)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `done --at` a head judged itself ([`Judged::itself`]) takes the
/// authority `--residual` takes: refused, with nothing written, for anyone
/// else.
pub fn require_head_authority(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    actor: &str,
) -> Result<(), GraphError> {
    if may_choose_head(repo, inputs, node, actor)? {
        return Ok(());
    }
    let class = if crate::actor::is_person(actor) {
        Class::Person
    } else {
        Class::Other
    };
    Err(entry_failure(EntryError::NotAllowed {
        class,
        op: "done --at a head no merge brought in".into(),
    })
    .with_hint(
        "the commits after the final review round on a straight line may be the lane's own: \
         a coordinator or a person outside a turn runs `done --at` here; a worker gets them \
         reviewed",
    ))
}

/// Whether `actor` may judge `node` at a head of its own choosing, as
/// `--residual` may record (a coordinator on the node, or a person outside
/// a turn).
fn may_choose_head(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    actor: &str,
) -> Result<bool, GraphError> {
    let Ok(link) = NodeLink::of(&node.id) else {
        return Ok(false);
    };
    let class = if crate::actor::is_person(actor) {
        Class::Person
    } else {
        Class::Other
    };
    let held = (inputs.open_store)()?;
    let mut env = RepoEnv::new(repo, inputs)?;
    env.store = Some(&held);
    (inputs.open_store)()?
        .may_record_residual(actor, class, &link, &env, inputs.now)
        .map_err(entry_failure)
}

fn judge(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    at: Option<&str>,
    residual: Option<&str>,
) -> Result<Found, GraphError> {
    // Without `--at`, nothing is judged elsewhere for a node without a
    // ledger, or a HEAD that can't be read (a branch with no commits yet),
    // whose `done` goes on to say why as before.
    let unledgered = NodeLink::of(&node.id).is_err();
    if at.is_none() && unledgered {
        return Ok((None, None, false));
    }
    let top = match mdkg_git::commit_of(&repo.top, "HEAD") {
        Ok(top) => top,
        Err(_) if at.is_none() => return Ok((None, None, false)),
        Err(e) => return Err(entry_failure(git_error(e))),
    };
    let env = RepoEnv::git_only(repo, inputs)?;
    let head = match at {
        Some(sha) => {
            let head = env.commit(sha).map_err(entry_failure)?;
            if head == top {
                return Ok((None, None, false));
            }
            if !env.contains(&head, &top).map_err(entry_failure)? {
                return Err(GraphError::conflict(
                    Code::EntryHeadUnmerged,
                    format!(
                        "{} isn't in the history of this checkout's HEAD {}",
                        &head[..head.len().min(12)],
                        &top[..top.len().min(12)]
                    ),
                )
                .with_hint(
                    "merge or pull the main that holds the task's head, then run `done --at` \
                     again; a squash or rebase merge holds no reviewed head, so run `done` \
                     without --at",
                ));
            }
            // The named commit must hold the final round's head the gate at
            // HEAD finds: an earlier one, such as the review's base, would
            // see no round and skip the reviewed-content walk.
            if !unledgered
                && let Some((_, f)) = stored_gate(repo, inputs, node, None, Reads::Open)?.range
                && !env.contains(&f, &head).map_err(entry_failure)?
            {
                return Err(GraphError::conflict(
                    Code::EntryHeadUnmerged,
                    format!(
                        "{} doesn't hold the final review round's head {}",
                        &head[..head.len().min(12)],
                        &f[..f.len().min(12)]
                    ),
                )
                .with_hint(
                    "name the reviewed head or the merge that brought it in, or run `done` \
                     without --at",
                ));
            }
            head
        }
        None => {
            // The stored-starts gate alone, so a gate-time start never moves
            // the judgment on or off HEAD: it changes the verdict at a
            // target, never the target.
            let gate = stored_gate(repo, inputs, node, None, Reads::Open)?;
            match gate.range {
                Some((_, f)) if !gate.ok() && f != top => f,
                _ => return Ok((None, None, false)),
            }
        }
    };
    if unledgered {
        return Ok((Some(head), None, false));
    }
    let merges = merges_bringing(&env, &head, &top).map_err(entry_failure)?;
    if merges.is_empty() {
        // No merge brought it in. Named by `--at`, the head is judged
        // itself, and main must hold it: on a lane's branch before its
        // merge, the commits after it are the lane's. Found by the gate,
        // it's only the final round's head: HEAD is judged, as before,
        // and a refusal says the head has no landing.
        return match at {
            Some(_) if !main_holds(repo, inputs, &head)? => Err(GraphError::conflict(
                Code::EntryHeadUnmerged,
                format!(
                    "main doesn't hold {}, and no merge brought it into HEAD",
                    &head[..head.len().min(12)]
                ),
            )
            .with_hint(
                "the commits after the final review round need a review, and the reviewed head \
                 lands with a merge (`--no-ff`)",
            )),
            Some(_) => Ok((Some(head), None, true)),
            None => {
                let forwarded = main_holds(repo, inputs, &head)?;
                Ok((None, Some((head, forwarded)), false))
            }
        };
    }
    Ok((
        Some(pick_merge(
            repo,
            inputs,
            node,
            &merges,
            residual,
            Reads::Open,
        )?),
        None,
        false,
    ))
}

/// The gate at `at` (default HEAD) from stored starts alone
/// ([`Starts::Stored`]), which chooses where to judge.
fn stored_gate(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    at: Option<&str>,
    reads: Reads<'_>,
) -> Result<entries::gate::Gate, GraphError> {
    Ok(gate_in(repo, inputs, node, at, Starts::Stored, reads)?.1)
}

/// Which of `merges` (each brought the task's head in, oldest first; at
/// least one) the gate is judged at: the first where it passes; with
/// `residual`, else the first whose failures that residual may all
/// accept, so an earlier merge that dropped reviewed content doesn't
/// hide a later one that needs only the residual; else the oldest.
fn pick_merge(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    merges: &[String],
    residual: Option<&str>,
    reads: Reads<'_>,
) -> Result<String, GraphError> {
    if merges.len() > 1 {
        let mut accepting = None;
        for m in merges {
            // A gate-time start that passes an earlier merge never moves
            // the judgment off the merge the stored verdict picks.
            let gate = stored_gate(repo, inputs, node, Some(m), reads)?;
            if gate.ok() {
                return Ok(m.clone());
            }
            if accepting.is_none() && residual.is_some() && refused(&gate.failures).is_empty() {
                accepting = Some(m.clone());
            }
        }
        if let Some(m) = accepting {
            return Ok(m);
        }
    }
    Ok(merges[0].clone())
}

/// Scalar selection of a historical gate's merge. This shares `pick_merge`
/// with `done --at` ([`judged_head`], without a residual). The batch reader
/// selects the merge independently. `None` judges `head` itself: it is HEAD,
/// isn't in HEAD's history (a reviewer's checkout of the lane), doesn't
/// hold the final review round's head the gate at HEAD finds (`done
/// --at` refuses such a commit; main, named from a lane that merged it
/// in), no merge brought it in, or the node has no ledger.
pub fn gate_judged(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    head: &str,
) -> Result<Option<String>, GraphError> {
    if NodeLink::of(&node.id).is_err() {
        return Ok(None);
    }
    let Ok(top) = mdkg_git::commit_of(&repo.top, "HEAD") else {
        return Ok(None);
    };
    judged_at(repo, inputs, node, head, &top, Reads::Open)
}

/// [`gate_judged`] with `top` (a full commit id) in place of HEAD, the
/// ledger read through `reads`.
fn judged_at(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    head: &str,
    top: &str,
    reads: Reads<'_>,
) -> Result<Option<String>, GraphError> {
    if NodeLink::of(&node.id).is_err() {
        return Ok(None);
    }
    let env = RepoEnv::git_only(repo, inputs)?;
    let head = env.commit(head).map_err(entry_failure)?;
    if head == top || !env.contains(&head, top).map_err(entry_failure)? {
        return Ok(None);
    }
    if let Some((_, f)) = stored_gate(repo, inputs, node, Some(top), reads)?.range
        && !env.contains(&f, &head).map_err(entry_failure)?
    {
        return Ok(None);
    }
    let merges = merges_bringing(&env, &head, top).map_err(entry_failure)?;
    if merges.is_empty() {
        return Ok(None);
    }
    pick_merge(repo, inputs, node, &merges, None, reads).map(Some)
}

/// `validate --ready` checks the gate at the merge that brought `head`
/// into the pinned main commit `tip`, or at `head` itself. It uses the
/// scalar merge selection with a held read-only store and a preview
/// environment, so the verdict writes nothing.
pub fn landed_gate_passes(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    head: &str,
    tip: &str,
    store: &mdkg_coord_sqlite::Store,
) -> Result<bool, GraphError> {
    let reads = Reads::Held(store);
    let at = judged_at(repo, inputs, node, head, tip, reads)?;
    let at = at.as_deref().unwrap_or(head);
    let (_, gate) = gate_in(repo, inputs, node, Some(at), Starts::AtGate, reads)?;
    Ok(gate.ok())
}

/// The merges that brought `head` into `top`, oldest first: the commit
/// on `top`'s first-parent line where `head` enters it
/// ([`RepoEnv::entry_point`]) when that's a merge, then the same on the
/// line of its parent that holds `head`, and so on down to `head`. A
/// lane merged into an integration branch that main then merged gives
/// both. Another branch's merge of a main that already held `head` (a
/// lane catching up) brought it in for that branch only, so it isn't
/// one. Each step reads one first-parent line, bounded like the walk.
pub(super) fn merges_bringing(
    env: &RepoEnv<'_>,
    head: &str,
    top: &str,
) -> Result<Vec<String>, EntryError> {
    let head = head.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut x = top.to_string();
    while let Some(row) = env.git.entry_point(&head, &x)? {
        if row[0] == head || row.len() < 3 || out.len() >= HISTORY_LIMIT {
            break;
        }
        let mut next = None;
        for p in &row[2..] {
            if env.contains(&head, p)? {
                next = Some(p.clone());
                break;
            }
        }
        out.push(row[0].clone());
        match next {
            Some(p) => x = p,
            None => break,
        }
    }
    out.reverse();
    Ok(out)
}

/// The fixes `done` records before it judges `node` at `head` (HEAD
/// when none): the `Fixes:` trailers its commits carry since the node's
/// latest review round's base, recorded by `actor`, so a fix
/// made after the last round is fixed, not open, at the gate. Reads
/// commits only.
pub fn record_done_fixes(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    head: Option<&str>,
    actor: &str,
    store: &mut mdkg_coord_sqlite::Store,
) -> Result<(), GraphError> {
    let Ok(link) = NodeLink::of(&node.id) else {
        return Ok(());
    };
    let at = match head {
        Some(h) => h.to_string(),
        None => mdkg_git::commit_of(&repo.top, "HEAD")
            .map_err(git_error)
            .map_err(entry_failure)?,
    };
    let env = RepoEnv::git_only(repo, inputs)?;
    store
        .entry_record_trailer_fixes(&link, &at, actor, inputs.now, &env)
        .map_err(entry_failure)?;
    Ok(())
}

/// `done --residual "<reason>"`: a residual for every failure of the gate at
/// HEAD that a residual may record, in one store transaction, all or none,
/// before the pre-check. A residual is true whether or not `done` finishes.
/// Refused whole, with nothing recorded, when a failure can't take one
/// (condition 2's out-of-range verified findings: `entry.gate_failed`, saying
/// how to fix them), or when the actor may not record residuals
/// (`entry.not_allowed`: only a person or a coordinator). Returns the entries
/// it recorded residuals on; none for a node without a ledger, or one whose
/// gate passes. The gate is read before the residuals' transaction, so a fix
/// or verify landing between them can leave a residual that's no longer
/// needed: each op is still judged by the store in its transaction, and
/// `done`'s settle evaluates the gate again (a stated residual).
pub fn record_residuals(
    repo: &Repo,
    inputs: &Inputs<'_>,
    node: &IndexNode,
    actor: &str,
    reason: &str,
    head: Option<&str>,
) -> Result<Vec<String>, GraphError> {
    // A person's `done --residual` never runs inside a turn, even where the
    // gate passes and nothing would be recorded: person-class operations are
    // refused there. Any spelling of `human:`: main.rs admits only the
    // lowercase one, and this never lets another past the turn rule.
    let human = crate::actor::has_person_prefix(actor);
    if human
        && RepoEnv::new(repo, inputs)?
            .in_turn(actor)
            .map_err(entry_failure)?
    {
        return Err(entry_failure(EntryError::NotAllowed {
            class: Class::Person,
            op: "done --residual".into(),
        }));
    }
    let Ok(link) = NodeLink::of(&node.id) else {
        return Ok(Vec::new());
    };
    let mut text = Map::new();
    text.insert("text".into(), reason.into());
    check_secrets(&text)?;
    let (at, gate) = gate_of(repo, inputs, node, head)?;
    if gate.ok() {
        return Ok(Vec::new());
    }
    // A content failure on paths the walk's own commits touched takes no
    // residual, whatever its reason says: only a round covers them (the
    // reason-text path was removed on 2026-11-14).
    let never = refused(&gate.failures);
    if !never.is_empty() {
        let only = entries::gate::Gate {
            failures: never,
            ..gate.clone()
        };
        return Err(gate_failed(&link, &only, None).with_hint(
            "--residual can't accept these: review the range that holds each change (or fetch \
             the main that has it), then run `done` again",
        ));
    }
    let mut items: Vec<&str> = Vec::new();
    // A content failure the gate lets a residual accept names paths no
    // first-parent commit of its walk touched: a walk residual for them,
    // by the walk's base and final SHA, never a residual on its
    // finding.
    let mut walks: Vec<(String, Vec<String>)> = Vec::new();
    for f in &gate.failures {
        if f.reason == "not_covered" {
            let end = |k: &str| f.data.get(k).and_then(Value::as_str);
            let (Some(base), Some(last)) = (end("base"), end("final")) else {
                continue;
            };
            let range = format!("{base}..{last}");
            let paths = f
                .data
                .get("paths")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string);
            let i = match walks.iter().position(|(r, _)| *r == range) {
                Some(i) => i,
                None => {
                    walks.push((range, Vec::new()));
                    walks.len() - 1
                }
            };
            for p in paths {
                if !walks[i].1.contains(&p) {
                    walks[i].1.push(p);
                }
            }
            continue;
        }
        for i in &f.items {
            if !items.contains(&i.as_str()) {
                items.push(i);
            }
        }
    }
    // Failures that name no entry give a residual nothing to accept: refused
    // here, saying so, rather than by the pre-check.
    if items.is_empty() && walks.is_empty() {
        return Err(gate_failed(&link, &gate, None).with_hint(
            "--residual found nothing it may accept: these failures name no entry; fix them, \
             then run `done` again",
        ));
    }
    let ops = items
        .iter()
        .map(|id| {
            let mut obj = Map::new();
            obj.insert("op".into(), "residual".into());
            obj.insert("entry".into(), (*id).into());
            obj.insert("text".into(), reason.into());
            obj.insert("at".into(), at.clone().into());
            Op::from_object(&obj)
        })
        .chain(walks.iter().map(|(range, paths)| {
            let mut obj = Map::new();
            obj.insert("op".into(), "residual".into());
            obj.insert("range".into(), range.clone().into());
            obj.insert("paths".into(), json!(paths));
            obj.insert("text".into(), reason.into());
            Op::from_object(&obj)
        }))
        .collect::<Result<Vec<_>, _>>()
        .map_err(entry_failure)?;
    // The store classes the actor inside the transaction, as for any op.
    let class = if crate::actor::is_person(actor) {
        Class::Person
    } else {
        Class::Other
    };
    let now = inputs.now;
    let changes: Vec<Change<'_>> = ops
        .iter()
        .map(|op| Change {
            op,
            actor,
            class,
            node: Some(&link),
            message: None,
            turn: None,
            now_ms: now,
        })
        .collect();
    let mut store = (inputs.open_store)()?;
    let held = (inputs.open_store)()?;
    let mut env = RepoEnv::new(repo, inputs)?;
    env.store = Some(&held);
    env.prepare_terms(&link)?;
    let applied = store
        .entry_apply_all(&changes, &env)
        .map_err(entry_failure)?;
    // Each walk residual's issue, after the entries' ops.
    let issues = applied
        .iter()
        .skip(items.len())
        .filter_map(|a| a.changed.last())
        .map(|ch| format!("{}#{}", link.id, ch.id));
    Ok(items
        .iter()
        .map(|i| format!("{}#{i}", link.id))
        .chain(issues)
        .collect())
}

/// The nodes a `msg send --node` names, each resolved like `show`'s handle
/// against this checkout's index and kept by its UUID, once each, in the
/// order given. A handle that doesn't resolve, or a node without a UUID (a
/// format 0.6 graph's), is `node.not_found`.
pub fn send_nodes(
    repo: &Repo,
    handles: &[String],
) -> Result<(Vec<NodeLink>, Vec<mdkg_format::Diagnostic>), GraphError> {
    let mut out: Vec<NodeLink> = Vec::new();
    let mut notes = Vec::new();
    for handle in handles {
        let (node, noted) = super::env::resolve_node(repo, handle)?;
        notes.extend(noted);
        let link = node_link(&node)?;
        if !out.iter().any(|n| n.uuid == link.uuid) {
            out.push(link);
        }
    }
    Ok((out, notes))
}
