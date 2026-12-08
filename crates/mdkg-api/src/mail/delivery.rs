//! The delivery record every interface returns.

use mdkg_coord_sqlite::mail::Delivery;
use mdkg_format::time::rfc3339;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A delivery's state (schema only).
#[derive(Debug, Clone, Copy, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Delivered,
    Acked,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryRecord {
    pub mailbox: String,
    #[schemars(with = "DeliveryState")]
    pub state: String,
    /// Who acked. `human:*` isn't authenticated (`--as` is a name, not a
    /// login): never read it as an approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_by: Option<String>,
    /// For a human's ack, the folder name of the worktree the command ran
    /// against (`--root`). Not authenticated either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_via: Option<String>,
    /// RFC 3339 UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_at: Option<String>,
    /// This delivery's acknowledgement time in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acked_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
}

pub fn delivery_record(d: &Delivery) -> DeliveryRecord {
    DeliveryRecord {
        mailbox: d.mailbox.clone(),
        state: d.state.clone(),
        acked_by: d.acked_by.clone(),
        acked_via: d.acked_via.clone(),
        acked_at: d.acked_ms.map(rfc3339),
        acked_ms: d.acked_ms,
        outcome: d.outcome.clone(),
    }
}
