//! Mail reads by role: which reads name the role holder's mailbox, and
//! the metadata view a role reader's listing returns. The turn check
//! before a role read stays with the interface that knows its caller.

use mdkg_coord_sqlite::mail::{ROLE_MAILBOX, ROLE_MAILBOX_ROLE};

use super::MessageRecord;

/// The role whose holder reads by role.
pub const ROLE: &str = ROLE_MAILBOX_ROLE;

/// Whether `actor` names `mailbox` as the role holder's mailbox, rather
/// than as its own: such a read or ack needs the role holder's turn check.
pub fn reads_role_mailbox(actor: &str, mailbox: Option<&str>) -> bool {
    mailbox == Some(ROLE_MAILBOX) && actor != ROLE_MAILBOX
}

/// What a role reader's `msg list` returns of a message by default: who,
/// to whom, what kind, which conversation, when, and each delivery's
/// state. The body, its digest and size, a decision's provenance (which
/// carries the body's digest too), a relayed message's origin and each
/// ack's outcome text are left out (an outcome reads `present`), so a
/// short body can't be confirmed by guessing its digest. The kind still
/// says it is a decision.
pub fn metadata_view(mut record: MessageRecord) -> MessageRecord {
    record.parts = None;
    record.text = None;
    record.decision = None;
    if record.body == "present" {
        record.body = "withheld".into();
    }
    record.digest = String::new();
    record.size = 0;
    record.relayed = None;
    for d in &mut record.deliveries {
        if d.outcome.is_some() {
            d.outcome = Some("present".into());
        }
    }
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_another_actor_naming_the_orchestrator_mailbox_reads_by_role() {
        assert!(reads_role_mailbox("host", Some("orchestrator")));
        assert!(!reads_role_mailbox("orchestrator", Some("orchestrator")));
        assert!(!reads_role_mailbox("host", Some("lane-a")));
        assert!(!reads_role_mailbox("host", None));
    }

    /// Review 1: a decision's provenance carries the body's digest, so the
    /// metadata view leaves it out with the body.
    #[test]
    fn the_metadata_view_leaves_out_every_digest_of_the_body() {
        let record = MessageRecord {
            uri: None,
            message_id: "d1".into(),
            seq: 1,
            context_id: "d1".into(),
            kind: "decision".into(),
            sender: "human:someone".into(),
            via: None,
            room: None,
            channel: None,
            to: vec!["lane".into()],
            reference_ids: Vec::new(),
            parts: Some(serde_json::json!([{"kind": "text", "text": "yes"}])),
            body: "present".into(),
            text: None,
            digest: "sha256:aa".into(),
            size: 30,
            retention: "durable".into(),
            sent_at: "2026-11-12T00:00:00Z".into(),
            sent_at_ms: 0,
            deliveries: Vec::new(),
            decision: Some(serde_json::json!({"bodyDigest": "sha256:aa"})),
            nodes: Vec::new(),
            supersedes: Vec::new(),
            relayed: None,
            overdue_age_secs: None,
        };
        let view = serde_json::to_value(metadata_view(record)).expect("json");
        assert_eq!(view["kind"], "decision");
        assert_eq!(view["body"], "withheld");
        assert!(!view.to_string().contains("sha256:aa"), "{view}");
    }
}
