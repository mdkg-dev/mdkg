//! `anchor` (`record.anchor`): commits the coordinator store's record
//! chain to git as its head hash, in `.mdkg/anchors/<store-id>.json`, by
//! hand, when a goal is done, and before a release. The chain check, the
//! checkpoint and the anchor's text are [`crate::chain`]'s; this module
//! writes the anchor in checkout mode (committing it is the caller's step),
//! or publishes it on the graph ref through the one write path,
//! [`prepare_record_publish`].

use std::path::Path;

use mdkg_coord_sqlite::Store;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{GraphError, graphref};
use schemars::JsonSchema;

use crate::chain::{
    AnchorData, anchor_path, anchor_rel, prepare_anchor, verified_chain, write_whole,
};
use crate::leases::graph::{RefMode, from_ref};
use crate::leases::inputs::Inputs;
use crate::record::edits::refuse_linked_folders;
use crate::record::publish::{Effects, Publish, RequestIds, prepare_record_publish};
use crate::{Call, GraphRef, Report};

/// `anchor`'s request: the CLI's flags.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AnchorRequest {
    /// Anchor even when the anchor already there names a record the chain
    /// no longer holds (the chain was rewritten or restored).
    #[serde(default)]
    pub force: bool,
}

/// The `record.anchor` operation: the call's coordinator store's chain,
/// compacted and anchored under the call's graph.
pub(crate) fn anchor(call: &Call, req: &AnchorRequest) -> Report<AnchorData> {
    let mut notices = Vec::new();
    let ran = (|| {
        let inputs = Inputs::of(call)?;
        let repo = inputs.repo(call.root())?;
        let actor = repo.actor(inputs.actor.clone());
        let mut store = repo.store_with_ttl(inputs.clock.lease_ttl_ms)?;
        let fault = |step: &str| call.fault(step);
        let clock = || inputs.clock.now_ms;
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: inputs.clock.lease_ttl_ms,
            requests: RequestIds::default(),
            clock: &clock,
            session: inputs.env.session.clone(),
        };
        let written = write(
            &repo.root,
            repo.mode.as_deref(),
            &mut store,
            req.force,
            &actor,
            inputs.clock.now_ms,
            &mut fx,
        );
        notices.append(&mut fx.notices);
        written
    })();
    let mut report = ran.map_or_else(crate::op::failed, |(data, diagnostics)| {
        let mut report = Report::ok(data);
        report.diagnostics.extend(diagnostics);
        report
    });
    report.diagnostics.extend(notices);
    report
}

/// Compacts `store`'s chain and anchors it under the graph `root`: written
/// there in checkout mode, published on the graph ref in ref mode (`mode`,
/// whose cache `root` is). An anchor already there must name a record the
/// chain still holds, unless `force`: the chain was then rewritten or
/// restored, and the new anchor says so. Nothing is written when that check
/// fails. `actor` is the publish's; `now_ms` dates the anchor.
pub fn write(
    root: &Path,
    mode: Option<&RefMode>,
    store: &mut Store,
    force: bool,
    actor: &str,
    now_ms: u64,
    fx: &mut Effects<'_>,
) -> Result<(AnchorData, Vec<Diagnostic>), GraphError> {
    let chain = verified_chain(store)?;
    let id = chain.0.clone();
    refuse_linked_folders(root, &anchor_rel(&id))?;
    let prepared = prepare_anchor(root, store, chain, force, now_ms)?;
    match mode {
        Some(mode) => publish(
            mode,
            store,
            &id,
            prepared.seq,
            &prepared.rel,
            &prepared.text,
            actor,
            fx,
        )?,
        None => write_whole(&anchor_path(root, &id), &prepared.text)?,
    }
    Ok(prepared.done())
}

/// Ref mode: the anchor is published on the graph ref through the write
/// path; nothing is left in the cache for anyone to commit. The request id
/// is the chain position, so a rerun at the same seq returns the first
/// publish. A stale intent left at that id (the graph changed the anchor
/// since it was recorded) would refuse every rerun, so one retry adds the
/// graph's tip: a new id at the same seq, distinct for each later tip.
#[allow(clippy::too_many_arguments)]
fn publish(
    mode: &RefMode,
    store: &mut Store,
    id: &str,
    seq: u64,
    rel: &str,
    text: &str,
    actor: &str,
    fx: &mut Effects<'_>,
) -> Result<(), GraphError> {
    let request = format!("anchor-{id}-{seq}");
    let mut once = |request: &str, fx: &mut Effects<'_>| {
        prepare_record_publish(
            mode,
            store,
            (request, "anchor", actor),
            |w, _| {
                w.write(rel, text.as_bytes())?;
                Ok((
                    Publish {
                        message: format!("anchor {id}"),
                        leases: Vec::new(),
                        allowed: vec![mdkg_coord::Scope::new(rel)],
                        trailers: Vec::new(),
                    },
                    (),
                ))
            },
            // An anchor holds no lease: there's no changeset to record.
            |_, _| Ok(()),
            fx,
        )
    };
    match once(&request, fx) {
        Err(e) if e.diagnostic.code == Code::GraphIntentStale => {
            let tip = graphref::tip(&mode.checkout, &mode.graph).map_err(from_ref)?;
            once(&format!("{request}-{}", &tip[..tip.len().min(12)]), fx)?;
        }
        other => {
            other?;
        }
    }
    Ok(())
}

/// Anchors the chain once a goal is done, as a notice: the goal is done
/// whether or not the anchor could be written. Runs in-process, in the
/// call that marked the goal done, with that call's store and effects.
pub fn on_goal_done(
    root: &Path,
    mode: Option<&RefMode>,
    store: &mut Store,
    actor: &str,
    now_ms: u64,
    fx: &mut Effects<'_>,
) -> Diagnostic {
    match write(root, mode, store, false, actor, now_ms, fx) {
        Ok((d, _)) => Diagnostic::new(
            Code::LogAnchored,
            Severity::Info,
            format!(
                "anchored the coordinator's record chain at seq {} in {}",
                d.seq, d.path
            ),
        )
        .with_hint("commit it"),
        Err(e) => {
            let mut d = *e.diagnostic;
            d.severity = Severity::Warning;
            d.message = format!("the goal is done, but it wasn't anchored: {}", d.message);
            d
        }
    }
}

/// How many of a checkpoint's `actors` are of each kind, in kind order:
/// `launcher` (`<selected-actor>@run-<uuid>`), `named`, or `system`. A
/// large set of worker names is counted as one kind, not listed.
pub fn actor_kinds(actors: &[String]) -> Vec<(&'static str, usize)> {
    let mut counts = std::collections::BTreeMap::new();
    for actor in actors {
        let kind = if actor
            .rsplit_once("@run-")
            .is_some_and(|(name, id)| !name.is_empty() && uuid::Uuid::parse_str(id).is_ok())
        {
            "launcher"
        } else if actor == mdkg_coord_sqlite::log::SYSTEM_ACTOR {
            "system"
        } else {
            "named"
        };
        *counts.entry(kind).or_insert(0usize) += 1;
    }
    counts.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use mdkg_coord::{Command, Mode, Scope};

    use super::*;

    /// `record.anchor` runs as its handler, through a call: in a checkout
    /// it writes `.mdkg/anchors/<store>.json` at the chain's head, for the
    /// caller to commit; a rerun anchors the chain where it is; an unknown
    /// flag is refused by the request's schema.
    #[test]
    fn record_anchor_runs_as_its_handler_and_writes_the_anchor() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-anchor-op-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".mdkg")).unwrap();
        std::fs::write(dir.join(".mdkg/config.json"), "{}\n").unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git init");
        std::fs::create_dir_all(dir.join(".git/mdkg")).unwrap();
        let mut store = Store::open(&dir.join(".git/mdkg/coord.sqlite"), 1000).unwrap();
        store
            .execute(&Command::Claim {
                owner: "lane-a".into(),
                scope: Scope::new("task-1"),
                mode: Mode::Exclusive,
                now: 0,
                request: None,
                node: None,
                branch: None,
            })
            .unwrap();
        drop(store);

        let op = crate::registry::find("record.anchor").unwrap();
        assert!(op.handler.is_some(), "record.anchor has its handler");
        let kernel = crate::Kernel::new(crate::Options::default());
        let graph = kernel.open(&dir, crate::OpenOptions::default()).unwrap();
        let call = graph
            .call(crate::Caller {
                actor: Some("lane-a".into()),
                ..crate::Caller::this_process()
            })
            .unwrap();
        let run = |body| call.run(op.name, &crate::Request { op: op.name, body });

        let first = run(serde_json::json!({}));
        assert_eq!(first.failure, None, "{:?}", first.diagnostics);
        let data = first.data.unwrap();
        let store_id = data["store"].as_str().unwrap();
        let path = data["path"].as_str().unwrap();
        assert_eq!(path, anchor_rel(store_id), "{data}");
        assert!(
            data["seq"].as_u64().unwrap() > 0,
            "the claim is in the chain"
        );
        let text = std::fs::read_to_string(dir.join(path)).unwrap();
        let written: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(written["head"], data["head"], "{text}");

        let again = run(serde_json::json!({"force": false}));
        assert_eq!(again.failure, None, "{:?}", again.diagnostics);
        assert_eq!(again.data.unwrap()["head"], data["head"]);

        let refused = run(serde_json::json!({"forse": true}));
        assert!(refused.failure.is_some(), "{:?}", refused.data);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
