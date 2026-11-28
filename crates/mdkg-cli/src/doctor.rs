//! Command-line arguments and presentation for the doctor operations.

use crate::output;
use clap::Args;
use mdkg_api::doctor::{DoctorData, Status, plural};

pub(crate) mod host;

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Add missing clone-local graph identity records only; never sync projections.
    #[arg(long)]
    pub repair: bool,
    /// Fail on warnings too.
    #[arg(long)]
    pub strict: bool,
    /// Run one check only. `store` reads the coordinator store's schema
    /// and mail schema versions, and whether this build would upgrade it,
    /// read-only, without upgrading it or reading any other file (no
    /// config, projection or harness file), so it's cheap to poll.
    #[arg(long, value_enum, conflicts_with = "repair")]
    pub only: Option<Only>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// The checks `--only` runs alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Only {
    /// The coordinator store's versions.
    Store,
}

pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    mut global: crate::dispatch::Global<'_>,
) -> u8 {
    // The full setup report and identity repair have always ignored --as.
    if op.name != "doctor.store" {
        global.actor = None;
        global.actor_named = false;
        global.actor_override = false;
        global.caller.actor = None;
    }
    let json = global.json;
    let mut report =
        crate::dispatch::body_report(op, crate::dispatch::request(op, matches), global);
    if !json {
        // The builds row already shows the message and hint in text mode.
        report.diagnostics.retain(|diagnostic| {
            !matches!(
                diagnostic.code,
                mdkg_format::Code::DoctorCheckWarned | mdkg_format::Code::DoctorCheckFailed
            ) || !diagnostic.message.starts_with("builds: ")
        });
    }
    let data = report
        .data
        .as_ref()
        .and_then(|data| serde_json::from_value::<DoctorData>(data.clone()).ok());
    if report.data.is_some() && data.is_none() {
        return output::emit("doctor", json, report, |data| println!("{data}"));
    }
    output::emit(
        "doctor",
        json,
        output::Report {
            data,
            diagnostics: report.diagnostics,
            failure: report.failure,
        },
        print,
    )
}

/// doctor's text: one row a check, then the totals.
fn print(d: &DoctorData) {
    // One column for every name, however long (e2e UX).
    let width = d.checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for c in &d.checks {
        let mark = match c.status {
            Status::Ok => "ok  ",
            Status::Warning => "warn",
            Status::Error => "ERR ",
            Status::Skip => "skip",
        };
        println!(
            "{mark} {:<width$} {}",
            output::shown(&c.name),
            output::shown_path(&c.summary)
        );
        if c.name == "builds"
            && let Some(hint) = &c.hint
        {
            println!("  hint: {}", output::shown_path(hint));
        }
    }
    println!(
        "{}, {}",
        plural(d.errors, "error"),
        plural(d.warnings, "warning")
    );
}
