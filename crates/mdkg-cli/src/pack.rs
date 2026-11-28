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
    /// standard (full bodies) or concise (the seed's full body, openings of
    /// the rest).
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
            println!("{}", output::shown_body(&d.markdown));
        },
    )
}
