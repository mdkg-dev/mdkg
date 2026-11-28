//! `mdkg scratch`: its arguments and text. The operation is
//! `mdkg_api::scratch`.

use clap::Subcommand;

pub use mdkg_api::scratch::PathData;

use crate::output;

#[derive(Debug, Subcommand)]
pub enum ScratchCommand {
    /// Print the actor's local scratch path, without creating it.
    #[command(after_help = examples!("scratch path", "scratch path --shared --json"))]
    Path {
        /// The repository-wide shared folder instead of the actor's folder.
        #[arg(long)]
        shared: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl ScratchCommand {
    pub fn name(&self) -> &'static str {
        "scratch.path"
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Path { json, .. } => *json,
        }
    }
}

/// `scratch path`'s text: the path, escaped.
pub(crate) fn print(d: &PathData) {
    println!("{}", output::shown_path(&d.path));
}

/// Runs the moved `scratch path` through the registry's operation.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    crate::dispatch::run_as::<mdkg_api::scratch::PathRequest, mdkg_api::scratch::PathData>(
        op, matches, global, print,
    )
}

/// The moved command reached its old arm: main dispatches it first, so
/// this never runs; it answers rather than panics.
pub(crate) fn moved_elsewhere(command: &ScratchCommand) -> u8 {
    let name = command.name();
    output::emit::<()>(
        name,
        command.json(),
        output::Report::failed(mdkg_api::GraphError::failure(
            mdkg_api::Code::ApiUnsupported,
            format!("`{name}` runs through the registry's dispatcher"),
        )),
        |_| {},
    )
}
