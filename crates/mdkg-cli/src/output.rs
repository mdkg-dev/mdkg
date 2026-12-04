//! The CLI's printing of the output contract ([`mdkg_api::envelope`]):
//! compact node records, diagnostics in text and exit codes. Only JSON is
//! a contract; text output is for people and may change.

use mdkg_api::{ErrorKind, GraphError};
use mdkg_format::Diagnostic;
use mdkg_format::program::BIN;
use serde::Serialize;

pub use mdkg_api::records::{ListData, ShowData};

pub use mdkg_api::validate::ValidateData;

/// Help or `--version` text, built with the name `mdkg`, as the binary is
/// invoked: the version line, the usage lines, the examples and any
/// `` `mdkg …` `` in the prose.
pub(crate) fn localize_help(text: &str) -> String {
    let bin = BIN.as_str();
    let text = mdkg_format::program::localize(text);
    let mut out = String::new();
    for line in text.split_inclusive('\n') {
        let named = ["Usage: ", "  ", ""].iter().find_map(|lead| {
            let tail = line.strip_prefix(lead)?.strip_prefix("mdkg ")?;
            Some(format!("{lead}{bin} {tail}"))
        });
        out.push_str(named.as_deref().unwrap_or(line));
    }
    out
}

/// How a command ended: data, diagnostics, and the error class if it failed.
#[derive(Debug)]
pub struct Report<T> {
    pub data: Option<T>,
    pub diagnostics: Vec<Diagnostic>,
    pub failure: Option<ErrorKind>,
}

impl<T> From<mdkg_api::Report<T>> for Report<T> {
    fn from(report: mdkg_api::Report<T>) -> Self {
        Self {
            data: report.data,
            diagnostics: report.diagnostics,
            failure: report.failure,
        }
    }
}

/// A report as the kernel's envelope takes it ([`mdkg_api::envelope`]).
impl<T> From<Report<T>> for mdkg_api::Report<T> {
    fn from(report: Report<T>) -> Self {
        Self {
            data: report.data,
            diagnostics: report.diagnostics,
            failure: report.failure,
            busy: false,
        }
    }
}

impl<T> Report<T> {
    pub fn ok(data: T) -> Self {
        Self {
            data: Some(data),
            diagnostics: Vec::new(),
            failure: None,
        }
    }

    pub fn failed(e: GraphError) -> Self {
        Self {
            data: None,
            diagnostics: vec![*e.diagnostic],
            failure: Some(e.kind),
        }
    }

    pub fn with(mut self, diagnostics: impl IntoIterator<Item = Diagnostic>) -> Self {
        self.diagnostics.extend(diagnostics);
        self
    }

    pub fn exit_code(&self) -> u8 {
        self.failure.map_or(0, ErrorKind::exit_code)
    }
}

/// Notices raised while a command ran, outside its own report (an upgrade
/// the store made when it opened): every command's output carries them.
static NOTICES: std::sync::Mutex<Vec<Diagnostic>> = std::sync::Mutex::new(Vec::new());

/// Adds a notice to this command's output, once (a command that checks
/// its input twice says so once).
pub fn notice(d: Diagnostic) {
    if let Ok(mut notices) = NOTICES.lock()
        && !notices.contains(&d)
    {
        notices.push(d);
    }
}

/// The notices raised so far, taken: a command that prints its own text
/// output instead of [`emit`] prints these too.
pub fn take_notices() -> Vec<Diagnostic> {
    for diagnostic in mdkg_api::take_process_side_file_warnings() {
        notice(diagnostic);
    }
    NOTICES
        .lock()
        .map(|mut n| std::mem::take(&mut *n))
        .unwrap_or_default()
}

/// Prints the envelope (JSON) or the diagnostics (text) and returns the
/// exit code. `text` prints the data in text mode.
pub fn emit<T: Serialize>(
    command: &str,
    json: bool,
    report: Report<T>,
    text: impl FnOnce(&T),
) -> u8 {
    let report = report.with(take_notices());
    let code = report.exit_code();
    if json {
        let envelope = mdkg_api::envelope::envelope(command, report.into());
        // A routed write whose answer was lost: its outcome and request id,
        // whatever the family's printer decoded (REACH1 R5).
        let lost = (envelope.data.is_none() && code == ErrorKind::Unavailable.exit_code())
            .then(crate::remote::lost_outcome)
            .flatten();
        let text = match lost {
            Some(outcome) => {
                let mut envelope = serde_json::to_value(&envelope).unwrap_or_default();
                envelope["data"] = outcome;
                serde_json::to_string_pretty(&envelope)
            }
            None => serde_json::to_string_pretty(&envelope),
        };
        println!("{}", text.unwrap_or_default());
    } else {
        // A lost write's data describes uncertainty, which the diagnostic already prints.
        let lost_write = report.failure == Some(ErrorKind::Unavailable)
            && crate::remote::lost_outcome().is_some();
        if !lost_write && let Some(data) = &report.data {
            text(data);
        }
        for d in &report.diagnostics {
            eprint_diagnostic(d);
        }
    }
    code
}

pub use mdkg_api::shown::{shown, shown_body, shown_path};

/// A diagnostic's hint for a terminal: each line as [`shown_path`] shows
/// it, so every control, format and bidirectional character stays
/// escaped, but a `\n` in mdkg's own multi-line guidance starts a new
/// line, indented by `indent` so it reads as part of the hint (e2e B8).
/// Only hints: a message's file name can hold a newline, and printed as
/// a line break it could forge a line of mdkg's own (review of
/// 58b3610e). A producer of multi-line guidance escapes the newlines in
/// the data it interpolates.
pub fn shown_lines(s: &str, indent: &str) -> String {
    s.split('\n')
        .map(shown_path)
        .collect::<Vec<_>>()
        .join(&format!("\n{indent}"))
}

pub fn eprint_diagnostic(d: &Diagnostic) {
    for line in diagnostic_lines(d) {
        eprintln!("{line}");
    }
}

/// A diagnostic's text lines, as [`eprint_diagnostic`] prints them: every
/// text view of a diagnostic renders through this one function, so none
/// prints a message unescaped (Terra #15588).
pub fn diagnostic_lines(d: &Diagnostic) -> Vec<String> {
    // As `Diagnostic` displays itself, with the location escaped: a path
    // can come from another actor's lease.
    // Escape the message and hint too: a file name can reach them.
    // Readable text is kept, and a hint's line breaks.
    let mut lines = vec![match d.location() {
        Some(loc) => format!(
            "{}: {} {}: {}",
            shown_path(&loc),
            d.severity.as_str(),
            d.code.as_str(),
            shown_path(&d.message)
        ),
        None => format!(
            "{} {}: {}",
            d.severity.as_str(),
            d.code.as_str(),
            shown_path(&d.message)
        ),
    }];
    if let Some(hint) = &d.hint {
        lines.push(format!("  hint: {}", shown_lines(hint, "        ")));
    }
    // Other actors' names, escaped: no control character reaches the
    // terminal.
    for h in &d.holders {
        lines.push(format!("  holder: {}", shown(h)));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shown_lines_keeps_line_breaks_and_escapes_the_rest() {
        let shown = shown_lines("one \u{1b}[2J\ntwo \u{202e}\r\u{9b}", "    ");
        assert_eq!(shown, "one \\u{1b}[2J\n    two \\u{202e}\\u{d}\\u{9b}");
        assert_eq!(shown_lines("single", "  "), "single");
    }
}
