//! Lease holds, conflicts and waits per scope, read from the hash-chained
//! log's coordinator records rather than the store's event rows, so any
//! window the log covers can be asked about.
//!
//! Times are the coordinator's own: each command's `now`, not the record's
//! wall-clock stamp. A hold runs from a granted claim to its release or
//! commit, or to its deadline (renewals included) when it lapsed, whether
//! or not an expiry was recorded yet. A wait runs from an owner's first refused claim of
//! a scope (refused because another lease held it) since its last granted
//! claim of that scope, to its next grant of it, the rule the coordinator's
//! `mdkg.lease.granted` event follows.

use std::collections::{BTreeMap, HashMap, HashSet};

use mdkg_coord::{Command, ConflictReason, Error, LeaseId, Ms, Outcome, Status};
use mdkg_log::record::Record;

/// A distribution of durations, in milliseconds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub count: u64,
    pub total_ms: u64,
    /// Nearest-rank percentiles; zero with no samples.
    pub median_ms: u64,
    pub p90_ms: u64,
    pub max_ms: u64,
}

impl Summary {
    fn of(mut samples: Vec<u64>) -> Self {
        samples.sort_unstable();
        let rank = |p: u64| -> u64 {
            let n = samples.len() as u64;
            if n == 0 {
                return 0;
            }
            let i = (p * n).div_ceil(100).max(1) - 1;
            samples[usize::try_from(i).unwrap_or(0)]
        };
        Summary {
            count: samples.len() as u64,
            total_ms: samples.iter().fold(0u64, |a, b| a.saturating_add(*b)),
            median_ms: rank(50),
            p90_ms: rank(90),
            max_ms: samples.last().copied().unwrap_or(0),
        }
    }
}

/// One scope's figures for the window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopeStats {
    pub scope: String,
    /// Claims granted in the window.
    pub claims: u64,
    /// Claims refused in the window because another lease held the scope.
    pub conflicts: u64,
    /// Holds that ended in the window (one may have started before it).
    pub holds: Summary,
    /// Waits that ended in a grant in the window.
    pub waits: Summary,
    /// Leases held now: granted, not ended, and before their deadline.
    pub open: u64,
}

/// Every scope with anything in the window, most conflicts first, and the
/// totals over all of them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LeaseStats {
    pub since_ms: Ms,
    pub claims: u64,
    pub conflicts: u64,
    pub holds: Summary,
    pub waits: Summary,
    pub open: u64,
    pub scopes: Vec<ScopeStats>,
    /// Coordinator records whose command or outcome this build doesn't
    /// read, skipped.
    pub unread: u64,
}

#[derive(Default)]
struct Acc {
    claims: u64,
    conflicts: u64,
    holds: Vec<u64>,
    waits: Vec<u64>,
    open: u64,
}

/// What the coordinator's state says of a lease now: its status, its
/// deadline and why it ended in conflict.
pub type Lookup<'a> = &'a dyn Fn(&LeaseId) -> Option<(Status, Ms, Option<ConflictReason>)>;

/// The figures for `since_ms` to `now`, from the store's own coordinator
/// records in seq order (`records`: imported ones already left out), with
/// `state` for each lease's final deadline.
pub fn compute(records: &[Record], since_ms: Ms, now: Ms, state: Lookup<'_>) -> LeaseStats {
    let mut by_scope: BTreeMap<String, Acc> = BTreeMap::new();
    // Held leases: id to (scope, granted at).
    let mut held: HashMap<LeaseId, (String, Ms)> = HashMap::new();
    let mut seen: HashSet<LeaseId> = HashSet::new();
    // (owner, scope) to the first refusal since the last grant.
    let mut waiting: HashMap<(String, String), Ms> = HashMap::new();
    let mut unread = 0u64;
    let in_window = |at: Ms| at >= since_ms;

    let end = |held: &mut HashMap<LeaseId, (String, Ms)>,
               by_scope: &mut BTreeMap<String, Acc>,
               lease: &LeaseId,
               at: Ms| {
        if let Some((scope, start)) = held.remove(lease)
            && in_window(at)
        {
            by_scope
                .entry(scope)
                .or_default()
                .holds
                .push(at.saturating_sub(start));
        }
    };

    for record in records {
        let parsed = (
            record
                .body
                .get("command")
                .cloned()
                .map(serde_json::from_value::<Command>),
            record
                .body
                .get("outcome")
                .cloned()
                .map(serde_json::from_value::<Outcome>),
        );
        let (Some(Ok(command)), Some(Ok(outcome))) = parsed else {
            unread += 1;
            continue;
        };
        match (&command, &outcome) {
            (
                Command::Claim {
                    owner, scope, now, ..
                },
                Outcome::Lease { lease },
            ) => {
                // An idempotent retry returns the lease it granted before.
                if !seen.insert(lease.clone()) {
                    continue;
                }
                let scope = scope.to_string();
                held.insert(lease.clone(), (scope.clone(), *now));
                let since = waiting.remove(&(owner.clone(), scope.clone()));
                if in_window(*now) {
                    let acc = by_scope.entry(scope).or_default();
                    acc.claims += 1;
                    if let Some(since) = since {
                        acc.waits.push(now.saturating_sub(since));
                    }
                }
            }
            (
                Command::Claim {
                    owner, scope, now, ..
                },
                Outcome::Refused {
                    error: Error::Held(lease),
                },
            ) => {
                if !seen.insert(lease.clone()) {
                    continue;
                }
                let scope = scope.to_string();
                waiting
                    .entry((owner.clone(), scope.clone()))
                    .or_insert(*now);
                if in_window(*now) {
                    by_scope.entry(scope).or_default().conflicts += 1;
                }
            }
            // An offline lease confirmed: granted, so a wait ends there
            // (with no wait of its own: its owner worked offline).
            (
                Command::Reconcile { lease, now },
                Outcome::Reconciled {
                    lease: id,
                    status: Status::Active,
                },
            ) if seen.insert(id.clone()) => {
                let scope = lease.scope.to_string();
                waiting.remove(&(lease.owner.clone(), scope.clone()));
                held.insert(id.clone(), (scope, *now));
            }
            // An offline lease refused because the scope was held: a
            // conflict, but not the start of a wait.
            (
                Command::Reconcile { lease, now },
                Outcome::Reconciled {
                    lease: id,
                    status: Status::Conflict,
                },
            ) if seen.insert(id.clone())
                && state(id).is_some_and(|(.., reason)| reason == Some(ConflictReason::Held))
                && in_window(*now) =>
            {
                by_scope
                    .entry(lease.scope.to_string())
                    .or_default()
                    .conflicts += 1;
            }
            // A commit refused for its stale base ends the lease too.
            (Command::Release { lease, now, .. }, Outcome::Done)
            | (Command::Commit { lease, now, .. }, Outcome::Committed { .. })
            | (
                Command::Commit { lease, now, .. },
                Outcome::Refused {
                    error: Error::CasFailed,
                },
            ) => {
                end(&mut held, &mut by_scope, lease, *now);
            }
            // An expiry is recorded when something next looks, maybe long
            // after the lease lapsed: the hold ended at its deadline.
            (Command::Expire { lease, now }, Outcome::Done) => {
                let at = lapsed_at(state, lease, *now);
                end(&mut held, &mut by_scope, lease, at);
            }
            (Command::ExpireDue { now }, Outcome::Expired { leases }) => {
                for lease in leases {
                    let at = lapsed_at(state, lease, *now);
                    end(&mut held, &mut by_scope, lease, at);
                }
            }
            _ => {}
        }
    }
    // Leases the log shows no end for: held now, or lapsed with no expiry
    // recorded yet.
    let rest: Vec<LeaseId> = held.keys().cloned().collect();
    for lease in rest {
        match state(&lease) {
            Some((status, deadline, _)) if status != Status::Active || deadline <= now => {
                end(&mut held, &mut by_scope, &lease, deadline.min(now));
            }
            _ => {
                if let Some((scope, _)) = held.remove(&lease) {
                    by_scope.entry(scope).or_default().open += 1;
                }
            }
        }
    }

    let mut out = LeaseStats {
        since_ms,
        unread,
        ..LeaseStats::default()
    };
    let (mut all_holds, mut all_waits) = (Vec::new(), Vec::new());
    for (scope, acc) in by_scope {
        out.claims += acc.claims;
        out.conflicts += acc.conflicts;
        out.open += acc.open;
        all_holds.extend(&acc.holds);
        all_waits.extend(&acc.waits);
        out.scopes.push(ScopeStats {
            scope,
            claims: acc.claims,
            conflicts: acc.conflicts,
            holds: Summary::of(acc.holds),
            waits: Summary::of(acc.waits),
            open: acc.open,
        });
    }
    out.holds = Summary::of(all_holds);
    out.waits = Summary::of(all_waits);
    out.scopes.sort_by(|a, b| {
        b.conflicts
            .cmp(&a.conflicts)
            .then(b.waits.total_ms.cmp(&a.waits.total_ms))
            .then(a.scope.cmp(&b.scope))
    });
    out
}

/// When an expired lease's hold ended: its deadline, unless the state
/// doesn't know it or the expiry came first.
fn lapsed_at(state: Lookup<'_>, lease: &LeaseId, recorded: Ms) -> Ms {
    state(lease).map_or(recorded, |(_, deadline, _)| deadline.min(recorded))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_are_nearest_rank() {
        let s = Summary::of((1..=10).collect());
        assert_eq!(
            (s.count, s.total_ms, s.median_ms, s.p90_ms, s.max_ms),
            (10, 55, 5, 9, 10)
        );
        assert_eq!(Summary::of(vec![]), Summary::default());
        assert_eq!(Summary::of(vec![7]).p90_ms, 7);
    }

    const MIN: Ms = 60_000;
    const HOUR: Ms = 60 * MIN;
    const DAY: Ms = 24 * HOUR;

    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn dir() -> Dir {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mdkg-lease-stats-{}-{n}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&path).unwrap();
        Dir(path)
    }

    fn claim(store: &mut crate::Store, owner: &str, scope: &str, now: Ms) -> Outcome {
        store
            .execute(&Command::Claim {
                owner: owner.into(),
                scope: mdkg_coord::Scope::new(scope),
                mode: mdkg_coord::Mode::Exclusive,
                now,
                request: None,
                node: None,
                branch: None,
            })
            .unwrap()
    }

    fn granted(store: &mut crate::Store, owner: &str, scope: &str, now: Ms) -> LeaseId {
        match claim(store, owner, scope, now) {
            Outcome::Lease { lease } => lease,
            other => panic!("{owner} {scope} at {now}: {other:?}"),
        }
    }

    fn release(store: &mut crate::Store, owner: &str, lease: &LeaseId, now: Ms) {
        let outcome = store
            .execute(&Command::Release {
                owner: owner.into(),
                lease: lease.clone(),
                now,
            })
            .unwrap();
        assert_eq!(outcome, Outcome::Done);
    }

    /// R2: a synthetic week, asked about from day 2 to day 8.
    #[test]
    fn a_week_of_holds_conflicts_and_waits_reads_from_the_log() {
        let dir = dir();
        let path = dir.0.join("coord.sqlite");
        let mut store = crate::Store::open(&path, DAY).unwrap();

        // Before the window: none of it counts.
        let old = granted(&mut store, "a", "old.rs", 0);
        release(&mut store, "a", &old, HOUR);
        // Claimed before the window, released in it: the hold counts, the
        // claim doesn't.
        let y = granted(&mut store, "c", "y.rs", DAY + 23 * HOUR);
        release(&mut store, "c", &y, 2 * DAY + HOUR);
        // Day 3: b is refused twice while a holds x.rs, then granted.
        let d3 = 3 * DAY;
        let x = granted(&mut store, "a", "x.rs", d3);
        for now in [d3 + 10 * MIN, d3 + 20 * MIN] {
            assert!(matches!(
                claim(&mut store, "b", "x.rs", now),
                Outcome::Refused {
                    error: Error::Held(_)
                }
            ));
        }
        release(&mut store, "a", &x, d3 + 70 * MIN);
        let xb = granted(&mut store, "b", "x.rs", d3 + 80 * MIN);
        release(&mut store, "b", &xb, d3 + 2 * HOUR);
        // Lapsed on day 6, its expiry recorded five hours later: held a day.
        granted(&mut store, "e", "w.rs", 5 * DAY);
        let expired = store
            .execute(&Command::ExpireDue {
                now: 6 * DAY + 5 * HOUR,
            })
            .unwrap();
        assert!(matches!(expired, Outcome::Expired { ref leases } if leases.len() == 1));
        // Lapsed with no expiry recorded at all: still held a day.
        granted(&mut store, "f", "v.rs", 6 * DAY + 12 * HOUR);
        // Held now.
        granted(&mut store, "d", "z.rs", 7 * DAY + 20 * HOUR);

        let stats = store.lease_stats(2 * DAY, 8 * DAY).unwrap();
        let row = |scope: &str| {
            let s = stats.scopes.iter().find(|s| s.scope == scope).unwrap();
            (
                s.claims,
                s.conflicts,
                s.holds.count,
                s.holds.total_ms,
                s.waits.count,
                s.waits.total_ms,
                s.open,
            )
        };
        assert_eq!(row("x.rs"), (2, 2, 2, 110 * MIN, 1, 70 * MIN, 0));
        assert_eq!(row("y.rs"), (0, 0, 1, 2 * HOUR, 0, 0, 0));
        assert_eq!(row("w.rs"), (1, 0, 1, DAY, 0, 0, 0));
        assert_eq!(row("v.rs"), (1, 0, 1, DAY, 0, 0, 0));
        assert_eq!(row("z.rs"), (1, 0, 0, 0, 0, 0, 1));
        assert!(stats.scopes.iter().all(|s| s.scope != "old.rs"));
        assert_eq!(stats.scopes[0].scope, "x.rs", "most conflicts first");
        assert_eq!(
            (stats.claims, stats.conflicts, stats.open, stats.unread),
            (5, 2, 1, 0)
        );
        assert_eq!(
            (stats.holds.count, stats.holds.max_ms, stats.holds.median_ms),
            (5, DAY, 2 * HOUR)
        );
        assert_eq!((stats.waits.count, stats.waits.max_ms), (1, 70 * MIN));

        // A window that starts after everything: only what's held now.
        let late = store.lease_stats(8 * DAY, 8 * DAY).unwrap();
        assert_eq!(
            (late.claims, late.conflicts, late.holds.count, late.open),
            (0, 0, 0, 1)
        );

        // R1 in the store: the conflict rows name the holder and the
        // requester, and the grant row its wait.
        let conn = rusqlite::Connection::open(&path).unwrap();
        let rows: Vec<serde_json::Value> = conn
            .prepare("SELECT event FROM events ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|t| serde_json::from_str(&t.unwrap()).unwrap())
            .collect();
        let conflicts: Vec<_> = rows.iter().filter(|e| e["kind"] == "conflict").collect();
        assert_eq!(conflicts.len(), 2);
        for e in conflicts {
            assert_eq!(e["requester"], "b");
            assert_eq!(e["holder"]["owner"], "a");
            assert_eq!(e["holder"]["lease"], x.0);
        }
        let grants: Vec<_> = rows.iter().filter(|e| e["kind"] == "granted").collect();
        assert_eq!(grants.len(), 1, "{rows:?}");
        assert_eq!(grants[0]["lease"], xb.0);
        assert_eq!(grants[0]["wait_ms"], 70 * MIN);
    }

    /// A commit refused for its stale base ends the hold when it's refused,
    /// and an offline lease reconciled into a held scope is a conflict but
    /// not a wait (its owner worked offline).
    #[test]
    fn a_stale_commit_ends_its_hold_and_a_reconciled_conflict_starts_no_wait() {
        let dir = dir();
        let path = dir.0.join("coord.sqlite");
        let mut store = crate::Store::open(&path, DAY).unwrap();
        store
            .execute(&Command::Register {
                leaf: mdkg_coord::Scope::new("w/x"),
                content: "v0".into(),
            })
            .unwrap();
        let shared = |owner: &str| Command::Claim {
            owner: owner.into(),
            scope: mdkg_coord::Scope::new("w/x"),
            mode: mdkg_coord::Mode::Shared,
            now: 0,
            request: None,
            node: None,
            branch: None,
        };
        let commit = |owner: &str, lease: &LeaseId, content: &str, now| Command::Commit {
            owner: owner.into(),
            lease: lease.clone(),
            changes: [(mdkg_coord::Scope::new("w/x"), Some(content.to_string()))].into(),
            source: None,
            now,
            landed: false,
        };
        let lease = |o| match o {
            Outcome::Lease { lease } => lease,
            other => panic!("{other:?}"),
        };
        let a = lease(store.execute(&shared("a")).unwrap());
        let b = lease(store.execute(&shared("b")).unwrap());
        assert!(matches!(
            store.execute(&commit("a", &a, "v1", MIN)).unwrap(),
            Outcome::Committed { .. }
        ));
        assert_eq!(
            store.execute(&commit("b", &b, "v2", 10 * MIN)).unwrap(),
            Outcome::Refused {
                error: Error::CasFailed
            }
        );

        let held = granted(&mut store, "c", "f.rs", 0);
        let offline = mdkg_coord::Lease {
            id: LeaseId("local-1".into()),
            owner: "d".into(),
            scope: mdkg_coord::Scope::new("f.rs"),
            mode: mdkg_coord::Mode::Exclusive,
            base: String::new(),
            deadline: HOUR,
            status: Status::Active,
            confirmed: false,
            offline: true,
            committed_at: None,
            result: None,
            reason: None,
            local_id: None,
            changeset: None,
            node: None,
            branch: None,
            session: None,
            granted: None,
        };
        assert!(matches!(
            store
                .execute(&Command::Reconcile {
                    lease: Box::new(offline),
                    now: 5 * MIN,
                })
                .unwrap(),
            Outcome::Reconciled {
                status: Status::Conflict,
                ..
            }
        ));
        release(&mut store, "c", &held, 20 * MIN);
        granted(&mut store, "d", "f.rs", 30 * MIN);

        let stats = store.lease_stats(0, 2 * HOUR).unwrap();
        let scope = |name: &str| stats.scopes.iter().find(|s| s.scope == name).unwrap();
        let w = scope("w/x");
        assert_eq!((w.holds.count, w.holds.total_ms), (2, 11 * MIN));
        assert_eq!(
            w.holds.max_ms,
            10 * MIN,
            "b's hold ends at its refused commit"
        );
        let f = scope("f.rs");
        assert_eq!((f.claims, f.conflicts, f.waits.count, f.open), (2, 1, 0, 1));
    }

    /// Lease records an import brought in are another store's: left out.
    #[test]
    fn imported_lease_records_are_left_out() {
        let dir = dir();
        let path = dir.0.join("coord.sqlite");
        let mut store = crate::Store::open(&path, DAY).unwrap();
        let foreign = Command::Claim {
            owner: "z".into(),
            scope: mdkg_coord::Scope::new("elsewhere.rs"),
            mode: mdkg_coord::Mode::Exclusive,
            now: DAY,
            request: None,
            node: None,
            branch: None,
        };
        let body = serde_json::json!({
            "journal": 1,
            "command": foreign,
            "outcome": Outcome::Lease { lease: LeaseId("lease-1".into()) },
        });
        store
            .import_records(
                "test-import",
                &[crate::log::Imported {
                    ts_ms: DAY,
                    actor: "z".into(),
                    kind: "lease.claim".into(),
                    subject: vec![],
                    body: body.as_object().unwrap().clone(),
                }],
            )
            .unwrap();
        granted(&mut store, "a", "here.rs", 2 * DAY);
        let stats = store.lease_stats(0, 2 * DAY).unwrap();
        let scopes: Vec<_> = stats.scopes.iter().map(|s| s.scope.as_str()).collect();
        assert_eq!(scopes, ["here.rs"]);
    }
}
