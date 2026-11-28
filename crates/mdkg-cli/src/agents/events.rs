//! `agents events`: the supervisors' lifecycle events, replayed from a
//! cursor. The reading, the long poll (`--wait`) and the stream
//! (`--follow`) are the kernel's (`mdkg_run::agents::events`); this is
//! the command's arguments and its printing.

use std::io::Write as _;

use clap::Args;
use mdkg_api::Diagnostic;
use mdkg_run::agents::events as api;
use serde::Serialize;

use crate::output::{self, Report};

#[derive(Debug, Args)]
pub struct EventsArgs {
    /// Only events after this cursor: pass the last page's `cursor`.
    #[arg(long)]
    pub after: Option<String>,
    /// At most this many events, oldest first (default 200, at most 1000).
    #[arg(long)]
    pub limit: Option<usize>,
    /// When nothing follows the cursor, wait up to this many seconds (at
    /// most 600) for an event, then answer the page: a long poll. A reset,
    /// or an open supervisor found gone, also answers it.
    #[arg(long, value_name = "SECS", conflicts_with = "follow")]
    pub wait: Option<u64>,
    /// Keep reading: print a page each time events land, until stopped.
    /// With --json, each page is one envelope on one line.
    #[arg(long)]
    pub follow: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// `agents events`' data: one page of the log.
pub type EventsData = api::EventsData;

/// `--follow`'s printing: a page each time there's news, until the
/// process is stopped or its output is closed.
#[derive(Debug)]
pub(super) struct Follower {
    json: bool,
    /// The last page written: a note that comes with no news is written
    /// on that page with no events, as a read from its cursor gives.
    last: Option<EventsData>,
    /// Notes that came before the first page (the open's, such as a
    /// doorbell that polls), written on their own page right after it,
    /// which the stream gives at once.
    early: Vec<Diagnostic>,
}

impl Follower {
    pub(super) fn new(json: bool) -> Self {
        Self {
            json,
            last: None,
            early: Vec::new(),
        }
    }
}

impl crate::dispatch::Printer<EventsData, ()> for Follower {
    fn event(&mut self, page: &EventsData) -> std::io::Result<()> {
        self.last = Some(page.clone());
        send(self.json, &Report::ok(page.clone()))?;
        let early = std::mem::take(&mut self.early);
        if early.is_empty() {
            return Ok(());
        }
        self.notes(early)
    }

    fn notes(&mut self, notes: Vec<Diagnostic>) -> std::io::Result<()> {
        if self.json && self.last.is_none() {
            self.early.extend(notes);
            return Ok(());
        }
        if !self.json {
            for d in &notes {
                output::eprint_diagnostic(d);
            }
            return Ok(());
        }
        let page = self.last.as_ref().map(|last| EventsData {
            events: Vec::new(),
            reset: false,
            more: false,
            skipped: 0,
            ..last.clone()
        });
        let report = Report {
            data: page,
            diagnostics: notes,
            failure: None,
        };
        send(self.json, &report)
    }

    fn refused(&mut self, report: Report<()>) -> u8 {
        // Notes still waiting for a first page go out with the refusal.
        let mut diagnostics = std::mem::take(&mut self.early);
        diagnostics.extend(report.diagnostics);
        let report = Report::<EventsData> {
            data: None,
            diagnostics,
            failure: report.failure,
        };
        // Its reader may be gone already: nothing more to say then.
        let _ = send(self.json, &report);
        report.exit_code()
    }
}

/// Writes one page of a follow: with `json`, its envelope on one line;
/// else its lines, with diagnostics on stderr. An error once stdout is
/// closed.
fn send(json: bool, report: &Report<EventsData>) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    let written = if json {
        json_line(report).and_then(|l| writeln!(out, "{l}"))
    } else {
        for d in &report.diagnostics {
            output::eprint_diagnostic(d);
        }
        let lines = report
            .data
            .as_ref()
            .map(|d| lines(d, false))
            .unwrap_or_default();
        lines.iter().try_for_each(|l| writeln!(out, "{l}"))
    };
    written.and_then(|()| out.flush())
}

/// A page's `--json` line: its envelope ([`mdkg_api::envelope`]).
fn json_line(report: &Report<EventsData>) -> std::io::Result<String> {
    let page = mdkg_api::Report {
        data: report.data.as_ref(),
        diagnostics: report.diagnostics.clone(),
        failure: report.failure,
        busy: false,
    };
    line(&mdkg_api::envelope::envelope("agents.events", page))
}

fn line<T: Serialize>(value: &T) -> std::io::Result<String> {
    serde_json::to_string(value).map_err(std::io::Error::other)
}

/// The text form: one event a line, then the cursor to read on from.
pub(super) fn print(d: &EventsData) {
    for l in lines(d, true) {
        println!("{l}");
    }
}

/// A page's text lines; with `cursor`, the last says how to read on.
fn lines(d: &EventsData, cursor: bool) -> Vec<String> {
    let safe = crate::output::shown;
    let mut out = Vec::new();
    if d.reset {
        out.push(
            "the cursor is from another coordinator store, or from before a restore: reading \
             from the start"
                .to_string(),
        );
    }
    for e in &d.events {
        let kind = serde_json::to_value(e.event)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let mut line = format!(
            "{} {} {} {}",
            e.seq,
            mdkg_format::time::rfc3339_ms(e.at_ms),
            kind,
            e.agent.as_deref().unwrap_or("-")
        );
        if let Some(t) = e.turn {
            line.push_str(&format!(" turn {t}"));
        }
        if let Some(r) = &e.reason {
            line.push_str(&format!(" ({r})"));
        }
        out.push(safe(&line));
    }
    for o in d.open.iter().filter(|o| !o.live) {
        out.push(safe(&format!(
            "supervisor {} (pid {}) is gone with no recorded end",
            o.supervisor_id, o.pid
        )));
    }
    if cursor && let Some(c) = &d.cursor {
        out.push(safe(&format!("more: --after {c}")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_api::{Code, ErrorKind};

    /// `--follow --json`'s lines, byte for byte: a page with a note, and
    /// a refusal with no page.
    #[test]
    fn a_follow_line_is_its_page_s_envelope() {
        let page = Report {
            data: Some(EventsData {
                events: Vec::new(),
                cursor: Some("c-1".into()),
                reset: false,
                more: false,
                open: Vec::new(),
                skipped: 0,
            }),
            diagnostics: vec![Diagnostic::warning(Code::UsageInvalidArguments, "a note")],
            failure: None,
        };
        assert_eq!(
            json_line(&page).unwrap(),
            r#"{"schema":"mdkg.agents.events.v1","ok":true,"data":{"events":[],"cursor":"c-1","reset":false,"more":false,"open":[],"skipped":0},"diagnostics":[{"code":"usage.invalid_arguments","severity":"warning","message":"a note"}]}"#
        );
        let refused = Report::<EventsData> {
            data: None,
            diagnostics: vec![Diagnostic::error(Code::UsageInvalidArguments, "no")],
            failure: Some(ErrorKind::Usage),
        };
        assert_eq!(
            json_line(&refused).unwrap(),
            r#"{"schema":"mdkg.agents.events.v1","ok":false,"diagnostics":[{"code":"usage.invalid_arguments","severity":"error","message":"no"}]}"#
        );
    }
}
