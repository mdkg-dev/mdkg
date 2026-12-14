//! The operation table: every CLI `--json` command that is an operation.
//!
//!
//! In 0.7.1 each served operation runs as one CLI subprocess, so an entry is
//! the CLI command as it is: its words, its output schema, whether it writes.
//! Routes follow the API's resources and forms: a read is `GET`, a create
//! `POST {collection}`, any other write `POST {resource}:{verb}`, and a
//! collection operation puts its `:verb` on the collection segment.
//! `{graph_id}` names the served graph; every other `{name}` is the CLI
//! argument of that name.
//!
//! Not served over HTTP (`http: None`):
//! - operator, decision and person-only operations (class `operator`):
//!   goals, `abandon`, agent definitions, decision reads and the
//!   ledger's `decide` and `residual` (the launcher's `use-key`, `resume`
//!   and `agents stop` are `mdkg_run::ops::OPS`');
//! - the launcher's `msg import`, which reads a file the launcher wrote;
//! - `msg relay-in`, mail carried in from another graph (class `operator`);
//! - host operations that rewrite this checkout's derived files or read
//!   and write files by path: `format`, `node edit` and `save`, `index

use mdkg_ops::{Class, Kind, OpSpec};

use super::{NODE_NOTICE, WORK_DATA_NOTICE, get, mcp_op, post, read, spec, tools, write};

mod workspace;

pub(super) static OPS: &[OpSpec] = &{
    let mut ops = [CORE[0]; CORE.len() + workspace::OPS.len()];
    let (core, workspace) = ops.split_at_mut(CORE.len());
    core.copy_from_slice(CORE);
    workspace.copy_from_slice(workspace::OPS);
    ops
};

const CORE: &[OpSpec] = &[
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::handover::handover)),
        ..write("session.handover", &["handover"], None, "mdkg.handover.v1")
            .not_idempotent()
            .class(Class::Host)
            .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::handover::orient)),
        ..read("session.orient", &["orient"], None, "mdkg.orient.v1")
            .class(Class::Host)
            .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // Nodes and the graph.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::records::list)),
        ..read(
            "node.list",
            &["list"],
            get("/v1/graphs/{graph_id}/nodes"),
            "mdkg.list.v1",
        )
        .tools(&[tools::LIST])
        .graph_files()
        .no_actor()
        // Only a report: a coordinator it can't open (or, read-only, can't
        // read without writing) is warned about, its leases and states shown
        // as absent, and the nodes still given.
        .authority_leg()
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::records::show)),
        ..read(
            "node.show",
            &["show"],
            get("/v1/graphs/{graph_id}/nodes/{id}"),
            "mdkg.show.v1",
        )
        .tools(&[tools::SHOW])
        .graph_files()
        .no_actor()
        // Only a report: a coordinator it can't open (or, read-only, can't
        // read without writing) is warned about, its leases and states shown
        // as absent, and the nodes still given.
        .authority_leg()
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::search::search)),
        ..read(
            "node.search",
            &["search"],
            get("/v1/graphs/{graph_id}/nodes:search"),
            "mdkg.search.v1",
        )
        .tools(&[tools::SEARCH])
        .graph_files()
        .no_actor()
        // Only a report: a coordinator it can't open (or, read-only, can't
        // read without writing) is warned about, its leases and states shown
        // as absent, and the nodes still given.
        .authority_leg()
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::goals::next)),
        ..read(
            "node.next",
            &["next"],
            get("/v1/graphs/{graph_id}/nodes:next"),
            "mdkg.next.v1",
        )
        .tools(&[tools::NEXT])
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    },
    mcp_op!(
        node.new,
        crate::record::new::new,
        "Create a graph node",
        "Create a node from its type, title and fields.",
        Some(NODE_NOTICE),
        [additive],
        write(&["new"], post("/v1/graphs/{graph_id}/nodes"), "mdkg.new.v1",)
    )
    .graph_files(),
    mcp_op!(
        node.done,
        crate::record::done::done,
        "Finish graph work",
        "Complete the node through its ledger and lease checks.",
        Some(NODE_NOTICE),
        write(
            &["done"],
            post("/v1/graphs/{graph_id}/nodes/{target}:done"),
            "mdkg.done.v1",
        )
    )
    .graph_files(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::record::batch::batch)),
        ..write(
            "node.batch",
            &["batch"],
            post("/v1/graphs/{graph_id}/nodes:batch"),
            "mdkg.batch.v1",
        )
        .tools(&[tools::NODE_BATCH])
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    mcp_op!(
        node.update,
        crate::leases::update::update,
        "Update a node's work state",
        "Set or clear a node's temporary coordinator status.",
        Some(NODE_NOTICE),
        write(
            &["update"],
            post("/v1/graphs/{graph_id}/nodes/{target}:update"),
            "mdkg.update.v1",
        )
    )
    .graph_files()
    .authority_leg(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::record::retype::retype)),
        ..write(
            "node.retype",
            &["retype"],
            post("/v1/graphs/{graph_id}/nodes/{target}:retype"),
            "mdkg.retype.v1",
        )
        .tools(&[tools::NODE_RETYPE])
        .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::record::format::format)),
        ..write(
            "node.format",
            &["format"],
            post("/v1/graphs/{graph_id}/nodes:format"),
            "mdkg.format.v1",
        )
        .tools(&[tools::NODE_FORMAT])
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // `node edit` writes an editable copy into a folder and `node save`
    // reads it back from there: files by path.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::record::copy::edit_op)),
        ..write("node.edit", &["node", "edit"], None, "mdkg.node.edit.v1").class(Class::Host)
    }
    .graph_files(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::record::copy::save_op)),
        ..write("node.save", &["node", "save"], None, "mdkg.node.save.v1").class(Class::Host)
    }
    .graph_files(),
    mcp_op!(
        graph.refs,
        crate::walks::refs,
        "Read outgoing graph edges",
        "List the references from one node to other nodes.",
        Some(NODE_NOTICE),
        read(
            &["graph", "refs"],
            get("/v1/graphs/{graph_id}/nodes/{node}/refs"),
            "mdkg.graph.refs.v1",
        )
    )
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    .no_actor(),
    mcp_op!(
        graph.backrefs,
        crate::walks::backrefs,
        "Read incoming graph edges",
        "List the references from other nodes to one node.",
        Some(NODE_NOTICE),
        read(
            &["graph", "backrefs"],
            get("/v1/graphs/{graph_id}/nodes/{node}/backrefs"),
            "mdkg.graph.backrefs.v1",
        )
    )
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    .no_actor(),
    // The graph checkout's own writes in checkout mode: a commit of named
    // files, and keeping main and the graph branch on one line of history.
    // Host operations: they write the clone's checkouts, so serve never
    // routes them.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::graph_write::commit)),
        ..write(
            "graph.commit",
            &["graph", "commit"],
            None,
            "mdkg.graph.commit.v1",
        )
        .tools(&[tools::GRAPH_COMMIT])
        .class(Class::Host)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::graph_write::checkout_sync)),
        ..write(
            "graph.checkout_sync",
            &["graph", "sync-checkout"],
            None,
            "mdkg.graph.sync-checkout.v1",
        )
        .tools(&[tools::GRAPH_CHECKOUT_SYNC])
        .class(Class::Host)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::graph_migrate::migrate_ref)),
        ..write(
            "graph.migrate_ref",
            &["graph", "migrate-ref"],
            None,
            "mdkg.graph.migrate-ref.v1",
        )
        .class(Class::Host)
        .folder()
        .no_actor()
    },
    // graph.remote sync: a person's, outside any agent turn, run on the
    // clone's graph ref in the folder it's started in, with no graph or store
    // opened first. Host operations: network git with graph.remote, never
    // served, and no MCP tool, since MCP serves agents.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::graph_sync::remote_approve)),
        ..write(
            "graph.remote_approve",
            &["graph", "remote", "approve"],
            None,
            "mdkg.graph.remote.approve.v1",
        )
        .class(Class::Host)
        .folder()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::graph_sync::sync)),
        ..write("graph.sync", &["graph", "sync"], None, "mdkg.graph.sync.v1")
            .class(Class::Host)
            .folder()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::graph_sync::conflicts)),
        ..read(
            "graph.conflicts",
            &["graph", "conflicts"],
            None,
            "mdkg.graph.conflicts.v1",
        )
        .class(Class::Host)
        .folder()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::graph_sync::resolve_op)),
        ..write(
            "graph.resolve",
            &["graph", "resolve"],
            None,
            "mdkg.graph.resolve.v1",
        )
        .class(Class::Host)
        .folder()
    },
    mcp_op!(
        graph.ready,
        crate::walks::ready,
        "List ready work",
        "List ready work and report items passed over because of a lease or review.",
        Some(NODE_NOTICE),
        read(
            &["graph", "ready"],
            get("/v1/graphs/{graph_id}/nodes:ready"),
            "mdkg.graph.ready.v1",
        )
    )
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot),
    mcp_op!(
        graph.critical_path,
        crate::walks::critical_path,
        "Read a goal's critical path",
        "Find the longest chain of unfinished work in a goal's scope.",
        Some(NODE_NOTICE),
        read(
            &["graph", "critical-path"],
            get("/v1/graphs/{graph_id}/goals/{goal}/critical-path"),
            "mdkg.graph.critical-path.v1",
        )
    )
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot),
    // A commit range's changed paths, in the graph's repository, read
    // in-process (full ids and refs only; no git process).
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::changes::changed_paths)),
        ..read(
            "graph.changed_paths",
            &["graph", "changed-paths"],
            get("/v1/graphs/{graph_id}/changed-paths"),
            "mdkg.graph.changed-paths.v1",
        )
        .tools(&[tools::CHANGED_PATHS])
        .no_actor()
    },
    mcp_op!(
        graph.validate,
        crate::validate::validate,
        "Validate graph files",
        "Report graph validation errors and warnings without changing the graph.",
        Some(NODE_NOTICE),
        read(
            &["validate"],
            get("/v1/graphs/{graph_id}:validate"),
            "mdkg.validate.v1",
        )
    )
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    .no_actor(),
    mcp_op!(
        goal.current,
        crate::goals::current,
        "Read current goals",
        "List the active and pursued goals and their leases.",
        Some(NODE_NOTICE),
        read(
            &["goal", "current"],
            get("/v1/graphs/{graph_id}/goals:current"),
            "mdkg.goal.current.v1",
        )
    )
    .graph_files()
    // Only a report: a coordinator it can't open is warned about, and
    // the goals are still listed, as before it moved.
    .authority_leg()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot),
    mcp_op!(
        goal.next,
        crate::goals::goal_next,
        "Find a goal's next item",
        "Find the next ready item in the goal's scope.",
        Some(NODE_NOTICE),
        read(
            &["goal", "next"],
            get("/v1/graphs/{graph_id}/goals:next"),
            "mdkg.goal.next.v1",
        )
    )
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot),
    // A goal's state, written to its file under its lease: operator
    // writes, never served and no tool.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::goals::change::activate_op)),
        ..write(
            "goal.activate",
            &["goal", "activate"],
            None,
            "mdkg.goal.activate.v1",
        )
        .class(Class::Operator)
        .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::goals::change::pause_op)),
        ..write("goal.pause", &["goal", "pause"], None, "mdkg.goal.pause.v1")
            .class(Class::Operator)
            .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::goals::change::done_op)),
        ..write("goal.done", &["goal", "done"], None, "mdkg.goal.done.v1")
            .class(Class::Operator)
            .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::pack::pack)),
        ..read(
            "pack.build",
            &["pack"],
            get("/v1/graphs/{graph_id}/pack"),
            "mdkg.pack.v1",
        )
        .tools(&[tools::PACK])
        .graph_files()
        .no_actor()
    },
    mcp_op!(
        index.status,
        crate::derived::index_status,
        "Read graph index status",
        "Bring the graph index up to date and report its status.",
        Some(WORK_DATA_NOTICE),
        read(
            &["index", "status"],
            get("/v1/graphs/{graph_id}/index"),
            "mdkg.index.status.v1",
        )
    )
    .graph_files()
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::derived::index_rebuild)),
        ..write(
            "index.rebuild",
            &["index", "rebuild"],
            None,
            "mdkg.index.rebuild.v1",
        )
        .class(Class::Host)
        .graph_files()
    },
    // The ledger. Requirements.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::requirements::list)),
        // On the graph, not one node, so serve lists several nodes
        // (`?node=a&node=b`) or every node's (`?all=true`) as the CLI does.
        ..read(
            "req.list",
            &["req", "list"],
            get("/v1/graphs/{graph_id}/requirements"),
            "mdkg.req.list.v1",
        )
        .tools(&[tools::REQ_LIST])
        .graph_files()
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::list)),
        ..read(
            "entry.list",
            &["entry", "list"],
            get("/v1/graphs/{graph_id}/nodes/{node}/entries"),
            "mdkg.entry.list.v1",
        )
    }
    .tools(&[tools::ENTRY_LIST])
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::show)),
        ..read(
            "entry.show",
            &["entry", "show"],
            get("/v1/graphs/{graph_id}/nodes/{node}/entries/{entry}"),
            "mdkg.entry.show.v1",
        )
    }
    .tools(&[tools::ENTRY_SHOW])
    .graph_files()
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::gate)),
        ..read(
            "entry.gate",
            &["entry", "gate"],
            get("/v1/graphs/{graph_id}/nodes/{node}/gate"),
            "mdkg.entry.gate.v1",
        )
    }
    .tools(&[tools::ENTRY_GATE])
    .graph_files()
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::batch::gate_many)),
        ..read(
            "entry.gate_many",
            &["entry", "gate-many"],
            post("/v1/graphs/{graph_id}/gates:read"),
            "mdkg.entry.gate-many.v1",
        )
    }
    .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    .graph_files()
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::standing)),
        ..read(
            "entry.standing",
            &["entry", "standing"],
            get("/v1/graphs/{graph_id}/actors/{subject}/standing"),
            "mdkg.entry.standing.v1",
        )
        .tools(&[tools::ENTRY_STANDING])
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
        .no_actor()
    },
    // The task's landing check alone, the one condition 2 of `entry.gate`
    // runs.
    mcp_op!(
        entry.landing,
        crate::entries::ops::landing,
        "Check a task's landing",
        "Check whether the task's reviewed commits landed at the requested head.",
        Some(WORK_DATA_NOTICE),
        read(
            &["entry", "landing"],
            get("/v1/graphs/{graph_id}/nodes/{node}/landing"),
            "mdkg.entry.landing.v1",
        )
    )
    .graph_files()
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::batch::landing_order)),
        ..read(
            "entry.landing_order",
            &["entry", "landing-order"],
            post("/v1/graphs/{graph_id}/landings:read"),
            "mdkg.entry.landing-order.v1",
        )
    }
    .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    .graph_files()
    .no_actor(),
    // The review round cap's read: the rule a review request is refused by,
    // so a coordinator asks before it sends.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::rounds)),
        ..read(
            "review.rounds",
            &["review", "rounds"],
            get("/v1/graphs/{graph_id}/nodes/{node}/rounds"),
            "mdkg.review.rounds.v1",
        )
    }
    .tools(&[tools::REVIEW_ROUNDS])
    .graph_files()
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::update)),
        ..write(
            "entry.update",
            &["entry", "update"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:update"),
            "mdkg.entry.update.v1",
        )
    }
    .tools(&[
        tools::ENTRY_UPDATE,
        tools::REQ_VERDICT,
        tools::REVIEW_COMPLETE,
    ])
    .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    .graph_files(),
    mcp_op!(
        entry.add,
        crate::entries::ops::add,
        "Add a ledger entry",
        "Add a ledger entry with its kind, title and text.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request), additive],
        write(
            &["entry", "add"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:add"),
            "mdkg.entry.add.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.ask,
        crate::entries::ops::ask,
        "Ask a ledger question",
        "Record a question on a node and name who should answer it.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request), additive],
        write(
            &["entry", "ask"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:ask"),
            "mdkg.entry.ask.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.answer,
        crate::entries::ops::answer,
        "Answer a ledger question",
        "Record an answer to an existing question.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "answer"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:answer"),
            "mdkg.entry.answer.v1",
        )
    )
    .graph_files(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::decide)),
        ..write(
            "entry.decide",
            &["entry", "decide"],
            None,
            "mdkg.entry.decide.v1",
        )
    }
    .class(Class::Operator)
    .graph_files(),
    mcp_op!(
        entry.propose,
        crate::entries::ops::propose,
        "Propose a ledger outcome",
        "Record a proposed decision and name its slot or the entries it supersedes.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "propose"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:propose"),
            "mdkg.entry.propose.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.complete,
        crate::entries::ops::complete,
        "Complete a review round",
        "Record a review verdict for a named round and commit range.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "complete"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:complete"),
            "mdkg.entry.complete.v1",
        )
    )
    .graph_files(),
    // A reviewer's finding on a node an open review round names it on
    // (`review.finding`): the ledger refuses it anywhere else, and the
    // refusal fails the call, from every interface.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::finding)),
        ..write(
            "entry.finding",
            &["entry", "finding"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:finding"),
            "mdkg.entry.finding.v1",
        )
    }
    .tools(&[tools::REVIEW_FINDING])
    .graph_files(),
    mcp_op!(
        entry.fix,
        crate::entries::ops::fix,
        "Record a finding fix",
        "Record the fix and its commit evidence on a finding.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "fix"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:fix"),
            "mdkg.entry.fix.v1",
        )
    )
    .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    .graph_files(),
    mcp_op!(
        entry.verify,
        crate::entries::ops::verify,
        "Verify a finding fix",
        "Verify a recorded fix against the requested head.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "verify"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:verify"),
            "mdkg.entry.verify.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.attest,
        crate::entries::ops::attest,
        "Attest ledger evidence",
        "Add an attestation to the named ledger entry.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request), additive],
        write(
            &["entry", "attest"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:attest"),
            "mdkg.entry.attest.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.confirm,
        crate::entries::ops::confirm,
        "Confirm a ledger entry",
        "Record confirmation through the ledger's authority checks.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "confirm"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:confirm"),
            "mdkg.entry.confirm.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.reopen,
        crate::entries::ops::reopen,
        "Reopen a ledger entry",
        "Reopen a settled entry and record why.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "reopen"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:reopen"),
            "mdkg.entry.reopen.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.reject,
        crate::entries::ops::reject,
        "Reject a ledger entry",
        "Reject the named ledger entry with a reason.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "reject"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:reject"),
            "mdkg.entry.reject.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.dispute,
        crate::entries::ops::dispute,
        "Dispute a ledger entry",
        "Record a dispute and its reason on the named entry.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "dispute"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:dispute"),
            "mdkg.entry.dispute.v1",
        )
    )
    .graph_files(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::entries::ops::residual)),
        ..write(
            "entry.residual",
            &["entry", "residual"],
            None,
            "mdkg.entry.residual.v1",
        )
    }
    .class(Class::Operator)
    .graph_files(),
    mcp_op!(
        entry.duplicate,
        crate::entries::ops::duplicate,
        "Mark a duplicate entry",
        "Link an entry to the ledger entry it duplicates.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "duplicate"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:duplicate"),
            "mdkg.entry.duplicate.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.outdated,
        crate::entries::ops::outdated,
        "Mark an outdated entry",
        "Record why the named entry is outdated.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "outdated"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:outdated"),
            "mdkg.entry.outdated.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.withdraw,
        crate::entries::ops::withdraw,
        "Withdraw a ledger entry",
        "Withdraw the named entry through the ledger's authority checks.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "withdraw"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:withdraw"),
            "mdkg.entry.withdraw.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.close,
        crate::entries::ops::close,
        "Close a ledger entry",
        "Close the named ledger entry through its transition rules.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "close"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:close"),
            "mdkg.entry.close.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.resolve,
        crate::entries::ops::resolve,
        "Resolve a ledger entry",
        "Record a resolution on the named entry.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "resolve"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:resolve"),
            "mdkg.entry.resolve.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.move,
        crate::entries::ops::r#move,
        "Move a ledger entry",
        "Move an entry to the named node.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "move"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:move"),
            "mdkg.entry.move.v1",
        )
    )
    .graph_files(),
    mcp_op!(
        entry.req,
        crate::entries::ops::req,
        "Record a requirement verdict",
        "Record a verdict and evidence for a node requirement.",
        Some(WORK_DATA_NOTICE),
        [input(crate::entries::ops::mcp_request)],
        write(
            &["entry", "req"],
            post("/v1/graphs/{graph_id}/nodes/{node}/entries:req"),
            "mdkg.entry.req.v1",
        )
    )
    .graph_files(),
    // Leases and changesets.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::leases::claim::claim)),
        ..write(
            "lease.claim",
            &["claim"],
            post("/v1/leases"),
            "mdkg.claim.v1",
        )
        .tools(&[tools::LEASE_CLAIM])
        .graph_files()
    }
    .authority_leg(),
    mcp_op!(
        lease.holds,
        crate::leases::holds::holds,
        "Check a held lease",
        "Check whether the actor holds a lease that covers the scope.",
        Some(WORK_DATA_NOTICE),
        read(&["holds"], get("/v1/leases"), "mdkg.holds.v1",)
    )
    .graph_files()
    .authority_leg()
    // `holds --actor` reads a snapshot; scope checks open in the handler.
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    mcp_op!(
        lease.renew,
        crate::leases::renew::renew,
        "Renew held leases",
        "Renew the caller's held leases or the named local turn lease.",
        Some(WORK_DATA_NOTICE),
        [additive],
        write(&["renew"], post("/v1/leases:renew"), "mdkg.renew.v1",)
    )
    .coordinator()
    .graph_files()
    .authority_leg(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::leases::release::release)),
        ..write(
            "lease.release",
            &["release"],
            post("/v1/leases:release"),
            "mdkg.release.v1",
        )
        .tools(&[tools::LEASE_RELEASE])
        .graph_files()
    }
    .authority_leg(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::leases::request::request)),
        ..write(
            "lease.request",
            &["lease", "request"],
            post("/v1/leases:request"),
            "mdkg.lease.request.v1",
        )
        .tools(&[tools::LEASE_REQUEST])
        .graph_files()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::leases::stats::stats)),
        ..read(
            "lease.stats",
            &["lease", "stats"],
            None,
            "mdkg.lease.stats.v1",
        )
        .class(Class::Host)
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    },
    mcp_op!(
        coordination.status,
        crate::leases::status::status,
        "Read coordinator status",
        "Read the graph's leases, work state and settlement queue.",
        Some(WORK_DATA_NOTICE),
        read(&["status"], get("/v1/status"), "mdkg.status.v1",)
    )
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot),
    mcp_op!(
        changeset.sync,
        crate::leases::changeset::sync,
        "Sync changeset versions",
        "Bring open changeset versions for the named scope into this worktree.",
        Some(WORK_DATA_NOTICE),
        write(&["sync"], post("/v1/changesets:sync"), "mdkg.sync.v1",)
    )
    .graph_files()
    // Its config is checked before any store is opened: the handler
    // opens the store itself.
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::leases::changeset::abandon)),
        ..write("changeset.abandon", &["abandon"], None, "mdkg.abandon.v1")
            .class(Class::Operator)
            .graph_files()
            // A caller in a turn is refused before any store is opened:
            // the handler opens the store itself.
            .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // Code main (0.7.6): which commits and `Task:` ids the code base ref
    // has, from the store's projection of it, with no git process.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::code_main::observe)),
        ..write(
            "main.observe",
            &["main", "observe"],
            post("/v1/main:observe"),
            "mdkg.main.observe.v1",
        )
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::code_main::contains)),
        ..read(
            "main.contains",
            &["main", "contains"],
            get("/v1/main:contains"),
            "mdkg.main.contains.v1",
        )
        .tools(&[tools::MAIN_CONTAINS])
    },
    // A wave's receipt: a coordinator records the range main took from a
    // wave, the close gate's evidence for the wave's own commits. On the
    // coordinator's host only.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::code_main::wave)),
        ..write("main.wave", &["main", "wave"], None, "mdkg.main.wave.v1")
            .class(Class::Host)
            .graph_files()
            // The preview opens at most a read-only store, even on a writable graph.
            .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // The receipt read back by its wave's name: one key lookup on the
    // snapshot preflight's read-only store open.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::code_main::receipt)),
        ..read(
            "main.receipt",
            &["main", "receipt"],
            get("/v1/main:receipt"),
            "mdkg.main.receipt.v1",
        )
        .tools(&[tools::MAIN_RECEIPT])
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
        .no_actor()
    },
    // Session and turn records (0.7.6): the graph's agent sessions. The
    // agent service writes them under the incarnation it booted; agents
    // read them.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::list)),
        ..read(
            "session.list",
            &["session", "list"],
            get("/v1/sessions"),
            "mdkg.session.list.v1",
        )
        .tools(&[tools::SESSION_LIST])
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::show)),
        ..read(
            "session.show",
            &["session", "show"],
            get("/v1/sessions/{session}"),
            "mdkg.session.show.v1",
        )
        .tools(&[tools::SESSION_SHOW])
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
        .no_actor()
    },
    // One session's turns, or its transitions, a page at a time from a
    // cursor: a viewer's bounded catch-up.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::turns)),
        ..read(
            "session.turns",
            &["session", "turns"],
            get("/v1/sessions/{session}/turns"),
            "mdkg.session.turns.v1",
        )
        .tools(&[tools::SESSION_TURNS])
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::events)),
        ..read(
            "session.events",
            &["session", "events"],
            get("/v1/sessions/{session}/events"),
            "mdkg.session.events.v1",
        )
        .tools(&[tools::SESSION_EVENTS])
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::boot)),
        ..write(
            "session.boot",
            &["session", "boot"],
            post("/v1/sessions:boot"),
            "mdkg.session.boot.v1",
        )
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(
            crate::session::clear_boot_disposition
        )),
        ..write(
            "session.clear_boot_disposition",
            &["session", "clear-boot-disposition"],
            post("/v1/sessions/{session}:clear_boot_disposition"),
            "mdkg.session.clear-boot-disposition.v1",
        )
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::open)),
        ..write(
            "session.open",
            &["session", "open"],
            post("/v1/sessions"),
            "mdkg.session.open.v1",
        )
        .tools(&[tools::SESSION_OPEN])
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::transition)),
        ..write(
            "session.transition",
            &["session", "transition"],
            post("/v1/sessions/{session}:transition"),
            "mdkg.session.transition.v1",
        )
        .tools(&[tools::SESSION_TRANSITION])
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::session::touch)),
        ..write(
            "session.touch",
            &["session", "touch"],
            post("/v1/sessions/{session}:touch"),
            "mdkg.session.touch.v1",
        )
        .tools(&[tools::SESSION_TOUCH])
    },
    // The graph's work queue (0.7.6): event-born items the agent
    // service's rules act on, and each agent's pending work. The service
    // writes them under its session incarnation; agents read them.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::queue::list)),
        ..read(
            "queue.list",
            &["queue", "list"],
            get("/v1/queue"),
            "mdkg.queue.list.v1",
        )
        .tools(&[tools::QUEUE_LIST])
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
        .no_actor()
    },
    mcp_op!(
        queue.show,
        crate::queue::show,
        "Read a queue item",
        "Read one work item and its recorded state.",
        Some(WORK_DATA_NOTICE),
        read(
            &["queue", "show"],
            get("/v1/queue/{item}"),
            "mdkg.queue.show.v1",
        )
    )
    .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
    .no_actor(),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::queue::summary)),
        ..read(
            "queue.summary",
            &["queue", "summary"],
            get("/v1/queue:summary"),
            "mdkg.queue.summary.v1",
        )
        .tools(&[tools::QUEUE_SUMMARY])
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
        .no_actor()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::queue::due)),
        ..read(
            "queue.due",
            &["queue", "due"],
            get("/v1/queue:due"),
            "mdkg.queue.due.v1",
        )
        .store_opening(mdkg_ops::registry::StoreOpening::Snapshot)
        .no_actor()
    },
    mcp_op!(
        queue.enqueue,
        crate::queue::enqueue,
        "Enqueue a work item",
        "Add a work item under an incarnation and idempotency key.",
        Some(WORK_DATA_NOTICE),
        [additive],
        write(
            &["queue", "enqueue"],
            post("/v1/queue"),
            "mdkg.queue.enqueue.v1",
        )
    ),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::queue::claim)),
        ..write(
            "queue.claim",
            &["queue", "claim"],
            post("/v1/queue:claim"),
            "mdkg.queue.claim.v1",
        )
        .tools(&[tools::QUEUE_CLAIM])
        // An unnamed claim takes the next open items: again, it takes more.
        .not_idempotent()
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::queue::complete)),
        ..write(
            "queue.complete",
            &["queue", "complete"],
            post("/v1/queue/{item}:complete"),
            "mdkg.queue.complete.v1",
        )
        .tools(&[tools::QUEUE_COMPLETE])
    },
    mcp_op!(
        queue.cancel,
        crate::queue::cancel,
        "Cancel a work item",
        "Cancel one queued item through its queue state rules.",
        Some(WORK_DATA_NOTICE),
        write(
            &["queue", "cancel"],
            post("/v1/queue/{item}:cancel"),
            "mdkg.queue.cancel.v1",
        )
    ),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::scratch::path)),
        ..read(
            "scratch.path",
            &["scratch", "path"],
            get("/v1/scratch"),
            "mdkg.scratch.path.v1",
        )
    }
    .tools(&[tools::SCRATCH_PATH])
    .coordinator()
    .no_actor(),
    // Mail and channels. An inbox and a thread mark what they show, so each
    // is a write. A wait is a stream that ends at its first match, served as
    // a long poll: a GET answered once with `msg wait`'s envelope; the mark
    // it makes is the command's own, as on the CLI and MCP. A ranged review
    // request opens its round in the send's transaction; its nodes resolve in
    // the graph's files, which a served call in ref mode binds first.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::sending::send)),
        ..write(
            "msg.send",
            &["msg", "send"],
            post("/v1/messages"),
            "mdkg.msg.send.v1",
        )
        .tools(&[tools::CHANNEL_POST, tools::ROOM_POST])
        .not_idempotent()
        .coordinator()
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // Its destination and recipients are read from the graph's committed
    // config, which a served call in ref mode binds first.
    mcp_op!(
        msg.forward,
        crate::mail::forwarding::forward,
        "Forward messages",
        "Forward named messages and acknowledge the forwarded deliveries.",
        Some(WORK_DATA_NOTICE),
        [mail],
        write(
            &["msg", "forward"],
            post("/v1/messages:forward"),
            "mdkg.msg.forward.v1",
        )
    )
    .coordinator()
    .graph_files()
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::reads::thread)),
        ..write(
            "msg.thread",
            &["msg", "thread"],
            post("/v1/contexts:read"),
            "mdkg.msg.thread.v1",
        )
        .tools(&[tools::CHANNEL_READ, tools::ROOM_READ])
        .coordinator()
        // `--no-mark` opens read-only in the handler without creating or upgrading.
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::reads::inbox)),
        ..write(
            "msg.inbox",
            &["msg", "inbox"],
            post("/v1/mailboxes/{mailbox}:read"),
            "mdkg.msg.inbox.v1",
        )
        .tools(&[tools::INBOX])
        .coordinator()
        // `--no-mark` reads a snapshot; marking inbox opens in the handler.
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::reads::wait)),
        ..read(
            "msg.wait",
            &["msg", "wait"],
            get("/v1/mailboxes/{mailbox}:wait"),
            "mdkg.msg.wait.v1",
        )
        .tools(&[tools::INBOX_WAIT])
        .coordinator()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // The pending-mail digest as a computed read of the caller's own unacked
    // mail. Its HTTP route remains a 0.7.3 residual.
    mcp_op!(
        msg.pending,
        crate::mail::reads::pending,
        "Read pending mail",
        "Read the caller's unanswered questions and review requests, oldest first.",
        Some(WORK_DATA_NOTICE),
        [mail],
        read(&["msg", "pending"], None, "mdkg.msg.pending.v1",)
    )
    .coordinator(),
    // Set-based "has the reviewer answered" (0.7.6): many (request,
    // reviewer, after_seq) asks in one store query on a covering index,
    // in place of a paged thread read per reviewer slot. A long read, so
    // a POST to `:read` with the asks in its body: a thousand asks don't
    // fit a GET's request line.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::reads::answered)),
        ..read(
            "msg.answered",
            &["msg", "answered"],
            post("/v1/answers:read"),
            "mdkg.msg.answered.v1",
        )
        .tools(&[tools::MAIL_ANSWERED])
        .coordinator()
    },
    mcp_op!(
        msg.digest,
        crate::mail::reads::digest,
        "Read a mail digest",
        "Summarize the caller's unacked mail within a requested size.",
        Some(WORK_DATA_NOTICE),
        [mail],
        read(&["msg", "digest"], None, "mdkg.msg.digest.v1")
    ),
    // Acking again changes nothing, so an ack is safe to retry.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::acking::ack)),
        ..write(
            "msg.ack",
            &["msg", "ack"],
            post("/v1/mailboxes/{mailbox}:ack"),
            "mdkg.msg.ack.v1",
        )
        .tools(&[tools::ACK])
        .coordinator()
        // A malformed ack touches no store: the handler checks it first.
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // The graph's API events as a stream: `msg watch`, served as
    // `GET /v1/events`.
    OpSpec {
        stream: Some(crate::op::kernel_stream!(crate::events::watch)),
        ..spec(
            "msg.watch",
            Kind::Stream,
            &["msg", "watch"],
            get("/v1/events"),
            "mdkg.msg.watch.v1",
        )
        .capability("msg.watch")
        .coordinator()
        // It reads the graph's id from its files, which a served call in
        // ref mode binds first; the binding ends as the subscription
        // opens, so the stream holds no graph lock.
        .graph_files()
        // The stream handler validates request options (including the
        // `idle_wal=wait` refusals) before touching the store, then opens
        // its reader read-only without recovering or upgrading it.
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // The first event after a cursor that `msg watch`'s selection (and
    // its agent) takes, or none at the timeout: a long poll across queue
    // items, mail and review rounds, the wake of an attached session.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::events::wait)),
        ..read(
            "events.wait",
            &["events", "wait"],
            get("/v1/events:wait"),
            "mdkg.events.wait.v1",
        )
        .tools(&[tools::EVENTS_WAIT])
        .coordinator()
        // As `msg watch`: its graph's id from its files, and a store
        // opened read-only.
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // A read-only sender's output, recorded by the launcher; its nodes
    // resolve in the graph's files.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::importing::import)),
        ..write("msg.import", &["msg", "import"], None, "mdkg.msg.import.v1")
            .class(Class::Launcher)
            .graph_files()
            .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // Mail carried in from another graph, by the operator or that graph's
    // orchestrator, never by this graph's agents: not served, and no MCP
    // tool, since MCP serves agents.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::relay::relay_in)),
        ..write(
            "msg.relay_in",
            &["msg", "relay-in"],
            None,
            "mdkg.msg.relay-in.v1",
        )
        .class(Class::Operator)
        .graph_files()
        .store_opening(mdkg_ops::registry::StoreOpening::Handler)
    },
    // A person's read across mailboxes, outside agent turns: not served until
    // person-signed requests are, and no MCP tool, since MCP serves agents. A
    // person's or the role holder's read across mailboxes; an agent's MCP
    // read is of its own sent mail only (`--mine`).
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::reads::list_mail)),
        ..read("msg.list", &["msg", "list"], None, "mdkg.msg.list.v1")
            .tools(&[tools::MAIL_SENT])
            .class(Class::Operator)
    },
    // Each agent's unacked mail by kind and oldest age, no message in it:
    // for an agent's reports_to, the holder of role:orchestrator, or a
    // person outside an agent's turn. Not served yet.
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::reads::health)),
        ..read("msg.health", &["msg", "health"], None, "mdkg.msg.health.v1")
            .tools(&[tools::MAIL_HEALTH])
    },
    // msg.health with each agent's unanswered questions and decisions, for
    // gauges; the same readers. No HTTP route yet.
    mcp_op!(
        msg.stats,
        crate::mail::reads::stats,
        "Read mail statistics",
        "Read mail counts and ages for the agents the caller may see.",
        Some(WORK_DATA_NOTICE),
        read(&["msg", "stats"], None, "mdkg.msg.stats.v1")
    ),
    OpSpec {
        handler: Some(crate::op::kernel_op!(crate::mail::reads::decisions)),
        ..read(
            "msg.decisions",
            &["msg", "decisions"],
            None,
            "mdkg.msg.decisions.v1",
        )
        .class(Class::Operator)
    },
    mcp_op!(
        channel.create,
        crate::mail::channels::create,
        "Create a channel",
        "Create a channel with the caller and the named members.",
        Some(WORK_DATA_NOTICE),
        [additive],
        write(
            &["channel", "create"],
            post("/v1/channels"),
            "mdkg.channel.create.v1",
        )
    )
    .capability("channels")
    .coordinator()
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    mcp_op!(
        channel.join,
        crate::mail::channels::join,
        "Join a channel",
        "Add the caller or named members subject to channel access.",
        Some(WORK_DATA_NOTICE),
        [additive],
        write(
            &["channel", "join"],
            post("/v1/channels/{name}:join"),
            "mdkg.channel.join.v1",
        )
    )
    .capability("channels")
    .coordinator()
    .store_opening(mdkg_ops::registry::StoreOpening::Handler),
    mcp_op!(
        channel.leave,
        crate::mail::channels::leave,
        "Leave a channel",
        "Remove the caller or named members subject to channel access.",
        Some(WORK_DATA_NOTICE),
        write(
            &["channel", "leave"],
            post("/v1/channels/{name}:leave"),
            "mdkg.channel.leave.v1",
        )
    )
    .capability("channels")
    .coordinator(),
    mcp_op!(
        channel.list,
        crate::mail::reads::channel_list,
        "List channels",
        "List channels with members and the caller's unacked counts.",
        Some(WORK_DATA_NOTICE),
        read(
            &["channel", "list"],
            get("/v1/channels"),
            "mdkg.channel.list.v1",
        )
    )
    .capability("channels")
    .coordinator(),
];
