//! The status commands' repair gate: what `status` and `agents status`
//! say, and leave unread, in a graph checkout that needs repair. The gates
//! themselves are the kernel's ([`mdkg_api::graph_repair`]).

use std::path::Path;

use mdkg_session::install::worktree::RepairStatus;

use crate::output;

/// Why `status` or `agents status` in this process reads no graph config:
/// set once, before the command runs, by [`status_gate`].
static CONFIG_UNREAD: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Why this process's status command doesn't read the graph config
/// ([`status_gate`]), or `None` when it does.
pub(crate) fn config_unread() -> Option<&'static str> {
    CONFIG_UNREAD.get().map(String::as_str)
}

/// `status` and `agents status` in a repository whose graph checkout needs
/// repair keep answering (writes stay refused by
/// [`mdkg_api::graph_repair::require_writable`]).
/// Run in the graph checkout itself while its config can't be trusted
/// ([`RepairStatus::config_unread_in`]), neither reads that config, its
/// version included ([`config_unread`]). `status` carries the repair state
/// as a `graph.needs_repair` warning (the reason, the paths as `related`
/// and the recovery commands), and a second one naming what it left out;
/// `agents status`' registered handler gives the same warnings itself, for
/// every interface. A caller whose checkout can't be told counts as the
/// graph checkout.
pub(crate) fn status_gate(root: &Path, command: &str, state: &RepairStatus) {
    let caller =
        mdkg_api::doctor::checkout_topology(root, crate::coord::git_config_files().as_deref())
            .ok()
            .flatten()
            .map(|repo| repo.top.clone());
    let why = state.config_unread_in(caller.as_deref());
    if command == "status" {
        output::notice(state.warning());
        if let Some(why) = &why {
            output::notice(state.unread_warning(
                why,
                "node names, the lease authority's notices and the committed config's warnings",
            ));
        }
    }
    if let Some(why) = why {
        CONFIG_UNREAD.set(why).ok();
    }
}
