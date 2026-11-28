//! `verify`'s text: the operation is `mdkg_api::chain::verify_op`
//! (`work.verify`), a folder operation run through the registry's
//! dispatcher. It checks a work bundle with no store, or the repository's
//! store, against an anchor's recorded chain commitment.

use mdkg_api::chain::VerifyData;

/// `verify`, through the registry's dispatcher, printing its text.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::chain::VerifyRequest, mdkg_api::chain::VerifyData>(
        op, matches, global, print,
    )
}

fn print(d: &VerifyData) {
    let anchored = d
        .anchored
        .map_or_else(String::new, |s| format!(", anchored at seq {s}"));
    // "verified store <id>" for the store itself, "verified bundle of
    // store <id>" for an export of it.
    let what = if d.source == "store" {
        format!("store {}", d.store)
    } else {
        format!("{} of store {}", d.source, d.store)
    };
    println!(
        "verified {what}: {} records, head {}{anchored}",
        d.count, d.head
    );
}
