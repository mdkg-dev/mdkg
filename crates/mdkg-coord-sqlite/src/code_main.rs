//! Code main: which commits the repository's code base ref has, and which
//! nodes their `Task:` trailers name, kept beside the log that records
//! each move of the ref, so "is this on main" is a key lookup and never a
//! git process.
//!
//! - `main_ref` holds each observed ref's tip and the seq of the record
//!   that moved it there; `main_commits` every commit in that tip's
//!   history; `main_tasks` every node a `Task:` trailer of one of those
//!   commits names, by UUID.
//! - An observation reads the ref and walks only what it added, in-process
//!   ([`mdkg_git::history::ref_advance`]), and writes its rows and its
//!   record in one transaction: `main.advanced`, or `main.rewritten` when
//!   the old tip isn't in the new one's history (its rows are then built
//!   again from the new tip). A reader never sees rows without their
//!   record, or a record without its rows.
//! - A first observation, and one after a rewrite, walk the tip's whole
//!   history, so they run only when the caller asks for that (`whole`);
//!   otherwise they record nothing and say so.
//! - The tables are created by the first observation that writes
//!   (`CREATE TABLE IF NOT EXISTS`), with no schema change: a store none
//!   observed has none, and reads as unobserved.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use mdkg_git::history::CommitMessage;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::{Map, Value, json};

use crate::projection::{Projection, Rebuilt, Rec, Standing};
use crate::store::{Store, StoreError};

/// The record kind of a fast-forward (or of a first observation).
pub const ADVANCED: &str = "main.advanced";
/// The record kind of a move to a tip whose history lacks the old one.
pub const REWRITTEN: &str = "main.rewritten";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS main_ref (
    ref_name TEXT PRIMARY KEY,
    tip TEXT NOT NULL,
    observed_seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS main_commits (
    ref_name TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    added_seq INTEGER NOT NULL,
    PRIMARY KEY (ref_name, commit_id)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS main_tasks (
    ref_name TEXT NOT NULL,
    task_uuid TEXT NOT NULL,
    commit_id TEXT NOT NULL,
    added_seq INTEGER NOT NULL,
    PRIMARY KEY (ref_name, task_uuid, commit_id)
) WITHOUT ROWID;
";

/// Code main as a projection ([`crate::projection`]): built from its
/// `main.*` records, each walked again in-process when it's caught up or
/// rebuilt, so rows built from the records equal the ones written beside
/// them.
pub const PROJECTION: Projection = Projection {
    name: "code_main",
    version: 1,
    kinds: &[ADVANCED, REWRITTEN],
    marker_table: "main_ref",
};

/// What an observation found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainChange {
    /// The ref is at the tip last recorded.
    Unchanged,
    /// Recorded a fast-forward, or a first observation (`main.advanced`).
    Advanced,
    /// Recorded a move to a tip whose history lacks the old one
    /// (`main.rewritten`), rebuilding the rows from the new tip.
    Rewritten,
    /// Never observed, and the whole walk wasn't asked for: nothing
    /// recorded.
    Unobserved,
    /// Rewritten since the last observation, and the whole walk wasn't
    /// asked for: nothing recorded, and the rows still hold the old tip's
    /// history.
    RewritePending,
    /// The projection was built by an older version (`from`), or by none
    /// while its records exist, and the whole walk a rebuild takes wasn't
    /// asked for: nothing recorded.
    RebuildPending { from: Option<u32> },
    /// A newer build maintains the projection (its `version`): nothing
    /// recorded, and its rows aren't this build's to read.
    Newer { version: u32 },
    /// The ref names no commit: nothing recorded.
    NoRef,
}

/// An observation of code main ([`Store::observe_code_main`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainObserved {
    pub change: MainChange,
    /// The tip recorded before this observation.
    pub from: Option<String>,
    /// The ref's commit now; `None` when it names none.
    pub tip: Option<String>,
    /// The commits and distinct nodes the record added.
    pub commits: u64,
    pub tasks: u64,
    /// The record's seq, when one was written.
    pub seq: Option<u64>,
    /// The records another writer appended that this observation caught
    /// the projection up on first.
    pub caught_up: u64,
    /// The rebuild this observation made first, when the projection's
    /// version asked for one.
    pub rebuilt: Option<Rebuilt>,
}

/// The recorded answer for a set of commits and nodes
/// ([`Store::code_main_lookup`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MainLookup {
    /// The tip last recorded and its record's seq; `None` when the ref was
    /// never observed (every answer below is then no).
    pub observed: Option<(String, u64)>,
    /// Where the projection stands against the log: the answers hold only
    /// when it's [`Standing::Current`], or [`Standing::Behind`] by records
    /// this read can't apply.
    pub standing: Standing,
    /// For each commit asked about, whether the recorded history has it.
    pub commits: Vec<bool>,
    /// For each node asked about, the recorded commits whose `Task:`
    /// trailers name it, oldest record first.
    pub tasks: Vec<Vec<String>>,
}

fn sql_seq(seq: u64) -> Result<i64, StoreError> {
    i64::try_from(seq).map_err(|_| StoreError::Log(format!("seq {seq} is out of range")))
}

fn has_tables(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'main_ref'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn recorded_tip(conn: &Connection, ref_name: &str) -> Result<Option<(String, u64)>, StoreError> {
    if !has_tables(conn)? {
        return Ok(None);
    }
    let row: Option<(String, i64)> = conn
        .query_row(
            "SELECT tip, observed_seq FROM main_ref WHERE ref_name = ?1",
            [ref_name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(row.map(|(tip, seq)| (tip, u64::try_from(seq).unwrap_or_default())))
}

fn walk_error(ref_name: &str) -> StoreError {
    StoreError::Io(std::io::Error::other(format!(
        "{ref_name}'s history can't be read in-process here (a reftable, shallow or grafted \
         repository), so code main isn't observed"
    )))
}

/// Each node a `Task:` trailer of `commits` names, with its commit.
fn trailers(commits: &[CommitMessage]) -> Vec<(String, String)> {
    let mut tasks = Vec::new();
    for (commit, message) in commits {
        for task in crate::ledger::commit_lines(message).tasks {
            tasks.push((task, commit.clone()));
        }
    }
    tasks
}

/// Writes one record's rows: `commits` and their `tasks` added at `seq`,
/// and `ref_name` at `tip`. A `base` record (a first observation or a
/// rewrite) holds the tip's whole history, so the ref's rows are replaced.
fn write_rows(
    conn: &Connection,
    ref_name: &str,
    seq: u64,
    base: bool,
    tip: &str,
    commits: &[CommitMessage],
    tasks: &[(String, String)],
) -> Result<(), StoreError> {
    conn.execute_batch(SCHEMA)?;
    let at = sql_seq(seq)?;
    if base {
        conn.execute("DELETE FROM main_commits WHERE ref_name = ?1", [ref_name])?;
        conn.execute("DELETE FROM main_tasks WHERE ref_name = ?1", [ref_name])?;
    }
    let mut add = conn.prepare_cached(
        "INSERT OR IGNORE INTO main_commits (ref_name, commit_id, added_seq) VALUES (?1, ?2, ?3)",
    )?;
    for (commit, _) in commits {
        add.execute(params![ref_name, commit, at])?;
    }
    let mut add = conn.prepare_cached(
        "INSERT OR IGNORE INTO main_tasks (ref_name, task_uuid, commit_id, added_seq) \
         VALUES (?1, ?2, ?3, ?4)",
    )?;
    for (task, commit) in tasks {
        add.execute(params![ref_name, task, commit, at])?;
    }
    conn.execute(
        "INSERT INTO main_ref (ref_name, tip, observed_seq) VALUES (?1, ?2, ?3) \
         ON CONFLICT (ref_name) DO UPDATE SET tip = excluded.tip, \
         observed_seq = excluded.observed_seq",
        params![ref_name, tip, at],
    )?;
    Ok(())
}

/// Whether a record holds its tip's whole history: a first observation
/// (no `from`) or a rewrite.
fn is_base(rec: &Rec) -> bool {
    rec.kind == REWRITTEN || rec.body.get("from").is_none_or(Value::is_null)
}

/// Writes a record's rows again from the repository: a base record's
/// tip's whole history, or what its tip added to its `from`. Returns
/// false, writing nothing, when that history can't be walked here (its
/// commits were pruned after the ref moved on or was deleted).
fn apply_record(conn: &Connection, common: &Path, rec: &Rec) -> Result<bool, StoreError> {
    let field = |key: &str| {
        rec.body
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                StoreError::Log(format!("record {} ({}) has no {key}", rec.seq, rec.kind))
            })
    };
    let ref_name = field("ref")?;
    let tip = field("to")?;
    let base = is_base(rec);
    let commits = if base {
        mdkg_git::history::ref_advance(common, &tip, None, true)?
            .filter(|a| a.tip.as_deref() == Some(tip.as_str()))
            .map(|a| a.commits)
    } else {
        mdkg_git::history::range_messages(common, &field("from")?, &tip)?
    };
    let Some(commits) = commits else {
        return Ok(false);
    };
    let tasks = trailers(&commits);
    write_rows(conn, &ref_name, rec.seq, base, &tip, &commits, &tasks)?;
    Ok(true)
}

/// Leaves `ref_name` with no rows, so it reads as never observed: the
/// safe state, which an observation of it repairs by walking its whole
/// history.
fn forget_ref(conn: &Connection, ref_name: &str) -> Result<(), StoreError> {
    conn.execute_batch(SCHEMA)?;
    for table in ["main_commits", "main_tasks", "main_ref"] {
        conn.execute(
            &format!("DELETE FROM {table} WHERE ref_name = ?1"),
            [ref_name],
        )?;
    }
    Ok(())
}

/// Applies `records`, oldest first, each ref's from its last base record
/// on: a base replaces the ref's rows, so the records before it are never
/// read, and their commits (which a rewrite may have let git prune) are
/// never walked. With `whole`, a ref with no base record has its first
/// record's tip's whole history stand in for one (a rebuild, which starts
/// from no rows; none should lack one). Without it, a ref's records with
/// no base among them each add to the rows it already has (a catch-up).
///
/// A record whose history can't be walked here (a ref deleted, or moved
/// on, and its commits pruned) fails nothing: its ref is left with no
/// rows, as if never observed, and the ref's later records that only add
/// to rows are skipped until a base record walks it whole again. One
/// lost ref can't then hold every other ref's rebuild or catch-up back.
fn apply_records(
    conn: &Connection,
    common: &Path,
    records: &[Rec],
    whole: bool,
) -> Result<(), StoreError> {
    let mut start: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, rec) in records.iter().enumerate() {
        let Some(ref_name) = rec.body.get("ref").and_then(Value::as_str) else {
            continue;
        };
        let first = !start.contains_key(ref_name);
        if first || is_base(rec) {
            start.insert(ref_name, i);
        }
    }
    for (i, rec) in records.iter().enumerate() {
        let Some(ref_name) = rec.body.get("ref").and_then(Value::as_str) else {
            continue;
        };
        if i < start[ref_name] {
            continue;
        }
        let applied = if whole && i == start[ref_name] && !is_base(rec) {
            let mut base = rec.clone();
            base.body.insert("from".into(), Value::Null);
            apply_record(conn, common, &base)?
        } else if !is_base(rec) && recorded_tip(conn, ref_name)?.is_none() {
            // The rows this record adds to were forgotten (above, or by
            // an earlier catch-up): it waits for the ref's next base.
            continue;
        } else {
            apply_record(conn, common, rec)?
        };
        if !applied {
            forget_ref(conn, ref_name)?;
        }
    }
    Ok(())
}

/// Builds the rows again from `records` ([`apply_records`]). Returns the
/// commit rows it holds.
fn rebuild_rows(conn: &Connection, common: &Path, records: &[Rec]) -> Result<u64, StoreError> {
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch("DELETE FROM main_commits; DELETE FROM main_tasks; DELETE FROM main_ref;")?;
    apply_records(conn, common, records, true)?;
    Ok(
        conn.query_row("SELECT count(*) FROM main_commits", [], |r| {
            r.get::<_, i64>(0)
        })? as u64,
    )
}

impl Store {
    /// Observes `ref_name` (a full ref name) in the repository whose git
    /// common folder is `common`, as `actor`. A move from the recorded tip
    /// is recorded with its rows; a first observation, or one after a
    /// rewrite, only when `whole` allows walking the tip's whole history.
    ///
    /// The projection is brought current first: records another writer
    /// appended without its rows are applied, and a projection an older
    /// version built is rebuilt from its records (recorded as
    /// `projection.rebuilt`, with `budget`, the caller's
    /// `MDKG_PROJECTION_REBUILD_MS`) only when `whole` allows it. One a
    /// newer version built is left alone, and nothing is recorded.
    pub fn observe_code_main(
        &mut self,
        common: &Path,
        ref_name: &str,
        actor: &str,
        whole: bool,
        budget: std::time::Duration,
    ) -> Result<MainObserved, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Nothing here shows anyone mail: its commit rings the event
        // watchers only.
        crate::wake::attribute(&tx);
        let mut observed = MainObserved {
            change: MainChange::Unchanged,
            from: None,
            tip: None,
            commits: 0,
            tasks: 0,
            seq: None,
            caught_up: 0,
            rebuilt: None,
        };
        match PROJECTION.standing(&tx)? {
            Standing::Newer { version } => {
                observed.change = MainChange::Newer { version };
                return Ok(observed);
            }
            Standing::Rebuild { from } if !whole => {
                observed.change = MainChange::RebuildPending { from };
                return Ok(observed);
            }
            Standing::Rebuild { from } => {
                observed.rebuilt =
                    Some(PROJECTION.rebuild(&tx, actor, from, budget, |c, records| {
                        rebuild_rows(c, common, records)
                    })?);
            }
            Standing::Behind { built_seq, .. } => {
                observed.caught_up = PROJECTION.catch_up(&tx, built_seq, |c, records| {
                    apply_records(c, common, records, false)
                })?;
            }
            Standing::Current { .. } | Standing::Fresh => {}
        }
        // What was brought current above is kept whatever this
        // observation records.
        let brought = observed.caught_up > 0 || observed.rebuilt.is_some();
        let finish = |tx: rusqlite::Transaction<'_>, observed: MainObserved| {
            if brought {
                tx.commit()?;
            }
            Ok(observed)
        };
        let from = recorded_tip(&tx, ref_name)?.map(|(tip, _)| tip);
        observed.from = from.clone();
        let advance = mdkg_git::history::ref_advance(common, ref_name, from.as_deref(), whole)?
            .ok_or_else(|| walk_error(ref_name))?;
        observed.tip = advance.tip.clone();
        let Some(tip) = advance.tip else {
            observed.change = MainChange::NoRef;
            return finish(tx, observed);
        };
        if from.as_deref() == Some(tip.as_str()) {
            return finish(tx, observed);
        }
        let rebuild = from.is_none() || advance.rewritten;
        if rebuild && !whole {
            observed.change = if from.is_none() {
                MainChange::Unobserved
            } else {
                MainChange::RewritePending
            };
            return finish(tx, observed);
        }
        let tasks = trailers(&advance.commits);
        let distinct: BTreeSet<&str> = tasks.iter().map(|(t, _)| t.as_str()).collect();
        observed.commits = advance.commits.len() as u64;
        observed.tasks = distinct.len() as u64;
        let kind = if advance.rewritten {
            observed.change = MainChange::Rewritten;
            REWRITTEN
        } else {
            observed.change = MainChange::Advanced;
            ADVANCED
        };
        let body = json!({
            "ref": ref_name,
            "from": from,
            "to": tip,
            "commits": observed.commits,
            "tasks": observed.tasks,
        });
        let Value::Object(body) = body else {
            unreachable!("a JSON object literal")
        };
        let (seq, _) = crate::log::append(
            &tx,
            actor,
            kind,
            vec![format!("ref:{ref_name}")],
            body as Map<String, Value>,
        )?;
        write_rows(
            &tx,
            ref_name,
            seq,
            advance.rewritten,
            &tip,
            &advance.commits,
            &tasks,
        )?;
        PROJECTION.mark(&tx, seq)?;
        tx.commit()?;
        observed.seq = Some(seq);
        Ok(observed)
    }

    /// The recorded answer for `commits` (full ids, lowercase) and
    /// `task_uuids` (lowercase UUIDs) on `ref_name`, read in one
    /// transaction: key lookups only, no git. Records the projection is
    /// behind on aren't applied here; [`MainLookup::standing`] counts them.
    pub fn code_main_lookup(
        &self,
        ref_name: &str,
        commits: &[String],
        task_uuids: &[String],
    ) -> Result<MainLookup, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let observed = recorded_tip(&tx, ref_name)?;
        let standing = PROJECTION.standing(&tx)?;
        let mut out = MainLookup {
            observed,
            standing,
            commits: vec![false; commits.len()],
            tasks: vec![Vec::new(); task_uuids.len()],
        };
        if out.observed.is_some() {
            let mut has = tx.prepare_cached(
                "SELECT 1 FROM main_commits WHERE ref_name = ?1 AND commit_id = ?2",
            )?;
            for (answer, commit) in out.commits.iter_mut().zip(commits) {
                *answer = has
                    .query_row(params![ref_name, commit], |_| Ok(()))
                    .optional()?
                    .is_some();
            }
            let mut named = tx.prepare_cached(
                "SELECT commit_id FROM main_tasks WHERE ref_name = ?1 AND task_uuid = ?2 \
                 ORDER BY added_seq, commit_id",
            )?;
            for (answer, task) in out.tasks.iter_mut().zip(task_uuids) {
                *answer = named
                    .query_map(params![ref_name, task], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
            }
        }
        tx.finish()?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{Duration, Instant};

    fn median_ratio(name: &str, runs: &mut [(f64, Duration, Duration)]) -> f64 {
        runs.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (median, operation, reference) = runs[runs.len() / 2];
        eprintln!(
            "{name}: {} ratios, median {median:.3} ({operation:?} / {reference:?}), \
             range {:.3} to {:.3}",
            runs.len(),
            runs[0].0,
            runs[runs.len() - 1].0
        );
        median
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    const BUDGET: std::time::Duration = crate::projection::DEFAULT_REBUILD_BUDGET;
    const TASK_A: &str = "task-01920000-0000-7000-8000-0000000000a1";
    const TASK_B: &str = "task-01920000-0000-7000-8000-0000000000b2";

    fn uuid(id: &str) -> String {
        id.split_once('-').expect("type-uuid").1.to_string()
    }

    /// A folder removed when the test ends.
    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    struct Fixture {
        repo: std::path::PathBuf,
        path: std::path::PathBuf,
        store: Store,
        _dir: Scratch,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "mdkg-code-main-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::remove_dir_all(&dir).ok();
            let repo = dir.join("repo");
            std::fs::create_dir_all(&repo).expect("repo dir");
            let dir = Scratch(dir);
            git(&repo, &["init", "-q", "-b", "main"]);
            let path = dir.0.join("coord.sqlite");
            let store = Store::open(&path, 60_000).expect("store");
            let f = Self {
                repo,
                path,
                store,
                _dir: dir,
            };
            f.commit("first", "");
            f
        }

        fn commit(&self, file: &str, trailer: &str) -> String {
            std::fs::write(self.repo.join(file), file).expect("write");
            git(&self.repo, &["add", file]);
            let message = format!("{file}\n\n{trailer}");
            git(&self.repo, &["commit", "-q", "-m", &message]);
            git(&self.repo, &["rev-parse", "HEAD"])
        }

        fn common(&self) -> std::path::PathBuf {
            self.repo.join(".git")
        }

        fn observe(&mut self, whole: bool) -> MainObserved {
            let common = self.common();
            self.store
                .observe_code_main(&common, "refs/heads/main", "tester", whole, BUDGET)
                .expect("observe")
        }

        fn lookup(&self, commits: &[&str], tasks: &[&str]) -> MainLookup {
            let commits: Vec<String> = commits.iter().map(|c| c.to_string()).collect();
            let tasks: Vec<String> = tasks.iter().map(|t| uuid(t)).collect();
            self.store
                .code_main_lookup("refs/heads/main", &commits, &tasks)
                .expect("lookup")
        }

        fn records(&self, kind: &str) -> Vec<Value> {
            let mut stmt = self
                .store
                .conn
                .prepare("SELECT record FROM log ORDER BY seq")
                .expect("log");
            stmt.query_map([], |r| r.get::<_, String>(0))
                .expect("rows")
                .map(|r| serde_json::from_str::<Value>(&r.expect("row")).expect("json"))
                .filter(|r| r["kind"] == kind)
                .collect()
        }
    }

    #[test]
    fn a_first_observation_needs_the_whole_walk_and_records_nothing_without_it() {
        let mut f = Fixture::new();
        let observed = f.observe(false);
        assert_eq!(observed.change, MainChange::Unobserved);
        assert_eq!(observed.seq, None);
        assert!(f.records(ADVANCED).is_empty());
        assert_eq!(f.lookup(&[], &[]).observed, None);
        // No table was made by a read or a refused observation.
        assert!(!has_tables(&f.store.conn).expect("tables"));
    }

    #[test]
    fn a_fast_forward_records_main_advanced_with_its_commits_and_tasks() {
        let mut f = Fixture::new();
        let first = git(&f.repo, &["rev-parse", "HEAD"]);
        let started = f.observe(true);
        assert_eq!(started.change, MainChange::Advanced);
        assert_eq!((started.commits, started.tasks), (1, 0));
        let a = f.commit("a", &format!("Task: {TASK_A}"));
        let b = f.commit("b", "no trailer");
        let observed = f.observe(false);
        assert_eq!(observed.change, MainChange::Advanced);
        assert_eq!(observed.from.as_deref(), Some(first.as_str()));
        assert_eq!(observed.tip.as_deref(), Some(b.as_str()));
        assert_eq!((observed.commits, observed.tasks), (2, 1));
        let records = f.records(ADVANCED);
        assert_eq!(records.len(), 2);
        let body = &records[1]["body"];
        assert_eq!(body["from"], first.as_str());
        assert_eq!(body["to"], b.as_str());
        assert_eq!(body["commits"], 2);
        assert_eq!(body["tasks"], 1);
        assert_eq!(records[1]["seq"], observed.seq.expect("seq"));
        let found = f.lookup(&[&first, &a, &b, &"0".repeat(40)], &[TASK_A, TASK_B]);
        assert_eq!(
            found.observed,
            Some((b.clone(), observed.seq.expect("seq")))
        );
        assert_eq!(found.commits, [true, true, true, false]);
        assert_eq!(found.tasks, [vec![a.clone()], vec![]]);
        // Again with nothing new: no record.
        assert_eq!(f.observe(false).change, MainChange::Unchanged);
        assert_eq!(f.records(ADVANCED).len(), 2);
        // The records keep the chain whole, and the event stream carries
        // them as appended records.
        f.store.verify_log().expect("the chain verifies");
        let mut reader = crate::events::Reader::open(&f.path, "g", Some("start")).expect("events");
        let page = reader.poll(1_000).expect("page");
        let kinds: Vec<&Value> = page.events.iter().map(|e| &e.data["kind"]).collect();
        assert_eq!(kinds.iter().filter(|k| **k == ADVANCED).count(), 2);
    }

    #[test]
    fn a_merge_into_main_adds_the_merged_branch_commits_and_trailers() {
        let mut f = Fixture::new();
        f.observe(true);
        git(&f.repo, &["checkout", "-q", "-b", "side"]);
        let side = f.commit("side", &format!("Task: {TASK_B}"));
        git(&f.repo, &["checkout", "-q", "main"]);
        let ahead = f.commit("ahead", "");
        git(
            &f.repo,
            &["merge", "-q", "--no-ff", "side", "-m", "merge side"],
        );
        let merge = git(&f.repo, &["rev-parse", "HEAD"]);
        let observed = f.observe(false);
        assert_eq!(observed.change, MainChange::Advanced);
        assert_eq!((observed.commits, observed.tasks), (3, 1));
        let found = f.lookup(&[&side, &ahead, &merge], &[TASK_B]);
        assert_eq!(found.commits, [true, true, true]);
        assert_eq!(found.tasks, [vec![side]]);
    }

    #[test]
    fn a_rewrite_records_main_rewritten_and_drops_what_main_lost() {
        let mut f = Fixture::new();
        let first = git(&f.repo, &["rev-parse", "HEAD"]);
        f.observe(true);
        let lost = f.commit("lost", &format!("Task: {TASK_A}"));
        f.observe(false);
        assert_eq!(f.lookup(&[&lost], &[TASK_A]).commits, [true]);
        git(&f.repo, &["reset", "-q", "--hard", &first]);
        let kept = f.commit("kept", &format!("Task: {TASK_B}"));
        // Without the whole walk it's pending, and nothing changes.
        let pending = f.observe(false);
        assert_eq!(pending.change, MainChange::RewritePending);
        assert_eq!(pending.seq, None);
        assert!(f.records(REWRITTEN).is_empty());
        let observed = f.observe(true);
        assert_eq!(observed.change, MainChange::Rewritten);
        assert_eq!(observed.from.as_deref(), Some(lost.as_str()));
        assert_eq!((observed.commits, observed.tasks), (2, 1));
        let records = f.records(REWRITTEN);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["body"]["to"], kept.as_str());
        let found = f.lookup(&[&first, &lost, &kept], &[TASK_A, TASK_B]);
        assert_eq!(found.commits, [true, false, true]);
        assert_eq!(found.tasks, [vec![], vec![kept]]);
    }

    #[test]
    fn the_code_base_ref_comes_from_the_repository_config() {
        let f = Fixture::new();
        let named = || Some(mdkg_git::code_main_ref(&f.repo).expect("config reads"));
        assert_eq!(named().as_deref(), Some("refs/heads/main"));
        // Graph-ref mode with no mdkg.mainRef keeps the default.
        git(
            &f.repo,
            &["config", "mdkg.graph.ref", "refs/heads/graph-ref-mode"],
        );
        assert_eq!(named().as_deref(), Some("refs/heads/main"));
        // A bare name only a remote-tracking ref has is that ref.
        git(
            &f.repo,
            &["update-ref", "refs/remotes/origin/trunk", "HEAD"],
        );
        git(&f.repo, &["config", "mdkg.mainRef", "origin/trunk"]);
        assert_eq!(named().as_deref(), Some("refs/remotes/origin/trunk"));
        git(
            &f.repo,
            &[
                "config",
                "mdkg.mainRef",
                "refs/heads/elsewhere-by-full-name",
            ],
        );
        assert_eq!(
            named().as_deref(),
            Some("refs/heads/elsewhere-by-full-name")
        );
    }

    /// The lookup budget: 10,000 commits looked up against a projection
    /// of 10,000 commits and their trailers, with no git start.
    #[test]
    fn ten_thousand_lookups_fit_the_budget_with_no_git_start() {
        let mut f = Fixture::new();
        f.observe(true);
        let ref_name = "refs/heads/main";
        let commits: Vec<String> = (0..10_000u32).map(|i| format!("{i:040x}")).collect();
        let tasks: Vec<String> = (0..1_000u32)
            .map(|i| format!("01920000-0000-7000-8000-{i:012x}"))
            .collect();
        {
            let tx = f.store.conn.transaction().expect("tx");
            tx.execute_batch(
                "CREATE TABLE calibration_commits (
                    ref_name TEXT NOT NULL,
                    commit_id TEXT NOT NULL,
                    sample INTEGER NOT NULL,
                    PRIMARY KEY (ref_name, commit_id)
                ) WITHOUT ROWID;",
            )
            .expect("calibration table");
            for (i, c) in commits.iter().enumerate() {
                tx.execute(
                    "INSERT INTO main_commits (ref_name, commit_id, added_seq) VALUES (?1, ?2, 1)",
                    params![ref_name, c],
                )
                .expect("commit row");
                tx.execute(
                    "INSERT INTO main_tasks (ref_name, task_uuid, commit_id, added_seq) \
                     VALUES (?1, ?2, ?3, 1)",
                    params![ref_name, tasks[i % tasks.len()], c],
                )
                .expect("task row");
                tx.execute(
                    "INSERT INTO calibration_commits VALUES (?1, ?2, 1)",
                    params![ref_name, c],
                )
                .expect("calibration row");
            }
            tx.commit().expect("commit");
        }
        let calibration = |db: &Connection| {
            let started = Instant::now();
            let tx = db.unchecked_transaction().expect("calibration transaction");
            let total: i64 = {
                let mut seek = tx
                    .prepare(
                        "SELECT sample FROM calibration_commits
                         WHERE ref_name = ?1 AND commit_id = ?2",
                    )
                    .expect("calibration statement");
                commits
                    .iter()
                    .map(|commit| {
                        seek.query_row(params![ref_name, commit], |row| row.get::<_, i64>(0))
                            .expect("calibration row")
                    })
                    .sum()
            };
            tx.commit().expect("calibration commit");
            let elapsed = started.elapsed();
            assert_eq!(total, 10_000);
            elapsed
        };
        let spawned = mdkg_git::children::spawned_here();
        let mut before = calibration(&f.store.conn);
        let mut runs: [_; 15] = std::array::from_fn(|_| {
            let started = Instant::now();
            let found = f
                .store
                .code_main_lookup(ref_name, &commits, &tasks[..10])
                .expect("lookup");
            let operation = started.elapsed();
            let after = calibration(&f.store.conn);
            let reference = (before + after) / 2;
            before = after;
            assert_eq!(found.commits.len(), 10_000);
            assert_eq!(found.tasks.len(), 10);
            assert!(found.commits.iter().all(|c| *c));
            assert!(found.tasks.iter().all(|t| t.len() == 10));
            (operation.div_duration_f64(reference), operation, reference)
        });
        assert_eq!(mdkg_git::children::spawned_here(), spawned);
        // Divide each lookup by the mean of the scratch-key batches on
        // either side. Across 20 runs, including runs under load, medians
        // ranged from 0.913 to 0.967. The limit is below twice the minimum
        // (1.826).
        let median = median_ratio("code_main_lookup", &mut runs);
        let limit = 1.50;
        assert!(median < limit, "median ratio {median:.3} >= {limit}");
    }

    /// Every row of the projection, `added_seq` included.
    fn dump(store: &Store) -> Vec<String> {
        let mut out = Vec::new();
        for sql in [
            "SELECT ref_name || ' ' || tip || ' ' || observed_seq FROM main_ref ORDER BY 1",
            "SELECT ref_name || ' ' || commit_id || ' ' || added_seq FROM main_commits ORDER BY 1",
            "SELECT ref_name || ' ' || task_uuid || ' ' || commit_id || ' ' || added_seq \
             FROM main_tasks ORDER BY 1",
        ] {
            let mut stmt = store.conn.prepare(sql).expect("dump");
            out.extend(
                stmt.query_map([], |r| r.get::<_, String>(0))
                    .expect("rows")
                    .map(|r| r.expect("row")),
            );
        }
        out
    }

    /// A writer from before the projection framework, or one whose
    /// version is older: its record, and its rows only when `rows`, with
    /// no `projections` row moved.
    fn older_write(store: &Store, common: &Path, from: &str, to: &str, rows: bool) {
        let commits = mdkg_git::history::range_messages(common, from, to)
            .expect("walk")
            .expect("range");
        let tasks = trailers(&commits);
        let body = json!({
            "ref": "refs/heads/main", "from": from, "to": to,
            "commits": commits.len(), "tasks": tasks.len(),
        });
        let Value::Object(body) = body else {
            unreachable!()
        };
        let tx = store.conn.unchecked_transaction().expect("tx");
        let (seq, _) = crate::log::append(
            &tx,
            "older",
            ADVANCED,
            vec!["ref:refs/heads/main".into()],
            body,
        )
        .expect("append");
        if rows {
            write_rows(&tx, "refs/heads/main", seq, false, to, &commits, &tasks).expect("rows");
        }
        tx.commit().expect("commit");
    }

    #[test]
    fn an_older_writer_and_a_newer_reader_see_the_same_projection() {
        for rows in [false, true] {
            // `f.store` is maintained by this build throughout; `older` by
            // this build until an older writer takes over.
            let mut f = Fixture::new();
            let older_path = f.path.with_file_name("older.sqlite");
            let mut older = Store::open(&older_path, 60_000).expect("store");
            let common = f.common();
            let first = git(&f.repo, &["rev-parse", "HEAD"]);
            f.observe(true);
            older
                .observe_code_main(&common, "refs/heads/main", "tester", true, BUDGET)
                .expect("observe");
            let a = f.commit("a", &format!("Task: {TASK_A}"));
            f.observe(false);
            older_write(&older, &common, &first, &a, rows);
            let b = f.commit("b", &format!("Task: {TASK_B}"));
            f.observe(false);
            older_write(&older, &common, &a, &b, rows);
            // A reader that can't write answers as it stands, and counts
            // the records it's behind.
            drop(older);
            let reader = Store::open_read_only(&older_path)
                .expect("open")
                .expect("a store");
            let seen = reader
                .code_main_lookup("refs/heads/main", std::slice::from_ref(&b), &[])
                .expect("lookup");
            assert!(
                matches!(seen.standing, Standing::Behind { by: 2, .. }),
                "{:?}",
                seen.standing
            );
            assert_eq!(seen.commits, [rows]);
            drop(reader);
            // The newer writer catches up on them, to the same rows.
            let mut older = Store::open(&older_path, 60_000).expect("store");
            let caught = older
                .observe_code_main(&common, "refs/heads/main", "tester", false, BUDGET)
                .expect("observe");
            assert_eq!(caught.change, MainChange::Unchanged);
            assert_eq!(caught.caught_up, 2);
            assert!(matches!(
                older
                    .code_main_lookup("refs/heads/main", &[], &[])
                    .expect("lookup")
                    .standing,
                Standing::Current { .. }
            ));
            assert_eq!(dump(&older), dump(&f.store), "rows written: {rows}");
        }
    }

    /// A record from a writer that doesn't maintain the projection, with
    /// no rows: `kind` from `from` (none for a first observation) to `to`.
    fn older_record(store: &Store, kind: &str, from: Option<&str>, to: &str) {
        let body = json!({
            "ref": "refs/heads/main", "from": from, "to": to, "commits": 0, "tasks": 0,
        });
        let Value::Object(body) = body else {
            unreachable!()
        };
        crate::log::append(&store.conn, "older", kind, vec![], body).expect("append");
    }

    #[test]
    fn catch_up_skips_records_a_later_rewrite_superseded_whose_commits_were_pruned() {
        let mut f = Fixture::new();
        let first = git(&f.repo, &["rev-parse", "HEAD"]);
        f.observe(true);
        // An older writer records an advance, then a rewrite away from it.
        let lost = f.commit("lost", &format!("Task: {TASK_A}"));
        older_record(&f.store, ADVANCED, Some(&first), &lost);
        git(&f.repo, &["reset", "-q", "--hard", &first]);
        let kept = f.commit("kept", &format!("Task: {TASK_B}"));
        older_record(&f.store, REWRITTEN, Some(&lost), &kept);
        // Git prunes the abandoned commit.
        git(&f.repo, &["reflog", "expire", "--expire=now", "--all"]);
        git(&f.repo, &["gc", "-q", "--prune=now"]);
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&f.repo)
                .args(["cat-file", "-e", &lost])
                .status()
                .is_ok_and(|s| !s.success()),
            "the abandoned commit is pruned"
        );
        let caught = f.observe(false);
        assert_eq!(caught.caught_up, 2);
        assert_eq!(caught.change, MainChange::Unchanged);
        let found = f.lookup(&[&first, &lost, &kept], &[TASK_A, TASK_B]);
        assert_eq!(found.observed.map(|(tip, _)| tip), Some(kept.clone()));
        assert_eq!(found.commits, [true, false, true]);
        assert_eq!(found.tasks, [vec![], vec![kept]]);
        assert!(matches!(found.standing, Standing::Current { .. }));
    }

    fn prune(f: &Fixture, gone: &str) {
        git(&f.repo, &["reflog", "expire", "--expire=now", "--all"]);
        git(&f.repo, &["gc", "-q", "--prune=now"]);
        assert!(
            Command::new("git")
                .arg("-C")
                .arg(&f.repo)
                .args(["cat-file", "-e", gone])
                .status()
                .is_ok_and(|s| !s.success()),
            "{gone} is pruned"
        );
    }

    #[test]
    fn a_rebuild_leaves_a_ref_whose_commits_were_pruned_unobserved_and_builds_the_rest() {
        let mut f = Fixture::new();
        let first = git(&f.repo, &["rev-parse", "HEAD"]);
        f.observe(true);
        // A ref observed once (an earlier main ref setting), then deleted
        // and its commits pruned.
        git(&f.repo, &["checkout", "-q", "-b", "dev"]);
        let gone = f.commit("gone", &format!("Task: {TASK_A}"));
        let common = f.common();
        f.store
            .observe_code_main(&common, "refs/heads/dev", "tester", true, BUDGET)
            .expect("observe dev");
        git(&f.repo, &["checkout", "-q", "main"]);
        git(&f.repo, &["branch", "-q", "-D", "dev"]);
        prune(&f, &gone);
        let kept = f.commit("kept", &format!("Task: {TASK_B}"));
        f.observe(false);
        f.store
            .conn
            .execute(
                "UPDATE projections SET version = 0 WHERE name = ?1",
                [PROJECTION.name],
            )
            .expect("older version");
        let observed = f.observe(true);
        assert_eq!(observed.rebuilt.expect("rebuilt").records, 3);
        assert_eq!(observed.change, MainChange::Unchanged);
        let found = f.lookup(&[&first, &kept], &[TASK_B]);
        assert_eq!(found.observed.map(|(tip, _)| tip), Some(kept.clone()));
        assert_eq!(found.commits, [true, true]);
        assert_eq!(found.tasks, [vec![kept]]);
        assert!(matches!(found.standing, Standing::Current { .. }));
        let dev = f
            .store
            .code_main_lookup("refs/heads/dev", &[gone], &[])
            .expect("lookup dev");
        assert_eq!(dev.observed, None);
        assert_eq!(dev.commits, [false]);
    }

    #[test]
    fn a_catch_up_on_an_advance_whose_commits_were_pruned_leaves_the_ref_unobserved() {
        let mut f = Fixture::new();
        let first = git(&f.repo, &["rev-parse", "HEAD"]);
        f.observe(true);
        // An older writer records an advance with no rows; main is then
        // reset away from it, with no record, and git prunes it.
        let lost = f.commit("lost", &format!("Task: {TASK_A}"));
        older_record(&f.store, ADVANCED, Some(&first), &lost);
        git(&f.repo, &["reset", "-q", "--hard", &first]);
        prune(&f, &lost);
        let kept = f.commit("kept", &format!("Task: {TASK_B}"));
        older_record(&f.store, ADVANCED, Some(&lost), &kept);
        // Both of main's records are caught up on, and main reads as never
        // observed rather than holding part of its history.
        let caught = f.observe(false);
        assert_eq!(caught.caught_up, 2);
        assert_eq!(caught.change, MainChange::Unobserved);
        let found = f.lookup(&[&first, &kept], &[]);
        assert_eq!(found.observed, None);
        assert!(matches!(found.standing, Standing::Current { .. }));
        // A whole observation repairs it.
        let repaired = f.observe(true);
        assert_eq!(repaired.change, MainChange::Advanced);
        let found = f.lookup(&[&first, &lost, &kept], &[TASK_B]);
        assert_eq!(found.observed.map(|(tip, _)| tip), Some(kept.clone()));
        assert_eq!(found.commits, [true, false, true]);
        assert_eq!(found.tasks, [vec![kept]]);
    }

    #[test]
    fn a_version_change_rebuilds_once_from_the_records_and_records_it() {
        let mut f = Fixture::new();
        let first = git(&f.repo, &["rev-parse", "HEAD"]);
        f.observe(true);
        let lost = f.commit("lost", &format!("Task: {TASK_A}"));
        f.observe(false);
        git(&f.repo, &["reset", "-q", "--hard", &first]);
        f.commit("kept", &format!("Task: {TASK_B}"));
        f.observe(true);
        f.commit("after", &format!("Task: {TASK_A}"));
        f.observe(false);
        let built = dump(&f.store);
        // A store an older version built.
        f.store
            .conn
            .execute(
                "UPDATE projections SET version = 0 WHERE name = ?1",
                [PROJECTION.name],
            )
            .expect("older version");
        let read = f.lookup(&[&lost], &[]);
        assert_eq!(read.standing, Standing::Rebuild { from: Some(0) });
        // Never inside a read, or an observation that can't walk it all.
        let pending = f.observe(false);
        assert_eq!(pending.change, MainChange::RebuildPending { from: Some(0) });
        assert!(f.records(crate::projection::REBUILT).is_empty());
        let observed = f.observe(true);
        let rebuilt = observed.rebuilt.expect("rebuilt");
        assert_eq!(rebuilt.from_version, Some(0));
        assert_eq!(rebuilt.records, 4);
        assert_eq!(observed.change, MainChange::Unchanged);
        assert_eq!(dump(&f.store), built);
        let records = f.records(crate::projection::REBUILT);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["body"]["name"], PROJECTION.name);
        assert_eq!(records[0]["body"]["records"], 4);
        assert_eq!(records[0]["seq"], rebuilt.seq);
        // Once.
        assert_eq!(f.observe(true).rebuilt, None);
        assert_eq!(f.records(crate::projection::REBUILT).len(), 1);
        // A newer version's projection is left alone.
        f.store
            .conn
            .execute(
                "UPDATE projections SET version = 9 WHERE name = ?1",
                [PROJECTION.name],
            )
            .expect("newer version");
        assert_eq!(f.observe(true).change, MainChange::Newer { version: 9 });
        assert_eq!(dump(&f.store), built);
    }

    /// A store observed before the projection framework (rows and records,
    /// no `projections` row) is rebuilt on request, to the same rows.
    #[test]
    fn a_store_observed_before_the_framework_is_rebuilt_to_the_same_rows() {
        let mut f = Fixture::new();
        f.observe(true);
        f.commit("a", &format!("Task: {TASK_A}"));
        f.observe(false);
        let built = dump(&f.store);
        f.store
            .conn
            .execute_batch("DROP TABLE projections")
            .expect("drop");
        assert_eq!(
            f.lookup(&[], &[]).standing,
            Standing::Rebuild { from: None }
        );
        let rebuilt = f.observe(true).rebuilt.expect("rebuilt");
        assert_eq!((rebuilt.from_version, rebuilt.records), (None, 2));
        assert_eq!(dump(&f.store), built);
    }

    /// `n` commits on top of main, one in ten with a `Task:` trailer, on
    /// `refs/heads/full`, made by one `git fast-import`; their ids, oldest
    /// first.
    fn import_history(repo: &Path, n: u32) -> Vec<String> {
        use std::io::Write as _;
        let mut stream = String::new();
        for i in 1..=n {
            let message = if i % 10 == 0 {
                format!("c{i}\n\nTask: task-01920000-0000-7000-8000-{i:012x}\n")
            } else {
                format!("c{i}\n")
            };
            stream.push_str(&format!(
                "commit refs/heads/full\nmark :{i}\ncommitter t <t@example.invalid> {} +0000\n\
                 data {}\n{message}",
                1_700_000_000 + u64::from(i),
                message.len()
            ));
            if i == 1 {
                stream.push_str("from refs/heads/main^0\n");
            }
            stream.push_str(&format!(
                "M 644 inline f\ndata {}\n{i}\n\n",
                format!("{i}\n").len()
            ));
        }
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["fast-import", "--quiet"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("fast-import");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(stream.as_bytes())
            .expect("stream");
        assert!(child.wait().expect("wait").success(), "fast-import");
        git(
            repo,
            &["rev-list", "--reverse", "refs/heads/main..refs/heads/full"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    /// The rebuild budget at real scale: code main rebuilt from a log of
    /// about 80,000 records holding 5 code main records over a history of
    /// 2,001 commits.
    #[test]
    fn a_rebuild_from_an_eighty_thousand_record_log_fits_the_budget() {
        use mdkg_log::record::Record;

        const ADVANCES: usize = 4;
        const COMMITS_PER_ADVANCE: usize = 500;
        const COMMITS: usize = ADVANCES * COMMITS_PER_ADVANCE;

        let mut f = Fixture::new();
        f.observe(true);
        let initial = git(&f.repo, &["rev-parse", "refs/heads/main"]);
        let history = import_history(&f.repo, COMMITS as u32);
        let filler = |store: &Store| {
            let tx = store.conn.unchecked_transaction().expect("tx");
            let (mut seq, mut hash) = crate::log::head(&tx).expect("log").expect("log head");
            // Build a valid chain in one batch, reusing the statement and
            // updating the head note once at the end of the transaction.
            {
                let mut insert = tx
                    .prepare("INSERT INTO log (seq, hash, record) VALUES (?1, ?2, ?3)")
                    .expect("filler insert");
                for i in 0..80_000 / ADVANCES {
                    let record = Record::next(
                        Some((seq, &hash)),
                        0,
                        "filler",
                        "msg.sent",
                        vec![format!("msg:{i}")],
                        Map::from_iter([("n".into(), i.into())]),
                    );
                    let (text, next_hash) = record.seal().expect("filler record");
                    seq = record.seq;
                    hash = next_hash;
                    insert
                        .execute(params![sql_seq(seq).expect("seq"), hash, text])
                        .expect("append filler");
                }
            }
            assert_eq!(
                tx.execute(
                    "UPDATE meta SET value = ?1 WHERE key = 'log_head'",
                    [format!("{seq} {hash}")],
                )
                .expect("update log head"),
                1
            );
            tx.commit().expect("commit");
        };
        for chunk in history.chunks_exact(COMMITS_PER_ADVANCE) {
            git(
                &f.repo,
                &["update-ref", "refs/heads/main", chunk.last().expect("tip")],
            );
            assert_eq!(f.observe(false).commits, COMMITS_PER_ADVANCE as u64);
            filler(&f.store);
        }
        let (total, last_seq): (i64, i64) = f
            .store
            .conn
            .query_row("SELECT count(*), max(seq) FROM log", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .expect("count");
        assert!(total >= 80_000, "{total} records");
        let built = dump(&f.store);
        let common = f.common();
        f.store
            .conn
            .execute_batch(
                "CREATE TABLE calibration_rebuild (
                    ref_name TEXT NOT NULL,
                    commit_id TEXT NOT NULL,
                    sample INTEGER NOT NULL,
                    PRIMARY KEY (ref_name, commit_id)
                ) WITHOUT ROWID;",
            )
            .expect("calibration table");
        let mut generation = 0;
        let mut calibration = |db: &mut Connection| {
            generation += 1;
            let started = Instant::now();
            // The store connection supplies the same WAL and sync settings
            // as observe. Touch the log and the Git object store without
            // running the projection's index build or history walk.
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("calibration transaction");
            let bytes: i64 = tx
                .query_row(
                    "SELECT sum(length(record)) FROM log WHERE seq <= ?1",
                    [last_seq],
                    |row| row.get(0),
                )
                .expect("calibration log scan");
            for commit in history
                .iter()
                .skip(COMMITS_PER_ADVANCE - 1)
                .step_by(COMMITS_PER_ADVANCE)
            {
                let object = mdkg_git::history::read(&common, &["cat-file", "-s", commit])
                    .expect("calibration Git read")
                    .expect("in-process Git read");
                assert!(object.success() && !object.stdout.is_empty());
            }
            tx.execute("DELETE FROM calibration_rebuild", [])
                .expect("clear calibration rows");
            let written: usize = {
                let mut insert = tx
                    .prepare("INSERT INTO calibration_rebuild VALUES ('refs/heads/main', ?1, ?2)")
                    .expect("calibration insert");
                std::iter::once(&initial)
                    .chain(&history)
                    .map(|commit| {
                        insert
                            .execute(params![commit, generation])
                            .expect("calibration row")
                    })
                    .sum()
            };
            tx.commit().expect("calibration durable commit");
            let elapsed = started.elapsed();
            assert!(bytes >= total, "calibration read {bytes} log bytes");
            assert_eq!(written, COMMITS + 1);
            elapsed
        };
        let spawned = mdkg_git::children::spawned_here();
        let mut before = calibration(&mut f.store.conn);
        let mut runs: [_; 11] = std::array::from_fn(|_| {
            // Recreate a pre-framework store for every observation. The fixed
            // scan stops at last_seq, before any of these rebuilds' receipts.
            f.store
                .conn
                .execute_batch("DROP TABLE projections; DROP INDEX log_projection_code_main;")
                .expect("cold projection");
            let started = Instant::now();
            let rebuilt = f.observe(true).rebuilt.expect("rebuilt");
            let operation = started.elapsed();
            let after = calibration(&mut f.store.conn);
            let reference = (before + after) / 2;
            before = after;
            assert_eq!(rebuilt.records, ADVANCES as u64 + 1);
            assert_eq!(rebuilt.rows, COMMITS as u64 + 1);
            assert_eq!(rebuilt.budget_ms, BUDGET.as_millis() as u64);
            assert!(
                u128::from(rebuilt.ms) <= operation.as_millis(),
                "{rebuilt:?}"
            );
            assert_eq!(dump(&f.store), built);
            (operation.div_duration_f64(reference), operation, reference)
        });
        assert_eq!(mdkg_git::children::spawned_here(), spawned);
        // Divide each rebuild by the mean of the durable scratch rewrites
        // on either side. Across 20 runs, including runs under load, medians
        // ranged from 3.622 to 4.879. The limit is below twice the minimum
        // (7.244).
        let median = median_ratio("code_main rebuild", &mut runs);
        let limit = 6.0;
        assert!(median < limit, "median ratio {median:.3} >= {limit}");
    }

    #[test]
    fn a_missing_ref_records_nothing() {
        let mut f = Fixture::new();
        let common = f.common();
        let observed = f
            .store
            .observe_code_main(&common, "refs/heads/trunk", "tester", true, BUDGET)
            .expect("observe");
        assert_eq!(observed.change, MainChange::NoRef);
        assert_eq!(observed.tip, None);
        assert!(f.records(ADVANCED).is_empty());
    }
}
