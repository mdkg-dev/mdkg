//! `agents logs`: the command's arguments, its lines and its signals;
//! the stream is the kernel's (`mdkg_run::agents::logs`), which the
//! module docs there describe.

use std::io::Write as _;

use clap::Args;
use mdkg_api::Diagnostic;
use mdkg_run::agents::logs::{self as api, Line};
use mdkg_session::journal::Event;
use serde_json::Value;

use crate::output::{self, Report};

pub use api::LogsData;

#[derive(Debug, Args)]
pub struct LogsArgs {
    /// The agent's name.
    pub agent: String,
    /// Only this turn (its turn id).
    #[arg(long)]
    pub turn: Option<String>,
    /// Keep following: a turn until it ends, or the agent's turns for good.
    #[arg(long)]
    pub follow: bool,
    /// Start after this position: `<turn_id>:<seq>`, `<turn_id>:end` or
    /// `turn:<N>` (with --turn, a plain seq too).
    #[arg(long)]
    pub after: Option<String>,
    /// Also show native events no mapping covers.
    #[arg(long)]
    pub native: bool,
    /// Print NDJSON, one turn output event per line.
    #[arg(long)]
    pub json: bool,
}

/// The stream's printing: each line written and flushed on its own; with
/// `--json`, NDJSON. Notes (how it waits) go to stderr, so stdout stays
/// one turn output event a line.
#[derive(Debug)]
pub(super) struct Printer {
    json: bool,
}

impl Printer {
    pub(super) fn new(json: bool) -> Self {
        Self { json }
    }
}

impl crate::dispatch::Printer<Line, LogsData> for Printer {
    fn event(&mut self, line: &Line) -> std::io::Result<()> {
        let text = if self.json {
            serde_json::to_string(line).map_err(std::io::Error::other)?
        } else {
            text_line(line.event())
        };
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{text}").and_then(|()| stdout.flush())
    }

    fn notes(&mut self, notes: Vec<Diagnostic>) -> std::io::Result<()> {
        for d in &notes {
            output::eprint_diagnostic(d);
        }
        Ok(())
    }

    fn refused(&mut self, report: Report<LogsData>) -> u8 {
        let report = Report {
            data: Some(report.data.unwrap_or_default()),
            ..report
        };
        output::emit("agents.logs", self.json, report, |_| ())
    }
}

fn text_line(e: &Event) -> String {
    let safe = mdkg_session::digest::terminal_safe;
    let seq = e.seq.map_or_else(|| "-".into(), |s| s.to_string());
    let detail = match e.kind.as_str() {
        "text" | "status" | "error" => e
            .data
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        "tool.started" => {
            let name = e
                .data
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let summary = e
                .data
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if summary.is_empty() {
                name.to_string()
            } else {
                format!("{name} {summary}")
            }
        }
        _ => e.data.to_string(),
    };
    format!("[{seq}] {}: {}", e.kind, safe(&detail))
}
