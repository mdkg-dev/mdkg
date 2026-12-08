//! What the launcher's watch preparation ([`crate::watch`]) and `mdkg
//! install` ([`crate::install::command`]) need from the interface that runs
//! them: its process inputs (the git config files and merge driver a
//! repository opens with, the caller's actor, the lease length, this
//! program's own name, the lease inputs it captures) and the coordination
//! calls that interface still owns (the graph-ref binding). Leases go through the kernel's operations directly. The CLI supplies one; each call it names is the
//! interface's, never a second implementation of a kernel operation.

use std::path::{Path, PathBuf};

use mdkg_api::GraphError;
use mdkg_api::config::CallerEnv;
use mdkg_api::leases::inputs::Inputs;
use mdkg_api::leases::repo::Repo;
use mdkg_format::Diagnostic;

use crate::mail::ReceiptCallbacks;

/// The interface's calls, as plain function pointers.
#[derive(Debug, Clone, Copy)]
pub struct Host {
    /// Opens the repository at a graph root with the interface's git
    /// config files and merge driver.
    pub open: fn(&Path) -> Result<Repo, GraphError>,
    /// The acting name for a flag: the flag, else this caller's, else the
    /// repository's folder actor.
    pub actor: fn(&Repo, Option<String>) -> String,
    /// The lease length a store this interface opens is created with.
    pub ttl_ms: fn() -> u64,
    /// The interface's clock, in milliseconds since the epoch, as its
    /// lease reads take it (the CLI's honours `MDKG_NOW_MS`).
    pub now_ms: fn() -> u64,
    /// Reports a notice (a store upgrade's) in the command's output.
    pub notice: fn(Diagnostic),
    /// The lease inputs (clock, caller environment, git config files,
    /// merge driver) this interface captures for an acting name, now. The
    /// launcher's claims, hold reads and releases call the kernel's lease
    /// operations with them.
    pub lease_inputs: fn(Option<String>) -> Inputs,
    /// The graph at a root as this interface opens it for the kernel's
    /// library calls (its kernel, upgrade rule and read-only switch): a
    /// turn lease's claim runs under it.
    pub library: for<'a> fn(&'a Path) -> mdkg_api::kernel::Library<'a>,
    /// Binds this command to the graph ref when the clone is in ref mode:
    /// the graph root it runs against (the cache), `None` in checkout mode.
    pub bind: fn(&Path) -> Result<Option<PathBuf>, GraphError>,
    /// Non-writing variant of [`Host::bind`] for previews and dry runs:
    /// never replays pending graph intents, refreshes the cache, or creates locks.
    pub bind_read_only: fn(&Path) -> Result<Option<PathBuf>, GraphError>,
    /// The caller's environment, as config reads take it.
    pub caller_env: fn() -> CallerEnv,
    /// The receipt calls the launcher's mail client makes.
    pub receipts: ReceiptCallbacks,
}

impl Host {
    /// Reports a store open's upgrade notices.
    pub(crate) fn notify_upgrades(&self, notices: Vec<Diagnostic>) {
        notices.into_iter().for_each(self.notice);
    }
}

static REGISTERED: std::sync::OnceLock<Host> = std::sync::OnceLock::new();

/// Registers this process's interface calls, once, for the launcher
/// operations that take them from the call's process
/// ([`crate::install::command::install_op`],
/// [`crate::agents::prepare::handle`]); a second registration keeps
/// the first.
pub fn register(host: Host) {
    let _ = REGISTERED.set(host);
}

/// The interface calls this process registered ([`register`]); an
/// interface that registered none can't run the launcher operation that
/// needs them, the CLI's `command` (`api.unsupported`).
pub fn registered(command: &str) -> Result<Host, GraphError> {
    REGISTERED.get().copied().ok_or_else(|| {
        GraphError::usage(
            mdkg_format::Code::ApiUnsupported,
            format!(
                "this interface registered no launcher calls, so it can't run `{} {command}`",
                mdkg_format::program::BIN
            ),
        )
        .with_hint(format!(
            "run `{} {command}` from the command line",
            mdkg_format::program::BIN
        ))
    })
}
