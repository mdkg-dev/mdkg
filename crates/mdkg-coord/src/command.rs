//! Every coordinator operation as a serializable command.
//!
//! A backend journals commands and rebuilds state by replaying them: the
//! coordinator is deterministic, so the same commands always give the same
//! state. The same commands are what a remote protocol would carry.

use serde::{Deserialize, Serialize};

use crate::lease::{Coordinator, Error, Lease, LeaseId, Mode, Ms, Request, Status};
use crate::scope::Scope;
use crate::settlement::{Changes, ChangesetId, Observation, ObserveReport, Source};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Command {
    Register {
        leaf: Scope,
        content: String,
    },
    Claim {
        owner: String,
        scope: Scope,
        /// Absent in journals written before lease modes: exclusive.
        #[serde(default)]
        mode: Mode,
        now: Ms,
        request: Option<Request>,
        /// The node the scope holds, when it's a node file: no other actor
        /// may hold that node under any path (a renamed copy included).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<String>,
        /// The branch a branch-scoped lease holds its scope on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    Heartbeat {
        owner: String,
        lease: LeaseId,
        now: Ms,
    },
    Release {
        owner: String,
        lease: LeaseId,
        now: Ms,
    },
    /// Puts `owner`'s live lease in `session`'s hands: no TTL from now on.
    Hold {
        owner: String,
        lease: LeaseId,
        session: String,
    },
    Expire {
        lease: LeaseId,
        now: Ms,
    },
    ExpireDue {
        now: Ms,
    },
    Commit {
        owner: String,
        lease: LeaseId,
        changes: Changes,
        source: Option<Source>,
        now: Ms,
        /// The caller found the changes already on main and nothing of
        /// main's lost to them (see [`Coordinator::commit_landed`]). Left
        /// out when false, so earlier commands read and hash as they were.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        landed: bool,
    },
    Reconcile {
        lease: Box<Lease>,
        now: Ms,
    },
    ObserveMain {
        observation: Observation,
    },
    Abandon {
        changeset: ChangesetId,
    },
    PruneRequests {
        now: Ms,
    },
    IssueAlias {
        prefix: String,
        node: String,
        floor: u64,
    },
    SetWork {
        leaf: Scope,
        status: Option<String>,
        /// For a `done` mark: the changeset that recorded it.
        #[serde(default)]
        changeset: Option<ChangesetId>,
        actor: String,
        now: Ms,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum Outcome {
    Done,
    Lease { lease: LeaseId },
    Deadline { deadline: Ms },
    Expired { leases: Vec<LeaseId> },
    Committed { changeset: ChangesetId },
    Reconciled { lease: LeaseId, status: Status },
    Observed { report: ObserveReport },
    Abandoned { changesets: Vec<ChangesetId> },
    Pruned { count: usize },
    Alias { alias: String },
    Refused { error: Error },
}

impl Outcome {
    pub fn error(&self) -> Option<&Error> {
        match self {
            Outcome::Refused { error } => Some(error),
            _ => None,
        }
    }
}

fn outcome<T>(r: Result<T, Error>, ok: impl FnOnce(T) -> Outcome) -> Outcome {
    match r {
        Ok(v) => ok(v),
        Err(error) => Outcome::Refused { error },
    }
}

impl Coordinator {
    /// Runs one command. Refusals are outcomes, not panics, so a journal can
    /// record and replay them like any other result.
    pub fn apply(&mut self, command: &Command) -> Outcome {
        match command {
            Command::Register { leaf, content } => {
                outcome(self.register(leaf.clone(), content.clone()), |()| {
                    Outcome::Done
                })
            }
            Command::Claim {
                owner,
                scope,
                mode,
                now,
                request,
                node,
                branch,
            } => outcome(
                self.claim_on_branch(
                    owner,
                    scope,
                    *mode,
                    node.as_deref(),
                    branch.as_deref(),
                    *now,
                    request.clone(),
                ),
                |lease| Outcome::Lease { lease },
            ),
            Command::Heartbeat { owner, lease, now } => {
                outcome(self.heartbeat(owner, lease, *now), |deadline| {
                    Outcome::Deadline { deadline }
                })
            }
            Command::Release { owner, lease, now } => {
                outcome(self.release(owner, lease, *now), |()| Outcome::Done)
            }
            Command::Hold {
                owner,
                lease,
                session,
            } => outcome(self.hold(owner, lease, session), |()| Outcome::Done),
            Command::Expire { lease, now } => outcome(self.expire(lease, *now), |()| Outcome::Done),
            Command::ExpireDue { now } => Outcome::Expired {
                leases: self.expire_due(*now),
            },
            Command::Commit {
                owner,
                lease,
                changes,
                source,
                now,
                landed,
            } => outcome(
                self.commit_landed(owner, lease, changes, source.clone(), *now, *landed),
                |changeset| Outcome::Committed { changeset },
            ),
            Command::Reconcile { lease, now } => outcome(
                self.reconcile((**lease).clone(), *now),
                |(lease, status)| Outcome::Reconciled { lease, status },
            ),
            Command::ObserveMain { observation } => {
                outcome(self.observe_main(observation), |report| Outcome::Observed {
                    report,
                })
            }
            Command::Abandon { changeset } => outcome(self.abandon(*changeset), |changesets| {
                Outcome::Abandoned { changesets }
            }),
            Command::PruneRequests { now } => Outcome::Pruned {
                count: self.prune_requests(*now),
            },
            Command::IssueAlias {
                prefix,
                node,
                floor,
            } => Outcome::Alias {
                alias: self.issue_alias(prefix, node, *floor),
            },
            Command::SetWork {
                leaf,
                status,
                changeset,
                actor,
                now,
            } => outcome(
                self.set_work(leaf, status.clone(), *changeset, actor, *now),
                |()| Outcome::Done,
            ),
        }
    }

    /// [`Self::apply`], and whether the command changed the state. The
    /// answer is the one comparing the state with a copy taken before the
    /// command would give (events drained on both sides), but it reads only
    /// the few values the command can change, so a replay of a long journal
    /// doesn't copy the whole state once per command. A claim or a reconcile
    /// changes the state exactly when it records a new lease, that is, when
    /// it isn't an idempotent repeat.
    pub fn apply_changed(&mut self, command: &Command) -> (Outcome, bool) {
        let (generation, next, next_changeset) = (self.generation, self.next, self.next_changeset);
        let lease = match command {
            Command::Heartbeat { lease, .. }
            | Command::Release { lease, .. }
            | Command::Hold { lease, .. }
            | Command::Expire { lease, .. }
            | Command::Commit { lease, .. } => self.leases.get(lease).cloned(),
            _ => None,
        };
        let work = |c: &Self, leaf: &Scope| (c.work.get(leaf).cloned(), c.done.get(leaf).cloned());
        let work_before = match command {
            Command::SetWork { leaf, .. } => Some(work(self, leaf)),
            _ => None,
        };
        let outcome = self.apply(command);
        // No wildcard: a new command fails to compile here until it says
        // what it can change.
        let changed = match command {
            // Every change these make moves the generation; a refusal, or
            // an observation with nothing to apply, changes nothing.
            Command::Register { .. } | Command::ObserveMain { .. } | Command::Abandon { .. } => {
                self.generation != generation
            }
            // Recording a new lease takes a fresh id; an idempotent repeat
            // or a refusal returns before anything changes.
            Command::Claim { .. } | Command::Reconcile { .. } => self.next != next,
            // These change only the lease they name.
            Command::Heartbeat { lease: id, .. }
            | Command::Release { lease: id, .. }
            | Command::Hold { lease: id, .. }
            | Command::Expire { lease: id, .. } => self.leases.get(id) != lease.as_ref(),
            // A refused compare-and-swap marks the lease; a commit records
            // a changeset, which takes a fresh changeset id.
            Command::Commit { lease: id, .. } => {
                self.next_changeset != next_changeset || self.leases.get(id) != lease.as_ref()
            }
            // Each lease it lists was due, and expired.
            Command::ExpireDue { .. } => {
                matches!(&outcome, Outcome::Expired { leases } if !leases.is_empty())
            }
            Command::PruneRequests { .. } => {
                matches!(&outcome, Outcome::Pruned { count } if *count > 0)
            }
            // Every alias issued is recorded.
            Command::IssueAlias { .. } => true,
            // Only the leaf's temporary state and its done mark.
            Command::SetWork { leaf, .. } => work_before != Some(work(self, leaf)),
        };
        (outcome, changed)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::lease::ConflictReason;

    /// The pools a random command draws from: small, so commands repeat,
    /// collide and refuse often.
    const OWNERS: [&str; 2] = ["ana", "ben"];
    const SCOPES: [&str; 4] = ["s", "s/x", "s/y", "t"];
    const LEAVES: [&str; 3] = ["s/x", "s/y", "t"];
    const CONTENT: [&str; 2] = ["one", "two"];
    const TTL: Ms = 5_000;

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            // xorshift64*
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
        }
        fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
            items[self.below(items.len() as u64) as usize]
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
    }

    /// A random command against `c` at `now`: ids it names are mostly ones
    /// `c` issued, and the same values recur, so idempotent repeats, no-op
    /// renewals and repeated work states all occur.
    fn command(
        rng: &mut Rng,
        c: &Coordinator,
        now: Ms,
        commits: &[String],
        owners: &[&str],
        claims: u64,
    ) -> Command {
        let owner = rng.pick(owners).to_string();
        let scope = Scope::new(rng.pick(&SCOPES));
        let leaf = Scope::new(rng.pick(&LEAVES));
        let lease = LeaseId(format!("lease-{}", rng.below(c.next + 2)));
        let at = now - rng.below(2) * 1_000;
        // `claims` percent of commands are claims, besides those drawn.
        let kind = if rng.chance(claims) { 1 } else { rng.below(14) };
        match kind {
            0 => Command::Register {
                leaf,
                content: rng.pick(&CONTENT).into(),
            },
            1 => Command::Claim {
                owner,
                scope,
                mode: if rng.chance(30) {
                    Mode::Shared
                } else {
                    Mode::Exclusive
                },
                now: at,
                request: rng.chance(50).then(|| Request {
                    key: rng.pick(&["k1", "k2"]).into(),
                    valid_until: at + rng.below(3) * 2_000,
                }),
                node: rng.chance(20).then(|| "node-1".to_string()),
                branch: rng.chance(20).then(|| "side".to_string()),
            },
            2 => Command::Heartbeat {
                owner,
                lease,
                now: at,
            },
            3 => Command::Release {
                owner,
                lease,
                now: at,
            },
            4 => Command::Expire { lease, now: at },
            5 => Command::ExpireDue { now: at },
            6 => {
                let mut changes = Changes::new();
                for _ in 0..=rng.below(2) {
                    let content = rng.chance(80).then(|| rng.pick(&CONTENT).to_string());
                    changes.insert(Scope::new(rng.pick(&LEAVES)), content);
                }
                if rng.chance(10) {
                    changes.clear();
                }
                Command::Commit {
                    owner,
                    lease,
                    changes,
                    source: rng.chance(80).then(|| Source {
                        commit: format!("c{}", rng.below(6)),
                        branch: "side".into(),
                    }),
                    now: at,
                    landed: rng.chance(30),
                }
            }
            7 => {
                let id = format!("local-{}", rng.below(3));
                Command::Reconcile {
                    lease: Box::new(Lease {
                        id: LeaseId(id),
                        owner,
                        scope: scope.clone(),
                        mode: Mode::Exclusive,
                        base: if rng.chance(70) {
                            c.snapshot(&scope)
                        } else {
                            "stale".into()
                        },
                        deadline: at + rng.below(3) * TTL,
                        status: if rng.chance(90) {
                            Status::Active
                        } else {
                            Status::Released
                        },
                        confirmed: rng.chance(10),
                        offline: true,
                        committed_at: None,
                        result: None,
                        reason: None::<ConflictReason>,
                        local_id: None,
                        changeset: None,
                        node: None,
                        branch: None,
                        session: None,
                        granted: None,
                    }),
                    now: at,
                }
            }
            8 => {
                let mut leaves: BTreeMap<Scope, String> = c.leaves();
                for leaf in LEAVES {
                    match rng.below(4) {
                        0 => {
                            leaves.insert(Scope::new(leaf), rng.pick(&CONTENT).into());
                        }
                        1 => {
                            leaves.remove(&Scope::new(leaf));
                        }
                        _ => {}
                    }
                }
                let merged: BTreeSet<String> =
                    commits.iter().filter(|_| rng.chance(40)).cloned().collect();
                Command::ObserveMain {
                    observation: Observation {
                        read_generation: c.generation.saturating_sub(rng.below(2)),
                        leaves,
                        merged,
                        prefix: rng.chance(20).then(|| Scope::new("s")),
                    },
                }
            }
            9 => Command::Abandon {
                changeset: ChangesetId(rng.below(c.next_changeset + 1)),
            },
            10 => Command::PruneRequests { now: at },
            11 => Command::IssueAlias {
                prefix: "task".into(),
                node: format!("node-{}", rng.below(3)),
                floor: rng.below(4),
            },
            12 => Command::Hold {
                owner,
                lease,
                session: rng.pick(&["run-1", "run-2"]).into(),
            },
            _ => Command::SetWork {
                leaf,
                status: match rng.below(4) {
                    0 => None,
                    1 => Some("done".into()),
                    2 => Some("review".into()),
                    _ => Some("blocked".into()),
                },
                changeset: rng.chance(50).then(|| ChangesetId(rng.below(3))),
                actor: owner,
                now: at,
            },
        }
    }

    fn op(command: &Command) -> &'static str {
        match command {
            Command::Register { .. } => "register",
            Command::Claim { .. } => "claim",
            Command::Heartbeat { .. } => "heartbeat",
            Command::Release { .. } => "release",
            Command::Hold { .. } => "hold",
            Command::Expire { .. } => "expire",
            Command::ExpireDue { .. } => "expire_due",
            Command::Commit { .. } => "commit",
            Command::Reconcile { .. } => "reconcile",
            Command::ObserveMain { .. } => "observe_main",
            Command::Abandon { .. } => "abandon",
            Command::PruneRequests { .. } => "prune_requests",
            Command::IssueAlias { .. } => "issue_alias",
            Command::SetWork { .. } => "set_work",
        }
    }

    /// Over seeded random journals, `apply_changed` gives the outcome
    /// `apply` gives, and says the state changed exactly when it differs
    /// from a copy taken before the command. Every command is seen both
    /// changing the state and (but for an alias, which always records
    /// one) leaving it as it was.
    #[test]
    fn apply_changed_agrees_with_comparing_whole_states() {
        let mut seen: BTreeSet<(&str, bool)> = BTreeSet::new();
        for seed in 1..=40u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut c = Coordinator::new(TTL);
            let mut now: Ms = 10_000;
            let mut commits = Vec::new();
            for step in 0..1_500 {
                now += rng.below(3) * 1_000;
                let command = command(&mut rng, &c, now, &commits, &OWNERS, 0);
                if let Command::Commit {
                    source: Some(s), ..
                } = &command
                {
                    commits.push(s.commit.clone());
                }
                let mut whole = c.clone();
                let expected = whole.apply(&command);
                whole.drain_events();
                let before = c.clone();
                let (outcome, changed) = c.apply_changed(&command);
                c.drain_events();
                assert_eq!(outcome, expected, "seed {seed} step {step}: {command:?}");
                assert_eq!(c, whole, "seed {seed} step {step}: {command:?}");
                assert_eq!(
                    changed,
                    c != before,
                    "seed {seed} step {step}: {command:?} -> {outcome:?}"
                );
                seen.insert((op(&command), changed));
            }
        }
        for name in [
            "register",
            "claim",
            "heartbeat",
            "release",
            "hold",
            "expire",
            "expire_due",
            "commit",
            "reconcile",
            "observe_main",
            "abandon",
            "prune_requests",
            "issue_alias",
            "set_work",
        ] {
            assert!(
                seen.contains(&(name, true)),
                "{name} never changed the state"
            );
            if name != "issue_alias" {
                assert!(seen.contains(&(name, false)), "{name} never left it alone");
            }
        }
    }

    /// [`Coordinator::waiting_since`] as it was: a walk of every lease in
    /// order.
    fn waiting_since_walking_every_lease(
        c: &Coordinator,
        owner: &str,
        scope: &Scope,
    ) -> Option<Ms> {
        let mut since = None;
        for l in c.leases().filter(|l| l.owner == owner && l.scope == *scope) {
            if l.local_id.is_some() && !l.confirmed {
                continue;
            }
            match (l.status, l.reason) {
                (Status::Conflict, Some(ConflictReason::Held)) => {
                    since = since.or(Some(l.deadline.saturating_sub(c.ttl)));
                }
                (Status::Conflict, Some(ConflictReason::Stale)) => {}
                _ => since = None,
            }
        }
        since
    }

    /// [`Coordinator::prune_denied`] as it was: two walks of every lease in
    /// order.
    fn prune_denied_walking_every_lease(c: &mut Coordinator, owner: &str) {
        use crate::lease::{MAX_DENIED, MAX_DENIED_PER_OWNER};
        let named: BTreeSet<LeaseId> = c
            .requests
            .values()
            .filter_map(|r| match &r.outcome {
                Ok(id) | Err(Error::Held(id)) => Some(id.clone()),
                Err(_) => None,
            })
            .collect();
        let denied = |l: &Lease| {
            !l.confirmed
                && l.status == Status::Conflict
                && l.reason == Some(ConflictReason::Held)
                && l.local_id.is_none()
                && !named.contains(&l.id)
        };
        let mine: Vec<LeaseId> = c
            .leases()
            .filter(|l| denied(l) && l.owner == owner)
            .map(|l| l.id.clone())
            .collect();
        let all: Vec<LeaseId> = c
            .leases()
            .filter(|l| denied(l))
            .map(|l| l.id.clone())
            .collect();
        let mut drop: BTreeSet<LeaseId> = BTreeSet::new();
        drop.extend(
            mine.iter()
                .take((mine.len() + 1).saturating_sub(MAX_DENIED_PER_OWNER))
                .cloned(),
        );
        drop.extend(
            all.iter()
                .take((all.len() + 1).saturating_sub(MAX_DENIED))
                .cloned(),
        );
        if drop.is_empty() {
            return;
        }
        c.order.retain(|id| !drop.contains(id));
        c.leases.retain(|id, _| !drop.contains(id));
    }

    /// The claim's scans of past leases, which find the leases that count
    /// first and walk the order only for them, agree with walking every
    /// lease, after every command of seeded random journals: for the
    /// claimant and one other owner each time. Enough owners refuse each
    /// other that both limits on kept refusals are reached.
    #[test]
    fn claim_scans_agree_with_walking_every_lease() {
        use crate::lease::{MAX_DENIED, MAX_DENIED_PER_OWNER};
        let owners: Vec<String> = (0..24).map(|n| format!("agent-{n}")).collect();
        let owners: Vec<&str> = owners.iter().map(String::as_str).collect();
        let held = |l: &Lease| {
            !l.confirmed && l.status == Status::Conflict && l.reason == Some(ConflictReason::Held)
        };
        let (mut most_by_one, mut most_in_all) = (0, 0);
        for seed in 1..=6u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut c = Coordinator::new(TTL);
            let mut now: Ms = 10_000;
            let mut commits = Vec::new();
            for step in 0..2_000 {
                now += rng.below(2) * 1_000;
                let command = command(&mut rng, &c, now, &commits, &owners, 60);
                if let Command::Commit {
                    source: Some(s), ..
                } = &command
                {
                    commits.push(s.commit.clone());
                }
                c.apply(&command);
                c.drain_events();
                most_in_all = most_in_all.max(c.leases().filter(|l| held(l)).count());
                let claimant = match &command {
                    Command::Claim { owner, .. } => owner.as_str(),
                    _ => owners[0],
                };
                for owner in [claimant, rng.pick(&owners)] {
                    most_by_one =
                        most_by_one.max(c.leases().filter(|l| held(l) && l.owner == owner).count());
                    for scope in SCOPES.map(Scope::new) {
                        assert_eq!(
                            c.waiting_since(owner, &scope),
                            waiting_since_walking_every_lease(&c, owner, &scope),
                            "seed {seed} step {step}: {owner} {scope}"
                        );
                    }
                    let (mut fast, mut walked) = (c.clone(), c.clone());
                    fast.prune_denied(owner);
                    prune_denied_walking_every_lease(&mut walked, owner);
                    assert_eq!(fast, walked, "seed {seed} step {step}: {owner}");
                }
            }
        }
        assert!(most_by_one >= MAX_DENIED_PER_OWNER, "{most_by_one}");
        assert!(most_in_all >= MAX_DENIED, "{most_in_all}");
    }
}
