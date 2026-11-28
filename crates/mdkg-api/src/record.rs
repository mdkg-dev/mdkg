//! Node recording: the engine that writes graph nodes under their leases
//! and records the changesets that hold them, one implementation for every
//! interface.
//!
//! - [`anchor`]: the record chain's anchor, written or published.
//! - [`batch`]: a declarative batch of creates and edits, checked whole
//!   before anything is written, recorded as one commit.
//! - [`copy`]: a node body edited through a writable copy (`node edit`,
//!   `node save`).
//! - [`create`]: a new node's file, placed or published.
//! - [`done`]: a work item finished and recorded, its gate judged.
//! - [`edits`]: edits under their leases, the commit and the changesets.
//! - [`format`]: node files rewritten in canonical form.
//! - [`new`]: the `new` operation, its request and its reply.
//! - [`publish`]: graph-ref mode's write session (prepare, record,
//!   publish) and the replay of a crashed writer's intents.
//! - [`retype`]: a node's type changed, in its id and every ref to it.

pub mod anchor;
pub mod batch;
pub mod copy;
pub mod create;
pub mod done;
pub mod edits;
pub mod format;
pub mod new;
pub mod publish;
pub mod retype;
