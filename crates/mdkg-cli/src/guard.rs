//! `guard`'s text: the operation is `mdkg_api::guard::guard`
//! (`guard.check`), a folder operation run through the registry's
//! dispatcher. It checks the repository's architecture rules against the
//! baselines its guard.toml names.

use std::path::PathBuf;

use mdkg_api::guard::GuardData;

/// `guard`'s arguments. The dispatcher reads them from the parsed
/// matches by their long names, as the op's request.
#[derive(Debug, clap::Args)]
pub(crate) struct GuardArgs {
    /// A measurement for git-spawn-budgets: a JSON object of each
    /// command's git process count. Without one, only that check's
    /// baseline is read.
    #[arg(long)]
    measured: Option<PathBuf>,
    /// Current workspace JSON from cargo metadata --no-deps --format-version 1.
    /// Without this file, only the layer policy is checked.
    #[arg(long, value_name = "FILE")]
    cargo_metadata: Option<PathBuf>,
    /// Reject baseline growth since REF unless the branch's own commits (those
    /// neither REF nor the main ref reaches) have a DECISION: line naming its
    /// kind: owner, expiry, split, count or script-files. Growth main already has
    /// isn't the branch's. Use the branch's cut point or the main it last merged: over a
    /// range crossing other tasks' landings, approvals apply across the range.
    #[arg(long, value_name = "REF")]
    base: Option<String>,
    /// Output of cargo clippy --workspace --all-targets --message-format=json
    /// for clippy-lints, run with -W for each lint it lists, whose counts it
    /// reports. Without this file, only that check's baseline is read.
    #[arg(long, value_name = "FILE")]
    clippy: Option<PathBuf>,
    /// Print JSON.
    #[arg(long)]
    pub(crate) json: bool,
}

/// `guard`, through the registry's dispatcher, printing its text.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::guard::GuardRequest, mdkg_api::guard::GuardData>(
        op, matches, global, print,
    )
}

fn print(d: &GuardData) {
    for c in &d.checks {
        // Each violation is a diagnostic, printed after this.
        println!(
            "{}: {} ({})",
            c.name,
            c.status.replace('_', " "),
            c.baseline
        );
        for (name, n) in &c.counts {
            println!("  {name}: {n}");
        }
    }
    if let Some(base) = &d.base {
        match &base.main {
            Some(main) => println!(
                "base {}: main {} at {main}; {} approving commit(s), {} credited",
                base.commit,
                base.main_ref,
                base.approving.len(),
                base.credited.len()
            ),
            None => println!(
                "base {}: {} names no commit, so approvals come from HEAD's first-parent \
                 commits and nothing is credited; {} approving commit(s)",
                base.commit,
                base.main_ref,
                base.approving.len()
            ),
        }
    }
    println!("{} violation(s)", d.violations);
}
