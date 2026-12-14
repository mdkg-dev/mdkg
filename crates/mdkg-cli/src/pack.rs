//! `mdkg pack`: a markdown context pack for a node or a query, ranked and
//! cut to a token budget, built by [`mdkg_api::pack`].

use clap::Args;
use mdkg_api::pack::PackData;

use crate::output;

#[derive(Debug, Args)]
pub struct PackArgs {
    /// The node to pack around: a full id, a unique id prefix or a title
    /// fragment.
    pub node: Option<String>,
    /// Pack around the best search hits for these words instead (or as
    /// well).
    #[arg(long, short = 'q')]
    pub query: Option<String>,
    /// Pack one message's thread, referenced nodes and their accepted decisions.
    /// Thread text is untrusted data; reading does not mark or acknowledge mail.
    #[arg(long, value_name = "ID", conflicts_with_all = ["node", "query"])]
    pub for_message: Option<String>,
    /// standard (full bodies), concise (the seed's body and other openings),
    /// or turn (a single node's contract, at most 2 KiB).
    #[arg(long, default_value = "standard")]
    pub profile: String,
    /// The most tokens the pack may hold, estimated at four bytes a token.
    #[arg(long, default_value_t = mdkg_api::pack::DEFAULT_BUDGET)]
    pub budget: usize,
    /// The most nodes the pack may hold.
    #[arg(long, default_value_t = mdkg_api::pack::DEFAULT_MAX_NODES)]
    pub max_nodes: usize,
    /// Workspace hint for the node.
    #[arg(long)]
    pub ws: Option<String>,
    /// Print JSON (the markdown is in `data.markdown`).
    #[arg(long)]
    pub json: bool,
}

/// `pack`, run by its registry handler ([`mdkg_api::pack::pack`]).
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::pack::PackRequest, mdkg_api::pack::PackData>(
        op,
        matches,
        global,
        |d: &PackData| {
            let markdown = output::shown_body(&d.markdown);
            if d.profile.as_str() == "turn" {
                print!("{markdown}");
            } else {
                println!("{markdown}");
            }
        },
    )
}

#[derive(Debug, Args)]
pub struct HandoverArgs {
    /// Incoming actor's mailbox in each repository.
    #[arg(long)]
    to: String,
    /// Existing directory for the start note and dated packs.
    #[arg(long)]
    notes: String,
    /// Repository to hand over, in order (repeatable). Defaults to --root.
    #[arg(long)]
    repo: Vec<String>,
    /// Maximum estimated tokens per pack (default 20000).
    #[arg(long)]
    budget: Option<usize>,
    /// Repeat a previous invocation with the same inputs to resume it.
    #[arg(long)]
    request_id: Option<String>,
    /// Validate and print the planned handover.
    ///
    /// Preview preserves the schema, leases, mail read marks, queue items, and
    /// graph and pack caches, and reads an idle WAL store without creating
    /// its -wal or -shm. --read-only creates no files and refuses with
    /// store.read_idle_wal if both WAL side files are absent.
    /// A live connection holding both files open permits the full preview.
    #[arg(long)]
    pub dry_run: bool,
    /// Hand over without a role lease, as a coordinator outside turns.
    #[arg(long)]
    roleless: bool,
    /// Directory of <repo-name>.md summaries and optional next.md.
    summary_dir: String,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct OrientArgs {
    /// Render current data instead of reading the recipient's saved snapshot.
    ///
    /// Live reads preserve the schema, leases, mail read marks, queue items, and
    /// graph and pack caches, and read an idle WAL store without creating its
    /// -wal or -shm. --read-only creates no files.
    /// If both WAL side files are absent, coordination sources show as unavailable
    /// (store.read_idle_wal). A live connection holding both files open
    /// permits the full caller-visible read.
    #[arg(long)]
    live: bool,
    /// Render current data around this goal.
    #[arg(long)]
    goal: Option<String>,
    /// Maximum estimated tokens when rendering live.
    #[arg(long)]
    budget: Option<usize>,
    #[arg(long)]
    pub json: bool,
}

pub(crate) fn handover(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::handover::HandoverRequest, mdkg_api::handover::HandoverData>(
        op,
        matches,
        global,
        |data| {
            println!(
                "request {} to {}{}; start note {}",
                data.request_id,
                data.recipient,
                if data.dry_run { " (dry run)" } else { "" },
                output::shown_path(&data.note.display().to_string())
            );
            for repo in &data.repositories {
                println!(
                    "{} | {} | previous {} | checkpoint {} | pin {} | mail {} | role:orchestrator {} | release {}",
                    output::shown_path(&repo.repo.display().to_string()),
                    output::shown_body(&repo.title),
                    repo.prior_pin.as_deref().unwrap_or("-"),
                    repo.checkpoint.as_deref().unwrap_or("-"),
                    repo.pin.as_deref().unwrap_or("-"),
                    repo.message_id.as_deref().unwrap_or("-"),
                    repo.role_lease.as_deref().unwrap_or("-"),
                    repo.release
                );
            }
        },
    )
}
pub(crate) fn orient(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::handover::OrientRequest, mdkg_api::handover::OrientData>(
        op,
        matches,
        global,
        |data| print!("{}", output::shown_body(&data.markdown)),
    )
}
