//! `export --work`'s text: the operation is `mdkg_api::chain::export_op`
//! (`work.export`), run through the registry's dispatcher.

use mdkg_api::chain::ExportData;

/// `export`, through the registry's dispatcher, printing its text.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::chain::ExportRequest, mdkg_api::chain::ExportData>(
        op, matches, global, print,
    )
}

fn print(d: &ExportData) {
    println!(
        "exported {} records of store {} to {} (head {})",
        d.count, d.store, d.path, d.head
    );
}
