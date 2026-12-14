//! Conversion of committed work definitions to the store's local work folder.

mod apply;
mod plan;

use mdkg_format::program::BIN;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::leases::repo::Repo;
use crate::{Call, Code, GraphError, GraphRef, Report};

/// The plan-only request or the exact hash of the plan to apply.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LocalizeRequest {
    #[serde(default, deserialize_with = "crate::op::flag")]
    pub dry_run: bool,
    pub apply: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct MoveRecord {
    pub id: String,
    /// The original graph-relative path.
    pub from: String,
    /// The absolute local path.
    pub to: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct LocalizeData {
    pub plan: String,
    pub applied: bool,
    pub already_local: bool,
    pub local_work: String,
    pub nodes: Vec<MoveRecord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// A retained copy of the original .mdkg, outside git.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
}

fn data(
    p: &plan::Plan,
    applied: bool,
    commit: Option<String>,
    backup: Option<String>,
) -> LocalizeData {
    LocalizeData {
        plan: p.hash(),
        applied,
        already_local: p.already_local,
        local_work: p.local_work.to_string_lossy().into_owned(),
        nodes: p
            .nodes
            .iter()
            .map(|n| MoveRecord {
                id: n.id.clone(),
                from: n.path.clone(),
                to: p
                    .local_work
                    .join(format!("{}.md", n.id))
                    .to_string_lossy()
                    .into_owned(),
            })
            .collect(),
        commit,
        backup,
    }
}

/// Check the graph root and store upgrade policy for `work localize --apply`
/// before the CLI's write gate creates a lock or recovers a journal.
/// [`localize`] reports a checkout that fails to open or uses a graph ref.
pub fn refuse_unwritable_root_at(
    folder: &std::path::Path,
    git_config: Option<&[std::path::PathBuf]>,
) -> Result<(), GraphError> {
    let Ok(repo) = Repo::open(folder, git_config, None) else {
        return Ok(());
    };
    if repo.mode.is_some() || crate::config::configured_ref(&repo.top).unwrap_or(true) {
        return Ok(());
    }
    apply::preflight(&repo)
}

/// Localize one checkout's work definitions. The checkout's graph is the
/// input; a graph bound to a Git ref already keeps its new work local.
pub(crate) fn localize(call: &Call, req: &LocalizeRequest) -> Report<LocalizeData> {
    let mut notices = Vec::new();
    let result = (|| {
        if call.read_only() {
            return Err(GraphError::usage(
                Code::StoreReadOnly,
                "work localize requires a call opened for writes",
            ));
        }
        let mode = match (req.dry_run, req.apply.as_deref()) {
            (true, None) => None,
            (false, Some(hash)) => Some(hash),
            _ => {
                return Err(GraphError::usage(
                    Code::UsageInvalidArguments,
                    "choose either dry-run or a plan hash to apply",
                ));
            }
        };
        let repo = Repo::open(call.folder(), call.inputs.git_config_files.as_deref(), None)?;
        if repo.mode.is_some() || crate::config::configured_ref(&repo.top)? {
            return Err(crate::leases::graph::graph_error(
                "graph.unsupported",
                "work localize doesn't run on a graph on the graph ref",
            )
            .with_hint(format!(
                "run it in checkout mode before `{BIN} install` moves the clone to the graph ref; a new \
                 ref-mode graph already keeps work local"
            )));
        }
        // The CLI already holds the graph checkout's writer guard for `--apply`.
        // Previews inspect checkout state without creating locks or recovering
        // crashed writer journals.
        let _writer = if mode.is_some() {
            // A graph root this user can't write is refused before anything
            // localize makes. The CLI runs this check
            // ([`refuse_unwritable_root_at`]) before its write gate takes the
            // writers' lock or recovers a crashed writer's journal, and the
            // call below finds that lock held. MCP and other in-process
            // callers take no gate first: they meet this check, then take the
            // lock below. A checkout that isn't a registered graph checkout
            // takes none.
            apply::preflight(&repo)?;
            mdkg_session::install::worktree::lock_graph_writer_unless_held(&repo.top)
                .map_err(mdkg_session::RunError::into_graph_error)?
        } else {
            if let Some(msg) = mdkg_session::install::worktree::inspect_graph_writable(&repo.top)
                .map_err(mdkg_session::RunError::into_graph_error)?
            {
                return Err(GraphError::conflict(Code::GraphCheckoutDirty, msg).with_hint(
                    "run a writing graph command to recover the interrupted graph write journal \
                     automatically, then rerun `work localize --dry-run`",
                ));
            }
            None
        };
        match mode {
            Some(hash) => apply::apply(call, &repo, hash, &mut notices),
            None => plan::build(&repo).map(|p| data(&p, false, None, None)),
        }
    })();
    let mut report = result.map_or_else(crate::op::failed, Report::ok);
    for notice in notices {
        if !report.diagnostics.contains(&notice) {
            report.diagnostics.push(notice);
        }
    }
    report
}
