//! What `serve` and `git-serve` read of the graph, its config and its
//! store (KERNELFIRST P2CLI-SERVE): the kernel side of the two servers'
//! lifecycles, which are no registry operations of their own (`serve` and
//! `git-serve` are lifecycles, as the op registry's `NOT_OPS` has them).
//! The servers themselves, their sockets, locks, fences, hooks and git
//! children, are their interfaces'.
//!
//! - [`common_dir`]: the git folder serve's lock, `serve.json` and local
//!   socket live in.
//! - [`graph_id`]: the id of the graph serve serves.
//! - [`ref_mode_root`]: ref mode's refusal of a nested graph.
//! - [`git`]: git-serve's machine and placement rows and the graph ref's
//!   agents.

pub mod git;

use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_graph::GraphError;

/// The repository's git common dir, as the store finds it, with links
/// resolved where they can be: where serve's `serve` lock, `serve.json`
/// and local socket live.
pub fn common_dir(root: &Path) -> Result<PathBuf, GraphError> {
    let common = mdkg_git::common_dir(root).map_err(|e| {
        GraphError::failure(
            Code::IoReadFailed,
            format!("can't find the git common dir: {e}"),
        )
    })?;
    Ok(std::fs::canonicalize(&common).unwrap_or(common))
}

/// The id of the graph serve serves at `root`: `committed`, the graph
/// ref's, in ref mode (where `root` is the checkout, whose `.mdkg` isn't
/// the graph); else the one in `root`'s config. A graph with none is
/// refused.
pub fn graph_id(root: &Path, committed: Option<&str>) -> Result<String, GraphError> {
    match committed {
        Some(g) => Some(g.to_owned()),
        None => mdkg_graph::config::load(root)?
            .graph_id
            .map(|g| g.to_string()),
    }
    .ok_or_else(|| {
        GraphError::usage(
            Code::ConfigInvalid,
            "serve needs a format 0.7 graph with a graph_id",
        )
        .with_hint(format!("run `{} migrate` first", mdkg_format::program::BIN))
    })
}

/// Refuses to serve, in ref mode, the graph `graph_id` when it's nested
/// below the checkout top: served calls bind a ref-mode clone's root
/// graph, so a nested graph's requests would reach that one instead. A
/// root nobody can place is refused too: started under this graph's id,
/// served calls could reach the root graph (#15491).
pub fn ref_mode_root(root: &Path, graph_id: &str) -> Result<(), GraphError> {
    let refused = |message: String| {
        GraphError::usage(Code::ApiUnsupported, message)
            .with_hint("serve the repository's root graph: run serve without --root")
    };
    match nested_root(root, graph_id) {
        Ok(None) => Ok(()),
        Ok(Some(at)) => Err(refused(format!(
            "serve can't serve the nested graph at {at} in ref mode yet"
        ))),
        Err(why) => Err(refused(format!(
            "serve can't tell whether {} is the checkout top: {why}",
            root.display()
        ))),
    }
}

/// The ref-mode graph `graph_id`'s root below the checkout top, when it
/// isn't the top: its recorded root, as the authority reader normalizes
/// it, or `root` itself when that isn't the top. An error when neither the
/// records nor git can say.
fn nested_root(root: &Path, graph_id: &str) -> Result<Option<String>, String> {
    use mdkg_graph::graphref;
    let recorded = graphref::resolve(root)
        .map_err(|e| e.message)?
        .and_then(|g| g.graph_roots.get(graph_id).cloned())
        .map(|r| graphref::normalize_root(&r))
        .filter(|r| !r.is_empty());
    if recorded.is_some() {
        return Ok(recorded);
    }
    let at = std::fs::canonicalize(root).map_err(|e| e.to_string())?;
    let top = mdkg_git::toplevel(&at)
        .and_then(std::fs::canonicalize)
        .map_err(|e| e.to_string())?;
    Ok((at != top).then(|| at.display().to_string()))
}

#[cfg(test)]
mod tests {
    use mdkg_format::Code;

    /// Review #15621: when git can't name the checkout top (here, a
    /// repository marked bare, where `--show-toplevel` fails), the nested
    /// check is an error, never "not nested". The authority reader runs
    /// the same lookup first, so this fails there; the later lookup can
    /// only fail on a transient fault after it.
    #[test]
    fn an_unknown_checkout_top_is_an_error() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-serve-top-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).expect("dir");
        // The fixture's git reads no inherited repository or config
        // variable (GIT_DIR, GIT_CONFIG and the rest): every GIT_* goes.
        let git = |args: &[&str]| {
            let mut cmd = std::process::Command::new("git");
            for (key, _) in std::env::vars_os() {
                if key.to_string_lossy().starts_with("GIT_") {
                    cmd.env_remove(key);
                }
            }
            cmd.args(args)
                .current_dir(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .expect("git")
        };
        let init = git(&["init", "-q"]);
        assert!(init.success());
        let bare = git(&["config", "core.bare", "true"]);
        assert!(bare.success());
        let found = super::nested_root(&dir, "01a19fa0-0000-7000-8000-000000000003");
        let refused = super::ref_mode_root(&dir, "01a19fa0-0000-7000-8000-000000000003");
        std::fs::remove_dir_all(&dir).ok();
        assert!(found.is_err(), "{found:?}");
        let refused = refused.expect_err("refused");
        assert_eq!(refused.diagnostic.code, Code::ApiUnsupported);
        assert!(
            refused.diagnostic.message.contains("can't tell whether"),
            "{}",
            refused.diagnostic.message
        );
    }

    #[test]
    fn ref_mode_names_the_committed_graph_and_a_checkout_needs_one() {
        let dir = std::env::temp_dir().join(format!("mdkg-serve-id-{}", mdkg_format::Uuid7::now()));
        std::fs::create_dir(&dir).expect("dir");
        let committed = super::graph_id(&dir, Some("01a19fa0-0000-7000-8000-000000000003"));
        let none = super::graph_id(&dir, None);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(
            committed.expect("committed"),
            "01a19fa0-0000-7000-8000-000000000003"
        );
        assert!(none.is_err(), "{none:?}");
    }
}
