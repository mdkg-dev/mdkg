//! `migrate` of what 0.6 graphs held beyond tasks and checkpoints, end to
//! end in scratch repositories (0.7.7's legacy migration fixes): archive
//! sidecars (each folder a unit, read through no link, out of
//! `--rewrite-refs`, their ignored payloads kept by a rollback), agent
//! workflow relationships, workspace-qualified handles and pins, trial and
//! interrupted rollbacks once another branch has the migration commit, a
//! rollback once the store changed, and the dry run's text.

#[path = "../common/mod.rs"]
mod common;
mod fixture;
mod helpers;

mod archives;
mod handles;
mod rollback;
mod workflow;
