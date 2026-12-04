//! `agents up`'s start as a room's one runtime (P3LEASE): the
//! room-supervisor lease ([`mdkg_api::leases::supervisor`]), taken before
//! anything else, and its supervisor's registration, which records the
//! lease so a later start can prove it gone.
//!
//! The lease is the kernel's role lease, claimed in the room's store alone,
//! in process (no `mdkg` child, no graph sync, preparation or intent
//! replay first): taken as the first thing `agents up` does, a manual pass
//! too (two runtimes never drive one room); renewed before each turn is
//! admitted, while each turn runs, and before an interactive wake
//! ([`supervise::room`]: on the events that renew a turn's own lease, with
//! no timer of its own); and released when `agents up` returns, however it
//! returns. An exec runs no Drop, so a re-exec keeps it, and its new image
//! renews it under the supervisor id it inherits, before it does anything
//! that can fail. A holder whose supervisor is provably gone
//! ([`registry::holder_gone`]) is released as that holder; any other
//! holder (another `agents up`, an attached session, the host service, or a
//! supervisor that left no evidence) refuses the start until it releases
//! the lease or it expires.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use mdkg_api::GraphError;
use mdkg_api::agents::run_error;
use mdkg_api::leases::supervisor;
use mdkg_format::Code;
use mdkg_session::digest::terminal_safe;
use mdkg_session::error::{ErrorKind, RunError};

use super::{Show, open_store};
use crate::host::Host;
use crate::supervise::{self, Supervised, registry};

/// The room-supervisor lease this `agents up` holds as its supervisor's
/// holder ([`registry::lease_holder`]); dropping it releases it.
pub(super) struct RoomLease<'a> {
    host: Host,
    show: &'a dyn Show,
    root: PathBuf,
    holder: String,
}

impl<'a> RoomLease<'a> {
    /// Takes the lease as the holder of the supervisor `supervisor_id`
    /// (a re-exec's inherited id, else the one its registration takes), or
    /// renews it when a re-exec's earlier image held it. A holder whose
    /// supervisor is provably gone is released first; anyone else's refuses.
    pub(super) fn take(
        host: &Host,
        show: &'a dyn Show,
        root: &Path,
        supervisor_id: &str,
    ) -> Result<Self, GraphError> {
        let host = *host;
        let holder = registry::lease_holder(supervisor_id).ok_or_else(|| {
            GraphError::failure(Code::CoordStoreFailed, "the supervisor id isn't a UUID")
        })?;
        if let Err(e) = claim(&host, root, &holder) {
            if e.diagnostic.code != Code::CoordLeaseHeld {
                return Err(e);
            }
            let current = supervisor::holder(&open_store(&host, root)?, (host.now_ms)())?;
            let gone = current.as_deref().is_some_and(|h| {
                mdkg_session::state::run_dir(root).is_ok_and(|dir| registry::holder_gone(&dir, h))
            });
            if !gone {
                return Err(e);
            }
            // As its holder, which only that holder's lease answers to.
            let current = current.unwrap_or_default();
            release(&host, root, &current)?;
            claim(&host, root, &holder)?;
        }
        let lease = Self {
            host,
            show,
            root: root.to_path_buf(),
            holder,
        };
        let (root, holder) = (lease.root.clone(), lease.holder.clone());
        supervise::room::hold(Arc::new(move || renew(&host, &root, &holder)));
        Ok(lease)
    }

    /// Records the lease in `registered`'s record: the evidence a later
    /// start needs to release it if this supervisor dies. Until it's
    /// written, nobody can, and the lease waits for its TTL.
    fn record(&self, registered: &registry::Registered) {
        if let Err(e) = registered.hold_room(&self.holder) {
            self.show.err(&format!(
                "warning: the supervisor record doesn't name its room lease, so if it dies the \
                 lease lasts until it expires: {}",
                mdkg_api::shown::shown_path(&e.message)
            ));
        }
    }
}

impl Drop for RoomLease<'_> {
    fn drop(&mut self) {
        supervise::room::let_go();
        if let Err(e) = release(&self.host, &self.root, &self.holder) {
            self.show.err(&format!(
                "warning: can't release the room-supervisor lease ({}); it lasts until it \
                 expires: {}",
                supervisor::SCOPE,
                mdkg_api::shown::shown_path(&e.diagnostic.message)
            ));
        }
    }
}

/// Claims, or renews, the lease as `holder`, in the store the checkout at
/// `root` shares.
fn claim(host: &Host, root: &Path, holder: &str) -> Result<(), GraphError> {
    supervisor::claim(&mut open_store(host, root)?, holder, (host.now_ms)())
}

/// Releases `holder`'s lease there.
fn release(host: &Host, root: &Path, holder: &str) -> Result<(), GraphError> {
    supervisor::release(&mut open_store(host, root)?, holder, (host.now_ms)())
}

/// Renews it before a turn or while one runs: a refusal says another
/// runtime took it, any other failure that it couldn't be renewed now.
fn renew(host: &Host, root: &Path, holder: &str) -> Result<(), RunError> {
    claim(host, root, holder).map_err(|e| {
        let lost = e.diagnostic.code == Code::CoordLeaseHeld;
        let kind = if lost {
            ErrorKind::Conflict
        } else {
            ErrorKind::Failure
        };
        let mut error = RunError::new(
            kind,
            e.diagnostic.code.as_str(),
            if lost {
                format!(
                    "another runtime took this room's supervisor lease ({}), so this supervisor \
                     stops: {}",
                    supervisor::SCOPE,
                    e.diagnostic.message
                )
            } else {
                format!(
                    "the room-supervisor lease ({}) couldn't be renewed: {}",
                    supervisor::SCOPE,
                    e.diagnostic.message
                )
            },
        );
        error.hint = e.diagnostic.hint.clone();
        error
    })
}

/// What [`start`] gives `agents up`: its registration and the agents that
/// stay stopped.
pub(super) type Started = (
    Option<std::sync::Arc<registry::Registered>>,
    std::collections::BTreeSet<String>,
);

/// Names this supervisor (A7), under `supervisor_id` (the id its room
/// lease was taken for: a re-exec's inherited one, else a new one), so
/// `agents stop` and `agents status` can find it, and records `lease` in
/// its record ([`RoomLease::record`]). A supervisor that can't register
/// doesn't start: no later start could prove its lease gone. A stop
/// request an agent's earlier supervisor left behind, having died before
/// it drained the agent, is honoured (A18; the stop ring's DECISION 1,
/// 2026-11-13): addressed to this supervisor, whose worker drains the
/// agent at once, and said on stderr with who asked and when. The next
/// `agents up` runs it. It holds every agent's progress lock by now, so no
/// other supervisor runs them. Returns the agents whose stop it honoured
/// (a manual pass skips them).
///
/// A saved stop it can't honour (the request can't be readdressed) refuses
/// the start, so no turn is admitted with the stop still pending.
pub(super) fn start(
    show: &dyn Show,
    build: &mdkg_session::builds::Build,
    lease: Option<&RoomLease<'_>>,
    supervisor_id: &str,
    dir: &Path,
    agents: &[Supervised],
) -> Result<Started, GraphError> {
    let names: Vec<String> = agents.iter().map(|a| a.name.clone()).collect();
    let registered =
        registry::Registered::register(dir, &names, Some(build.clone()), Some(supervisor_id))
            .map_err(run_error)?
            .ok_or_else(|| {
                GraphError::failure(
            Code::CoordStoreFailed,
            "agents up can't register its supervisor, so it can't hold the room's supervisor lease",
        )
        .with_hint("run agents up from a repository whose store exists")
            })?;
    if let Some(lease) = lease {
        lease.record(&registered);
    }
    let id = registered.id();
    let mut held = std::collections::BTreeSet::new();
    for name in &names {
        match supervise::stop::read(dir, name) {
            Ok(Some(request)) if request.supervisor_id != id => {
                let readdressed = supervise::stop::Request {
                    supervisor_id: id.clone(),
                    ..request.clone()
                };
                let honoured = supervise::stop::write(dir, name, &readdressed);
                if let Err(mut e) = honoured {
                    e.message = format!(
                        "{}'s stop request, left by supervisor {}, can't be honoured, so it isn't started: {}",
                        terminal_safe(name),
                        terminal_safe(&request.supervisor_id),
                        mdkg_api::shown::shown_path(&e.message)
                    );
                    e.hint = Some(format!(
                        "fix the cause and run agents up again, which honours the stop; to start it anyway, remove its request from {} first",
                        mdkg_api::shown::shown_path(&dir.join("stop").display().to_string())
                    ));
                    return Err(run_error(e));
                }
                show.err(&format!(
                    "agents up: {} stays stopped: {} asked to stop it at {}, and its supervisor {} ended before it drained; run agents up again to start it",
                    terminal_safe(name),
                    terminal_safe(&request.requested_by),
                    terminal_safe(&request.requested_at),
                    terminal_safe(&request.supervisor_id)
                ));
                held.insert(name.clone());
            }
            Ok(_) => (),
            Err(e) => show.err(&format!(
                "warning: {}'s stop request: {}",
                terminal_safe(name),
                mdkg_api::shown::shown_path(&e.message)
            )),
        }
    }
    Ok((Some(Arc::new(registered)), held))
}
