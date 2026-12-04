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
