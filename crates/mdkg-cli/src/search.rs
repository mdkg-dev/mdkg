//! `mdkg search`: full-text search over the derived index, ranked by BM25.
//!
//! Every word must match the start of a word in a node's id, title, fields
//! or body. Filters are `list`'s, plus `--owners`, applied to the effective
//! status as `list` applies them.

use clap::Args;
use mdkg_api::search::SearchData;
use serde_json::Value;

use crate::FilterArgs;
use crate::output;
use crate::read;

#[derive(Debug, Args)]
pub struct SearchArgs {
    /// Words; every word must match. Unquoted words are joined.
    #[arg(required = true, num_args = 1..)]
    pub query: Vec<String>,
    #[command(flatten)]
    pub filters: FilterArgs,
    /// Comma-separated owners; nodes with any of them match.
    #[arg(long, value_delimiter = ',')]
    pub owners: Vec<String>,
    /// Maximum results (default 50).
    #[arg(long, allow_negative_numbers = true)]
    pub limit: Option<i64>,
}

/// `search`, run by its registry handler ([`mdkg_api::search::search`]).
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::search::SearchRequest, mdkg_api::search::SearchData>(
        op, matches, global, print,
    )
}

fn print(d: &SearchData) {
    eprintln!("count: {}", d.count);
    if d.nodes.is_empty() {
        eprintln!("note: no nodes matched the query");
    }
    for node in &d.nodes {
        println!("{}", read::card(node));
        // A pointer hit's marker comes before its snippet, so the label
        // travels with the text it labels.
        if let Some(pointer) = node.get("pointer_read") {
            println!("    {}", output::shown_path(&read::pointer_line(pointer)));
        }
        if let Some(s) = node.get("snippet").and_then(Value::as_str) {
            println!("    {}", output::shown_path(s));
        }
    }
    if d.truncated {
        eprintln!("note: showing the best {}; --limit shows more", d.limit);
    }
}
