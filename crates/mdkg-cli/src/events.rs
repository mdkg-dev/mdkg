//! `mdkg events`: its arguments and text. The operation is
//! `mdkg_api::events::wait`.

use std::io::Write as _;

use clap::Subcommand;

pub use mdkg_api::events::WaitData;

use crate::output;

#[derive(Debug, Subcommand)]
pub enum EventsCommand {
    /// Wait for the first event after a cursor that the selection takes
    /// (queue items, mail, review rounds); none at the timeout.
    #[command(after_help = examples!(
        "events wait --agent <agent> --after <cursor> --json",
        "events wait --agent <agent> --types 'mdkg.queue.*' --timeout 60",
        "events wait --mailbox <mailbox> --types mdkg.message.sent --json"
    ))]
    Wait {
        /// Wait just after this opaque event cursor (an answer's `cursor`;
        /// `start` for the whole history). Without it, only events written
        /// after the wait opens count.
        #[arg(long, value_name = "CURSOR")]
        after: Option<String>,
        /// Event types, repeated or comma-separated; a trailing `*`
        /// matches a prefix.
        #[arg(long, value_delimiter = ',')]
        types: Vec<String>,
        /// Events of these channels, including messages posted to them
        /// (repeatable).
        #[arg(long, value_name = "NAME")]
        channel: Vec<String>,
        /// Events for messages delivered to this mailbox.
        #[arg(long, value_name = "NAME")]
        mailbox: Option<String>,
        /// Events for this agent: queue items for it or claimed by it,
        /// review rounds it reviews or requested, and its mail.
        #[arg(long, value_name = "NAME")]
        agent: Option<String>,
        /// Select only changes to this graph's work queue.
        #[arg(long)]
        queue: bool,
        /// Give up after this many seconds and answer no event (600 by
        /// default, and at most).
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl EventsCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Wait { .. } => "events.wait",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Wait { json, .. } => *json,
        }
    }
}

/// Writes a wait's answer for people: the event, then, for mail delivered
/// to the reader, its whole body as `msg wait` prints it, then the cursor.
/// Whether that body was written whole: only then may it be marked shown.
fn write_wait(out: &mut dyn std::io::Write, d: &WaitData) -> std::io::Result<bool> {
    match &d.event {
        Some(e) => writeln!(out, "{} {}", e.kind, e.subjects.join(" "))?,
        None => writeln!(out, "no event")?,
    }
    let message = d
        .delivery
        .as_ref()
        .and(d.event.as_ref())
        .and_then(|e| {
            serde_json::from_value::<mdkg_api::mail::MessageRecord>(e.data["message"].clone()).ok()
        })
        .filter(|m| m.parts.is_some());
    if let Some(m) = &message {
        crate::msg::write_message(out, m)?;
    }
    if let Some(cursor) = &d.cursor {
        writeln!(out, "cursor {cursor}")?;
    }
    out.flush()?;
    Ok(message.is_some())
}

/// Runs a moved `events` command through the registry's operation. Mail
/// delivered to the reader is marked shown once its body is out: in JSON
/// mode with the envelope, in text mode once [`write_wait`] wrote it whole.
/// A text answer that couldn't be written (its reader gone, say) marks
/// nothing and fails the command, said on stderr.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    command: &EventsCommand,
) -> u8 {
    let body = crate::dispatch::checked_request::<mdkg_api::events::WaitRequest>(op, matches).map(
        |mut body| {
            body["defer_mark"] = true.into();
            body
        },
    );
    let report = crate::dispatch::body_report(op, body, global.clone());
    let report = crate::dispatch::typed::<WaitData>(op, report);
    let delivery = report.data.as_ref().and_then(|data| data.delivery.clone());
    let mut written = Ok(false);
    let code = output::emit(command.name(), global.json, report, |d| {
        written = write_wait(&mut std::io::stdout().lock(), d);
    });
    let shown = match written {
        Ok(shown) => shown,
        Err(e) => {
            // stderr may be gone too: the exit code says it then.
            let _ = writeln!(
                std::io::stderr(),
                "error: {}: its answer couldn't be written: {e}",
                command.name()
            );
            return match code {
                0 => mdkg_api::ErrorKind::Failure.exit_code(),
                code => code,
            };
        }
    };
    if code == 0
        && (global.json || shown)
        && let Some(mark) = delivery
    {
        return crate::msg::moved::mark(op, &global, Some(mark.mailbox), vec![mark.listed])
            .unwrap_or(code);
    }
    code
}

/// The moved command reached its old arm: main dispatches it first, so
/// this never runs; it answers rather than panics.
pub(crate) fn moved_elsewhere(command: &EventsCommand) -> u8 {
    let name = command.name();
    output::emit::<()>(
        name,
        command.json(),
        output::Report::failed(mdkg_api::GraphError::failure(
            mdkg_api::Code::ApiUnsupported,
            format!("`{name}` runs through the registry's dispatcher"),
        )),
        |_| {},
    )
}
