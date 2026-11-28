//! Projections: tables derived from the log's records, kept in the store
//! beside it, each knowing which record it's built through.
//!
//! - `projections(name, version, built_seq, built_ms)` holds one row per
//!   projection: the version of the code that built it, the log seq it's
//!   built through (every record of its kinds up to that seq is in its
//!   rows), and when it was brought there (unix ms).
//! - A writer that maintains a projection writes its rows, its record and
//!   its row here in one transaction. Records of its kinds that a writer
//!   appended without maintaining it (an older build) are caught up from
//!   `built_seq` through the log when the projection is next opened for
//!   writing, by the projection's own apply.
//! - A stored version older than this build's, or a projection whose
//!   records exist with no row, is rebuilt from its records only on an
//!   explicit request, and the rebuild is recorded (`projection.rebuilt`):
//!   never a silent one inside a read. A newer stored version is left to
//!   the build that knows it.
//! - A reader that can't write answers from the rows as they are and says
//!   how many records of the projection's kinds it's behind (`stale_by`).
//! - Each projection's records are found through a partial index on the
//!   log, made with its first row, so finding them costs the records of
//!   its kinds, never a scan of the whole log.
//!
//! The tables and index are created by the first write that needs them
//! (`CREATE ... IF NOT EXISTS`), with no store schema change.

use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::store::StoreError;

/// The record kind of a rebuild.
pub const REBUILT: &str = "projection.rebuilt";

/// The machine setting that bounds a rebuild, in milliseconds: a rebuild
/// that takes longer is still kept, and says so. The interface reads it
/// (the CLI from its own process) and passes it in; the store never reads
/// the environment.
pub const REBUILD_BUDGET_ENV: &str = "MDKG_PROJECTION_REBUILD_MS";

/// [`REBUILD_BUDGET_ENV`]'s default.
pub const DEFAULT_REBUILD_BUDGET: Duration = Duration::from_secs(2);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS projections (
    name TEXT PRIMARY KEY,
    version INTEGER NOT NULL,
    built_seq INTEGER NOT NULL,
    built_ms INTEGER NOT NULL
);
";

/// A projection's identity: its name, the version of the code that builds
/// it, and the record kinds it's built from.
#[derive(Debug)]
pub struct Projection {
    /// The row's name; also names its log index (`log_projection_<name>`),
    /// so it's lowercase ASCII letters, digits and `_`.
    pub name: &'static str,
    /// Raised whenever the rows' shape or meaning changes; a store built
    /// by an older version is rebuilt on request.
    pub version: u32,
    /// The record kinds the rows derive from.
    pub kinds: &'static [&'static str],
    /// A table every writer of those records creates in the same
    /// transaction as its first one: while it's absent there are none, so
    /// a store that never had the projection isn't searched for them.
    pub marker_table: &'static str,
}

/// Where a projection stands against the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// No row and no records of its kinds: nothing to build yet.
    Fresh,
    /// Built through `built_seq` with every record of its kinds.
    Current { built_seq: u64 },
    /// Built through `built_seq`; `by` records of its kinds came after,
    /// from a writer that didn't maintain it.
    Behind { built_seq: u64, by: u64 },
    /// Built by an older version (`from`), or never by any while records
    /// of its kinds exist (`None`): only a rebuild makes it usable.
    Rebuild { from: Option<u32> },
    /// Built by a newer version than this build's: left to that build.
    Newer { version: u32 },
}

/// One record of a projection's kinds, as the log holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Rec {
    pub seq: u64,
    pub kind: String,
    pub body: Map<String, Value>,
}

/// What a rebuild did ([`rebuild`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebuilt {
    /// The version it replaced; `None` when there was no row.
    pub from_version: Option<u32>,
    pub version: u32,
    /// The records it was built from, and the rows it holds after.
    pub records: u64,
    pub rows: u64,
    /// How long it took, and the budget it was given.
    pub ms: u64,
    pub budget_ms: u64,
    /// The `projection.rebuilt` record's seq.
    pub seq: u64,
}

impl Rebuilt {
    /// Whether it took longer than its budget.
    pub fn over_budget(&self) -> bool {
        self.ms > self.budget_ms
    }
}

/// The rebuild budget a [`REBUILD_BUDGET_ENV`] value names: a positive
/// number of milliseconds, else [`DEFAULT_REBUILD_BUDGET`].
pub fn rebuild_budget(setting: Option<&str>) -> Duration {
    setting
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map_or(DEFAULT_REBUILD_BUDGET, Duration::from_millis)
}

fn sql_int(n: u64) -> Result<i64, StoreError> {
    i64::try_from(n).map_err(|_| StoreError::Log(format!("{n} is out of range")))
}

fn has_table(conn: &Connection, name: &str) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

impl Projection {
    /// The SQL condition a record of its kinds meets. The same text is
    /// the log index's condition, so a query carrying it uses the index.
    /// It can also match a record that only mentions a kind; [`Self::of`]
    /// drops those.
    fn condition(&self) -> String {
        let terms: Vec<String> = self
            .kinds
            .iter()
            .map(|kind| format!("instr(record, '\"{kind}\"') > 0"))
            .collect();
        format!("({})", terms.join(" OR "))
    }

    fn index(&self) -> String {
        format!("log_projection_{}", self.name)
    }

    /// The record, when it's one of this projection's kinds.
    fn of(&self, seq: i64, text: &str) -> Result<Option<Rec>, StoreError> {
        let mut value: Value = serde_json::from_str(text)?;
        let kind = value["kind"].as_str().unwrap_or_default().to_string();
        if !self.kinds.contains(&kind.as_str()) {
            return Ok(None);
        }
        let body = match value["body"].take() {
            Value::Object(body) => body,
            _ => Map::new(),
        };
        Ok(Some(Rec {
            seq: u64::try_from(seq).unwrap_or_default(),
            kind,
            body,
        }))
    }

    /// Its records after `after`, oldest first.
    pub(crate) fn records_after(
        &self,
        conn: &Connection,
        after: u64,
    ) -> Result<Vec<Rec>, StoreError> {
        let sql = format!(
            "SELECT seq, record FROM log WHERE seq > ?1 AND {} ORDER BY seq",
            self.condition()
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let rows = stmt.query_map([sql_int(after)?], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, text) = row?;
            if let Some(rec) = self.of(seq, &text)? {
                out.push(rec);
            }
        }
        Ok(out)
    }

    /// Where it stands against the log, read in the caller's transaction.
    pub(crate) fn standing(&self, conn: &Connection) -> Result<Standing, StoreError> {
        let row: Option<(i64, i64)> = if has_table(conn, "projections")? {
            conn.query_row(
                "SELECT version, built_seq FROM projections WHERE name = ?1",
                [self.name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
        } else {
            None
        };
        let Some((version, built_seq)) = row else {
            let any = has_table(conn, self.marker_table)? && {
                let sql = format!(
                    "SELECT seq, record FROM log WHERE seq > 0 AND {} ORDER BY seq",
                    self.condition()
                );
                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query([])?;
                let mut found = false;
                while let Some(r) = rows.next()? {
                    if self.of(r.get(0)?, &r.get::<_, String>(1)?)?.is_some() {
                        found = true;
                        break;
                    }
                }
                found
            };
            return Ok(if any {
                Standing::Rebuild { from: None }
            } else {
                Standing::Fresh
            });
        };
        let version = u32::try_from(version).unwrap_or(u32::MAX);
        let built_seq = u64::try_from(built_seq).unwrap_or_default();
        Ok(if version > self.version {
            Standing::Newer { version }
        } else if version < self.version {
            Standing::Rebuild {
                from: Some(version),
            }
        } else {
            match self.records_after(conn, built_seq)?.len() as u64 {
                0 => Standing::Current { built_seq },
                by => Standing::Behind { built_seq, by },
            }
        })
    }

    /// Notes it built through `built_seq` by this version, now, making
    /// the table and the log index if they're missing.
    pub(crate) fn mark(&self, conn: &Connection, built_seq: u64) -> Result<(), StoreError> {
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS {} ON log(seq) WHERE {}",
            self.index(),
            self.condition()
        ))?;
        conn.execute(
            "INSERT INTO projections (name, version, built_seq, built_ms) VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT (name) DO UPDATE SET version = excluded.version, \
             built_seq = excluded.built_seq, built_ms = excluded.built_ms",
            params![
                self.name,
                self.version,
                sql_int(built_seq)?,
                sql_int(mdkg_format::time::now_ms())?
            ],
        )?;
        Ok(())
    }

    /// Hands its records after `built_seq` to `apply`, oldest first, all
    /// at once (so a projection can skip those a later record supersedes),
    /// and notes it built through the last one; returns how many. The
    /// caller holds the write lock and has found it [`Standing::Behind`].
    pub(crate) fn catch_up(
        &self,
        conn: &Connection,
        built_seq: u64,
        apply: impl FnOnce(&Connection, &[Rec]) -> Result<(), StoreError>,
    ) -> Result<u64, StoreError> {
        let records = self.records_after(conn, built_seq)?;
        let Some(last) = records.last().map(|r| r.seq) else {
            return Ok(0);
        };
        apply(conn, &records)?;
        self.mark(conn, last)?;
        Ok(records.len() as u64)
    }

    /// Rebuilds it from every record of its kinds: `build` clears its rows
    /// and builds them again from the records, returning how many rows it
    /// holds after. Records `projection.rebuilt` as `actor`, with what it
    /// replaced, the counts and how long it took; the caller holds the
    /// write lock, and commits the rows and the record together.
    pub(crate) fn rebuild(
        &self,
        conn: &Connection,
        actor: &str,
        from_version: Option<u32>,
        budget: Duration,
        build: impl FnOnce(&Connection, &[Rec]) -> Result<u64, StoreError>,
    ) -> Result<Rebuilt, StoreError> {
        let started = Instant::now();
        // The index first, so finding the records costs only theirs.
        self.mark(conn, 0)?;
        let records = self.records_after(conn, 0)?;
        let rows = build(conn, &records)?;
        let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        let body = json!({
            "name": self.name,
            "from_version": from_version,
            "version": self.version,
            "records": records.len(),
            "rows": rows,
            "ms": ms,
            "budget_ms": budget_ms,
        });
        let Value::Object(body) = body else {
            unreachable!("a JSON object literal")
        };
        let (seq, _) = crate::log::append(
            conn,
            actor,
            REBUILT,
            vec![format!("projection:{}", self.name)],
            body,
        )?;
        self.mark(conn, seq)?;
        Ok(Rebuilt {
            from_version,
            version: self.version,
            records: records.len() as u64,
            rows,
            ms,
            budget_ms,
            seq,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    const KIND: &str = "test.counted";
    const COUNTER: Projection = Projection {
        name: "test_counter",
        version: 2,
        kinds: &[KIND],
        marker_table: "test_counts",
    };

    /// A projection counting `test.counted` records by their `key`.
    fn apply(conn: &Connection, rec: &Rec) -> Result<(), StoreError> {
        let key = rec.body["key"].as_str().unwrap_or_default();
        conn.execute(
            "INSERT INTO test_counts (key, n) VALUES (?1, 1) \
             ON CONFLICT (key) DO UPDATE SET n = n + 1",
            [key],
        )?;
        Ok(())
    }

    fn build(conn: &Connection, records: &[Rec]) -> Result<u64, StoreError> {
        conn.execute("DELETE FROM test_counts", [])?;
        for rec in records {
            apply(conn, rec)?;
        }
        Ok(conn.query_row("SELECT count(*) FROM test_counts", [], |r| {
            r.get::<_, i64>(0)
        })? as u64)
    }

    struct Fixture {
        store: Store,
        _dir: tempdir::Dir,
    }

    mod tempdir {
        pub struct Dir(pub std::path::PathBuf);
        impl Drop for Dir {
            fn drop(&mut self) {
                std::fs::remove_dir_all(&self.0).ok();
            }
        }
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-projection-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::remove_dir_all(&dir).ok();
            std::fs::create_dir_all(&dir).expect("dir");
            let store = Store::open(&dir.join("coord.sqlite"), 60_000).expect("store");
            store
                .conn
                .execute_batch(
                    "CREATE TABLE IF NOT EXISTS test_counts (key TEXT PRIMARY KEY, n INTEGER)",
                )
                .expect("table");
            Self {
                store,
                _dir: tempdir::Dir(dir),
            }
        }

        /// An append by a writer that doesn't maintain the projection.
        fn append(&self, kind: &str, key: &str) -> u64 {
            let mut body = Map::new();
            body.insert("key".into(), key.into());
            crate::log::append(&self.store.conn, "tester", kind, vec![], body)
                .expect("append")
                .0
        }

        fn counts(&self) -> Vec<(String, i64)> {
            let mut stmt = self
                .store
                .conn
                .prepare("SELECT key, n FROM test_counts ORDER BY key")
                .expect("counts");
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("rows")
                .map(|r| r.expect("row"))
                .collect()
        }

        fn standing(&self) -> Standing {
            COUNTER.standing(&self.store.conn).expect("standing")
        }

        fn rebuilt_records(&self) -> usize {
            COUNTER_REBUILT
                .records_after(&self.store.conn, 0)
                .expect("records")
                .into_iter()
                .filter(|r| r.body["name"] == COUNTER.name)
                .count()
        }
    }

    /// Finds `projection.rebuilt` records, the way a projection finds its own.
    const COUNTER_REBUILT: Projection = Projection {
        name: "test_rebuilt",
        version: 1,
        kinds: &[REBUILT],
        marker_table: "projections",
    };

    #[test]
    fn a_store_without_its_records_is_fresh_and_its_records_ask_for_a_rebuild() {
        let f = Fixture::new();
        assert_eq!(f.standing(), Standing::Fresh);
        // A record that only mentions the kind isn't one.
        f.append("test.other", &format!("\"{KIND}\""));
        assert_eq!(f.standing(), Standing::Fresh);
        f.append(KIND, "a");
        assert_eq!(f.standing(), Standing::Rebuild { from: None });
    }

    #[test]
    fn an_older_writers_records_are_caught_up_to_the_same_rows() {
        let f = Fixture::new();
        f.append(KIND, "a");
        let built = COUNTER
            .rebuild(&f.store.conn, "tester", None, DEFAULT_REBUILD_BUDGET, build)
            .expect("rebuild");
        assert_eq!((built.records, built.rows), (1, 1));
        assert_eq!(
            f.standing(),
            Standing::Current {
                built_seq: built.seq
            }
        );
        // An older writer appends without maintaining it.
        f.append(KIND, "a");
        f.append("test.other", "b");
        let last = f.append(KIND, "b");
        assert_eq!(
            f.standing(),
            Standing::Behind {
                built_seq: built.seq,
                by: 2
            }
        );
        let applied = COUNTER
            .catch_up(&f.store.conn, built.seq, |c, records| {
                records.iter().try_for_each(|rec| apply(c, rec))
            })
            .expect("catch up");
        assert_eq!(applied, 2);
        assert_eq!(f.standing(), Standing::Current { built_seq: last });
        let caught_up = f.counts();
        assert_eq!(caught_up, [("a".to_string(), 2), ("b".to_string(), 1)]);
        // A rebuild from the whole log gives the same rows.
        COUNTER
            .rebuild(
                &f.store.conn,
                "tester",
                Some(2),
                DEFAULT_REBUILD_BUDGET,
                build,
            )
            .expect("rebuild");
        assert_eq!(f.counts(), caught_up);
    }

    #[test]
    fn a_version_change_asks_for_one_recorded_rebuild_and_a_newer_one_is_left_alone() {
        let f = Fixture::new();
        f.append(KIND, "a");
        COUNTER
            .rebuild(&f.store.conn, "tester", None, DEFAULT_REBUILD_BUDGET, build)
            .expect("rebuild");
        assert_eq!(f.rebuilt_records(), 1);
        f.store
            .conn
            .execute("UPDATE projections SET version = 1", [])
            .expect("older");
        assert_eq!(f.standing(), Standing::Rebuild { from: Some(1) });
        let rebuilt = COUNTER
            .rebuild(
                &f.store.conn,
                "tester",
                Some(1),
                DEFAULT_REBUILD_BUDGET,
                build,
            )
            .expect("rebuild");
        assert_eq!(rebuilt.from_version, Some(1));
        assert_eq!(f.rebuilt_records(), 2);
        assert!(matches!(f.standing(), Standing::Current { .. }));
        f.store
            .conn
            .execute("UPDATE projections SET version = 3", [])
            .expect("newer");
        assert_eq!(f.standing(), Standing::Newer { version: 3 });
    }

    #[test]
    fn finding_its_records_uses_the_log_index() {
        let f = Fixture::new();
        COUNTER.mark(&f.store.conn, 0).expect("mark");
        let plan: Vec<String> = f
            .store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT seq, record FROM log WHERE seq > ?1 AND {} \
                 ORDER BY seq",
                COUNTER.condition()
            ))
            .expect("plan")
            .query_map([0], |r| r.get::<_, String>(3))
            .expect("rows")
            .map(|r| r.expect("row"))
            .collect();
        assert!(
            plan.iter()
                .any(|p| p.contains("log_projection_test_counter")),
            "{plan:?}"
        );
    }
}
