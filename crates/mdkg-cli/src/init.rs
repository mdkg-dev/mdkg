//! `mdkg init`'s flags, prompt and text, over [`mdkg_api::init`], which
//! starts the graph.

use std::io::{IsTerminal, Write};

use clap::{Args, ValueEnum};
use mdkg_api::GraphError;
use mdkg_api::init::{FileAction, InitData, InitRequest, Work};
use mdkg_format::Code;

use crate::output::{self, Report};
use crate::run::SetupArg;

/// Clap's local wrapper over the kernel's work locations (no value set of
/// its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArg(pub Work);

impl ValueEnum for WorkArg {
    fn value_variants<'a>() -> &'a [Self] {
        const ALL: [WorkArg; 2] = [WorkArg(Work::ALL[0]), WorkArg(Work::ALL[1])];
        &ALL
    }
    fn to_possible_value(&self) -> Option<clap::builder::PossibleValue> {
        Some(clap::builder::PossibleValue::new(self.0.label()).help(self.0.help()))
    }
}

#[derive(Debug, Clone, Args)]
pub struct InitArgs {
    /// Where work lives: local beside the store (default), or shared in git.
    /// Asked for when run in a terminal.
    #[arg(long, value_enum)]
    pub work: Option<WorkArg>,
    /// Without --work, refuse with init.work_needed (after init's checks,
    /// before it writes) instead of starting local work, so the caller can
    /// ask where work lives and run again with --work. A terminal asks
    /// without it.
    #[arg(long)]
    pub prompt_for_work: bool,
    /// The branch each agent works on; must hold `{agent}` (default
    /// `agent/{agent}`).
    #[arg(long, value_name = "PATTERN")]
    pub branch_pattern: Option<String>,
    /// Each agent's worktree, relative to the main checkout; must hold
    /// `{agent}` (default `.worktrees/{agent}`).
    #[arg(long, value_name = "PATTERN")]
    pub worktree_pattern: Option<String>,
    /// Write the config and setup README, without the mdkg-workflow skill.
    /// Integrations stay opt-in (`install --enable`).
    #[arg(long)]
    pub graph_only: bool,
    /// 0.6.0's spelling of the default (agent setup); kept for one release.
    #[arg(long, hide = true, conflicts_with = "graph_only")]
    pub agent: bool,
    /// Compatibility flag: init always leaves `.gitignore` alone.
    #[arg(long, hide = true)]
    pub no_gitignore: bool,
    /// Show what would change and write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// In ref mode (`mdkg.graph.ref` set), write `.mdkg/` into this
    /// checkout as 0.7.0 did, instead of creating the graph ref.
    #[arg(long)]
    pub in_checkout: bool,
    /// Start a new graph even though a fetched ref (any
    /// `refs/remotes/...` whose tip has a committed `.mdkg/config.json`)
    /// may hold this repository's graph, or git couldn't check. Without
    /// it, init refuses; for a graph it found, it names both ways to get
    /// it: merge the team's default branch (checkout mode) or `install`
    /// (ref mode).
    #[arg(long)]
    pub new_graph: bool,
    /// Start the graph straight on the graph ref (refs/heads/mdkg-graph) in
    /// this setup, as `install --setup` names them: `personal` (the graph
    /// syncs with origin), `professional` (with --graph-remote) or `local`
    /// (no remote). No branch gets a commit and the checkout is unchanged;
    /// nothing is pushed. Refused, before anything is written, when the
    /// clone already has a graph: at the checkout's root (`install --setup`
    /// moves it), staged but missing, nested below the root, in any other
    /// worktree of the clone, on the graph ref, or `mdkg.graph.ref` set
    /// already; and when a fetched branch sits at the setup's own graph
    /// destination.
    #[arg(long, value_enum, value_name = "SETUP", conflicts_with = "in_checkout")]
    pub setup: Option<SetupArg>,
    /// With --setup professional: the graph remote, an existing remote
    /// that shares no URL with another.
    #[arg(long, value_name = "REMOTE", requires = "setup")]
    pub graph_remote: Option<String>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

impl InitArgs {
    /// The request these flags make.
    pub fn request(&self) -> InitRequest {
        InitRequest {
            work: self.work.map(|w| w.0),
            branch_pattern: self.branch_pattern.clone(),
            worktree_pattern: self.worktree_pattern.clone(),
            graph_only: self.graph_only,
            agent: self.agent,
            no_gitignore: self.no_gitignore,
            dry_run: self.dry_run,
            in_checkout: self.in_checkout,
            new_graph: self.new_graph,
            setup: self.setup.map(|s| s.0),
            graph_remote: self.graph_remote.clone(),
            prompt_for_work: self.prompt_for_work,
        }
    }
}

/// `init` through its registry row, in the folder with no graph opened. In
/// a terminal (not with `--json` or `--dry-run`) a request that leaves work
/// out asks to be refused at the point init needs the answer; the question
/// is asked then, and init runs again with it. With `--prompt-for-work`
/// elsewhere, that refusal is the answer.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    args: &InitArgs,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    let json = global.json;
    let mut req = args.request();
    let ask = req.work.is_none() && !args.json && !args.dry_run && interactive();
    req.prompt_for_work |= ask;
    let run = |req: &InitRequest, global| {
        crate::dispatch::body_report(op, crate::dispatch::body_of(req), global)
    };
    let mut report = run(&req, global.clone());
    if ask && report.diagnostics.first().map(|d| d.code) == Some(Code::InitWorkNeeded) {
        report = match ask_work() {
            Ok(work) => {
                req.work = Some(work);
                run(&req, global)
            }
            Err(e) => Report::failed(e),
        };
    }
    crate::dispatch::emit_as(op, "init", json, report, print)
}

fn print(d: &InitData) {
    if d.already {
        // A rerun can still finish or preview a step (the exclusion): its
        // notes say what changed or would.
        let rest = if d.notes.is_empty() {
            "; nothing to do"
        } else {
            ""
        };
        println!(
            "{} already has graph {} ({} work){rest}",
            output::shown_path(&d.root),
            d.graph_id,
            d.work
        );
        for note in &d.notes {
            println!("  {}", output::shown(note));
        }
        return;
    }
    let (wrote, updated) = match (d.dry_run, d.graph_ref.is_some()) {
        (true, false) => ("would write", "would update"),
        (false, false) => ("wrote", "updated"),
        (true, true) => ("would commit", "would commit"),
        (false, true) => ("committed", "committed"),
    };
    for f in &d.changes {
        let verb = match f.action {
            FileAction::Created => wrote,
            FileAction::Updated => updated,
            FileAction::Kept => "kept",
        };
        match &d.graph_ref {
            // A path on the graph ref, not in this checkout.
            Some(r) => println!("{verb} {} to {r}", f.path),
            None => println!("{verb} {}", output::shown_path(&f.path)),
        }
    }
    println!(
        "{} graph {} ({} work: work.location {})",
        if d.dry_run { "would start" } else { "started" },
        d.graph_id,
        d.work,
        d.work_location
    );
    for n in &d.notes {
        println!("note: {}", output::shown_path(n));
    }
    if !d.next.is_empty() {
        println!("next:");
        for n in &d.next {
            println!("  {n}");
        }
    }
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

/// Asks where work lives on the terminal; an empty answer is local.
fn ask_work() -> Result<Work, GraphError> {
    let mut out = std::io::stdout();
    let _ = write!(
        out,
        "Where does work live?\n  local: work stays beside the local coordinator (default)\n  shared: work definitions and final states are committed to git\nWork [local/shared]: "
    );
    let _ = out.flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).map_err(|e| {
        GraphError::failure(Code::IoReadFailed, format!("can't read the answer: {e}"))
    })?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "" | "local" => Ok(Work::Local),
        "shared" => Ok(Work::Shared),
        _ => Err(
            GraphError::usage(Code::UsageInvalidArguments, "work is local or shared")
                .with_hint("run again and answer local or shared, or pass --work local|shared"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed_init(words: &[&str]) -> InitArgs {
        use clap::Parser;
        #[derive(Parser)]
        struct ParserArgs {
            #[command(flatten)]
            init: InitArgs,
        }
        ParserArgs::try_parse_from(std::iter::once("init").chain(words.iter().copied()))
            .expect("valid init arguments")
            .init
    }

    #[test]
    fn work_choices_are_named_and_local_is_the_init_default() {
        use clap::ValueEnum;
        let args = parsed_init(&[]);
        assert_eq!(args.request().work.unwrap_or_default(), Work::Local);
        assert_eq!(
            parsed_init(&["--work", "local"]).request().work,
            Some(Work::Local)
        );
        assert_eq!(
            parsed_init(&["--work", "shared"]).request().work,
            Some(Work::Shared)
        );
        for old in ["b", "c", "none", "definitions", "git"] {
            assert!(WorkArg::from_str(old, false).is_err());
        }
        #[derive(clap::Parser)]
        struct ParserArgs {
            #[command(flatten)]
            init: InitArgs,
        }
        use clap::Parser;
        assert!(ParserArgs::try_parse_from(["init", "--profile", "b"]).is_err());
    }

    #[test]
    fn init_readme_covers_every_projection_with_a_valid_enable_command() {
        use clap::Parser;
        for name in mdkg_session::projection::NAMES {
            assert!(
                mdkg_api::init::INIT_README.contains(&format!("`mdkg install --enable {name}`")),
                "{name}"
            );
            crate::Cli::try_parse_from(["mdkg", "install", "--enable", name])
                .expect("documented projection command");
        }
        for words in [
            vec!["mdkg", "skills", "sync"],
            vec![
                "mdkg",
                "--root",
                ".worktrees/graph",
                "agents",
                "add",
                "worker",
                "--harness",
                "claude",
                "--role",
                "worker",
            ],
            vec!["mdkg", "install"],
            vec![
                "mdkg",
                "--root",
                ".worktrees/graph",
                "agents",
                "up",
                "worker",
            ],
            vec![
                "mdkg",
                "--root",
                ".worktrees/graph",
                "agents",
                "up",
                "worker",
                "--once",
            ],
        ] {
            crate::Cli::try_parse_from(words).expect("documented setup command");
        }
        assert_eq!(mdkg_api::init::INIT_README.matches("```mermaid").count(), 2);
    }
}
