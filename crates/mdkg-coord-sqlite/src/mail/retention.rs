//! Retention: how long a message's body stays, fixed at send.

use super::DAY_MS;

/// How long a message's body stays, fixed at send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retention {
    /// Deleted once every delivery is acked, or, with a `human:*`
    /// recipient, once every other delivery is acked and the human hold is
    /// over.
    PurgeOnAck,
    /// Deleted this many days after sending, acked or not.
    Ttl(u32),
    /// Kept.
    Durable,
}

impl Retention {
    /// `purge_on_ack`, `ttl:<days>` (1 or more) or `durable`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "purge_on_ack" => Some(Self::PurgeOnAck),
            "durable" => Some(Self::Durable),
            _ => s
                .strip_prefix("ttl:")
                .and_then(|d| d.parse().ok())
                .filter(|d| *d > 0)
                .map(Self::Ttl),
        }
    }

    pub(super) fn purge_after(self, sent_ms: u64) -> Option<u64> {
        match self {
            Self::Ttl(days) => Some(sent_ms.saturating_add(u64::from(days) * DAY_MS)),
            _ => None,
        }
    }
}

impl std::fmt::Display for Retention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PurgeOnAck => f.write_str("purge_on_ack"),
            Self::Ttl(d) => write!(f, "ttl:{d}"),
            Self::Durable => f.write_str("durable"),
        }
    }
}

impl std::fmt::Display for super::MailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IdReused(id) => write!(f, "message id {id} is taken by a different message"),
            Self::UnknownRoom(r) => write!(f, "no channel {r}"),
            Self::UnknownMessage(id) => write!(f, "no message {id}"),
            Self::UnknownContext(c) => write!(f, "no message or context {c}"),
            Self::RoomExists(r) => write!(f, "channel {r} already exists"),
            Self::NotMember { room, actor } => {
                write!(f, "{actor} isn't a member of channel {room}")
            }
            Self::Absent { room, mailbox } => {
                write!(f, "{mailbox} isn't a member of channel {room}")
            }
            Self::HumanMember(m) => write!(f, "only {m} can remove {m} from a channel"),
            Self::MailboxNotHeld { .. } => write!(f, "you don't hold that mailbox"),
            Self::NotHolder(id) => write!(f, "none of your mailboxes received {id}"),
            Self::NotShown(id) => write!(f, "{id} hasn't been shown to you yet"),
            Self::Cancelled => write!(f, "the call was cancelled, so nothing was written"),
            Self::Fenced => write!(
                f,
                "the attempt's watch holder was displaced, so nothing was written"
            ),
            Self::NoRecipients => write!(f, "the message has no recipients"),
            Self::FlagShapedRecipient => {
                write!(f, "a recipient or channel member begins with `-`")
            }
            Self::NotInConversation => write!(f, "that conversation isn't one you're part of"),
            Self::ReservedId => write!(f, "fault.* message ids are reserved to mdkg"),
            Self::Integrity(id) => {
                write!(f, "message {id} is under a fault's id but isn't that fault")
            }
            Self::Store(e) => write!(f, "{e}"),
            Self::Ledger(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for super::MailError {}

impl From<rusqlite::Error> for super::MailError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Store(crate::store::StoreError::Sqlite(e))
    }
}

impl From<serde_json::Error> for super::MailError {
    fn from(e: serde_json::Error) -> Self {
        Self::Store(crate::store::StoreError::Json(e))
    }
}

impl From<crate::store::StoreError> for super::MailError {
    fn from(e: crate::store::StoreError) -> Self {
        Self::Store(e)
    }
}
