//! Lazy read-time overdue age for unacked `handoff`/`question` mail (`mail.unacked_alert_secs`).

use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::GraphRef as _;
use serde_json::Value;

use crate::Call;
use crate::mail::{InboxData, MessageRecord};

pub const DEFAULT_UNACKED_ALERT_SECS: u64 = 900;
pub const MAX_UNACKED_ALERT_SECS: u64 = 604_800;
const KEY: &str = "mail.unacked_alert_secs";
const CONFIG_PATH: &str = ".mdkg/config.json";
const INVALID_REASON: &str = "must be null, 0, or a whole number of seconds from 1 to 604800";

/// `null` or `0` disables overdue alerts; `1..=604_800` enables them.
pub fn parse_unacked_alert_secs(value: &Value) -> Result<Option<u64>, &'static str> {
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => match n.as_u64() {
            Some(0) => Ok(None),
            Some(secs) if secs <= MAX_UNACKED_ALERT_SECS => Ok(Some(secs)),
            _ => Err(INVALID_REASON),
        },
        _ => Err(INVALID_REASON),
    }
}

/// Validates committed `mail.*` changes in `config set` without echoing input.
pub(crate) fn check_mail_config(parts: &[String], after: &Value) -> Result<(), GraphError> {
    let invalid = |msg: String| GraphError::failure(Code::ConfigInvalid, msg).at(CONFIG_PATH, None);
    if parts.first().map(String::as_str) != Some("mail") {
        return Ok(());
    }
    let Some(mail) = after.pointer("/mail") else {
        return Ok(());
    };
    let Some(map) = mail.as_object() else {
        return Err(invalid("mail must be a JSON object".into()));
    };
    if let Some(value) = map.get("unacked_alert_secs")
        && let Err(why) = parse_unacked_alert_secs(value)
    {
        return Err(invalid(format!("{KEY}: {why}")));
    }
    Ok(())
}

fn fallback(msg: String) -> (Option<u64>, Option<Diagnostic>) {
    (
        Some(DEFAULT_UNACKED_ALERT_SECS),
        Some(Diagnostic::warning(Code::ConfigInvalid, msg)),
    )
}

/// Resolves `mail.unacked_alert_secs` across settings layers with sanitized fallback.
pub(crate) fn resolve_threshold(call: &Call) -> (Option<u64>, Option<Diagnostic>) {
    let Ok(layered) = crate::config::layered(call.root(), call.env(), crate::config::ref_mode_root)
    else {
        return fallback(format!(
            "could not load {KEY}; using default {DEFAULT_UNACKED_ALERT_SECS}s"
        ));
    };
    threshold_from_effective(&layered.effective.values)
}

fn threshold_from_effective(effective: &Value) -> (Option<u64>, Option<Diagnostic>) {
    let invalid = |why: &str| {
        fallback(format!(
            "invalid {KEY} ({why}); using default {DEFAULT_UNACKED_ALERT_SECS}s"
        ))
    };
    let Some(mail) = effective.get("mail") else {
        return (Some(DEFAULT_UNACKED_ALERT_SECS), None);
    };
    let Some(map) = mail.as_object() else {
        return invalid("mail must be a JSON object");
    };
    match map.get("unacked_alert_secs") {
        None => (Some(DEFAULT_UNACKED_ALERT_SECS), None),
        Some(value) => parse_unacked_alert_secs(value).map_or_else(invalid, |t| (t, None)),
    }
}

fn is_unacked_urgent(m: &MessageRecord, mailboxes: &[String]) -> bool {
    matches!(m.kind.as_str(), "handoff" | "question")
        && m.deliveries
            .iter()
            .any(|d| d.state == "delivered" && mailboxes.iter().any(|mb| mb == &d.mailbox))
}

/// Annotates overdue unacked `handoff`/`question` messages lazily on read.
pub(crate) fn annotate_lazy<F>(data: &mut InboxData, now_ms: u64, resolve: F) -> Option<Diagnostic>
where
    F: FnOnce() -> (Option<u64>, Option<Diagnostic>),
{
    if !data
        .messages
        .iter()
        .any(|m| is_unacked_urgent(m, &data.mailboxes))
    {
        return None;
    }
    let (threshold, warning) = resolve();
    if let Some(limit) = threshold {
        for message in &mut data.messages {
            if is_unacked_urgent(message, &data.mailboxes) {
                let age_secs = now_ms.saturating_sub(message.sent_at_ms) / 1000;
                if age_secs > limit {
                    message.overdue_age_secs = Some(age_secs);
                }
            }
        }
    }
    warning
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::DeliveryRecord;
    use serde_json::json;

    fn msg(kind: &str, sent_at_ms: u64, mailbox: &str, state: &str) -> MessageRecord {
        MessageRecord {
            uri: None,
            message_id: "m1".into(),
            seq: 1,
            context_id: "m1".into(),
            kind: kind.into(),
            sender: "a".into(),
            via: None,
            room: None,
            channel: None,
            to: vec![mailbox.into()],
            reference_ids: Vec::new(),
            parts: None,
            body: "present".into(),
            text: None,
            digest: "sha256:aa".into(),
            size: 2,
            retention: "durable".into(),
            sent_at: "2026-12-06T00:00:00Z".into(),
            sent_at_ms,
            deliveries: vec![DeliveryRecord {
                mailbox: mailbox.into(),
                state: state.into(),
                acked_by: None,
                acked_via: None,
                acked_at: None,
                acked_ms: None,
                outcome: None,
            }],
            decision: None,
            nodes: Vec::new(),
            supersedes: Vec::new(),
            relayed: None,
            overdue_age_secs: None,
        }
    }

    #[test]
    fn parse_accepts_null_zero_and_valid_range_and_rejects_others() {
        assert_eq!(parse_unacked_alert_secs(&json!(null)), Ok(None));
        assert_eq!(parse_unacked_alert_secs(&json!(0)), Ok(None));
        assert_eq!(parse_unacked_alert_secs(&json!(1)), Ok(Some(1)));
        assert_eq!(parse_unacked_alert_secs(&json!(900)), Ok(Some(900)));
        assert_eq!(
            parse_unacked_alert_secs(&json!(MAX_UNACKED_ALERT_SECS)),
            Ok(Some(MAX_UNACKED_ALERT_SECS))
        );
        for bad in [
            json!(-1),
            json!(MAX_UNACKED_ALERT_SECS + 1),
            json!(1.5),
            json!("900"),
            json!(true),
            json!([]),
            json!({}),
        ] {
            assert!(parse_unacked_alert_secs(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn lazy_gate_requires_one_single_unacked_urgent_record() {
        // Page has an acked handoff AND an unacked note, but NO single
        // record that is both urgent and unacked: must skip resolver!
        let mut data = InboxData {
            mailboxes: vec!["b".into()],
            messages: vec![
                msg("handoff", 0, "b", "acked"),
                msg("note", 0, "b", "delivered"),
            ],
            ..InboxData::default()
        };
        let mut called = false;
        let warn = annotate_lazy(&mut data, 1_000_000, || {
            called = true;
            (Some(60), None)
        });
        assert!(!called, "resolver must not be called");
        assert!(warn.is_none());
        assert!(data.messages.iter().all(|m| m.overdue_age_secs.is_none()));
    }

    #[test]
    fn strict_gt_boundary_and_clock_skew_are_safe() {
        let mut data = InboxData {
            mailboxes: vec!["b".into()],
            messages: vec![
                msg("handoff", 10_000, "b", "delivered"), // age 60s == 60 -> NOT overdue
                msg("question", 9_000, "b", "delivered"), // age 61s > 60 -> overdue 61
                msg("handoff", 90_000, "b", "delivered"), // clock skew (sent > now) -> 0
                msg("note", 0, "b", "delivered"),         // non-urgent -> None
                msg("question", 0, "other", "delivered"), // other mailbox -> None
            ],
            ..InboxData::default()
        };
        let warn = annotate_lazy(&mut data, 70_000, || (Some(60), None));
        assert!(warn.is_none());
        assert_eq!(data.messages[0].overdue_age_secs, None);
        assert_eq!(data.messages[1].overdue_age_secs, Some(61));
        assert_eq!(data.messages[2].overdue_age_secs, None);
        assert_eq!(data.messages[3].overdue_age_secs, None);
        assert_eq!(data.messages[4].overdue_age_secs, None);
    }

    #[test]
    fn non_object_mail_section_emits_sanitized_warning_and_falls_back() {
        for bad in [json!({"mail": false}), json!({"mail": "SECRET_NON_OBJ"})] {
            let (threshold, warn) = threshold_from_effective(&bad);
            assert_eq!(threshold, Some(DEFAULT_UNACKED_ALERT_SECS));
            let warn = warn.expect("warning expected");
            assert_eq!(warn.code, Code::ConfigInvalid);
            assert_eq!(warn.severity, mdkg_format::Severity::Warning);
            assert!(!warn.message.contains("SECRET_NON_OBJ"), "{warn:?}");
        }
        assert_eq!(
            threshold_from_effective(&json!({})),
            (Some(DEFAULT_UNACKED_ALERT_SECS), None)
        );
        assert_eq!(
            threshold_from_effective(&json!({"mail": {}})),
            (Some(DEFAULT_UNACKED_ALERT_SECS), None)
        );
    }
}
