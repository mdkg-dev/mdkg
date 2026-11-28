//! Lease figures, read from the coordinator's existing hash-chained log.

use mdkg_coord_sqlite::Store;
use mdkg_graph::GraphError;
use serde::Deserialize;

use super::graph::git;
use super::model::{LeaseStatsData, stats_data, window_ms};
use super::repo::Repo;
use crate::store::{git_error, store_error, store_error_in, unreachable_store};
use crate::{Call, Code, GraphRef, Report};

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StatsRequest {
    pub since: String,
}

impl Default for StatsRequest {
    fn default() -> Self {
        Self { since: "7d".into() }
    }
}

/// `lease stats`, through every interface's registry dispatcher.
pub(crate) fn stats(call: &Call, req: &StatsRequest) -> Report<LeaseStatsData> {
    let result = (|| -> Result<LeaseStatsData, GraphError> {
        let since = &req.since;
        let window = window_ms(since).ok_or_else(|| {
            GraphError::usage(
                Code::UsageInvalidArguments,
                format!("--since takes a whole number of days, hours or minutes, not {since:?}"),
            )
            .with_hint("for example --since 7d, --since 24h or --since 90m")
        })?;
        let now = call.clock().now_ms;
        let since_ms = now.saturating_sub(window);
        let repo = Repo::open(call.root(), None, None)?;
        let path = git::store_path(&repo.top).map_err(git_error)?;
        unreachable_store(&path)?;
        // The snapshot preflight's own read-only open, when it opened this
        // store just now: the call opens the store once.
        let store = match call.take_snapshot(&path) {
            Some(store) => store,
            None => Store::open_read_only(&path)
                .map_err(|e| store_error_in(e, Some(repo.command_root())))?,
        };
        let stats = match &store {
            Some(store) => store.lease_stats(since_ms, now).map_err(store_error)?,
            None => mdkg_coord_sqlite::lease_stats::LeaseStats {
                since_ms,
                ..Default::default()
            },
        };
        Ok(stats_data(&stats, since_ms))
    })();
    result.map_or_else(crate::op::failed, Report::ok)
}
