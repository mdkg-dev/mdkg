//! `mdkg skills`: its arguments and text. The operations (list, show
//! and validate the skills in `.mdkg/skills/`, add a shipped one, and sync
//! their mirrors) are `mdkg_api::skills`.

use clap::{Args, Subcommand, ValueEnum};
use mdkg_api::skills::add::SkillAddData;
use mdkg_api::skills::validate::SkillsValidateData;
use mdkg_api::skills::{SKILLS_DIR, SkillShowData, SkillsListData};
use mdkg_session::install::{Action, InstallReport};

use crate::output;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum TagsMode {
    Any,
    All,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Comma-separated tags (such as `stage:plan`).
    #[arg(long, value_delimiter = ',')]
    pub tags: Vec<String>,
    /// Whether skills need any or all of the tags (default any).
    #[arg(long, value_enum)]
    pub tags_mode: Option<TagsMode>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Subcommand)]
pub enum SkillsCommand {
    /// List the skills.
    #[command(after_help = examples!("skills list", "skills list --tags stage:plan --json"))]
    List(ListArgs),
    /// Show one skill: its frontmatter and its SKILL.md body.
    #[command(after_help = examples!("skills show mdkg-workflow", "skills show mdkg-workflow --meta"))]
    Show {
        /// The skill's slug (its folder name).
        slug: String,
        /// Omit the body.
        #[arg(long)]
        meta: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check every skill (or one) and that the mirrors match it.
    #[command(after_help = examples!("skills validate", "skills validate mdkg-workflow --json"))]
    Validate {
        /// Only this skill.
        slug: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a skill the binary ships (`mdkg-workflow` or
    /// `mdkg-capability-advisor`) to `.mdkg/skills/`, and mirror it. In ref
    /// mode it's published on the graph ref, and `install` mirrors it.
    #[command(after_help = examples!("skills add mdkg-workflow", "skills add mdkg-capability-advisor", "skills add mdkg-workflow --replace"))]
    Add {
        /// The shipped skill's slug.
        slug: String,
        /// Replace a copy that differs from what the binary ships (an older
        /// version, or the project's own changes) with the shipped one.
        #[arg(long)]
        replace: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Copy `.mdkg/skills/` into the mirror folders agents read.
    #[command(after_help = examples!("skills sync --dry-run", "skills sync"))]
    Sync {
        /// Show what would change and write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl SkillsCommand {
    pub fn json(&self) -> bool {
        match self {
            SkillsCommand::List(a) => a.json,
            SkillsCommand::Show { json, .. }
            | SkillsCommand::Validate { json, .. }
            | SkillsCommand::Add { json, .. }
            | SkillsCommand::Sync { json, .. } => *json,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            SkillsCommand::List(_) => "skills.list",
            SkillsCommand::Show { .. } => "skills.show",
            SkillsCommand::Validate { .. } => "skills.validate",
            SkillsCommand::Add { .. } => "skills.add",
            SkillsCommand::Sync { .. } => "skills.sync",
        }
    }
}

/// Runs a moved `skills` command through the registry's operation.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    command: &SkillsCommand,
) -> u8 {
    use crate::dispatch::run_decoded as run;
    // Each runs the handler the registry gives the operation, as serve and
    // a linked host do; only the text is the CLI's.
    match command {
        SkillsCommand::List(_) => run(op, matches, global, print_list),
        SkillsCommand::Show { .. } => run(op, matches, global, print_show),
        SkillsCommand::Validate { .. } => run(op, matches, global, print_validate),
        SkillsCommand::Add { .. } => run(op, matches, global, print_add),
        SkillsCommand::Sync { dry_run, .. } => {
            run(op, matches, global, |d| print_sync(d, *dry_run))
        }
    }
}

fn print_list(d: &SkillsListData) {
    if d.skills.is_empty() {
        println!("no skills in {SKILLS_DIR}");
    }
    for s in &d.skills {
        let tags = if s.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", s.tags.join(", "))
        };
        println!(
            "{}{}: {}",
            s.slug,
            output::shown_path(&tags),
            output::shown_path(&s.description)
        );
    }
}

fn print_show(d: &SkillShowData) {
    let s = &d.skill;
    println!("{} ({})", s.slug, s.path);
    match (&d.source.branch, &d.source.commit) {
        (Some(branch), Some(commit)) => println!(
            "source: {}",
            output::shown_path(&format!("the skills committed on {branch} at {commit}"))
        ),
        _ => println!("source: this worktree's files"),
    }
    println!("name: {}", output::shown_path(&s.name));
    println!("description: {}", output::shown_path(&s.description));
    if let Some(v) = &s.version {
        println!("version: {}", output::shown_path(v));
    }
    for (label, items) in [
        ("tags", &s.tags),
        ("authors", &s.authors),
        ("links", &s.links),
    ] {
        if !items.is_empty() {
            println!("{label}: {}", output::shown_path(&items.join(", ")));
        }
    }
    if let Some(body) = &d.body {
        println!();
        print!("{}", output::shown_body(body));
    }
}

fn print_validate(d: &SkillsValidateData) {
    let what = match &d.target {
        Some(t) => format!("{t} (1 skill checked)"),
        None => format!(
            "{} skill{} checked",
            d.checked,
            if d.checked == 1 { "" } else { "s" }
        ),
    };
    if d.errors == 0 {
        println!("skills ok: {what}, {} warning(s)", d.warnings);
    } else {
        println!(
            "skills failed: {what}, {} error(s), {} warning(s)",
            d.errors, d.warnings
        );
    }
}

fn print_sync(d: &InstallReport, dry_run: bool) {
    let changed: Vec<_> = d
        .changes
        .iter()
        .filter(|c| c.action != Action::Unchanged)
        .collect();
    if changed.is_empty() {
        println!("skill mirrors are up to date");
    }
    for c in changed {
        let verb = match c.action {
            Action::Created => "created",
            Action::Updated => "updated",
            Action::Removed => "removed",
            Action::Unchanged => "unchanged",
        };
        println!(
            "{}{verb} {}",
            if dry_run { "would be " } else { "" },
            output::shown_path(&c.path)
        );
    }
    for n in &d.notes {
        println!("note: {}", output::shown_path(n));
    }
}

fn print_add(d: &SkillAddData) {
    println!("{} {}", d.action, output::shown_path(&d.path));
    for c in &d.mirrored {
        println!("mirrored {}", output::shown_path(&c.path));
    }
}
