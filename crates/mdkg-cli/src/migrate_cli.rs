//! Migration's command-line options and text output.

use std::collections::BTreeMap;

use clap::{ArgGroup, Args};
use mdkg_api::migrate::MigrateData;

#[derive(Debug, Args)]
#[command(group(ArgGroup::new("mode").required(true).args(["dry_run", "apply", "rollback", "status"])))]
pub struct MigrateArgs {
    /// Print the plan and its hash; write nothing unless --plan-out is given.
    #[arg(long)]
    pub dry_run: bool,
    /// With --dry-run: export plan.json and any rewrite-refs.patch into a
    /// fresh or empty directory outside the checkout for review; default
    /// writes nothing.
    #[arg(long, value_name = "DIR", requires = "dry_run", conflicts_with_all = ["apply", "rollback", "status", "restore_history"])]
    pub plan_out: Option<std::path::PathBuf>,
    /// Apply the plan with this hash (from --dry-run) in one commit, or
    /// finish one that stopped part way.
    #[arg(long, value_name = "HASH")]
    pub apply: Option<String>,
    /// Revert the migration: the old graph, commit and store come back.
    #[arg(long)]
    pub rollback: bool,
    /// Show how far the last migration got.
    #[arg(long)]
    pub status: bool,
    /// With --apply: also apply the planned patch to AGENTS.md, CLAUDE.md,
    /// skills and scripts (exportable for review via `--dry-run --plan-out`).
    #[arg(long, requires = "apply")]
    pub rewrite_refs: bool,
    /// With --rollback: restore the store even though it changed since the
    /// migration (the changes since are lost).
    #[arg(long, requires = "rollback")]
    pub force: bool,
    /// With --dry-run or --apply: where the work history goes. `git` keeps
    /// checkpoints, finished tests, event logs and progress sections in
    /// git; `store` moves them to the coordinator store's log, as 0.7.0
    /// did. Default: `git` when the graph commits its work (its config's
    /// `work.location`, which is `git` for every 0.6 graph).
    #[arg(long, value_name = "WHERE", value_enum)]
    pub work_history: Option<WorkHistory>,
    /// With --dry-run or --apply: on a graph already migrated, bring back
    /// into git, in one commit, the checkpoints, finished tests and event
    /// logs the migration moved to the store, read from the migration
    /// commit's parent.
    #[arg(long, conflicts_with_all = ["rollback", "status", "work_history", "rewrite_refs"])]
    pub restore_history: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// `--work-history`'s values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum WorkHistory {
    Git,
    Store,
}

/// Text a repository or its config supplies (workspace names and folders,
/// paths, refs), escaped for the terminal.
fn shown(s: &str) -> String {
    crate::output::shown_path(s)
}

/// The report's first lines: plan, stage, base, graph id and commit. A
/// `--status` reads them from the journal, which a worker can edit, so each
/// is escaped.
fn print_head(what: &str, d: &MigrateData) {
    println!("{what} plan {} ({})", shown(&d.plan), shown(&d.stage));
    println!("  base {}, graph_id {}", shown(&d.base), shown(&d.graph_id));
    if let Some(commit) = &d.commit {
        println!("  commit {}", shown(commit));
    }
}

fn print_restore(d: &MigrateData) {
    let Some(r) = &d.restore else { return };
    print_head("restore-history", d);
    if r.migrations.is_empty() {
        println!("  no migration commit on HEAD's history moved anything out of git");
    } else {
        println!(
            "  from the migration commit(s) {}",
            shown(&r.migrations.join(", "))
        );
    }
    println!(
        "  back into git: {} checkpoints and {} finished tests as nodes, {} event logs as they were",
        r.checkpoints, r.check_results, r.event_logs
    );
    for f in &d.files {
        println!("    {}", crate::output::shown_path(&f.path));
    }
    for w in &d.warnings {
        println!(
            "  warning {}: {}",
            w.code,
            crate::output::shown_path(&w.message)
        );
    }
    if d.stage == "planned" && !d.files.is_empty() {
        println!(
            "apply with: {} migrate --restore-history --apply {}",
            crate::BIN,
            shown(&d.plan)
        );
    }
}

pub(crate) fn print(d: &MigrateData) {
    if d.restore.is_some() {
        return print_restore(d);
    }
    let c = &d.counts;
    print_head("migrate", d);
    println!(
        "  nodes: {} keep their place with new ids ({} loops, archives and agent workflow \
         nodes kept as plain nodes)",
        c.nodes, c.tier_c
    );
    if d.workspaces.len() > 1 {
        let listed: Vec<String> = d
            .workspaces
            .iter()
            .map(|w| {
                format!(
                    "{} ({}, {} nodes)",
                    shown(&w.alias),
                    shown(&w.folder),
                    w.nodes
                )
            })
            .collect();
        println!("  workspaces, each kept in place: {}", listed.join(", "));
    }
    let why = if d.work_history_reason.is_empty() {
        String::new()
    } else {
        format!(" ({})", shown(&d.work_history_reason))
    };
    if d.work_history == "git" {
        println!(
            "  work history: stays in git{why}: {} checkpoints and finished tests stay \
             nodes; progress sections and event logs stay as they are",
            c.kept_in_git
        );
    } else {
        println!("  work history: moves to the coordinator store's log, out of git{why}");
    }
    if let Some(a) = &d.against {
        println!(
            "  against {} ({}, migrated in {}): this branch forked at {}",
            shown(&a.reference),
            shown(&a.tip),
            shown(&a.migration),
            shown(&a.fork)
        );
        println!(
            "    {} graph files it hasn't changed since come out as main has them, and {} \
             nodes main made since are added; {} nodes it changed that were there at the \
             fork keep main's ids; the rest are its own. Records main's migration moved to \
             the log are imported here too, once. Merge main after this: only the branch's \
             own edits can conflict",
            a.adopted, a.added, a.shared
        );
    }
    println!(
        "  to the log: {} records ({} checkpoints, {} check results, {} legacy events, {} review records)",
        c.records, c.checkpoints, c.check_results, c.legacy_events, c.review_records
    );
    println!(
        "  files: {} rewritten, {} deleted; patch outside the graph: {} file(s)",
        c.files_written, c.files_deleted, c.patch_files
    );
    let mut by_code: BTreeMap<&str, usize> = BTreeMap::new();
    for w in &d.warnings {
        *by_code.entry(w.code.as_str()).or_default() += 1;
    }
    for (code, n) in by_code {
        println!("  warning {code}: {n}");
    }
    // A kept graph may hold someone's edit: each one is named.
    for w in d
        .warnings
        .iter()
        .filter(|w| w.code == "migrate.rejected_kept")
    {
        println!("    {}", crate::output::shown_path(&w.message));
    }
    // Key conversions change what a node holds: each one is listed.
    for w in d
        .warnings
        .iter()
        .filter(|w| w.code == "migrate.key_converted")
    {
        println!("    {}", crate::output::shown_path(&w.message));
    }
    // Tasks that will fail destination validation: each affected path and fix is listed.
    for w in d
        .warnings
        .iter()
        .filter(|w| w.code == "migrate.task_validation")
    {
        println!("    {}", crate::output::shown_path(&w.message));
    }
    if let Some(f) = &d.plan_file {
        println!("  full plan: {}", shown(f));
    }
    if let Some(f) = &d.patch_file {
        println!("  patch: {}", shown(f));
    }
    if let Some(b) = &d.backups {
        if let Some(t) = &b.tag {
            println!("  backup tag: {}", shown(t));
        }
        if let Some(s) = &b.store_snapshot {
            println!("  backup store: {}", shown(s));
        }
        println!("  backup graph: {}", shown(&b.graph_copy));
    }
    if d.stage == "planned" {
        println!(
            "apply with: {} migrate --apply {}{}",
            crate::BIN,
            shown(&d.plan),
            history_flag(d)
        );
    }
}

/// The options an apply of this plan needs: none for the defaults.
fn history_flag(d: &MigrateData) -> String {
    let mut flags = String::new();
    if d.work_history_reason == "chosen with --work-history" {
        flags.push_str(&format!(" --work-history {}", shown(&d.work_history)));
    }
    flags
}

/// Debug-build integration tests drive faults through the CLI's environment.
pub(crate) fn host_inputs(inputs: &mut mdkg_api::CallInputs) {
    inputs.migration_projections = Some(mdkg_run::projection::upgraded);
    if !cfg!(debug_assertions) {
        return;
    }
    let faults = &mut inputs.migration_faults;
    let flag = |key| std::env::var_os(key).is_some();
    faults.crash = Some(|| std::process::exit(86));
    faults.after_stage = std::env::var("MDKG_MIGRATE_CRASH_AFTER").ok();
    faults.after_swaps = std::env::var("MDKG_MIGRATE_CRASH_AFTER_SWAPS").ok();
    faults.race_file = std::env::var("MDKG_MIGRATE_RACE_FILE")
        .ok()
        .zip(std::env::var("MDKG_MIGRATE_RACE_TEXT").ok());
    faults.race_index = std::env::var("MDKG_MIGRATE_RACE_INDEX").ok();
    faults.race_unmerged = std::env::var("MDKG_MIGRATE_RACE_UNMERGED").ok();
    faults.break_staged = flag("MDKG_MIGRATE_BREAK_STAGED");
    faults.race_graph = std::env::var("MDKG_MIGRATE_RACE_GRAPH").ok();
    faults.in_swap_back = flag("MDKG_MIGRATE_CRASH_IN_SWAP_BACK");
    faults.after_keep = flag("MDKG_MIGRATE_CRASH_AFTER_KEEP");
    faults.race_store = flag("MDKG_MIGRATE_RACE_STORE");
    faults.restore_mid_file = flag("MDKG_MIGRATE_RESTORE_CRASH_MID_FILE");
    faults.restore_after_writes = std::env::var("MDKG_MIGRATE_RESTORE_CRASH_AFTER_WRITES").ok();
    faults.restore_fail_index = flag("MDKG_MIGRATE_RESTORE_FAIL_INDEX");
    faults.skip_mode = std::env::var("MDKG_MIGRATE_SKIP_MODE").ok();
}
