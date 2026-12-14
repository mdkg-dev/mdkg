//! `mdkg schema`: JSON Schemas generated from the output types.
//! The schemas in `schemas/` are checked against these
//! by a test, so documentation can't drift from the code.

use std::path::Path;

use schemars::generate::SchemaSettings;
use schemars::{JsonSchema, Schema};
use serde_json::{Value, json};

use crate::coord::{ClaimData, HoldsData, ReleaseOutput, RenewData, StatusData};
use crate::msg::{
    AckData, ChannelData, ChannelListData, DecisionsData, DigestData, ForwardData, InboxData,
    RoomData, RoomListData, SendData, ThreadData,
};
use crate::output::{ListData, ShowData, ValidateData};
use mdkg_api::backup::{RestoreData, SnapshotData, SnapshotsData};
use mdkg_api::envelope::schema_id;
use mdkg_api::goals::{GoalChangeData, GoalCurrentData, GoalNextData, NextData};
use mdkg_api::leases::update::UpdateData;
use mdkg_api::record::{done::DoneData, format::FormatData, new::NewData};

/// Every JSON contract, including agent definitions. `cli` is the envelope
/// for arguments that name no command, which never carries data.
pub const COMMANDS: &[&str] = &[
    "list",
    "search",
    "index.rebuild",
    "index.status",
    "graph.refs",
    "graph.backrefs",
    "graph.ready",
    "graph.critical-path",
    "graph.changed-paths",
    "graph.remote.approve",
    "graph.sync",
    "graph.conflicts",
    "graph.resolve",
    "graph.commit",
    "graph.sync-checkout",
    "graph.migrate-ref",
    "scratch.path",
    "main.observe",
    "main.contains",
    "main.wave",
    "main.receipt",
    "session.list",
    "session.show",
    "session.turns",
    "session.events",
    "session.boot",
    "session.clear-boot-disposition",
    "session.open",
    "session.transition",
    "session.touch",
    "queue.list",
    "queue.show",
    "queue.summary",
    "queue.due",
    "queue.enqueue",
    "queue.claim",
    "queue.complete",
    "queue.cancel",
    "node.edit",
    "node.save",
    "work.localize",
    "config.show",
    "config.metadata",
    "config.set",
    "config.unset",
    "context.show",
    "context.pin",
    "context.unpin",
    "context.prune",
    "context.render",
    "pack",
    "orient",
    "handover",
    "refs",
    "show",
    "validate",
    "claim",
    "release",
    "renew",
    "holds",
    "lease.request",
    "lease.stats",
    "status",
    "sync",
    "abandon",
    "new",
    "done",
    "batch",
    "update",
    "next",
    "goal.current",
    "goal.next",
    "goal.activate",
    "goal.pause",
    "goal.done",
    "format",
    "retype",
    "msg.send",
    "msg.inbox",
    "msg.pending",
    "msg.answered",
    "msg.digest",
    "msg.wait",
    "msg.watch",
    "events.wait",
    "msg.ack",
    "msg.forward",
    "msg.thread",
    "msg.import",
    "msg.relay-in",
    "msg.decisions",
    "msg.list",
    "msg.health",
    "msg.stats",
    "channel.create",
    "channel.join",
    "channel.leave",
    "channel.list",
    "room.create",
    "room.join",
    "room.leave",
    "room.list",
    "agent",
    "hook.event",
    "hook.decision",
    "agents.add",
    "agents.edit",
    "agents.rm",
    "agents.up",
    "agents.prepare",
    "agents.stop",
    "agents.logs",
    "agents.turns",
    "agents.events",
    "agents.status",
    "agents.list",
    "agents.resume",
    "agents.use-key",
    "install",
    "cli",
    "store.snapshot",
    "store.verify",
    "store.snapshots",
    "store.restore",
    "anchor",
    "export",
    "verify",
    "guard",
    "version",
    "init",
    "doctor",
    "skills.list",
    "skills.show",
    "skills.validate",
    "skills.sync",
    "skills.add",
    "source.add",
    "source.status",
    "source.diff",
    "source.fetch",
    "source.outdated",
    "source.update",
    "migrate",
    "serve",
    "serve.status",
    "machine.show",
    "machine.join",
    "req.list",
    "run.fault",
    "run.supervisor_counts",
    "entry.list",
    "entry.show",
    "entry.gate",
    "entry.gate-many",
    "entry.standing",
    "entry.landing",
    "entry.landing-order",
    "review.rounds",
    "entry.update",
    "entry.add",
    "entry.ask",
    "entry.answer",
    "entry.decide",
    "entry.propose",
    "entry.complete",
    "entry.finding",
    "entry.fix",
    "entry.verify",
    "entry.attest",
    "entry.reopen",
    "entry.reject",
    "entry.dispute",
    "entry.residual",
    "entry.duplicate",
    "entry.outdated",
    "entry.withdraw",
    "entry.close",
    "entry.confirm",
    "entry.resolve",
    "entry.move",
    "entry.req",
];

/// A fault's data part: the `data` of the `kind: "data"` part
/// of a `fault` message from `mdkg:supervisor`. It names no changed path
/// and quotes no mail body or harness output.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct FaultData {
    /// `mdkg.run.fault.v1`.
    schema: String,
    /// The occurrence's id (a UUID), derived from what it reports, so a
    /// resend is the same occurrence; its copies are
    /// `fault.<fault_id>.r<k>`.
    fault_id: String,
    agent: String,
    /// The error code, such as `run.agent_failed`.
    code: String,
    /// The code's own one-line summary, never an error's free text.
    message: String,
    /// The turn that ended in the error, for a turn's fault.
    turn_id: Option<String>,
    supervisor_id: Option<String>,
    /// The nodes the agent holds leases on.
    nodes: Vec<String>,
    /// The agent's worktree, when it could be read.
    worktree: Option<FaultWorktree>,
    /// When the first occurrence of this agent and code that is still open
    /// was sent, RFC 3339 UTC.
    first_at: String,
    /// How many occurrences of this agent and code the open fault stands
    /// for: one more each time a new one supersedes it.
    #[schemars(range(min = 1))]
    count: u64,
    /// What clears it.
    clears: String,
    /// One command to run next.
    suggested: String,
}

/// A fault's worktree: whether it holds uncommitted changes and how many
/// paths, never which.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct FaultWorktree {
    path: String,
    dirty: bool,
    changed: u64,
}

/// A contract's schema as it is, without the command envelope.
fn raw<T: JsonSchema>(title: &str) -> Schema {
    let mut schema = SchemaSettings::draft2020_12()
        .for_serialize()
        .into_generator()
        .into_root_schema_for::<T>();
    schema.insert("title".into(), json!(title));
    schema
}

fn envelope<T: JsonSchema>(command: &str) -> Schema {
    mdkg_api::envelope::schema::<T>(&schema_id(command))
}

/// The lease-authority contract this build speaks, for a host's caller to
/// check (orchestrator, 2026-10-21): bumped on any incompatible change to
/// the delegated commands' argv, output or host semantics. 1 is 404001a's:
/// a host's `--mode` only makes a lease stricter, `holds` passes only an
/// exclusive lease, and `.git` is never a scope.
pub const LEASE_AUTHORITY_CONTRACT: u64 = 1;

/// The JSON Schema of a command's output; the commands a lease authority
/// runs carry `x-mdkg-lease-authority`.
pub fn for_command(command: &str) -> Option<Schema> {
    let mut schema = output_schema(command)?;
    if matches!(command, "claim" | "release" | "renew" | "holds") {
        schema.insert(
            "x-mdkg-lease-authority".into(),
            json!(LEASE_AUTHORITY_CONTRACT),
        );
    }
    Some(schema)
}

fn output_schema(command: &str) -> Option<Schema> {
    Some(match command {
        "agent" => {
            let mut schema = SchemaSettings::draft2020_12()
                .into_generator()
                .into_root_schema_for::<mdkg_session::orchestration::agent::Definition>(
            );
            schema.insert("title".into(), json!("mdkg.agent.v1"));
            schema
        }
        // The hook router's contract, not a command's output: what an
        // adapter produces and what the rules decide.
        "hook.event" => raw::<mdkg_api::hook::event::HookEvent>("mdkg.hook.event.v1"),
        "hook.decision" => raw::<mdkg_api::hook::event::Decision>("mdkg.hook.decision.v1"),
        // A fault message's data part, which `mdkg_run::fault::Fault::parts`
        // builds; not a command's output.
        "run.fault" => {
            let mut schema = raw::<FaultData>("mdkg.run.fault.v1");
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                props.insert("schema".into(), json!({ "const": "mdkg.run.fault.v1" }));
            }
            schema
        }
        // The counts block of a supervisor's run-folder record, which
        // readers outside the process (`agents status`, a rate monitor)
        // read; not a command's output.
        "run.supervisor_counts" => {
            let mut schema = raw::<mdkg_run::supervise::registry::Counts>(
                mdkg_run::supervise::registry::COUNTS_SCHEMA,
            );
            if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                props.insert(
                    "schema".into(),
                    json!({ "const": mdkg_run::supervise::registry::COUNTS_SCHEMA }),
                );
            }
            schema
        }
        "agents.add" | "agents.edit" | "agents.rm" => {
            envelope::<mdkg_api::agents::definition::DefinitionData>(command)
        }
        "cli" => envelope::<()>(command),
        "list" => envelope::<ListData>(command),
        "search" => envelope::<mdkg_api::search::SearchData>(command),
        "index.rebuild" | "index.status" => envelope::<crate::derived::IndexData>(command),
        "graph.refs" | "graph.backrefs" => envelope::<crate::graph::EdgesData>(command),
        "graph.ready" => envelope::<mdkg_api::walks::ReadyData>(command),
        "graph.critical-path" => envelope::<mdkg_api::walks::CriticalPathData>(command),
        "graph.changed-paths" => envelope::<mdkg_api::changes::ChangedPathsData>(command),
        "graph.remote.approve" => envelope::<mdkg_api::graph_sync::ApproveData>(command),
        "graph.sync" => envelope::<mdkg_api::graph_sync::SyncData>(command),
        "graph.conflicts" => envelope::<mdkg_api::graph_sync::ConflictsData>(command),
        "graph.resolve" => envelope::<mdkg_api::graph_sync::ResolveData>(command),
        "graph.commit" => envelope::<mdkg_api::graph_write::CommitData>(command),
        "graph.sync-checkout" => envelope::<mdkg_api::graph_write::CheckoutSyncData>(command),
        "graph.migrate-ref" => envelope::<mdkg_api::graph_migrate::MigrateRefData>(command),
        "scratch.path" => envelope::<crate::scratch::PathData>(command),
        "main.observe" => envelope::<crate::code_main::ObserveData>(command),
        "main.contains" => envelope::<crate::code_main::ContainsData>(command),
        "main.wave" => envelope::<crate::code_main::WaveData>(command),
        "main.receipt" => envelope::<crate::code_main::ReceiptData>(command),
        "session.list" => envelope::<crate::session::ListData>(command),
        "session.show" => envelope::<crate::session::ShowData>(command),
        "session.turns" => envelope::<crate::session::TurnsData>(command),
        "session.events" => envelope::<crate::session::EventsData>(command),
        "session.boot" => envelope::<crate::session::BootData>(command),
        "session.clear-boot-disposition" => {
            envelope::<crate::session::ClearBootDispositionData>(command)
        }
        "session.open" | "session.transition" => envelope::<crate::session::MovedData>(command),
        "session.touch" => envelope::<crate::session::TouchData>(command),
        "queue.list" => envelope::<crate::queue::ListData>(command),
        "queue.show" => envelope::<crate::queue::ShowData>(command),
        "queue.summary" => envelope::<crate::queue::SummaryData>(command),
        "queue.due" => envelope::<crate::queue::DueData>(command),
        "queue.enqueue" | "queue.complete" | "queue.cancel" => {
            envelope::<crate::queue::MovedData>(command)
        }
        "queue.claim" => envelope::<crate::queue::ClaimData>(command),
        "node.edit" => envelope::<mdkg_api::record::copy::EditData>(command),
        "node.save" => envelope::<mdkg_api::record::copy::SaveData>(command),
        "work.localize" => envelope::<mdkg_api::work::LocalizeData>(command),
        "config.show" => envelope::<mdkg_api::config::ShowData>(command),
        "config.metadata" => envelope::<mdkg_api::config::MetadataData>(command),
        "config.set" | "config.unset" => envelope::<mdkg_api::config::set::SetData>(command),
        "context.show" => envelope::<mdkg_api::context::ShowData>(command),
        "context.pin" | "context.unpin" | "context.prune" => {
            envelope::<mdkg_api::context::ChangeData>(command)
        }
        "context.render" => envelope::<mdkg_api::context::RenderData>(command),
        "orient" => envelope::<mdkg_api::handover::OrientData>(command),
        "handover" => envelope::<mdkg_api::handover::HandoverData>(command),
        "pack" => envelope::<mdkg_api::pack::PackData>(command),
        "refs" => envelope::<crate::refs_foreign::RefsData>(command),
        "show" => envelope::<ShowData>(command),
        "validate" => envelope::<ValidateData>(command),
        "claim" => envelope::<ClaimData>(command),
        "release" => envelope::<ReleaseOutput>(command),
        "renew" => envelope::<RenewData>(command),
        "holds" => envelope::<HoldsData>(command),
        "lease.request" => envelope::<crate::coord::LeaseRequestData>(command),
        "lease.stats" => envelope::<crate::coord::LeaseStatsData>(command),
        "msg.send" | "msg.import" | "msg.relay-in" => envelope::<SendData>(command),
        "msg.decisions" => envelope::<DecisionsData>(command),
        "msg.list" => envelope::<crate::msg::ListData>(command),
        "msg.health" => envelope::<crate::msg::health::HealthData>(command),
        "msg.stats" => envelope::<crate::msg::health::StatsData>(command),
        "msg.inbox" | "msg.wait" => envelope::<InboxData>(command),
        "msg.pending" => envelope::<crate::msg::PendingData>(command),
        "msg.answered" => envelope::<mdkg_api::mail::reads::AnsweredData>(command),
        "msg.digest" => envelope::<DigestData>(command),
        "msg.watch" => envelope::<crate::msg::watch::WatchData>(command),
        "events.wait" => envelope::<crate::events::WaitData>(command),
        "msg.ack" => envelope::<AckData>(command),
        "msg.forward" => envelope::<ForwardData>(command),
        "msg.thread" => envelope::<ThreadData>(command),
        "channel.create" | "channel.join" | "channel.leave" => envelope::<ChannelData>(command),
        "channel.list" => envelope::<ChannelListData>(command),
        "room.create" | "room.join" | "room.leave" => envelope::<RoomData>(command),
        "room.list" => envelope::<RoomListData>(command),
        "agents.prepare" => envelope::<mdkg_run::agents::prepare::PrepareData>(command),
        "agents.up" => envelope::<crate::agents::UpEvent>(command),
        "agents.stop" => envelope::<crate::agents::StopData>(command),
        "agents.logs" => envelope::<crate::agents::LogsData>(command),
        "agents.turns" => envelope::<crate::agents::TurnsData>(command),
        "agents.events" => envelope::<crate::agents::EventsData>(command),
        "agents.status" => envelope::<mdkg_run::agents::status::StatusData>(command),
        "agents.list" => envelope::<crate::agents::ListData>(command),
        "agents.resume" => envelope::<mdkg_run::agents::resume::ResumeData>(command),
        "agents.use-key" => envelope::<mdkg_run::agents::use_key::UseKeyData>(command),
        "install" => envelope::<mdkg_session::install::InstallReport>(command),
        "status" => envelope::<StatusData>(command),
        "sync" => envelope::<mdkg_api::leases::changeset::SyncData>(command),
        "abandon" => envelope::<mdkg_api::leases::changeset::AbandonData>(command),
        "new" => envelope::<NewData>(command),
        "done" => envelope::<DoneData>(command),
        "batch" => envelope::<mdkg_api::record::batch::BatchData>(command),
        "update" => envelope::<UpdateData>(command),
        "next" => envelope::<NextData>(command),
        "goal.current" => envelope::<GoalCurrentData>(command),
        "goal.next" => envelope::<GoalNextData>(command),
        "goal.activate" | "goal.pause" | "goal.done" => envelope::<GoalChangeData>(command),
        "format" => envelope::<FormatData>(command),
        "retype" => envelope::<mdkg_api::record::retype::RetypeData>(command),
        "store.snapshot" | "store.verify" => envelope::<SnapshotData>(command),
        "store.snapshots" => envelope::<SnapshotsData>(command),
        "store.restore" => envelope::<RestoreData>(command),
        "anchor" => envelope::<mdkg_api::chain::AnchorData>(command),
        "export" => envelope::<mdkg_api::chain::ExportData>(command),
        "verify" => envelope::<mdkg_api::chain::VerifyData>(command),
        "guard" => envelope::<mdkg_api::guard::GuardData>(command),
        "version" => envelope::<crate::version::VersionData>(command),
        "init" => envelope::<mdkg_api::init::InitData>(command),
        "doctor" => envelope::<mdkg_api::doctor::DoctorData>(command),
        "skills.list" => envelope::<mdkg_api::skills::SkillsListData>(command),
        "skills.show" => envelope::<mdkg_api::skills::SkillShowData>(command),
        "skills.validate" => envelope::<mdkg_api::skills::validate::SkillsValidateData>(command),
        "skills.sync" => envelope::<mdkg_session::install::InstallReport>(command),
        "skills.add" => envelope::<mdkg_api::skills::add::SkillAddData>(command),
        "source.add" => envelope::<mdkg_api::source::AddData>(command),
        "source.status" => envelope::<mdkg_api::source::StatusData>(command),
        "source.diff" => envelope::<mdkg_api::source::DiffData>(command),
        "source.fetch" => envelope::<mdkg_api::source::FetchData>(command),
        "source.outdated" => envelope::<mdkg_api::source::OutdatedData>(command),
        "source.update" => envelope::<mdkg_api::source::UpdateData>(command),
        "migrate" => envelope::<mdkg_api::migrate::MigrateData>(command),
        "serve" => envelope::<crate::serve_cli::ServeData>(command),
        "serve.status" => envelope::<crate::serve_cli::ServeStatusData>(command),
        "machine.show" => envelope::<crate::serve_cli::MachineShowData>(command),
        "machine.join" => envelope::<mdkg_api::reach::JoinData>(command),
        "req.list" => envelope::<mdkg_api::requirements::ListOutput>(command),
        "entry.list" => envelope::<crate::entry::ListOutput>(command),
        "entry.show" => envelope::<crate::entry::ShowData>(command),
        "entry.gate" => envelope::<crate::entry::GateData>(command),
        "entry.gate-many" => envelope::<mdkg_api::entries::records::GateManyData>(command),
        "entry.standing" => envelope::<mdkg_api::entries::ops::StandingData>(command),
        "entry.landing" => envelope::<crate::entry::LandingData>(command),
        "entry.landing-order" => envelope::<mdkg_api::entries::records::LandingOrderData>(command),
        "review.rounds" => envelope::<mdkg_api::entries::records::RoundsData>(command),
        // `update` and every op subcommand: what each op line changed.
        "entry.update" | "entry.add" | "entry.ask" | "entry.answer" | "entry.decide"
        | "entry.propose" | "entry.complete" | "entry.finding" | "entry.fix" | "entry.verify"
        | "entry.attest" | "entry.reopen" | "entry.reject" | "entry.dispute" | "entry.residual"
        | "entry.duplicate" | "entry.outdated" | "entry.withdraw" | "entry.close"
        | "entry.confirm" | "entry.resolve" | "entry.move" | "entry.req" => {
            envelope::<crate::entry::UpdateData>(command)
        }
        _ => return None,
    })
}

pub fn render(schema: &Schema) -> String {
    let mut text = serde_json::to_string_pretty(schema).unwrap_or_default();
    text.push('\n');
    text
}

pub fn run(command: Option<&str>, out: Option<&Path>) -> u8 {
    if let Some(dir) = out {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("cannot create {}: {e}", dir.display());
            return 4;
        }
        for c in COMMANDS {
            let Some(schema) = for_command(c) else {
                continue;
            };
            let path = dir.join(format!("{}.json", schema_id(c)));
            if let Err(e) = std::fs::write(&path, render(&schema)) {
                eprintln!("cannot write {}: {e}", path.display());
                return 4;
            }
        }
        return 0;
    }
    match command {
        None => {
            for c in COMMANDS {
                println!("{}", schema_id(c));
            }
            0
        }
        Some(c) => match for_command(c) {
            Some(schema) => {
                print!("{}", render(&schema));
                0
            }
            None => {
                eprintln!(
                    "error usage.invalid_arguments: no JSON output for {c}; commands: {}",
                    COMMANDS.join(", ")
                );
                1
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use clap::Subcommand;

    /// Every `entry` subcommand has its schema, so a new one can't reach
    /// the generated files unregistered.
    #[test]
    fn every_entry_subcommand_has_a_schema() {
        let entry = crate::entry::EntryCommand::augment_subcommands(clap::Command::new("entry"));
        let mut names: Vec<String> = entry
            .get_subcommands()
            .map(|c| format!("entry.{}", c.get_name()))
            .collect();
        let mut registered: Vec<&str> = super::COMMANDS
            .iter()
            .copied()
            .filter(|name| name.starts_with("entry."))
            .collect();
        names.sort_unstable();
        registered.sort_unstable();
        assert_eq!(names, registered);
        for name in &names {
            assert!(super::for_command(name).is_some(), "{name}");
        }
    }
}
