//! The tables beside the operations: the long polls, the reads that
//! wait, and every CLI `--json` command that isn't an operation, with
//! why. The operations themselves are `mdkg_api::registry::OPS`, beside
//! their handlers.

use super::{LongPoll, NotOp, Wait};

/// `msg wait --timeout` and `events wait --timeout`: 600 seconds by
/// default, and at most.
pub(super) static LONG_POLLS: &[(&str, LongPoll)] = &[
    (
        "msg.wait",
        LongPoll {
            arg: "timeout",
            default_secs: 600,
            max_secs: 600,
            mcp_default_secs: 50,
        },
    ),
    (
        "events.wait",
        LongPoll {
            arg: "timeout",
            default_secs: 600,
            max_secs: 600,
            mcp_default_secs: 50,
        },
    ),
];

/// `agents events --wait`: MCP cuts it to 100 seconds, under its call
/// timeout.
pub(super) static WAITS: &[(&str, Wait)] = &[(
    "agents.events",
    Wait {
        arg: "wait",
        mcp_max_secs: 100,
    },
)];

const SETUP: &str = "setup or maintenance of this checkout and its store, run where it is";

pub(super) static NOT_OPS: &[NotOp] = &[
    NotOp::new(&["schema"], SETUP),
    NotOp::new(&["version"], SETUP),
    NotOp::new(&["auth"], "the API key helper, which prints a secret"),
    NotOp::new(&["hooks"], "what a harness's hooks run, inside its turn"),
    NotOp::new(
        &["merge-driver"],
        "what git runs to merge a node file, on three temporary files",
    ),
    NotOp::new(&["mcp"], "the MCP server's own lifecycle"),
    NotOp::new(&["serve"], "the HTTP server's own lifecycle"),
    NotOp::new(
        &["agents", "up"],
        "the supervisor's lifecycle: a long-running process, not a request",
    ),
    NotOp::new(&["room"], "the deprecated spelling of `channel` (A21)"),
    NotOp::new(
        &["machine", "show"],
        "this machine's harnesses, asked locally: no graph and no store",
    ),
    NotOp::new(
        &["person"],
        "networked serve, parked unwired until the later design (dec-01a18dd9)",
    ),
    NotOp::new(
        &["remote"],
        "networked serve, parked unwired until the later design (dec-01a18dd9)",
    ),
    NotOp::new(
        &["refs"],
        "reads other repositories the caller's map names: a host runs it, not an agent's tool",
    ),
    NotOp::new(&["git-serve"], "sshd's forced command between machines"),
    NotOp::new(&["git-hook"], "what the hooks git-serve installs run"),
    NotOp::new(
        &["__receiver-queue-guard"],
        "an internal helper of the launcher",
    ),
];
