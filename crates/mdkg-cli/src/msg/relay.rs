//! `msg relay-in`'s arguments and its listing line: one message carried
//! in from another graph, which the kernel's library stores
//! ([`mdkg_api::mail::relay`]).

use std::path::PathBuf;

use clap::Args;
use serde_json::Value;

#[derive(Debug, Args)]
pub struct RelayInArgs {
    /// The graph the message comes from: its `graph_id`.
    #[arg(long = "source-graph", value_name = "GRAPH_ID")]
    pub(super) source_graph: String,
    /// The message's id in that graph. With the source graph, it names
    /// this message here, so relaying it again stores nothing new.
    #[arg(long = "source-id", value_name = "MESSAGE_ID")]
    pub(super) source_id: String,
    /// The actor who sent it in that graph; stored as
    /// `graph:<graph_id>/<actor>`.
    #[arg(long, value_name = "ACTOR")]
    pub(super) from: String,
    /// The local mailbox it goes to.
    #[arg(long, value_name = "MAILBOX", allow_hyphen_values = true)]
    pub(super) to: String,
    /// The kind it was sent as. `receipt` and `fault` arrive as `note`,
    /// with the original kind recorded; `decision` is refused.
    #[arg(long)]
    pub(super) kind: String,
    /// The body, as text (`-`: stdin).
    #[arg(long = "text-file", value_name = "PATH")]
    pub(super) text_file: PathBuf,
    /// Local messages this answers (repeatable): `--to` must have taken
    /// part in each, and the message joins its conversation.
    #[arg(long = "reply-to", value_name = "MESSAGE_ID")]
    pub(super) reply_to: Vec<String>,
    /// What the message refers to in its own graph (repeatable): a node
    /// id or any other reference there. Kept as given in the `relayed`
    /// part, never resolved here, since it names the other graph's
    /// things.
    #[arg(long = "refs", value_name = "REF")]
    pub(super) refs: Vec<String>,
    /// Print JSON.
    #[arg(long)]
    pub(super) json: bool,
}

/// The text listing's line for a relayed message.
pub(super) fn describe(r: &Value) -> String {
    let field = |k: &str| r[k].as_str().unwrap_or("?").to_owned();
    let mut line = format!(
        "relayed from graph {} (message {}, sent as {}) by {}",
        field("source_graph"),
        field("source_message_id"),
        field("kind"),
        field("relayed_by"),
    );
    if let Some(refs) = r["refs"].as_array().filter(|refs| !refs.is_empty()) {
        let refs: Vec<&str> = refs.iter().filter_map(Value::as_str).collect();
        line.push_str(&format!("; refs {}", refs.join(", ")));
    }
    line
}
