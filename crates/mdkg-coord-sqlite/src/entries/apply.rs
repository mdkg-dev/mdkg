//! Applying one op: the dispatch from an [`Op`](super::op::Op) to the change it makes.

use super::fixes::{
    declare_paths, fix_record, fix_with, fixed_at, repeated_fix, repoint, resolve_fix_commits,
    stale_reopen_fix, verify_at,
};
use super::gate::unconfirmed;
use super::op::{Action, Fields};
use super::opening::{
    evidence, findings_since, open, ref_paths, second_finding, supersede, superseded_ids,
};
use super::reqs::{
    check_req_graph, check_review_terms, req_change, req_change_as, residual, residual_walk,
    unmet_verdict_head,
};
use super::rounds::{
    check_delegation, check_reopen_scope, complete_round, keep_delegation, node_rounds,
    repeated_ruling, rounds_in, with_delegation,
};
use super::rows::{
    Step, bad_transition, load, load_all, op_node, plain, stamp, transition, update,
};
use super::rules::{
    Rule, check_allowed, check_text, class_on, find, node_of, reviewed_here, target,
};
use super::withdraw::{repair_withdraw, withdrawn_error};
use super::{
    Applied, Change, Class, Entry, EntryError, Env, Kind, New, Override, ReqState, Verdict,
};
use crate::ledger::NodeLink;
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

/// Whether a round with `base` opened now on `node` is anchored, and how this function classifies its anchor:
/// - `main` when the main ref resolves and holds the base (its tip or its
///   upstream's, or an ancestor of one);
/// - else `first` when the main ref doesn't resolve, or always for a round
///   on a graph range (`graph`: a design node's text, whose base main never
///   holds), and the base is the node's work base: the base its first
///   round recorded when it opened. That anchor is never lost: a first
///   round whose request expired or that never closed keeps it, a
///   replacement round from the same base takes it too, and no later
///   round re-anchors at another base. The requester picks that first
///   base: a residual inside one trust domain (Security / privacy).
pub(crate) fn anchored_in(
    tx: &Connection,
    env: &dyn Env,
    node: &NodeLink,
    base: &str,
    graph: bool,
) -> Result<Option<&'static str>, EntryError> {
    // A graph range never anchors on main, even when a full-shape graph
    // shares history with it: the graph-range rule is checked first.
    if !graph && let Some(tips) = env.main_tips()? {
        for tip in &tips {
            if env.contains(base, tip)? {
                return Ok(Some("main"));
            }
        }
        return Ok(None);
    }
    // A withdrawn first round keeps the node's work base: a later
    // request can't substitute another.
    let first = load_all(tx, &node.uuid)?
        .into_iter()
        .filter(|e| e.kind == Kind::Review && !e.data.contains_key("abandoned"))
        .filter_map(|e| Some((e.id[1..].parse().unwrap_or(u64::MAX), e.range()?.0)))
        .min_by_key(|(number, _)| *number)
        .map(|(_, base)| base);
    Ok(match first {
        None => Some("first"),
        Some(first) if first == base => Some("first"),
        Some(_) => None,
    })
}

/// Read-only preflight for [`Action::Fix`]: `Ok(Some(..))` for an idempotent
/// no-op, `Ok(None)` when valid and needing a writable transaction.
pub(crate) fn preflight_fix_in(
    tx: &Connection,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Option<Applied>, EntryError> {
    let a = apply_judged(tx, c, env, false)?;
    Ok(a.existing.is_some().then_some(a))
}

/// Applies one op inside the caller's transaction or savepoint (the mail
/// transaction, for a reply's import), checking authorization and transition rules first. A refused op has
/// written nothing when it returns.
pub(crate) fn apply_in(
    tx: &Connection,
    c: &Change<'_>,
    env: &dyn Env,
) -> Result<Applied, EntryError> {
    env.head_checked(c.op.action.checks_head());
    let applied = apply_judged(tx, c, env, true);
    env.head_checked(false);
    applied
}

/// [`apply_in`], with `env` reading where `c`'s op reads its node.
fn apply_judged(
    tx: &Connection,
    c: &Change<'_>,
    env: &dyn Env,
    write: bool,
) -> Result<Applied, EntryError> {
    let on = op_node(c, env).ok();
    let class = class_on(tx, c, env, on.as_ref())?;
    let c = &Change { class, ..*c };
    match (apply_classed_in(tx, c, env, write), on.as_ref()) {
        (Err(EntryError::NotAllowed { class, op }), Some(node)) => Err(
            EntryError::not_allowed_on_node(tx, class, op, node, env, c.now_ms)?,
        ),
        (result, _) => result,
    }
}

fn apply_classed_in(
    tx: &Connection,
    c: &Change<'_>,
    env: &dyn Env,
    write: bool,
) -> Result<Applied, EntryError> {
    let name = c.op.action.name();
    // A person's ruling the coordinator records (`for`): judged as the
    // person's own op once the recorder is allowed to record it.
    let as_person;
    let c = match &c.op.delegation {
        Some(_) => {
            check_delegation(c, env, name)?;
            as_person = Change {
                class: Class::Person,
                ..*c
            };
            &as_person
        }
        None => c,
    };
    // Person ops are refused inside a turn: a turn's
    // agent can't act as a person through the CLI or MCP.
    if c.class == Class::Person && c.turn.is_none() && env.in_turn(c.actor)? {
        return Err(EntryError::NotAllowed {
            class: c.class,
            op: name.to_string(),
        });
    }
    let mut changed = Vec::new();
    let mut unverified = Vec::new();
    if !write && !matches!(c.op.action, Action::Fix { .. }) {
        return Ok(Applied {
            changed,
            existing: None,
            unverified,
        });
    }
    match &c.op.action {
        Action::Add { kind, new } => return add(tx, c, env, *kind, new, name),
        Action::ReviewFinding(new) => {
            // Only on a node an open (not closed) review round names the
            // actor itself on, not a role it holds: a reviewer opens
            // findings only on what it was asked to review. The add is
            // otherwise `add`'s, judged in the same transaction.
            let node = target(c, env)?;
            let assigned = load_all(tx, &node.uuid)?.iter().any(|e| {
                e.kind == Kind::Review
                    && e.state != "closed"
                    && e.reviewers().iter().any(|r| r == c.actor)
            });
            if !assigned {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: "review.finding (no open review round on this node names you)".into(),
                });
            }
            return add(tx, c, env, Kind::Finding, new, name);
        }
        Action::Propose(new) => {
            check_allowed(c.class, Rule::Decide, name)?;
            let node = target(c, env)?;
            let refs = ref_paths(tx, &new.refs, c, env)?;
            let old = superseded_ids(tx, &node, &new.supersedes, c, env)?;
            let extra = evidence(&new.evidence, env)?;
            let (mut e, ch) = open(tx, &node, Kind::Decision, "proposed", new, refs, extra, c)?;
            if !old.is_empty() {
                // Kept for its acceptance, and in the snapshot's next record.
                e.data.insert("supersedes".into(), json!(old));
                update(tx, &e)?;
            }
            changed.push(ch);
        }
        Action::Decide { entry: None, new } => {
            let new = new
                .as_ref()
                .ok_or_else(|| EntryError::BadOp("title".into()))?;
            // A validated delegated ruling already has the person class.
            if new.r#override == Some(Override::RoundCap) && c.class != Class::Person {
                return Err(EntryError::RoundCapNeedsPerson);
            }
            check_allowed(c.class, Rule::Decide, name)?;
            let node = target(c, env)?;
            let typed = new.r#override.map(Override::as_str);
            // The same ruling, typed or by title: one entry.
            if let Some(e) = repeated_ruling(tx, &node, Kind::Decision, &new.title, |_| true, c)? {
                return Ok(Applied {
                    changed,
                    existing: Some(e.path()),
                    unverified: Vec::new(),
                });
            }
            let refs = ref_paths(tx, &new.refs, c, env)?;
            let old = superseded_ids(tx, &node, &new.supersedes, c, env)?;
            let mut extra = with_delegation(evidence(&new.evidence, env)?, c);
            if let Some(typed) = typed {
                extra.insert("override".into(), typed.into());
            }
            let (e, ch) = open(tx, &node, Kind::Decision, "accepted", new, refs, extra, c)?;
            changed.push(ch);
            supersede(tx, &node, &old, &e.id, c, &mut changed)?;
        }
        Action::Decide { entry: Some(r), .. } => {
            check_allowed(c.class, Rule::Decide, name)?;
            let mut e = find(tx, r, c, env)?;
            if e.kind != Kind::Decision || e.state != "proposed" {
                return Err(bad_transition(&e, name));
            }
            let old = e.get_strs("supersedes");
            let node = e.node.clone();
            let id = e.id.clone();
            keep_delegation(&mut e, c, false);
            changed.push(transition(tx, &mut e, "accepted", plain(name, None), c)?);
            supersede(tx, &node, &old, &id, c, &mut changed)?;
        }
        Action::Fix {
            entry,
            sha,
            commits,
            supersede,
            repoint: Some(from),
            paths,
        } => {
            // A re-point names the one commit it replaces and the one
            // that replaces it, nothing else.
            if *supersede || !commits.is_empty() || !paths.is_empty() {
                return Err(EntryError::BadOp("repoint".into()));
            }
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Finding {
                return Err(bad_transition(&e, "repoint"));
            }
            check_allowed(c.class, Rule::Fix, name)?;
            if let Some(ch) = repoint(tx, &mut e, from, sha, c, env, write)? {
                changed.push(ch);
            }
        }
        Action::Fix {
            entry,
            sha,
            commits,
            supersede,
            repoint: None,
            paths,
        } => {
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Finding {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Fix, name)?;
            if e.state == "fixed" {
                let existing =
                    repeated_fix(tx, &e, c, env)?.ok_or_else(|| bad_transition(&e, name))?;
                return Ok(Applied {
                    changed,
                    existing: Some(existing),
                    unverified,
                });
            }
            if !matches!(e.state.as_str(), "open" | "reopened") {
                return Err(bad_transition(&e, name));
            }
            let (declared, fixers) = if *supersede || e.state == "reopened" {
                fix_record(tx, &e)?
            } else {
                (Vec::new(), Vec::new())
            };
            if *supersede {
                if e.state != "reopened" {
                    return Err(bad_transition(&e, "supersede"));
                }
                if !fixers.iter().any(|f| f == c.actor) {
                    return Err(EntryError::NotAllowed {
                        class: c.class,
                        op: "supersede".into(),
                    });
                }
            }
            let (sha, named) = resolve_fix_commits(env, sha, commits)?;
            if stale_reopen_fix(tx, &e, &sha, &named, &declared, c)? {
                return Err(bad_transition(
                    &e,
                    if *supersede { "supersede" } else { name },
                ));
            }
            // A supersede replaces every declaration with only those it
            // gives for its own commit.
            if *supersede && write {
                e.data.remove("fix_declared_paths");
            }
            declare_paths(tx, &mut e, &sha, paths, env, write)?;
            if !write {
            } else if *supersede {
                let mut gone = e.get_strs("superseded_commits");
                for commit in &declared {
                    if !named.contains(commit) && !gone.contains(commit) {
                        gone.push(commit.clone());
                    }
                }
                // A commit declared again is no longer superseded.
                gone.retain(|c| !named.contains(c));
                e.data.insert("superseded_commits".into(), json!(gone));
                let declared = named.clone();
                changed.push(fixed_at(
                    tx,
                    &mut e,
                    (sha, named),
                    declared,
                    fixers,
                    "supersede",
                    None,
                    c,
                )?);
            } else {
                changed.push(fix_with(tx, &mut e, sha, named, None, c)?);
            }
        }
        Action::Verify {
            entry,
            at,
            confirm_fix_paths,
        } => {
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Finding {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Verify, name)?;
            // A verified finding takes one more verify, a re-verify, recorded
            // as op `reverify`.
            let op_name = match e.state.as_str() {
                "fixed" => name,
                "verified" => "reverify",
                _ => return Err(bad_transition(&e, name)),
            };
            let at = env.commit(at)?;
            reviewed_here(c, env, || e.path(), &at)?;
            let fix = e.fix_sha().unwrap_or_default().to_string();
            changed.push(verify_at(
                tx,
                &mut e,
                &fix,
                &at,
                op_name,
                c.actor,
                confirm_fix_paths,
                c,
                env,
            )?);
        }
        Action::Attest { entry, at, commits } => {
            let mut e = find(tx, entry, c, env)?;
            if !matches!(e.kind, Kind::Finding | Kind::Req) {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Fix, name)?;
            let mut attested = stamp(c);
            if e.kind == Kind::Finding {
                // Open or reopened too: a fix a `Fixes:` trailer names is
                // recorded only when a round opens or `done` judges a
                // head, after the worker who made it attests it. Its fix
                // commits are its fixes', never named here.
                if !matches!(e.state.as_str(), "open" | "reopened" | "fixed") {
                    return Err(bad_transition(&e, name));
                }
                if !commits.is_empty() {
                    return Err(EntryError::BadOp("commits".into()));
                }
            } else {
                // Only a requirement a review left `unmet`: an
                // unverified one has had no review to answer, and a met
                // or waived one is settled. A requirement has no fix
                // record, so its fix commits are named here, at least
                // one.
                let node = node_of(entry, c, env)?;
                check_req_graph(&e, &env.node_folder(&node)?, c)?;
                let digest = env.requirement_digest(&node, &e.id)?;
                if digest.as_deref().is_none_or(str::is_empty)
                    || e.requirement_digest() != digest.as_deref()
                {
                    return Err(EntryError::StaleRequirement {
                        entry: e.path(),
                        state: e.state.clone(),
                        op: "attest",
                    });
                }
                if e.state != "unmet" {
                    return Err(bad_transition(&e, name));
                }
                if commits.is_empty() {
                    return Err(EntryError::BadOp("commits".into()));
                }
                // Only commits after the review's verdict answer it: none
                // the head it was judged unmet at already holds.
                let verdict = unmet_verdict_head(tx, &e)?;
                let mut named: Vec<String> = Vec::new();
                for commit in commits {
                    let full = env.commit(commit)?;
                    let before = match &verdict {
                        Some(at) => env.contains(&full, at)?,
                        None => true,
                    };
                    if before {
                        return Err(EntryError::FixBeforeVerdict {
                            entry: e.path(),
                            commit: full,
                            at: verdict,
                        });
                    }
                    if !named.contains(&full) {
                        named.push(full);
                    }
                }
                attested["commits"] = json!(named);
            }
            let sha = env.commit(at)?;
            attested["sha"] = sha.clone().into();
            e.data.insert("attested".into(), attested);
            let step = Step {
                at_sha: Some(sha),
                ..plain(name, None)
            };
            let to = e.state.clone();
            changed.push(transition(tx, &mut e, &to, step, c)?);
        }
        Action::AttestNew { new, at, commits } => {
            check_allowed(c.class, Rule::Fix, name)?;
            let node = target(c, env)?;
            if commits.is_empty() {
                return Err(EntryError::BadOp("commits".into()));
            }
            // A finding a review reported, so only a commit after the head
            // of the node's last closed round fixes it: an attestation
            // never reaches back over code a review read.
            let Some(round) = node_rounds(tx, &node, true)?.into_iter().last() else {
                return Err(EntryError::FixBeforeReview {
                    node: node.id.clone(),
                    commit: None,
                    round: None,
                });
            };
            let mut named: Vec<String> = Vec::new();
            for commit in commits {
                let full = env.commit(commit)?;
                if env.contains(&full, &round.head)? {
                    return Err(EntryError::FixBeforeReview {
                        node: node.id.clone(),
                        commit: Some(full),
                        round: Some((round.id, round.head)),
                    });
                }
                if !named.contains(&full) {
                    named.push(full);
                }
            }
            let sha = env.commit(at)?;
            // Opened by the attester, marked as recorded by attesting and
            // naming the round it answers: a reader tells it from a
            // reviewer's finding, and it backs no reviewer's verdict.
            let mut extra = Map::new();
            extra.insert(
                "recorded".into(),
                json!({"via": "attest", "round": round.id}),
            );
            let (mut e, ch) = open(tx, &node, Kind::Finding, "open", new, Vec::new(), extra, c)?;
            changed.push(ch);
            let first = named[0].clone();
            changed.push(fix_with(tx, &mut e, first, named, Some("attest"), c)?);
            let mut attested = stamp(c);
            attested["sha"] = sha.clone().into();
            e.data.insert("attested".into(), attested);
            let step = Step {
                at_sha: Some(sha),
                ..plain(name, None)
            };
            changed.push(transition(tx, &mut e, "fixed", step, c)?);
        }
        Action::Reopen { entry, at, text } => {
            check_text(text.as_deref())?;
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Finding {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Review, name)?;
            match e.state.as_str() {
                "fixed" => {
                    let at = env.commit(
                        at.as_deref()
                            .ok_or_else(|| EntryError::BadOp("at".into()))?,
                    )?;
                    check_reopen_scope(tx, &e, Some(&at), c, env)?;
                    let fix = e.fix_sha().unwrap_or_default().to_string();
                    if fix.is_empty() || !env.contains(&fix, &at)? {
                        return Err(EntryError::FixAfterRange {
                            entry: e.path(),
                            fix,
                            at,
                        });
                    }
                    let step = Step {
                        at_sha: Some(at),
                        ..plain(name, text.clone())
                    };
                    // A reviewer found the fix doesn't hold: whatever was
                    // attested of it no longer stands.
                    e.data.remove("attested");
                    changed.push(transition(tx, &mut e, "reopened", step, c)?);
                }
                // A verified finding whose declared fix commit isn't in
                // `at`'s history, as a branch rewrite leaves it, is reopened
                // there, with a reason, by one who never fixed it;
                // `fix --supersede` and a verify by a non-fixer then settle
                // it at `at`.
                "verified" => {
                    let at = env.commit(
                        at.as_deref()
                            .ok_or_else(|| EntryError::BadOp("at".into()))?,
                    )?;
                    check_reopen_scope(tx, &e, Some(&at), c, env)?;
                    let (declared, fixers) = fix_record(tx, &e)?;
                    // A commit no longer in the object store is in no
                    // history here.
                    let mut dropped = false;
                    for commit in &declared {
                        dropped = match env.commit(commit) {
                            Ok(full) => !env.contains(&full, &at)?,
                            Err(EntryError::UnknownCommit(_)) => true,
                            Err(other) => return Err(other),
                        };
                        if dropped {
                            break;
                        }
                    }
                    if !dropped {
                        return Err(bad_transition(&e, name));
                    }
                    if text.as_deref().is_none_or(|t| t.trim().is_empty()) {
                        return Err(EntryError::BadOp("text".into()));
                    }
                    // Only a reviewer a round at the node's latest head
                    // names (or a role reviewer whose lease it holds), never
                    // a fixer, a coordinator or a person: a verification is
                    // withdrawn only by a fresh review. Overlapping lanes
                    // open a round each at one head, so any of them names.
                    let not_allowed = || EntryError::NotAllowed {
                        class: c.class,
                        op: name.into(),
                    };
                    if c.class != Class::Reviewer || fixers.iter().any(|f| f == c.actor) {
                        return Err(not_allowed());
                    }
                    // At that round's head, the replacement head a review
                    // read, never an older round's.
                    let entries = load_all(tx, &e.node.uuid)?;
                    let rounds = rounds_in(&entries, false);
                    if rounds.last().is_none_or(|r| r.head != at) {
                        return Err(EntryError::BadOp("at".into()));
                    }
                    let named: Vec<String> = rounds
                        .iter()
                        .filter(|r| r.head == at)
                        .filter_map(|r| {
                            entries
                                .iter()
                                .find(|x| x.kind == Kind::Review && x.id == r.id)
                        })
                        .flat_map(Entry::reviewers)
                        .collect();
                    if !named
                        .iter()
                        .any(|r| r == c.actor || (r.starts_with("role:") && env.holds(c.actor, r)))
                    {
                        return Err(not_allowed());
                    }
                    let step = Step {
                        at_sha: Some(at),
                        ..plain(name, text.clone())
                    };
                    e.data.remove("verified");
                    e.data.remove("attested");
                    changed.push(transition(tx, &mut e, "reopened", step, c)?);
                }
                "disputed" => {
                    let at = at.as_deref().and_then(|sha| env.commit(sha).ok());
                    check_reopen_scope(tx, &e, at.as_deref(), c, env)?;
                    changed.push(transition(
                        tx,
                        &mut e,
                        "open",
                        plain(name, text.clone()),
                        c,
                    )?);
                }
                _ => return Err(bad_transition(&e, name)),
            }
        }
        Action::Reject { entry, text } => {
            check_text(Some(text))?;
            let mut e = find(tx, entry, c, env)?;
            match e.kind {
                Kind::Finding => {
                    check_allowed(c.class, Rule::Fix, name)?;
                    if !matches!(e.state.as_str(), "open" | "reopened") {
                        return Err(bad_transition(&e, name));
                    }
                }
                Kind::Decision => {
                    check_allowed(c.class, Rule::Decide, name)?;
                    if e.state != "proposed" {
                        return Err(bad_transition(&e, name));
                    }
                }
                _ => return Err(bad_transition(&e, name)),
            }
            changed.push(transition(
                tx,
                &mut e,
                "rejected",
                plain(name, Some(text.clone())),
                c,
            )?);
        }
        Action::Dispute { entry, text } => {
            check_text(Some(text))?;
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Finding {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Review, name)?;
            if e.state != "rejected" {
                return Err(bad_transition(&e, name));
            }
            changed.push(transition(
                tx,
                &mut e,
                "disputed",
                plain(name, Some(text.clone())),
                c,
            )?);
        }
        Action::Residual { entry, text, at } => {
            check_text(Some(text))?;
            check_allowed(c.class, Rule::Residual, name)?;
            if let Some(existing) = residual(tx, entry, text, at.as_deref(), c, env, &mut changed)?
            {
                return Ok(Applied {
                    changed,
                    existing: Some(existing),
                    unverified: Vec::new(),
                });
            }
        }
        Action::ResidualWalk { range, paths, text } => {
            check_text(Some(text))?;
            check_allowed(c.class, Rule::Residual, name)?;
            if let Some(existing) = residual_walk(tx, range, paths, text, c, env, &mut changed)? {
                return Ok(Applied {
                    changed,
                    existing: Some(existing),
                    unverified: Vec::new(),
                });
            }
        }
        Action::Outdated { entry, text } => {
            check_text(text.as_deref())?;
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Finding {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Review, name)?;
            if e.state != "open" {
                return Err(bad_transition(&e, name));
            }
            changed.push(transition(
                tx,
                &mut e,
                "outdated",
                plain(name, text.clone()),
                c,
            )?);
        }
        Action::Duplicate { entry, of } => {
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Finding {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Review, name)?;
            if e.state != "open" {
                return Err(bad_transition(&e, name));
            }
            let other = find(tx, of, c, env)?;
            if other.kind != Kind::Finding || other.path() == e.path() {
                return Err(EntryError::BadOp("of".into()));
            }
            e.data.insert("duplicate_of".into(), other.path().into());
            changed.push(transition(tx, &mut e, "duplicate", plain(name, None), c)?);
        }
        Action::Answer { entry, text } => {
            check_text(Some(text))?;
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Question {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Ask, name)?;
            let asked = e.asked_of().map(str::to_string);
            let own = e.opened_by() == Some(c.actor);
            // Only the asker, or the actor it was asked of: a question asked
            // of no one is the asker's to answer.
            if !(own || asked.as_deref() == Some(c.actor)) {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: "answer (a question asked of someone else)".into(),
                });
            }
            if e.state != "open" {
                return Err(bad_transition(&e, name));
            }
            e.data.insert(
                "answer".into(),
                json!({"by": c.actor, "at": c.now_ms, "message": c.message, "text": text}),
            );
            e.data.insert("answered_by".into(), json!([c.actor]));
            changed.push(transition(
                tx,
                &mut e,
                "answered",
                plain(name, Some(text.clone())),
                c,
            )?);
        }
        Action::Close { entry } => {
            let mut e = find(tx, entry, c, env)?;
            match e.kind {
                Kind::Question => {
                    check_allowed(c.class, Rule::Ask, name)?;
                    if e.opened_by() != Some(c.actor) {
                        return Err(EntryError::NotAllowed {
                            class: c.class,
                            op: "close (a question someone else asked)".into(),
                        });
                    }
                    if e.state != "answered" {
                        return Err(bad_transition(&e, name));
                    }
                }
                Kind::Finding => {
                    check_allowed(c.class, Rule::Review, name)?;
                    if !matches!(e.state.as_str(), "rejected" | "disputed") {
                        return Err(bad_transition(&e, name));
                    }
                }
                _ => return Err(bad_transition(&e, name)),
            }
            changed.push(transition(tx, &mut e, "closed", plain(name, None), c)?);
        }
        Action::Confirm { entry } => {
            let mut e = find(tx, entry, c, env)?;
            check_allowed(c.class, Rule::Confirm, name)?;
            // Only a finding recorded by attesting, once: a reviewer's own
            // needs no confirming.
            if e.kind != Kind::Finding || !unconfirmed(&e) {
                return Err(bad_transition(&e, name));
            }
            // Never by the one who recorded it.
            if e.opened_by() == Some(c.actor) {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: "confirm (a finding you recorded)".into(),
                });
            }
            if let Some(recorded) = e.data.get_mut("recorded") {
                recorded["confirmed"] = stamp(c);
            }
            let to = e.state.clone();
            changed.push(transition(tx, &mut e, &to, plain(name, None), c)?);
        }
        Action::Withdraw { entry } => {
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Question {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Ask, name)?;
            if e.opened_by() != Some(c.actor) {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: "withdraw (a question someone else asked)".into(),
                });
            }
            if e.state != "open" {
                return Err(bad_transition(&e, name));
            }
            changed.push(transition(tx, &mut e, "withdrawn", plain(name, None), c)?);
        }
        Action::Resolve { entry } => {
            let mut e = find(tx, entry, c, env)?;
            if e.kind != Kind::Issue {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Issue, name)?;
            if e.state != "open" {
                return Err(bad_transition(&e, name));
            }
            changed.push(transition(tx, &mut e, "resolved", plain(name, None), c)?);
        }
        Action::Move { entry, to } => {
            let mut e = find(tx, entry, c, env)?;
            if !matches!(e.kind, Kind::Question | Kind::Issue) {
                return Err(bad_transition(&e, name));
            }
            check_allowed(c.class, Rule::Issue, name)?;
            if e.state != "open" {
                return Err(bad_transition(&e, name));
            }
            let dest = env.node(to)?;
            if dest.uuid == e.node.uuid {
                return Err(EntryError::BadOp("to".into()));
            }
            // The entry goes on open at the destination, pointing back.
            let carried = New {
                title: e.title.clone(),
                text: e.text.clone(),
                asked_of: e.asked_of().map(str::to_string),
                blocking: e.blocking,
                requirement: Vec::new(),
                ..New::default()
            };
            let (copy, ch) = open(
                tx,
                &dest,
                e.kind,
                "open",
                &carried,
                vec![e.path()],
                Map::new(),
                c,
            )?;
            changed.push(ch);
            e.data.insert("moved_to".into(), copy.path().into());
            changed.push(transition(tx, &mut e, "moved", plain(name, None), c)?);
        }
        Action::ReviewWithdraw {
            round,
            request,
            recipient,
            range,
            successor,
            text,
        } => {
            return repair_withdraw(
                tx,
                c,
                env,
                round,
                request,
                recipient,
                range,
                successor,
                text.as_deref(),
            );
        }
        Action::ReviewComplete {
            round,
            base,
            sha,
            verdict,
            confirm_fix_paths,
        } => {
            if !confirm_fix_paths.is_empty() && *verdict != Verdict::Clean {
                return Err(EntryError::BadOp("confirm_fix_paths".into()));
            }
            let mut e = find(tx, round, c, env)?;
            if e.kind != Kind::Review {
                return Err(bad_transition(&e, name));
            }
            if e.is_withdrawn() {
                return Err(withdrawn_error(&e));
            }
            check_allowed(c.class, Rule::Complete, name)?;
            if e.is_terminal() {
                return Err(bad_transition(&e, name));
            }
            let (want_base, want_sha) = e
                .range()
                .ok_or_else(|| EntryError::RangeMismatch { entry: e.path() })?;
            let same = |given: &str, want: &str| -> Result<bool, EntryError> {
                Ok(env.commit(given)? == env.commit(want)?)
            };
            if !same(base, &want_base)? || !same(sha, &want_sha)? {
                return Err(EntryError::RangeMismatch { entry: e.path() });
            }
            // The reviewer this actor completes for: itself, or a role
            // reviewer whose lease it holds now.
            let done = e.completed_by();
            let names = e.reviewers();
            let named: Vec<&String> = names
                .iter()
                .filter(|r| {
                    r.as_str() == c.actor || (r.starts_with("role:") && env.holds(c.actor, r))
                })
                .collect();
            if named.is_empty() {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: "review.complete (a round that doesn't name you)".into(),
                });
            }
            let Some(reviewer) = named.into_iter().find(|r| !done.contains(r)).cloned() else {
                return Err(bad_transition(&e, name));
            };
            // A findings verdict is backed by a finding this actor opened,
            // reopened or seconded on the node since the round opened.
            if verdict.as_str() == "findings" && !findings_since(tx, &e, c.actor)? {
                return Err(EntryError::VerdictUnbacked { entry: e.path() });
            }
            // Watch scopes go with the clean completion that closes the
            // round, whose verifies they scope, each for a finding on the
            // node that this reviewer never fixed: never one a later
            // completion would be credited with.
            if !confirm_fix_paths.is_empty() {
                let closes = names.iter().all(|r| *r == reviewer || done.contains(r))
                    && e.data
                        .get("completed")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .all(|r| {
                            r.get("verdict").and_then(Value::as_str)
                                == Some(Verdict::Clean.as_str())
                        });
                if !closes {
                    return Err(EntryError::BadOp("confirm_fix_paths".into()));
                }
                for id in confirm_fix_paths.keys() {
                    let Some(f) = load(tx, &e.node.uuid, id)? else {
                        return Err(EntryError::BadOp("confirm_fix_paths".into()));
                    };
                    if f.kind != Kind::Finding {
                        return Err(EntryError::BadOp("confirm_fix_paths".into()));
                    }
                    let fixers = fix_record(tx, &f)?.1;
                    if fixers.iter().any(|x| *x == reviewer || x == c.actor) {
                        return Err(EntryError::NotAllowed {
                            class: c.class,
                            op: "confirm_fix_paths (a finding you fixed)".into(),
                        });
                    }
                }
            }
            let at = env.commit(sha)?;
            reviewed_here(c, env, || e.path(), &at)?;
            let mut record = json!({
                "reviewer": reviewer,
                "by": c.actor,
                "verdict": verdict.as_str(),
                "at": c.now_ms,
            });
            if !confirm_fix_paths.is_empty() {
                record["confirm_fix_paths"] = json!(confirm_fix_paths);
            }
            let done = complete_round(
                tx,
                &mut e,
                &reviewer,
                record,
                &at,
                confirm_fix_paths,
                c,
                env,
            )?;
            changed.extend(done.changed);
            unverified = done.unverified;
        }
        Action::ReviewReceipt {
            round,
            reviewer,
            message,
            at,
            req,
            state,
            text,
        } => {
            if c.class != Class::Coordinator
                || c.turn.is_some()
                || env.in_turn(c.actor)?
                || matches!(state, ReqState::Waived)
            {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: name.into(),
                });
            }
            check_text(text.as_deref())?;
            let node = target(c, env)?;
            let e = find(tx, round, c, env)?;
            // No receipt is relayed from a withdrawn round.
            if e.is_withdrawn() {
                return Err(withdrawn_error(&e));
            }
            let at = env.commit(at)?;
            if e.node.uuid != node.uuid
                || e.kind != Kind::Review
                || e.range().is_none_or(|(_, head)| head != at)
            {
                return Err(EntryError::RangeMismatch { entry: e.path() });
            }
            // Only a direct named assignment is sufficient. A role's current
            // holder is not proof of who held it when an old verdict was sent.
            if !e.reviewers().contains(reviewer)
                || !matches!(env.definitions(reviewer)?, Some((Class::Reviewer, _)))
            {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: "review.receipt (reviewer is not assigned)".into(),
                });
            }
            let request = e.get_str("request").ok_or_else(|| Fields::bad("round"))?;
            let bound: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM msg_messages verdict
                 JOIN msg_messages request ON request.message_id = ?2
                 WHERE verdict.message_id = ?1 AND verdict.sender = ?3
                   AND request.kind = 'review_request'
                   AND verdict.via IS NOT NULL
                   AND verdict.kind IN ('findings', 'note', 'notice')
                   AND verdict.seq > request.seq
                   AND EXISTS (SELECT 1 FROM msg_deliveries delivery WHERE delivery.seq = request.seq AND delivery.mailbox = ?3)
                   AND EXISTS (SELECT 1 FROM json_each(verdict.reference_ids) ref WHERE ref.value = ?2)
                   AND EXISTS (SELECT 1 FROM msg_links link WHERE link.seq = request.seq AND link.node_uuid = ?4))",
                params![message, request, reviewer, node.uuid], |r| r.get(0),
            )?;
            if !bound {
                return Err(Fields::bad("message"));
            }
            let digest: String = tx.query_row(
                "SELECT digest FROM msg_messages WHERE message_id = ?1",
                params![message],
                |r| r.get(0),
            )?;
            let proof = e
                .data
                .get("review_imports")
                .and_then(|p| p.get(message))
                .filter(|p| {
                    p["reviewer"] == *reviewer
                        && p["sha"] == at
                        && p["digest"] == digest
                        && p["turn"].as_str().is_some_and(|t| !t.is_empty())
                })
                .ok_or_else(|| Fields::bad("message"))?;
            let provenance = json!({"round":e.path(), "reviewer":reviewer,
                "recorded_by":c.actor, "message":message, "sha":at, "state":state.as_str(),
                "turn":proof["turn"], "digest":digest});
            let relay = Change {
                message: Some(message),
                ..*c
            };
            check_review_terms(&e, req, name, env)?;
            req_change(
                tx,
                &node,
                req,
                *state,
                Some(at),
                text.clone(),
                Some(&provenance),
                &relay,
                env,
                &mut changed,
            )?;
        }
        Action::ReviewVerdict {
            req,
            state,
            at,
            text,
        } => {
            // Only the reviewer itself, by its committed reviewer
            // definition: never a coordinator or a person on its behalf.
            if c.class != Class::Reviewer {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: name.into(),
                });
            }
            check_text(text.as_deref())?;
            let node = target(c, env)?;
            let at = env.commit(at)?;
            // A round that isn't closed, names this reviewer directly, and
            // reviewed exactly `at`: the assignment a `review_request` with
            // `--node` and `--range` records.
            let rounds = load_all(tx, &node.uuid)?;
            let mut assigned = rounds
                .iter()
                .filter(|e| {
                    e.kind == Kind::Review
                        && e.state != "closed"
                        && e.reviewers().iter().any(|r| r == c.actor)
                        && e.range().is_some_and(|(_, head)| head == at)
                })
                .peekable();
            if assigned.peek().is_none() {
                return Err(EntryError::NotAllowed {
                    class: c.class,
                    op: "review.verdict (no open review round on this node names you at that head)"
                        .into(),
                });
            }
            // Given where that head is checked out, never from a stale
            // checkout that read other code.
            reviewed_here(c, env, || format!("{}#{req}", node.id), &at)?;
            for round in assigned {
                check_review_terms(round, req, name, env)?;
            }
            req_change_as(
                tx,
                &node,
                req,
                *state,
                Some(at),
                text.clone(),
                None,
                true,
                c,
                env,
                &mut changed,
            )?;
        }
        Action::Req {
            req,
            state,
            at,
            text,
        } => {
            check_text(text.as_deref())?;
            let rule = match state {
                ReqState::Met | ReqState::Unmet => Rule::Verify,
                ReqState::Waived => Rule::Residual,
            };
            check_allowed(c.class, rule, &format!("req {}", state.as_str()))?;
            let node = target(c, env)?;
            let at = at.as_deref().map(|s| env.commit(s)).transpose()?;
            if c.class == Class::Reviewer {
                // Only rounds that pinned terms constrain a plain verdict.
                // Closed rounds still identify assigned heads, but a new
                // review at the same head can judge revised terms.
                let mut assigned = false;
                let mut matched = false;
                for round in load_all(tx, &node.uuid)?.iter().filter(|e| {
                    e.kind == Kind::Review
                        && !e.is_withdrawn()
                        && e.data.contains_key("requirement_digests")
                        && e.reviewers().iter().any(|r| r == c.actor)
                }) {
                    assigned = true;
                    if round
                        .range()
                        .is_some_and(|(_, head)| at.as_ref() == Some(&head))
                    {
                        matched = true;
                        if round.state != "closed" {
                            check_review_terms(round, req, name, env)?;
                        }
                    }
                }
                if assigned && !matched {
                    let op = if at.is_none() {
                        "req (an assigned reviewer must name the round's head with --at <sha>)"
                    } else {
                        "req (no review round on this node names you at that head)"
                    };
                    return Err(EntryError::NotAllowed {
                        class: c.class,
                        op: op.into(),
                    });
                }
            }
            req_change(
                tx,
                &node,
                req,
                *state,
                at,
                text.clone(),
                None,
                c,
                env,
                &mut changed,
            )?;
        }
    }
    Ok(Applied {
        changed,
        existing: None,
        unverified,
    })
}

/// Opens a new entry of `kind` from `new` (op `name`: `add`, or a
/// reviewer's `review.finding` once its round is checked), following the rules for its kind.
/// A finding seconds an open one with the same
/// anchor and title, and a repeated ruling is the one already recorded.
fn add(
    tx: &Connection,
    c: &Change<'_>,
    env: &dyn Env,
    kind: Kind,
    new: &New,
    name: &str,
) -> Result<Applied, EntryError> {
    let rule = match kind {
        Kind::Finding => Rule::Review,
        Kind::Issue => Rule::Issue,
        Kind::Question => Rule::Ask,
        Kind::Decision => Rule::Decide,
        Kind::Review | Kind::Req => return Err(EntryError::BadOp("kind".into())),
    };
    check_allowed(c.class, rule, name)?;
    let node = target(c, env)?;
    let mut changed = Vec::new();
    if kind == Kind::Finding
        && let Some((e, ch)) = second_finding(tx, &node, new, None, c)?
    {
        changed.push(ch);
        return Ok(Applied {
            changed,
            existing: Some(e.path()),
            unverified: Vec::new(),
        });
    }
    if let Some(e) = repeated_ruling(tx, &node, kind, &new.title, |_| true, c)? {
        return Ok(Applied {
            changed,
            existing: Some(e.path()),
            unverified: Vec::new(),
        });
    }
    let refs = ref_paths(tx, &new.refs, c, env)?;
    if kind == Kind::Decision {
        let old = superseded_ids(tx, &node, &new.supersedes, c, env)?;
        let extra = evidence(&new.evidence, env)?;
        let (e, ch) = open(tx, &node, kind, "accepted", new, refs, extra, c)?;
        changed.push(ch);
        supersede(tx, &node, &old, &e.id, c, &mut changed)?;
    } else {
        changed.push(open(tx, &node, kind, "open", new, refs, Map::new(), c)?.1);
    }
    Ok(Applied {
        changed,
        existing: None,
        unverified: Vec::new(),
    })
}
