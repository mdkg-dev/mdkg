//! Expiring leases whose deadlines have passed, one per-grant command per lease.

use std::cell::RefCell;
use std::collections::BTreeSet;

use crate::store::store_error;
use mdkg_coord::{Command, LeaseId, Outcome};
use mdkg_coord_sqlite::Store;
use mdkg_graph::GraphError;

/// Expires `store`'s leases past their deadline ([`super::repo::Repo::expire_due`]),
/// which needs no repository: what a role or a turn needs before a claim.
pub fn expire_due(store: &mut Store, now: u64) -> Result<(), GraphError> {
    expire_due_after_check(store, now, || {})
}

fn expire_due_after_check(
    store: &mut Store,
    now: u64,
    after_fast_path: impl FnOnce(),
) -> Result<(), GraphError> {
    let has_due = store
        .coordinator()
        .map_err(store_error)?
        .due(now)
        .next()
        .is_some();
    if !has_due {
        return Ok(());
    }
    after_fast_path();
    let rest: RefCell<BTreeSet<LeaseId>> = RefCell::default();
    let chain = store
        .execute_with_optional_chain(
            |c| {
                let mut due: BTreeSet<LeaseId> = c.due(now).map(|l| l.id.clone()).collect();
                let Some(first) = due.pop_first() else {
                    return Ok(None);
                };
                *rest.borrow_mut() = due;
                Ok(Some(Command::Expire { lease: first, now }))
            },
            |_, last| {
                if last.error().is_some() {
                    return None;
                }
                rest.borrow_mut()
                    .pop_first()
                    .map(|lease| Command::Expire { lease, now })
            },
            None,
        )
        .map_err(store_error)?;
    let Some(chain) = chain else {
        return Ok(());
    };
    if let Some(error) = chain.outcomes.iter().find_map(Outcome::error) {
        return Err(super::model::refusal(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use mdkg_coord::{Mode, Scope};

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("mdkg-repo-{label}-{}", mdkg_format::Uuid7::now()));
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }
        fn db(&self) -> PathBuf {
            self.0.join("coord.sqlite")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn claim(owner: &str, scope: &str, now: u64) -> Command {
        Command::Claim {
            owner: owner.into(),
            scope: Scope::new(scope),
            mode: Mode::Exclusive,
            now,
            request: None,
            node: None,
            branch: None,
        }
    }

    fn counts(path: &Path) -> (i64, i64) {
        let conn = rusqlite::Connection::open(path).expect("sqlite");
        let journal: i64 = conn
            .query_row("SELECT count(*) FROM journal", [], |r| r.get(0))
            .expect("journal count");
        let log: i64 = conn
            .query_row("SELECT count(*) FROM log", [], |r| r.get(0))
            .expect("log count");
        (journal, log)
    }

    #[test]
    fn expire_due_toctou_empty_after_lock_writes_zero_journal_or_log_rows() {
        let dir = Scratch::new("toctou");
        let db = dir.db();
        // Open both stores before the race so neither enters Store::open during it.
        let mut winner = Store::open(&db, 1000).expect("winner store");
        let mut loser = Store::open(&db, 1000).expect("loser store");
        for scope in ["src/a.rs", "src/b.rs", "src/c.rs"] {
            winner.execute(&claim("lane-a", scope, 100)).expect("claim");
        }
        let (journal_before, log_before) = counts(&db);

        // Winner commits strictly between loser's positive fast-path read and
        // loser's locked IMMEDIATE recheck.
        let mut winner_ran = false;
        expire_due_after_check(&mut loser, 5000, || {
            winner_ran = true;
            expire_due(&mut winner, 5000).expect("winner expire_due");
        })
        .expect("loser expire_due returns Ok(()) on empty-after-lock");
        assert!(
            winner_ran,
            "loser must pass the unlocked fast-path check before the winner commits"
        );

        let (journal_after, log_after) = counts(&db);
        assert_eq!(
            journal_after - journal_before,
            3,
            "exact total journal delta"
        );
        assert_eq!(log_after - log_before, 3, "exact total log delta");
        let conn = rusqlite::Connection::open(&db).expect("sqlite");
        let expire_ops: i64 = conn
            .query_row(
                "SELECT count(*) FROM journal WHERE seq > ?1 AND json_extract(command, '$.op') = 'expire'",
                [journal_before],
                |r| r.get(0),
            )
            .expect("expire ops");
        assert_eq!(expire_ops, 3);
        winner.verify().expect("store replays cleanly");
    }

    #[test]
    fn expire_due_writes_n_per_grant_records_and_one_coordinator_snapshot() {
        let dir = Scratch::new("single-snap");
        let db = dir.db();
        let mut store = Store::open(&db, 1000).expect("store");
        for i in 0..5 {
            store
                .execute(&claim("lane-a", &format!("src/f{i}.rs"), 100))
                .expect("claim");
        }
        let conn = rusqlite::Connection::open(&db).expect("sqlite");
        conn.execute_batch(
            "CREATE TABLE state_writes (n INTEGER NOT NULL);
             INSERT INTO state_writes VALUES (0);
             CREATE TRIGGER count_state_insert AFTER INSERT ON state
             BEGIN UPDATE state_writes SET n = n + 1; END;
             CREATE TRIGGER count_state_update AFTER UPDATE ON state
             BEGIN UPDATE state_writes SET n = n + 1; END;",
        )
        .expect("triggers");
        let (journal_before, log_before) = counts(&db);

        expire_due(&mut store, 5000).expect("expire_due");

        let (journal_after, log_after) = counts(&db);
        let state_writes: i64 = conn
            .query_row("SELECT n FROM state_writes", [], |r| r.get(0))
            .expect("state_writes");
        assert_eq!(journal_after - journal_before, 5);
        assert_eq!(log_after - log_before, 5);
        assert_eq!(
            state_writes, 1,
            "expire_due must serialize and persist the coordinator snapshot once"
        );
        store.verify().expect("snapshot matches replay");
    }
}
