use std::path::{Path, PathBuf};

use mdkg_format::program::BIN;
use mdkg_graph::{GraphError, graphref};

use super::{
    Common, GRAPH, LEGACY_GRAPH, checked_out, commit_of, from_ref, git_ok, git_some, io,
    is_default_or_legacy_graph_ref, refused, short, symbolic,
};
use crate::leases::graph::graph_error;

/// `--checkout-mode`: back to 0.7.0's checkout mode in this binary. Unsets
/// `mdkg.graph.ref`; the graph ref only moved forward, so checkout mode reads
/// it as its graph ahead of main. A detached `.worktrees/graph` is reattached
/// to the graph branch when it sits at the tip and is clean. With the view
/// removed, the records naming it are unset first, and install's own graph
/// checkout path makes and registers a new one, so authority never falls back
/// to this checkout's HEAD. Rerun in checkout mode, it finishes an
/// interrupted cleanup. `main` is the branch work settles on, as the caller
/// resolves it (its `MDKG_MAIN_REF`, then `mdkg.mainRef`, then `main`).
pub fn checkout_mode(top: &Path, main: &str, dry_run: bool) -> Result<Vec<String>, GraphError> {
    let common_dir = mdkg_coord_sqlite::git::common_dir(top)
        .and_then(std::fs::canonicalize)
        .map_err(io)?;
    let common = Common {
        top: top.to_path_buf(),
        dir: common_dir.clone(),
    };
    // Resolve short settings as branches, never same-named tags.
    let full = |v: String| graphref::graph_ref_name(&v).map_err(from_ref);
    let name = common.get("mdkg.graph.ref").map(full).transpose()?;
    // The graph being rolled back: the clone's ref, or after an
    // interrupted rollback the one its identity records name.
    let recorded = name.is_none().then(|| recorded_ref(top, &common)).flatten();
    let graph = match &name {
        Some(n) => n.clone(),
        None => recorded
            .clone()
            .map(full)
            .transpose()?
            .unwrap_or_else(|| GRAPH.to_owned()),
    };
    let (gone, kept) = gone_records(top, &common, &common_dir, &graph)?;
    let mut notes = kept;
    let Some(name) = name else {
        notes.insert(0, "already in checkout mode".into());
        // There is no rollback to finish, but an explicit checkout-mode
        // install can still make a missing graph checkout.
        if gone.is_empty() && recorded.is_none() {
            if std::fs::symlink_metadata(slot(top)?).is_err() {
                let plan = mdkg_session::install::worktree::GraphPlan::inspect(top, main)
                    .map_err(mdkg_session::error::RunError::into_graph_error)?;
                notes.push(
                    plan.create(dry_run)
                        .map_err(mdkg_session::error::RunError::into_graph_error)?,
                );
            }
            return Ok(notes);
        }
        // A rollback may have created its checkout branch before updating
        // the identity records. Check both names to resume older rollbacks.
        let target = if is_default_or_legacy_graph_ref(&graph) {
            None
        } else {
            commit_of(top, &graph).and_then(|tip| {
                [GRAPH, LEGACY_GRAPH]
                    .into_iter()
                    .find(|r| commit_of(top, r).as_ref() == Some(&tip))
            })
        };
        let graph = if let Some(target) = target {
            if dry_run {
                notes.push(format!(
                    "dry run: each mdkg.graph.<id>.ref naming {graph} would name {target}"
                ));
            } else {
                let _lock = mdkg_graph::refwrite::GraphLock::exclusive(
                    &common_dir,
                    mdkg_graph::refwrite::LockMode::Local,
                )
                .map_err(|e| graph_error(e.code(), e.to_string()))?;
                retarget_records(&common, &graph, target, &mut notes)?;
            }
            target.to_owned()
        } else {
            graph
        };
        if is_default_or_legacy_graph_ref(&graph) {
            let view = slot(top)?;
            occupied(top, &common, &common_dir, &view, &graph)?;
            reattach(
                top,
                &common_dir,
                &view,
                &graph,
                commit_of(top, &graph),
                dry_run,
                &mut notes,
            )?;
        }
        return finish(
            top,
            main,
            &common,
            &common_dir,
            &graph,
            &gone,
            dry_run,
            notes,
        );
    };
    // Keep conventional branches. A custom ref gets a checkout branch
    // at its tip, and the original ref stays where it is.
    let custom = (!is_default_or_legacy_graph_ref(&name)).then_some(name.as_str());
    let graph = custom.map_or(name.as_str(), |_| GRAPH);
    let created = match &custom {
        Some(custom) => graph_branch_for(top, custom)?,
        None => None,
    };
    // Read the original ref's tip. The checkout branch may not exist yet.
    let tip = commit_of(top, &name);
    let view = slot(top)?;
    // Check that the branch can be checked out before changing modes.
    occupied(top, &common, &common_dir, &view, graph)?;
    if tip
        .as_deref()
        .and_then(|rev| super::read_blob_text(top, rev, crate::init::README_PATH))
        .is_some_and(|text| crate::init::is_stock_ref_readme(&text))
    {
        notes.push(format!(
            "{} on {graph} still contains the ref-mode guide. In checkout mode use the \
             graph checkout at `.worktrees/graph` and `{BIN} skills sync` to refresh mirrors.",
            crate::init::README_PATH
        ));
    }
    if dry_run {
        if let Some(custom) = &custom {
            if let Some(tip) = &created {
                notes.push(format!(
                    "dry run: {GRAPH} would be created at {custom}'s tip {}",
                    short(tip)
                ));
            }
            notes.push(format!(
                "dry run: each mdkg.graph.<id>.ref naming {custom} would name {GRAPH}"
            ));
        }
        notes.push("dry run: mdkg.graph.ref would be unset".into());
        reattach(top, &common_dir, &view, graph, tip, true, &mut notes)?;
        return finish(top, main, &common, &common_dir, graph, &gone, true, notes);
    }
    {
        let _lock = mdkg_graph::refwrite::GraphLock::exclusive(
            &common_dir,
            mdkg_graph::refwrite::LockMode::Local,
        )
        .map_err(|e| graph_error(e.code(), e.to_string()))?;
        if let (Some(custom), Some(tip)) = (&custom, &created) {
            // Create-only: a branch made since the check is never moved.
            git_ok(top, &["update-ref", GRAPH, tip, ""])?;
            notes.push(format!(
                "{GRAPH} created at {custom}'s tip {}: checkout mode's graph branch",
                short(tip)
            ));
        }
        // The records first: a rerun in checkout mode finds what's left.
        for key in &gone {
            common.unset(key)?;
            notes.push(format!(
                "{key} unset: its graph checkout (the view) is gone"
            ));
        }
        common.unset("mdkg.graph.ref")?;
        match &custom {
            Some(custom) => {
                notes.push(format!(
                    "mdkg.graph.ref unset: back in checkout mode on {GRAPH}; {custom} is kept \
                     and no longer moves"
                ));
                retarget_records(&common, custom, graph, &mut notes)?;
            }
            None => notes.push(format!(
                "mdkg.graph.ref unset: back in checkout mode; {graph} is kept"
            )),
        }
        // Last: a rerun in checkout mode makes this switch if it didn't
        // happen.
        reattach(top, &common_dir, &view, graph, tip, false, &mut notes)?;
    }
    finish(top, main, &common, &common_dir, graph, &[], false, notes)
}

/// Switches the managed view, a linked worktree of this repository
/// detached at the graph's commit `tip`, to its checkout branch, so install
/// registers it as the graph checkout. Anything else (another clone in the
/// slot, a branch elsewhere) is left as it is. In a dry
/// run the branch may not exist yet; a real run's sits at `tip`.
fn reattach(
    top: &Path,
    common_dir: &Path,
    view: &Path,
    graph: &str,
    tip: Option<String>,
    dry_run: bool,
    notes: &mut Vec<String>,
) -> Result<(), GraphError> {
    let branch = graph.strip_prefix("refs/heads/").unwrap_or(graph);
    // The slot itself, never a link to another worktree.
    let linked =
        |p: &Path| std::fs::symlink_metadata(p).map_or(true, |m| m.file_type().is_symlink());
    if std::fs::symlink_metadata(view).is_err() {
        return Ok(());
    }
    // The link itself: the slot, or the folder holding it.
    let link = if linked(view) {
        Some(view)
    } else {
        view.parent().filter(|p| linked(p))
    };
    if let Some(link) = link {
        // Left alone, and install refuses a link there too: say how to clear
        // it, naming the link, so `rm` removes only it.
        notes.push(format!(
            "{} is a symlink, so {} isn't the managed view: it was left alone and no graph \
             checkout is made there; remove the link itself (`rm {}`, which keeps what it \
             points to) and run `{BIN} install --checkout-mode` again",
            link.display(),
            view.display(),
            mdkg_format::shell::plain_word(&link.to_string_lossy())
        ));
        return Ok(());
    }
    let detached_at_tip = tip.is_some()
        && admin_name(common_dir, view).is_some()
        && symbolic(view, "HEAD").is_none()
        && commit_of(view, "HEAD") == tip
        && (dry_run || commit_of(top, graph) == tip);
    if !detached_at_tip {
        return Ok(());
    }
    // The view is detached, so the checked-out branch is elsewhere:
    // occupied() let it through as a registered graph checkout, which is the
    // graph checkout, and the view stays detached.
    if let Some(at) = checked_out(top, branch) {
        notes.push(format!(
            "{} stays detached: {branch} is checked out in the registered graph checkout {at}",
            view.display()
        ));
        return Ok(());
    }
    if dry_run {
        notes.push(format!(
            "dry run: {} would switch to {branch}",
            view.display()
        ));
    } else {
        git_ok(view, &["switch", "-q", branch])?;
        notes.push(format!(
            "{} is on {branch} again; `{BIN} install` registers it as the graph checkout",
            view.display()
        ));
    }
    Ok(())
}

/// Refuses, changing nothing, when the graph branch is checked out somewhere
/// other than the managed view or a registered graph checkout: checkout
/// mode's view switch, or install's new graph checkout, needs the branch.
fn occupied(
    top: &Path,
    common: &Common,
    common_dir: &Path,
    view: &Path,
    graph: &str,
) -> Result<(), GraphError> {
    let branch = graph.strip_prefix("refs/heads/").unwrap_or(graph);
    let Some(at) = checked_out(top, branch) else {
        return Ok(());
    };
    let same = matches!(
        (std::fs::canonicalize(view), std::fs::canonicalize(&at)),
        (Ok(a), Ok(b)) if a == b
    );
    // A `.worktree` record holds the checkout's admin name, not its path, so
    // a registered checkout moved with `git worktree move` still matches.
    let registered = admin_name(common_dir, Path::new(&at))
        .is_some_and(|name| worktree_keys(common).iter().any(|(_, a)| *a == name));
    if same || registered {
        return Ok(());
    }
    Err(refused(
        "graph.ref_invalid",
        format!(
            "checkout mode's graph branch {graph} is checked out at {at}, which isn't the graph \
             checkout; the rollback changed no mode or registration"
        ),
    )
    .with_hint(format!(
        "keep or commit the work in {at}, then free the branch there (`git -C {} switch \
         --detach`, or remove that worktree) and run `{BIN} install --checkout-mode` again",
        mdkg_format::shell::plain_word(&at)
    )))
}

/// The admin name (`<common>/worktrees/<name>`) of the linked worktree of
/// this repository whose top folder is `path`, or `None` for anything else:
/// another clone, the primary checkout, a plain folder.
pub(super) fn admin_name(common_dir: &Path, path: &Path) -> Option<String> {
    let out = git_some(
        path,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--git-dir",
        ],
    )?;
    let mut lines = out.lines();
    let (top, common, dir) = (lines.next()?, lines.next()?, lines.next()?);
    let canon = |p: &str| std::fs::canonicalize(p).ok();
    if canon(top)? != std::fs::canonicalize(path).ok()?
        || canon(common)? != std::fs::canonicalize(common_dir).ok()?
    {
        return None;
    }
    let dir = canon(dir)?;
    if dir.parent()? != canon(common)?.join("worktrees") {
        return None;
    }
    Some(dir.file_name()?.to_str()?.to_owned())
}

/// The commit to create the default branch at. A rerun can reuse a
/// branch already at that commit; a branch with other commits refuses.
fn graph_branch_for(top: &Path, custom: &str) -> Result<Option<String>, GraphError> {
    let tip = commit_of(top, custom).ok_or_else(|| {
        refused(
            "graph.ref_missing",
            format!("the graph ref {custom} names no commit; the rollback changed nothing"),
        )
    })?;
    match commit_of(top, GRAPH) {
        None => {
            // A branch under the default name can block creation in Git's files backend.
            let under = git_some(
                top,
                &["for-each-ref", "--format=%(refname)", &format!("{GRAPH}/")],
            )
            .unwrap_or_default();
            match under.lines().next() {
                None => Ok(Some(tip)),
                Some(first) => Err(refused(
                    "graph.ref_invalid",
                    format!(
                        "checkout mode's graph branch is {GRAPH}, which git can't create while \
                         {first} exists under it; the rollback changed nothing"
                    ),
                )
                .with_hint(format!(
                    "rename the branches under {GRAPH}/ (`git branch -m`); if one is this \
                     clone's graph ref {custom}, set `mdkg.graph.ref` and each \
                     `mdkg.graph.<id>.ref` naming it to the new name, then run `{BIN} install \
                     --checkout-mode` again; or stay in ref mode"
                ))),
            }
        }
        Some(at) if at == tip => Ok(None),
        Some(at) => {
            // Moving a branch checked out in a worktree leaves its index and
            // files at the old commit, so a later commit there could revert
            // the graph: free it first.
            let branch = GRAPH.strip_prefix("refs/heads/").unwrap_or(GRAPH);
            let free = checked_out(top, branch)
                .map(|wt| {
                    format!(
                        "{GRAPH} is checked out at {wt}: keep or commit its work there, then free \
                         the branch (`git -C {} switch --detach`) before moving it; ",
                        mdkg_format::shell::plain_word(&wt)
                    )
                })
                .unwrap_or_default();
            Err(refused(
            "graph.ref_invalid",
            format!(
                "checkout mode's graph branch is {GRAPH}, which already exists at {} while this \
                 clone's graph ref {custom} is at {}; the rollback changed no mode or \
                 registration, and ref mode keeps working",
                short(&at),
                short(&tip)
            ),
        )
        .with_hint(format!(
            "{free}inspect {branch} (`git log --oneline {tip}..{GRAPH}`) and keep or merge its \
             commits; once nothing on it is wanted, `git update-ref {GRAPH} {tip} {at}` points \
             it at the graph (refusing if it moved since), and `{BIN} install --checkout-mode` \
             runs again; or stay in ref mode"
        )))
        }
    }
}

/// Points each record naming the old ref at the checkout branch.
fn retarget_records(
    common: &Common,
    custom: &str,
    graph: &str,
    notes: &mut Vec<String>,
) -> Result<(), GraphError> {
    for (key, value) in common.records(".ref") {
        let full = graphref::graph_ref_name(&String::from_utf8_lossy(&value)).ok();
        if full.as_deref() == Some(custom) {
            common.set(&key, graph)?;
            notes.push(format!("{key} now names {graph}"));
        }
    }
    Ok(())
}

/// The rest of a rollback whose view is gone: unset `gone` (an
/// interrupted run's leftovers), then install's graph checkout path makes
/// and registers the replacement, which records every graph again.
#[allow(clippy::too_many_arguments)]
fn finish(
    top: &Path,
    main: &str,
    common: &Common,
    common_dir: &Path,
    graph: &str,
    gone: &[String],
    dry_run: bool,
    mut notes: Vec<String>,
) -> Result<Vec<String>, GraphError> {
    for key in gone {
        if dry_run {
            notes.push(format!(
                "dry run: {key} would be unset: its graph checkout (the view) is gone"
            ));
        } else {
            let _lock = mdkg_graph::refwrite::GraphLock::exclusive(
                common_dir,
                mdkg_graph::refwrite::LockMode::Local,
            )
            .map_err(|e| graph_error(e.code(), e.to_string()))?;
            common.unset(key)?;
            notes.push(format!(
                "{key} unset: its graph checkout (the view) is gone"
            ));
        }
    }
    let slot = slot(top)?;
    // A dry run counts the records it would unset as gone already, so it
    // names the replacement the real run makes.
    let unregistered = std::fs::symlink_metadata(&slot).is_err()
        && worktree_keys(common)
            .iter()
            .all(|(key, _)| dry_run && gone.contains(key));
    let branch = graph.strip_prefix("refs/heads/").unwrap_or(graph);
    if unregistered && is_default_or_legacy_graph_ref(graph) && dry_run {
        // While still in ref mode, planning would see a protected branch.
        notes.push(format!(
            "dry run: would create graph worktree: {} on {branch}, registered as the graph \
             checkout (install's own path, with its prerequisites)",
            slot.display()
        ));
    } else if unregistered && is_default_or_legacy_graph_ref(graph) {
        let plan = mdkg_session::install::worktree::GraphPlan::inspect_on_branch(top, main, branch)
            .map_err(mdkg_session::error::RunError::into_graph_error)?;
        let note = plan
            .create(dry_run)
            .map_err(mdkg_session::error::RunError::into_graph_error)?;
        notes.push(if dry_run {
            format!("dry run: {note}")
        } else {
            note
        });
    } else if unregistered {
        notes.push(format!(
            "no graph checkout is registered, and install makes one only for {GRAPH} or {LEGACY_GRAPH}, not \
             {graph}: graph reads refuse (graph.checkout_missing) until one is. To keep using \
             {graph}, go back to ref mode: `git config mdkg.graph.ref {}`, then `{BIN} \
             install --setup local`",
            mdkg_format::shell::plain_word(graph)
        ));
    }
    Ok(notes)
}

/// The managed `.worktrees/graph` slot, under the primary checkout as install
/// places it, whichever checkout runs the command.
pub(super) fn slot(top: &Path) -> Result<PathBuf, GraphError> {
    let primary = mdkg_session::install::worktree::primary_checkout(top)
        .map_err(mdkg_session::error::RunError::into_graph_error)?;
    Ok(primary
        .unwrap_or_else(|| top.to_path_buf())
        .join(".worktrees/graph"))
}

/// Prefer a partially updated custom rollback's own identity record,
/// then a record naming either supported checkout branch.
fn recorded_ref(top: &Path, common: &Common) -> Option<String> {
    let records: Vec<(String, String)> = common
        .records(".ref")
        .into_iter()
        .filter_map(|(key, value)| {
            let id = key.strip_prefix("mdkg.graph.")?.strip_suffix(".ref")?;
            Some((id.to_owned(), String::from_utf8_lossy(&value).into_owned()))
        })
        .collect();
    if records.is_empty() {
        return None;
    }
    let moved = [GRAPH, LEGACY_GRAPH].into_iter().find_map(|branch| {
        let at = commit_of(top, branch)?;
        let ids = mdkg_session::install::worktree::graph_ids_on(top, branch).unwrap_or_default();
        // Only the graph's own identity can witness a custom ref at its tip.
        records.iter().find(|(id, value)| {
            graphref::graph_ref_name(value).is_ok_and(|r| {
                !is_default_or_legacy_graph_ref(&r)
                    && ids.contains(id)
                    && commit_of(top, &r).as_ref() == Some(&at)
            })
        })
    });
    let default = records.iter().find(|(_, v)| {
        graphref::graph_ref_name(v).is_ok_and(|r| is_default_or_legacy_graph_ref(&r))
    });
    moved
        .or(default)
        .or(records.first())
        .map(|(_, v)| (*v).to_owned())
}

/// Every `mdkg.graph.<id>.worktree` record, key and value exactly as
/// stored (no trimming).
pub(super) fn worktree_keys(common: &Common) -> Vec<(String, String)> {
    common
        .records(".worktree")
        .into_iter()
        .filter_map(|(key, value)| Some((key, String::from_utf8(value).ok()?)))
        .collect()
}

/// The `.worktree` records rollback may drop: the record is the rolled-back
/// graph's (its id is committed on `graph`), and its checkout is provably
/// gone: the admin folder, or the `.git` its `gitdir` names (relative to the
/// admin folder, as git resolves it), is NotFound. Any other read error keeps
/// the record, with a repair note.
fn gone_records(
    top: &Path,
    common: &Common,
    common_dir: &Path,
    graph: &str,
) -> Result<(Vec<String>, Vec<String>), GraphError> {
    let records = worktree_keys(common);
    if records.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let ids = match commit_of(top, graph) {
        Some(_) => mdkg_session::install::worktree::graph_ids_on(top, graph)
            .map_err(mdkg_session::error::RunError::into_graph_error)?,
        None => Vec::new(),
    };
    let mut gone = Vec::new();
    let mut kept = Vec::new();
    let repair =
        |key: &str, why: String| format!("{key} kept: {why}; `{BIN} doctor --repair` checks it");
    for (key, admin) in records {
        let Some(id) = key
            .strip_prefix("mdkg.graph.")
            .and_then(|k| k.strip_suffix(".worktree"))
        else {
            continue;
        };
        if !ids.iter().any(|i| i == id) {
            continue;
        }
        let mut parts = Path::new(&admin).components();
        if !matches!(parts.next(), Some(std::path::Component::Normal(_))) || parts.next().is_some()
        {
            kept.push(repair(
                &key,
                format!("{admin:?} isn't a worktree admin name"),
            ));
            continue;
        }
        let folder = common_dir.join("worktrees").join(&admin);
        match std::fs::symlink_metadata(&folder) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                gone.push(key);
                continue;
            }
            Err(e) => {
                kept.push(repair(
                    &key,
                    format!("can't read {}: {e}", folder.display()),
                ));
                continue;
            }
            Ok(m) if !m.is_dir() => {
                kept.push(repair(&key, format!("{} isn't a folder", folder.display())));
                continue;
            }
            Ok(_) => {}
        }
        let file = folder.join("gitdir");
        let back = std::fs::symlink_metadata(&file).and_then(|m| {
            if m.is_file() && m.len() <= 1 << 20 {
                std::fs::read_to_string(&file)
            } else {
                Err(std::io::Error::other("not a plain file of at most 1 MiB"))
            }
        });
        let back = match back {
            Ok(b) => b,
            Err(e) => {
                kept.push(repair(&key, format!("can't read {}: {e}", file.display())));
                continue;
            }
        };
        let line = back.strip_suffix('\n').unwrap_or(&back);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let target = folder.join(line);
        match std::fs::symlink_metadata(&target) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => gone.push(key),
            Err(e) => kept.push(repair(
                &key,
                format!("can't read {}: {e}", target.display()),
            )),
            Ok(_) => {}
        }
    }
    Ok((gone, kept))
}
