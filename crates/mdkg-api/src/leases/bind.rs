//! A command's binding to the graph ref: in ref mode (`mdkg.graph.ref` set) a
//! command runs against the graph cache, `<common>/mdkg/graph/cache/`, never
//! a checkout. [`bind`] checks the graph ref and its identity, replays
//! pending intents, brings the cache to the tip, and binds this thread to it
//! ([`super::graph`]'s [`set_bound`]); [`bind_read_only`] binds a read that
//! writes nothing. The interface that runs the command passes what the kernel
//! reads from no environment ([`Host`]: its git config files, temporary
//! folder and probe time limit), and its write effects and notice list.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use mdkg_coord_sqlite::git as raw;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_graph::cache::{self, Cache};
use mdkg_graph::refwrite::{GraphLock, LockKind, RefWriter};
pub use mdkg_graph::store_work::discard_materialized_on_exit;

use super::graph::{RefMode, from_write, graph_error, set_bound};
use super::repo::Repo;
use crate::record::publish::{self, Effects};

/// What a binding takes from the interface that runs the command, which
/// the kernel reads from no environment of its own.
#[derive(Debug, Clone, Copy)]
pub struct Host<'a> {
    /// The caller's git config files for the repository check (`None`:
    /// unknown).
    pub config_files: Option<&'a [PathBuf]>,
    /// The temporary folder a `--read-only` binding writes the tip's graph
    /// files into, for the command.
    pub temp: &'a Path,
    /// How long each git call of the refused-open probe may run (at most
    /// [`mdkg_git::probe::PROBE_LIMIT`]).
    pub probe_limit: std::time::Duration,
}

/// Status shares one five-second budget across its read lock and a cache
/// refresh's exclusive lock. Existing writers retain their lock policy.
fn bind_lock(
    writer: &RefWriter,
    kind: LockKind,
    status: bool,
    deadline: std::time::Instant,
) -> Result<GraphLock, GraphError> {
    if !status {
        return writer.lock(kind).map_err(from_write);
    }
    bind_lock_within(writer.common(), "status", deadline, || {
        match kind {
            LockKind::Shared => GraphLock::try_shared(writer.common(), writer.lock_mode()),
            LockKind::Exclusive => GraphLock::try_exclusive(writer.common(), writer.lock_mode()),
        }
        .map_err(from_write)
    })
}

/// Retries `attempt` until it takes the lock (`Some`), within `deadline`:
/// status's bounded graph-lock wait (`who` names the waiter).
fn bind_lock_within<T>(
    common: &Path,
    who: &str,
    deadline: std::time::Instant,
    mut attempt: impl FnMut() -> Result<Option<T>, GraphError>,
) -> Result<T, GraphError> {
    loop {
        if let Some(lock) = attempt()? {
            return Ok(lock);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(graph_error(
                "graph.lock_required",
                format!(
                    "{who} graph lock wait exceeded 5 s at {} (holder unknown)",
                    common.join("mdkg/graph/lock").display()
                ),
            ));
        }
        std::thread::sleep(left.min(std::time::Duration::from_millis(20)));
    }
}

/// Binds this thread to the graph ref when the clone at `checkout` is in
/// ref mode, and returns the graph root a command runs against (the
/// cache); `None` in checkout mode. `host` is what the caller passes
/// ([`Host`]), and `fx` its write effects, which a replay of pending intents runs with. Refuses a
/// missing, symbolic or checked-out graph ref, and a tip whose graph id
/// this clone doesn't record. Pending intents are replayed and the cache
/// is brought to the tip (rescuing hand edits first). `status` never
/// replays an intent or writes the coordinator, and waits for the graph
/// lock at most five seconds.
pub fn bind(
    checkout: &Path,
    host: &Host<'_>,
    status: bool,
    fx: &mut Effects<'_>,
) -> Result<Option<PathBuf>, GraphError> {
    let Some(repo) = open_repo(checkout, host)? else {
        return Ok(None);
    };
    let lock = |writer: &RefWriter, kind: LockKind, deadline: std::time::Instant| {
        bind_lock(writer, kind, status, deadline)
    };
    let Some(mode) = publish::bind(&repo.top, checkout, status, &lock, None, fx, None)? else {
        return Ok(None);
    };
    let root = mode.root().to_path_buf();
    set_bound(mode);
    Ok(Some(root))
}

/// Reports read the committed tip and leave recovery to the next writer.
/// The report's own store open checks its schema.
pub fn bind_report(
    checkout: &Path,
    host: &Host<'_>,
    fx: &mut Effects<'_>,
) -> Result<Option<PathBuf>, GraphError> {
    bind_read_only(checkout, host, false, &mut fx.notices)
}

/// [`bind`] for a `--read-only` read, which writes nothing in the clone: no
/// cache refresh, no intent replay, no lock file created, no graph folder
/// made or re-moded. It reads what every read that writes nothing reads
/// ([`publish::read_only_files`], a linked host's `bind_tip_files` too):
/// - a cache current at the tip, under the shared lock taken read-only;
/// - otherwise the graph ref's tip: a cache behind it, absent, holding
///   hand edits or an unfinished write session, pending intents, or a
///   writer holding the graph never stand in for it, and nothing waits.
///   The tip's graph files are written into a private folder outside the
///   clone for this command ([`Cache::materialize`]), removed when it ends
///   ([`MaterializedGuard`]). An assigning read (`goal next`) also
///   uses the tip when the clone has a cache, even if the cache is stale.
/// - Pending graph write intents are reported and left for a writer.
///
/// `host` is what the caller passes ([`Host`]; the tip's files go under
/// its temporary folder); the warning about pending intents goes to
/// `notices`.
pub fn bind_read_only(
    checkout: &Path,
    host: &Host<'_>,
    assigns: bool,
    notices: &mut Vec<Diagnostic>,
) -> Result<Option<PathBuf>, GraphError> {
    let Some(repo) = open_repo(checkout, host)? else {
        return Ok(None);
    };
    let Ok(common) = raw::common_dir(&repo.top) else {
        return Ok(None);
    };
    let (resolved, cache_commit, pending) = match publish::read_only_files(&repo.top, &common)? {
        None => return Ok(None),
        Some(publish::ReadOnlyFiles::Cache { mode, lock }) => {
            *mode.shared.lock().unwrap_or_else(|e| e.into_inner()) = Some(lock);
            let root = mode.root().to_path_buf();
            set_bound(mode);
            return Ok(Some(root));
        }
        Some(publish::ReadOnlyFiles::Tip {
            resolved,
            cache,
            pending,
        }) => (resolved, cache, pending),
    };
    if pending > 0 {
        if mdkg_coord_sqlite::store_writes_forbidden() {
            notices.push(
                Diagnostic::warning(
                    Code::StoreReadOnly,
                    format!(
                        "{pending} graph write intent(s) await replay; --read-only left them \
                         pending, so the graph ref may not hold the latest write yet"
                    ),
                )
                .with_hint(format!(
                    "a command without --read-only ({} renew, say) brings the graph cache up to date",
                    BIN
                )),
            );
        } else {
            notices.push(
                Diagnostic::warning(
                    Code::GraphIntents,
                    format!(
                        "{pending} graph write intent(s) await replay. The graph ref may not \
                         hold the latest write yet"
                    ),
                )
                .with_hint(format!(
                    "run a writing graph command (or `{} graph sync`) to replay pending writes",
                    BIN
                )),
            );
        }
    }
    let publish::Resolved {
        graph,
        top,
        tip,
        paths,
        graph_id,
        ..
    } = *resolved;
    if assigns && cache_commit.is_none() {
        return Err(GraphError::usage(
            Code::StoreReadOnly,
            "this clone has no graph cache yet, and --read-only doesn't make one: \
             nothing is offered from a graph it can't read",
        )
        .with_hint(format!(
            "run a command without --read-only ({} renew, say) once to bring the cache up",
            BIN
        )));
    }
    let folder = materialized_folder(host.temp);
    // The command guard takes over only after a successful copy. The cache
    // handles partial copies and never removes a pre-existing folder.
    let cache = Cache::open_read_only(&top)
        .and_then(|c| c.materialize(&tip, &paths, &folder))
        .map_err(from_write)?;
    MATERIALIZED.with(|m| m.borrow_mut().push(folder));
    let mode = Arc::new(RefMode {
        graph,
        checkout: top,
        cache,
        paths,
        graph_id,
        commit: Mutex::new(tip),
        shared: Mutex::new(None),
    });
    let root = mode.root().to_path_buf();
    set_bound(mode);
    Ok(Some(root))
}

pub(crate) use mdkg_graph::cache::materialized_folder;
pub use mdkg_graph::cache::sweep_materialized;

// The folders [`bind_read_only`] materialized, removed by
// [`MaterializedGuard`] when the command ends.
thread_local! {
    static MATERIALIZED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Removes the graph folders this thread's `--read-only` binding
/// materialized when dropped: a command holds one for its whole run.
#[derive(Debug)]
pub struct MaterializedGuard;

impl Drop for MaterializedGuard {
    fn drop(&mut self) {
        for folder in MATERIALIZED.with(|m| std::mem::take(&mut *m.borrow_mut())) {
            cache::discard_materialized(&folder).ok();
        }
    }
}

/// The repository a binding opens at `checkout`: the same checked open every
/// command makes (once per command). `None` where there's none git can open
/// and no graph ref is named: checkout mode, and the command goes on and
/// reports what it finds.
fn open_repo(checkout: &Path, host: &Host<'_>) -> Result<Option<Repo>, GraphError> {
    match Repo::open(checkout, host.config_files, None) {
        Ok(repo) => Ok(Some(repo)),
        // A refused open (a skipped `.git` that may hold the store, an
        // untrusted worktree link, an old git) can still be a ref-mode clone
        // git opens: never fall back to its checkout's `.mdkg` then. The
        // probe uses the graph crate's own git layer, and runs only on this
        // path, so a normal open costs nothing more.
        Err(e) => match mdkg_git::probe::probe_graph_ref(checkout, host.probe_limit) {
            Some(false) => Ok(None),
            // Named, or the config can't be read: fail closed. Outside any
            // repository git opens (`None`), the command goes on as before.
            Some(true) => Err(e),
            None => Ok(None),
        },
    }
}
