//! The shared lease/coordinator engine, moved before its registry handlers.

#[cfg(unix)]
pub mod authority;
#[cfg(not(unix))]
#[path = "authority_none.rs"]
pub mod authority;
pub mod bind;
pub mod cap;
pub mod changeset;
mod checkout;
pub mod claim;
pub mod engine;
mod expire;
pub mod graph;
pub mod holds;
pub mod inputs;
pub mod model;
pub mod paths;
pub mod release;
pub mod renew;
pub mod repo;
pub mod request;
pub mod session;
pub mod stats;
pub mod status;
pub mod supervisor;
pub mod turn;
pub mod update;

pub(crate) use checkout::budget_from_profile;
pub use checkout::{AuditError, BUDGET_KEYS, audit, changes};
pub use mdkg_git::walk::Changes as CheckoutChanges;
pub use mdkg_git::{Layout, Limit, Refusal, Tracked};
