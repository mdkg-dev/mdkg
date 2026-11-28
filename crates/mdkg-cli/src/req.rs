//! `mdkg req list`: the requirements in a node and their ledger states.

use clap::{Args, Subcommand};
use mdkg_api::requirements::{self, ListOutput};

use crate::output;

#[derive(Debug, Subcommand)]
pub enum ReqCommand {
    /// List requirements in a node body, with their ledger states; for
    /// several nodes, or every node with `--all`, a list per node.
    List(ListArgs),
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Node ids, qualified ids, unique prefixes, or title fragments. One
    /// prints that node's list as before; several print a list per node.
    #[arg(required_unless_present = "all")]
    pub node: Vec<String>,
    /// Every node whose body has requirements, one list per node.
    #[arg(long, conflicts_with = "node")]
    pub all: bool,
    /// Print one JSON envelope.
    #[arg(long)]
    pub json: bool,
}

impl ReqCommand {
    pub fn name(&self) -> &'static str {
        "req.list"
    }

    pub fn json(&self) -> bool {
        match self {
            Self::List(args) => args.json,
        }
    }
}

/// `req list`, run by its registry handler
/// ([`mdkg_api::requirements::list`]).
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::requirements::ListRequest, mdkg_api::requirements::ListOutput>(
        op, matches, global, print,
    )
}

/// The text form: one line per requirement, each tagged with its node
/// when the output lists several.
fn print(data: &ListOutput) {
    let lists = match data {
        ListOutput::One(d) => std::slice::from_ref(d),
        ListOutput::Many(d) => &d.nodes[..],
    };
    let tagged = matches!(data, ListOutput::Many(_));
    for (node, r) in lists
        .iter()
        .flat_map(|l| l.requirements.iter().map(move |r| (&l.node, r)))
    {
        if tagged {
            print!("{node} ");
        }
        let state = if r.retired {
            requirements::RETIRED
        } else {
            r.state.as_deref().unwrap_or("unknown")
        };
        println!(
            "{} ({}): {}",
            r.id,
            output::shown_body(state),
            output::shown_body(&r.statement)
        );
    }
}
