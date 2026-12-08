//! Fail-closed verification of migration journal commit references and Git
//! tree objects against the approved plan before resume, reapply, or rollback.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use mdkg_format::{Code, Digest};
use mdkg_graph::GraphError;

use super::apply::{self, Folder, Journal, Stage, swapped};
use super::gitops;
use super::plan::{Action, FileChange, Plan};
use crate::migration_fs::{inventory, partial_of};
use crate::store::git_error;

fn step_failed(message: impl Into<String>) -> GraphError {
    GraphError::failure(Code::MigrateStepFailed, message)
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
}

fn same_raw_path(actual: &Path, expected: &Path) -> bool {
    actual.as_os_str() == expected.as_os_str()
}

/// Reads a regular file without following a symbolic link at the leaf.
#[cfg(unix)]
pub fn read_regular_no_follow(path: &Path) -> io::Result<Vec<u8>> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read as _;

    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let mut file = fs::File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Reads a regular file without following a symbolic link at the leaf.
#[cfg(not(unix))]
pub fn read_regular_no_follow(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is a symbolic link or not a regular file",
        ));
    }
    fs::read(path)
}

/// Returns whether `plan` is a canonical `sha256:<64 lowercase hex>` digest.
pub fn is_valid_plan_hash(plan: &str) -> bool {
    let Some(hex) = plan.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a journal folder's `rel_prefix` (e.g. `.mdkg/` or `aux/.mdkg/`),
/// returning the path without its trailing slash.
pub fn clean_rel_prefix(rel_prefix: &str) -> Result<&str, GraphError> {
    let Some(trimmed) = rel_prefix.strip_suffix('/') else {
        return Err(step_failed(format!(
            "the migration journal folder prefix {rel_prefix:?} must end with '/'"
        )));
    };
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(step_failed(format!(
            "the migration journal folder prefix {rel_prefix:?} is invalid"
        )));
    }
    let mut comps = Path::new(trimmed).components();
    let mut count = 0usize;
    for comp in &mut comps {
        if !matches!(comp, Component::Normal(_)) {
            return Err(step_failed(format!(
                "the migration journal folder prefix {rel_prefix:?} contains traversal or root components"
            )));
        }
        count += 1;
    }
    if count == 0 {
        return Err(step_failed(format!(
            "the migration journal folder prefix {rel_prefix:?} is empty"
        )));
    }
    Ok(trimmed)
}

fn check_no_symlink_components(top: &Path, rel: &str) -> Result<(), GraphError> {
    let mut cur = top.to_path_buf();
    for comp in Path::new(rel).components() {
        cur.push(comp);
        if is_symlink(&cur) {
            return Err(step_failed(format!(
                "the migration path {} is a symbolic link",
                cur.display()
            )));
        }
    }
    Ok(())
}

/// Walks every directory component from trusted `base` down to `target`,
/// requiring exact raw path equality and refusing any symbolic link or
/// non-directory along the chain.
fn verify_dir_chain_under(base: &Path, target: &Path) -> Result<(), GraphError> {
    let Ok(rel) = target.strip_prefix(base) else {
        return Err(step_failed(format!(
            "the migration path {} lies outside {}",
            target.display(),
            base.display()
        )));
    };
    if !same_raw_path(target, &base.join(rel)) {
        return Err(step_failed(format!(
            "the migration path {} is not in canonical form under {}",
            target.display(),
            base.display()
        )));
    }
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(step_failed(format!(
                "the migration path {} contains non-normal components",
                target.display()
            )));
        }
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(step_failed(format!(
                    "the migration path {} is a symbolic link",
                    cur.display()
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(step_failed(format!(
                    "the migration path {} is not a directory",
                    cur.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(step_failed(format!("inspecting {}: {e}", cur.display())));
            }
        }
    }
    Ok(())
}

/// Verifies the worktree's migration root from the trusted Git common
/// directory down to `folder_root` (plus `lock` and `journal.json` leaves)
/// before taking the lock or reading journal files.
pub fn verify_migration_root(top: &Path, folder_root: &Path) -> Result<(), GraphError> {
    let common = mdkg_coord_sqlite::git::common_dir(top).map_err(git_error)?;
    verify_dir_chain_under(&common, folder_root)?;
    for leaf in ["lock", "journal.json"] {
        let p = folder_root.join(leaf);
        if is_symlink(&p) {
            return Err(step_failed(format!(
                "the migration file {} is a symbolic link",
                p.display()
            )));
        }
    }
    Ok(())
}

/// Derives and verifies the per-plan migration folder under `folder_root`
/// from the trusted Git common directory, returning the derived path.
pub fn verify_migration_dir(
    top: &Path,
    folder_root: &Path,
    plan_hash: &str,
) -> Result<PathBuf, GraphError> {
    if !is_valid_plan_hash(plan_hash) {
        return Err(step_failed(format!(
            "the migration plan hash {plan_hash:?} is not a canonical sha256 digest"
        )));
    }
    verify_migration_root(top, folder_root)?;
    let expected = folder_root.join(apply::short(plan_hash));
    verify_dir_chain_under(folder_root, &expected)?;
    Ok(expected)
}

/// Verifies `journal.plan` and component-exact `journal.folder` against the
/// deterministic migration directory under `folder_root`, returning the
/// derived folder path to use when reading `plan.json`.
pub fn verify_journal_folder(
    top: &Path,
    folder_root: &Path,
    journal: &Journal,
) -> Result<PathBuf, GraphError> {
    let expected = verify_migration_dir(top, folder_root, &journal.plan)?;
    if !same_raw_path(&journal.folder, &expected) {
        return Err(step_failed(format!(
            "the migration journal folder {} doesn't match the expected folder {}",
            journal.folder.display(),
            expected.display()
        )));
    }
    Ok(expected)
}

/// Derives and verifies a journal folder's `graph_dir` and `staging` paths
/// from `top` and `plan_hash`, returning `(staging, staging_root)`.
pub fn verify_staging_path(
    top: &Path,
    plan_hash: &str,
    f: &Folder,
) -> Result<(PathBuf, PathBuf), GraphError> {
    if !is_valid_plan_hash(plan_hash) {
        return Err(step_failed(format!(
            "the migration plan hash {plan_hash:?} is not a canonical sha256 digest"
        )));
    }
    let trimmed = clean_rel_prefix(&f.rel_prefix)?;
    check_no_symlink_components(top, trimmed)?;
    let expected_graph = top.join(trimmed);
    if !same_raw_path(&f.graph_dir, &expected_graph) {
        return Err(step_failed(format!(
            "the migration journal graph folder {} doesn't match {}",
            f.graph_dir.display(),
            expected_graph.display()
        )));
    }
    let expected_staging = apply::staging_for(&expected_graph, plan_hash);
    if !same_raw_path(&f.staging, &expected_staging) {
        return Err(step_failed(format!(
            "the migration journal staging path {} doesn't match {}",
            f.staging.display(),
            expected_staging.display()
        )));
    }
    let Some(name) = expected_graph.file_name().and_then(|n| n.to_str()) else {
        return Err(step_failed(format!(
            "the migration graph folder {} has no valid directory name",
            expected_graph.display()
        )));
    };
    let Some(staging_root) = expected_staging.parent() else {
        return Err(step_failed(format!(
            "the migration staging path {} has no parent directory",
            expected_staging.display()
        )));
    };
    let staging_root = staging_root.to_path_buf();
    let expected_root_name = format!("{name}.migrate-{}", apply::short(plan_hash));
    if staging_root.parent() != expected_graph.parent()
        || staging_root.file_name().and_then(|n| n.to_str()) != Some(expected_root_name.as_str())
    {
        return Err(step_failed(format!(
            "the migration staging root {} doesn't match the expected sibling directory {expected_root_name}",
            staging_root.display()
        )));
    }
    for path in [
        staging_root.as_path(),
        expected_staging.as_path(),
        partial_of(&expected_staging).as_path(),
    ] {
        if is_symlink(path) {
            return Err(step_failed(format!(
                "the migration staging path {} is a symbolic link",
                path.display()
            )));
        }
    }
    Ok((expected_staging, staging_root))
}

/// Validates that `journal.snapshot` names a snapshot file created beside
/// `store` for `plan_hash`, with exact raw path spelling and no symlinks.
fn verify_snapshot_path(
    top: &Path,
    store: &Path,
    plan_hash: &str,
    snapshot: &Path,
) -> Result<(), GraphError> {
    let Some(store_dir) = store.parent() else {
        return Err(step_failed(format!(
            "the coordinator store path {} has no parent directory",
            store.display()
        )));
    };
    let Some(store_name) = store.file_name().and_then(|n| n.to_str()) else {
        return Err(step_failed(format!(
            "the coordinator store path {} has no valid filename",
            store.display()
        )));
    };
    let common = mdkg_coord_sqlite::git::common_dir(top).map_err(git_error)?;
    verify_dir_chain_under(&common, store_dir)?;
    let Some(leaf) = snapshot.file_name().and_then(|n| n.to_str()) else {
        return Err(step_failed(format!(
            "the migration store snapshot {} has no valid filename",
            snapshot.display()
        )));
    };
    let expected = store_dir.join(leaf);
    if !same_raw_path(snapshot, &expected) {
        return Err(step_failed(format!(
            "the migration store snapshot {} doesn't lie directly beside the store in {}",
            snapshot.display(),
            store_dir.display()
        )));
    }
    let prefix = format!("{store_name}.pre-");
    let short = apply::short(plan_hash);
    let valid_leaf = leaf
        .strip_prefix(&prefix)
        .and_then(|s| s.strip_suffix(".sqlite"))
        .and_then(|body| body.rsplit_once("-to-migrate-"))
        .is_some_and(|(from, tail)| {
            let from_ok = !from.is_empty()
                && from
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'));
            let tail_ok = tail == short
                || tail
                    .strip_prefix(&format!("{short}."))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            from_ok && tail_ok
        });
    if !valid_leaf {
        return Err(step_failed(format!(
            "the migration store snapshot {} doesn't match the expected snapshot name for plan {plan_hash}",
            snapshot.display()
        )));
    }
    if is_symlink(snapshot) {
        return Err(step_failed(format!(
            "the migration store snapshot {} is a symbolic link",
            snapshot.display()
        )));
    }
    Ok(())
}

/// Derives the exact graph folder prefix(es) for legacy stored plans that
/// predated `Plan::workspaces` (refusing ancestor prefixes such as `project/`).
fn legacy_graph_prefixes(plan: &Plan) -> Option<BTreeSet<String>> {
    let mut prefixes = BTreeSet::new();
    for c in &plan.files {
        if let Some(dir) = c.path.strip_suffix("config.json")
            && (dir == ".mdkg/" || dir.ends_with("/.mdkg/"))
        {
            prefixes.insert(dir.to_owned());
        }
    }
    for c in &plan.files {
        if prefixes.iter().any(|p| c.path.starts_with(p.as_str())) {
            continue;
        }
        if c.path.starts_with(".mdkg/") {
            prefixes.insert(".mdkg/".to_owned());
        } else if let Some(idx) = c.path.rfind("/.mdkg/") {
            prefixes.insert(c.path[..idx + "/.mdkg/".len()].to_owned());
        }
    }
    (!prefixes.is_empty()).then_some(prefixes)
}

/// Verifies every path recorded in `journal` against the verified checkout
/// `top`, deterministic `folder_root`, coordinator `store`, and hashed `plan`
/// before any mutation or cleanup runs.
pub fn verify_journal_paths(
    top: &Path,
    folder_root: &Path,
    store: &Path,
    plan: &Plan,
    journal: &Journal,
) -> Result<(), GraphError> {
    verify_journal_folder(top, folder_root, journal)?;
    let mut seen = BTreeSet::new();
    for (i, f) in journal.folders().iter().enumerate() {
        verify_staging_path(top, &journal.plan, f)?;
        if !seen.insert(f.rel_prefix.clone()) {
            return Err(step_failed(format!(
                "the migration journal lists folder {} more than once",
                f.rel_prefix
            )));
        }
        let copy = journal.copy_of(i);
        if is_symlink(&copy) || is_symlink(&partial_of(&copy)) {
            return Err(step_failed(format!(
                "the migration backup path {} is a symbolic link",
                copy.display()
            )));
        }
    }
    if !plan.workspaces.is_empty() {
        let planned: BTreeSet<String> = plan.workspaces.iter().map(|w| w.folder.clone()).collect();
        if seen != planned {
            return Err(step_failed(
                "the migration journal folders don't match the plan's workspaces",
            ));
        }
    } else {
        let Some(expected) = legacy_graph_prefixes(plan) else {
            return Err(step_failed(
                "the legacy migration plan names no graph folder",
            ));
        };
        if seen != expected {
            return Err(step_failed(
                "the migration journal folders don't match the legacy plan's graph folder",
            ));
        }
    }
    if let Some(snapshot) = journal.snapshot.as_deref() {
        verify_snapshot_path(top, store, &journal.plan, snapshot)?;
    }
    Ok(())
}

/// Validates that the backup copy taken at `Stage::BackedUp` still matches
/// the live graph's `before` inventory immediately before the swap so a
/// subsequent rollback cannot be bricked by an intervening edit.
pub fn verify_backup_before_swap(f: &Folder, copy: &Path, before: &str) -> Result<(), GraphError> {
    if !fs::symlink_metadata(copy).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()) {
        return Err(step_failed(format!(
            "the backup copy {} is missing or invalid",
            copy.display()
        )));
    }
    apply::refuse_links(copy, &f.rel_prefix).map_err(|e| {
        step_failed(format!(
            "the backup copy {} is invalid: {}",
            copy.display(),
            e.diagnostic.message
        ))
    })?;
    let actual = inventory(copy)
        .map_err(|e| step_failed(format!("reading the backup copy {}: {e}", copy.display())))?;
    if actual != before {
        return Err(GraphError::failure(
            Code::MigrateDirty,
            format!(
                "the graph folder {} changed since its backup copy {} was taken",
                f.rel_prefix,
                copy.display()
            ),
        )
        .with_hint(
            "undo changes made since the migration started, or undo with `migrate --rollback`",
        ));
    }
    Ok(())
}

/// Validates a rollback backup copy against the recorded pre-swap inventory,
/// the base Git commit tree, and symlink prohibitions before any filesystem
/// exchange runs. Returns the verified inventory digest.
pub fn verify_rollback_backup(
    top: &Path,
    journal: &Journal,
    f: &Folder,
    copy: &Path,
) -> Result<String, GraphError> {
    let meta = match fs::symlink_metadata(copy) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(step_failed(format!(
                "the backup copy {} is missing",
                copy.display()
            )));
        }
        Err(e) => {
            return Err(step_failed(format!(
                "reading the backup copy {}: {e}",
                copy.display()
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(step_failed(format!(
            "the backup copy {} is a symbolic link or not a directory",
            copy.display()
        )));
    }
    apply::refuse_links(copy, &f.rel_prefix).map_err(|e| {
        step_failed(format!(
            "the backup copy {} is invalid: {}",
            copy.display(),
            e.diagnostic.message
        ))
    })?;
    let Some(expected) = f.inventory.as_deref() else {
        return Err(step_failed(format!(
            "the migration journal is missing the pre-swap inventory for {}",
            f.rel_prefix
        )));
    };
    let actual = inventory(copy)
        .map_err(|e| step_failed(format!("reading the backup copy {}: {e}", copy.display())))?;
    if actual != expected {
        return Err(step_failed(format!(
            "the backup copy {} doesn't match the recorded pre-swap inventory",
            copy.display()
        )));
    }
    let mark = apply::marker(&journal.plan);
    let wrong = apply::tree_mismatches(top, &journal.base, &f.rel_prefix, copy, &mark)?;
    if !wrong.is_empty() {
        return Err(step_failed(format!(
            "the backup copy {} doesn't match base commit {}: {}",
            copy.display(),
            journal.base,
            wrong.join(", ")
        )));
    }
    Ok(actual)
}

/// Verifies `journal.base` and `journal.commit` (when present, or required by
/// `journal.stage`) against `plan` before resuming or re-applying.
pub fn verify_journal_commit(top: &Path, plan: &Plan, journal: &Journal) -> Result<(), GraphError> {
    plan.verify_contents()
        .map_err(|why| step_failed(format!("the migration plan {why}")))?;
    check_base(plan, journal)?;
    let needs_commit = matches!(
        journal.stage,
        Stage::Built | Stage::Swapped | Stage::Committed | Stage::Done
    );
    match journal.commit.as_deref() {
        Some(commit) => {
            verify_commit_matches_plan_inner(top, commit, plan, journal.rewrite_refs, true)
        }
        None if needs_commit => Err(step_failed(format!(
            "the migration journal at stage {} is missing its commit",
            journal.stage.as_str()
        ))),
        None => Ok(()),
    }
}

/// Verifies `journal.base` and `journal.commit` before rollback mutates any
/// state: refuses a missing commit whenever a stage expects one or any graph
/// folder already holds the swapped migration marker, and refuses non-OID
/// commit/base references or tampered commit objects. Tolerates damaged
/// `plan.json` forward write bodies (`content == None`) when the hashed plan
/// summary (`after` digests) is intact, still authenticating every commit blob
/// against its hashed `after` digest.
pub fn verify_rollback_journal(
    top: &Path,
    plan: &Plan,
    journal: &Journal,
) -> Result<(), GraphError> {
    for f in plan.files.iter().chain(&plan.patch) {
        match f.action {
            Action::Write => {
                if f.after.is_none() {
                    return Err(step_failed(format!(
                        "the migration plan is missing after digest for {}",
                        f.path
                    )));
                }
                if f.content.is_some() {
                    f.verify_content()
                        .map_err(|why| step_failed(format!("the migration plan {why}")))?;
                }
            }
            Action::Delete => {
                f.verify_content()
                    .map_err(|why| step_failed(format!("the migration plan {why}")))?;
            }
        }
    }
    check_base(plan, journal)?;
    let any_swapped = journal.folders().iter().any(|f| swapped(f, &journal.plan));
    let needs_commit = any_swapped
        || matches!(
            journal.stage,
            Stage::Built | Stage::Swapped | Stage::Committed | Stage::Done
        );
    match journal.commit.as_deref() {
        Some(commit) => {
            verify_commit_matches_plan_inner(top, commit, plan, journal.rewrite_refs, false)
        }
        None if needs_commit => Err(step_failed(format!(
            "the migration journal at stage {} is missing its commit; cannot safely roll back",
            journal.stage.as_str()
        ))),
        None => Ok(()),
    }
}

fn check_base(plan: &Plan, journal: &Journal) -> Result<(), GraphError> {
    if !gitops::is_full_hex_oid(&plan.base) {
        return Err(step_failed(format!(
            "the migration plan base {:?} is not a canonical full hex commit OID",
            plan.base
        )));
    }
    if !gitops::is_full_hex_oid(&journal.base) || journal.base != plan.base {
        return Err(step_failed(format!(
            "the migration journal base {} doesn't match the plan base {}",
            journal.base, plan.base
        )));
    }
    Ok(())
}

/// Verifies `commit` in O(N) without per-path argv lists:
/// - `commit` is a canonical full lowercase hex OID (never a mutable ref);
/// - `rev-list --no-walk --parents` resolves `commit` to itself with exact
///   parent list `[plan.base]`;
/// - using byte-exact `ls-tree -r -t -z` (rejecting duplicate paths and
///   covering empty subtrees), every planned write has the expected blob mode,
///   exact pre-checked byte size, and actual blob bytes hashing to `after`;
/// - every planned delete is absent;
/// - every other leaf and every subtree outside dirty ancestors matches
///   `plan.base` byte-for-byte, and no dirty ancestor is an empty subtree.
pub fn verify_commit_matches_plan_inner(
    top: &Path,
    commit: &str,
    plan: &Plan,
    rewrite_refs: bool,
    require_contents: bool,
) -> Result<(), GraphError> {
    if !gitops::is_full_hex_oid(commit) {
        return Err(step_failed(format!(
            "the migration commit {:?} is not a canonical full hex commit OID",
            commit
        )));
    }
    let (resolved, parents) = gitops::parents_of(top, commit).map_err(|e| {
        step_failed(format!(
            "the migration commit {commit} cannot be verified: {e}"
        ))
    })?;
    if resolved != commit {
        return Err(step_failed(format!(
            "the migration commit {commit} resolved to {resolved}"
        )));
    }
    if parents.len() != 1 || parents[0] != plan.base {
        return Err(step_failed(format!(
            "the migration commit {commit} has unexpected parent(s) {:?}, expected [{}]",
            parents, plan.base
        )));
    }
    let base_entries = gitops::ls_tree_raw(top, &plan.base).map_err(git_error)?;
    let commit_entries = gitops::ls_tree_raw(top, commit).map_err(git_error)?;

    let mut planned: BTreeMap<&[u8], &FileChange> = BTreeMap::new();
    let mut dirty_dirs: BTreeSet<Vec<u8>> = BTreeSet::new();
    for c in plan
        .files
        .iter()
        .chain(plan.patch.iter().filter(|_| rewrite_refs))
    {
        if planned.insert(c.path.as_bytes(), c).is_some() {
            return Err(step_failed(format!(
                "the migration plan has duplicate change for {}",
                c.path
            )));
        }
        let mut parent = c.path.as_str();
        while let Some((dir, _)) = parent.rsplit_once('/') {
            dirty_dirs.insert(dir.as_bytes().to_vec());
            parent = dir;
        }
    }

    let mut writes: Vec<(&FileChange, String, Option<usize>)> = Vec::new();
    for (&path, &c) in &planned {
        match c.action {
            Action::Delete => {
                if commit_entries.contains_key(path) {
                    return Err(step_failed(format!(
                        "the migration commit {commit} still contains deleted {}",
                        c.path
                    )));
                }
            }
            Action::Write => {
                let expected_len = if require_contents || c.content.is_some() {
                    let expected_bytes = c
                        .verify_content()
                        .map_err(|why| step_failed(format!("the migration plan {why}")))?
                        .ok_or_else(|| {
                            step_failed(format!(
                                "the migration plan is missing content for {}",
                                c.path
                            ))
                        })?;
                    Some(expected_bytes.len())
                } else {
                    if c.after.is_none() {
                        return Err(step_failed(format!(
                            "the migration plan is missing after digest for {}",
                            c.path
                        )));
                    }
                    None
                };
                let Some(entry) = commit_entries.get(path).filter(|e| e.kind == "blob") else {
                    return Err(step_failed(format!(
                        "the migration commit {commit} is missing blob {}",
                        c.path
                    )));
                };
                let expected_mode = base_entries
                    .get(path)
                    .filter(|e| e.kind == "blob")
                    .map_or("100644", |e| e.mode.as_str());
                if entry.mode != expected_mode {
                    return Err(step_failed(format!(
                        "the migration commit {commit} changed mode of {} to {}, expected {expected_mode}",
                        c.path, entry.mode
                    )));
                }
                writes.push((c, entry.oid.clone(), expected_len));
            }
        }
    }

    // Track which ancestor directories actually have at least one non-tree
    // descendant in `commit_entries` so injected empty subtrees fail closed.
    let mut populated_dirs: BTreeSet<Vec<u8>> = BTreeSet::new();
    for (path, commit_entry) in &commit_entries {
        if commit_entry.kind == "tree" {
            if dirty_dirs.contains(path) {
                if commit_entry.mode != "040000" {
                    return Err(step_failed(format!(
                        "the migration commit {commit} has invalid tree mode {} at {}",
                        commit_entry.mode,
                        String::from_utf8_lossy(path)
                    )));
                }
                continue;
            }
            if base_entries.get(path) != Some(commit_entry) {
                return Err(step_failed(format!(
                    "the migration commit {commit} has unplanned tree change at {}",
                    String::from_utf8_lossy(path)
                )));
            }
            continue;
        }
        let mut cursor = path.as_slice();
        while let Some(slash) = cursor.iter().rposition(|b| *b == b'/') {
            cursor = &cursor[..slash];
            if !populated_dirs.insert(cursor.to_vec()) {
                break;
            }
        }
        if planned.contains_key(path.as_slice()) {
            continue;
        }
        if base_entries.get(path) != Some(commit_entry) {
            return Err(step_failed(format!(
                "the migration commit {commit} has unplanned change at {}",
                String::from_utf8_lossy(path)
            )));
        }
    }

    for (path, commit_entry) in &commit_entries {
        if commit_entry.kind == "tree"
            && dirty_dirs.contains(path)
            && !populated_dirs.contains(path)
        {
            return Err(step_failed(format!(
                "the migration commit {commit} contains an unexpected empty subtree at {}",
                String::from_utf8_lossy(path)
            )));
        }
    }

    for (path, base_entry) in &base_entries {
        if base_entry.kind == "tree" {
            if dirty_dirs.contains(path) {
                continue;
            }
            if commit_entries.get(path) != Some(base_entry) {
                return Err(step_failed(format!(
                    "the migration commit {commit} unexpectedly altered tree at {}",
                    String::from_utf8_lossy(path)
                )));
            }
            continue;
        }
        if planned.contains_key(path.as_slice()) {
            continue;
        }
        if commit_entries.get(path) != Some(base_entry) {
            return Err(step_failed(format!(
                "the migration commit {commit} unexpectedly removed or altered {}",
                String::from_utf8_lossy(path)
            )));
        }
    }

    let expected: Vec<(String, Option<usize>)> = writes
        .iter()
        .map(|(_, oid, len)| (oid.clone(), *len))
        .collect();
    let blobs = gitops::read_blobs_checked(top, &expected)
        .map_err(|e| step_failed(format!("verifying blobs of migration commit {commit}: {e}")))?;
    for ((c, _, _), blob) in writes.into_iter().zip(blobs) {
        let actual = Digest::of_bytes(&blob).to_string();
        if c.after.as_deref() != Some(actual.as_str()) {
            return Err(step_failed(format!(
                "the migration commit {commit} blob for {} doesn't match its planned digest",
                c.path
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrate::plan::{History, Plan};

    fn empty_plan(files: Vec<FileChange>) -> Plan {
        Plan {
            format: 1,
            base: "a".repeat(40),
            graph_id: "0192f3a0-0000-7000-8000-000000000001".into(),
            history: History::Store,
            history_reason: String::new(),
            workspaces: Vec::new(),
            against: None,
            nodes: Vec::new(),
            files,
            patch: Vec::new(),
            records: Vec::new(),
            warnings: Vec::new(),
        }
    }

    #[test]
    fn legacy_graph_prefixes_derives_exact_graph_dir_and_rejects_ancestors() {
        let plan = empty_plan(vec![
            FileChange {
                path: "project/.mdkg/config.json".into(),
                action: Action::Write,
                before: String::new(),
                after: Some("sha256:00".into()),
                content: None,
            },
            FileChange {
                path: "project/.mdkg/work/task-1.md".into(),
                action: Action::Write,
                before: String::new(),
                after: Some("sha256:01".into()),
                content: None,
            },
        ]);
        let got = legacy_graph_prefixes(&plan).expect("exact prefix");
        assert_eq!(got, BTreeSet::from(["project/.mdkg/".to_owned()]));
        assert!(!got.contains("project/"));

        // Nested `.mdkg/` ancestor directory must never pollute derived prefix.
        let nested = empty_plan(vec![
            FileChange {
                path: "team/.mdkg/project/.mdkg/config.json".into(),
                action: Action::Write,
                before: String::new(),
                after: Some("sha256:02".into()),
                content: None,
            },
            FileChange {
                path: "team/.mdkg/project/.mdkg/work/task-1.md".into(),
                action: Action::Write,
                before: String::new(),
                after: Some("sha256:03".into()),
                content: None,
            },
        ]);
        let nested_got = legacy_graph_prefixes(&nested).expect("nested prefix");
        assert_eq!(
            nested_got,
            BTreeSet::from(["team/.mdkg/project/.mdkg/".to_owned()])
        );
        assert!(!nested_got.contains("team/.mdkg/"));

        // Unrelated nested `config.json` not directly under `.mdkg/` never pollutes prefixes.
        let with_tool_cfg = empty_plan(vec![
            FileChange {
                path: ".mdkg/config.json".into(),
                action: Action::Write,
                before: String::new(),
                after: Some("sha256:04".into()),
                content: None,
            },
            FileChange {
                path: ".mdkg/templates/tool/config.json".into(),
                action: Action::Write,
                before: String::new(),
                after: Some("sha256:05".into()),
                content: None,
            },
        ]);
        assert_eq!(
            legacy_graph_prefixes(&with_tool_cfg),
            Some(BTreeSet::from([".mdkg/".to_owned()]))
        );
        assert!(legacy_graph_prefixes(&empty_plan(Vec::new())).is_none());
    }

    #[test]
    fn raw_path_equality_rejects_trailing_dot_and_duplicate_slashes() {
        let canonical = Path::new("/tmp/migrate/abcdef123456");
        assert!(same_raw_path(canonical, canonical));
        assert!(!same_raw_path(
            Path::new("/tmp/migrate/abcdef123456/."),
            canonical
        ));
        assert!(!same_raw_path(
            Path::new("/tmp/migrate//abcdef123456"),
            canonical
        ));
        assert!(!same_raw_path(
            Path::new("/tmp/migrate/abcdef123456/"),
            canonical
        ));
    }

    #[cfg(unix)]
    #[test]
    fn read_regular_no_follow_refuses_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-verify-nofollow-{}",
            mdkg_format::Uuid7::now()
        ));
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.json");
        let link = dir.join("plan.json");
        fs::write(&target, b"{}").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_regular_no_follow(&target).is_ok());
        assert!(read_regular_no_follow(&link).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
