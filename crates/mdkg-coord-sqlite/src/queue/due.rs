//! Indexed earliest-due queue query (Schema "9").
//!
//! Returns the earliest pending (claimable) queue item with a `deadline_ms`
//! matching optional handler(s) and deadline window in one SQLite read
//! transaction using partial covering-order indexes, avoiding full-table or
//! bounded-list polling scans.

use std::collections::BTreeSet;
use std::fmt;

use rusqlite::{Connection, Row, params_from_iter};

use crate::queue::{
    ItemRow, Live, QueueError, check_token, i, item_columns, item_row, live, present, view,
};
use crate::store::{Store, StoreError};

/// Maximum number of distinct handlers accepted in a single [`DueFilter`],
/// keeping the single-statement `UNION ALL` well below SQLite's
/// `SQLITE_MAX_COMPOUND_SELECT` limit.
pub const MAX_DUE_HANDLERS: usize = 64;

/// Partial indexes backing O(log N) earliest-due lookups by handler or globally.
pub(crate) const DUE_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS queue_items_due
    ON queue_items (state, handler, deadline_ms, priority, pos)
    WHERE deadline_ms IS NOT NULL;
CREATE INDEX IF NOT EXISTS queue_items_due_all
    ON queue_items (state, deadline_ms, priority, pos)
    WHERE deadline_ms IS NOT NULL;
";

/// Which deadline window [`Store::queue_earliest_due`] matches against `now_ms`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DueState {
    /// Any claimable item with a `deadline_ms` (immediate-due or future-due).
    #[default]
    Any,
    /// Only claimable items already due at `now_ms` (`deadline_ms <= now_ms`).
    Ready,
    /// Only claimable items due strictly after `now_ms` (`deadline_ms > now_ms`).
    Future,
}

impl DueState {
    pub const ALL: [Self; 3] = [Self::Any, Self::Ready, Self::Future];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Ready => "ready",
            Self::Future => "future",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.as_str() == text)
    }
}

impl fmt::Display for DueState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Filter for [`Store::queue_earliest_due`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DueFilter {
    /// Only items handled by one of these handlers (empty = any handler;
    /// at most [`MAX_DUE_HANDLERS`] distinct handlers).
    pub handlers: Vec<String>,
    /// Which deadline window relative to `now_ms` (`Any`, `Ready`, or `Future`).
    pub due: DueState,
    /// Optional explicit lower bound: only items with `deadline_ms > after_ms`.
    pub after_ms: Option<u64>,
    /// Optional explicit upper bound: only items with `deadline_ms <= until_ms`.
    pub until_ms: Option<u64>,
}

/// The earliest-due claimable queue item matching a [`DueFilter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EarliestDue {
    /// The earliest matching due timestamp in milliseconds since the epoch.
    pub deadline_ms: u64,
    /// Whether this item is already due at `now_ms` (`deadline_ms <= now_ms`).
    pub due_now: bool,
    /// Matching item metadata (a stranded claim is presented as `open`/`requeue`).
    pub item: ItemRow,
}

/// Creates the Schema "9" earliest-due indexes when `queue_items` exists.
pub(crate) fn create_indexes_if_present(conn: &Connection) -> Result<(), StoreError> {
    if present(conn)? {
        conn.execute_batch(DUE_INDEXES)?;
    }
    Ok(())
}

/// Row reader that captures `pos` alongside [`item_row`] for exact tie-breaking
/// between open items and stranded claims.
fn positioned_item(r: &Row<'_>) -> rusqlite::Result<(i64, ItemRow)> {
    let pos: i64 = r.get(20)?;
    Ok((pos, item_row(r)?))
}

fn rank(pos: i64, item: &ItemRow) -> (u64, u8, i64) {
    (item.deadline_ms.unwrap_or(u64::MAX), item.priority, pos)
}

fn better(
    current: Option<(i64, ItemRow)>,
    candidate: Option<(i64, ItemRow)>,
) -> Option<(i64, ItemRow)> {
    match (current, candidate) {
        (None, c) => c,
        (a, None) => a,
        (Some(a), Some(b)) => {
            if rank(b.0, &b.1) < rank(a.0, &a.1) {
                Some(b)
            } else {
                Some(a)
            }
        }
    }
}

/// Builds the single SQL statement and parameter vector executed by
/// [`Store::queue_earliest_due`].
///
/// Combines in one `UNION ALL` statement:
/// - **Open arm(s):** one indexed `LIMIT 1` seek on `queue_items_due_all` (when
///   `handlers` is empty) or one indexed `LIMIT 1` seek per distinct handler on
///   `queue_items_due` (`1..=MAX_DUE_HANDLERS` handlers).
/// - **Stranded managed-claim arm:** one indexed seek on `queue_items_claims`
///   (`state = 'claimed' AND claim_incarnation < ?live`) without `ORDER BY`.
/// - **Stranded expired-lease arm** (when `live.leases` is true): one indexed
///   seek on `queue_items_leases` (`state = 'claimed' AND lease_until_ms <= ?now`)
///   without `ORDER BY`.
///
/// Unary `+` on `deadline_ms` and `handler` in the stranded arms keeps SQLite
/// strictly on `queue_items_claims` / `queue_items_leases` (never walking live
/// claims via the deadline indexes) with zero table scans and zero temporary
/// B-trees; the caller maps stranded rows through [`view`] and folds candidates
/// by `(deadline_ms, priority, pos)`.
pub(crate) fn build_due_query(
    handlers: &BTreeSet<&str>,
    lower_exclusive: Option<i64>,
    upper_inclusive: Option<i64>,
    live: &Live,
) -> (String, Vec<rusqlite::types::Value>) {
    let cols = item_columns(live.leases);
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    for handler in handlers {
        args.push((*handler).to_owned().into());
    }
    let mut open_bounds = String::new();
    let mut stranded_bounds = String::new();
    if let Some(lo) = lower_exclusive {
        args.push(lo.into());
        let idx = args.len();
        open_bounds.push_str(&format!(" AND deadline_ms > ?{idx}"));
        stranded_bounds.push_str(&format!(" AND +deadline_ms > ?{idx}"));
    }
    if let Some(hi) = upper_inclusive {
        args.push(hi.into());
        let idx = args.len();
        open_bounds.push_str(&format!(" AND deadline_ms <= ?{idx}"));
        stranded_bounds.push_str(&format!(" AND +deadline_ms <= ?{idx}"));
    }
    args.push(live.incarnation.into());
    let inc_idx = args.len();
    let now_idx = if live.leases {
        args.push(live.now_ms.into());
        Some(args.len())
    } else {
        None
    };

    let stranded_handlers = if handlers.is_empty() {
        String::new()
    } else {
        let marks: Vec<String> = (1..=handlers.len()).map(|i| format!("?{i}")).collect();
        format!(" AND +handler IN ({})", marks.join(", "))
    };

    let mut arms: Vec<String> = Vec::with_capacity(handlers.len().max(1) + 2);
    if handlers.is_empty() {
        arms.push(format!(
            "SELECT * FROM (SELECT {cols}, pos FROM queue_items \
             WHERE state = 'open' AND deadline_ms IS NOT NULL{open_bounds} \
             ORDER BY deadline_ms, priority, pos LIMIT 1)"
        ));
    } else {
        for idx in 1..=handlers.len() {
            arms.push(format!(
                "SELECT * FROM (SELECT {cols}, pos FROM queue_items \
                 WHERE state = 'open' AND handler = ?{idx} AND deadline_ms IS NOT NULL{open_bounds} \
                 ORDER BY deadline_ms, priority, pos LIMIT 1)"
            ));
        }
    }
    arms.push(format!(
        "SELECT {cols}, pos FROM queue_items \
         WHERE state = 'claimed' AND claim_incarnation IS NOT NULL AND claim_incarnation < ?{inc_idx} \
         AND +deadline_ms IS NOT NULL{stranded_bounds}{stranded_handlers}"
    ));
    if let Some(now_idx) = now_idx {
        arms.push(format!(
            "SELECT {cols}, pos FROM queue_items \
             WHERE state = 'claimed' AND lease_until_ms IS NOT NULL AND lease_until_ms <= ?{now_idx} \
             AND claim_incarnation IS NULL AND +deadline_ms IS NOT NULL{stranded_bounds}{stranded_handlers}"
        ));
    }
    (arms.join(" UNION ALL "), args)
}

/// Executes [`build_due_query`] in one statement, projects stranded claims
/// through [`view`] so they present as `open`/`requeue`, and returns the best
/// `(deadline_ms, priority, pos)` candidate.
fn earliest_claimable(
    conn: &Connection,
    handlers: &BTreeSet<&str>,
    lower_exclusive: Option<i64>,
    upper_inclusive: Option<i64>,
    live: &Live,
) -> Result<Option<(i64, ItemRow)>, StoreError> {
    let (sql, args) = build_due_query(handlers, lower_exclusive, upper_inclusive, live);
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query_map(params_from_iter(args.iter()), positioned_item)?;
    let mut best = None;
    for row in &mut rows {
        let (pos, item) = row?;
        let item = view(item, live);
        best = better(best, Some((pos, item)));
    }
    Ok(best)
}

impl Store {
    /// Returns the earliest-due claimable queue item (including stranded claims
    /// presented as `open`/`requeue`, matching `queue_list`, `queue_show`, and
    /// `queue_summary`) matching `filter` at `now_ms`, or `None` when none
    /// exists. Executes a single indexed `UNION ALL` SQL statement in one read
    /// transaction and never returns live claimed, completed, cancelled,
    /// null-deadline, or mismatched-handler items.
    pub fn queue_earliest_due(
        &self,
        filter: &DueFilter,
        now_ms: u64,
    ) -> Result<Option<EarliestDue>, QueueError> {
        let mut handlers = BTreeSet::new();
        for handler in &filter.handlers {
            check_token("handler", handler)?;
            handlers.insert(handler.as_str());
            if handlers.len() > MAX_DUE_HANDLERS {
                return Err(QueueError::Field {
                    field: "handler",
                    why: format!("takes at most {MAX_DUE_HANDLERS} distinct handlers"),
                });
            }
        }
        let now_i = i(now_ms);
        let mut lower_exclusive = filter.after_ms.map(i);
        let mut upper_inclusive = filter.until_ms.map(i);
        match filter.due {
            DueState::Any => {}
            DueState::Ready => {
                upper_inclusive = Some(upper_inclusive.map_or(now_i, |hi| hi.min(now_i)));
            }
            DueState::Future => {
                lower_exclusive = Some(lower_exclusive.map_or(now_i, |lo| lo.max(now_i)));
            }
        }
        if let (Some(lo), Some(hi)) = (lower_exclusive, upper_inclusive)
            && lo >= hi
        {
            return Ok(None);
        }
        let tx = self.conn.unchecked_transaction()?;
        if !present(&tx)? {
            return Ok(None);
        }
        let live = live(&tx, now_ms)?;
        let Some((_, item)) =
            earliest_claimable(&tx, &handlers, lower_exclusive, upper_inclusive, &live)?
        else {
            return Ok(None);
        };
        let deadline_ms = item.deadline_ms.unwrap_or_default();
        Ok(Some(EarliestDue {
            deadline_ms,
            due_now: deadline_ms <= now_ms,
            item,
        }))
    }
}
