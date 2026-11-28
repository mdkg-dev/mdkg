//! A pure look at one actor's waking mail, held across a wait.
//!
//! A waiter (a supervisor between its agent's turns, or `msg wait`) looks
//! here after each doorbell ring ([`crate::wake`]) instead of starting a
//! process per look. A look opens the store read-only on first use and
//! keeps the connection; it never creates, upgrades, recovers, purges,
//! marks or checkpoints the store, and runs no git. Each look is one short
//! read transaction, ended before the caller blocks again, so no snapshot
//! is held across a wait and a writer's checkpoint is never pinned.
//!
//! The look never reads a store at a version other than this build's: an
//! older one this build would upgrade, a hot journal, and a version this
//! build doesn't read (a newer build's) are errors for the caller to send
//! elsewhere ([`LookError`]). Both labels are checked again inside every
//! read transaction, so a store a newer build upgraded during a long wait
//! is never read with this build's queries.

use std::path::{Path, PathBuf};

use crate::mail::{Inbox, InboxQuery, MailError};
use crate::store::{Store, StoreError};

/// What one look selects: exactly what `msg wait` passes
/// [`Store::peek_inbox_for_actor`], so every selector it accepts reaches
/// the look.
#[derive(Debug, Clone, Copy)]
pub struct LookQuery<'a> {
    /// The reader, resolved once by the caller.
    pub actor: &'a str,
    /// `--mailbox`, or `None`: the actor's own mailbox and the roles it
    /// holds when the look runs.
    pub mailbox: Option<&'a str>,
    /// `--from`, or empty.
    pub senders: &'a [String],
    /// The rest of the selection (`--channel`, `--kind`, `--channel-kind`,
    /// `--after`, the limit), built for this look with its clock.
    pub query: &'a InboxQuery,
}

/// What a look saw.
#[derive(Debug, Clone, PartialEq)]
pub enum Seen {
    /// Unacked mail after the cursor: wake.
    Mail(Inbox),
    /// Looked, and found nothing (or no store yet).
    Nothing,
    /// No other connection committed since the last look: nothing new can
    /// be visible, so nothing was read.
    Unchanged,
    /// The store file was replaced, removed or restored in place: what a
    /// cursor counts may be another store's. The next look opens it again.
    Reset,
}

/// Why a look read nothing.
#[derive(Debug)]
pub enum LookError {
    /// The store is older, and opening it would upgrade it from `from` to
    /// `to`: a writer has to.
    Upgrade { from: String, to: String },
    /// A hot journal: only a writer's open recovers it
    /// ([`StoreError::ReadRecoveryRequired`]).
    Recovery(StoreError),
    /// The store holds versions this build doesn't read (in practice a
    /// newer build's), at the open or inside a look's transaction
    /// ([`StoreError::Schema`]).
    Newer(StoreError),
    /// Busy past the read's lock wait, I/O, a damaged store.
    Store(StoreError),
    /// The selection was refused, e.g. a `--mailbox` the actor doesn't
    /// hold.
    Mail(MailError),
}

impl std::fmt::Display for LookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Upgrade { from, to } => write!(
                f,
                "the coordinator store needs an upgrade from {from} to {to}, which a look doesn't make"
            ),
            Self::Recovery(e) | Self::Newer(e) | Self::Store(e) => write!(f, "{e}"),
            Self::Mail(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LookError {}

impl From<StoreError> for LookError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::ReadUpgradeRequired { from, to } => Self::Upgrade { from, to },
            StoreError::ReadRecoveryRequired(_) => Self::Recovery(e),
            StoreError::Schema(_) => Self::Newer(e),
            other => Self::Store(other),
        }
    }
}

impl LookError {
    /// The error as the store or the mail read raised it, for a caller that
    /// reports those (`msg wait`).
    pub fn into_parts(self) -> Result<StoreError, MailError> {
        match self {
            Self::Upgrade { from, to } => Ok(StoreError::ReadUpgradeRequired { from, to }),
            Self::Recovery(e) | Self::Newer(e) | Self::Store(e) => Ok(e),
            Self::Mail(e) => Err(e),
        }
    }
}

impl From<MailError> for LookError {
    fn from(e: MailError) -> Self {
        match e {
            MailError::Store(s) => s.into(),
            other => Self::Mail(other),
        }
    }
}

/// One waiter's look at a store, holding a read-only connection across
/// looks. One thread owns it, as a [`Store`] isn't shared.
#[derive(Debug)]
pub struct Look {
    path: PathBuf,
    open: Option<Opened>,
}

#[derive(Debug)]
struct Opened {
    store: Store,
    /// The restore generation at open: another means another history.
    generation: u64,
    /// The last look's `PRAGMA data_version`.
    seen: Option<i64>,
}

impl Look {
    /// A look at the store at `path`. Opens nothing until the first look.
    pub fn new(path: &Path) -> Self {
        Self {
            path: path.to_path_buf(),
            open: None,
        }
    }

    /// The store this looks at.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Looks once, reading with the clock `now_ms`, as `msg wait` passes
    /// its own.
    pub fn look(&mut self, q: &LookQuery<'_>, now_ms: u64) -> Result<Seen, LookError> {
        let open = match &mut self.open {
            Some(open) => open,
            None => match Store::open_read_only(&self.path)? {
                // No store yet: no mail. Its creation rings.
                None => return Ok(Seen::Nothing),
                Some(store) => {
                    let generation = store.restore_generation()?;
                    self.open.insert(Opened {
                        store,
                        generation,
                        seen: None,
                    })
                }
            },
        };
        if !open.store.is_current_file()? {
            self.open = None;
            return Ok(Seen::Reset);
        }
        // While it holds, no other connection has committed, so nothing
        // new can be visible (nothing becomes visible by time alone).
        let version = open.store.data_version()?;
        if open.seen == Some(version) {
            return Ok(Seen::Unchanged);
        }
        if open.store.restore_generation()? != open.generation {
            self.open = None;
            return Ok(Seen::Reset);
        }
        // The peek's own transaction checks both version labels inside its
        // snapshot (a newer store is `Schema`, so `Newer`), and resolves
        // the actor's roles and a selected mailbox there too.
        let (inbox, _) =
            open.store
                .peek_inbox_for_actor(q.query, q.senders, q.actor, q.mailbox, || now_ms)?;
        open.seen = Some(version);
        Ok(if inbox.messages.is_empty() {
            Seen::Nothing
        } else {
            Seen::Mail(inbox)
        })
    }

    /// Forgets the connection: the next look opens the store again.
    pub fn close(&mut self) {
        self.open = None;
    }
}
