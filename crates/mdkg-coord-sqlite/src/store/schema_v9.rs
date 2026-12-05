//! Coordinator store subsystem table creation and Schema "9" structure
//! definitions, called inside `Store::finish_open` and
//! `check_coordinator_structure`.

use rusqlite::Transaction;

use crate::store::{Column, StoreError};

/// Expected column shapes for Schema "9" tables validated by
/// `check_coordinator_structure` (matched against live SQLite DDL in
/// `store::tests::the_reference_columns_are_the_schema_s`).
pub(crate) const REFERENCE_COLUMNS: &[(&str, &[Column])] = &[(
    "session_boot_dispositions",
    &[
        ("deadline_ms", "INTEGER", false, 0),
        ("disposition", "TEXT", true, 0),
        ("incarnation", "INTEGER", true, 0),
        ("reason", "TEXT", false, 0),
        ("recorded_ms", "INTEGER", true, 0),
        ("session_id", "TEXT", true, 1),
        ("turn", "INTEGER", true, 0),
    ],
)];

/// Returns the expected columns for a Schema "9" table, if known.
pub(crate) fn reference_columns(table: &str) -> Option<&'static [Column]> {
    REFERENCE_COLUMNS
        .iter()
        .find(|(name, _)| *name == table)
        .map(|(_, columns)| *columns)
}

/// Returns `(table_name, required)` for `check_coordinator_structure`.
/// `session_boot_dispositions` is required on Schema "9" and permitted absent
/// on earlier schemas (such as Schema "8") before migration.
pub(crate) fn coordinator_tables(schema: &str, mail: u8) -> Vec<(&'static str, bool)> {
    let ver = schema.parse::<u8>().ok();
    let mut tables = vec![
        ("meta", true),
        ("journal", true),
        ("state", true),
        ("events", true),
        ("log", matches!(ver, Some(3..=9))),
    ];
    tables.extend(
        [
            "msg_links",
            "msg_meta",
            "msg_deferred",
            "entries",
            "entry_events",
        ]
        .map(|table| (table, matches!(ver, Some(4..=9)))),
    );
    tables.extend(
        [
            "msg_rooms",
            "msg_members",
            "msg_messages",
            "msg_bodies",
            "msg_deliveries",
        ]
        .map(|table| (table, mail > 0)),
    );
    tables.push(("msg_decisions", mail >= 5));
    tables.push(("session_boot_dispositions", ver == Some(9)));
    tables
}

/// Creates the subsystem tables and indexes belonging to Schema "4" through "9":
/// ledger/flow tables (Schema "4"), watch lease/attempt/park tables (Schema "8"),
/// `session_boot_dispositions` (Schema "9"), and `queue_items` earliest-due
/// partial indexes when `queue_items` already exists (Schema "9").
pub(crate) fn create(tx: &Transaction<'_>) -> Result<(), StoreError> {
    crate::ledger::create(tx)?;
    crate::watch_cursor::create(tx)?;
    crate::session::create_schema_9(tx)?;
    crate::queue::create_schema_9(tx)?;
    Ok(())
}
