//! The hook contract (T3 HOSTENTRY, P2CLI-HOST): what every harness
//! adapter's native hook input becomes ([`event`]), the rules that run on
//! it ([`rules`]) and the built-in ones' checks with the one decision over
//! a host's reads ([`builtins`]), and the mail header and per-session
//! memory the mail and lease rules keep ([`mail`]). The git hooks' rules
//! and git reads ([`git`]), the reads every hook makes against the
//! repository ([`live`]) and the walk that finds the launcher turn a
//! process runs in ([`ancestry`]) moved here with P2CLI-HOST-B. The native
//! formats, a harness's payload in and its response out ([`native`]),
//! moved here with KHOOKMAP (B0 §4), so every caller parses and renders
//! through one implementation; the policy each result leads to stays the
//! caller's.

pub mod ancestry;
pub mod builtins;
pub mod event;
pub mod git;
pub mod live;
pub mod mail;
pub mod native;
pub mod rules;
