//! The CLI arguments and text output for configuration operations.

use std::path::PathBuf;

use clap::Subcommand;
use mdkg_api::config::ShowData;

use crate::output;

pub(crate) use mdkg_api::redact::display_text;

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Show merged settings and each value's source, without changing files.
    #[command(after_help = examples!("config show", "config show --effective --json"))]
    Show {
        /// Show the effective view (also the default without this flag).
        #[arg(long)]
        effective: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show what the settings describe, never their values: the graph id,
    /// format version, workspace and subgraph aliases, agent names with the
    /// layers that define them, and where each layer was read from.
    ///
    /// Reads what `config show` reads, without changing files or opening
    /// the coordinator for writing. A name that looks like a credential is
    /// shown as `[redacted key <n>]`.
    #[command(after_help = examples!("config metadata", "config metadata --json"))]
    Metadata {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Change one key of the committed project config: in ref mode a
    /// commit on the graph ref, in checkout mode a commit of
    /// `.mdkg/config.json` where the committed config is read.
    ///
    /// The value is JSON (a bare word is taken as a string). The key must
    /// be one this build knows, and the changed config must pass the rules
    /// `doctor` and `validate` apply, or nothing changes.
    #[command(after_help = examples!(
        "config set coordination.messages.ack_grace_days 0",
        "config set coordination.leases.default '\"shared\"' --dry-run",
        "config set /coordination/messages/retention '\"durable\"' --json"
    ))]
    Set {
        /// A dotted path (`coordination.messages.ack_grace_days`) or a JSON
        /// pointer (`/coordination/messages/ack_grace_days`).
        key: String,
        /// The new value, as JSON (a negative number is a value, not a flag).
        #[arg(allow_hyphen_values = true)]
        value: String,
        /// Show the change, without claiming, writing or committing.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove one key from the committed project config, so its default
    /// applies; committed as `config set` commits.
    #[command(after_help = examples!(
        "config unset coordination.messages.ack_grace_days",
        "config unset coordination.messages.ack_grace_days --dry-run --json"
    ))]
    Unset {
        /// A dotted path or a JSON pointer.
        key: String,
        /// Show the change, without claiming, writing or committing.
        #[arg(long)]
        dry_run: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl ConfigCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Show { .. } => "config.show",
            Self::Metadata { .. } => "config.metadata",
            Self::Set { .. } => "config.set",
            Self::Unset { .. } => "config.unset",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Show { json, .. }
            | Self::Metadata { json }
            | Self::Set { json, .. }
            | Self::Unset { json, .. } => *json,
        }
    }

    /// Whether it writes the graph (main's checkout-mode writer gate).
    pub fn writes_graph(&self) -> bool {
        matches!(
            self,
            Self::Set { dry_run: false, .. } | Self::Unset { dry_run: false, .. }
        )
    }
}

/// This process's environment, as the kernel's settings reads and store
/// check take it: the interface reads the environment, never the kernel.
pub(crate) fn caller_env() -> mdkg_api::config::CallerEnv {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    mdkg_api::config::CallerEnv {
        home: var("HOME"),
        // Set only where the lease-authority lookup runs.
        account_home: None,
        xdg_config_home: var("XDG_CONFIG_HOME"),
        git_dir: var("GIT_DIR"),
        git_common_dir: var("GIT_COMMON_DIR"),
        cwd: std::env::current_dir().ok(),
        git_location_vars: mdkg_api::config::GIT_LOCATION_VARS
            .into_iter()
            .filter(|v| std::env::var_os(v).is_some())
            .collect(),
        main_ref: std::env::var(mdkg_git::MAIN_REF_ENV).ok(),
        shape_entry_limit: std::env::var("MDKG_SHAPE_ENTRY_LIMIT").ok(),
        child: mdkg_session::env::Source::Process,
        projection_rebuild_ms: std::env::var(mdkg_api::config::PROJECTION_REBUILD_BUDGET_ENV).ok(),
        session: std::env::var(mdkg_ops::caller::SESSION_ENV)
            .ok()
            .filter(|s| !s.trim().is_empty()),
    }
}

fn print_metadata(data: &mdkg_api::config::MetadataData) {
    let or_none = |v: &Option<String>| v.as_deref().map_or("none", |s| s).to_owned();
    println!("graph id: {}", or_none(&data.graph_id));
    println!("format version: {}", or_none(&data.format_version));
    println!(
        "defaults version: {}",
        output::shown(&data.defaults_version)
    );
    let list = |names: &[String]| {
        if names.is_empty() {
            "none".to_owned()
        } else {
            output::shown(&names.join(", "))
        }
    };
    println!("workspaces: {}", list(&data.workspaces));
    println!("subgraphs: {}", list(&data.subgraphs));
    println!(
        "sources: {}",
        output::shown(&serde_json::to_string(&data.sources).expect("source paths"))
    );
    if let Some(graph) = &data.graph {
        println!(
            "graph: {}",
            output::shown(&serde_json::to_string(graph).expect("graph"))
        );
    }
    for agent in &data.agents {
        let layers = agent
            .layers
            .iter()
            .map(|l| serde_json::to_value(l).expect("layer"))
            .filter_map(|l| l.as_str().map(str::to_owned))
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "agent {}: defined in {}{} (layers: {})",
            output::shown(&agent.name),
            serde_json::to_value(agent.defined_in)
                .expect("layer")
                .as_str()
                .unwrap_or_default(),
            if agent.file_backed { ", file" } else { "" },
            layers
        );
    }
}

/// The registered config operations, with their CLI text printers.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    use crate::dispatch::run_decoded;
    match op.name {
        "config.metadata" => run_decoded(op, matches, global, print_metadata),
        "config.set" | "config.unset" => run_decoded(op, matches, global, print_set),
        "config.show" => run_decoded(op, matches, global, print_show),
        _ => unreachable!("config operation has no CLI printer"),
    }
}

/// A config change as text: its diff, then what became of it.
fn print_set(data: &mdkg_api::config::set::SetData) {
    print!("{}", output::shown_body(&data.diff));
    let what = match (&data.commit, data.dry_run, data.changed) {
        (_, true, true) => "would change".to_owned(),
        (_, _, false) => "unchanged".to_owned(),
        (Some(commit), _, _) => format!("committed {commit}"),
        (None, _, _) => "changed".to_owned(),
    };
    let on = data
        .graph_ref
        .as_deref()
        .map(|r| format!(" on {}", output::shown(r)))
        .unwrap_or_default();
    println!("{}: {what}{on}", output::shown(&data.key));
}

fn print_show(data: &ShowData) {
    println!(
        "defaults version: {}",
        output::shown(&data.defaults_version)
    );
    println!(
        "sources: {}",
        output::shown(&serde_json::to_string(&data.sources).expect("source paths"))
    );
    if let Some(graph) = &data.graph {
        println!(
            "graph: {}",
            output::shown(&serde_json::to_string(graph).expect("graph"))
        );
    }
    for (pointer, origin) in &data.origins {
        let value = data.values.pointer(pointer).expect("origin names a leaf");
        println!(
            "{} = {} ({})",
            output::shown(&serde_json::to_string(pointer).expect("string")),
            output::shown(&value.to_string()),
            output::shown(&serde_json::to_string(origin).expect("origin"))
        );
    }
    for warning in &data.warnings {
        eprintln!(
            "warning: {}",
            output::shown(&serde_json::to_string(warning).expect("string"))
        );
    }
}
