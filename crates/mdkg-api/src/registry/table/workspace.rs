//! Settings, skills, sources and graph setup in registry order.

use mdkg_ops::{Class, Kind, OpSpec};

use super::super::{WORK_DATA_NOTICE, config_write, get, mcp_op, read, tools, write};

pub(super) const OPS: &[OpSpec] = &[
    // Settings and the store's versions, read in a folder with no graph
    // opened: they work where there's no graph yet or a broken one. Not
    // routed (a served path names a graph). `config show` is the settings'
    // read (`config.get`, CONFIGSETAPI D2): MCP reaches it as `config_show`.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::config::show_op)),
        ..read(
            "config.show",
            &["config", "show"],
            None,
            "mdkg.config.show.v1",
        )
        .folder()
        .no_actor()
        .tools(&[tools::CONFIG_SHOW])
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::config::metadata_op)),
        ..read(
            "config.metadata",
            &["config", "metadata"],
            None,
            "mdkg.config.metadata.v1",
        )
        .folder()
        .no_actor()
    },
    // Changing one key of the committed project config, in a folder as
    // `config show` reads it, so it works where the config needs the fix:
    // published on the graph ref in ref mode, committed where the config
    // is read in checkout mode, under an exclusive lease on the file. Host
    // operations: they write this clone's graph and checkout, so serve
    // never routes them; an in-process host and MCP
    // reach them. With no actor named, the folder's own name acts, as the
    // CLI's default.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::config::set::set_op)),
        ..config_write(
            "config.set",
            &["config", "set"],
            "mdkg.config.set.v1",
            &[tools::CONFIG_SET],
        )
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::config::set::unset_op)),
        ..config_write(
            "config.unset",
            &["config", "unset"],
            "mdkg.config.unset.v1",
            &[tools::CONFIG_UNSET],
        )
    },
    // Session context (MEMCUT, dec-01a20f4f): the pins of the project
    // config's `context.session`. The read opens no store and is served;
    // pin and unpin change the committed config through `config set`'s
    // writer and rewrite this checkout's AGENTS.md block, so, as `config
    // set`, they run in a folder and serve never routes them.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::context::show)),
        ..read(
            "context.show",
            &["context", "show"],
            get("/v1/graphs/{graph_id}/context"),
            "mdkg.context.show.v1",
        )
        .tools(&[tools::CONTEXT_SHOW])
        .graph_files()
        .no_actor()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::context::pin)),
        ..config_write(
            "context.pin",
            &["context", "pin"],
            "mdkg.context.pin.v1",
            &[tools::CONTEXT_PIN],
        )
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::context::unpin)),
        ..config_write(
            "context.unpin",
            &["context", "unpin"],
            "mdkg.context.unpin.v1",
            &[tools::CONTEXT_UNPIN],
        )
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::context::prune_op)),
        ..config_write(
            "context.prune",
            &["context", "prune"],
            "mdkg.context.prune.v1",
            &[tools::CONTEXT_PRUNE],
        )
    },
    // The render writes only AGENTS.md's block in the caller's checkout,
    // from the committed pins, in process: a host operation in a folder,
    // as pin is, that serve never routes.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::context::render_op)),
        ..write(
            "context.render",
            &["context", "render"],
            None,
            "mdkg.context.render.v1",
        )
        .class(Class::Host)
        .folder()
        .no_actor()
        .tools(&[tools::CONTEXT_RENDER])
    },
    // Diagnostics of this host and checkout. Repair writes only clone-local
    // identity records. Neither the local diagnostics nor repair is served.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::doctor::full::all)),
        ..read("doctor.all", &["doctor"], None, "mdkg.doctor.v1")
            .class(Class::Host)
            .folder()
            .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::doctor::full::repair)),
        ..write("doctor.repair", &["doctor"], None, "mdkg.doctor.v1")
            .class(Class::Host)
            .folder()
            .when("repair", "true")
            .no_actor()
    },
    // The store check is read-only and works without a graph or a repository.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::doctor::store)),
        ..read("doctor.store", &["doctor"], None, "mdkg.doctor.v1")
            .folder()
            .when("only", "store")
            .no_actor()
    },
    // Agents (A7): the definitions and the agents the settings define.
    // The launcher's agents operations (status, turns, events, logs,
    // stop, prepare, resume, use-key) are `mdkg_run::ops::OPS`' rows.
    // The agents the settings define, with their layers. Settings only:
    // no probe, no saved state. A folder operation, as `config show`: it
    // runs where that does, with no project.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::agents::list::handle)),
        ..read(
            "agents.list",
            &["agents", "list"],
            None,
            "mdkg.agents.list.v1",
        )
        .folder()
        .no_actor()
        .tools(&[tools::AGENTS_LIST])
    },
    // Agent definitions (P2AGENTDEF): the kernel's record, with the
    // launcher's section the host checks. In ref mode they read and
    // publish the graph ref's files; a refused request opens no store.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::agents::definition::add)),
        ..write("agents.add", &["agents", "add"], None, "mdkg.agents.add.v1")
            .class(Class::Operator)
            .graph_files()
            .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::agents::definition::edit)),
        ..write(
            "agents.edit",
            &["agents", "edit"],
            None,
            "mdkg.agents.edit.v1",
        )
        .class(Class::Operator)
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::agents::definition::rm)),
        ..write("agents.rm", &["agents", "rm"], None, "mdkg.agents.rm.v1")
            .class(Class::Operator)
            .graph_files()
            .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // Skills, and the checkout's own tools. Every one reads the graph's
    // files (`skills.sync` only to refuse ref mode, whose skills are on the
    // graph ref). Only `skills.add` uses the coordinator (its lease), so
    // the others open no store: a store this build can't read, or one
    // that needs an upgrade, never blocks them, and they never upgrade it.
    mcp_op!(
        skills.list,
        crate::skills::list,
        "List graph skills",
        "List graph skills and optionally filter by tag.",
        Some(WORK_DATA_NOTICE),
        read(
            &["skills", "list"],
            get("/v1/skills"),
            "mdkg.skills.list.v1",
        )
    )
    .graph_files()
    .no_actor()
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    mcp_op!(
        skills.show,
        crate::skills::show,
        "Read a graph skill",
        "Read a skill's recorded metadata and optionally its body.",
        Some(WORK_DATA_NOTICE),
        read(
            &["skills", "show"],
            get("/v1/skills/{slug}"),
            "mdkg.skills.show.v1",
        )
    )
    .graph_files()
    .no_actor()
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    mcp_op!(
        skills.validate,
        crate::skills::validate::validate,
        "Validate graph skills",
        "Check the graph's skill files and report errors and warnings.",
        Some(WORK_DATA_NOTICE),
        read(
            &["skills", "validate"],
            get("/v1/skills:validate"),
            "mdkg.skills.validate.v1",
        )
    )
    .graph_files()
    .no_actor()
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::skills::add::add)),
        ..write("skills.add", &["skills", "add"], None, "mdkg.skills.add.v1")
            .class(Class::Host)
            .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::skills::add::sync)),
        ..write(
            "skills.sync",
            &["skills", "sync"],
            None,
            "mdkg.skills.sync.v1",
        )
        .class(Class::Host)
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // Sources (format document §8): the lock's rows and the nodes that
    // point at them. Reads never touch the network; `source add` writes
    // the checkout's lock by path, so serve never routes it.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::source::status)),
        ..read(
            "source.status",
            &["source", "status"],
            get("/v1/graphs/{graph_id}/sources"),
            "mdkg.source.status.v1",
        )
        .tools(&[tools::SOURCE_STATUS])
        .graph_files()
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::source::diff)),
        ..read(
            "source.diff",
            &["source", "diff"],
            get("/v1/graphs/{graph_id}/nodes/{node}/source:diff"),
            "mdkg.source.diff.v1",
        )
        .tools(&[tools::SOURCE_DIFF])
        .graph_files()
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::source::add)),
        ..write("source.add", &["source", "add"], None, "mdkg.source.add.v1")
            .class(Class::Host)
            .graph_files()
    },
    // Network on explicit request only, through the hardened git runner:
    // on the coordinator's host, never over HTTP, and no tool.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::source::fetch)),
        ..write(
            "source.fetch",
            &["source", "fetch"],
            None,
            "mdkg.source.fetch.v1",
        )
        .class(Class::Host)
        .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::source::outdated)),
        ..read(
            "source.outdated",
            &["source", "outdated"],
            None,
            "mdkg.source.outdated.v1",
        )
        .class(Class::Host)
        .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::source::update)),
        ..write(
            "source.update",
            &["source", "update"],
            None,
            "mdkg.source.update.v1",
        )
        .class(Class::Host)
        .graph_files()
    },
    // The repository's architecture checks, in its folder: they read the
    // code and guard.toml's baselines, with no graph opened. Not routed (a
    // served path names a graph).
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::guard::guard)),
        ..read("guard.check", &["guard"], None, "mdkg.guard.v1")
            .tools(&[tools::GUARD])
            .folder()
            .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::record::anchor::anchor)),
        ..write("record.anchor", &["anchor"], None, "mdkg.anchor.v1")
            .class(Class::Host)
            .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::chain::export_op)),
        ..write("work.export", &["export"], None, "mdkg.export.v1").class(Class::Host)
    },
    // Migration acts on a legacy checkout. Like work localization it
    // may write this checkout directly and has no MCP tool or HTTP route.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::migrate::plan_op)),
        ..write("migrate.plan", &["migrate"], None, "mdkg.migrate.v1")
            .class(Class::Host)
            .folder()
            .when("dry_run", "true")
            .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::migrate::apply_op)),
        ..write("migrate.apply", &["migrate"], None, "mdkg.migrate.v1")
            .class(Class::Host)
            .folder()
            .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::migrate::rollback_op)),
        ..write("migrate.rollback", &["migrate"], None, "mdkg.migrate.v1")
            .class(Class::Host)
            .folder()
            .when("rollback", "true")
            .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::migrate::status_op)),
        ..read("migrate.status", &["migrate"], None, "mdkg.migrate.v1")
            .class(Class::Host)
            .folder()
            .when("status", "true")
            .no_actor()
    },
    // Routing this checkout to its graph's store on another machine
    // (REACH1 R7): the far side must answer `status` for the graph before
    // the machine-local config is written. A folder operation of the host.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::reach::join_op)),
        ..write(
            "machine.join",
            &["machine", "join"],
            None,
            "mdkg.machine.join.v1",
        )
        .class(Class::Host)
        .folder()
        .no_actor()
    },
    // Localizing work rewrites this checkout and commits the conversion,
    // so it runs only on the host, like other checkout migrations.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::work::localize)),
        ..write(
            "work.localize",
            &["work", "localize"],
            None,
            "mdkg.work.localize.v1",
        )
        .class(Class::Host)
        .folder()
        .no_actor()
    },
    // A bundle, or the store of the repository holding the folder: a
    // bundle needs no repository, and neither mode a graph. Reads that
    // run with no actor, as a bundle's always has. Not routed (a served
    // path names a graph), and no tool.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::chain::verify_op)),
        ..read("work.verify", &["verify"], None, "mdkg.verify.v1")
            .folder()
            .no_actor()
    },
    // The store's copies, and putting one back: the store is found with
    // no graph or store opened, so they work when neither will open.
    mcp_op!(
        store.snapshot,
        crate::backup::snapshot_op,
        "Capture a coordinator snapshot",
        "Write a standalone coordinator snapshot to a new local file.",
        None,
        write(&["store", "snapshot"], None, "mdkg.store.snapshot.v1")
    )
    .class(Class::Host)
    .folder(),
    mcp_op!(
        store.verify,
        crate::backup::verify_snapshot_op,
        "Verify a coordinator snapshot",
        "Check the integrity and recorded log head of a closed local snapshot file.",
        None,
        read(&["store", "verify"], None, "mdkg.store.verify.v1")
    )
    .class(Class::Host)
    .folder()
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::backup::snapshots_op)),
        ..read(
            "store.snapshots",
            &["store", "snapshots"],
            None,
            "mdkg.store.snapshots.v1",
        )
        .folder()
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::backup::restore_op)),
        ..write(
            "store.restore",
            &["store", "restore"],
            None,
            "mdkg.store.restore.v1",
        )
        .class(Class::Host)
        .folder()
    },
    // Starting a graph: graphless, in a folder that has none yet (or that
    // init may create). Not routed (a served path names a graph); its MCP
    // tool runs on the host, as the CLI does, in the server's folder. It
    // runs with no actor named, and its first commit names the checkout's
    // folder then. Safe to retry: init again finds the graph it started
    // and answers `already`.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::init::init_op)),
        ..write("graph.init", &["init"], None, "mdkg.init.v1")
            .class(Class::Host)
            .folder()
            .no_actor()
            .tools(&[tools::GRAPH_INIT])
    },
];
