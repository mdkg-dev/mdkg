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
/// scope. Colonized tags (`tag:team:docs`) encode internal `:` as `~`
/// (`tag-team~docs.md`), preserving backward compatibility for uncolonized
/// scopes (`tag-web.md`, `orchestrator.md`, `repo-mdkg.md`) without colliding
/// with `tag:team-docs` (`tag-team-docs.md`).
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

/// Validated registered graph checkout identity resolved in-process from a
/// `checkout:worktrees/<admin>/HEAD@…` authority source, with planning-time
/// `(dev, ino)` directory identities captured before any redirected write.
pub(super) struct RegisteredCheckout {
    pub(super) top: PathBuf,
    pub(super) common: PathBuf,
    pub(super) common_id: crate::config::set::DirId,
    pub(super) git_dir: PathBuf,
    pub(super) git_dir_id: crate::config::set::DirId,
    pub(super) admin: String,
}

fn same_folder(a: &Path, b: &Path) -> bool {
    a == b
        || std::fs::canonicalize(a)
            .ok()
            .is_some_and(|ca| std::fs::canonicalize(b).ok() == Some(ca))
}

fn plain_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn same_plain_dir(a: &Path, b: &Path) -> bool {
    let Ok(ma) = fs::symlink_metadata(a) else {
        return false;
    };
    let Ok(mb) = fs::symlink_metadata(b) else {
        return false;
    };
    if !ma.is_dir() || !mb.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (ma.dev(), ma.ino()) == (mb.dev(), mb.ino())
    }
    #[cfg(not(unix))]
    {
        same_folder(a, b)
    }
}

/// Step lexically from `base` through `raw` (preserving relative `..` pointers
/// like Git's `worktree.useRelativePaths`), rejecting any symlink along any
/// traversed directory component. When `expect_file` is `true`, the final
/// component is left for regular-file inspection; otherwise every component
/// must be a plain directory.
fn resolve_plain_path(base: &Path, raw: &str, expect_file: bool) -> Option<PathBuf> {
    use std::path::Component;
    let raw_path = Path::new(raw);
    let mut cur = if raw_path.is_absolute() {
        PathBuf::new()
    } else {
        base.to_path_buf()
    };
    let comps: Vec<_> = raw_path.components().collect();
    if comps.is_empty() {
        return None;
    }
    for (i, comp) in comps.iter().enumerate() {
        let is_last = i + 1 == comps.len();
        match comp {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !plain_dir(&cur) || !cur.pop() {
                    return None;
                }
            }
            Component::Normal(seg) => {
                cur.push(seg);
                let is_final_file = expect_file && is_last;
                if !is_final_file && !plain_dir(&cur) {
                    return None;
                }
            }
        }
    }
    let dir_to_check = if expect_file {
        cur.parent()?
    } else {
        cur.as_path()
    };
    for ancestor in dir_to_check.ancestors() {
        if !ancestor.as_os_str().is_empty() && !plain_dir(ancestor) {
            return None;
        }
    }
    Some(cur)
}

/// Resolve the registered graph checkout named by a checkout-mode authority
/// `source` (`checkout:worktrees/<admin>/HEAD@…`), enforcing the same
/// ancestor no-symlink and worktree repository identity checks as install's
/// validator while staying strictly in-process. Returns `Ok(None)` for ref
/// mode or unregistered `checkout:HEAD@…`, and fails closed on malformed
/// sources, symlinked ancestors, or missing/mismatched worktrees.
pub(super) fn registered_checkout_for_source(
    top: &Path,
    source: &str,
) -> Result<Option<RegisteredCheckout>, GraphError> {
    let Some((name, _)) = source
        .strip_prefix("checkout:")
        .and_then(|s| s.rsplit_once('@'))
    else {
        return Ok(None);
    };
    if name == "HEAD" {
        return Ok(None);
    }
    let Some(admin) = name
        .strip_prefix("worktrees/")
        .and_then(|n| n.strip_suffix("/HEAD"))
    else {
        return Err(crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            format!("unexpected checkout authority source {source:?}"),
        ));
    };
    if admin.is_empty() || admin.contains(['/', '\\']) || admin == "." || admin == ".." {
        return Err(crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            format!("a graph checkout source names no valid worktree ({admin:?})"),
        ));
    }
    let caller = mdkg_git::checked_worktree(top).map_err(|e| {
        GraphError::failure(
            Code::ConfigUnreadable,
            format!("can't check the checkout: {e}"),
        )
    })?;
    let gone = || {
        crate::leases::graph::graph_error(
            "graph.ref_missing",
            format!("the registered graph checkout {admin} is gone; run `{BIN} doctor`"),
        )
    };
    let worktrees_dir = caller.common.join("worktrees");
    let admin_dir = worktrees_dir.join(admin);
    if !plain_dir(&worktrees_dir) || !plain_dir(&admin_dir) {
        return Err(crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            format!("registered worktree admin {admin:?} must be a plain folder"),
        ));
    }
    let read_plain = |p: &Path| -> Option<String> {
        let meta = fs::symlink_metadata(p).ok()?;
        if !meta.is_file() {
            return None;
        }
        mdkg_git::read_small(p)
            .ok()
            .map(|s| s.trim_end_matches(['\n', '\r']).to_owned())
    };
    let gitdir = read_plain(&admin_dir.join("gitdir")).ok_or_else(gone)?;
    let dot_git = resolve_plain_path(&admin_dir, &gitdir, true).ok_or_else(|| {
        crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            format!("registered worktree {admin:?} points through a symlink or invalid path"),
        )
    })?;
    if dot_git.file_name().is_none_or(|n| n != ".git") {
        return Err(gone());
    }
    let target = dot_git.parent().ok_or_else(gone)?;
    let back = read_plain(&dot_git).ok_or_else(gone)?;
    let back = back.strip_prefix("gitdir: ").ok_or_else(gone)?;
    let resolved_back = resolve_plain_path(target, back, false).ok_or_else(gone)?;
    if !same_plain_dir(&resolved_back, &admin_dir) {
        return Err(gone());
    }
    let checked = mdkg_git::check_worktree_with_trust(
        target,
        &mdkg_git::WorktreeTrust {
            common: Some(caller.common.clone()),
            worktree: Some(target.to_path_buf()),
        },
    )
    .map_err(|e| {
        crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            format!("worktree {admin} does not match its registration: {e}"),
        )
    })?;
    if !same_plain_dir(&checked.common, &caller.common)
        || !same_plain_dir(&checked.git_dir, &admin_dir)
        || checked.git_dir.file_name().and_then(|n| n.to_str()) != Some(admin)
    {
        return Err(crate::leases::graph::graph_error(
            "graph.identity_mismatch",
            "the record points at a different worktree admin directory",
        ));
    }
    let common_id = crate::config::set::DirId::of_plain_dir(&caller.common).ok_or_else(gone)?;
    let git_dir_id = crate::config::set::DirId::of_plain_dir(&checked.git_dir).ok_or_else(gone)?;
    Ok(Some(RegisteredCheckout {
        top: checked.top,
        common: caller.common,
        common_id,
        git_dir: checked.git_dir,
        git_dir_id,
        admin: admin.to_owned(),
    }))
}

/// Commit or repair generated `.mdkg/context/*.md` files strictly through
/// `config::set::run_at` (under the graph writer lock, index cleanliness check,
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
            || (graph_ref.is_none() && !same_folder(&repo.root, &plan.graph_folder))
        {
            return Err(moved());
        }
        // Recompute `scoped::edits` under the graph writer lock so any
        // hand-written file or working-tree change that appeared after
        // pre-lock planning is caught by the GENERATED_MARKER guard or fails
        // with moved().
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
        trailers: Vec::new(),
        meta: None,
        exact_parent: false,
        value: None,
        files: Some(&files),
    };
    // Only redirect when repairing a registered graph worktree DIFFERENT from
    // the caller's checkout; unregistered checkouts (including `--separate-git-dir`)
    // and in-worktree calls stay on the ordinary `config::set::run` path.
    let redirect = if plan.graph_ref.is_none()
        && let Some(reg) = &plan.registered_graph
        && !same_folder(call.folder(), &plan.graph_folder)
    {
        let root_id = plan.graph_folder_id.clone().ok_or_else(|| {
            crate::leases::graph::graph_error(
                "graph.identity_mismatch",
                "missing planned graph folder identity for redirected render",
            )
        })?;
        let actor = actor_of(call)?;
        Some(crate::config::set::Redirect {
            root: plan.graph_folder.clone(),
            root_id,
            common_dir: reg.common.clone(),
            common_id: reg.common_id.clone(),
            git_dir: reg.git_dir.clone(),
            git_dir_id: reg.git_dir_id.clone(),
            admin: reg.admin.clone(),
            actor,
        })
    } else {
        None
    };
    let report = crate::leases::graph::with_native_writer(&call.inputs, || {
        crate::config::set::run_at(
            call,
            redirect.as_ref(),
            KEY,
            &Change::Compute(&computed),
            false,
        )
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
    prune_with(call, req, || {})
}

fn prune_with(
    call: &Call,
    req: &PruneRequest,
    before_lock: impl FnOnce(),
) -> Result<Report<ChangeData>, GraphError> {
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
    // Validate AGENTS.md markers BEFORE committing so a malformed block
    // refuses cleanly without landing a partial commit.
    check_prune_agents_markers(target.as_ref())?;
    // When every prunable pin is a `human:*` pin lacking `ruled()` authority,
    // refuse without committing or deleting its scope docs.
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
    let format_prune_meta = |plan: &PrunedPlan| {
        let summary: Vec<String> = plan
            .removed
            .iter()
            .map(|(id, why)| format!("{id} ({why})"))
            .collect();
        let message = format!("context prune: {}", summary.join(", "));
        let trailers = if plan.used_ruling {
            ruling_trailers(req.ruling.as_deref())
        } else {
            Vec::new()
        };
        (message, trailers)
    };
    let meta_cell = RefCell::new(format_prune_meta(&preview));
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
        let locked_coordinators = coordinators_at(at)?;
        let planned = plan_prune(
            call,
            &actor,
            &locked_coordinators,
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
        if changed {
            *meta_cell.borrow_mut() = format_prune_meta(&planned);
        }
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
    let commit_meta = || meta_cell.borrow().clone();
    let computed = Computed {
        message: String::new(),
        trailers: Vec::new(),
        meta: Some(&commit_meta),
        exact_parent: true,
        value: Some(&value),
        files: Some(&files),
    };
    before_lock();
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

#[cfg(test)]
mod prune_lock_tests {
    use super::*;
    use std::process::Command;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn locked_prune_rechecks_coordinators_at_locked_tip_when_authority_is_revoked() {
        let base = fs::canonicalize(std::env::temp_dir())
            .expect("tmp")
            .join(format!("mdkg-prune-coord-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(&base).expect("mkdir");
        let _tmp = TempDir(base.clone());
        let repo = base.join("repo");
        fs::create_dir_all(&repo).expect("repo");

        let git = |args: &[&str]| -> String {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let put_on_ref = |graph_ref: &str, rel: &str, body: &str| {
            use std::io::Write as _;
            let git_in = |index: Option<&Path>, args: &[&str], input: Option<&str>| {
                let mut cmd = Command::new("git");
                cmd.arg("-C")
                    .arg(&repo)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .args(args);
                if let Some(idx) = index {
                    cmd.env("GIT_INDEX_FILE", idx);
                }
                let mut child = cmd
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .expect("git");
                child
                    .stdin
                    .take()
                    .expect("stdin")
                    .write_all(input.unwrap_or_default().as_bytes())
                    .expect("write");
                let out = child.wait_with_output().expect("out");
                assert!(
                    out.status.success(),
                    "git {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8_lossy(&out.stdout).trim().to_owned()
            };
            let blob = git_in(None, &["hash-object", "-w", "--stdin"], Some(body));
            let tip = git(&["rev-parse", graph_ref]);
            let idx = base.join("ref-idx");
            git_in(Some(&idx), &["read-tree", &tip], None);
            let entry = format!("100644,{blob},{rel}");
            git_in(
                Some(&idx),
                &["update-index", "--add", "--cacheinfo", &entry],
                None,
            );
            let tree = git_in(Some(&idx), &["write-tree"], None);
            let commit = git(&["commit-tree", &tree, "-p", &tip, "-m", "seed"]);
            git(&["update-ref", graph_ref, &commit, &tip]);
        };

        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.name", "Prune Coord Test"]);
        git(&["config", "user.email", "prune@example.invalid"]);
        fs::write(repo.join("README.md"), "hi\n").expect("readme");
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "code"]);

        let graph_ref = "refs/heads/mdkg-workspace";
        git(&["config", "mdkg.graph.ref", graph_ref]);

        // Clock at 2026-11-24T12:00:00Z for init/pin, then 2026-11-26 for prune.
        let kernel_day0 = crate::Kernel::new(crate::Options {
            clock: || 1_795_521_600_000,
            ..crate::Options::default()
        });
        let lead_caller = crate::Caller {
            actor: Some("lead".to_owned()),
            cwd: Some(repo.clone()),
            mark: None,
            ..crate::Caller::this_process()
        };
        let mut call0 = kernel_day0
            .at(&repo, crate::OpenOptions::default())
            .expect("at")
            .call_as(lead_caller.clone(), None)
            .expect("call");
        call0.inputs.git_config_files = Some(Vec::new());
        let init_rep = call0.run(
            "graph.init",
            &crate::Request {
                op: "graph.init",
                body: json!({ "work": "shared" }),
            },
        );
        assert_eq!(init_rep.failure, None, "{:?}", init_rep.diagnostics);

        let a = "dec-01920f4d-0000-7000-8000-0000000000a1";
        let b = "dec-01920f4d-0000-7000-8000-0000000000a2";
        for (id, title) in [(a, "Human rule"), (b, "Agent rule")] {
            put_on_ref(
                graph_ref,
                &format!(".mdkg/design/{id}.md"),
                &format!(
                    "---\nid: {id}\ntype: dec\ntitle: {title}\nstatus: accepted\ncreated: 2026-11-20\nupdated: 2026-11-20\n---\n\n# {title}\n"
                ),
            );
        }
        put_on_ref(
            graph_ref,
            ".mdkg/agents/worker.json",
            r#"{"schema":"mdkg.agent.v1","harness":"codex","role":"worker","reports_to":"lead","mode":"auto"}"#,
        );

        let pin_a = call0.run(
            "context.pin",
            &crate::Request {
                op: "context.pin",
                body: json!({
                    "id": a,
                    "by": "human:alice",
                    "until": "2026-11-25",
                    "ruling": "Temporary human rule."
                }),
            },
        );
        assert_eq!(pin_a.failure, None, "{:?}", pin_a.diagnostics);
        let pin_b = call0.run(
            "context.pin",
            &crate::Request {
                op: "context.pin",
                body: json!({
                    "id": b,
                    "by": "orchestrator",
                    "until": "2026-11-25"
                }),
            },
        );
        assert_eq!(pin_b.failure, None, "{:?}", pin_b.diagnostics);

        // Two days later: both A (human) and B (agent) are expired.
        // Between preview (where `lead` is still coordinator) and lock acquisition,
        // revoke `lead`'s coordinator edge on the graph ref!
        let kernel_later = crate::Kernel::new(crate::Options {
            clock: || 1_795_651_200_000,
            ..crate::Options::default()
        });
        let mut call_later = kernel_later
            .at(&repo, crate::OpenOptions::default())
            .expect("at")
            .call_as(lead_caller, None)
            .expect("call");
        call_later.inputs.git_config_files = Some(Vec::new());

        let report = prune_with(
            &call_later,
            &PruneRequest {
                ruling: Some("Drop expired rules.".to_owned()),
            },
            || {
                put_on_ref(
                    graph_ref,
                    ".mdkg/agents/worker.json",
                    r#"{"schema":"mdkg.agent.v1","harness":"codex","role":"worker","reports_to":"other","mode":"auto"}"#,
                );
            },
        )
        .expect("prune_with ok");
        assert_eq!(report.failure, None, "{:?}", report.diagnostics);
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.code == Code::ContextNotRuled),
            "expected context.not_ruled warning for skipped human pin: {:?}",
            report.diagnostics
        );
        let data = report.data.expect("change data");
        let commit = data
            .config
            .expect("config commit")
            .commit
            .expect("commit sha");
        let ruling_trailer = git(&[
            "log",
            "-1",
            "--format=%(trailers:key=Ruling,valueonly,unfold)",
            &commit,
        ]);
        assert!(
            ruling_trailer.is_empty(),
            "no human pin was pruned, so Ruling trailer must be omitted: {ruling_trailer}"
        );
        let cfg_text = git(&["show", &format!("{graph_ref}:.mdkg/config.json")]);
        assert!(
            cfg_text.contains(a),
            "human pin A must be retained when coordinator authority was revoked before lock: {cfg_text}"
        );
        assert!(
            !cfg_text.contains(b),
            "agent pin B should still be pruned: {cfg_text}"
        );
    }
}
