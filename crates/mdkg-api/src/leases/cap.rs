//! The per-actor lease ceiling (P2PARAMS): the kernel's rule, with the
//! graph's committed number (`coordination.leases.max_per_actor`,
//! [`committed_lease_policy`]). Every lease a command takes is checked
//! here, inside the claim's own store transaction: a planned claim's
//! build ([`at_lease_cap`]), and every other fresh exclusive claim through
//! [`claim_within_cap`]. No caller runs a claim of its own beside these.

use mdkg_coord::{Command, Coordinator, Outcome, Status};
use mdkg_coord_sqlite::{Store, StoreError};
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_graph::{GraphError, config};

use super::repo::{Repo, committed_lease_policy};
use crate::store::store_error;

/// Whether `actor` holds `cap` live leases, so a new one is refused.
pub fn at_lease_cap(state: &Coordinator, actor: &str, now: u64, cap: config::MaxLeases) -> bool {
    state
        .leases()
        .filter(|l| {
            l.owner == actor && l.confirmed && l.status == Status::Active && l.deadline > now
        })
        .count()
        >= cap.0
}

/// The refusal of a claim past `cap`: `coord.lease_limit`.
pub fn lease_cap_error(cap: config::MaxLeases) -> GraphError {
    GraphError::conflict(
        Code::CoordLeaseLimit,
        format!("you hold {} leases, the most one actor may", cap.0),
    )
    .with_hint(format!(
        "release what you're done with; `{BIN} status` lists your leases \
         (the cap is coordination.leases.max_per_actor)"
    ))
}

/// Runs `claim` (a [`Command::Claim`]) in its own store transaction,
/// refused with [`lease_cap_error`] before anything is journaled when its
/// owner already holds the repository's cap. The store's own refusals
/// come back as its outcome, as [`Store::execute`] gives them.
pub fn claim_within_cap(
    repo: &Repo,
    store: &mut Store,
    claim: Command,
) -> Result<Outcome, GraphError> {
    let Command::Claim { owner, now, .. } = &claim else {
        return Err(GraphError::failure(
            Code::CoordStoreFailed,
            "a capped claim must be a claim",
        ));
    };
    let (owner, now) = (owner.clone(), *now);
    let cap = committed_lease_policy(repo)?.max_per_actor;
    let mut capped = false;
    let outcome = store.execute_with(|state| {
        if at_lease_cap(state, &owner, now, cap) {
            capped = true;
            // Rolls the transaction back; `capped` says why.
            return Err(StoreError::Schema("capped".into()));
        }
        Ok(claim)
    });
    if capped {
        return Err(lease_cap_error(cap));
    }
    outcome.map_err(store_error)
}
