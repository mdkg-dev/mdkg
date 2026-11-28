//! The room-supervisor lease (P3LEASE): one runtime drives a room's agents
//! at a time. It's an ordinary role lease on [`SCOPE`] in the room's own
//! store: roles are per store, never delegated to a lease authority, never
//! held by a session, and need nothing of the graph but its store, so
//! [`claim`] and [`release`] act on the store alone, before any graph
//! sync, preparation or intent replay. A role needs nothing else before
//! its claim than its expired leases expired ([`super::repo::expire_due`]).
//!
//! Renew-or-claim of a role has one owner, [`renew_or_claim`] (ROLECLAIM):
//! [`claim`] builds its command there, and so does the claim op's role
//! branch ([`super::engine::claim_command`]), single or many targets. Both
//! pass the command through the claim checks' one place,
//! [`super::engine::ClaimChecks::admit`], with the checks each holder
//! takes ([`ROOM`] says which `agents up`'s holder skips, and why). So a
//! claim here is the claim `mdkg claim role:supervisor` makes:
//! - `agents up` takes it as its supervisor's holder before it does
//!   anything else, renews it before each turn it admits and while each
//!   turn runs, and releases it when it ends;
//! - an attached session that orchestrates the room (root) claims it as its
//!   actor (`mdkg claim role:supervisor`) and renews it each turn (OPTIONS
//!   A7 (a));
//! - A coordinating host calls [`claim`] and [`release`] in process.
//!
//! Like every role, it has the store's TTL: a holder that crashes keeps it
//! until it expires, unless its own runtime can prove it's gone and
//! releases it as that holder (`agents up` does, from its supervisor
//! records).

use mdkg_coord::{Command, Coordinator, Lease, Mode, Scope, Status};
use mdkg_coord_sqlite::Store;
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;

use super::engine::ClaimChecks;
use crate::store::store_error;

/// The room-supervisor lease's scope: a role, so its holder also reads the
/// room supervisor's mail.
pub const SCOPE: &str = "role:supervisor";

/// The checks [`claim`] passes its command through: the claim op's
/// ([`super::engine::ClaimChecks`]) with what doesn't apply to a
/// supervisor's holder (`mdkg-supervisor-<id>`, one name per supervisor,
/// holding this one lease) left out. `mdkg claim role:supervisor`, as an
/// attached session or anyone else, takes every check.
/// - The session check (LEASESESSION) runs, as a caller in no session:
///   the holder is the supervisor's, never a session's, and a role is
///   never held by one, so it refuses nothing here.
/// - The per-actor cap (`coordination.leases.max_per_actor`) doesn't: its
///   number is the graph's committed config, which [`claim`] can't read
///   on the store alone (P3LEASE F1: the room lease comes before any graph
///   bind), and a holder named for one supervisor holds one lease, which no
///   cap (1 to 1,000) refuses.
/// - Neither do the checks against your own other leases
///   ([`super::engine::claim_checks`]): they name the claim as typed
///   (its target and the command to retry), which `agents up` has none of,
///   and refuse a lease the holder can't have (a shared role, or a lease
///   inside `role:supervisor`).
pub const ROOM: ClaimChecks<'static> = ClaimChecks {
    own: None,
    session: None,
    cap: None,
};

/// The live lease on [`SCOPE`] in `state` at `now`: active, confirmed and
/// before its deadline.
fn live(state: &Coordinator, now: u64) -> Option<&Lease> {
    let scope = Scope::new(SCOPE);
    state
        .leases()
        .find(|l| l.scope == scope && l.confirmed && l.status == Status::Active && l.deadline > now)
}

/// The one renew-or-claim of a role scope (ROLECLAIM), from `state` as
/// the claim's transaction reads it: a renewal of `holder`'s live lease on
/// `scope`, else an exclusive claim of it, which the coordinator refuses
/// while anyone else holds it. A lease of `holder`'s that lapsed is
/// claimed again. A role holds on every branch and no node, so the claim
/// names neither. The commands of `agents up`'s room lease ([`claim`]) and
/// of `mdkg claim role:*` ([`super::engine::claim_command`]) both come
/// from here.
pub fn renew_or_claim(state: &Coordinator, holder: &str, scope: &Scope, now: u64) -> Command {
    let own = state.leases().find(|l| {
        l.owner == holder
            && l.scope == *scope
            && l.confirmed
            && l.status == Status::Active
            && l.deadline > now
    });
    match own {
        Some(l) => Command::Heartbeat {
            owner: holder.to_string(),
            lease: l.id.clone(),
            now,
        },
        None => Command::Claim {
            owner: holder.to_string(),
            scope: scope.clone(),
            mode: Mode::Exclusive,
            now,
            request: None,
            node: None,
            branch: None,
        },
    }
}

/// The actor holding the room-supervisor lease in `store` at `now`, if any.
pub fn holder(store: &Store, now: u64) -> Result<Option<String>, GraphError> {
    let state = store.coordinator().map_err(store_error)?;
    Ok(live(&state, now).map(|l| l.owner.clone()))
}

/// Takes the room-supervisor lease for `holder` in one store transaction,
/// or renews it when `holder` has it ([`renew_or_claim`]), checked as
/// [`ROOM`] says; a lease of `holder`'s that lapsed is claimed again
/// unless someone else took it. Refused with `coord.lease_held`, naming
/// the holder, while anyone else has it.
pub fn claim(store: &mut Store, holder: &str, now: u64) -> Result<(), GraphError> {
    crate::actor::check_actor(holder)?;
    crate::mail::check_actor_mailbox(holder, true)?;
    super::repo::expire_due(store, now)?;
    let scope = Scope::new(SCOPE);
    let mut refused = None;
    let outcome = store.execute_with(|state| {
        let command = renew_or_claim(state, holder, &scope, now);
        match ROOM.admit(state, &command) {
            Ok(()) => Ok(command),
            Err(e) => {
                refused = Some(e);
                // Rolls the transaction back; `refused` says why.
                Err(mdkg_coord_sqlite::StoreError::Schema("refused".into()))
            }
        }
    });
    if let Some(e) = refused {
        return Err(e);
    }
    if outcome.map_err(store_error)?.error().is_none() {
        return Ok(());
    }
    Err(held(self::holder(store, now)?.as_deref()))
}

/// Releases `holder`'s room-supervisor lease; none of its own live is
/// nothing to release.
pub fn release(store: &mut Store, holder: &str, now: u64) -> Result<(), GraphError> {
    let outcome = store.execute_with(|state| {
        let Some(l) = live(state, now).filter(|l| l.owner == holder) else {
            return Err(mdkg_coord_sqlite::StoreError::Schema("not_held".into()));
        };
        Ok(Command::Release {
            owner: holder.to_string(),
            lease: l.id.clone(),
            now,
        })
    });
    match outcome {
        Err(mdkg_coord_sqlite::StoreError::Schema(why)) if why == "not_held" => Ok(()),
        Err(e) => Err(store_error(e)),
        Ok(outcome) => match outcome.error() {
            None => Ok(()),
            Some(e) => Err(GraphError::failure(
                Code::CoordStoreFailed,
                format!("the room-supervisor lease ({SCOPE}) couldn't be released: {e:?}"),
            )),
        },
    }
}

/// The refusal while `holder` has the room (`None`: it changed hands as
/// the refusal was read).
pub fn held(holder: Option<&str>) -> GraphError {
    let who = holder.map_or_else(|| "another runtime".to_string(), crate::shown::shown);
    GraphError::conflict(
        Code::CoordLeaseHeld,
        format!("another runtime drives this room: {who} holds its supervisor lease ({SCOPE})"),
    )
    .with_hint(format!(
        "stop it first (`{BIN} agents stop --all --drain`), or have the session holding it run \
         `{BIN} release {SCOPE}`; a holder that crashed keeps it until it expires"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord::{Command, Mode, Outcome, Scope};

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn claim_command(owner: &str, now: u64) -> Command {
        claim_command_of(owner, &Scope::new(SCOPE), now)
    }

    fn claim_command_of(owner: &str, scope: &Scope, now: u64) -> Command {
        Command::Claim {
            owner: owner.into(),
            scope: scope.clone(),
            mode: Mode::Exclusive,
            now,
            request: None,
            node: None,
            branch: None,
        }
    }

    #[test]
    fn the_holder_is_the_live_lease_on_the_scope_and_none_once_it_lapses_or_ends() {
        let dir = std::env::temp_dir().join(format!("mdkg-room-lease-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let scratch = Scratch(dir);
        let mut store = Store::open(&scratch.0.join("coord.sqlite"), 1_000).expect("store");
        assert_eq!(holder(&store, 0).expect("read"), None);
        let Outcome::Lease { lease } = store
            .execute(&claim_command("a@supervisor-1", 10))
            .expect("claim")
        else {
            panic!("the first claim isn't granted");
        };
        assert_eq!(
            holder(&store, 500).expect("read").as_deref(),
            Some("a@supervisor-1")
        );
        // A second holder is refused while the first holds it.
        assert!(matches!(
            store.execute(&claim_command("b", 20)).expect("claim"),
            Outcome::Refused { .. }
        ));
        // Past its deadline nobody holds it, though it isn't expired yet.
        assert_eq!(holder(&store, 1_010).expect("read"), None);
        store
            .execute(&Command::Release {
                owner: "a@supervisor-1".into(),
                lease,
                now: 30,
            })
            .expect("release");
        assert_eq!(holder(&store, 40).expect("read"), None);
    }

    /// The room's claim is one store transaction: it takes the lease, renews
    /// it for its holder, refuses anyone else naming the holder, expires a
    /// lapsed lease before claiming, and a release by its holder ends it
    /// (another's release changes nothing).
    #[test]
    fn a_claim_takes_renews_refuses_and_reclaims_a_lapsed_lease() {
        let dir = std::env::temp_dir().join(format!("mdkg-room-claim-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let scratch = Scratch(dir);
        let mut store = Store::open(&scratch.0.join("coord.sqlite"), 1_000).expect("store");
        claim(&mut store, "mdkg-supervisor-a", 10).expect("taken");
        claim(&mut store, "mdkg-supervisor-a", 900).expect("renewed");
        let refused = claim(&mut store, "root", 1_500).expect_err("held");
        assert_eq!(refused.diagnostic.code, Code::CoordLeaseHeld);
        assert!(refused.diagnostic.message.contains("mdkg-supervisor-a"));
        assert!(refused.diagnostic.message.contains(SCOPE));
        // Renewed at 900, so it lapses at 1,900: then root may take it.
        claim(&mut store, "root", 1_950).expect("a lapsed lease is claimed");
        assert_eq!(holder(&store, 1_960).unwrap().as_deref(), Some("root"));
        release(&mut store, "mdkg-supervisor-a", 1_970).expect("not its lease: nothing");
        assert_eq!(holder(&store, 1_980).unwrap().as_deref(), Some("root"));
        release(&mut store, "root", 1_990).expect("released");
        assert_eq!(holder(&store, 2_000).unwrap(), None);
        assert!(
            claim(&mut store, "human:peer", 2_010).is_err(),
            "no human holds a role"
        );
    }

    /// ROLECLAIM: the one renew-or-claim of a role renews only the
    /// holder's own live lease on that very scope; anyone else's, another
    /// role of the holder's, or its own lapsed lease make a claim, exclusive,
    /// on every branch and of no node.
    #[test]
    fn a_role_is_renewed_for_its_holder_and_claimed_otherwise() {
        let mut c = Coordinator::new(1_000);
        let reviewer = Scope::new("role:reviewer");
        let fresh = |c: &Coordinator, owner: &str, scope: &Scope, now: u64| {
            assert_eq!(
                renew_or_claim(c, owner, scope, now),
                claim_command_of(owner, scope, now)
            );
        };
        fresh(&c, "a", &reviewer, 10);
        let Outcome::Lease { lease } = c.apply(&claim_command_of("a", &reviewer, 10)) else {
            panic!("not granted");
        };
        assert_eq!(
            renew_or_claim(&c, "a", &reviewer, 500),
            Command::Heartbeat {
                owner: "a".into(),
                lease: lease.clone(),
                now: 500,
            }
        );
        fresh(&c, "b", &reviewer, 500);
        fresh(&c, "a", &Scope::new("role:writer"), 500);
        // Its deadline passed: claimed again, not renewed.
        fresh(&c, "a", &reviewer, 1_010);
    }

    /// The room's checks refuse nothing a supervisor's holder can meet:
    /// no cap, no checks against its other leases, and no session.
    #[test]
    fn the_room_checks_leave_out_the_cap_and_your_own_leases() {
        let mut c = Coordinator::new(1_000);
        let scope = Scope::new(SCOPE);
        for i in 0..3 {
            let path = Scope::new(format!("src/f{i}.rs"));
            assert!(matches!(
                c.apply(&claim_command_of("mdkg-supervisor-a", &path, 10)),
                Outcome::Lease { .. }
            ));
        }
        let command = renew_or_claim(&c, "mdkg-supervisor-a", &scope, 20);
        ROOM.admit(&c, &command).expect("no cap applies");
        let capped = ClaimChecks {
            cap: Some(mdkg_graph::config::MaxLeases(3)),
            ..ROOM
        };
        let refused = capped.admit(&c, &command).expect_err("at the cap");
        assert_eq!(refused.diagnostic.code, Code::CoordLeaseLimit);
    }
}
