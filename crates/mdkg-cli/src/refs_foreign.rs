//! `refs --foreign`: its arguments and text. The read is
//! `mdkg_api::foreign`.

use std::path::{Path, PathBuf};

use clap::Args;

pub use mdkg_api::foreign::RefsData;

use crate::output::{self, Report};

#[derive(Debug, Args)]
pub struct RefsArgs {
    /// List graph refs into other graphs (the only listing so far).
    #[arg(long, required = true)]
    pub foreign: bool,
    /// A JSON file mapping each graph id to an absolute repository path;
    /// each listed ref is checked against the graph there.
    #[arg(long, value_name = "FILE")]
    pub map: Option<PathBuf>,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(root: &Path, args: &RefsArgs) -> u8 {
    let report = mdkg_api::foreign::list(root, args.map.as_deref())
        .map_or_else(Report::failed, Report::from);
    output::emit("refs", args.json, report, |d| {
        for r in &d.refs {
            let node = match &r.ws {
                Some(ws) => format!("{ws}:{}", r.node),
                None => r.node.clone(),
            };
            let status = r
                .status
                .as_deref()
                .map_or(String::new(), |s| format!(" [{s}]"));
            // Node text is the repository's own: escaped (SEC2).
            println!(
                "{}",
                output::shown_path(&format!("{node} {} -> {}{status}", r.key, r.value))
            );
        }
        for g in &d.graphs {
            let path = g.path.as_deref().unwrap_or("not in the map");
            println!(
                "{}",
                output::shown_path(&format!(
                    "graph {}: {} ({path}), {} ref(s)",
                    g.graph_id, g.status, g.refs
                ))
            );
        }
        eprintln!("count: {}", d.refs.len());
    })
}
