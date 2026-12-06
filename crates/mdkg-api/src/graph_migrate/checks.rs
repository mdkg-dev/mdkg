//! Read-only config parsing, preconditions and remote planning for
//! `mdkg graph migrate-ref`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;

use mdkg_coord::{Scope, Status as LeaseStatus};
use mdkg_coord_sqlite::session::{Filter, State as SessionState};
use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::program::BIN;
use mdkg_format::shell::plain_word;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_graph::graphref::normalize_root;
use mdkg_graph::sync::guard::check_remote_ref;

use crate::leases::graph::graph_error;
use crate::store::store_error;

/// Maximum `<common>/config` bytes read for migration inspection (matches
/// `worktree.rs` and `graphref.rs`).
const CONFIG_CAP: u64 = 1 << 20;

/// Parsed snapshot of `<common>/config` without includes or global settings.
#[derive(Debug, Clone, Default)]
pub(super) struct CommonConfig {
    /// Lowercased `section.var` (preserving subsection case) -> all values.
    entries: BTreeMap<String, Vec<String>>,
}

impl CommonConfig {
    pub(super) fn read(top: &Path, common: &Path) -> Result<Self, GraphError> {
        let path = common.join("config");
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32,
            )
            .open(&path)
            .map_err(|e| {
                graph_error(
                    "graph.config_invalid",
                    format!("cannot open local Git config: {e}"),
                )
            })?;
        let meta = file.metadata().map_err(|e| {
            graph_error(
                "graph.config_invalid",
                format!("cannot inspect local Git config: {e}"),
            )
        })?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > CONFIG_CAP {
            return Err(graph_error(
                "graph.config_invalid",
                "local Git config must be a plain file with one link, at most 1 MiB",
            ));
        }
        let mut bytes = Vec::new();
        file.take(CONFIG_CAP + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                graph_error(
                    "graph.config_invalid",
                    format!("cannot read local Git config: {e}"),
                )
            })?;
        if bytes.len() as u64 > CONFIG_CAP {
            return Err(graph_error(
                "graph.config_invalid",
                "local Git config is over 1 MiB",
            ));
        }
        let listing = mdkg_git::parse_config_snapshot(top, &bytes).map_err(|e| {
            graph_error(
                "graph.config_invalid",
                format!("cannot parse local Git config: {e}"),
            )
        })?;
        let mut entries: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let mut fields = record.splitn(2, |b| *b == b'\n');
            let key = fields.next().unwrap_or_default();
            let value = fields.next().unwrap_or_default();
            let (Ok(key), Ok(value)) = (std::str::from_utf8(key), std::str::from_utf8(value))
            else {
                continue;
            };
            entries
                .entry(normalize_config_key(key))
                .or_default()
                .push(value.to_owned());
        }
        Ok(Self { entries })
    }

    pub(super) fn has(&self, key: &str) -> bool {
        self.entries
            .get(&normalize_config_key(key))
            .is_some_and(|v| !v.is_empty())
    }

    pub(super) fn single(&self, key: &str) -> Result<Option<String>, GraphError> {
        let Some(values) = self.entries.get(&normalize_config_key(key)) else {
            return Ok(None);
        };
        if values.len() > 1 {
            return Err(graph_error(
                "graph.config_invalid",
                format!("{key} has multiple values in local Git config"),
            ));
        }
        Ok(values.first().cloned())
    }

    /// All `(graph_id, raw_ref_value)` pairs from `mdkg.graph.<id>.ref`.
    pub(super) fn graph_id_refs(&self) -> Result<Vec<(String, String)>, GraphError> {
        let mut out = Vec::new();
        for (key, values) in &self.entries {
            let Some(id) = key
                .strip_prefix("mdkg.graph.")
                .and_then(|s| s.strip_suffix(".ref"))
            else {
                continue;
            };
            if id.is_empty() || id.contains('.') {
                continue;
            }
            if values.len() > 1 {
                return Err(graph_error(
                    "graph.config_invalid",
                    format!("mdkg.graph.{id}.ref has multiple values in local Git config"),
                ));
            }
            if let Some(value) = values.first() {
                out.push((id.to_owned(), value.clone()));
            }
        }
        Ok(out)
    }

    /// All `mdkg.graph.<id>.worktree` entries as `(graph_id, admin_name)`.
    pub(super) fn graph_id_worktrees(&self) -> Result<Vec<(String, String)>, GraphError> {
        let mut out = Vec::new();
        for (key, values) in &self.entries {
            let Some(id) = key
                .strip_prefix("mdkg.graph.")
                .and_then(|s| s.strip_suffix(".worktree"))
            else {
                continue;
            };
            if id.is_empty() || id.contains('.') {
                continue;
            }
            if values.len() > 1 {
                return Err(graph_error(
                    "graph.config_invalid",
                    format!("mdkg.graph.{id}.worktree has multiple values in local Git config"),
                ));
            }
            if let Some(value) = values.first() {
                out.push((id.to_owned(), value.clone()));
            }
        }
        Ok(out)
    }

    /// All repository-relative graph folder paths covered by this clone's
    /// root and registered subgraph records (F8: covers both custom `.dir`
    /// and registered `.root` subgraphs using default `.mdkg`).
    pub(super) fn graph_scope_paths(&self) -> Vec<String> {
        let mut ids = BTreeSet::new();
        for key in self.entries.keys() {
            let Some(rest) = key.strip_prefix("mdkg.graph.") else {
                continue;
            };
            for suffix in [".ref", ".root", ".dir", ".worktree"] {
                if let Some(id) = rest.strip_suffix(suffix)
                    && !id.is_empty()
                    && !id.contains('.')
                {
                    ids.insert(id.to_owned());
                }
            }
        }
        let mut paths = BTreeSet::new();
        paths.insert(".mdkg".to_owned());
        for id in ids {
            let root = self
                .entries
                .get(&format!("mdkg.graph.{id}.root"))
                .and_then(|v| v.last())
                .map(|r| normalize_root(r))
                .unwrap_or_default();
            let dir = self
                .entries
                .get(&format!("mdkg.graph.{id}.dir"))
                .and_then(|v| v.last())
                .map(|d| normalize_root(d))
                .filter(|d| !d.is_empty())
                .unwrap_or_else(|| ".mdkg".to_owned());
            let full = if root.is_empty() {
                dir
            } else {
                format!("{root}/{dir}")
            };
            paths.insert(full);
        }
        paths.into_iter().collect()
    }
}

/// Normalize section and variable name to lowercase while keeping any
/// subsection (such as a graph UUID) exact, matching Git config semantics.
pub(super) fn normalize_config_key(key: &str) -> String {
    let Some(first) = key.find('.') else {
        return key.to_ascii_lowercase();
    };
    let Some(last) = key.rfind('.') else {
        return key.to_ascii_lowercase();
    };
    if first == last {
        return key.to_ascii_lowercase();
    }
    format!(
        "{}.{}.{}",
        key[..first].to_ascii_lowercase(),
        &key[first + 1..last],
        key[last + 1..].to_ascii_lowercase()
    )
}

/// Normalize a configured graph ref the same way `graphref::full_ref` does (F3).
pub(super) fn normalize_graph_ref(raw: &str, label: &str) -> Result<String, GraphError> {
    let full = if raw.starts_with("refs/") {
        raw.to_owned()
    } else {
        format!("refs/heads/{raw}")
    };
    if !full.starts_with("refs/heads/") || !mdkg_git::check_ref_format(&full) {
        return Err(graph_error(
            "graph.ref_invalid",
            format!("{label} ({raw:?}) is not a valid branch ref under refs/heads/"),
        ));
    }
    Ok(full)
}

/// Normalize `mdkg.mainRef` the same way `mdkg_graph::graphref` does.
pub(super) fn normalize_main_ref(top: &Path, raw: &str) -> Result<String, GraphError> {
    if raw.starts_with("refs/") {
        if !mdkg_git::check_ref_format(raw) {
            return Err(graph_error(
                "graph.ref_invalid",
                format!("mdkg.mainRef {raw:?} is not a valid ref name"),
            ));
        }
        return Ok(raw.to_owned());
    }
    let local = format!("refs/heads/{raw}");
    let remote = format!("refs/remotes/{raw}");
    if !mdkg_git::check_ref_format(&local) {
        return Err(graph_error(
            "graph.ref_invalid",
            format!("mdkg.mainRef {raw:?} is not a valid ref name"),
        ));
    }
    if !mdkg_git::has_ref(top, &local) && mdkg_git::has_ref(top, &remote) {
        Ok(remote)
    } else {
        Ok(local)
    }
}

/// Validate target ref name policy (must be `refs/heads/*` and never `main`,
/// `master`, `mdkg.mainRef`, or a protected branch). Used by both fresh
/// migration and crash replay (F6).
pub(super) fn validate_target_ref_policy(
    to: &str,
    main_ref: Option<&str>,
    protected: &[String],
) -> Result<(), GraphError> {
    let Some(short) = to.strip_prefix("refs/heads/") else {
        return Err(graph_error(
            "graph.ref_invalid",
            format!("target ref {to:?} must be a full branch ref under refs/heads/"),
        ));
    };
    if short.is_empty() || !mdkg_git::check_ref_format(to) {
        return Err(graph_error(
            "graph.ref_invalid",
            format!("target ref {to:?} is not a valid branch ref name"),
        ));
    }
    let short_lower = short.to_ascii_lowercase();
    if matches!(short_lower.as_str(), "main" | "master") {
        return Err(graph_error(
            "graph.ref_invalid",
            format!("target ref {to} is a protected default code branch"),
        ));
    }
    if let Some(main) = main_ref {
        if main.eq_ignore_ascii_case(to) {
            return Err(graph_error(
                "graph.ref_invalid",
                format!("target ref {to} must differ from mdkg.mainRef ({main})"),
            ));
        }
        let main_short = match main.strip_prefix("refs/heads/") {
            Some(b) => b,
            None => main
                .strip_prefix("refs/remotes/")
                .and_then(|r| r.split_once('/'))
                .map_or(main, |(_, b)| b),
        };
        if main_short.eq_ignore_ascii_case(short) {
            return Err(graph_error(
                "graph.ref_invalid",
                format!("target ref {to} matches mdkg.mainRef branch ({main})"),
            ));
        }
    }
    if protected.iter().any(|p| p.eq_ignore_ascii_case(short)) {
        return Err(graph_error(
            "graph.ref_invalid",
            format!("target ref {to} matches a protected branch"),
        ));
    }
    Ok(())
}

/// Verify target ref does not already exist (direct or symbolic) and has no
/// loose, packed, or reftable D/F ancestor/descendant ref conflict (F9).
pub(super) fn validate_target_ref_available(
    top: &Path,
    common: &Path,
    to: &str,
) -> Result<(), GraphError> {
    if mdkg_git::ref_exists(top, to)
        .map_err(|e| graph_error("graph.git", format!("cannot check target ref {to}: {e}")))?
    {
        return Err(graph_error(
            "graph.ref_exists",
            format!("target ref {to} already exists"),
        ));
    }
    // Reject dangling symbolic refs at `to`.
    match mdkg_git::refs::ref_direct_oid(common, to) {
        Ok(None) => {}
        Ok(Some(_)) => {
            return Err(graph_error(
                "graph.ref_exists",
                format!("target ref {to} already exists"),
            ));
        }
        Err(e) => {
            return Err(graph_error(
                "graph.ref_exists",
                format!("target ref {to} is unavailable: {e}"),
            ));
        }
    }
    // Reject loose, packed, or reftable ancestor/descendant D/F namespace conflicts (F9).
    if mdkg_git::refs::ref_name_conflicts(common, to).map_err(|e| {
        graph_error(
            "graph.git",
            format!("cannot check ref namespace for {to}: {e}"),
        )
    })? {
        return Err(graph_error(
            "graph.ref_exists",
            format!(
                "target ref {to} conflicts with an existing ref namespace (directory/file conflict)"
            ),
        ));
    }
    Ok(())
}

/// Ensure no other worktree checks out `from` or `to`.
pub(super) fn check_other_worktrees(
    top: &Path,
    common: &Path,
    from: &str,
    to: &str,
    allowed_checkout: Option<&Path>,
) -> Result<(), GraphError> {
    let allowed_id = allowed_checkout
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| (m.dev(), m.ino()));
    let worktrees = mdkg_git::worktrees(top)
        .map_err(|e| graph_error("graph.git", format!("cannot list worktrees: {e}")))?;
    for wt in worktrees {
        let wt_id = fs::metadata(&wt).ok().map(|m| (m.dev(), m.ino()));
        if allowed_id.is_some() && wt_id == allowed_id {
            continue;
        }
        let head = mdkg_git::with_worktree_trust(
            &mdkg_git::WorktreeTrust {
                common: Some(common.to_path_buf()),
                worktree: Some(wt.clone()),
            },
            || mdkg_git::symbolic_ref(&wt, "HEAD"),
        )
        .map_err(|e| {
            graph_error(
                "graph.git",
                format!("cannot inspect HEAD of worktree {}: {e}", wt.display()),
            )
        })?;
        if head.as_deref() == Some(from) {
            return Err(graph_error(
                "graph.ref_invalid",
                format!(
                    "{from} is checked out in {}; switch or detach that worktree first",
                    wt.display()
                ),
            ));
        }
        if head.as_deref() == Some(to) {
            return Err(graph_error(
                "graph.ref_exists",
                format!(
                    "{to} is checked out in {}; switch or detach that worktree first",
                    wt.display()
                ),
            ));
        }
    }
    Ok(())
}

/// Check every pending-state and active-coordination blocker (`R1`, `N3`, `F2`, `F8`, `F13`).
pub(super) fn check_quiescent(
    common: &Path,
    cfg: &CommonConfig,
    now_ms: u64,
    dry_run: bool,
) -> Result<Vec<Diagnostic>, GraphError> {
    if cfg.has("mdkg.graph.migrating") {
        return Err(graph_error(
            "graph.migrating_ref",
            "mdkg.graph.migrating is set: an install migration is already in progress",
        )
        .with_hint(format!(
            "finish it with `{BIN} install` before migrating refs"
        )));
    }
    let creating = common.join("mdkg").join("graph").join("creating.json");
    if creating
        .try_exists()
        .map_err(|e| graph_error("graph.io", format!("cannot inspect creating.json: {e}")))?
    {
        return Err(graph_error(
            "graph.migrating_ref",
            "a graph creation is in progress (creating.json exists)",
        )
        .with_hint("finish the pending graph creation before migrating refs"));
    }
    let write_journal = common.join("mdkg").join("graph-write.journal");
    if write_journal.try_exists().map_err(|e| {
        graph_error(
            "graph.io",
            format!("cannot inspect graph-write.journal: {e}"),
        )
    })? {
        return Err(graph_error(
            "graph.needs_repair",
            "a graph checkout write journal (graph-write.journal) is present",
        )
        .with_hint(format!(
            "finish or repair the graph checkout before running `{BIN} graph migrate-ref`"
        )));
    }
    let pending_refs = mdkg_git::refs::list_refs_with_prefix(common, "refs/mdkg/pending/")
        .map_err(|e| graph_error("graph.git", format!("cannot list pending graph refs: {e}")))?;
    if !pending_refs.is_empty() {
        return Err(graph_error(
            "graph.write_stale",
            format!(
                "{} pending graph ref(s) exist under refs/mdkg/pending/ (first: {})",
                pending_refs.len(),
                pending_refs[0].0
            ),
        )
        .with_hint("replay or clean pending graph writes before migrating refs"));
    }
    let pending_intents = mdkg_graph::intent::pending_count_read_only(common)
        .map_err(|e| graph_error("graph.io", format!("cannot inspect pending intents: {e}")))?;
    if pending_intents > 0 {
        return Err(graph_error(
            "graph.write_stale",
            format!("{pending_intents} pending graph intent(s) remain unapplied"),
        )
        .with_hint("run a graph command to replay pending intents before migrating refs"));
    }
    check_coordinator_quiescent(common, &cfg.graph_scope_paths(), now_ms, dry_run)
}

fn check_coordinator_quiescent(
    common: &Path,
    graph_paths: &[String],
    now_ms: u64,
    dry_run: bool,
) -> Result<Vec<Diagnostic>, GraphError> {
    let store_path = mdkg_coord_sqlite::git::store_in(common);
    // In --dry-run, forbid SQLite from creating -wal/-shm side files (F2, N2).
    // On a normal quiescent clone with an idle WAL store (no -wal/-shm), warn
    // and return the preview plan without creating side files; apply still
    // re-checks strictly under locks (F13).
    let store = if dry_run {
        let (res, _) =
            mdkg_coord_sqlite::without_store_writes(|| Store::open_read_only(&store_path));
        match res {
            Ok(store) => store,
            Err(StoreError::ReadIdleWal) => {
                return Ok(vec![Diagnostic::warning(
                    Code::StoreReadIdleWal,
                    "coordinator store is an idle WAL with no -wal/-shm side files; active \
                     leases and turns were not checked in --dry-run and will be verified under \
                     locks on apply",
                )]);
            }
            Err(StoreError::ReadWouldCreate(missing)) => {
                return Ok(vec![Diagnostic::warning(
                    Code::StoreReadWouldCreate,
                    format!(
                        "coordinator store is missing {missing}; active leases and turns were not \
                         checked in --dry-run and will be verified under locks on apply"
                    ),
                )]);
            }
            Err(e) => return Err(store_error(e)),
        }
    } else {
        Store::open_read_only(&store_path).map_err(store_error)?
    };
    let Some(store) = store else {
        return Ok(Vec::new());
    };
    let state = store.coordinator().map_err(store_error)?;
    let held: Vec<String> = state
        .leases()
        .filter(|l| l.status == LeaseStatus::Active && l.deadline > now_ms)
        .filter(|l| l.node.is_some() || is_graph_lease_scope(&l.scope, graph_paths))
        .map(|l| format!("{} ({})", l.scope.as_str(), l.owner))
        .collect();
    if !held.is_empty() {
        let sample = held.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        return Err(GraphError::conflict(
            Code::CoordLeaseHeld,
            format!(
                "cannot migrate graph ref while {} active graph lease(s) are held: {sample}",
                held.len()
            ),
        )
        .with_hint("release active graph, node, role and run leases before migrating refs"));
    }
    let filter = Filter {
        states: vec![SessionState::Starting, SessionState::Running],
        ..Filter::default()
    };
    let open = store.session_index(&filter).map_err(store_error)?;
    if !open.sessions.is_empty() {
        let sample = open
            .sessions
            .iter()
            .take(3)
            .map(|(s, _)| format!("{} ({})", s.session_id, s.state.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(GraphError::conflict(
            Code::CoordLeaseHeld,
            format!(
                "cannot migrate graph ref while {} open turn(s) are active: {sample}",
                open.sessions.len()
            ),
        )
        .with_hint("wait for active turns to finish before migrating refs"));
    }
    let served = store.open_served_turns().map_err(store_error)?;
    if !served.is_empty() {
        let sample = served
            .iter()
            .take(3)
            .map(|(id, agent)| format!("{id} ({agent})"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(GraphError::conflict(
            Code::CoordLeaseHeld,
            format!(
                "cannot migrate graph ref while {} open served turn(s) are active: {sample}",
                served.len()
            ),
        )
        .with_hint("wait for open served turns to finish before migrating refs"));
    }
    Ok(Vec::new())
}

fn is_graph_lease_scope(scope: &Scope, graph_paths: &[String]) -> bool {
    let raw = scope.as_str();
    if raw.starts_with("node:") || raw.starts_with("run:") || raw.starts_with("role:") {
        return true;
    }
    graph_paths.iter().any(|path| {
        let gs = Scope::new(path.as_str());
        gs.contains(scope) || scope.contains(&gs)
    })
}

/// Decision Q7A + F10 + F16: when `mdkg.graph.remote` is set and
/// `mdkg.graph.remoteRef` is unset (auto-pinned to `from`) or equals `from`,
/// validate `to` (and `from` when pinning) via `check_remote_ref`, perform
/// zero remote mutations, and return G23-ordered manual cutover commands.
/// When `mdkg.graph.remoteRef` is already explicitly pinned to a custom ref
/// distinct from `from`, leave it untouched and emit no cutover/delete steps.
pub(super) fn plan_remote(
    common: &Path,
    cfg: &CommonConfig,
    from: &str,
    to: &str,
    main_ref: Option<&str>,
    protected: &[String],
) -> Result<(Option<String>, Vec<String>), GraphError> {
    let Some(remote) = cfg.single("mdkg.graph.remote")? else {
        return Ok((None, Vec::new()));
    };
    let existing_remote_ref = cfg.single("mdkg.graph.remoteref")?;
    if let Some(ref existing) = existing_remote_ref {
        let normalized = normalize_graph_ref(existing, "mdkg.graph.remoteRef")
            .unwrap_or_else(|_| existing.clone());
        if normalized != from {
            // Custom explicit remoteRef (!= from): never advise repointing or deleting it (F16).
            return Ok((None, Vec::new()));
        }
    }
    // Validate `to` against the remote's protected/default code branches (F10).
    check_remote_ref(common, &remote, to, main_ref, protected)
        .map_err(|e| graph_error(e.code, e.message))?;
    let pin = if existing_remote_ref.is_none() {
        check_remote_ref(common, &remote, from, main_ref, protected)
            .map_err(|e| graph_error(e.code, e.message))?;
        Some(from.to_owned())
    } else {
        None
    };
    let r = plain_word(&remote);
    let mut steps = vec![
        format!("git config mdkg.graph.remoteRef {}", plain_word(to)),
        format!("{BIN} graph remote approve"),
        format!("{BIN} graph sync"),
    ];
    if from != to {
        steps.push(format!(
            "git push {r} :{}  # optional, after every clone has migrated and synced",
            plain_word(from)
        ));
    }
    Ok((pin, steps))
}
