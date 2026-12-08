//! `msg watch`: the graph's API events on stdout, one bare event per line.
//! The stream is the kernel's (`mdkg_api::events::watch`, msg.watch's
//! stream handler), run through the registry's dispatcher
//! (`dispatch::run_stream_request`); only the binding and the frames are
//! the CLI's. A refusal before the stream is an ordinary envelope; after
//! it starts, an error is a final bare `mdkg.stream.error` event.

use std::io::{self, Write};
use std::time::Duration;

use clap::{Args, ValueEnum};
use mdkg_api::OpSpec;
use mdkg_api::events::{self, IdleWal, StreamEvent, WatchRefusal, WatchRequest};
use mdkg_format::{Code, Diagnostic};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use crate::coord::now_ms;
use crate::dispatch::{Global, Printer};
use crate::output::{self, Report};
use mdkg_api::envelope::DiagnosticOut;

#[derive(Debug, Args)]
pub struct WatchArgs {
    /// Resume just after this opaque event cursor (`start` replays history).
    #[arg(long, conflicts_with = "from_start")]
    after: Option<String>,
    /// Replay from the first record, then follow new events.
    #[arg(long)]
    from_start: bool,
    /// Event types, repeated or comma-separated; a trailing `*` matches a prefix.
    #[arg(long, value_delimiter = ',')]
    types: Vec<String>,
    /// Events of these channels, including messages posted to them (repeatable).
    #[arg(long, value_name = "NAME")]
    channel: Vec<String>,
    /// Events for messages delivered to this mailbox.
    #[arg(long, value_name = "NAME")]
    mailbox: Option<String>,
    /// Events for this agent: queue items for it or claimed by it, review
    /// rounds it reviews or requested, and its mail.
    #[arg(long, value_name = "NAME")]
    agent: Option<String>,
    /// Select only changes to this graph's work queue.
    #[arg(long)]
    queue: bool,
    /// Keep this watch's position in the store under this name, for your
    /// actor and this selection: each event counts as handled once the
    /// next is written, and a watch opened again with the same name
    /// resumes after the last one handled, with the events that came while
    /// it was down. With --after, keeps that position first.
    #[arg(long, value_name = "NAME", conflicts_with = "from_start")]
    watch: Option<String>,
    /// Send an `mdkg.stream.heartbeat` frame after this many seconds with
    /// nothing else sent. Absent or 0: no heartbeat, so an idle stream
    /// takes no timed wake; a reader of a local child sees its end by the
    /// child's exit or the pipe's close.
    #[arg(long, value_name = "SECONDS")]
    heartbeat_secs: Option<u64>,
    /// On a coordinator store with neither a -wal nor a -shm beside it (an
    /// idle WAL), under --read-only: `wait` for events, reading the store
    /// under a shared lock and writing nothing, or `refuse` (the default)
    /// with `store.read_idle_wal`. With `wait`, msg watch runs under
    /// --read-only; not with --watch.
    #[arg(long, value_enum, value_name = "MODE")]
    idle_wal: Option<IdleWalArg>,
    /// Required: print one bare API event per line.
    #[arg(long)]
    pub json: bool,
}

/// `--idle-wal`'s values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IdleWalArg {
    Refuse,
    Wait,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct WatchData {
    /// Current event-stream head, so a refused client can re-read and resume.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
}

impl WatchArgs {
    /// The kernel's request for these flags.
    fn request(&self) -> WatchRequest {
        WatchRequest {
            after: self.after.clone(),
            from_start: self.from_start,
            types: self.types.clone(),
            channel: self.channel.clone(),
            mailbox: self.mailbox.clone(),
            agent: self.agent.clone(),
            queue: self.queue,
            watch: self.watch.clone(),
            heartbeat_secs: self.heartbeat_secs,
            idle_wal: match self.idle_wal {
                Some(IdleWalArg::Wait) => IdleWal::Wait,
                _ => IdleWal::Refuse,
            },
        }
    }

    /// Whether this watch runs under --read-only (K8): only with
    /// `--idle-wal wait`, whose kernel open refuses a named watch itself.
    pub(crate) fn read_only_eligible(&self) -> bool {
        self.idle_wal == Some(IdleWalArg::Wait)
    }
}

/// An ephemeral frame (`durable: false`) the stream itself writes, at
/// this process's clock ([`events::ephemeral`]).
fn ephemeral(kind: &str, cursor: &str, data: Value) -> StreamEvent {
    events::ephemeral(kind, cursor.to_owned(), data, now_ms())
}

fn line(value: &impl Serialize) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()
}

/// `msg watch`'s frames: each event as its line, a heartbeat when asked
/// for, and an error frame for a failure once the stream has started.
#[derive(Debug, Default)]
struct Frames {
    heartbeat: Option<Duration>,
    /// The stream opened: a refusal now is a frame, not an envelope.
    started: bool,
    /// Where the stream has read to: its cursor when it opened, then each
    /// event's.
    cursor: Option<String>,
}

impl Printer<StreamEvent, WatchRefusal> for Frames {
    fn opened(&mut self, cursor: Option<&str>) {
        self.started = true;
        self.cursor = cursor.map(str::to_owned);
    }

    fn event(&mut self, event: &StreamEvent) -> io::Result<()> {
        self.cursor = Some(event.cursor.clone());
        line(event)
    }

    /// Its notes go to stderr, so stdout stays frames only.
    fn notes(&mut self, notes: Vec<Diagnostic>) -> io::Result<()> {
        for note in &notes {
            output::eprint_diagnostic(note);
        }
        Ok(())
    }

    fn refused(&mut self, report: Report<WatchRefusal>) -> u8 {
        if !self.started {
            let report = Report {
                data: report.data.map(|r| WatchData { head: r.head }),
                diagnostics: report.diagnostics,
                failure: report.failure,
            };
            return output::emit("msg.watch", true, report, |_| {});
        }
        let head = report.data.and_then(|r| r.head);
        self.error_frame(&report.diagnostics, report.failure, head)
    }

    fn failed(&mut self, report: Report<()>, data: Option<Value>) -> u8 {
        let head = data
            .as_ref()
            .and_then(|d| d["head"].as_str())
            .map(str::to_owned);
        self.error_frame(&report.diagnostics, report.failure, head)
    }

    /// The heartbeat when asked for; else no timed wake at all.
    fn idle_every(&self) -> Option<Duration> {
        self.heartbeat
    }

    fn idle(&mut self, cursor: Option<&str>) -> io::Result<()> {
        let cursor = cursor.map(str::to_owned).or_else(|| self.cursor.clone());
        line(&ephemeral(
            mdkg_format::event_type::STREAM_HEARTBEAT,
            cursor.as_deref().unwrap_or_default(),
            json!({"head": cursor}),
        ))
    }
}

impl Frames {
    /// The stream's last frame, `mdkg.stream.error`, at the cursor it read
    /// to, naming the log's `head` (the cursor's, when the failure names
    /// none); the exit code of `failure`.
    fn error_frame(
        &self,
        diagnostics: &[Diagnostic],
        failure: Option<mdkg_api::ErrorKind>,
        head: Option<String>,
    ) -> u8 {
        let report = Report::<()> {
            data: None,
            diagnostics: diagnostics.to_vec(),
            failure,
        };
        let diagnostics: Vec<DiagnosticOut> = diagnostics.iter().map(DiagnosticOut::from).collect();
        let cursor = self.cursor.clone().unwrap_or_default();
        let frame = ephemeral(
            mdkg_format::event_type::STREAM_ERROR,
            &cursor,
            json!({"diagnostics": diagnostics, "head": head.or(self.cursor.clone())}),
        );
        let _ = line(&frame);
        report.exit_code()
    }
}

/// Runs `msg watch` through the registry's stream handler, `op`.
pub(super) fn run_moved(op: &'static OpSpec, args: &WatchArgs, global: Global<'_>) -> u8 {
    if !args.json {
        let report = Report::<WatchData>::failed(super::usage(
            Code::UsageInvalidArguments,
            "msg watch requires --json",
        ));
        return output::emit("msg.watch", true, report, |_| {});
    }
    let mut frames = Frames {
        heartbeat: args
            .heartbeat_secs
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs),
        ..Frames::default()
    };
    crate::dispatch::run_stream_request(op, Ok(args.request()), global, &mut frames)
}
