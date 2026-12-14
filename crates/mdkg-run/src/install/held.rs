//! The turn leases `mdkg install` and `agents prepare` hold while they
//! write in a worktree: no turn starts there meanwhile, and none changes the
//! folders they write in.

use std::path::{Path, PathBuf};

use mdkg_api::GraphError;
use mdkg_api::leases::repo::Repo;
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_git as git;
use mdkg_session::RunError;

use crate::host::Host;
use crate::state;
use crate::turn;

fn graph_error(e: RunError) -> GraphError {
    e.into_graph_error()
}

/// The turns install holds in this clone, opened in whichever mode it's
/// in: the graph cache in ref mode, the checkout's graph otherwise. A
/// checkout with no graph at all has no turns to hold.
pub(crate) fn held_for_install(
    host: &Host,
    top: &Path,
    actor: Option<String>,
) -> Result<Option<HeldTurns>, GraphError> {
    let graph_root = match (host.bind)(top) {
        Ok(Some(cache)) => cache,
        Ok(None) if mdkg_graph::config::has_config(top) => top.to_path_buf(),
        Ok(None) => return Ok(None),
        // A clone already in ref mode whose graph can't be bound: its
        // turns can't be held, so install doesn't go ahead without them.
        Err(e) if matches!(mdkg_graph::graphref::resolve(top), Ok(Some(_))) => return Err(e),
        // Checkout mode: the graph ref isn't there yet (install creates
        // or adopts it), so there's nothing to hold.
        Err(_) => return Ok(None),
    };
    let repo = (host.open)(&graph_root)?;
    hold_turns(host, &repo, actor).map(Some)
}

/// The operator has chosen a ref but its graph cannot be bound yet. Take
/// the usual install marker before checking the common store. A launcher
/// checks the marker after taking its lease, so it either appears in this
/// check or waits for install. Without the graph, refuse any live turn.
pub(crate) fn hold_unbound_install(
    host: &Host,
    top: &Path,
    actor: Option<String>,
) -> Result<Option<HeldTurns>, GraphError> {
    let path = mdkg_api::store::store_path(top)
        .map_err(|e| GraphError::failure(Code::IoGitFailed, e.to_string()))?;
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(GraphError::failure(Code::IoReadFailed, e.to_string())),
        Ok(_) => {}
    }
    let repo = (host.open)(top)?;
    let (held, _) = mark_install(host, &repo, actor)?;
    let store = mdkg_api::store::open_for(&repo.top, (host.ttl_ms)())?;
    host.notify_upgrades(mdkg_api::store::upgrade_notices(&store));
    let coord = store.coordinator().map_err(mdkg_api::store::store_error)?;
    if let Some(name) =
        mdkg_api::leases::turn::live_turns(&coord, mdkg_format::time::now_ms()).next()
    {
        return Err(GraphError::conflict(
            Code::CoordLeaseHeld,
            format!("the turn lease `run:{name}` is held while the chosen graph ref is unbound"),
        )
        .with_hint("wait until the turn ends, then run install again"));
    }
    Ok(Some(held))
}

/// Recorded turn leases held by installation or preparation, and an optional
/// install marker, released when dropped.
#[derive(Debug)]
pub(crate) struct HeldTurns {
    /// The interface whose claims and releases these are.
    pub(crate) host: Host,
    pub(crate) root: PathBuf,
    pub(crate) dir: PathBuf,
    pub(crate) holder: String,
    pub(crate) names: Vec<String>,
    /// Dropped after the leases are released (fields drop after `drop`).
    pub(crate) marker: Option<state::HeldMarker>,
}

impl Drop for HeldTurns {
    fn drop(&mut self) {
        for name in &self.names {
            // Serialize the comparison/removal with every new publisher.
            let lock = state::lock_lease_record(&self.dir, name);
            if lock.is_ok() {
                state::remove_lease_record(&self.dir, name, &self.holder);
            }
            let scope = turn::lease_scope(name);
            release(&self.host, &self.root, &self.holder, &scope);
        }
    }
}

/// Marks the worktree as installing, then takes the `run:<agent>` turn
/// lease for each agent working here or in a folder containing the
/// worktree. The marker and leases block new turns during planning, backup
/// and writes. A running turn prevents install. Interactive registrations
/// and active run leases count too. Missing or unreadable locations count
/// as being in this worktree.
///
/// A turn checks the marker after taking its lease, so the marker also
/// blocks agents created or moved here during install. The lease record
/// identifies the holder as `<actor>@install-<pid>`. Install and the
/// launcher reclaim turn leases whose holders have exited.
pub(crate) fn hold_turns(
    host: &Host,
    repo: &Repo,
    actor: Option<String>,
) -> Result<HeldTurns, GraphError> {
    let (mut held, top) = mark_install(host, repo, actor)?;
    let here = install_turn_names(host, repo, &held.dir, &top)?;
    for name in here {
        hold_named_turn(&mut held, &name)?;
    }
    Ok(held)
}

fn mark_install(
    host: &Host,
    repo: &Repo,
    actor: Option<String>,
) -> Result<(HeldTurns, PathBuf), GraphError> {
    let dir = mdkg_session::state::run_dir(&repo.top).map_err(graph_error)?;
    let top = std::fs::canonicalize(&repo.top).unwrap_or_else(|_| repo.top.clone());
    let holder = format!(
        "{}{}{}",
        (host.actor)(repo, actor),
        turn::INSTALL_HOLDER,
        std::process::id()
    );
    let marker = state::InstallMarker {
        record: turn::lease_record(holder.clone()),
        top: top.clone(),
        until_ms: mdkg_format::time::now_ms() + state::MARKER_TTL_MS,
    };
    // Locked for as long as this process runs (sweeping dead ones first).
    let marker = state::mark_installing(&dir, &marker).map_err(|e| {
        graph_error(RunError::failure(
            "io.write_failed",
            format!("can't mark this worktree as installing: {e}"),
        ))
    })?;
    Ok((
        HeldTurns {
            host: *host,
            root: repo.root.clone(),
            dir,
            holder,
            names: Vec::new(),
            marker: Some(marker),
        },
        top,
    ))
}

/// Shares the launcher's recorded run lease between installation and
/// preparation, so neither can overwrite state while a turn owns it.
pub(crate) fn hold_named_turn(held: &mut HeldTurns, name: &str) -> Result<(), GraphError> {
    let _record_lock = state::lock_lease_record(&held.dir, name).map_err(graph_error)?;
    let scope = turn::lease_scope(name);
    let root = &held.root;
    // The holder is recorded before the claim, as with a launcher's turn,
    // so an operation killed in between is still named.
    let claimed = turn::claim_recorded(
        &held.dir,
        name,
        &turn::lease_record(held.holder.clone()),
        || claim(&held.host, root, &held.holder, &scope),
        |e: &GraphError| e.diagnostic.code == Code::CoordLeaseHeld,
        |holder| holds(&held.host, root, holder, &scope).is_none_or(|holds| holds),
        |holder| release(&held.host, root, holder, &scope),
    )
    .map_err(graph_error)?;
    match claimed {
        Ok(()) => held.names.push(name.to_string()),
        // Dropping `held` releases what it took.
        Err((e, records)) if e.diagnostic.code == Code::CoordLeaseHeld && held.marker.is_some() => {
            return Err(held_refusal(name, &scope, records.first(), &e));
        }
        Err((e, _)) => return Err(e),
    }
    Ok(())
}

/// Claims exactly `scope` as `holder`, the kernel's claim a launcher's
/// turn takes ([`mdkg_api::leases::claim::required`]): under the
/// interface's write switch, through the lease authority when one is
/// configured, and failing on an authority's refusal as on a local one.
fn claim(host: &Host, root: &Path, holder: &str, scope: &str) -> Result<(), GraphError> {
    let inputs = (host.lease_inputs)(Some(holder.to_owned()));
    let mut notices = Vec::new();
    let claimed =
        mdkg_api::leases::claim::required((host.library)(root), &inputs, scope, &mut notices);
    host.notify_upgrades(notices);
    claimed.map(|_| ())
}

/// Whether `holder` still holds `scope`, by the kernel's hold check
/// ([`mdkg_api::leases::holds::check_at`]) on the interface's clock;
/// `None` when that can't be read.
fn holds(host: &Host, root: &Path, holder: &str, scope: &str) -> Option<bool> {
    let inputs = (host.lease_inputs)(Some(holder.to_owned()));
    let mut notices = Vec::new();
    let report =
        mdkg_api::leases::holds::check_at(root, &inputs, scope, None, host.now_ms, &mut notices);
    host.notify_upgrades(notices);
    report.ok().and_then(|r| r.data).map(|d| d.holds)
}

/// Releases `holder`'s `scope` in the local store, best effort.
fn release(host: &Host, root: &Path, holder: &str, scope: &str) {
    let inputs = (host.lease_inputs)(Some(holder.to_owned()));
    let Ok(repo) = inputs.repo(root) else {
        return;
    };
    let mut notices = Vec::new();
    let _ = mdkg_api::leases::release::local(
        &repo,
        &inputs,
        mdkg_api::leases::engine::ReleaseTarget::Named(scope),
        &mut notices,
    );
    host.notify_upgrades(notices);
}

/// Called only after publishing the install marker. Existing holders must be
/// excluded by their run lease; newly registered actors see the marker after
/// claiming. Read routes without taking their locks: a dispatch can be waiting
/// under one, and install must refuse its run lease rather than wait for it.
fn install_turn_names(
    host: &Host,
    repo: &Repo,
    dir: &Path,
    top: &Path,
) -> Result<Vec<String>, GraphError> {
    let mut here = std::collections::BTreeMap::<String, bool>::new();
    let overlaps = |cwd: Option<&Path>| {
        cwd.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
            .is_none_or(|cwd| cwd.starts_with(top) || top.starts_with(cwd))
    };
    let entries = std::fs::read_dir(dir)
        .map_err(|e| graph_error(RunError::io("can't list agent states for install", e)))?;
    for e in entries {
        let e =
            e.map_err(|e| graph_error(RunError::io("can't list agent states for install", e)))?;
        let file = e.file_name().to_string_lossy().into_owned();
        let Some(stem) = file.strip_suffix(".json") else {
            continue;
        };
        let name = stem.replace("%3A", ":");
        if mdkg_session::state::check_name(&name).is_err() {
            continue;
        }
        let agent = std::fs::read(e.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<crate::AgentState>(&b).ok());
        here.insert(name, overlaps(agent.as_ref().map(|a| a.spec.cwd.as_path())));
    }
    let saved: std::collections::BTreeSet<_> = here.keys().cloned().collect();
    let common = git::common_dir(&repo.top)
        .map_err(|e| graph_error(RunError::io("can't find git common dir", e)))?;
    for name in crate::receiver::route::actors(&common) {
        let route = crate::receiver::route::read(&common, &name).ok().flatten();
        let overlap = overlaps(route.as_ref().and_then(|r| r.cwd.as_deref()));
        here.entry(name)
            .and_modify(|v| *v |= overlap)
            .or_insert(overlap);
    }
    // A claimed turn may not yet have a saved spec, registration or holder
    // file. The coordinator is authoritative; unknown locations fail closed.
    // A receiver's route may have moved since a queue was admitted, so its
    // current cwd cannot exclude an active holder's earlier dispatch. Keep
    // saved headless agents' established worktree filtering.
    let store = repo.store_with_ttl((host.ttl_ms)())?;
    host.notify_upgrades(mdkg_api::store::upgrade_notices(&store));
    let coord = store.coordinator().map_err(mdkg_api::store::store_error)?;
    let now = mdkg_format::time::now_ms();
    for name in mdkg_api::leases::turn::live_turns(&coord, now) {
        if mdkg_session::state::check_name(name).is_ok() && !saved.contains(name) {
            here.insert(name.to_string(), true);
        }
    }
    Ok(here
        .into_iter()
        .filter_map(|(name, here)| here.then_some(name))
        .collect())
}

/// Why install can't take an agent's turn lease, by who holds it.
fn held_refusal(
    name: &str,
    scope: &str,
    record: Option<&mdkg_session::state::LeaseRecord>,
    e: &GraphError,
) -> GraphError {
    let (why, hint) = match record {
        Some(r) if r.holder.contains(turn::INSTALL_HOLDER) => (
            format!("another install ({}) is running in this worktree", r.holder),
            "wait until it's done, then run install again".to_string(),
        ),
        Some(r) => (
            format!(
                "agent `{name}`'s turn is running in this worktree ({} holds {scope})",
                r.holder
            ),
            format!(
                "wait until the turn ends (a `{BIN} agents up` between turns holds \
             nothing, and waits for install), then run install again"
            )
            .to_string(),
        ),
        None => (
            format!(
                "agent `{name}`'s turn lease is held: {}",
                e.diagnostic.message
            ),
            format!(
                "wait until {scope} is released (`{BIN} release {scope}` as its holder if \
                 that holder is gone), then run install again"
            ),
        ),
    };
    GraphError::conflict(
        Code::CoordLeaseHeld,
        format!("{why}: install changes nothing while it could change the same folders"),
    )
    .with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host with no lease authority (no user config home) and no
    /// interface calls beyond opening a repository.
    fn host() -> Host {
        Host {
            open: |root| Repo::open(root, None, None),
            actor: |repo, flag| repo.actor(flag),
            ttl_ms: || 60_000,
            now_ms: mdkg_format::time::now_ms,
            notice: |_| {},
            library: |root| mdkg_api::kernel::Library {
                kernel: kernel(),
                root,
                options: Default::default(),
            },
            lease_inputs: |actor| mdkg_api::leases::inputs::Inputs {
                actor_named: actor.is_some(),
                actor,
                clock: mdkg_ops::Clock {
                    now_ms: mdkg_format::time::now_ms(),
                    lease_ttl_ms: 60_000,
                },
                env: mdkg_api::config::CallerEnv::default(),
                git_config_files: None,
                own_merge_driver: None,
                ref_context: None,
                admission: Default::default(),
                local_store_failure: None,
                trust: Default::default(),
                git_discovery_overridden: false,
            },
            bind: |_| Ok(None),
            bind_read_only: |_| Ok(None),
            caller_env: mdkg_api::config::CallerEnv::default,
            receipts: crate::mail::ReceiptCallbacks {
                review_import: |_, _| unreachable!(),
                baseline: |_| unreachable!(),
                activity: |_, _, _| unreachable!(),
                deliver: |_, _| unreachable!(),
                fault: |_, _| unreachable!(),
                clear: |_, _, _| unreachable!(),
                clears: |_, _, _| unreachable!(),
                sent: |_, _, _, _| unreachable!(),
            },
        }
    }

    fn kernel() -> &'static mdkg_api::Kernel {
        static KERNEL: std::sync::OnceLock<mdkg_api::Kernel> = std::sync::OnceLock::new();
        KERNEL.get_or_init(|| mdkg_api::Kernel::new(mdkg_api::Options::default()))
    }

    fn folder(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-run-held-{what}-{}",
            mdkg_format::Uuid7::now()
        ));
        std::fs::create_dir_all(&dir).expect("folder");
        std::fs::canonicalize(dir).expect("canonical")
    }

    fn git(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}");
    }

    /// A checkout-mode graph: a repository with a commit and a config.
    fn graph() -> PathBuf {
        let root = folder("graph");
        std::fs::create_dir_all(root.join(".mdkg")).expect("graph folder");
        std::fs::write(root.join(".mdkg/config.json"), "{}\n").expect("config");
        crate::test_git::init(&root, "main");
        git(&root, &["commit", "-q", "--allow-empty", "-m", "fixture"]);
        root
    }

    #[test]
    fn install_refuses_an_upgrade_before_binding_marking_or_moving_records() {
        use crate::install::command::{InstallRequest, install};
        use mdkg_session::install::record;
        use std::fs;

        let root = graph();
        let dir = root.join(".git/mdkg");
        let db = dir.join("coord.sqlite");
        mdkg_api::store::open_for(&root, 60_000).expect("seed store");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute("UPDATE meta SET value = '8' WHERE key = 'schema'", [])
            .unwrap();
        fs::write(
            dir.join("config.local.json"),
            r#"{"coordination":{"store":{"managed":true}}}"#,
        )
        .unwrap();
        let before = fs::read(&db).unwrap();
        let undo_dir = record::undo_dir(&dir.join("install"), &root);
        fs::create_dir_all(&undo_dir).unwrap();
        let manifest = undo_dir.join("manifest.json");
        fs::write(&manifest, r#"{"checkout":"previous"}"#).unwrap();
        assert!(record::records_stale(&root, &undo_dir));
        let mut host = host();
        host.bind = |_| panic!("install bound the graph before refusing the store");
        for ref_mode in [false, true] {
            if ref_mode {
                git(&root, &["config", "mdkg.graph.ref", "refs/heads/mdkg-sync"]);
            }
            for undo in [false, true] {
                let req = InstallRequest {
                    undo,
                    ..Default::default()
                };
                let err = install(&host, &root, None, &req).expect_err("managed upgrade");
                assert_eq!(err.code(), Code::StoreUpgradeRefused);
                assert!(manifest.is_file());
                for path in ["run", "graph", "coord.sqlite-wal", "coord.sqlite-shm"] {
                    assert!(!dir.join(path).exists(), "{path}");
                }
                assert_eq!(fs::read(&db).unwrap(), before);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    /// Install's claims are the kernel's exact claims, a hold it can't
    /// read is unknown (`None`, which a taking-back claim counts as held),
    /// and a release frees only the releasing holder's own lease.
    #[test]
    fn install_claims_exactly_reads_unknown_holds_and_releases_its_own() {
        let host = host();
        let scope = turn::lease_scope("a");
        let (mine, theirs) = ("x@install-1", "y@install-2");
        let elsewhere = folder("none");
        assert_eq!(holds(&host, &elsewhere, mine, &scope), None);
        let root = graph();
        claim(&host, &root, mine, &scope).expect("claimed");
        assert_eq!(holds(&host, &root, mine, &scope), Some(true));
        assert_eq!(holds(&host, &root, theirs, &scope), Some(false));
        let e = claim(&host, &root, theirs, &scope).expect_err("held");
        assert_eq!(e.diagnostic.code, Code::CoordLeaseHeld);
        release(&host, &root, theirs, &scope);
        assert_eq!(holds(&host, &root, mine, &scope), Some(true));
        release(&host, &root, mine, &scope);
        assert_eq!(holds(&host, &root, mine, &scope), Some(false));
        claim(&host, &root, theirs, &scope).expect("free again");
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(elsewhere);
    }

    #[test]
    fn install_leaves_a_same_process_launchers_turn_held() {
        let host = host();
        let root = graph();
        let dir = mdkg_session::state::run_dir(&root).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let scope = turn::lease_scope("a");
        let launcher = turn::lease_record("launcher@run-active".into());
        claim(&host, &root, &launcher.holder, &scope).unwrap();
        let path = state::lease_record_path(&dir, "a");
        state::write_lease_record(&path, &launcher).unwrap();
        let mut install = HeldTurns {
            host,
            root: root.clone(),
            dir,
            holder: format!("launcher@install-{}", std::process::id()),
            names: vec![],
            marker: None,
        };
        let error = hold_named_turn(&mut install, "a").unwrap_err();
        assert_eq!(error.diagnostic.code, Code::CoordLeaseHeld);
        assert!(install.names.is_empty());
        assert_eq!(holds(&host, &root, &launcher.holder, &scope), Some(true));
        assert_eq!(state::read_lease_record(&path), Some(launcher));
        drop(install);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_late_release_cannot_drop_a_replacement_supervisors_turn_lease() {
        use crate::supervise::registry::turn_holder;

        let host = host();
        let root = graph();
        let scope = turn::lease_scope("a");
        let watch = uuid::Uuid::now_v7().to_string();
        let first = uuid::Uuid::now_v7().to_string();
        let replacement = uuid::Uuid::now_v7().to_string();
        let old = turn_holder("launcher", &first, &watch);
        let new = turn_holder("launcher", &replacement, &watch);

        claim(&host, &root, &old, &scope).unwrap();
        // The replacement recovers the old lease before claiming its own.
        release(&host, &root, &old, &scope);
        claim(&host, &root, &new, &scope).unwrap();
        // The old supervisor's release child reaches the store after that claim.
        release(&host, &root, &old, &scope);
        assert_eq!(holds(&host, &root, &new, &scope), Some(true));
        std::fs::remove_dir_all(root).unwrap();
    }
}
