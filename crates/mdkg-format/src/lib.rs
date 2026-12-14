//! The mdkg file format: node files (markdown with a `---` frontmatter
//! block), identifiers and references, and the canonical forms used for
//! hashing.
//!
//! The format is the kernel's only compatibility promise, so this
//! crate reproduces mdkg 0.6.0 exactly and is checked against the
//! conformance suite (`conformance/`). The parser and merge/origin engine
//! are pure and build for WASM. Beside them are the helpers every crate
//! shares, one home each (P2HELPERS): [`time`] (the clock and RFC 3339),
//! [`fs`] (folder syncs) and [`shell`] (shell words). Native callers can
//! opt into settings file reads through `settings-fs` and pinned directory
//! barriers through `directory-fd`.
//!
//! Format 0.7 (`docs/format-0.7.md`) adds UUIDv7 identity: [`id`] holds
//! ids, refs and prefixes, and [`handle`] resolves what a user types.

pub mod actor;
pub mod canonical;
pub mod diag;
pub mod error;
pub mod fence;
pub mod frontmatter;
pub mod fs;
pub mod glob;
pub mod handle;
pub mod hash;
pub mod id;
pub mod ids;
pub mod js;
pub mod node;
pub mod program;
pub mod schema07;
pub mod settings;
pub mod shell;
pub mod source;
pub mod source_anchor;
pub mod source_digest;
pub mod source_lock;
pub mod time;
pub mod uuid7;

pub use diag::{Code, Diagnostic, Facts, Severity, TurnFact};
pub use error::FormatError;
pub use frontmatter::{Frontmatter, Value};
pub use hash::Digest;
pub use id::{IdError, IdPrefix, NodeId, NodeRef, Uuid, Uuid7};
pub use node::{EdgeMap, Node, ParseOptions, TemplateSchema};

/// Shared wire names for the coordinator event stream. The stream is
/// open to other types, so a reader must also accept unknown names.
pub mod event_type {
    pub const LEASE_PREFIX: &str = "mdkg.lease.";
    pub const LEASE_CLAIMED: &str = "mdkg.lease.claimed";
    pub const LEASE_REFUSED: &str = "mdkg.lease.refused";
    pub const LEASE_RENEWED: &str = "mdkg.lease.renewed";
    pub const LEASE_RELEASED: &str = "mdkg.lease.released";
    pub const LEASE_HELD_BY_SESSION: &str = "mdkg.lease.held_by_session";
    pub const LEASE_EXPIRED: &str = "mdkg.lease.expired";
    pub const LEASE_RECONCILED: &str = "mdkg.lease.reconciled";

    pub const CHANGESET_COMMITTED: &str = "mdkg.changeset.committed";
    pub const CHANGESET_ABANDONED: &str = "mdkg.changeset.abandoned";
    pub const MAIN_OBSERVED: &str = "mdkg.main.observed";
    pub const NODE_STATUS_CHANGED: &str = "mdkg.node.status_changed";
    pub const ENTRY_OPENED: &str = "mdkg.entry.opened";
    pub const ENTRY_CHANGED: &str = "mdkg.entry.changed";
    pub const LEDGER_SETTLED: &str = "mdkg.ledger.settled";
    pub const RECORD_APPENDED: &str = "mdkg.record.appended";

    pub const MESSAGE_PREFIX: &str = "mdkg.message.";
    pub const MESSAGE_SENT: &str = "mdkg.message.sent";
    pub const MESSAGE_ACKED: &str = "mdkg.message.acked";
    pub const MESSAGE_PURGED: &str = "mdkg.message.purged";
    pub const CHANNEL_CREATED: &str = "mdkg.channel.created";
    pub const CHANNEL_JOINED: &str = "mdkg.channel.joined";
    pub const CHANNEL_LEFT: &str = "mdkg.channel.left";

    pub const SESSION_BOOT: &str = "mdkg.session.boot";
    pub const SESSION_PLANNED: &str = "mdkg.session.planned";
    pub const SESSION_STARTING: &str = "mdkg.session.starting";
    pub const SESSION_RUNNING: &str = "mdkg.session.running";
    pub const SESSION_WAITING: &str = "mdkg.session.waiting";
    pub const SESSION_DONE: &str = "mdkg.session.done";
    pub const SESSION_CLOSED: &str = "mdkg.session.closed";
    pub const SESSION_INTERRUPTED: &str = "mdkg.session.interrupted";
    pub const SESSION_HELD: &str = "mdkg.session.held";
    pub const SESSION_PARKED: &str = "mdkg.session.parked";

    pub const QUEUE_OPEN: &str = "mdkg.queue.open";
    pub const QUEUE_CLAIMED: &str = "mdkg.queue.claimed";
    pub const QUEUE_DONE: &str = "mdkg.queue.done";
    pub const QUEUE_CANCELLED: &str = "mdkg.queue.cancelled";

    pub const SUPERVISOR_PREFIX: &str = "mdkg.supervisor.";
    pub const SUPERVISOR_STARTED: &str = "mdkg.supervisor.started";
    pub const SUPERVISOR_IDLE: &str = "mdkg.supervisor.idle";
    pub const SUPERVISOR_TURN_STARTED: &str = "mdkg.supervisor.turn_started";
    pub const SUPERVISOR_TURN_ENDED: &str = "mdkg.supervisor.turn_ended";
    pub const SUPERVISOR_REFUSED: &str = "mdkg.supervisor.refused";
    pub const SUPERVISOR_FAULTED: &str = "mdkg.supervisor.faulted";
    pub const SUPERVISOR_DRAINING: &str = "mdkg.supervisor.draining";
    pub const SUPERVISOR_EXITED: &str = "mdkg.supervisor.exited";
    pub const SUPERVISOR_STOPPED: &str = "mdkg.supervisor.stopped";
    pub const SUPERVISOR_VANISHED: &str = "mdkg.supervisor.vanished";
    pub const SUPERVISOR_RETRY_SCHEDULED: &str = "mdkg.supervisor.retry_scheduled";
    pub const SUPERVISOR_NEEDS_PERSON: &str = "mdkg.supervisor.needs_person";
    pub const SUPERVISOR_SYNC_WAITED: &str = "mdkg.supervisor.sync_waited";
    pub const SUPERVISOR_SYNC_FAILED: &str = "mdkg.supervisor.sync_failed";

    pub const STREAM_HEARTBEAT: &str = "mdkg.stream.heartbeat";
    pub const STREAM_ERROR: &str = "mdkg.stream.error";
    pub const MACHINE_ENROLL_REQUESTED: &str = "mdkg.machine.enroll_requested";

    // Also named in the open event envelope schema.
    pub const TURN_STARTED: &str = "mdkg.turn.started";
    pub const TURN_ENDED: &str = "mdkg.turn.ended";
    pub const AGENT_DEFINED: &str = "mdkg.agent.defined";
    pub const MACHINE_ENROLLED: &str = "mdkg.machine.enrolled";
}
