//! `mdkg node edit` and `mdkg node save`: their arguments, stdin and text.
//! The operations are `mdkg_api::record::copy`'s (edd-01a18867, "Editing a
//! node body").

use std::io::Read as _;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use mdkg_api::{Code, GraphError};

pub use mdkg_api::record::copy::{EditData, SaveData};
use mdkg_api::record::copy::{EditRequest, MAX_CONTENT, SaveRequest};

/// `mdkg node`: edit a node body through a writable copy, on the graph ref
/// or in a graph kept as the checkout's files.
#[derive(Debug, Subcommand)]
pub enum NodeCommand {
    /// Take the node's lease and write an editable copy outside `.git`:
    /// `--dir`, else `<worktree>/.mdkg-edit/<graph path>`. An unsaved copy
    /// is kept, never overwritten.
    Edit {
        /// The node: an id, a legacy id, a unique prefix or a title.
        id: String,
        /// The folder to put the copy under. A missing one inside the
        /// checkout is made; one anywhere else must exist already.
        #[arg(long, value_name = "FOLDER")]
        dir: Option<PathBuf>,
        /// Start over from the graph's bytes, replacing an unsaved copy.
        #[arg(long)]
        discard: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Publish the edited copy under the node's lease (on a graph kept as
    /// the checkout's files, replace the node's file); refused as stale
    /// when the graph changed the node since `node edit`.
    Save {
        /// The node: an id, a legacy id, a unique prefix or a title.
        id: String,
        /// The folder `node edit --dir` put the copy under.
        #[arg(long, value_name = "FOLDER")]
        dir: Option<PathBuf>,
        /// Read the node's new content from stdin instead of the copy.
        #[arg(long)]
        stdin: bool,
        /// With `--stdin`: the graph blob the content was based on (as
        /// `node edit` printed it); else the record of your `node edit`.
        #[arg(long, requires = "stdin", value_name = "BLOB")]
        preimage: Option<String>,
        /// A retry passes the same id and gets the original receipt (one
        /// is minted otherwise, and printed).
        #[arg(long, value_name = "ID")]
        request_id: Option<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl NodeCommand {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Edit { .. } => "node.edit",
            Self::Save { .. } => "node.save",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            Self::Edit { json, .. } | Self::Save { json, .. } => *json,
        }
    }
}

/// A path the request carries: refused when it isn't Unicode, which no
/// request can carry.
fn path_text(dir: Option<&Path>) -> Result<Option<String>, GraphError> {
    dir.map(|d| {
        d.to_str().map(str::to_owned).ok_or_else(|| {
            GraphError::usage(
                Code::UsageInvalidArguments,
                "the value of `dir` isn't Unicode",
            )
        })
    })
    .transpose()
}

/// Stdin's text, read no further than past the most a node may hold (the
/// operation refuses more).
fn read_stdin() -> Result<String, GraphError> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(MAX_CONTENT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| GraphError::failure(Code::IoWriteFailed, e.to_string()))?;
    String::from_utf8(bytes)
        .map_err(|_| GraphError::usage(Code::UsageInvalidArguments, "the node isn't UTF-8"))
}

/// Runs `node edit` or `node save` through the registry's operation, with
/// their text.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    global: crate::dispatch::Global<'_>,
    command: &NodeCommand,
) -> u8 {
    use crate::dispatch::{body_of, body_report, emit_as};
    let (name, json) = (command.name(), global.json);
    match command {
        NodeCommand::Edit {
            id, dir, discard, ..
        } => {
            let report = match path_text(dir.as_deref()) {
                Ok(dir) => {
                    let req = EditRequest {
                        id: id.clone(),
                        dir,
                        discard: *discard,
                    };
                    body_report(op, body_of(&req), global)
                }
                Err(e) => crate::output::Report::failed(e),
            };
            emit_as(op, name, json, report, print_edit)
        }
        NodeCommand::Save {
            id,
            dir,
            stdin,
            preimage,
            request_id,
            ..
        } => {
            let req = path_text(dir.as_deref()).and_then(|dir| {
                Ok(SaveRequest {
                    id: id.clone(),
                    dir,
                    content: if *stdin { Some(read_stdin()?) } else { None },
                    preimage: preimage.clone(),
                    request_id: request_id.clone(),
                })
            });
            let report = match req {
                Ok(req) => body_report(op, body_of(&req), global),
                Err(e) => crate::output::Report::failed(e),
            };
            emit_as(op, name, json, report, print_save)
        }
    }
}

fn print_edit(d: &EditData) {
    println!("{}", d.copy);
    if let Some(p) = &d.preimage {
        println!("preimage {p}");
    }
}

fn print_save(d: &SaveData) {
    match &d.commit {
        Some(c) => println!("saved {} in {}", d.node, &c[..c.len().min(12)]),
        None if d.written => println!("saved {} in {}", d.node, d.path),
        None => println!("{} is unchanged", d.node),
    }
    // The id a retry passes to get this receipt again.
    println!("request {}", d.request_id);
}
