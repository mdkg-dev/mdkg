//! Committed scoped Markdown documents under `.mdkg/context/`.
//!
//! Every generated document starts with [`GENERATED_MARKER`] on its first
//! line so cleanup never removes hand-written files and writes never clobber
//! unowned files. Working-tree enumeration walks strictly from a trusted
//! descriptor via `mdkg_git::walk::{open_tree, open_dir_at, visit_names}`.

use std::collections::BTreeMap;
use std::os::fd::AsFd as _;
use std::{fs, io};

use mdkg_git::{Refusal, walk};

use super::*;
use crate::config::set::projection::{Edit, moved};

const DIR: &str = ".mdkg/context";

/// First-line stamp on every generated `.mdkg/context/*.md` document.
pub const GENERATED_MARKER: &str = "<!-- mdkg:generated context -->";

fn io_error(e: impl std::fmt::Display) -> GraphError {
    GraphError::failure(Code::IoWriteFailed, format!("context files: {e}"))
}

pub(crate) fn is_generated_doc(bytes: &[u8]) -> bool {
    let marker = GENERATED_MARKER.as_bytes();
    bytes.starts_with(marker) && matches!(bytes.get(marker.len()), None | Some(b'\n') | Some(b'\r'))
}

fn stamp(body: &str) -> Vec<u8> {
    format!("{GENERATED_MARKER}\n{body}").into_bytes()
}

/// Collision-free filename under `.mdkg/context/` for a valid non-global
/// scope. Colonized tags (`tag:lane:f-status`) encode internal `:` as `~`
/// (`tag-lane~f-status.md`), preserving backward compatibility for uncolonized
/// scopes (`tag-web.md`, `orchestrator.md`, `repo-mdkg.md`) without colliding
/// with `tag:lane-f-status` (`tag-lane-f-status.md`).
pub(crate) fn scope_filename(scope: &str) -> String {
    match scope.split_once(':') {
        Some(("tag", rest)) => format!("tag-{}.md", rest.replace(':', "~")),
        Some((kind, rest)) => format!("{kind}-{rest}.md"),
        None => format!("{scope}.md"),
    }
}

/// Desired committed documents under `.mdkg/context/`. Empty when no
/// non-global pin is in force (so global-only repos emit zero extra files and
/// emptying all non-global scopes cleans up generated files including
/// `index.md`).
pub(super) fn documents(
    index: &Index,
    session: Option<&Session>,
    now: i64,
) -> BTreeMap<String, Vec<u8>> {
    let mut docs = BTreeMap::new();
    let Some(session) = session else { return docs };
    let scopes: BTreeSet<_> = session
        .pins
        .iter()
        .filter(|p| in_force(p, now))
        .flat_map(|p| &p.scopes)
        .filter(|s| *s != "global")
        .collect();
    if scopes.is_empty() {
        return docs;
    }
    let mut contents = "# Scoped session context\n".to_owned();
    for scope in scopes {
        let file = scope_filename(scope);
        contents.push_str(&format!("\n- [{scope}]({file})\n"));
        let render = render_selected(index, session, now, std::slice::from_ref(scope), None);
        docs.insert(file, stamp(&render.text));
    }
    docs.insert("index.md".into(), stamp(&contents));
    docs
}

/// Limit cleanup to the generator's own filename namespace.
fn managed(path: &Path) -> bool {
    if path.extension().is_none_or(|ext| ext != "md") {
        return false;
    }
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    if matches!(stem, "index" | "orchestrator") {
        return true;
    }
    let Some((kind, rest)) = stem.split_once('-') else {
        return false;
    };
    match kind {
        "tag" => !rest.contains(':') && valid_scope(&format!("tag:{}", rest.replace('~', ":"))),
        "repo" | "task" => !rest.contains('~') && valid_scope(&format!("{kind}:{rest}")),
        _ => false,
    }
}

fn is_committed_generated(
    common: &Path,
    blob: &mdkg_git::history::Blob,
) -> Result<bool, GraphError> {
    let prefix = mdkg_git::history::blob_prefix(common, &blob.oid, GENERATED_MARKER.len() + 1)
        .map_err(io_error)?;
    Ok(is_generated_doc(&prefix))
}

/// Compute committed `.mdkg/context/*.md` edits against `at.commit` (and, in
/// checkout mode when `working_root` is `Some`, against the graph checkout's
/// working copy).
///
/// - Never deletes any file (committed or working) lacking [`GENERATED_MARKER`].
/// - Refuses to overwrite any existing non-generated file at a desired path.
/// - When `allow_dirty_generated` is `false` (`pin`/`unpin`/`prune`), refuses
///   if a managed working copy in the graph checkout has uncommitted edits or
///   an unstaged deletion.
pub(crate) fn edits(
    at: &At<'_>,
    working_root: Option<&Path>,
    index: &Index,
    session: Option<&Session>,
    now: i64,
    allow_dirty_generated: bool,
) -> Result<Vec<Edit>, GraphError> {
    let prefix = Path::new(at.graph_root).join(DIR);
    let checkout = mdkg_git::checked_worktree(at.top).map_err(io_error)?;
    let blobs = mdkg_git::history::blobs_under(at.top, at.commit, &prefix.to_string_lossy())
        .map_err(io_error)?
        .ok_or_else(|| io_error("cannot read committed scope files in-process"))?;
    let mut committed: BTreeMap<String, (String, bool)> = BTreeMap::new();
    for blob in blobs {
        if let Ok(name) = std::str::from_utf8(&blob.path)
            && let Ok(name) = Path::new(name).strip_prefix(&prefix)
            && name.components().count() == 1
            && managed(name)
        {
            let generated = is_committed_generated(&checkout.common, &blob)?;
            committed.insert(name.to_string_lossy().into_owned(), (blob.oid, generated));
        }
    }
    let desired = documents(index, session, now);
    let mut to_commit: BTreeSet<String> = BTreeSet::new();
    for (name, (_, generated)) in &committed {
        if !desired.contains_key(name) && *generated {
            to_commit.insert(name.clone());
        }
    }
    for (name, bytes) in &desired {
        if let Some((_, false)) = committed.get(name) {
            return Err(GraphError::conflict(
                Code::ConfigInvalid,
                format!(
                    "{DIR}/{name} exists in the committed graph and is not a generated context \
                     file; nothing was written"
                ),
            )
            .with_hint(format!(
                "add `{GENERATED_MARKER}` on its first line or remove/rename the file"
            )));
        }
        if mdkg_git::blob_id(bytes, at.commit).as_ref() != committed.get(name).map(|(oid, _)| oid) {
            to_commit.insert(name.clone());
        }
    }
    let Some(folder) = working_root else {
        // Ref mode: `.mdkg/context/*.md` live strictly on the graph ref.
        return Ok(to_commit
            .into_iter()
            .map(|name| Edit {
                path: format!("{DIR}/{name}"),
                old: None,
                new: desired.get(&name).cloned(),
                commit: true,
            })
            .collect());
    };
    folder_edits(
        folder,
        at.commit,
        &committed,
        &desired,
        &to_commit,
        allow_dirty_generated,
    )
}

/// Enumerate managed filenames under `<root>/.mdkg/context` by stepping
/// component-by-component from a trusted root descriptor (`open_tree` ->
/// `open_dir_at` -> `visit_names`), never following symlinks.
fn working_names(root: &Path, names: &mut BTreeSet<String>) -> Result<(), GraphError> {
    let root_fd = walk::open_tree(root, None).map_err(io_error)?;
    let ctx_fd = match walk::open_dir_at(root_fd.as_fd(), Path::new(DIR)) {
        Ok(fd) => fd,
        Err(Refusal::Unreadable {
            kind: io::ErrorKind::NotFound,
            ..
        }) => return Ok(()),
        Err(e) => return Err(io_error(e)),
    };
    walk::visit_names(ctx_fd, |name| {
        if let Some(name) = name.to_str()
            && managed(Path::new(name))
        {
            names.insert(name.to_owned());
        }
    })
    .map_err(io_error)
}

fn folder_edits(
    root: &Path,
    commit_like: &str,
    committed: &BTreeMap<String, (String, bool)>,
    desired: &BTreeMap<String, Vec<u8>>,
    to_commit: &BTreeSet<String>,
    allow_dirty_generated: bool,
) -> Result<Vec<Edit>, GraphError> {
    crate::record::edits::refuse_linked_folders(root, ".mdkg/context/index.md")?;
    let mut names = to_commit.clone();
    names.extend(desired.keys().cloned());
    names.extend(committed.keys().cloned());
    working_names(root, &mut names)?;
    let mut edits = Vec::new();
    for name in names {
        let path = format!("{DIR}/{name}");
        let file = root.join(&path);
        let old = match fs::symlink_metadata(&file) {
            Ok(meta) if meta.is_file() => Some(fs::read(&file).map_err(io_error)?),
            Ok(_) => {
                return Err(GraphError::conflict(
                    Code::ConfigInvalid,
                    format!("{path} must be a regular file; nothing was written"),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error(e)),
        };
        let wants_write = desired.contains_key(&name);
        if let Some(ref old_bytes) = old {
            if !is_generated_doc(old_bytes) {
                if wants_write {
                    return Err(GraphError::conflict(
                        Code::ConfigInvalid,
                        format!("{path} is not a generated context file; refusing to overwrite it"),
                    )
                    .with_hint(format!(
                        "add `{GENERATED_MARKER}` on its first line or remove/rename the file"
                    )));
                }
                // Hand-written file not targeted by desired scopes: never touch it.
                continue;
            }
            if !allow_dirty_generated {
                let working_oid = mdkg_git::blob_id(old_bytes, commit_like);
                let committed_oid = committed.get(&name).map(|(oid, _)| oid);
                if working_oid.as_ref() != committed_oid {
                    return Err(GraphError::conflict(
                        Code::ConfigInvalid,
                        format!(
                            "{path} has uncommitted changes in the graph checkout; nothing was \
                             written"
                        ),
                    )
                    .with_hint(format!(
                        "restore {path} or run `{BIN} context render` first"
                    )));
                }
            }
        } else if !allow_dirty_generated
            && committed
                .get(&name)
                .is_some_and(|(_, generated)| *generated)
        {
            return Err(GraphError::conflict(
                Code::ConfigInvalid,
                format!(
                    "{path} was deleted in the graph checkout without committing; nothing was \
                     written"
                ),
            )
            .with_hint(format!(
                "restore {path} or run `{BIN} context render` first"
            )));
        }
        let new = desired.get(&name).cloned();
        let commit = to_commit.contains(&name);
        if commit || new != old {
            edits.push(Edit {
                path,
                old,
                new,
                commit,
            });
        }
    }
    Ok(edits)
}

/// Commit or repair generated `.mdkg/context/*.md` files strictly through
/// `config::set::run` (under the graph writer lock, index cleanliness check,
/// and coordinator leases). Never writes worker `AGENTS.md` here — that is
/// projected separately under `block_lock`.
pub(super) fn publish_docs(call: &Call, plan: &render::Planned) -> Result<Report<()>, GraphError> {
    if plan.doc_edits.is_empty() {
        return Ok(Report::ok(()));
    }
    let now = today(call.clock().now_ms);
    let files = |at: &At<'_>, repo: &crate::leases::repo::Repo, config: &Value| {
        let graph_ref = repo.mode.as_ref().map(|m| m.graph.name.as_str());
        if at.commit != plan.commit
            || graph_ref != plan.graph_ref.as_deref()
            || (graph_ref.is_none() && repo.root != plan.graph_folder)
        {
            return Err(moved());
        }
        // F13: Recompute `scoped::edits` under the graph writer lock so any
        // hand-written file or working-tree change that appeared after pre-lock
        // planning is caught by the GENERATED_MARKER guard or fails with moved().
        let session = session(config)?;
        let index = index_at(
            at.top,
            at.commit,
            at.graph_root,
            mdkg_graph::committed::DEFAULT_DIR,
        )?;
        let working = repo.mode.is_none().then_some(repo.root.as_path());
        let fresh = edits(at, working, &index, session.as_ref(), now, true)?;
        if fresh != plan.doc_edits {
            return Err(moved());
        }
        Ok(fresh)
    };
    let computed = Computed {
        message: "Render scoped session context".into(),
        value: None,
        files: Some(&files),
    };
    let report = crate::leases::graph::with_native_writer(&call.inputs, || {
        crate::config::set::run(call, KEY, &Change::Compute(&computed), false)
    });
    Ok(Report {
        data: report.data.map(|_| ()),
        diagnostics: report.diagnostics,
        failure: report.failure,
        busy: report.busy,
    })
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PruneRequest {
    /// For pruning `human:*` ruling pins: the person's words, recorded by
    /// their coordinator outside every agent's turn. Without it, prunable
    /// `human:*` pins are skipped with a `context.not_ruled` warning.
    #[serde(default)]
    pub ruling: Option<String>,
}

/// Why a pin is eligible for `context prune`: expired (`until < today` UTC),
/// accepted-superseded, or missing node.
fn prune_reason(index: &Index, pin: &Pin, now: i64) -> Option<&'static str> {
    if !in_force(pin, now) {
        Some("expired")
    } else {
        match stale(index, &pin.id) {
            Some("superseded") => Some("superseded"),
            Some("missing") => Some("missing"),
            _ => None,
        }
    }
}

struct PrunedPlan {
    kept: Vec<Pin>,
    removed: Vec<(String, &'static str)>,
    skipped_human: Vec<Diagnostic>,
    first_not_ruled: Option<GraphError>,
    used_ruling: bool,
}

fn plan_prune(
    call: &Call,
    actor: &str,
    coordinators: &BTreeSet<String>,
    index: &Index,
    pins: &[Pin],
    ruling: Option<&str>,
    now: i64,
) -> PrunedPlan {
    let mut kept = Vec::with_capacity(pins.len());
    let mut removed = Vec::new();
    let mut skipped_human = Vec::new();
    let mut first_not_ruled = None;
    let mut used_ruling = false;
    for pin in pins {
        let Some(reason) = prune_reason(index, pin, now) else {
            kept.push(pin.clone());
            continue;
        };
        if mdkg_format::actor::has_person_prefix(&pin.by) {
            match ruled(call, actor, &pin.by, ruling, coordinators) {
                Ok(()) => {
                    used_ruling = true;
                    removed.push((pin.id.clone(), reason));
                }
                Err(err) => {
                    if first_not_ruled.is_none() {
                        first_not_ruled = Some(err);
                    }
                    kept.push(pin.clone());
                    skipped_human.push(
                        Diagnostic::warning(
                            Code::ContextNotRuled,
                            format!(
                                "skipped pruning {} ({reason}, by {}): a person's ruling pin requires \
                                 their coordinator outside turns with --ruling",
                                pin.id, pin.by
                            ),
                        )
                        .with_hint(format!(
                            "`{BIN} context prune --ruling \"<their words>\"` or `{BIN} context \
                             unpin {} --ruling \"<their words>\"`",
                            pin.id
                        )),
                    );
                }
            }
        } else {
            removed.push((pin.id.clone(), reason));
        }
    }
    PrunedPlan {
        kept,
        removed,
        skipped_human,
        first_not_ruled,
        used_ruling,
    }
}

fn check_prune_agents_markers(target: Option<&Target>) -> Result<(), GraphError> {
    if let Some(Target {
        folder,
        skipped: None,
        ..
    }) = target
    {
        let old = agents_text(folder)?;
        match agents_block(old.as_deref(), "", true) {
            Ok(_) => {}
            Err(e) if e.code() == Code::ContextNoBlock => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// `context.prune`: remove expired (`until < today` UTC), accepted-superseded,
/// and missing pins while honoring `ruled()` on `human:*` pins (refusing when
/// only unruled `human:*` pins are prunable, skipping unruled `human:*` pins
/// with `context.not_ruled` and preserving their scope docs when other pins
/// are pruned), commit `.mdkg/config.json` + `.mdkg/context/*.md` atomically
/// under the graph writer lock, and refresh `AGENTS.md` when active.
pub(super) fn prune(call: &Call, req: &PruneRequest) -> Result<Report<ChangeData>, GraphError> {
    let actor = actor_of(call)?;
    crate::actor::check_actor(&actor)?;
    let snapshot = committed_graph(call)?;
    let Some(before_session) = session(&snapshot.config)? else {
        return Ok(Report::ok(ChangeData {
            pin: None,
            config: None,
            text: String::new(),
            agents_md: None,
        }));
    };
    let now = today(call.clock().now_ms);
    let preview = plan_prune(
        call,
        &actor,
        &snapshot.coordinators,
        &snapshot.index,
        &before_session.pins,
        req.ruling.as_deref(),
        now,
    );
    let target = block_target(call, &snapshot.config, &snapshot.graph_root)?;
    // F2: Validate AGENTS.md markers BEFORE committing so a malformed block
    // refuses cleanly without landing a partial commit.
    check_prune_agents_markers(target.as_ref())?;
    // F5 / N3: When every prunable pin is a `human:*` pin lacking `ruled()`
    // authority, refuse without committing or deleting its scope docs.
    if preview.removed.is_empty() {
        if let Some(err) = preview.first_not_ruled {
            return Err(err);
        }
        let (render, agents_md) = project_prune(call, target)?;
        let diags = warnings(&render);
        let mut report = Report::ok(ChangeData {
            pin: None,
            config: None,
            text: render.text,
            agents_md,
        });
        report.diagnostics = diags;
        return Ok(report);
    }
    let summary: Vec<String> = preview
        .removed
        .iter()
        .map(|(id, why)| format!("{id} ({why})"))
        .collect();
    let mut message = format!("context prune: {}", summary.join(", "));
    if preview.used_ruling {
        message = with_ruling(message, req.ruling.as_deref());
    }
    let skipped_cell = RefCell::new(preview.skipped_human);
    let pruned_any_cell = std::cell::Cell::new(false);
    let value = |at: &At<'_>, config: &Value| {
        let mut session = session(config)?.ok_or_else(|| invalid("context.session disappeared"))?;
        let index = index_at(
            at.top,
            at.commit,
            at.graph_root,
            mdkg_graph::committed::DEFAULT_DIR,
        )?;
        let planned = plan_prune(
            call,
            &actor,
            &snapshot.coordinators,
            &index,
            &session.pins,
            req.ruling.as_deref(),
            now,
        );
        let target_now = block_target(call, config, at.graph_root)?;
        check_prune_agents_markers(target_now.as_ref())?;
        if planned.removed.is_empty()
            && let Some(err) = planned.first_not_ruled
        {
            return Err(err);
        }
        let changed = !planned.removed.is_empty();
        pruned_any_cell.set(changed);
        session.pins = planned.kept;
        *skipped_cell.borrow_mut() = planned.skipped_human;
        Ok(if changed {
            json!({ "session": session })
        } else {
            config[KEY].clone()
        })
    };
    let files = |at: &At<'_>, repo: &crate::leases::repo::Repo, config: &Value| {
        if !pruned_any_cell.get() {
            return Ok(Vec::new());
        }
        let session = session(config)?;
        let index = index_at(
            at.top,
            at.commit,
            at.graph_root,
            mdkg_graph::committed::DEFAULT_DIR,
        )?;
        let working = repo.mode.is_none().then_some(repo.root.as_path());
        edits(at, working, &index, session.as_ref(), now, false)
    };
    let computed = Computed {
        message,
        value: Some(&value),
        files: Some(&files),
    };
    let set = crate::leases::graph::with_native_writer(&call.inputs, || {
        crate::config::set::run(call, KEY, &Change::Compute(&computed), false)
    });
    let mut diagnostics = set.diagnostics;
    diagnostics.extend(skipped_cell.into_inner());
    let (Some(config_data), None) = (set.data, set.failure) else {
        return Ok(Report {
            data: None,
            diagnostics,
            failure: set.failure,
            busy: set.busy,
        });
    };
    let config = config_data.commit.is_some().then_some(config_data);
    let projected = project_prune(call, target).map_err(|e| {
        match config.as_ref().and_then(|c| c.commit.as_ref()) {
            Some(commit) => e.with_hint(format!(
                "the prune commit landed ({commit}); `{BIN} context render` refreshes {AGENTS_MD}"
            )),
            None => e,
        }
    });
    let (render, agents_md) = match projected {
        Ok(projected) => projected,
        Err(e) => {
            let mut report = crate::op::failed(e);
            diagnostics.append(&mut report.diagnostics);
            report.diagnostics = diagnostics;
            return Ok(report);
        }
    };
    diagnostics.extend(warnings(&render));
    let mut report = Report::ok(ChangeData {
        pin: None,
        config,
        text: render.text,
        agents_md,
    });
    report.diagnostics = diagnostics;
    Ok(report)
}

/// Project `AGENTS.md` after `prune` under `block_lock`: refreshes only
/// existing blocks (never creates a new block where markers are absent) and
/// warns without refusing on oversize.
fn project_prune(
    call: &Call,
    target: Option<Target>,
) -> Result<(Render, Option<AgentsMd>), GraphError> {
    let _lock = match &target {
        Some(Target {
            top, skipped: None, ..
        }) => Some(block_lock(top)?),
        _ => None,
    };
    let snapshot = committed_graph(call)?;
    let Some(mut render) = render_of(&snapshot, call.clock().now_ms)? else {
        return Ok((empty_render(), None));
    };
    let Some(target) = target else {
        return Ok((render, None));
    };
    if let Some(reason) = target.skipped {
        return Ok((
            render,
            Some(AgentsMd {
                path: target.path,
                action: "skipped".into(),
                reason: Some(reason),
            }),
        ));
    }
    let old = agents_text(&target.folder)?;
    let new = match agents_block(old.as_deref(), &render.text, true) {
        Ok(new) => new,
        Err(e) if e.code() == Code::ContextNoBlock => {
            return Ok((
                render,
                Some(AgentsMd {
                    path: target.path,
                    action: "skipped".into(),
                    reason: Some(format!("{AGENTS_MD} has no mdkg:context block")),
                }),
            ));
        }
        Err(e) => return Err(e),
    };
    warn_total(&mut render, new.len());
    let action = if old.as_ref() == Some(&new) {
        "unchanged"
    } else {
        crate::record::edits::atomic_write(&target.folder.join(AGENTS_MD), new.as_bytes())
            .map_err(|e| {
                GraphError::failure(Code::IoWriteFailed, format!("can't write {AGENTS_MD}: {e}"))
            })?;
        "updated"
    };
    Ok((
        render,
        Some(AgentsMd {
            path: target.path,
            action: action.into(),
            reason: None,
        }),
    ))
}
