//! Admission for abandonment, shared by the typed and wire operations.

use super::*;
use mdkg_coord_sqlite::session::Abandonment;

pub(super) fn admit(call: &Call, spec: &TransitionSpec) -> Result<(), GraphError> {
    let person = call.actor().is_some_and(crate::actor::is_person);
    let abandonment = spec.to == Some(State::Done) && spec.reason.as_deref() == Some("abandoned");
    let refused = || {
        GraphError::usage(
            Code::ApiActorNotAllowed,
            "abandonment requires a named person outside a turn or the current coordinator acting as itself",
        )
    };
    if !abandonment {
        return if person { Err(refused()) } else { Ok(()) };
    }
    // An unidentified peer leaves the server's process for the ancestry check.
    if call.inputs.caller_unidentified
        || !call.actor_named()
        || call.actor().is_none()
        || (!person && call.actor_override())
    {
        return Err(refused());
    }
    crate::mail::actor::outside_turns(call, actor(call)).map_err(|_| refused())
}

/// Evidence and effects of a committed abandonment, identical on replay.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AbandonmentData {
    pub session: String,
    pub from: String,
    pub turn: u64,
    pub incarnation: u64,
    pub actor: String,
    pub cause: String,
    pub attestation: String,
    pub pid: Option<u32>,
    pub pid_start: Option<String>,
    pub boot_id: Option<String>,
    pub harness_session_reason: Option<String>,
    pub recorded_ms: u64,
    pub log_seq: u64,
    pub released: Vec<String>,
    pub cancelled: Vec<String>,
    pub reopened: Vec<String>,
}

impl From<Abandonment> for AbandonmentData {
    fn from(a: Abandonment) -> Self {
        Self {
            session: a.session_id,
            from: a.from.as_str().into(),
            turn: a.turn,
            incarnation: a.incarnation,
            actor: a.actor,
            cause: a.cause,
            attestation: a.attestation,
            pid: a.pid,
            pid_start: a.pid_start,
            boot_id: a.boot_id,
            harness_session_reason: a.harness_session_reason,
            recorded_ms: a.recorded_ms,
            log_seq: a.log_seq,
            released: a.released,
            cancelled: a.cancelled,
            reopened: a.reopened,
        }
    }
}
