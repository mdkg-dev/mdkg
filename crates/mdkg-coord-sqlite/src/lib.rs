//! The local coordinator backend, backed by SQLite and shared across worktrees.
//!
//! One SQLite database in the git common directory, so every worktree of a
//! repository shares the same leases, versions and settlement queue. It is
//! never committed: the common directory isn't part of any worktree.
//!
//! - [`Store`] journals every [`mdkg_coord::Command`] with its outcome and
//!   keeps the coordinator's state next to it, both in one transaction. The
//!   journal is the record; the state is a cache that [`Store::rebuild`] can
//!   recreate by replay.
//! - [`git`] reads main and worktrees: the leaves on a branch with their
//!   content hashes, the commit a worktree is on, and checking a file out of
//!   another branch's commit (`sync`).
//! - [`mail`] keeps rooms and messages beside the leases (harness v0.1 M1),
//!   without touching the lease journal.
//! - [`ledger`] keeps the flow tables beside the mail: which nodes a message
//!   is about, what it supersedes and when it expires; [`entries`] is the
//!   ledger itself, typed entries on each node and the gate they feed.
//! - [`wave_receipt`] keeps each landed wave's receipt, a coordinator's
//!   record the close gate covers a wave's own commits by.
//! - [`Store::observe_main`] reads main and applies it inside the write
//!   transaction, so no other change can land between the read and the apply.

mod activity;
pub mod code_main;
mod digest_cache;
pub mod entries;
pub mod events;
pub mod git;
pub mod idle_look;
pub mod lease_stats;
pub mod ledger;
pub mod lifecycle;
pub mod log;
pub mod look;
pub mod mail;
pub mod mail_list;
pub mod managed;
pub mod projection;
pub mod queue;
pub mod serve;
pub mod session;
pub mod snapshot;
pub mod sqlite_header;
mod store;
pub mod wake;
pub mod watch_cursor;
pub mod wave_receipt;

pub use idle_look::with_read_deadline;

pub use activity::{
    ActivityCursor, ActivitySnapshot, Completion, LeaseClaim, completions_for_receipt,
};

pub use store::{
    BackupInfo, BeforeCommit, ChainOutcomes, Chained, CheckedStore, DEFAULT_TTL_MS, LogReport,
    OpenCheck, PLAIN_FSYNC_ENV, REFUSE_UPGRADE_ENV, ReadOnlyOpen, Restored, SCHEMA_VERSION,
    SideFileCreated, Store, StoreError, Upgrade, allow_store_upgrades, backups, build_label,
    check_on_open, check_restore_source, copy_of, forbid_store_writes,
    read_only_opens_on_this_thread, restore, restore_if_head, snapshot, store_upgrade_switch,
    store_upgrades_allowed, store_writes_forbidden, stored_label, take_side_files_created,
    with_store_upgrade, without_store_writes,
};

#[cfg(test)]
#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
