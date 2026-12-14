//! `mdkg session`: its arguments and text. The operations are
//! `mdkg_api::session`.

use clap::Subcommand;

pub use mdkg_api::session::{
    BootData, ClearBootDispositionData, EventsData, ListData, MovedData, ShowData, TouchData,
    TurnsData,
};

use crate::output;

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    /// List the graph's agent sessions.
    #[command(after_help = examples!(
        "session list",
        "session list --live --json",
        "session list --state running,starting --task task-<uuid>"
    ))]
    List {
        /// Only sessions in these states (comma-separated).
        #[arg(long, value_delimiter = ',', value_name = "STATE")]
        state: Vec<String>,
        /// Only sessions not done or closed.
        #[arg(long)]
        live: bool,
        /// Only sessions assigned this node.
        #[arg(long, value_name = "ID")]
        task: Option<String>,
        /// Only sessions of this type.
        #[arg(long = "type", value_name = "TYPE")]
        kind: Option<String>,
        /// Only sessions with a pending durable boot disposition.
        #[arg(long)]
        boot_dispositions: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one session and every turn it ran.
    #[command(after_help = examples!("session show <session-id> --json"))]
    Show {
        /// The session's id.
        session: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// One page of a session's turns, oldest first, and the cursor to
    /// read on from. Each turn is as the read found it: one paged while
    /// running doesn't come again when it ends (`session events` gives
    /// its end; `session show` reads it whole).
    #[command(after_help = examples!(
        "session turns <session-id> --json",
        "session turns <session-id> --after <cursor> --limit 50 --json"
    ))]
    Turns {
        /// The session's id.
        session: String,
        /// Read on just after this cursor: the last page's `cursor`.
        #[arg(long, value_name = "CURSOR")]
        after: Option<String>,
        /// At most this many (1 to 1000; 100 by default).
        #[arg(long, value_name = "N")]
        limit: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// One page of a session's transitions, oldest first, as the event
    /// stream names them, and the cursor to read on from.
    #[command(after_help = examples!(
        "session events <session-id> --json",
        "session events <session-id> --after <cursor> --limit 50 --json"
    ))]
    Events {
        /// The session's id.
        session: String,
        /// Read on just after this cursor: the last page's `cursor`.
        #[arg(long, value_name = "CURSOR")]
        after: Option<String>,
        /// At most this many (1 to 1000; 100 by default).
        #[arg(long, value_name = "N")]
        limit: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start a new service incarnation: the agent service's first write.
    /// Managed sessions older incarnations left with a process are
    /// interrupted; external ones are left alone.
    #[command(after_help = examples!("session boot --boot-id <id> --pid 4242 --json"))]
    Boot {
        /// The machine's boot id.
        #[arg(long, value_name = "ID")]
        boot_id: String,
        /// The service's process id.
        #[arg(long, value_name = "PID")]
        pid: Option<String>,
        /// Path to a JSON array of boot dispositions (`-` for stdin), persisted
        /// atomically in this boot transaction.
        #[arg(long, value_name = "PATH")]
        dispositions_file: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Clear a session's pending durable boot disposition under the current
    /// incarnation.
    #[command(after_help = examples!(
        "session clear-boot-disposition <session-id> --incarnation 3 --json"
    ))]
    ClearBootDisposition {
        /// The session's id.
        session: String,
        /// The incarnation `session boot` returned.
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Open a session in `planned` (the same key opens the same session).
    #[command(after_help = examples!(
        "session open --incarnation 3 --key <key> --type worker --task task-<uuid> --json",
        "session open --owner external --key <key> --type worker --harness claude --json"
    ))]
    Open {
        /// The incarnation `session boot` returned (managed sessions only).
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        /// The caller's idempotency key.
        #[arg(long)]
        key: String,
        /// The session's type.
        #[arg(long = "type", value_name = "TYPE")]
        kind: String,
        /// Who runs its processes: managed (the default) or external (an
        /// attached session, left alone by `session boot`).
        #[arg(long, value_name = "OWNER")]
        owner: Option<String>,
        #[arg(long)]
        flow: Option<String>,
        /// The node the session is assigned.
        #[arg(long, value_name = "ID")]
        task: Option<String>,
        /// A reviewer session's lane (the reviewer agent it runs): a task
        /// holds one live reviewer session per lane. A reviewer agent's own
        /// session runs in the lane of its name, the default.
        #[arg(long, value_name = "LANE")]
        lane: Option<String>,
        /// The session this one reports to.
        #[arg(long, value_name = "SESSION")]
        reports_to: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long, value_name = "ID")]
        harness_session: Option<String>,
        #[arg(long, value_name = "PATH")]
        cwd: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long, value_name = "SHA")]
        head: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Move a session, as the transition table allows.
    #[command(after_help = examples!(
        "session transition <session-id> --to starting --key <launch-key> --incarnation 3",
        "session transition <session-id> --to running --turn 1 --pid 4242 --pid-start <t> --boot-id <id> --incarnation 3",
        "session transition <session-id> --to waiting --reason review --exit handoff --incarnation 3"
    ))]
    Transition {
        /// The session's id.
        session: String,
        /// The state to move to.
        #[arg(long, value_name = "STATE")]
        to: String,
        /// Refuse the move unless the session is currently in this state.
        #[arg(long, value_name = "STATE")]
        expected_from: Option<String>,
        /// Refuse the move unless the session's current turn matches.
        #[arg(long, value_name = "N")]
        expected_turn: Option<String>,
        /// The incarnation `session boot` returned (managed sessions only).
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        #[arg(long)]
        reason: Option<String>,
        /// For done/abandoned only, launcher_lost or superseded.
        #[arg(long)]
        cause: Option<String>,
        /// Operator attestation for abandonment. Also supply --expected-from and --expected-turn.
        #[arg(long, value_name = "TEXT")]
        attestation: Option<String>,
        /// What a waiting session waits on.
        #[arg(long, value_name = "TEXT")]
        wait_on: Option<String>,
        /// The launch key, for `starting`.
        #[arg(long)]
        key: Option<String>,
        /// The open turn, for `running`.
        #[arg(long, value_name = "N")]
        turn: Option<String>,
        #[arg(long)]
        pid: Option<String>,
        #[arg(long, value_name = "TIME")]
        pid_start: Option<String>,
        #[arg(long, value_name = "ID")]
        boot_id: Option<String>,
        /// How the open turn ended, for a move that ends it.
        #[arg(long)]
        exit: Option<String>,
        #[arg(long, value_name = "ID")]
        harness_session: Option<String>,
        /// Why the harness session was replaced or cleared.
        #[arg(long, value_name = "REASON")]
        harness_session_reason: Option<String>,
        /// Clear the harness session, with --harness-session-reason;
        /// leaving --harness-session out keeps the old one.
        #[arg(long)]
        clear_harness_session: bool,
        #[arg(long, value_name = "PATH")]
        cwd: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long, value_name = "SHA")]
        head: Option<String>,
        /// Clear any pending durable boot disposition in the same transaction.
        #[arg(long)]
        clear_boot_disposition: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Note that a running turn gave output (written at most once a
    /// minute), and renew the leases of the queue claims its session holds.
    /// An external session that isn't running only renews, with no --turn.
    #[command(after_help = examples!(
        "session touch <session-id> --turn 2 --incarnation 3",
        "session touch <session-id>"
    ))]
    Touch {
        /// The session's id.
        session: String,
        #[arg(long, value_name = "N")]
        turn: Option<String>,
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl SessionCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::List { .. } => "session.list",
            Self::Show { .. } => "session.show",
            Self::Turns { .. } => "session.turns",
            Self::Events { .. } => "session.events",
            Self::Boot { .. } => "session.boot",
            Self::ClearBootDisposition { .. } => "session.clear-boot-disposition",
            Self::Open { .. } => "session.open",
            Self::Transition { .. } => "session.transition",
            Self::Touch { .. } => "session.touch",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            Self::List { json, .. }
            | Self::Show { json, .. }
            | Self::Turns { json, .. }
            | Self::Events { json, .. }
            | Self::Boot { json, .. }
            | Self::ClearBootDisposition { json, .. }
            | Self::Open { json, .. }
            | Self::Transition { json, .. }
            | Self::Touch { json, .. } => *json,
        }
    }
}

fn line(s: &mdkg_api::session::SessionData) -> String {
    let mut text = format!("{} {} {} [{}]", s.session, s.kind, s.state, s.owner);
    if let Some(r) = &s.reason {
        text.push_str(&format!(" ({r})"));
    }
    if let Some(cause) = &s.abandonment_cause {
        text.push_str(&format!(" cause {cause}"));
    }
    if let Some(t) = &s.task {
        text.push_str(&format!(" {t}"));
    }
    if let Some(l) = &s.lane {
        text.push_str(&format!(" lane {l}"));
    }
    if let Some(p) = s.process.as_ref().and_then(|p| p.pid) {
        text.push_str(&format!(" pid {p}"));
    }
    text
}

fn print_list(d: &ListData) {
    if d.sessions.is_empty() {
        println!("no sessions");
    }
    for s in &d.sessions {
        println!("{}", line(s));
    }
    let (running, unresolved) = d.counts();
    println!("total: {running} running, {unresolved} unresolved");
}

fn print_show(d: &ShowData) {
    println!("{}", line(&d.session));
    for t in &d.turns {
        let end = t
            .exit
            .as_deref()
            .map_or_else(|| "open".to_string(), |e| format!("ended {e}"));
        println!("  turn {} (incarnation {}) {end}", t.turn, t.incarnation);
    }
}

fn print_next(cursor: Option<&str>, more: bool) {
    if let Some(c) = cursor {
        let more = if more { " (more follow)" } else { "" };
        println!("next: --after {c}{more}");
    }
}

fn print_turns(d: &TurnsData) {
    if d.turns.is_empty() {
        println!("no turns");
    }
    for t in &d.turns {
        let t = &t.turn;
        let end = t
            .exit
            .as_deref()
            .map_or_else(|| "open".to_string(), |e| format!("ended {e}"));
        println!("turn {} (incarnation {}) {end}", t.turn, t.incarnation);
    }
    print_next(d.cursor.as_deref(), d.more);
}

fn print_events(d: &EventsData) {
    if d.events.is_empty() {
        println!("no events");
    }
    for e in &d.events {
        println!("{} {} {}", e.time, e.kind, e.actor);
    }
    print_next(d.cursor.as_deref(), d.more);
}

fn print_boot(d: &BootData) {
    println!("incarnation {}", d.incarnation);
    for s in &d.settled {
        println!("interrupted {} ({}, was {})", s.session, s.reason, s.from);
    }
    for disp in &d.dispositions {
        println!("disposition {} {}", disp.session, disp.disposition);
    }
}

fn print_clear_boot_disposition(d: &ClearBootDispositionData) {
    println!(
        "{} {}",
        d.session,
        if d.cleared { "cleared" } else { "unchanged" }
    );
}

fn print_moved(d: &MovedData) {
    let replay = if d.replayed { " (replayed)" } else { "" };
    println!("{}{replay}", line(&d.session));
}

fn print_touch(d: &TouchData) {
    println!("{}", if d.written { "noted" } else { "unchanged" });
    if d.renewed > 0 {
        println!("renewed {} queue claim lease(s)", d.renewed);
    }
}

/// Runs a moved `session` command through the registry's operation.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    command: &SessionCommand,
) -> u8 {
    use crate::dispatch::run_as;
    match command {
        SessionCommand::List { .. } => run_as::<
            mdkg_api::session::ListRequest,
            mdkg_api::session::ListData,
        >(op, matches, global, print_list),
        SessionCommand::Show { .. } => run_as::<
            mdkg_api::session::ShowRequest,
            mdkg_api::session::ShowData,
        >(op, matches, global, print_show),
        SessionCommand::Turns { .. } => run_as::<
            mdkg_api::session::PageRequest,
            mdkg_api::session::TurnsData,
        >(op, matches, global, print_turns),
        SessionCommand::Events { .. } => run_as::<
            mdkg_api::session::PageRequest,
            mdkg_api::session::EventsData,
        >(op, matches, global, print_events),
        SessionCommand::Boot { .. } => run_as::<
            mdkg_api::session::BootRequest,
            mdkg_api::session::BootData,
        >(op, matches, global, print_boot),
        SessionCommand::ClearBootDisposition { .. } => {
            run_as::<
                mdkg_api::session::ClearBootDispositionRequest,
                mdkg_api::session::ClearBootDispositionData,
            >(op, matches, global, print_clear_boot_disposition)
        }
        SessionCommand::Open { .. } => run_as::<
            mdkg_api::session::OpenRequest,
            mdkg_api::session::MovedData,
        >(op, matches, global, print_moved),
        SessionCommand::Transition { .. } => run_as::<
            mdkg_api::session::TransitionRequest,
            mdkg_api::session::MovedData,
        >(op, matches, global, print_moved),
        SessionCommand::Touch { .. } => run_as::<
            mdkg_api::session::TouchRequest,
            mdkg_api::session::TouchData,
        >(op, matches, global, print_touch),
    }
}

/// The moved command reached its old arm: main dispatches it first, so
/// this never runs; it answers rather than panics.
pub(crate) fn moved_elsewhere(command: &SessionCommand) -> u8 {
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
