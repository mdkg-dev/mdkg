//! Coordination commands: `claim`, `release`, `status`, `sync` and
//! `abandon`, on the shared store in the git common dir.
//!
//! Each command first observes main, so settlement is current, then runs one
//! coordinator command. The command defaults are:
//! - the actor is `--as`, then `$MDKG_ACTOR`, then the worktree's folder name;
//! - claiming a scope you already hold renews the lease (except a turn,
//!   which isn't re-entrant), and `renew` renews all of yours;
//! - leases last 2 hours (`$MDKG_LEASE_TTL_MS` when the store is created);
//! - a lease is exclusive unless `coordination.leases` in the config shares
//!   its path; node files are always exclusive;
//! - main is the `main` branch (`$MDKG_MAIN_REF`);
//! - `$MDKG_NOW_MS` pins the clock, for tests.

use std::path::{Path, PathBuf};

use mdkg_api::GraphError;
use mdkg_api::store::{DEFAULT_TTL_MS, Store};
#[cfg(test)]
use mdkg_coord::{Mode, Scope};

#[cfg(test)]
use mdkg_api::leases::status::turn_here;
#[cfg(test)]
use mdkg_api::leases::status::turn_mark_shaped;

use crate::authority;
#[cfg(test)]
use crate::coord::graph_git::git;
pub(crate) use mdkg_api::leases::model::*;
#[cfg(test)]
use mdkg_api::leases::paths::*;
#[cfg(test)]
use mdkg_api::place::Place;

use crate::output;
use mdkg_format::program::BIN;

// Declared here until `main.rs` is free to declare it (ref mode's seam);
// `crate::coord::graph_git`.
#[path = "graph_git.rs"]
pub(crate) mod graph_git;
#[path = "node_edit.rs"]
pub(crate) mod node_edit;

/// The CLI's clock: `$MDKG_NOW_MS` pins it, for tests. The kernel reads
/// no environment, so the CLI passes this clock to the mail operations.
pub(crate) fn now_ms() -> u64 {
    if let Some(ms) = std::env::var("MDKG_NOW_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        return ms;
    }
    mdkg_format::time::now_ms()
}

/// The lease length a store the CLI opens is created with
/// (`$MDKG_LEASE_TTL_MS`, for tests).
pub(crate) fn ttl_ms() -> u64 {
    std::env::var("MDKG_LEASE_TTL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_TTL_MS)
}

#[cfg(test)]
pub(crate) use mdkg_api::store::store_error;

/// Pushes [`mdkg_api::store::upgrade_notices`] as this command's notices.
pub(crate) fn upgraded(store: &Store) {
    for notice in mdkg_api::store::upgrade_notices(store) {
        crate::output::notice(notice);
    }
}

/// The existing process inputs for the repository trust fingerprint. The
/// shared repository receives the selected paths, never reads the environment.
pub(crate) fn git_config_files() -> Option<Vec<PathBuf>> {
    // A variable set to nothing: what git makes of it isn't ours to guess.
    let named = |var: &str| match std::env::var_os(var) {
        Some(v) if v.is_empty() => Err(()),
        v => Ok(v.map(PathBuf::from)),
    };
    let mut files = Vec::new();
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    match named("GIT_CONFIG_GLOBAL").ok()? {
        Some(file) => files.push(file),
        None => {
            files.extend(home.as_ref().map(|h| h.join(".gitconfig")));
            // An empty XDG_CONFIG_HOME is unset, to git.
            let xdg = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|x| !x.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.map(|h| h.join(".config")));
            files.extend(xdg.map(|x| x.join("git").join("config")));
        }
    }
    if !no_system_config() {
        files.push(
            named("GIT_CONFIG_SYSTEM")
                .ok()?
                .unwrap_or_else(|| "/etc/gitconfig".into()),
        );
    }
    Some(files)
}

/// Whether git skips the system config: `$GIT_CONFIG_NOSYSTEM` read as
/// git reads a boolean, so only a true one skips it.
fn no_system_config() -> bool {
    std::env::var("GIT_CONFIG_NOSYSTEM")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// The config files the in-process graph committer reads its identity
/// from, as `git` reads them for this caller, lowest precedence first:
/// the system file unless `$GIT_CONFIG_NOSYSTEM` is true (the one
/// `$GIT_CONFIG_SYSTEM` names; none when it's set empty), then the global
/// ones: the file `$GIT_CONFIG_GLOBAL` names, or `$XDG_CONFIG_HOME/git/config`
/// (an empty `XDG_CONFIG_HOME` is unset, to git) and `~/.gitconfig`. A
/// `GIT_CONFIG_GLOBAL` set empty or to `/dev/null` names no global file,
/// as for `git`: nothing falls back to `$HOME`'s, so a caller that hid its
/// global config commits only with an identity configured elsewhere, or
/// given in its environment: `GIT_COMMITTER_NAME` and `GIT_COMMITTER_EMAIL`
/// each come ahead of every file, as for `git`.
pub(crate) fn commit_config(
    env: &mdkg_api::config::CallerEnv,
) -> mdkg_git::plumbing::ident::CommitConfig {
    let mut files = Vec::new();
    if !no_system_config() {
        match std::env::var_os("GIT_CONFIG_SYSTEM") {
            Some(file) if file.is_empty() => {}
            Some(file) => files.push(PathBuf::from(file)),
            None => files.push(PathBuf::from("/etc/gitconfig")),
        }
    }
    match std::env::var_os("GIT_CONFIG_GLOBAL").map(PathBuf::from) {
        Some(global) => {
            if !global.as_os_str().is_empty() && global != Path::new("/dev/null") {
                files.push(global);
            }
        }
        None => {
            let home = env.home.as_ref().filter(|h| !h.as_os_str().is_empty());
            let xdg = env
                .xdg_config_home
                .clone()
                .filter(|x| !x.as_os_str().is_empty())
                .or_else(|| home.map(|h| h.join(".config")));
            files.extend(xdg.map(|x| x.join("git/config")));
            files.extend(home.map(|h| h.join(".gitconfig")));
        }
    }
    mdkg_git::plumbing::ident::CommitConfig {
        files,
        home: env.home.clone(),
        cwd: env.cwd.clone(),
        committer_name: std::env::var_os("GIT_COMMITTER_NAME"),
        committer_email: std::env::var_os("GIT_COMMITTER_EMAIL"),
        has_inline_config: std::env::var_os("GIT_CONFIG_PARAMETERS").is_some_and(|v| !v.is_empty())
            || std::env::var_os("GIT_CONFIG_COUNT").is_some_and(|v| !v.is_empty() && v != "0"),
    }
}

/// This program's merge driver command.
pub(crate) fn own_merge_driver() -> Option<String> {
    mdkg_run::program::this_binary()
        .to_str()
        .map(mdkg_git::merge::driver_command)
}

/// Capture lease command inputs at the CLI edge.
pub(crate) fn lease_inputs(actor: Option<String>) -> mdkg_api::leases::inputs::Inputs {
    mdkg_api::leases::inputs::Inputs {
        actor_named: named_actor(actor.as_ref()),
        actor: actor.or_else(|| crate::caller().actor.clone()),
        clock: mdkg_ops::Clock {
            now_ms: now_ms(),
            lease_ttl_ms: ttl_ms(),
        },
        env: authority::inputs(),
        git_config_files: git_config_files(),
        own_merge_driver: own_merge_driver(),
        ref_context: None,
        admission: Default::default(),
        local_store_failure: None,
        // The CLI's own edge: its environment, or the request's scope.
        trust: mdkg_git::WorktreeTrust::current(),
        git_discovery_overridden: mdkg_git::discovery_overridden(),
    }
}

#[cfg(test)]
fn merge_drivers_configured(top: &Path) -> bool {
    mdkg_api::leases::paths::merge_drivers_configured(top, own_merge_driver().as_deref())
}

/// CLI presentation around the one shared repository context.
#[derive(Debug)]
pub(crate) struct Repo {
    pub(crate) inner: mdkg_api::leases::repo::Repo,
}
impl AsRef<mdkg_api::leases::repo::Repo> for Repo {
    fn as_ref(&self) -> &mdkg_api::leases::repo::Repo {
        &self.inner
    }
}
impl std::ops::Deref for Repo {
    type Target = mdkg_api::leases::repo::Repo;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl Repo {
    pub(crate) fn open(root: &Path) -> Result<Self, GraphError> {
        let config_files = git_config_files();
        mdkg_api::leases::repo::Repo::open(root, config_files.as_deref(), own_merge_driver())
            .map(|inner| Self { inner })
    }
    pub(crate) fn actor(&self, flag: Option<String>) -> String {
        self.inner
            .actor(flag.or_else(|| crate::caller().actor.clone()))
    }
}

/// A lease's age for text output: `12 min`, `1h 5m`.
fn age_text(ms: u64) -> String {
    let mins = ms / 60_000;
    if mins >= 60 {
        format!("{}h {}m", mins / 60, mins % 60)
    } else {
        format!("{mins} min")
    }
}

/// What text output says of a lease's paths: `, clean`, `, committed`,
/// `, uncommitted changes`, or nothing when it isn't known.
fn paths_text(l: &LeaseRecord) -> &'static str {
    match (l.clean, l.committed) {
        (Some(true), Some(true)) => {
            ", committed and clean: its owner's `release --committed` releases it"
        }
        (Some(true), _) => ", clean",
        (Some(false), _) => ", uncommitted changes",
        (None, _) => "",
    }
}

fn print_claim(d: &ClaimData) {
    if d.claims.is_empty() {
        print_claimed(&d.lease, d.renewed);
    } else {
        for c in &d.claims {
            print_claimed(&c.lease, c.renewed);
        }
    }
}

fn print_claimed(lease: &LeaseRecord, renewed: bool) {
    let verb = if renewed { "renewed" } else { "claimed" };
    let shared = if lease.mode == "shared" {
        " shared"
    } else {
        ""
    };
    println!(
        "{}",
        output::shown(&format!(
            "{verb}{shared} {}{} as {} {} ({})",
            lease.scope,
            NodeName::suffix(lease.node.as_ref()),
            lease.owner,
            lease_term_text(lease, None),
            lease.id
        ))
    );
}

fn print_holds(d: &mdkg_api::leases::holds::HoldsOutput) {
    match (&d.data.lease, &d.actor) {
        (Some(l), Some(_)) => println!(
            "{}",
            output::shown(&format!(
                "held: {} by {} {}",
                l.scope,
                l.owner,
                lease_term_text(l, None)
            ))
        ),
        (None, Some(actor)) => println!(
            "{}",
            output::shown(&format!("not held: {} by {actor}", d.scope))
        ),
        (Some(l), None) => {
            let term = l
                .session
                .as_ref()
                .map_or_else(String::new, |_| format!(", {NO_LEASE_TERM}"));
            println!(
                "{}",
                output::shown(&format!(
                    "held: {}{} ({}{term}{}{})",
                    l.scope,
                    NodeName::suffix(l.node.as_ref()),
                    l.id,
                    l.age_ms
                        .map_or(String::new(), |ms| format!(", age {}", age_text(ms))),
                    paths_text(l)
                ))
            );
        }
        (None, None) => println!(
            "{}",
            output::shown(&format!(
                "not held: {}{}",
                d.scope,
                d.claim.as_deref().unwrap_or_default()
            ))
        ),
    }
}

fn print_release(d: &ReleaseOutput, selection: Option<ReleaseSelection>) {
    match d {
        ReleaseOutput::One(d) => {
            if d.releases.is_empty() {
                print_released(&d.lease);
            } else {
                for r in &d.releases {
                    print_released(&r.lease);
                }
            }
        }
        ReleaseOutput::Many(d) => {
            if d.released.is_empty() && d.failed.is_empty() {
                let what = match selection.unwrap_or(ReleaseSelection::All) {
                    ReleaseSelection::All => "active",
                    ReleaseSelection::Clean => "clean",
                    ReleaseSelection::Committed => "committed",
                };
                println!("no {what} leases to release");
            }
            for l in &d.released {
                print_released(l);
            }
            for k in &d.failed {
                let what = if k.why == KeptWhy::Uncertain {
                    "maybe released"
                } else {
                    "not released"
                };
                println!(
                    "{}",
                    output::shown(&format!("{what} {} ({})", k.lease.scope, k.lease.id))
                );
                println!("  {}", output::shown(&k.reason));
            }
            for k in &d.skipped {
                println!(
                    "{}",
                    output::shown(&format!("kept {} ({})", k.lease.scope, k.lease.id))
                );
                println!("  {}", output::shown(&k.reason));
            }
        }
    }
}

fn print_released(lease: &LeaseRecord) {
    println!(
        "{}",
        output::shown(&format!("released {} ({})", lease.scope, lease.id))
    );
}

fn print_renew(d: &RenewData) {
    if d.renewed.is_empty() && d.not_renewed.is_empty() && d.kept.is_empty() {
        println!("no active leases to renew");
    }
    for l in &d.renewed {
        println!(
            "{}",
            output::shown(&format!(
                "renewed {} {} ({})",
                l.scope,
                lease_term_text(l, None),
                l.id
            ))
        );
    }
    for l in &d.not_renewed {
        println!(
            "{}",
            output::shown(&format!(
                "not renewed {} (no changes here) {} ({})",
                l.scope,
                lease_term_text(l, None),
                l.id
            ))
        );
    }
    for l in &d.kept {
        let detail = if l.session.is_some() {
            ""
        } else {
            ": just claimed, renewed once it has changes"
        };
        println!(
            "{}",
            output::shown(&format!(
                "kept {} {} ({}){detail}",
                l.scope,
                lease_term_text(l, None),
                l.id
            ))
        );
    }
}

/// `mdkg lease`: asking about leases other actors hold.
#[derive(Debug, clap::Subcommand)]
pub enum LeaseCommand {
    /// Ask the actor holding a node or path to give it up: direct mail of
    /// kind `question` to the holder, copied to whoever you report to.
    ///
    /// A path lease whose holder has committed its work there since
    /// claiming it, and that no worktree has uncommitted, is released for
    /// the holder at once: you may claim it now, and the holder gets one
    /// `notice` saying so instead of the question. Otherwise the holder
    /// answers with a normal reply, and releasing stays its own act. The
    /// mail's context is `lease:<lease id>:<you>`, one conversation per
    /// lease and asker (asking again adds to it), and a data part names the
    /// path, you and the reason.
    #[command(after_help = examples!(
        "lease request src/parser.rs --reason \"a security fix needs one commit here\""
    ))]
    Request {
        /// The node id or path you need, as you'd claim it.
        target: String,
        /// Why you need it, for the holder.
        #[arg(long)]
        reason: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Lease figures per path or node for a window: claims granted, claims
    /// refused because another lease held the scope, how long leases were
    /// held (claim to release, expiry or commit) and how long refused
    /// actors waited until a claim of the same scope was granted.
    ///
    /// Read from the coordinator's hash-chained log, so any window the log
    /// covers can be asked about. Times are the coordinator's own. Reads
    /// only; nothing is written.
    #[command(after_help = examples!(
        "lease stats",
        "lease stats --since 24h --json"
    ))]
    Stats {
        /// How far back to look: a whole number of days, hours or minutes
        /// (`7d`, `24h`, `90m`).
        #[arg(long, default_value = "7d")]
        since: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

impl LeaseCommand {
    pub fn name(&self) -> &'static str {
        match self {
            LeaseCommand::Request { .. } => "lease.request",
            LeaseCommand::Stats { .. } => "lease.stats",
        }
    }

    pub fn json(&self) -> bool {
        match self {
            LeaseCommand::Request { json, .. } | LeaseCommand::Stats { json, .. } => *json,
        }
    }
}

/// This family keeps only text printers for its registry operations.
pub(crate) fn run_moved(
    op: &'static mdkg_api::OpSpec,
    matches: &clap::ArgMatches,
    global: crate::dispatch::Global<'_>,
) -> u8 {
    match op.name {
        "lease.renew" => crate::dispatch::run_as::<
            mdkg_api::leases::renew::RenewRequest,
            mdkg_api::leases::model::RenewData,
        >(op, matches, global, print_renew),
        "lease.release" => {
            let args = matches
                .subcommand_matches("release")
                .expect("release arguments");
            let selection = if args.get_flag("all") {
                Some(ReleaseSelection::All)
            } else if args.get_flag("clean") {
                Some(ReleaseSelection::Clean)
            } else if args.get_flag("committed") {
                Some(ReleaseSelection::Committed)
            } else {
                None
            };
            crate::dispatch::run_as::<
                mdkg_api::leases::release::ReleaseRequest,
                mdkg_api::leases::model::ReleaseOutput,
            >(op, matches, global, |d| print_release(d, selection))
        }

        "lease.claim" => crate::dispatch::run_as::<
            mdkg_api::leases::claim::ClaimRequest,
            mdkg_api::leases::model::ClaimData,
        >(op, matches, global, print_claim),
        // Typed: its text's claim hint is the kernel's translation of the
        // scope, which the JSON leaves out.
        "lease.holds" => {
            let json = global.json;
            let report = crate::dispatch::typed_request(op, matches).map_or_else(
                crate::output::Report::failed,
                |req| {
                    crate::dispatch::typed_call::<
                        mdkg_api::leases::holds::HoldsRequest,
                        mdkg_api::leases::holds::HoldsOutput,
                    >(op, req, global)
                },
            );
            crate::output::emit("holds", json, report, print_holds)
        }
        "lease.request" => crate::dispatch::run_as::<
            mdkg_api::leases::request::Request,
            mdkg_api::leases::request::LeaseRequestData,
        >(op, matches, global, print_lease_request),
        "coordination.status" => {
            // The text's clock and `--mine`, which the reply's JSON leaves
            // out: the one reading the call runs at, and the flag.
            let now = now_ms();
            let mine = crate::dispatch::typed_request::<mdkg_api::leases::status::StatusRequest>(
                op, matches,
            )
            .is_ok_and(|req| req.mine);
            let json = global.json;
            let report = crate::dispatch::checked_report_at::<
                mdkg_api::leases::status::StatusRequest,
            >(op, matches, global, Some(now));
            crate::dispatch::emit_as(op, &op.cli.join("."), json, report, |out| {
                print_status(out, now, mine)
            })
        }
        "lease.stats" => crate::dispatch::run_as::<
            mdkg_api::leases::stats::StatsRequest,
            mdkg_api::leases::model::LeaseStatsData,
        >(op, matches, global, print_lease_stats),
        "changeset.sync" => crate::dispatch::run_as::<
            mdkg_api::leases::changeset::SyncRequest,
            mdkg_api::leases::changeset::SyncData,
        >(op, matches, global, print_sync),
        "changeset.abandon" => crate::dispatch::run_as::<
            mdkg_api::leases::changeset::AbandonRequest,
            mdkg_api::leases::changeset::AbandonData,
        >(op, matches, global, print_abandon),
        _ => crate::dispatch::run(op, matches, global),
    }
}

fn print_lease_stats(d: &LeaseStatsData) {
    let mins = |ms: u64| ms / 60_000;
    println!(
        "since {}: {} claims, {} conflicts; held {} times (median {} min, p90 {} min, max {} min); waited {} times (median {} min, p90 {} min, max {} min); {} held now",
        d.since,
        d.claims,
        d.conflicts,
        d.holds.count,
        mins(d.holds.median_ms),
        mins(d.holds.p90_ms),
        mins(d.holds.max_ms),
        d.waits.count,
        mins(d.waits.median_ms),
        mins(d.waits.p90_ms),
        mins(d.waits.max_ms),
        d.open
    );
    for s in &d.scopes {
        println!(
            "{}",
            output::shown(&format!(
                "{}: {} claims, {} conflicts, held median {} min (max {}), waited {} times (max {} min)",
                s.scope,
                s.claims,
                s.conflicts,
                mins(s.holds.median_ms),
                mins(s.holds.max_ms),
                s.waits.count,
                mins(s.waits.max_ms)
            ))
        );
    }
}

pub use mdkg_api::leases::request::LeaseRequestData;

fn print_lease_request(d: &LeaseRequestData) {
    for r in &d.requests {
        if r.released {
            println!(
                "{}",
                output::shown(&format!(
                    "released {}'s lease {} on {} for you: its work there is committed \
                     and clean; claim it now. Told {} by notice {} #{}",
                    r.lease.owner,
                    r.lease.id,
                    r.lease.scope,
                    r.lease.owner,
                    r.sent.message.message_id,
                    r.sent.message.seq
                ))
            );
            continue;
        }
        println!(
            "{}",
            output::shown(&format!(
                "asked {} for {} ({}): sent {} #{} to {}",
                r.lease.owner,
                r.lease.scope,
                r.lease.id,
                r.sent.message.message_id,
                r.sent.message.seq,
                r.sent.message.to.join(", ")
            ))
        );
        if let Some(copy) = &r.copied {
            println!(
                "{}",
                output::shown(&format!(
                    "copied {} as notice {} #{}",
                    copy.message.to.join(", "),
                    copy.message.message_id,
                    copy.message.seq
                ))
            );
        }
    }
}

#[cfg(test)]
pub(crate) fn graph_status(repo: &Repo) -> Option<GraphStatus> {
    let mut notices = Vec::new();
    let graph = mdkg_api::leases::status::graph_status(repo, &mut notices);
    notices.into_iter().for_each(output::notice);
    graph
}

/// What git's post-commit hook gives back (`lease.committed`,
/// [`mdkg_api::leases::release::after_commit`]): the path leases
/// `release --committed` releases for `actor`, when this worktree is
/// named after it. The scopes released.
pub(crate) fn release_after_commit(root: &Path, actor: &str) -> Result<Vec<String>, GraphError> {
    let mut notices = Vec::new();
    let released = mdkg_api::leases::release::after_commit(
        crate::dispatch::library(root),
        &lease_inputs(None),
        actor,
        &mut notices,
    );
    notices.into_iter().for_each(output::notice);
    released
}

/// Whether the actor was named (`--as`, then `$MDKG_ACTOR`) rather than
/// taken from the worktree's folder name, resolved exactly as
/// [`Repo::actor`] resolves it: a blank `--as` hides `$MDKG_ACTOR`.
pub(crate) fn named_actor(flag: Option<&String>) -> bool {
    mdkg_ops::caller::named(flag.map(String::as_str), crate::caller().actor.as_deref()).is_some()
}

/// The lease's term, with the time left when the caller supplies a clock.
pub(crate) fn lease_term_text(l: &LeaseRecord, now: Option<u64>) -> String {
    if l.session.is_some() {
        return format!("with {NO_LEASE_TERM}");
    }
    let Some(now) = now else {
        return format!("until {}", l.until);
    };
    let mins = l.deadline_ms.saturating_sub(now).div_ceil(60_000);
    if l.expiring == Some(true) {
        format!(
            "until {} (expires in {mins} min; `{BIN} renew` extends it)",
            l.until
        )
    } else if mins >= 60 {
        format!("until {} ({}h {}m left)", l.until, mins / 60, mins % 60)
    } else {
        format!("until {} ({mins} min left)", l.until)
    }
}

fn print_status(out: &mdkg_api::leases::status::StatusOutput, now: u64, mine: bool) {
    let d = &out.data;
    // Scopes, owners, files and states come from other actors, and
    // older stores held them unchecked: every line is escaped.
    let say = |line: String| println!("{}", output::shown(&line));
    let settling = d
        .graph
        .as_ref()
        .and_then(|g| g.name.as_deref())
        .unwrap_or(d.main.as_str());
    say(format!("acting as {}; settling on {}", d.actor, settling));
    // Yours first, then everyone else's, each in the store's order.
    let (yours, theirs): (Vec<&LeaseRecord>, Vec<&LeaseRecord>) =
        d.leases.iter().partition(|l| l.mine == Some(true));
    let shown: Vec<&LeaseRecord> = if mine {
        yours
    } else {
        yours.into_iter().chain(theirs).collect()
    };
    if shown.is_empty() {
        say(format!(
            "no active leases{}",
            if mine { " of yours" } else { "" }
        ));
    }
    for l in &shown {
        let shared = if l.shared_with.is_empty() {
            String::new()
        } else {
            format!(" shared with {}", l.shared_with.join(", "))
        };
        let idle = if l.idle == Some(true) {
            " (idle: no changes in its owner's worktree, no turn running)"
        } else {
            ""
        };
        let age = l.age_ms.map_or(String::new(), |ms| {
            format!("; age {}{}", age_text(ms), paths_text(l))
        });
        let branch = l
            .branch
            .as_ref()
            .map_or(String::new(), |b| format!(" on branch {b}"));
        say(format!(
            "lease {} {}{}{branch} by {}{shared} {}{age}{idle}",
            l.id,
            l.scope,
            NodeName::suffix(l.node.as_ref()),
            l.owner,
            lease_term_text(l, Some(now))
        ));
        for c in &l.merge_conflicts {
            say(format!(
                "  conflicts at merge with {}'s branch: {}",
                c.owner,
                c.paths.join(", ")
            ));
        }
    }
    let idle = shown.iter().filter(|l| l.idle == Some(true)).count();
    if idle > 0 {
        say(format!(
            "{idle} idle lease(s) block others for nothing: renew won't keep them, and their \
                 owners can give them up now with `{BIN} release <path>`"
        ));
    }
    let others = d.leases.len() - shown.len();
    if others > 0 {
        say(format!(
            "{others} more held by others (`{BIN} status` lists them)"
        ));
    }
    for l in &d.expired {
        say(format!(
            "expired {} {}{} by {} at {}; claim it again to keep it",
            l.id,
            l.scope,
            NodeName::suffix(l.node.as_ref()),
            l.owner,
            l.until
        ));
    }
    if d.queue.is_empty() {
        say("nothing waiting to merge".to_string());
    }
    for m in &d.mail {
        say(format!("mail: {} unacked for {}", m.unacked, m.mailbox));
    }
    for c in &d.queue {
        let after = if c.depends_on.is_empty() {
            String::new()
        } else {
            format!(" after {}", c.depends_on.join(", "))
        };
        say(format!(
            "{} {} on {}{after}: {}",
            c.id,
            c.state,
            c.branch.as_deref().unwrap_or("-"),
            c.files.join(", ")
        ));
    }
    for w in &d.work {
        say(format!(
            "{}{} {} by {} since {}",
            w.scope,
            NodeName::suffix(w.node.as_ref()),
            w.status,
            w.actor,
            w.since
        ));
    }
}

fn print_sync(d: &mdkg_api::leases::changeset::SyncData) {
    for c in &d.stacked {
        println!("stacked on {c}");
    }
    if d.up_to_date {
        println!("up to date");
    }
}

fn print_abandon(d: &mdkg_api::leases::changeset::AbandonData) {
    if !d.abandoned.is_empty() {
        println!("abandoned {}", d.abandoned.join(", "));
    }
    if !d.rounds.is_empty() {
        println!("closed review rounds {}", d.rounds.join(", "));
    }
    if !d.contained.is_empty() {
        println!(
            "({}: their commit contains abandoned work)",
            d.contained.join(", ")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord::Coordinator;
    use mdkg_graph::config;

    /// Only mdkg's node-file driver, exactly as install writes it for this
    /// binary, leaves the merge advisory on; any other driver, ours with any
    /// other command (a worker's script given the driver's arguments, say),
    /// or ours as the default turns it off.
    #[test]
    fn only_mdkg_s_own_merge_driver_keeps_the_advisory() {
        let ours = mdkg_git::merge::driver_command("/opt/my tools/mdkg");
        let own = Some(ours.as_str());
        let entry = |k: &str, v: &str| format!("{k}\n{v}\0");
        assert!(!other_merge_driver(
            entry("merge.mdkg-node.driver", &ours).as_bytes(),
            own
        ));
        assert!(other_merge_driver(
            entry("merge.mdkg-node.driver", &ours).as_bytes(),
            None
        ));
        let disguised = mdkg_git::merge::driver_command("/tmp/worker-script");
        for other in [
            entry("merge.mdkg-node.driver", "touch x"),
            entry("merge.mdkg-node.driver", &disguised),
            entry("merge.boom.driver", &ours),
            entry("merge.mdkg-node.driver", &ours) + &entry("merge.boom.driver", "x"),
            entry("merge.mdkg-node.driver", &ours) + &entry("merge.default", "mdkg-node"),
            "merge.mdkg-node.driver\0".to_string(),
        ] {
            assert!(other_merge_driver(other.as_bytes(), own), "{other}");
        }
        assert!(!other_merge_driver(
            entry("merge.default", "text").as_bytes(),
            own
        ));
    }

    /// A worker-written `merge.mdkg-node.driver` running its own command
    /// turns the advisory off; the probe never runs a driver the graph's
    /// committed `.mdkg/.gitattributes` selects, since mdkg's git reads
    /// attributes from the empty tree, so status starts no driver process.
    #[test]
    fn the_merge_probe_runs_no_driver_the_committed_attributes_select() {
        let top = std::env::temp_dir().join(format!("mdkg-merge-probe-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(top.join(".mdkg/work")).unwrap();
        let top = std::fs::canonicalize(top).unwrap();
        crate::test_git::init(&top, "main");
        git_in(&top, &["config", "user.name", "t"]);
        git_in(&top, &["config", "user.email", "t@example.invalid"]);
        let marker = top.join("driver-ran");
        let program = top.join("worker-script");
        std::fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&program).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&program, perms).unwrap();
        let command = mdkg_git::merge::driver_command(program.to_str().unwrap());
        git_in(&top, &["config", "merge.mdkg-node.driver", &command]);
        std::fs::write(
            top.join(".mdkg/.gitattributes"),
            "/work/*.md merge=mdkg-node\n",
        )
        .unwrap();
        let node = top.join(".mdkg/work/fix-login.md");
        std::fs::write(&node, "# Overview\n").unwrap();
        git_in(&top, &["add", "-A"]);
        git_in(&top, &["commit", "-qm", "base"]);
        let mut heads = Vec::new();
        for side in ["a", "b"] {
            git_in(&top, &["checkout", "-qb", side, "main"]);
            std::fs::write(&node, format!("# Overview\n\n# Progress ({side})\n")).unwrap();
            git_in(&top, &["commit", "-qam", side]);
            heads.push(head_commit(&top).unwrap());
        }
        assert!(merge_drivers_configured(&top));
        let scope = Scope::new(".mdkg/work");
        let paths = merge_tree_conflicts(&top, &heads[0], &heads[1], &scope).unwrap();
        assert_eq!(paths, vec![".mdkg/work/fix-login.md".to_string()]);
        assert!(!marker.exists(), "the probe ran the merge driver");
        // Git's own merge reads the committed attributes and runs it.
        git_in(&top, &["merge-tree", "--write-tree", &heads[0], &heads[1]]);
        assert!(marker.exists(), "the attributes don't select the driver");
        std::fs::remove_dir_all(&top).ok();
    }

    fn turn_context(actor: &str, cwd: &Path) -> mdkg_session::hooks::TurnContext {
        mdkg_session::hooks::TurnContext {
            actor: actor.into(),
            harness: mdkg_session::Harness::Claude,
            session: None,
            cwd: cwd.to_path_buf(),
            starting_head: None,
        }
    }

    /// `turn_here` is true only for a live, locked record of this common
    /// directory naming the actor; every other case is false, and a mark
    /// shaped like a path is never looked up.
    #[test]
    fn a_turn_is_here_only_when_its_live_record_names_the_actor() {
        let dir = std::env::temp_dir().join(format!("mdkg-turn-here-{}", uuid::Uuid::now_v7()));
        let (common, other) = (dir.join("a/.git"), dir.join("b/.git"));
        std::fs::create_dir_all(&common).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let mark = uuid::Uuid::now_v7().to_string();
        // No record.
        assert!(!turn_here(&common, &mark, "orch"));
        let live =
            mdkg_session::hooks::record_turn_context(&common, &mark, &turn_context("orch", &dir))
                .unwrap();
        assert!(turn_here(&common, &mark, "orch"));
        // Another actor, or another repository's common directory.
        assert!(!turn_here(&common, &mark, "worker"));
        assert!(!turn_here(&other, &mark, "orch"));
        // Marks a turn id can't be: never looked up, even where a file of
        // that name would exist.
        for bad in [
            "",
            "..",
            "../a",
            "a/b",
            "/abs",
            "a.b",
            "a b",
            "a%2f",
            &"x".repeat(121),
        ] {
            assert!(!turn_mark_shaped(bad), "{bad:?}");
            assert!(!turn_here(&common, bad, "orch"), "{bad:?}");
        }
        assert!(turn_mark_shaped(&"x".repeat(120)));
        drop(live);
        // The turn ended: its record is gone.
        assert!(!turn_here(&common, &mark, "orch"));
        // A leftover record nobody holds the lock on is stale.
        let turns = mdkg_session::hooks::dir(&common).join("turns");
        std::fs::create_dir_all(&turns).unwrap();
        std::fs::write(
            turns.join(format!("{mark}.json")),
            serde_json::to_vec(&turn_context("orch", &dir)).unwrap(),
        )
        .unwrap();
        assert!(!turn_here(&common, &mark, "orch"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn repository_and_git_caches_do_not_cross_trust_contexts() {
        // Files only: a minimal unborn repository needs no Git mutation.
        let root = std::env::temp_dir().join(format!("mdkg-trust-cache-{}", uuid::Uuid::now_v7()));
        for name in [".git/objects", ".git/refs"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            root.join(".git/config"),
            "[core]\nrepositoryformatversion = 0\nbare = false\n",
        )
        .unwrap();
        let root = std::fs::canonicalize(root).unwrap();
        let discovery = mdkg_git::WorktreeTrust::default();
        let trusted = mdkg_git::WorktreeTrust {
            common: Some(root.join(".git")),
            worktree: Some(root.clone()),
        };
        for bad in [
            mdkg_git::WorktreeTrust {
                common: Some(root.join("wrong")),
                worktree: None,
            },
            mdkg_git::WorktreeTrust {
                common: None,
                worktree: Some(root.join("wrong")),
            },
        ] {
            mdkg_git::with_worktree_trust(&bad, || {
                mdkg_git::with_worktree_trust(&discovery, || {
                    Repo::open(&root).unwrap();
                    assert_eq!(git::common_dir(&root).unwrap(), root.join(".git"));
                });
                // Neither cache may reuse the successful unpinned check.
                assert!(Repo::open(&root).is_err());
                assert!(git::common_dir(&root).is_err());
                mdkg_git::with_worktree_trust(&trusted, || {
                    Repo::open(&root).unwrap();
                    assert_eq!(git::common_dir(&root).unwrap(), root.join(".git"));
                });
                assert!(Repo::open(&root).is_err());
                assert!(git::common_dir(&root).is_err());
            });
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A fresh git repository with one commit, in its own temp folder.
    fn git_repo(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "mdkg-coord-open-{name}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(dir.join("sub")).expect("dir");
        std::fs::write(dir.join("sub/x"), "x").expect("file");
        crate::test_git::init(&dir, "main");
        for args in [
            &["add", "."][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "x",
            ],
        ] {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .is_ok_and(|s| s.success());
            assert!(ok, "git {args:?}");
        }
        std::fs::canonicalize(dir).expect("canonical")
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "git {args:?}");
    }

    /// A worktree replaced at the same path by
    /// another repository's is checked afresh, so its commands reach the
    /// new repository's store, not the old one's.
    #[test]
    #[cfg(unix)]
    fn a_worktree_replaced_at_the_same_path_is_checked_again() {
        let (a, b) = (git_repo("wa"), git_repo("wb"));
        let w = a.with_file_name(format!(
            "{}-w",
            a.file_name().and_then(|n| n.to_str()).unwrap_or("a")
        ));
        let w_str = w.to_str().expect("utf-8").to_string();
        git_in(&a, &["worktree", "add", "-q", "-b", "wa", &w_str]);
        let w = std::fs::canonicalize(&w).expect("canonical");
        assert_eq!(Repo::open(&w).expect("a's worktree").top, w);
        assert_eq!(git::common_dir(&w).expect("common"), a.join(".git"));
        // Kept: a second open asks git nothing new and agrees.
        assert_eq!(Repo::open(&w).expect("again").top, w);
        // A's worktree goes; B's takes the same path.
        git_in(&a, &["worktree", "remove", "--force", &w_str]);
        git_in(&b, &["worktree", "add", "-q", "-b", "wb", &w_str]);
        let reopened = Repo::open(&w).expect("b's worktree");
        assert_eq!(reopened.top, w);
        assert_eq!(
            git::common_dir(&w).expect("common"),
            b.join(".git"),
            "the old repository's checkout was served"
        );
        // A `.git` file rewritten in place (the same inode) is checked
        // again: pointed at nothing, it's refused, not served.
        let entry = w.join(".git");
        assert_eq!(Repo::open(&w).expect("kept").top, w);
        std::fs::write(&entry, "gitdir: /nonexistent/mdkg-test\n").expect("rewrite");
        assert!(Repo::open(&w).is_err(), "a rewritten .git was served");
        for dir in [&w, &a, &b] {
            std::fs::remove_dir_all(dir).ok();
        }
    }

    /// A `.git` appearing between the root and
    /// the top it was found under is seen, valid or not.
    #[test]
    #[cfg(unix)]
    fn a_nearer_git_appearing_is_checked_again() {
        let a = git_repo("nest");
        let sub = a.join("sub");
        let first = Repo::open(&sub).expect("sub");
        assert_eq!(
            (first.top.clone(), first.prefix.as_str()),
            (a.clone(), "sub/")
        );
        // A repository made in the subfolder: it's its own top now.
        crate::test_git::init(&sub, "main");
        let inner = Repo::open(&sub).expect("inner");
        assert_eq!(
            (inner.top.clone(), inner.prefix.as_str()),
            (sub.clone(), "")
        );
        assert_eq!(git::common_dir(&sub).expect("common"), sub.join(".git"));
        // An unusable `.git` there instead: checked, so refused, not served.
        std::fs::remove_dir_all(sub.join(".git")).expect("rm");
        assert_eq!(Repo::open(&sub).expect("outer again").top, a);
        std::fs::write(sub.join(".git"), "gitdir: /nonexistent/mdkg-test\n").expect("bad");
        assert!(Repo::open(&sub).is_err(), "a cached outer top was served");
        std::fs::remove_dir_all(&a).ok();
    }

    /// Tier 1 round 2 of f42ce03: a `.git` file that names its git folder
    /// through a link follows the link when it's retargeted.
    #[test]
    #[cfg(unix)]
    fn a_retargeted_git_folder_link_is_checked_again() {
        let base = git_repo("link");
        let (gd_a, gd_b) = (base.join("a.git"), base.join("b.git"));
        let (wt_a, wt_b) = (base.join("wa"), base.join("wb"));
        for (wt, gd) in [(&wt_a, &gd_a), (&wt_b, &gd_b)] {
            std::fs::create_dir_all(wt).expect("dir");
            let gd = gd.to_str().expect("utf-8");
            crate::test_git::init_with(wt, "main", &["--separate-git-dir", gd]);
        }
        let link = base.join("current");
        std::os::unix::fs::symlink(&gd_a, &link).expect("link");
        std::fs::write(wt_a.join(".git"), format!("gitdir: {}\n", link.display())).expect("file");
        let gd_a = std::fs::canonicalize(&gd_a).expect("a");
        let gd_b = std::fs::canonicalize(&gd_b).expect("b");
        Repo::open(&wt_a).expect("through a");
        assert_eq!(git::common_dir(&wt_a).expect("common"), gd_a);
        std::fs::remove_file(&link).expect("unlink");
        std::os::unix::fs::symlink(&gd_b, &link).expect("relink");
        Repo::open(&wt_a).expect("through b");
        assert_eq!(
            git::common_dir(&wt_a).expect("common"),
            gd_b,
            "the old git folder's checkout was served"
        );
        std::fs::remove_dir_all(&base).ok();
    }

    /// Every store a command opens keeps an
    /// acked body for the committed `coordination.messages.ack_grace_days`,
    /// not only the mail commands'; an invalid value falls back to the
    /// default here (the mail commands that ack or send refuse it).
    #[test]
    fn every_store_keeps_acked_bodies_for_the_configured_grace() {
        use mdkg_coord_sqlite::mail::{InboxQuery, Outgoing, Retention, Shown, To};
        let day: u64 = 24 * 60 * 60 * 1000;
        for (setting, days) in [("2", 2), ("\"2\"", 7)] {
            let root = git_repo("grace");
            std::fs::create_dir_all(root.join(".mdkg")).expect("dir");
            std::fs::write(
                root.join(config::CONFIG_PATH),
                format!(r#"{{"coordination": {{"messages": {{"ack_grace_days": {setting}}}}}}}"#),
            )
            .expect("config");
            // The grace is committed authority (e2e 0.7.1 B3).
            for args in [
                &["add", "."][..],
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-qm",
                    "grace",
                ],
            ] {
                let ok = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(args)
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .status()
                    .expect("git")
                    .success();
                assert!(ok, "git {args:?}");
            }
            let mut store = Repo::open(&root)
                .expect("repo")
                .store_with_ttl(ttl_ms())
                .expect("store");
            store
                .send(&Outgoing {
                    message_id: "p".into(),
                    context_id: None,
                    kind: "note".into(),
                    sender: "a".into(),
                    via: None,
                    sender_mailboxes: vec!["a".into()],
                    to: To::Mailboxes(vec!["b".into()]),
                    reference_ids: Vec::new(),
                    parts: serde_json::json!([{"kind": "text", "text": "x"}]),
                    retention: Retention::PurgeOnAck,
                    human_hold_days: 7,
                    now_ms: 0,
                })
                .expect("send");
            let inbox = store
                .inbox(&InboxQuery {
                    mailboxes: vec!["b".into()],
                    ..InboxQuery::default()
                })
                .expect("inbox");
            let shown: Vec<Shown> = inbox.messages.iter().map(Shown::of).collect();
            store.mark_shown(&shown, &["b".into()], 0).expect("shown");
            let acked = store
                .ack(&["p".into()], &["b".into()], "b", None, None, 0)
                .expect("ack");
            assert!(acked.purged.is_empty(), "{setting}");
            let body = |store: &mut Store, at: u64| store.message("p", at).expect("p").parts;
            assert!(body(&mut store, days * day - 1).is_some(), "{setting}");
            assert!(body(&mut store, days * day).is_none(), "{setting}");
            drop(store);
            std::fs::remove_dir_all(&root).ok();
        }
    }

    /// A root is checked once per process, and only its own canonical path is
    /// served what was found; another root, a subfolder or a path that can't
    /// be canonicalized is checked afresh.
    #[test]
    #[cfg(unix)]
    fn an_open_repo_is_kept_only_for_its_own_root() {
        let (a, b) = (git_repo("a"), git_repo("b"));
        let first = Repo::open(&a).expect("a");
        assert_eq!((first.top.clone(), first.prefix.as_str()), (a.clone(), ""));
        // Another repository: its own top, never a's.
        let other = Repo::open(&b).expect("b");
        assert_eq!(other.top, b);
        // A subfolder of a: its own prefix, not the root's.
        let sub = Repo::open(&a.join("sub")).expect("sub");
        assert_eq!((sub.top.clone(), sub.prefix.as_str()), (a.clone(), "sub/"));
        // A link to a is the same real path: served what a's check found.
        let link = b.with_file_name(format!(
            "{}-link",
            b.file_name().and_then(|n| n.to_str()).unwrap_or("b")
        ));
        std::os::unix::fs::symlink(&a, &link).expect("link");
        let linked = Repo::open(&link).expect("link");
        assert_eq!(
            (linked.top.clone(), linked.root.clone()),
            (a.clone(), link.clone())
        );
        // A root that isn't there can't be canonicalized: checked, and refused.
        assert!(Repo::open(&a.join("missing")).is_err());
        // A failed check isn't kept: a repository made there afterwards opens.
        let late = a.with_file_name(format!(
            "{}-late",
            a.file_name().and_then(|n| n.to_str()).unwrap_or("a")
        ));
        std::fs::create_dir_all(&late).expect("dir");
        assert!(Repo::open(&late).is_err(), "not a repository yet");
        crate::test_git::init(&late, "main");
        let late = std::fs::canonicalize(&late).expect("canonical");
        assert_eq!(Repo::open(&late).expect("late").top, late);
        for dir in [&a, &b, &link, &late] {
            std::fs::remove_file(dir).ok();
            std::fs::remove_dir_all(dir).ok();
        }
    }

    /// Round 1 of 5a0ae4f: a role or a turn covers only itself, so a claim
    /// of a scope inside one never renews it.
    #[test]
    fn a_role_or_turn_covers_only_itself() {
        let mut c = Coordinator::new(10);
        let s = Scope::new;
        for named in ["role:x", "run:x"] {
            c.claim_mode("a", &s(named), Mode::Exclusive, 0, None)
                .unwrap();
            assert!(covering_lease(&c, "a", &s(named)).is_some());
            let inside = Scope::new(format!("{named}/a"));
            assert!(covering_lease(&c, "a", &inside).is_none());
        }
    }

    /// Round 2 of 5a0ae4f: every hint's release target resolves back to
    /// exactly its lease, from any graph root.
    #[test]
    fn hints_spell_scopes_relative_to_the_graph_root() {
        let repo = |prefix: &str| Repo {
            inner: mdkg_api::leases::repo::Repo {
                place: Place::new(
                    PathBuf::from("/r").join(prefix.trim_end_matches('/')),
                    PathBuf::from("/r"),
                    prefix.to_string(),
                    None,
                ),
                committed: std::cell::OnceCell::new(),
                mode: None,
                own_merge_driver: None,
            },
        };
        let cases = [
            ("", "a/b", "./a/b"),
            ("", "task-1", "./task-1"),
            ("", "lease-7", "./lease-7"),
            ("", "role:x", "role:x"),
            ("sub/", "sub", "."),
            ("sub/", "sub/x", "./x"),
            ("sub/", "SUB/x", "./x"),
            ("sub/", "sub/role:x", "./role:x"),
            ("sub/", "subway/x", "../subway/x"),
            ("sub/", "d", "../d"),
            ("a/b/", "a", ".."),
            ("a/b/", "a/bc", "../bc"),
            ("a/b/", "x/y", "../../x/y"),
            ("a/b/", "run:x", "run:x"),
        ];
        for (prefix, scope, want) in cases {
            assert_eq!(
                repo(prefix).target_of(&Scope::new(scope)),
                want,
                "{prefix} {scope}"
            );
        }
    }

    /// An actor holding overlapping shared
    /// leases of its own (possible in a store 1932559 wrote) never lists
    /// itself as a co-holder.
    #[test]
    fn your_own_overlapping_leases_are_not_co_holders() {
        let mut c = Coordinator::new(10);
        let s = Scope::new;
        c.claim_mode("a", &s("src"), Mode::Shared, 0, None).unwrap();
        let inner = c
            .claim_mode("a", &s("src/lib.rs"), Mode::Shared, 0, None)
            .unwrap();
        let l = c.lease(&inner).unwrap().clone();
        assert!(lease_record_in(&c, &l).shared_with.is_empty());
        assert!(shared_notice(&c, &l).is_none());
        c.claim_mode("b", &s("src/lib.rs"), Mode::Shared, 1, None)
            .unwrap();
        assert_eq!(lease_record_in(&c, &l).shared_with, vec!["b".to_string()]);
        let notice = shared_notice(&c, &l).expect("b shares it");
        assert!(!notice.message.contains("a ("), "{}", notice.message);
    }
}
