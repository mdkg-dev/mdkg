//! Routing subjects for ledger and mail records.
use super::{path, read_mail};
use crate::{StoreError, mail, store};
use rusqlite::Connection;
use serde_json::{Map, Value};

/// The agents a ledger record about a review round is for: the round's
/// reviewers and the sender of the `review_request` that opened it, each
/// as an `agents/<name>` subject, in that order with no repeats. None for
/// any other entry, or a record with no snapshot. The request's header is
/// kept for good (only bodies are purged), so this reads the same at any
/// replay; a request that isn't found adds no requester.
pub(super) fn review_agents(
    conn: &Connection,
    body: &Map<String, Value>,
) -> Result<Vec<String>, StoreError> {
    let Some(snapshot) = body.get("snapshot").filter(|s| s["kind"] == "review") else {
        return Ok(Vec::new());
    };
    let mut names: Vec<String> = snapshot["reviewers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if let Some(request) = snapshot["request"].as_str() {
        store::check_mail_schema(conn)?;
        if let Some(message) = read_mail(mail::message_by_id(conn, request))? {
            names.push(message.sender);
        }
    }
    let mut subjects: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let agent = path("agents", &name);
        if !subjects.contains(&agent) {
            subjects.push(agent);
        }
    }
    Ok(subjects)
}

pub(super) fn message_subjects(message: &mail::Message) -> Vec<String> {
    let mut subjects = vec![
        path("messages", &message.message_id),
        path("contexts", &message.context_id),
    ];
    subjects.extend(
        message
            .deliveries
            .iter()
            .map(|d| path("mailboxes", &d.mailbox)),
    );
    if let Some(channel) = &message.room {
        subjects.push(path("channels", channel));
    }
    subjects
}
