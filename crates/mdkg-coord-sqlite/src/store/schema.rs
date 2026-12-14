//! Coordinator store subsystem table creation and schema structure
//! definitions, called inside `Store::finish_open` and
//! `check_coordinator_structure`.

use rusqlite::Transaction;

use crate::store::{Column, StoreError};

/// Expected column shapes for session tables validated by
/// `check_coordinator_structure` (matched against live SQLite DDL in
/// `store::tests::the_reference_columns_are_the_schema_s`).
pub(crate) const REFERENCE_COLUMNS: &[(&str, &[Column])] = &[
    (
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
    ),
    (
        "session_abandonments",
        &[
            ("actor", "TEXT", true, 0),
            ("attestation", "TEXT", true, 0),
            ("boot_id", "TEXT", false, 0),
            ("cancelled", "TEXT", true, 0),
            ("cause", "TEXT", true, 0),
            ("harness_session_reason", "TEXT", false, 0),
            ("incarnation", "INTEGER", true, 0),
            ("log_seq", "INTEGER", true, 0),
            ("pid", "INTEGER", false, 0),
            ("pid_start", "TEXT", false, 0),
            ("predecessor", "TEXT", true, 0),
            ("recorded_ms", "INTEGER", true, 0),
            ("released", "TEXT", true, 0),
            ("reopened", "TEXT", true, 0),
            ("session_id", "TEXT", true, 1),
            ("turn", "INTEGER", true, 0),
        ],
    ),
];

/// Returns the expected columns for a session table, if known.
pub(crate) fn reference_columns(table: &str) -> Option<&'static [Column]> {
    REFERENCE_COLUMNS
        .iter()
        .find(|(name, _)| *name == table)
        .map(|(_, columns)| *columns)
}

/// Returns `(table_name, required)` for `check_coordinator_structure`.
/// Require boot dispositions from schema 9 and abandonment receipts from 10.
pub(crate) fn coordinator_tables(schema: &str, mail: u8) -> Vec<(&'static str, bool)> {
    let ver = schema.parse::<u8>().ok();
    let mut tables = vec![
        ("meta", true),
        ("journal", true),
        ("state", true),
        ("events", true),
        ("log", matches!(ver, Some(3..=10))),
    ];
    tables.extend(
        [
            "msg_links",
            "msg_meta",
            "msg_deferred",
            "entries",
            "entry_events",
        ]
        .map(|table| (table, matches!(ver, Some(4..=10)))),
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
    tables.push(("session_boot_dispositions", matches!(ver, Some(9..=10))));
    tables.push(("session_abandonments", ver == Some(10)));
    tables
}

/// Creates the subsystem tables and indexes belonging to Schema "4" through "10":
/// ledger/flow tables (Schema "4"), watch lease/attempt/park tables (Schema "8"),
/// `session_boot_dispositions` (Schema "9"), and `queue_items` earliest-due
/// partial indexes when `queue_items` already exists (Schema "9"), plus
/// abandonment receipts (Schema "10").
pub(crate) fn create(tx: &Transaction<'_>) -> Result<(), StoreError> {
    crate::ledger::create(tx)?;
    crate::watch_cursor::create(tx)?;
    crate::session::create_schema_9(tx)?;
    crate::queue::create_schema_9(tx)?;
    crate::session::create_schema_10(tx)?;
    Ok(())
}

/// The upgrader holds the write lock and has not written anything yet.
/// Check the published copy with the restore reader before changing schema.
pub(super) fn verified_backup(
    path: &std::path::Path,
    from: &str,
    to: &str,
) -> Result<(std::path::PathBuf, bool), StoreError> {
    let reader = super::open_durable(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| StoreError::Backup(e.to_string()))?;
    let (copy, weak) = super::back_up_noting(&reader, path, from, to)?;
    let verify = || {
        let (source, schema, mail, _) = super::validate_restore_source(path, &copy)?;
        super::injected("verify_upgrade_copy")?;
        if super::label(&schema, mail.as_deref()) != from
            || super::meta(&source, "store_id")? != super::meta(&reader, "store_id")?
        {
            return Err(StoreError::Backup(
                "upgrade copy identity or version changed".into(),
            ));
        }
        super::check_coordinator_structure(&source, &schema)
    };
    if let Err(e) = verify() {
        super::remove_copy(&copy);
        return Err(StoreError::Backup(e.to_string()));
    }
    Ok((copy, weak))
}
