//! Mail's commands whose operations run in the kernel's library: each
//! binds its typed request from the parsed command, runs it through the
//! registry's dispatcher as MCP and `serve` do, and prints its data as the
//! CLI always has. Only the binding and the printing are the CLI's.

use mdkg_api::OpSpec;
use mdkg_api::mail::InboxData;
use mdkg_api::mail::acking::AckRequest;
use mdkg_api::mail::reads::{
    self, AnsweredRequest, ChannelListRequest, DecisionsRequest, DigestRequest, HealthRequest,
    InboxRequest, ListRequest, PendingRequest, ThreadRequest, WaitRequest,
};
use mdkg_api::mail::sending::SendRequest;

use super::{
    AckArgs, AckData, ForwardArgs, ImportArgs, MsgCommand, RoomArgs, RoomCommand, SendArgs,
    ThreadData, compatibility, health, print_inbox, print_message, print_sent,
};
use crate::dispatch::{Global, On, body_of, call_with, typed, typed_call};
use crate::output::{self, Report};
use serde_json::{Value, json};

/// A mail command whose operation has moved: a `msg` one, or a channel
/// one, under its older `room` name when `legacy`.
#[derive(Debug)]
pub(crate) enum Moved {
    Msg(Box<MsgCommand>),
    Channel(RoomCommand, bool),
}

/// Where each call of a command runs: the CLI's own framing.
fn on<'a>(global: &Global<'a>) -> On<'a> {
    crate::dispatch::cli_on(global.clone())
}

/// Whether the CLI named the actor and overrode the caller's, for the
/// call ([`crate::dispatch::call_with`]).
fn named(global: &Global<'_>) -> Option<(bool, bool)> {
    Some((global.actor_named, global.actor_override))
}

/// `req`, a request the command bound itself, run by the handler the
/// registry gives `op`, as every interface runs it.
fn run(op: &'static OpSpec, req: &impl serde::Serialize, global: &Global<'_>) -> Report<Value> {
    match body_of(req) {
        Ok(body) => call_with(op, body, on(global), named(global)),
        Err(e) => Report::failed(e),
    }
}

/// Runs a moved mail command and prints its report.
pub(crate) fn run_moved(op: &'static OpSpec, cmd: Moved, global: Global<'_>) -> u8 {
    let json = global.json;
    match cmd {
        Moved::Msg(mut cmd) => {
            let legacy = cmd.prepare();
            msg(op, &cmd, legacy, &global, json)
        }
        Moved::Channel(cmd, legacy) => channel(op, &cmd, legacy, &global, json),
    }
}

fn msg(op: &'static OpSpec, cmd: &MsgCommand, legacy: bool, global: &Global<'_>, json: bool) -> u8 {
    let name = cmd.name();
    match cmd {
        MsgCommand::Send(a) => {
            // Typed: its file paths have no JSON form. A routed checkout
            // (REACH1) reads its files here and sends their contents as
            // JSON, keeping a lost answer's `outcome: unknown`.
            let r = match (send_request(a), crate::remote::route_for(op)) {
                (req, Some(route)) => match req.inlined_for(Some(&route.graph_id)) {
                    Ok(req) => run(op, &req, global),
                    Err(e) => Report::failed(e),
                },
                (req, None) => as_json(typed_call::<_, mdkg_api::mail::SendData>(
                    op,
                    req,
                    global.clone(),
                )),
            };
            output::emit(name, json, compatibility(r, legacy), print_sent)
        }
        MsgCommand::Forward(a) => {
            let r = call_with(op, forward_request(a), on(global), named(global));
            output::emit(name, json, compatibility(r, legacy), print_forwarded)
        }
        MsgCommand::Import(a) => {
            let r = match import_request(a) {
                Ok(req) => call_with(op, req, on(global), named(global)),
                Err(e) => Report::failed(e),
            };
            output::emit(name, json, compatibility(r, legacy), print_sent)
        }
        MsgCommand::RelayIn(a) => {
            let r = match relay_in_request(a) {
                Ok(req) => call_with(op, req, on(global), named(global)),
                Err(e) => Report::failed(e),
            };
            output::emit(name, json, r, print_sent)
        }
        MsgCommand::Ack(a) => {
            let r = typed::<AckData>(op, run(op, &ack_request(a), global));
            output::emit(name, json, compatibility(r, legacy), print_acked)
        }
        MsgCommand::Inbox(a) => {
            let f = &a.filters;
            let marks = !reads::marks_nothing(a.no_mark) && a.mark_shown.is_empty();
            let req = InboxRequest {
                mailbox: f.mailbox.clone(),
                channel: f.room.clone(),
                room: None,
                kind: f.kind.clone(),
                channel_kind: f.room_kind.clone(),
                room_kind: Vec::new(),
                from: f.from.clone(),
                after: a.after,
                limit: f.limit,
                all: a.all,
                no_mark: a.no_mark,
                mark_shown: a.mark_shown.clone(),
                // Marked below once the listing is out, unless the caller
                // marks it itself.
                defer_mark: a.defer_mark || marks,
                lease_requests: a.lease_requests,
                no_reminders: a.no_reminders,
            };
            let r = typed::<InboxData>(op, run(op, &req, global));
            let listed = listed(r.data.iter().flat_map(|d| &d.messages));
            let mailbox = req.mailbox.clone();
            let code = output::emit(name, json, compatibility(r, legacy), print_inbox);
            if marks && !a.defer_mark {
                return mark(op, global, mailbox, listed).unwrap_or(code);
            }
            code
        }
        MsgCommand::Wait(a) => {
            let f = &a.filters;
            let marks = !reads::marks_nothing(a.no_mark) && !a.defer_mark;
            let req = WaitRequest {
                mailbox: f.mailbox.clone(),
                channel: f.room.clone(),
                room: None,
                kind: f.kind.clone(),
                channel_kind: f.room_kind.clone(),
                room_kind: Vec::new(),
                from: f.from.clone(),
                after: a.after,
                limit: f.limit,
                timeout: Some(a.timeout),
                watch: a.watch.clone(),
                done: a.done,
                thread: a.thread.clone(),
                reply_to: a.reply_to.clone(),
                signal: a.signal.clone(),
                no_mark: a.no_mark,
                // Marked below once the listing is out, unless the caller
                // marks it itself.
                defer_mark: a.defer_mark || marks,
            };
            // In ref mode the command was bound to the graph cache, whose
            // shared lock would otherwise last the whole wait and keep
            // every graph write waiting: the wait reads only the store.
            crate::coord::graph_git::unbind();
            let r = typed::<InboxData>(op, run(op, &req, global));
            let listed = listed(
                r.data
                    .iter()
                    .flat_map(|d| &d.messages)
                    .filter(|m| m.parts.is_some()),
            );
            let mailbox = req.mailbox.clone();
            let code = output::emit(name, json, compatibility(r, legacy), print_inbox);
            if marks {
                return mark(op, global, mailbox, listed).unwrap_or(code);
            }
            code
        }
        MsgCommand::Watch(a) => super::watch::run_moved(op, a, global.clone()),
        MsgCommand::Pending(a) => {
            let req = PendingRequest {
                after: Some(a.after),
                limit: Some(u64::from(a.limit)),
            };
            let r = typed::<mdkg_api::mail::PendingData>(op, run(op, &req, global));
            output::emit(name, json, r, |d| {
                if d.messages.is_empty() {
                    println!("no unanswered mail");
                }
                for pending in &d.messages {
                    println!("age {}s", pending.age_ms / 1000);
                    print_message(&pending.message);
                }
                let more = if d.more { " (more: pass --after)" } else { "" };
                println!("cursor {}{more}", d.cursor);
            })
        }
        MsgCommand::Answered(a) => {
            let r = match AnsweredRequest::from_texts(&a.ask, &a.kind) {
                Ok(req) => typed::<mdkg_api::mail::reads::AnsweredData>(op, run(op, &req, global)),
                Err(e) => Report::failed(e),
            };
            output::emit(name, json, r, |d| {
                for a in &d.answers {
                    let state = match (a.known, a.seq) {
                        (_, Some(seq)) => format!("answered #{seq}"),
                        (true, None) => "not answered".to_owned(),
                        (false, None) => "unknown request".to_owned(),
                    };
                    println!(
                        "{state}: {} by {} after #{}",
                        a.request, a.reviewer, a.after_seq
                    );
                }
            })
        }
        MsgCommand::Digest(a) => {
            let req = DigestRequest {
                mailbox: a.mailbox.clone(),
                budget: Some(a.budget),
            };
            let r = typed::<mdkg_api::mail::DigestData>(op, run(op, &req, global));
            output::emit(name, json, compatibility(r, legacy), |d| {
                print!("{}", d.view.text)
            })
        }
        MsgCommand::Thread(a) => {
            let marks = !reads::marks_nothing(a.no_mark) && !a.defer_mark;
            let req = ThreadRequest {
                target: a.target.clone(),
                channel: a.room.clone(),
                room: None,
                after: a.after,
                limit: a.limit,
                tail: a.tail,
                member: a.member,
                no_mark: a.no_mark,
                // Marked below for the reader's own mailboxes once the
                // listing is out.
                defer_mark: !a.no_mark,
            };
            let r = typed::<ThreadData>(op, run(op, &req, global));
            let listed = listed(r.data.iter().flat_map(|d| &d.messages));
            let code = output::emit(name, json, compatibility(r, legacy), print_thread);
            if marks {
                return mark(op, global, None, listed).unwrap_or(code);
            }
            code
        }
        MsgCommand::List(a) => {
            let req = ListRequest {
                kind: a.kind.clone(),
                channel: a.channel.clone(),
                to: a.to.clone(),
                from: a.from.clone(),
                mine: a.mine,
                state: a.state.clone(),
                after: a.after,
                before: a.before,
                limit: a.limit,
                body: a.body.clone(),
            };
            // Typed: its text's paging word follows the reader the kernel
            // resolves, which the JSON leaves out.
            let r = typed_call::<_, mdkg_api::mail::ListData>(op, req, global.clone());
            output::emit(name, json, compatibility(r, legacy), |d| {
                if d.messages.is_empty() {
                    println!("no mail matches");
                }
                for m in &d.messages {
                    print_message(m);
                }
                let more = match (d.more, d.newest_first) {
                    (false, _) => "",
                    (true, false) => " (more: pass --after)",
                    (true, true) => " (more: pass --before)",
                };
                println!("cursor {}{more}", d.cursor);
            })
        }
        MsgCommand::Health(a) => {
            let req = HealthRequest {
                agent: a.agent.clone(),
            };
            let r = typed::<mdkg_api::mail::health::HealthData>(op, run(op, &req, global));
            output::emit(name, json, r, health::print)
        }
        MsgCommand::Stats(a) => {
            let req = HealthRequest {
                agent: a.agent.clone(),
            };
            let r = typed::<mdkg_api::mail::health::StatsData>(op, run(op, &req, global));
            output::emit(name, json, r, health::print_stats)
        }
        MsgCommand::Decisions {
            after,
            limit,
            message,
            ..
        } => {
            let req = DecisionsRequest {
                after: Some(*after),
                limit: Some(u64::from(*limit)),
                message: message.clone(),
            };
            // Typed: an id given with a comma in it has no JSON form (a
            // request's id list splits at commas), and the CLI refuses it
            // as one bad id.
            let r = typed_call::<_, mdkg_api::mail::DecisionsData>(op, req, global.clone());
            output::emit(name, json, compatibility(r, legacy), |d| {
                println!(
                    "Send-time decision records only; human approval and launcher promotion are not verified here."
                );
                for row in &d.decisions {
                    println!("{}", serde_json::to_string(row).unwrap_or_default());
                }
            })
        }
    }
}

fn channel(
    op: &'static OpSpec,
    cmd: &RoomCommand,
    legacy: bool,
    global: &Global<'_>,
    json: bool,
) -> u8 {
    if legacy {
        super::deprecated("room", "channel");
    }
    let name = if legacy {
        cmd.name()
    } else {
        cmd.channel_name()
    };
    let r = match cmd {
        RoomCommand::List { mine, .. } => {
            let req = ChannelListRequest { mine: *mine };
            let r = run(op, &req, global);
            older_key(r, legacy, ("channels", "rooms"))
        }
        RoomCommand::Create(a) | RoomCommand::Join(a) | RoomCommand::Leave(a) => {
            older_key(membership(op, a, global), legacy, ("channel", "room"))
        }
    };
    output::emit(name, json, compatibility(r, legacy), super::print_channels)
}

/// `channel create|join|leave`: the request from its parsed command, run
/// by the handler the registry gives `op`, as every interface runs it. No
/// `--member` leaves `member` out: the actor alone.
fn membership(op: &'static OpSpec, a: &RoomArgs, global: &Global<'_>) -> Report<serde_json::Value> {
    let mut req = serde_json::json!({ "name": a.name });
    if !a.member.is_empty() {
        req["member"] = serde_json::json!(a.member);
    }
    call_with(op, req, on(global), named(global))
}

/// A channel command's data as JSON, under its older key (`keys.1`
/// instead of `keys.0`) for the older `room` command.
fn older_key<T: serde::Serialize>(r: Report<T>, legacy: bool, keys: (&str, &str)) -> Report<Value> {
    let mut r = as_json(r);
    if legacy
        && let Some(data) = r.data.as_mut().and_then(Value::as_object_mut)
        && let Some(value) = data.remove(keys.0)
    {
        data.insert(keys.1.to_owned(), value);
    }
    r
}

/// A typed report's data as JSON, as the CLI prints it.
fn as_json<T: serde::Serialize>(r: Report<T>) -> Report<Value> {
    Report {
        data: r.data.and_then(|d| serde_json::to_value(d).ok()),
        diagnostics: r.diagnostics,
        failure: r.failure,
    }
}

/// `msg send`'s request from its parsed command. The files
/// `--text-file` and `--data-file` name go as paths: the send reads them
/// where its checks reach them, after the destination's.
fn send_request(a: &SendArgs) -> SendRequest {
    SendRequest {
        channel: a.target.room.clone(),
        room: None,
        to: (!a.target.to.is_empty()).then(|| a.target.to.clone()),
        kind: a.kind.clone(),
        action: a.action.clone(),
        node_ref: a.node_ref.clone(),
        id: a.id.clone(),
        context: a.context.clone(),
        reply_to: a.reply_to.clone(),
        text: a.text.clone(),
        data: Vec::new(),
        text_files: a.text_file.clone(),
        data_files: a.data_file.clone(),
        url: a.url.clone(),
        node: a.node.clone(),
        range: a.range.clone(),
        verify: a.verify,
        withdraw_round: a.withdraw_round.clone(),
        source_request: a.source_request.clone(),
        withdraw_reason: a.withdraw_reason.clone(),
        pack_budget: a.pack_budget.map(|b| b as u64),
        supersedes: a.supersedes.clone(),
        slot: a.slot.clone(),
    }
}

/// `msg ack`'s request from its parsed command.
fn ack_request(a: &AckArgs) -> AckRequest {
    AckRequest {
        ids: a.ids.clone(),
        through: a.through.clone(),
        kind: a.kind.clone(),
        mailbox: a.mailbox.clone(),
        outcome: a.outcome.clone(),
        attempt: a.attempt.clone(),
        disposition: a.disposition.clone(),
    }
}

/// `msg forward`'s request from its parsed command: what serve takes.
fn forward_request(a: &ForwardArgs) -> Value {
    let mut req = json!({ "ids": a.ids, "text": a.text });
    let t = &a.target;
    if let Some(channel) = &t.room {
        req["channel"] = json!(channel);
    } else {
        req["to"] = json!(t.to);
    }
    for (key, value) in [
        ("kind", &a.kind),
        ("mailbox", &a.mailbox),
        ("outcome", &a.outcome),
    ] {
        if let Some(value) = value {
            req[key] = json!(value);
        }
    }
    req
}

/// `msg import`'s request from its parsed command, the launcher's hidden
/// `--node-id` and `--standalone` included. The file goes as its path:
/// the import reads it after its other checks.
fn import_request(a: &ImportArgs) -> Result<Value, mdkg_api::GraphError> {
    let mut req = json!({
        "kind": a.kind,
        "from": a.from,
        "reply_to": a.reply_to,
        "node": a.node,
        "node_id": a.node_ids,
        "standalone": a.standalone,
        "file": path_text(&a.file, "the import file")?,
    });
    let t = &a.target;
    if let Some(channel) = &t.room {
        req["channel"] = json!(channel);
    } else {
        req["to"] = json!(t.to);
    }
    if let Some(context) = &a.context {
        req["context"] = json!(context);
    }
    Ok(req)
}

/// `msg relay-in`'s request from its parsed command. The file goes as
/// its path: the relay reads it after its other checks.
fn relay_in_request(a: &super::relay::RelayInArgs) -> Result<Value, mdkg_api::GraphError> {
    Ok(json!({
        "source_graph": a.source_graph,
        "source_id": a.source_id,
        "from": a.from,
        "to": a.to,
        "kind": a.kind,
        "text_file": path_text(&a.text_file, "--text-file")?,
        "reply_to": a.reply_to,
        "refs": a.refs,
    }))
}

/// A body file's path as a request's text: a path that isn't UTF-8 is
/// refused, never changed into another one.
fn path_text<'a>(path: &'a std::path::Path, what: &str) -> Result<&'a str, mdkg_api::GraphError> {
    path.to_str().ok_or_else(|| {
        mdkg_api::GraphError::usage(
            mdkg_format::Code::UsageInvalidArguments,
            format!("{what}'s path isn't UTF-8"),
        )
        .with_hint("name the file by a UTF-8 path")
    })
}

/// `msg forward` in text mode.
fn print_forwarded(d: &Value) {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let m = &d["message"];
    let to: Vec<String> = m["to"].as_array().into_iter().flatten().map(text).collect();
    println!(
        "forwarded as {} #{} to {}",
        text(&m["messageId"]),
        m["seq"],
        to.join(", ")
    );
    for x in d["acked"].as_array().into_iter().flatten() {
        println!(
            "acked {} for {}",
            text(&x["messageId"]),
            text(&x["mailbox"])
        );
    }
    let purged: Vec<String> = d["purged"]
        .as_array()
        .into_iter()
        .flatten()
        .map(text)
        .collect();
    if !purged.is_empty() {
        println!("bodies purged: {}", purged.join(", "));
    }
}

/// `msg ack` in text mode.
fn print_acked(d: &AckData) {
    for x in &d.acked {
        println!("acked {} for {}", x.message_id, x.mailbox);
    }
    for x in &d.skipped {
        let why = match x.reason.as_str() {
            "findings" => "findings (name --kind findings to ack them)",
            "fault" => "a fault (name --kind fault to ack it)",
            "superseded" => "superseded by its sender (nothing to ack)",
            _ => "never listed to you (read your inbox first)",
        };
        println!(
            "skipped #{} {} ({}) for {}: {why}",
            x.seq, x.message_id, x.kind, x.mailbox
        );
    }
    if !d.purged.is_empty() {
        println!("bodies purged: {}", d.purged.join(", "));
    }
}

/// `msg thread` in text mode.
fn print_thread(d: &ThreadData) {
    println!("context {}", d.context_id);
    for m in &d.messages {
        print_message(m);
    }
    if d.more {
        println!("more after cursor {} (pass --after {})", d.cursor, d.cursor);
    }
    if d.earlier {
        println!("earlier messages came before these (read from --after 0)");
    }
}

/// Each listed message as `<seq>/<digest>/<id>`, the form a mark takes.
fn listed<'a>(messages: impl Iterator<Item = &'a super::MessageRecord>) -> Vec<String> {
    messages
        .map(|m| format!("{}/{}/{}", m.seq, m.digest, m.message_id))
        .collect()
}

/// Records that `listed` reached the reader once the listing is out
/// (printing that failed would have stopped the command before this), in
/// `mailbox` or the reader's own mailboxes. Best effort: a mark that fails
/// leaves the mail unshown, so its ack is refused until it's listed again,
/// never the other way round. A lost reply reports its unknown outcome.
pub(crate) fn mark(
    op: &'static OpSpec,
    global: &Global<'_>,
    mailbox: Option<String>,
    listed: Vec<String>,
) -> Option<u8> {
    if listed.is_empty() {
        return None;
    }
    let inbox = crate::registry::find("msg.inbox").filter(|_| op.handler.is_some())?;
    let req = InboxRequest {
        mailbox,
        mark_shown: listed,
        ..InboxRequest::default()
    };
    report_mark(run(inbox, &req, global))
}

fn report_mark(report: Report<Value>) -> Option<u8> {
    let unknown = report.failure == Some(mdkg_api::ErrorKind::Unavailable)
        && report
            .data
            .as_ref()
            .is_some_and(|d| d["outcome"] == "unknown");
    // The listing already owns stdout, including in JSON mode.
    unknown.then(|| output::emit("msg.inbox", false, report, |_| {}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_unknown_mark_overrides_the_listing_exit_code() {
        use mdkg_api::{ErrorKind, GraphError};
        use mdkg_format::{Code, Diagnostic};
        use serde_json::json;

        let id = "0192f3a0-0000-7000-8000-000000000001";
        let unavailable = || {
            super::Report::failed(GraphError::new(
                ErrorKind::Unavailable,
                Diagnostic::error(
                    Code::RemoteUnreachable,
                    format!("the request {id} may have run"),
                ),
            ))
        };
        assert_eq!(super::report_mark(super::Report::ok(json!({}))), None);
        assert_eq!(super::report_mark(unavailable()), None);
        let mut report = unavailable();
        report.data = Some(json!({"outcome": "unknown", "request_id": id}));
        assert_eq!(super::report_mark(report), Some(69));
    }

    /// Review 1 F3: a body file's path that isn't UTF-8 is refused, never
    /// changed into another path.
    #[cfg(unix)]
    #[test]
    fn a_path_that_isnt_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let path = std::path::Path::new(std::ffi::OsStr::from_bytes(b"review-\xff.json"));
        let refused = super::path_text(path, "the import file").expect_err("refused");
        assert_eq!(refused.kind, mdkg_api::ErrorKind::Usage);
        let ok = super::path_text(std::path::Path::new("review.json"), "the import file");
        assert_eq!(ok.expect("UTF-8"), "review.json");
    }
}
