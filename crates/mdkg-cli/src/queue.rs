//! `mdkg queue`: its arguments and text. The operations are
//! `mdkg_api::queue`.

use clap::Subcommand;

pub use mdkg_api::queue::{ClaimData, DueData, ListData, MovedData, ShowData, SummaryData};

use crate::output;

#[derive(Debug, Subcommand)]
pub enum QueueCommand {
    /// List the graph's queue items.
    #[command(after_help = examples!(
        "queue list --pending",
        "queue list --state open --agent <agent> --json",
        "queue list --subject task-<uuid> --limit 20"
    ))]
    List {
        /// Only items in these states (comma-separated): open, claimed,
        /// done, cancelled.
        #[arg(long, value_delimiter = ',', value_name = "STATE")]
        state: Vec<String>,
        /// Only open or claimed items.
        #[arg(long)]
        pending: bool,
        /// Only items for this agent.
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        class: Option<String>,
        #[arg(long)]
        handler: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// Only items about this subject.
        #[arg(long)]
        subject: Option<String>,
        /// How many at most (1 to 1000; 100 by default).
        #[arg(long, value_name = "N")]
        limit: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one queue item.
    #[command(after_help = examples!("queue show <item-id> --json"))]
    Show {
        /// The item's id.
        item: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Each agent's claimable and in-flight work.
    #[command(after_help = examples!("queue summary", "queue summary --agent <agent> --json"))]
    Summary {
        /// Only this agent.
        #[arg(long)]
        agent: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Earliest-due claimable item matching optional handlers and deadline window.
    #[command(after_help = examples!(
        "queue due --json",
        "queue due --handler turn-resume --due future --json"
    ))]
    Due {
        /// Only items handled by these handlers (comma-separated).
        #[arg(long, value_delimiter = ',', value_name = "HANDLER")]
        handler: Vec<String>,
        /// Deadline window relative to now: any (default), ready (<= now), or
        /// future (> now).
        #[arg(long, value_name = "STATE")]
        due: Option<String>,
        /// Only items with deadline_ms > MS.
        #[arg(long, value_name = "MS")]
        after_ms: Option<String>,
        /// Only items with deadline_ms <= MS.
        #[arg(long, value_name = "MS")]
        until_ms: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Enqueue an item (the same key names the same item).
    #[command(after_help = examples!(
        "queue enqueue --incarnation 3 --key <key> --kind review_requested --class review --subject task-<uuid> --handler rule --agent <agent>"
    ))]
    Enqueue {
        /// The incarnation `session boot` returned.
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        /// The caller's idempotency key.
        #[arg(long)]
        key: String,
        /// What happened, a token the caller's rules name.
        #[arg(long)]
        kind: String,
        /// The class the caller orders and coalesces by.
        #[arg(long)]
        class: String,
        /// 0 (highest) to 9; 2 by default.
        #[arg(long, value_name = "N")]
        priority: Option<String>,
        /// What the item is about: a node, session or message id.
        #[arg(long)]
        subject: String,
        /// What acts on it, a token the caller names.
        #[arg(long)]
        handler: String,
        /// The agent whose pending work it is.
        #[arg(long)]
        agent: Option<String>,
        /// When it is due, in milliseconds since the epoch.
        #[arg(long, value_name = "MS")]
        deadline_ms: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Claim open items, highest first.
    #[command(after_help = examples!(
        "queue claim --incarnation 3 --by <holder> --limit 10 --json",
        "queue claim --incarnation 3 --by <holder> --item <item-id>",
        "queue claim --session <session-id> --by <agent> --lease-ms 600000 --json"
    ))]
    Claim {
        /// The incarnation `session boot` returned (not for an external
        /// session's claim).
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        /// Who claims: the claim's holder when it names no session.
        #[arg(long)]
        by: String,
        /// The session the claim is for, and so its holder.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// An external session's lease, in milliseconds; the graph's
        /// lease time by default. `session touch` renews it.
        #[arg(long, value_name = "MS")]
        lease_ms: Option<String>,
        /// One item by id.
        #[arg(long, value_name = "ID")]
        item: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        class: Option<String>,
        #[arg(long)]
        handler: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// How many at most (1 to 100; 1 by default).
        #[arg(long, value_name = "N")]
        limit: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Complete a claimed item: only its holder may.
    #[command(after_help = examples!(
        "queue complete <item-id> --incarnation 3 --by <holder> --reason routed",
        "queue complete <item-id> --session <session-id>"
    ))]
    Complete {
        /// The item's id.
        item: String,
        /// The incarnation `session boot` returned (not for an external
        /// session).
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        /// Who completes it: a claim made for no session is its `by`'s
        /// (the actor by default).
        #[arg(long)]
        by: Option<String>,
        /// The session completing it: a session's claim is its own.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// A short lowercase token saying why.
        #[arg(long)]
        reason: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel an open or claimed item: a claimed one by its holder, a
    /// person or the service that booted the newest incarnation.
    #[command(after_help = examples!(
        "queue cancel <item-id> --incarnation 3 --reason superseded",
        "queue cancel <item-id> --session <session-id>"
    ))]
    Cancel {
        /// The item's id.
        item: String,
        /// The incarnation `session boot` returned (not for an external
        /// session).
        #[arg(long, value_name = "N")]
        incarnation: Option<String>,
        /// Who cancels it: a claim made for no session is its `by`'s (the
        /// actor by default).
        #[arg(long)]
        by: Option<String>,
        /// The session cancelling it: a session's claim is its own.
        #[arg(long, value_name = "ID")]
        session: Option<String>,
        /// A short lowercase token saying why.
        #[arg(long)]
        reason: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl QueueCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::List { .. } => "queue.list",
            Self::Show { .. } => "queue.show",
            Self::Summary { .. } => "queue.summary",
            Self::Due { .. } => "queue.due",
            Self::Enqueue { .. } => "queue.enqueue",
            Self::Claim { .. } => "queue.claim",
            Self::Complete { .. } => "queue.complete",
            Self::Cancel { .. } => "queue.cancel",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            Self::List { json, .. }
            | Self::Show { json, .. }
            | Self::Summary { json, .. }
            | Self::Due { json, .. }
            | Self::Enqueue { json, .. }
            | Self::Claim { json, .. }
            | Self::Complete { json, .. }
            | Self::Cancel { json, .. } => *json,
        }
    }
}

fn line(i: &mdkg_api::queue::ItemData) -> String {
    let mut text = format!(
        "{} p{} {} {} {} {}",
        i.item, i.priority, i.state, i.kind, i.handler, i.subject
    );
    if let Some(a) = &i.agent {
        text.push_str(&format!(" for {a}"));
    }
    if let Some(by) = &i.claimed_by {
        text.push_str(&format!(" by {by}"));
    }
    if let Some(s) = &i.claim_session {
        text.push_str(&format!(" for session {s}"));
    }
    if let Some(r) = &i.reason {
        text.push_str(&format!(" ({r})"));
    }
    text
}

fn print_list(d: &ListData) {
    if d.items.is_empty() {
        println!("no queue items");
    }
    for i in &d.items {
        println!("{}", line(i));
    }
    if d.truncated {
        println!("(more: raise --limit or narrow the filters)");
    }
}

fn print_show(d: &ShowData) {
    println!("{}", line(&d.item));
}

fn print_summary(d: &SummaryData) {
    if d.agents.is_empty() {
        println!("no queued work");
    }
    for a in &d.agents {
        println!(
            "{}: {} claimable, {} in flight",
            a.agent.as_deref().unwrap_or("(no agent)"),
            a.claimable,
            a.in_flight
        );
    }
}

fn print_due(d: &DueData) {
    match (&d.deadline_ms, &d.item) {
        (Some(ms), Some(item)) => {
            let state = if d.due_now { "ready" } else { "future" };
            println!("due {ms} ({state}) {}", line(item));
        }
        _ => println!("no due items"),
    }
}

fn print_moved(d: &MovedData) {
    let replay = if d.replayed { " (replayed)" } else { "" };
    println!("{}{replay}", line(&d.item));
}

fn print_claim(d: &ClaimData) {
    if d.items.is_empty() {
        println!("nothing to claim");
    }
    for i in &d.items {
        println!("{}", line(i));
    }
}

/// Runs a moved `queue` command through the registry's operation.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    command: &QueueCommand,
) -> u8 {
    use crate::dispatch::run_as;
    match command {
        QueueCommand::List { .. } => run_as::<
            mdkg_api::queue::ListRequest,
            mdkg_api::queue::ListData,
        >(op, matches, global, print_list),
        QueueCommand::Show { .. } => run_as::<
            mdkg_api::queue::ShowRequest,
            mdkg_api::queue::ShowData,
        >(op, matches, global, print_show),
        QueueCommand::Summary { .. } => run_as::<
            mdkg_api::queue::SummaryRequest,
            mdkg_api::queue::SummaryData,
        >(op, matches, global, print_summary),
        QueueCommand::Due { .. } => {
            run_as::<mdkg_api::queue::DueRequest, mdkg_api::queue::DueData>(
                op, matches, global, print_due,
            )
        }
        QueueCommand::Enqueue { .. } => run_as::<
            mdkg_api::queue::EnqueueRequest,
            mdkg_api::queue::MovedData,
        >(op, matches, global, print_moved),
        QueueCommand::Claim { .. } => run_as::<
            mdkg_api::queue::ClaimRequest,
            mdkg_api::queue::ClaimData,
        >(op, matches, global, print_claim),
        QueueCommand::Complete { .. } => run_as::<
            mdkg_api::queue::EndRequest,
            mdkg_api::queue::MovedData,
        >(op, matches, global, print_moved),
        QueueCommand::Cancel { .. } => run_as::<
            mdkg_api::queue::EndRequest,
            mdkg_api::queue::MovedData,
        >(op, matches, global, print_moved),
    }
}

/// The moved command reached its old arm: main dispatches it first, so
/// this never runs; it answers rather than panics.
pub(crate) fn moved_elsewhere(command: &QueueCommand) -> u8 {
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
