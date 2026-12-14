//! `mdkg entry`: the ledger's commands.
//!
//! - Every op subcommand builds one op object and hands it to the same
//!   parser ledger blocks and the MCP `entry_update` tool use
//!   (the kernel's `Op::from_object`), so the CLI can't
//!   accept a field a block would refuse, or the reverse.
//! - The actor's class comes from the agent definitions in this graph's
//!   `.mdkg/agents`: believed names, guard rails only.
//! - SHAs are checked against the repository's common directory, never
//!   an agent's checkout (rule 5).
//! - Titles and texts are untrusted data and pass the mail secret filter
//!   before any op reaches the store. Diagnostics never echo them.

use std::io::Read;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use mdkg_api::GraphError;
use mdkg_format::Code;
use serde_json::{Map, Value, json};

/// The ledger's commands.
#[derive(Debug, Subcommand)]
pub enum EntryCommand {
    /// List a node's entries, several nodes' or every node's. Every
    /// requirement in a node's body is listed, `unverified` until its first
    /// verdict records it (`retired` if the body retires it). An unfiltered
    /// list includes the latest recorded completion reason.
    List(ListArgs),
    /// Show one entry and its history.
    Show(ShowArgs),
    /// Check the node's gate: what `done` would refuse for.
    Gate(GateArgs),
    /// Check multiple nodes' gates in one read-only snapshot, with watermark.
    GateMany(GateManyArgs),
    /// Read an actor's roles and write classes from the committed graph.
    Standing {
        #[arg(value_name = "ACTOR")]
        subject: String,
        #[arg(long)]
        json: bool,
    },
    /// Check the task's landing alone: the merges that brought its
    /// reviewed heads in and what no cover holds (condition 2's landing
    /// check), writing nothing.
    Landing(GateArgs),
    /// Check multiple nodes' landings in one read-only snapshot, with watermark.
    LandingOrder(GateManyArgs),
    /// Apply op objects, one JSON object per line, from a file or `-`.
    Update(UpdateArgs),
    /// Open a finding, an issue, a question or a decision.
    #[command(mut_args(only_accepted("add")))]
    Add(OpArgs),
    /// Ask a question on a node.
    #[command(mut_args(only_accepted("ask")))]
    Ask(OpArgs),
    /// Answer a question asked of you, or your own.
    #[command(mut_args(only_accepted("answer")))]
    Answer(OpArgs),
    /// Record an accepted decision, or accept a proposed one (`<entry>`).
    #[command(mut_args(only_accepted("decide")))]
    Decide(OpArgs),
    /// Propose a decision.
    #[command(mut_args(only_accepted("propose")))]
    Propose(OpArgs),
    /// Complete a review round you were asked for (`review.complete`).
    #[command(mut_args(only_accepted("review.complete")))]
    Complete(OpArgs),
    /// Open a finding in your own name on a node an open review round
    /// names you on (`review.finding`), as a reviewer.
    #[command(mut_args(only_accepted("review.finding")))]
    Finding(OpArgs),
    /// Mark a finding fixed at a SHA.
    #[command(mut_args(only_accepted("fix")))]
    Fix(OpArgs),
    /// Verify a finding's fix at a reviewed SHA.
    #[command(mut_args(only_accepted("verify")))]
    Verify(OpArgs),
    /// Attest that a head (`--at`) holds every fix commit of a finding,
    /// or of a requirement a review left unmet (`--commits`): with each
    /// in a main tip, it settles `fixes_unverified` or
    /// `requirements_open`, never verifies the finding or meets the
    /// requirement.
    ///
    /// With `--title` and no entry, it records a finding a review reported
    /// that no one recorded on the ledger, fixed by `--commits` made after
    /// the node's last closed review round, and attests it: the finding is
    /// opened by you, never by a reviewer, so it backs no reviewer's
    /// verdict.
    #[command(mut_args(only_accepted("attest")))]
    Attest(OpArgs),
    /// Reopen a fixed finding (`--at` the reviewed SHA), a verified one whose
    /// fix the latest round's head lacks (by its reviewer, `--at` that head,
    /// `--text` why), or a disputed one.
    #[command(mut_args(only_accepted("reopen")))]
    Reopen(OpArgs),
    /// Reject a finding, or a proposed decision, with a reason.
    #[command(mut_args(only_accepted("reject")))]
    Reject(OpArgs),
    /// Dispute a rejected finding.
    #[command(mut_args(only_accepted("dispute")))]
    Dispute(OpArgs),
    /// Accept a failure as residual (a person or a coordinator).
    #[command(mut_args(only_accepted("residual")))]
    Residual(OpArgs),
    /// Mark a finding a duplicate of another (`--of`).
    #[command(mut_args(only_accepted("duplicate")))]
    Duplicate(OpArgs),
    /// Mark a finding outdated.
    #[command(mut_args(only_accepted("outdated")))]
    Outdated(OpArgs),
    /// Withdraw your own open question.
    #[command(mut_args(only_accepted("withdraw")))]
    Withdraw(OpArgs),
    /// Close an answered question you asked, or a rejected finding.
    #[command(mut_args(only_accepted("close")))]
    Close(OpArgs),
    /// Confirm that a review reported a finding its fixer recorded by
    /// attesting (a person or a coordinator, never its recorder): until
    /// then its attestation settles nothing and its fix covers nothing.
    #[command(mut_args(only_accepted("confirm")))]
    Confirm(OpArgs),
    /// Resolve an issue.
    #[command(mut_args(only_accepted("resolve")))]
    Resolve(OpArgs),
    /// Move an open question or issue to another node (`--to`).
    #[command(mut_args(only_accepted("move")))]
    Move(OpArgs),
    /// Set a requirement's state: met, unmet or waived (`--state`).
    #[command(mut_args(only_accepted("req")))]
    Req(OpArgs),
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// The nodes: ids, qids or unique prefixes. One prints that node's
    /// list as before; several, or none, print a list per node.
    pub node: Vec<String>,
    /// Every node's entries, one list per node (the same as naming none).
    #[arg(long, conflicts_with = "node")]
    pub all: bool,
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long)]
    pub state: Option<String>,
    /// Only entries of this severity: `blocker`, `major`, `minor` or `info`.
    #[arg(long)]
    pub severity: Option<String>,
    #[arg(long)]
    pub asked_of: Option<String>,
    #[arg(long)]
    pub blocking: Option<bool>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    pub node: String,
    /// The entry: `F3`.
    pub entry: String,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct GateArgs {
    pub node: String,
    /// The head to check at (default: this checkout's HEAD).
    #[arg(long)]
    pub at: Option<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct GateManyArgs {
    /// The nodes: ids, qids or unique prefixes.
    #[arg(value_name = "NODE")]
    pub nodes: Vec<String>,
    /// The head to check at (default: this checkout's HEAD).
    #[arg(long)]
    pub at: Option<String>,
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// The node ops act on when they name none.
    pub node: String,
    /// Op objects, one per line; `-` reads stdin.
    #[arg(long)]
    pub op_file: PathBuf,
    #[arg(long)]
    pub json: bool,
}

/// The fields of any op. Each subcommand passes only what it was given;
/// the shared parser refuses a field its op doesn't take.
#[derive(Debug, Args)]
pub struct OpArgs {
    /// The node: an id, a qid or a unique prefix. `verify` and `complete`
    /// take only its full id (`<type>-<uuid>`), as the review request gave
    /// it.
    pub node: String,
    /// The entry the op acts on (`F3`; `R2` for `req`; `V1` for
    /// `complete`).
    pub entry: Option<String>,
    #[arg(long)]
    pub kind: Option<String>,
    #[arg(long)]
    pub title: Option<String>,
    /// The text: a reason, an answer, a note.
    #[arg(long, alias = "reason")]
    pub text: Option<String>,
    /// A finding's severity: `blocker`, `major` (the default), `minor` or
    /// `info`. Any other word blocks a close as `major` does.
    #[arg(long)]
    pub severity: Option<String>,
    /// `path` or `path:line`.
    #[arg(long)]
    pub anchor: Option<String>,
    #[arg(long)]
    pub requirement: Vec<String>,
    #[arg(long)]
    pub asked_of: Option<String>,
    #[arg(long)]
    pub blocking: bool,
    #[arg(long)]
    pub slot: Option<String>,
    #[arg(long = "ref")]
    pub refs: Vec<String>,
    #[arg(long)]
    pub supersedes: Vec<String>,
    /// For a decision: its evidence, a commit SHA, a `path:line` (or a
    /// path) or an http(s) URL; repeat it for more. A bare hex string is
    /// read as a commit, so write a hex-named file as `./<name>`.
    #[arg(long, value_name = "SHA|PATH:LINE|URL")]
    pub evidence: Vec<String>,
    #[arg(long)]
    pub sha: Option<String>,
    /// For `fix`: another commit of the fix, besides `--sha`. For
    /// `attest` on a requirement, or on the finding it records
    /// (`--title`): each of its fix commits. Repeat it, or give several
    /// comma-separated (`--commits a,b`).
    #[arg(long = "commit", visible_alias = "commits", value_delimiter = ',')]
    pub commits: Vec<String>,
    /// For `fix` on a reopened finding, by one of its fixers: these commits
    /// replace every one declared before (recorded as `supersede`).
    #[arg(long)]
    pub supersede: bool,
    /// For `fix` on a fixed or verified finding, by one of its fixers or a
    /// coordinator: the fix commit `--sha` replaces, which has the same
    /// tree (an amend that changed only the commit's identity). It's
    /// recorded as `repoint`, with no reopen and no new round.
    #[arg(long, value_name = "SHA")]
    pub repoint: Option<String>,
    /// The fix scope's paths, boxed so
    /// the command enum stays small.
    #[command(flatten)]
    pub scope: Box<ScopeArgs>,
    #[arg(long)]
    pub at: Option<String>,
    #[arg(long)]
    pub of: Option<String>,
    #[arg(long)]
    pub to: Option<String>,
    /// For `req`: met, unmet or waived.
    #[arg(long)]
    pub state: Option<String>,
    /// For `complete`: `<base>..<sha>`.
    #[arg(long)]
    pub range: Option<String>,
    /// For `complete`: clean or findings.
    #[arg(long)]
    pub verdict: Option<String>,
    /// For `decide`, `req` and `residual`, as the node's coordinator
    /// outside your turn: record a person's ruling, given in chat, as
    /// theirs (with `--ruling`). It counts where their own would, a
    /// round cap override included; the entry keeps you as its recorder.
    #[arg(long = "for", id = "for", value_name = "human:<name>")]
    pub for_person: Option<String>,
    /// With `--for`: the person's words, as they gave them.
    #[arg(long)]
    pub ruling: Option<String>,
    /// For `decide`: the policy a person's decision overrides once.
    /// `round_cap` allows one more code review round on the node.
    /// Counts only for a person's own decision or with `--for` and `--ruling`.
    #[arg(long = "override", id = "override", value_name = "round_cap")]
    pub override_of: Option<String>,
    #[arg(long)]
    pub json: bool,
}

/// [`OpArgs`]' fix scope: `fix`'s declared paths and a verify's watch
/// scope.
#[derive(Debug, Default, Args)]
pub struct ScopeArgs {
    /// For `fix`: a path `--sha` changed that fixes the finding (without
    /// one, every path the fix commits changed counts). Once the finding
    /// is verified, a later commit of the task that edits one of these
    /// paths, or a path the verifier's `--confirm-fix-path` adds, re-flags
    /// it. For `residual` with `--range`: a path whose content failure the
    /// walk didn't cause. Repeat it for more.
    #[arg(long = "path", id = "paths", value_name = "PATH")]
    pub paths: Vec<String>,
    /// For `verify`: a path whose later edit re-flags the finding; give
    /// every path its fix declared, and any more. For `complete` with a
    /// clean verdict: `F<n>:<path>`, for a finding it verifies. Repeat it.
    #[arg(
        long = "confirm-fix-path",
        id = "confirm_fix_paths",
        value_name = "PATH"
    )]
    pub confirm_fix_paths: Vec<String>,
}

impl EntryCommand {
    pub fn json(&self) -> bool {
        match self {
            Self::List(a) => a.json,
            Self::Show(a) => a.json,
            Self::Gate(a) | Self::Landing(a) => a.json,
            Self::GateMany(a) | Self::LandingOrder(a) => a.json,
            Self::Standing { json, .. } => *json,
            Self::Update(a) => a.json,
            Self::Add(a)
            | Self::Ask(a)
            | Self::Answer(a)
            | Self::Decide(a)
            | Self::Propose(a)
            | Self::Complete(a)
            | Self::Finding(a)
            | Self::Fix(a)
            | Self::Verify(a)
            | Self::Attest(a)
            | Self::Reopen(a)
            | Self::Reject(a)
            | Self::Dispute(a)
            | Self::Residual(a)
            | Self::Duplicate(a)
            | Self::Outdated(a)
            | Self::Withdraw(a)
            | Self::Close(a)
            | Self::Confirm(a)
            | Self::Resolve(a)
            | Self::Move(a)
            | Self::Req(a) => a.json,
        }
    }

    /// The command's schema name (`mdkg.<name>.v1`).
    pub fn name(&self) -> &'static str {
        match self {
            Self::List(_) => "entry.list",
            Self::Show(_) => "entry.show",
            Self::Gate(_) => "entry.gate",
            Self::GateMany(_) => "entry.gate-many",
            Self::Standing { .. } => "entry.standing",
            Self::Landing(_) => "entry.landing",
            Self::LandingOrder(_) => "entry.landing-order",
            Self::Update(_) => "entry.update",
            Self::Add(_) => "entry.add",
            Self::Ask(_) => "entry.ask",
            Self::Answer(_) => "entry.answer",
            Self::Decide(_) => "entry.decide",
            Self::Propose(_) => "entry.propose",
            Self::Complete(_) => "entry.complete",
            Self::Finding(_) => "entry.finding",
            Self::Fix(_) => "entry.fix",
            Self::Verify(_) => "entry.verify",
            Self::Attest(_) => "entry.attest",
            Self::Reopen(_) => "entry.reopen",
            Self::Reject(_) => "entry.reject",
            Self::Dispute(_) => "entry.dispute",
            Self::Residual(_) => "entry.residual",
            Self::Duplicate(_) => "entry.duplicate",
            Self::Outdated(_) => "entry.outdated",
            Self::Withdraw(_) => "entry.withdraw",
            Self::Close(_) => "entry.close",
            Self::Confirm(_) => "entry.confirm",
            Self::Resolve(_) => "entry.resolve",
            Self::Move(_) => "entry.move",
            Self::Req(_) => "entry.req",
        }
    }

    /// An op subcommand's arguments.
    fn op_args(&self) -> Option<&OpArgs> {
        match self {
            Self::List(_)
            | Self::Show(_)
            | Self::Gate(_)
            | Self::GateMany(_)
            | Self::Standing { .. }
            | Self::Landing(_)
            | Self::LandingOrder(_)
            | Self::Update(_) => None,
            Self::Add(a)
            | Self::Ask(a)
            | Self::Answer(a)
            | Self::Decide(a)
            | Self::Propose(a)
            | Self::Complete(a)
            | Self::Finding(a)
            | Self::Fix(a)
            | Self::Verify(a)
            | Self::Attest(a)
            | Self::Reopen(a)
            | Self::Reject(a)
            | Self::Dispute(a)
            | Self::Residual(a)
            | Self::Duplicate(a)
            | Self::Outdated(a)
            | Self::Withdraw(a)
            | Self::Close(a)
            | Self::Confirm(a)
            | Self::Resolve(a)
            | Self::Move(a)
            | Self::Req(a) => Some(a),
        }
    }
}

use mdkg_api::entries::ops::{accepts, entry_key};

/// For an op subcommand's help: hides each flag, and the entry argument,
/// whose field its op refuses ([`accepts`]), so the help (and
/// the command reference made from it) lists only what the op accepts.
/// A hidden flag still parses, and the op refuses it, naming it.
fn only_accepted(op: &'static str) -> impl FnMut(clap::Arg) -> clap::Arg {
    move |a| {
        let field = match a.get_id().as_str() {
            "node" | "json" => return a,
            "entry" => entry_key(op),
            f => f,
        };
        if !accepts(op, field) {
            return a.hide(true);
        }
        match (field, kinds_help(op)) {
            ("kind", Some(help)) => a.help(help),
            _ => a,
        }
    }
}

/// The help of `--kind` for an op that takes it: the kinds it accepts.
fn kinds_help(op: &str) -> Option<&'static str> {
    Some(match op {
        "add" => "The entry's kind: question, decision, finding or issue",
        "ask" => {
            "Only `question`, the default. A decision is proposed with `entry propose`, or \
             recorded with `entry decide`"
        }
        _ => return None,
    })
}

#[cfg(test)]
/// The op subcommand stands for, by its name under `entry`.
fn op_of_subcommand(name: &str) -> Option<&'static str> {
    Some(match name {
        "add" => "add",
        "ask" => "ask",
        "answer" => "answer",
        "decide" => "decide",
        "propose" => "propose",
        "complete" => "review.complete",
        "finding" => "review.finding",
        "fix" => "fix",
        "verify" => "verify",
        "attest" => "attest",
        "reopen" => "reopen",
        "reject" => "reject",
        "dispute" => "dispute",
        "residual" => "residual",
        "duplicate" => "duplicate",
        "outdated" => "outdated",
        "withdraw" => "withdraw",
        "close" => "close",
        "confirm" => "confirm",
        "resolve" => "resolve",
        "move" => "move",
        "req" => "req",
        _ => return None,
    })
}

#[cfg(test)]
/// Each `<subcommand> --<flag>` (or `<subcommand> <entry>`) that `entry`'s
/// help lists but whose op refuses it: empty when the help matches what
/// the ops accept. A subcommand that is neither an op nor one of the
/// commands that take no op object is listed as `<subcommand>: no op`,
/// so a new op can't skip the walk by missing from the map.
pub(crate) fn listed_but_refused(entry: &clap::Command) -> Vec<String> {
    const NO_OP_OBJECT: &[&str] = &[
        "list",
        "show",
        "gate",
        "gate-many",
        "standing",
        "landing",
        "landing-order",
        "update",
        "help",
    ];
    let mut out = Vec::new();
    for sub in entry.get_subcommands() {
        let Some(op) = op_of_subcommand(sub.get_name()) else {
            if !NO_OP_OBJECT.contains(&sub.get_name()) {
                out.push(format!("{}: no op", sub.get_name()));
            }
            continue;
        };
        for a in sub.get_arguments() {
            if a.is_hide_set() {
                continue;
            }
            let id = a.get_id().as_str();
            let field = match id {
                "node" | "json" | "help" => continue,
                "entry" => entry_key(op),
                f => f,
            };
            if !accepts(op, field) {
                out.push(match a.get_long() {
                    Some(l) => format!("{} --{l}", sub.get_name()),
                    None => format!("{} <{id}>", sub.get_name()),
                });
            }
        }
    }
    out
}

/// An op subcommand's request: every field given, by the CLI's long
/// names, its help's hidden ones too, so the op refuses one it doesn't
/// take by name, as it always has.
fn request_of(a: &OpArgs) -> Value {
    let mut m = Map::new();
    m.insert("node".into(), a.node.clone().into());
    let mut put = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            m.insert(k.into(), v.clone().into());
        }
    };
    put("entry", &a.entry);
    put("kind", &a.kind);
    put("title", &a.title);
    put("text", &a.text);
    put("severity", &a.severity);
    put("anchor", &a.anchor);
    put("asked_of", &a.asked_of);
    put("slot", &a.slot);
    put("sha", &a.sha);
    put("repoint", &a.repoint);
    put("at", &a.at);
    put("of", &a.of);
    put("to", &a.to);
    put("state", &a.state);
    put("range", &a.range);
    put("verdict", &a.verdict);
    put("for", &a.for_person);
    put("ruling", &a.ruling);
    put("override", &a.override_of);
    let mut list = |k: &str, v: &[String]| {
        if !v.is_empty() {
            m.insert(k.into(), json!(v));
        }
    };
    list("requirement", &a.requirement);
    list("ref", &a.refs);
    list("supersedes", &a.supersedes);
    list("evidence", &a.evidence);
    list("commit", &a.commits);
    list("path", &a.scope.paths);
    list("confirm_fix_paths", &a.scope.confirm_fix_paths);
    if a.blocking {
        m.insert("blocking".into(), true.into());
    }
    if a.supersede {
        m.insert("supersede".into(), true.into());
    }
    Value::Object(m)
}

pub use mdkg_api::entries::records::{GateData, LandingData, ListOutput, ShowData, UpdateData};

/// Runs an `entry` command through the registry's dispatcher: its
/// operation's handler in `mdkg-api`, and its text here.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
    cmd: &EntryCommand,
) -> u8 {
    use crate::dispatch::{run_as, run_body};
    match cmd {
        EntryCommand::List(_) => run_as::<
            mdkg_api::entries::ops::ListRequest,
            mdkg_api::entries::records::ListOutput,
        >(op, matches, global, |d| match d {
            ListOutput::One(d) => print_list("", d),
            ListOutput::Many(d) => {
                for n in &d.nodes {
                    print_list(&format!("{} ", n.node), n);
                }
            }
        }),
        // Text reads as lines, not JSON (e2e UX); `--json` has the record.
        EntryCommand::Show(_) => run_as::<
            mdkg_api::entries::ops::ShowRequest,
            mdkg_api::entries::records::ShowData,
        >(op, matches, global, |d| {
            for r in d.entry.delegated.iter().flatten() {
                println!(
                    "ruling ({}): {}: {}",
                    crate::output::shown_path(&r.op),
                    crate::output::shown_path(&r.line()),
                    crate::output::shown_path(&r.ruling)
                );
            }
            print_fields("", &serde_json::to_value(&d.entry).unwrap_or_default());
            // A transition's note carries a residual's reason.
            for e in &d.history {
                let note = e.note.as_deref().map_or_else(String::new, |n| {
                    format!(": {}", crate::output::shown_path(n))
                });
                println!(
                    "  {} {} {} -> {} by {}{note}",
                    e.seq,
                    e.op,
                    e.from.as_deref().unwrap_or("-"),
                    e.to,
                    crate::output::shown_path(&e.by)
                );
            }
        }),
        EntryCommand::Standing { .. } => run_as::<
            mdkg_api::entries::ops::StandingRequest,
            mdkg_api::entries::ops::StandingData,
        >(op, matches, global, |d| {
            println!("{}: {}", d.actor, d.roles.join(", "));
            println!("  write classes: {}", d.write_classes.join(", "));
            if !d.coordinator_write_classes.is_empty() {
                println!(
                    "  on a subordinate's node: {}",
                    d.coordinator_write_classes.join(", ")
                );
            }
        }),
        EntryCommand::Gate(_) => run_as::<
            mdkg_api::entries::ops::GateRequest,
            mdkg_api::entries::records::GateData,
        >(op, matches, global, |d| {
            use mdkg_api::entries::records::{GateReceiptVerdict, GateRoundVerdict};

            println!("gate {} at {}", if d.ok { "ok" } else { "fails" }, d.at);
            if let Some(round) = &d.final_round {
                println!("  final round: {round}");
            }
            for r in &d.rounds {
                let verdict = match r.verdict {
                    Some(GateRoundVerdict::Clean) => "clean",
                    Some(GateRoundVerdict::Findings) => "findings",
                    None => "unknown",
                };
                let seq = r.seq.map_or_else(|| "-".into(), |seq| seq.to_string());
                println!(
                    "  round {}#{} seq {seq}: {}..{} ({verdict})",
                    r.node, r.round, r.base, r.head
                );
            }
            for r in &d.receipts {
                let verdict = match r.verdict {
                    GateReceiptVerdict::Landed => "landed",
                };
                println!(
                    "  receipt {} seq {}: {}..{} ({verdict})",
                    crate::output::shown_path(&r.wave),
                    r.seq,
                    r.base,
                    r.head
                );
            }
            for (what, list) in [("fails", &d.failures), ("warns", &d.warnings)] {
                for f in list {
                    print_condition(what, f);
                }
            }
            // Settled for `fixes_unverified` or `requirements_open` by
            // attestation, not verified or met.
            for a in &d.attested {
                let entry = value_text(&a["entry"]);
                println!(
                    "  attested: {entry} at {} by {}, not {}",
                    value_text(&a["sha"]),
                    value_text(&a["by"]),
                    if entry.starts_with('R') {
                        "met"
                    } else {
                        "verified"
                    }
                );
            }
            // What the landing check left uncovered.
            for f in d.failures.iter().chain(&d.warnings) {
                for u in f["data"]["uncovered"].as_array().into_iter().flatten() {
                    let paths: Vec<String> = u["paths"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(value_text)
                        .collect();
                    println!(
                        "  uncovered: {} ({}) {}",
                        value_text(&u["commit"]),
                        value_text(&u["why"]),
                        paths.join(", ")
                    );
                }
            }
        }),
        EntryCommand::GateMany(_) => run_as::<
            mdkg_api::entries::batch::GateManyRequest,
            mdkg_api::entries::records::GateManyData,
        >(op, matches, global, |d| {
            println!("gates at {} (upto {})", d.at, d.upto);
            for g in &d.gates {
                println!(
                    "  {} {} at {} (upto {}, {} failures)",
                    g.node,
                    if g.ok { "ok" } else { "fails" },
                    g.at,
                    g.upto,
                    g.failures.len()
                );
            }
        }),
        EntryCommand::Landing(_) => run_as::<
            mdkg_api::entries::ops::LandingRequest,
            mdkg_api::entries::records::LandingData,
        >(op, matches, global, |d| {
            if !d.reviewed {
                println!(
                    "landing at {}: no closed review round's head is there",
                    d.at
                );
                return;
            }
            println!("landing {} at {}", if d.ok { "ok" } else { "fails" }, d.at);
            for l in &d.landings {
                println!(
                    "  landing: {} (first {}, side {})",
                    l.merge, l.first, l.side
                );
            }
            for u in &d.uncovered {
                println!(
                    "  uncovered: {} ({}) {}",
                    u.commit,
                    u.why,
                    u.paths.join(", ")
                );
            }
        }),
        EntryCommand::LandingOrder(_) => run_as::<
            mdkg_api::entries::batch::LandingOrderRequest,
            mdkg_api::entries::records::LandingOrderData,
        >(op, matches, global, |d| {
            println!("landings at {} (upto {})", d.at, d.upto);
            for l in &d.landings {
                println!(
                    "  {} {} (reviewed={}, landings={}, uncovered={})",
                    l.node,
                    if l.ok { "ok" } else { "fails" },
                    l.reviewed,
                    l.landings.len(),
                    l.uncovered.len()
                );
            }
        }),
        // The writes run the handler the registry gives `op`, as every
        // interface does, so a handler change can't leave the CLI behind.
        EntryCommand::Update(a) => {
            let body = read_ops(&a.op_file).map(|lines| json!({"node": a.node, "op": lines}));
            run_body(op, body, global, print_update)
        }
        other => {
            let Some(a) = other.op_args() else {
                return 1;
            };
            run_body(op, Ok(request_of(a)), global, print_update)
        }
    }
}

/// ` [verify after <sha12> (V<n>)]` after a verify round's title in a
/// list line; else nothing.
fn verified_after(e: &mdkg_api::entries::records::EntryRecord) -> String {
    e.verify
        .as_ref()
        .map_or_else(String::new, |v| format!(" [{}]", v.line()))
}

/// ` [for human:<name> (recorded by <actor>): <their words>]` after a list
/// line's title, for an entry a coordinator recorded a person's ruling on
/// (its latest; `entry show` lists each), the words cut to
/// [`RULING_SHOWN`] characters; else nothing.
fn ruled(e: &mdkg_api::entries::records::EntryRecord) -> String {
    let Some(r) = e.delegated.as_ref().and_then(|list| list.last()) else {
        return String::new();
    };
    let words: String = r.ruling.chars().take(RULING_SHOWN).collect();
    let cut = if words.len() < r.ruling.len() {
        "..."
    } else {
        ""
    };
    format!(
        " [{}: {}{cut}]",
        crate::output::shown_path(&r.line()),
        crate::output::shown_path(&words)
    )
}

/// How many characters of a ruling a list line shows.
const RULING_SHOWN: usize = 80;

fn print_list(prefix: &str, list: &mdkg_api::entries::records::ListData) {
    for e in &list.entries {
        println!(
            "{prefix}{} {} {}: {}{}{}",
            e.id,
            e.kind,
            e.state,
            e.title,
            verified_after(e),
            ruled(e)
        );
    }
    if let Some(reason) = &list.done_reason {
        println!("{prefix}done reason: {}", crate::output::shown_path(reason));
    }
}

/// A JSON value as text: strings as they are (escaped), lists joined with
/// commas, objects as `{key: value, ...}`, braced so a nested object's
/// fields read as its own yet stay text, not JSON.
/// Keys are escaped as values are, since a definition can name them, and
/// a null prints as `null`: it can mean something, such as a reset
/// default.
pub(crate) fn value_text(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::String(s) => crate::output::shown_path(s),
        Value::Array(a) => a.iter().map(value_text).collect::<Vec<_>>().join(", "),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, v)| format!("{}: {}", crate::output::shown_path(k), value_text(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        other => other.to_string(),
    }
}

/// An object's fields as text lines, one `key: value` each; a nested
/// object's fields follow its `key:` one indent deeper, so each value
/// reads under the field it belongs to.
pub(crate) fn field_lines(indent: &str, v: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    if let Value::Object(o) = v {
        for (k, v) in o {
            let k = crate::output::shown_path(k);
            match v {
                Value::Object(inner) if !inner.is_empty() => {
                    lines.push(format!("{indent}{k}:"));
                    lines.extend(field_lines(&format!("{indent}  "), v));
                }
                // A list prints one `- ` item a line, an object item's
                // fields under it (review of 4d8a588f), so an item holding
                // `, ` never reads as two (review of 40ae015b).
                Value::Array(items) if !items.is_empty() => {
                    lines.push(format!("{indent}{k}:"));
                    lines.extend(item_lines(&format!("{indent}  "), items));
                }
                _ => lines.push(format!("{indent}{k}: {}", value_text(v))),
            }
        }
    }
    lines
}

/// A list's items as `- ` lines; an object item's first field follows the
/// dash and the rest align under it.
fn item_lines(indent: &str, items: &[Value]) -> Vec<String> {
    let mut lines = Vec::new();
    let under = format!("{indent}  ");
    for item in items {
        match item {
            Value::Object(o) if !o.is_empty() => {
                for (i, line) in field_lines(&under, item).into_iter().enumerate() {
                    if i == 0 {
                        lines.push(format!("{indent}- {}", &line[under.len()..]));
                    } else {
                        lines.push(line);
                    }
                }
            }
            _ => lines.push(format!("{indent}- {}", value_text(item))),
        }
    }
    lines
}

/// An object's fields, as [`field_lines`] gives them.
fn print_fields(indent: &str, v: &Value) {
    for line in field_lines(indent, v) {
        println!("{line}");
    }
}

/// One gate condition: its number, reason and items, then its hint.
fn print_condition(what: &str, f: &Value) {
    let items = value_text(&f["items"]);
    let items = if items.is_empty() || items == "null" {
        String::new()
    } else {
        format!(" ({items})")
    };
    println!(
        "  {what}: condition {} {}{items}",
        value_text(&f["condition"]),
        value_text(&f["reason"])
    );
    // Its facts too: a changed path may be named only there (review of
    // 662cc79c).
    if let Some(data) = f.get("data").filter(|d| !d.is_null()) {
        // Fields a line, as everywhere else in text output (review of
        // 4d8a588f).
        if data.as_object().is_some_and(|o| !o.is_empty()) {
            println!("    data:");
            print_fields("      ", data);
        } else {
            println!("    data: {}", value_text(data));
        }
    }
    if let Some(hint) = f["hint"].as_str().filter(|h| !h.is_empty()) {
        println!("    hint: {}", crate::output::shown_path(hint));
    }
}

fn print_update(d: &UpdateData) {
    for r in &d.results {
        if let Some(code) = &r.code {
            println!("line {}: refused ({code})", r.line);
        }
        if let Some(existing) = &r.existing {
            println!("line {}: already recorded as {existing}", r.line);
        }
        for c in &r.changed {
            println!(
                "{} {} {} -> {}",
                c.entry,
                c.op,
                c.from.as_deref().unwrap_or("-"),
                c.to
            );
        }
        for u in &r.unverified {
            println!("{} not verified ({}): {}", u.entry, u.code, u.reason);
        }
    }
}

/// Op lines from a file or stdin, as the request's list: each non-empty
/// line's JSON object, or null for a line that isn't one, which the
/// operation refuses as that line's `entry.bad_op`.
fn read_ops(path: &Path) -> Result<Vec<Value>, GraphError> {
    let mut text = String::new();
    let read = if path == Path::new("-") {
        std::io::stdin().take(1 << 20).read_to_string(&mut text)
    } else {
        std::fs::File::open(path).and_then(|f| f.take(1 << 20).read_to_string(&mut text))
    };
    read.map_err(|e| {
        GraphError::usage(Code::IoReadFailed, format!("can't read the op file: {e}"))
    })?;
    Ok(text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| match serde_json::from_str::<Value>(l) {
            Ok(v @ Value::Object(_)) => v,
            _ => Value::Null,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_api::entries::{Given, bad_op_flag};
    use mdkg_coord_sqlite::entries;

    /// Every op subcommand's help lists only what its op accepts: the
    /// walk over `entry`'s subcommands finds nothing listed but refused,
    /// and finds the flags a subcommand would list without the hiding.
    #[test]
    fn entry_help_lists_only_what_each_op_accepts() {
        use clap::{Args, Subcommand};
        let entry = EntryCommand::augment_subcommands(clap::Command::new("entry"));
        assert_eq!(listed_but_refused(&entry), Vec::<String>::new());
        let fixture = clap::Command::new("entry")
            .subcommand(OpArgs::augment_args(clap::Command::new("fix")))
            .subcommand(OpArgs::augment_args(clap::Command::new("close")))
            .subcommand(OpArgs::augment_args(clap::Command::new("annotate")));
        let found = listed_but_refused(&fixture);
        // An op subcommand missing from the
        // map is reported, not skipped.
        assert!(found.contains(&"annotate: no op".to_string()), "{found:?}");
        assert!(found.contains(&"fix --text".to_string()), "{found:?}");
        assert!(found.contains(&"fix --ref".to_string()), "{found:?}");
        assert!(!found.contains(&"fix --sha".to_string()), "{found:?}");
        assert!(!found.contains(&"fix <entry>".to_string()), "{found:?}");
        assert!(found.contains(&"close --at".to_string()), "{found:?}");
    }

    /// Review of 662cc79c: a hostile key can't reach the terminal raw, and
    /// a null still shows.
    #[test]
    fn value_text_escapes_keys_and_keeps_nulls() {
        let v = serde_json::json!({"a\u{1b}[2J\nforged": 1, "loop_guard": null});
        let text = value_text(&v);
        assert!(!text.contains('\u{1b}') && !text.contains('\n'), "{text:?}");
        assert!(text.contains("\\u{1b}[2J"), "{text:?}");
        assert!(text.contains("loop_guard: null}"), "{text:?}");
        assert!(text.starts_with('{') && !text.contains('"'), "{text:?}");
        // As fields, nested objects nest by indent and keep nulls; keys
        // stay escaped.
        let v = serde_json::json!({
            "values": {"harness": "claude", "role": "worker"},
            "origins": {"/agents/x/role": {"layer": "definition"}},
            "loop_guard": null,
            "k\u{1b}[2J": 1,
        });
        let lines = field_lines("  ", &v);
        assert!(lines.contains(&"  values:".to_string()), "{lines:#?}");
        assert!(
            lines.contains(&"    harness: claude".to_string()),
            "{lines:#?}"
        );
        assert!(
            lines.contains(&"    /agents/x/role:".to_string()),
            "{lines:#?}"
        );
        assert!(
            lines.contains(&"      layer: definition".to_string()),
            "{lines:#?}"
        );
        assert!(
            lines.contains(&"  loop_guard: null".to_string()),
            "{lines:#?}"
        );
        assert!(lines.iter().all(|l| !l.contains('\u{1b}')), "{lines:#?}");
        // A bad op field's hint names its flag, renamed or positional,
        // and nothing for a key no command takes (review of 6baee0b9).
        assert_eq!(bad_op_flag("title"), Some(Given::Flag("title")));
        assert_eq!(bad_op_flag("refs"), Some(Given::Flag("ref")));
        assert_eq!(bad_op_flag("commits"), Some(Given::Flag("commit")));
        assert_eq!(bad_op_flag("asked_of"), Some(Given::Flag("asked-of")));
        assert_eq!(bad_op_flag("round"), Some(Given::Argument));
        assert_eq!(bad_op_flag("req"), Some(Given::Argument));
        assert_eq!(bad_op_flag("bogus"), None);
        // A list prints `- ` items, an object's fields under it, so a
        // name holding `, ` stays one item; never JSON (reviews of
        // 4d8a588f and 40ae015b).
        let v = serde_json::json!({
            "reviews": [{"by": "terra", "verdict": "clean"}, "plain"],
            "paths": ["src/lib.rs", "alpha, beta"],
        });
        let lines = field_lines("", &v);
        assert_eq!(
            lines,
            [
                "reviews:",
                "  - by: terra",
                "    verdict: clean",
                "  - plain",
                "paths:",
                "  - src/lib.rs",
                "  - alpha, beta",
            ],
            "{lines:#?}"
        );
        assert!(lines.iter().all(|l| !l.contains('"')), "{lines:#?}");
    }

    #[test]
    fn an_op_subcommand_builds_only_the_fields_it_was_given() {
        let a = OpArgs {
            node: "n".into(),
            entry: Some("V1".into()),
            kind: None,
            title: None,
            text: None,
            severity: None,
            anchor: None,
            requirement: vec![],
            asked_of: None,
            blocking: false,
            slot: None,
            refs: vec![],
            supersedes: vec![],
            evidence: vec![],
            sha: None,
            commits: vec![],
            supersede: false,
            repoint: None,
            scope: Box::new(ScopeArgs {
                paths: vec![],
                confirm_fix_paths: vec!["F1:src/a.rs".into()],
            }),
            at: None,
            of: None,
            to: None,
            state: None,
            range: Some("a1..b2".into()),
            verdict: Some("clean".into()),
            for_person: None,
            ruling: None,
            override_of: None,
            json: false,
        };
        let req: mdkg_api::entries::ops::OpRequest =
            serde_json::from_value(request_of(&a)).expect("the handler's request");
        let obj = mdkg_api::entries::ops::object_of("review.complete", &req);
        assert_eq!(
            Value::Object(obj.clone()),
            json!({"op": "review.complete", "round": "V1", "range": "a1..b2", "verdict": "clean",
                   "confirm_fix_paths": ["F1:src/a.rs"]})
        );
        assert!(entries::op::Op::from_object(&obj).is_ok());
    }
}
