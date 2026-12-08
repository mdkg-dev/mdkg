//! Persisting journal records, coordinator events, and the state snapshot.

use mdkg_coord::{Command, Coordinator, Outcome};
use rusqlite::{Transaction, params};

use super::{Store, StoreError};

impl Store {
    pub(crate) fn save(
        tx: &Transaction<'_>,
        seq: i64,
        command: &Command,
        outcome: &Outcome,
        coordinator: &mut Coordinator,
    ) -> Result<(), StoreError> {
        Self::save_record(tx, seq, command, outcome, coordinator)?;
        Self::save_snapshot(tx, seq, coordinator)
    }

    pub(super) fn save_record(
        tx: &Transaction<'_>,
        seq: i64,
        command: &Command,
        outcome: &Outcome,
        coordinator: &mut Coordinator,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO journal (seq, command, outcome) VALUES (?1, ?2, ?3)",
            params![
                seq,
                serde_json::to_string(command)?,
                serde_json::to_string(outcome)?
            ],
        )?;
        crate::log::append_command(tx, seq, command, outcome, coordinator)?;
        if let (
            Command::SetWork {
                leaf,
                status: Some(status),
                changeset: Some(id),
                ..
            },
            Outcome::Done,
        ) = (command, outcome)
            && status == "done"
        {
            let changeset = coordinator.changesets().find(|c| &c.id == id);
            let node = changeset
                .and_then(|c| coordinator.lease(&c.lease))
                .and_then(|l| l.node.as_deref())
                .unwrap_or(leaf.as_str());
            let revision = changeset
                .and_then(|c| c.changes.get(leaf))
                .and_then(Option::as_ref)
                .cloned()
                .unwrap_or_else(|| {
                    changeset.and_then(|c| c.source.as_ref()).map_or_else(
                        || format!("changeset:{id}"),
                        |s| format!("commit:{}", s.commit),
                    )
                });
            crate::activity::record_completion(tx, seq, leaf.as_str(), node, &revision)?;
        }
        for event in coordinator.drain_events() {
            tx.execute(
                "INSERT INTO events (seq, event) VALUES (?1, ?2)",
                params![seq, serde_json::to_string(&event)?],
            )?;
        }
        Ok(())
    }

    pub(super) fn save_snapshot(
        tx: &Transaction<'_>,
        seq: i64,
        coordinator: &Coordinator,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO state (id, seq, coordinator) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET seq = excluded.seq, coordinator = excluded.coordinator",
            params![seq, serde_json::to_string(coordinator)?],
        )?;
        Ok(())
    }
}
