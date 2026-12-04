//! The launcher: runs one headless turn of a Claude Code, Codex or OpenCode
//! agent whose prompt is its inbox digest, imports the agent's final answer
//! as a reply, and acks the mail it showed. Agents run in the user's own
//! environment, each isolated in its own worktree.
//!
//! Mail and leases go through the mdkg CLI's JSON contract ([`mail::CliMail`]),
//! the same boundary any other harness would use, so the launcher doesn't depend on
//! the messaging store's internals. Everything that decides what runs
//! ([`profile`], [`mdkg_session::digest`], [`parse`]) is a pure function, tested without
//! starting an agent. [`install`] sets a project up for the harness (M5).

pub mod agents;
pub mod approval;
pub mod auth;
pub mod builds;
pub mod codex_hooks;
pub mod config;
pub mod env;
pub mod fault;
pub mod flow;
pub mod harness;
pub mod hooks;
pub mod host;
pub mod identity;
pub mod install;
pub mod mail;
pub mod ops;
pub mod orchestration;
pub mod parse;
pub mod policy;
pub mod profile;
pub mod program;
pub mod projection;
pub mod receiver;
#[cfg(test)]
mod replies;
pub mod seam;
pub mod spawn_guard;
pub mod state;
pub mod supervise;
pub mod turn;
pub mod watch;

pub use mail::CliMail;
pub use profile::AgentCommand;
pub use state::AgentState;
pub use turn::{Outcome, TurnOptions, TurnReport};

#[cfg(test)]
#[path = "../../mdkg-git/tests/support/git.rs"]
mod test_git;
