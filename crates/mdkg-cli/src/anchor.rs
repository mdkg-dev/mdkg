//! `anchor`'s text: the operation is `mdkg_api::record::anchor::anchor`
//! (`record.anchor`), run through the registry's dispatcher.

use mdkg_api::chain::AnchorData;

/// `anchor`, through the registry's dispatcher, printing its text.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::record::anchor::AnchorRequest, mdkg_api::chain::AnchorData>(
        op, matches, global, print,
    )
}

fn print(d: &AnchorData) {
    let next = if crate::coord::graph_git::bound().is_some() {
        "published on the graph ref"
    } else {
        "commit it"
    };
    println!(
        "anchored store {} at seq {} ({}) in {}; {next}",
        d.store, d.seq, d.head, d.path
    );
    if let Some(c) = &d.checkpoint {
        println!(
            "checkpoint {}: records {} to {}; actors: {} (full list: --json)",
            c.seq,
            c.from,
            c.to,
            actor_counts(&c.actors)
        );
    }
}

/// The checkpoint's actors counted by kind, for the text line.
fn actor_counts(actors: &[String]) -> String {
    mdkg_api::record::anchor::actor_kinds(actors)
        .into_iter()
        .map(|(kind, count)| format!("{kind} {count}"))
        .collect::<Vec<_>>()
        .join(", ")
}
