//! `format`: the node files whose front matter isn't in canonical form,
//! and with `--write` each rewritten, only where the actor may: under its
//! lease, checked by the lease authority when there is one. One handler
//! for the CLI, MCP and serve.

use mdkg_coord_sqlite::Store;
use mdkg_format::frontmatter;
use mdkg_format::{Code, Diagnostic, Severity};
use mdkg_graph::{ErrorKind, GraphError, IndexNode};
use schemars::JsonSchema;
use serde::Serialize;

use crate::leases::holds::authority_exclusive_hold;
use crate::leases::inputs::Inputs;
use crate::record::edits::{Edit, Recorded, lexical, record_edits_checked, refuse_linked_folders};
use crate::record::publish::{Effects, RequestIds};
use crate::{Call, GraphRef, Report};

#[derive(Debug, serde::Deserialize, Serialize, JsonSchema)]
pub struct FormatData {
    /// Files whose frontmatter isn't in canonical form.
    pub files: Vec<String>,
    /// Whether they were rewritten (`--write`).
    pub written: bool,
    /// Those `--write` left as they were: held by another actor, or not
    /// confirmed as the actor's by the lease authority.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormatRequest {
    /// Node handles (default: every node).
    #[serde(default)]
    pub ids: Vec<String>,
    /// Rewrite the files.
    #[serde(default)]
    pub write: bool,
}

/// A file's canonical form, or `None` when it already is in it. Refused
/// when the canonical form wouldn't read back as the same node: the file
/// is left as it is.
fn canonical(
    content: &str,
    node: &IndexNode,
    lex: frontmatter::Lexical,
    root: &std::path::Path,
) -> Result<Option<String>, GraphError> {
    let parsed = frontmatter::parse_with(content, &node.path, lex)
        .map_err(|e| GraphError::from_format(&e, root))?;
    let canonical = frontmatter::write(&parsed.frontmatter, &parsed.body);
    // Key order aside: canonical form reorders keys.
    let entries = |f: &frontmatter::Frontmatter| {
        let mut e = f.entries().to_vec();
        e.sort_by(|a, b| a.0.cmp(&b.0));
        e
    };
    let same = frontmatter::parse_with(&canonical, &node.path, lex).is_ok_and(|p| {
        entries(&p.frontmatter) == entries(&parsed.frontmatter) && p.body == parsed.body
    });
    if !same {
        return Err(GraphError::failure(
            Code::FrontmatterNotKeyValue,
            format!(
                "{} wouldn't read back the same in canonical form",
                node.path
            ),
        )
        .with_hint("edit the file by hand; format leaves it as it is"));
    }
    Ok((canonical != content).then_some(canonical))
}

/// `format`, and with `write` the fixes. The graph writer's lock is held
/// from before the first read to the last write in the shared graph
/// checkout, on every interface: the CLI's dispatch already holds it, and
/// this call takes it otherwise.
pub(crate) fn format(call: &Call, req: &FormatRequest) -> Report<FormatData> {
    let lease = match Inputs::of(call) {
        Ok(lease) => lease,
        Err(error) => return crate::op::failed(error),
    };
    // A read-only graph changes nothing: `--write` rewrites node files
    // outside the store, so it's refused before anything is read or locked.
    if req.write && call.read_only() {
        return crate::op::failed(
            GraphError::usage(
                Code::StoreReadOnly,
                "format --write rewrites node files, and the graph is open read-only; \
                 nothing was written",
            )
            .with_hint("format on a graph opened for writes, or leave out --write"),
        );
    }
    let mut notices = Vec::new();
    let result = (|| -> Result<Report<FormatData>, GraphError> {
        // A folder that isn't in a repository formats too: its files have
        // no leases to honour.
        let repo = lease.repo(call.root()).ok();
        let ref_mode = repo.as_ref().is_some_and(|r| r.mode.is_some());
        let _writer = match repo.as_ref().filter(|_| req.write && !ref_mode) {
            Some(r) => mdkg_session::install::worktree::lock_graph_writer_unless_held(&r.top)
                .map_err(|e| e.into_graph_error())?,
            None => None,
        };
        let root = repo
            .as_ref()
            .map_or_else(|| call.root().to_path_buf(), |r| r.root.clone());
        let config = mdkg_graph::config::load(&root)?;
        let index = mdkg_graph::index::build(&root, &config)?;
        let nodes: Vec<&IndexNode> = if req.ids.is_empty() {
            index.nodes.iter().collect()
        } else {
            let mut nodes = Vec::with_capacity(req.ids.len());
            for id in &req.ids {
                let (node, notes) = crate::entries::env::noted_node(&index, id, "id")?;
                notices.extend(notes);
                nodes.push(node);
            }
            nodes
        };
        let mut store: Option<Store> = None;
        // Only `--write` touches the coordinator store: probe schema first
        // without writing and open a writable handle upfront only when an
        // older store requires a policy-checked upgrade (including
        // `--allow-store-upgrade`). A current-schema store stays read-only for
        // ordinary tracked files (via `view::open` below) and opens a writer
        // lazily only if a checked edit actually requires one. Report-only
        // format stays completely store-free.
        if req.write {
            if call.read_only() {
                return Err(crate::kernel::store_error(
                    mdkg_coord_sqlite::StoreError::WritesForbidden,
                    call.root(),
                ));
            }
            if let Some(r) = repo.as_ref()
                && let Ok(store_path) = mdkg_coord_sqlite::git::store_path(&r.top)
                && store_path.exists()
            {
                let needs_writer = match mdkg_coord_sqlite::check_on_open(&store_path) {
                    Ok(checked) => checked.upgrade.is_some(),
                    Err(
                        mdkg_coord_sqlite::StoreError::ReadRecoveryRequired(_)
                        | mdkg_coord_sqlite::StoreError::ReadWouldCreate(_)
                        | mdkg_coord_sqlite::StoreError::ReadLockUnconfirmed
                        | mdkg_coord_sqlite::StoreError::ReadIdleWal,
                    ) => true,
                    Err(_) => false,
                };
                if needs_writer {
                    let opened = r.store_with_ttl(lease.clock.lease_ttl_ms)?;
                    notices.extend(crate::store::upgrade_notices(&opened));
                    store = Some(opened);
                }
            }
        }
        let view = if req.write {
            crate::view::open(call, &mut notices)?
        } else {
            None
        };
        let actor = repo.as_ref().map_or_else(
            || lease.actor.clone().unwrap_or_default(),
            |r| r.actor(lease.actor.clone()),
        );
        // With a lease authority the leases are there, not here: `--write`
        // writes only what the authority says the actor holds.
        let authority = match (&repo, req.write) {
            (Some(r), true) => crate::leases::authority::find(r, &lease.env)?.is_some(),
            _ => false,
        };
        // In the shared graph checkout every write is checked: a fix left
        // uncommitted there would freeze every graph writer, so it's
        // committed on the graph branch, under the graph writer's lock.
        let in_graph_checkout = match repo.as_ref().filter(|_| req.write && !ref_mode) {
            Some(r) => mdkg_session::install::worktree::is_graph_checkout(&r.top)
                .map_err(|e| e.into_graph_error())?,
            None => false,
        };
        let lex = lexical(&config);
        let mut files = Vec::new();
        let mut skipped = Vec::new();
        let mut authority_down = false;
        let mut diagnostics = Vec::new();
        let fault = |step: &str| call.fault(step);
        let clock = || lease.clock.now_ms;
        let mut fx = Effects {
            fault: &fault,
            notices: Vec::new(),
            lease_ttl_ms: lease.clock.lease_ttl_ms,
            requests: RequestIds::default(),
            clock: &clock,
            session: lease.env.session.clone(),
        };
        for node in nodes {
            let path = root.join(&node.path);
            let content = mdkg_graph::index::read_document(&path)?;
            let Some(canonical) = canonical(&content, node, lex, &root)? else {
                continue;
            };
            files.push(node.path.clone());
            if !req.write {
                continue;
            }
            // A profile C node's file is shared by every worktree and kept
            // nowhere else: it's rewritten under its lease, whole, and only
            // if it still reads as format read it. In ref mode every file
            // is: the cache changes only in a write session, which
            // publishes the fix on the graph ref. In the shared graph
            // checkout every file is too.
            let checked =
                ref_mode || in_graph_checkout || mdkg_graph::store_work::is_store_path(&node.path);
            // The checked writer below finds a local holder itself.
            if !checked
                && let Some(h) = view
                    .as_ref()
                    .and_then(|v| v.holder(&node.path, Some(&node.qid)))
                && h.owner != actor
            {
                diagnostics.push(
                    Diagnostic::warning(Code::CoordLeaseHeld, "skipped: held by another lease")
                        .at(node.path.clone(), None)
                        .held_by([h.owner.clone()]),
                );
                skipped.push(node.path.clone());
                continue;
            }
            // Every write, checked or not, is only of what the authority
            // says the actor holds: the checked writer takes a local lease,
            // which an authority's holder never shows.
            if let Some(r) = repo.as_ref().filter(|_| authority) {
                // Once the authority fails, the rest are skipped unasked:
                // each ask could wait out the whole timeout.
                if authority_down {
                    skipped.push(node.path.clone());
                    continue;
                }
                let held = r.leaf(&node.path).and_then(|leaf| {
                    authority_exclusive_hold(
                        r,
                        &actor,
                        &leaf,
                        Some(&node.qid),
                        lease.clock,
                        &lease.env,
                        &mut notices,
                    )
                });
                match held {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        diagnostics.push(
                            Diagnostic::warning(
                                Code::CoordAuthorityRemote,
                                "skipped: the lease authority doesn't say you hold it exclusively",
                            )
                            .at(node.path.clone(), None),
                        );
                        skipped.push(node.path.clone());
                        continue;
                    }
                    Err(e) => {
                        // A refusal is about this file; only a failure of
                        // the authority itself skips the rest unasked.
                        authority_down = e.diagnostic.code == Code::CoordAuthorityFailed;
                        let mut d = *e.diagnostic;
                        d.severity = Severity::Warning;
                        d.message = if authority_down {
                            format!("skipped, with every file after it: {}", d.message)
                        } else {
                            format!("skipped: {}", d.message)
                        };
                        diagnostics.push(d.at(node.path.clone(), None));
                        skipped.push(node.path.clone());
                        continue;
                    }
                }
            }
            if lex == frontmatter::Lexical::Ascii && node.node_type == "task" {
                mdkg_graph::validate::check_task_write(&canonical, &node.path)?;
            }
            if checked {
                let Some(r) = repo.as_ref() else {
                    skipped.push(node.path.clone());
                    continue;
                };
                if store.is_none() {
                    let opened = r.store_with_ttl(lease.clock.lease_ttl_ms)?;
                    notices.extend(crate::store::upgrade_notices(&opened));
                    store = Some(opened);
                }
                let Some(store) = store.as_mut() else {
                    continue;
                };
                let now = lease.clock.now_ms;
                // A lease past its deadline never blocks the claim below.
                r.expire_due(store, now)?;
                // In ref mode the lease is based on the graph tip, as the
                // coordinator has observed it.
                if ref_mode {
                    r.observe(store, now)?;
                }
                let edit = Edit {
                    node: node.clone(),
                    fields: Vec::new(),
                    content: Some(canonical),
                    changes: Vec::new(),
                    expect: None,
                };
                let unchanged = |_: &mut Store| -> Result<(), GraphError> {
                    if std::fs::read_to_string(&path).ok().as_deref() == Some(content.as_str()) {
                        Ok(())
                    } else {
                        Err(GraphError::conflict(
                            Code::CoordLeaseHeld,
                            "the file changed while format ran",
                        ))
                    }
                };
                match record_edits_checked(
                    r,
                    store,
                    &actor,
                    &[edit],
                    &[],
                    "format",
                    now,
                    &unchanged,
                    None,
                    None,
                    &mut fx,
                ) {
                    Ok(recorded) => {
                        // Only the leases format took: one the actor held
                        // already (here or in another worktree) stays.
                        let taken = recorded.taken.clone();
                        Recorded {
                            store_leases: recorded
                                .store_leases
                                .into_iter()
                                .filter(|l| taken.contains(l))
                                .collect(),
                            ..recorded
                        }
                        .release_store_leases(store, &actor, now)?;
                    }
                    Err(e) if e.kind == ErrorKind::Conflict => {
                        let mut d = *e.diagnostic;
                        d.severity = Severity::Warning;
                        d.message = format!("skipped: {}", d.message);
                        diagnostics.push(d.at(node.path.clone(), None));
                        skipped.push(node.path.clone());
                    }
                    Err(e) => return Err(e),
                }
                continue;
            }
            refuse_linked_folders(&root, &node.path)?;
            std::fs::write(&path, canonical).map_err(|e| {
                GraphError::failure(
                    Code::IoWriteFailed,
                    format!("can't write {}: {e}", node.path),
                )
            })?;
        }
        notices.append(&mut fx.notices);
        let mut report = Report::ok(FormatData {
            files,
            written: req.write,
            skipped,
        });
        report.diagnostics.extend(diagnostics);
        Ok(report)
    })();
    let mut report = result.unwrap_or_else(crate::op::failed);
    report.diagnostics.extend(notices);
    report
}
