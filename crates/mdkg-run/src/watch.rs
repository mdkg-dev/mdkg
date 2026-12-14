//! The launcher's preparation of an agent's watch (`agents up`, `agents
//! prepare`): its resolved run settings, its turn options, its `--worktree`
//! folder and the checks on the folder it runs in. The interface parses its
//! flags and definitions into [`AgentArgs`] and supplies its own calls as a
//! [`Host`].

use std::path::{Path, PathBuf};
use std::time::Duration;

use mdkg_api::GraphError;
use mdkg_api::agents::bad_agent;
use mdkg_api::leases::repo::Repo;
use mdkg_api::setup;
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_git as git;
use mdkg_session::install::worktree;
use mdkg_session::orchestration::Names;
use mdkg_session::{AgentHarness, Harness, HostedHarness, Role, RunError};
use serde_json::Value;

use crate::CliMail;
use crate::host::Host;
use crate::install::held::{HeldTurns, hold_named_turn};
use crate::state::{self, SpecFlags};
use crate::turn::{self, TurnOptions};

fn graph_error(e: RunError) -> GraphError {
    e.into_graph_error()
}

/// Resolved execution settings, internal to `agents up`.
#[derive(Debug, Clone)]
pub struct AgentArgs {
    pub agent: String,
    pub harness: Option<Harness>,
    pub role: Option<Role>,
    pub worktree: bool,
    pub cwd: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub mode: Option<String>,
    pub sandbox: Option<String>,
    pub approvals: Option<String>,
    pub reports_to: Option<String>,
    pub allow: Vec<String>,
    pub protect: Vec<String>,
    pub base: Option<String>,
    pub fresh: bool,
    pub binary: Option<PathBuf>,
    pub prompt: Option<String>,
    pub reply_kind: Option<String>,
    pub limit: i64,
    pub timeout: Option<u64>,
    pub keep_logs: bool,
    pub dry_run: bool,
    pub allow_zen: bool,
    pub definition: bool,
}

/// What one pass sets on every agent it runs, beside each agent's
/// definition: `agents up`'s flags, and none for `agents prepare`'s
/// preview. A `limit` of `None` shows 20 messages a turn.
#[derive(Debug, Clone, Default)]
pub struct PassArgs {
    pub fresh: bool,
    pub binary: Option<PathBuf>,
    pub prompt: Option<String>,
    pub reply_kind: Option<String>,
    pub limit: Option<i64>,
    pub timeout: Option<u64>,
    pub keep_logs: bool,
    pub dry_run: bool,
    pub allow_zen: bool,
}

/// An agent's execution settings, resolved from its definition `entry`
/// (`None`: no definition) and the pass's options `a`. `new` is whether no
/// state is saved for it yet: an existing agent that no definition file
/// defines runs as it is, its config fields having made it.
pub fn run_args(
    name: &str,
    entry: Option<&Value>,
    a: &PassArgs,
    new: bool,
) -> Result<AgentArgs, GraphError> {
    let mut r = AgentArgs {
        agent: name.to_string(),
        harness: None,
        role: None,
        worktree: false,
        cwd: None,
        model: None,
        effort: None,
        mode: None,
        sandbox: None,
        approvals: None,
        reports_to: None,
        allow: Vec::new(),
        protect: Vec::new(),
        base: None,
        fresh: a.fresh,
        binary: a.binary.clone(),
        prompt: a.prompt.clone(),
        reply_kind: a.reply_kind.clone(),
        limit: a.limit.unwrap_or(20),
        timeout: a.timeout,
        keep_logs: a.keep_logs,
        dry_run: a.dry_run,
        allow_zen: a.allow_zen,
        definition: entry.and_then(|e| e.get("schema")).is_some(),
    };
    let Some(entry) = entry else {
        return Ok(r);
    };
    let Some(o) = entry.as_object() else {
        return Err(bad_agent(name, "must be an object"));
    };
    const KEYS: &[&str] = &[
        "schema",
        "extends",
        "reports_to",
        "goal",
        "wake_kinds",
        "mode",
        "sandbox",
        "approvals",
        "harness",
        "role",
        "model",
        "effort",
        "allow",
        "protect",
        "base",
        "cwd",
        "worktree",
        "instructions",
        "policy",
        // Read where `agents up` sets each worker's follow options.
        "follow",
    ];
    if let Some(k) = o.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(bad_agent(name, format!("no field {k:?}")));
    }
    if o.get("extends").is_some_and(|v| !v.is_null()) {
        return Err(bad_agent(
            name,
            "extends is reserved; remote definitions are not implemented",
        ));
    }
    // A hosted harness (agy) is its host's to launch, whatever this
    // launcher has saved for the name: checked before saved state is
    // reused, so a legacy entry naming it never runs as the saved spec.
    if let Some(Value::String(h)) = o.get("harness")
        && let Some(AgentHarness::Hosted(h)) = AgentHarness::parse(h)
    {
        return Err(hosted(name, h));
    }
    // An existing agent runs as it is: its config fields made it.
    if !new && !r.definition {
        return Ok(r);
    }
    let text = |key: &str| -> Result<Option<String>, GraphError> {
        match o.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(bad_agent(name, format!("{key} must be a string"))),
        }
    };
    let list = |key: &str| -> Result<Vec<String>, GraphError> {
        match o.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(v)) => v
                .iter()
                .map(|x| {
                    x.as_str()
                        .map(String::from)
                        .ok_or_else(|| bad_agent(name, format!("{key} must list strings")))
                })
                .collect(),
            Some(_) => Err(bad_agent(name, format!("{key} must be a list"))),
        }
    };
    r.harness = match text("harness")?.as_deref() {
        None => None,
        Some(h) => match AgentHarness::parse(h) {
            Some(AgentHarness::Launched(h)) => Some(h),
            Some(AgentHarness::Hosted(h)) => return Err(hosted(name, h)),
            None => return Err(bad_agent(name, format!("no harness {h:?}"))),
        },
    };
    r.role = match text("role")?.as_deref() {
        None => None,
        Some(x) => Some(Role::parse(x).ok_or_else(|| bad_agent(name, format!("no role {x:?}")))?),
    };
    r.model = text("model")?;
    r.effort = text("effort")?;
    r.mode = text("mode")?;
    r.sandbox = text("sandbox")?;
    r.approvals = text("approvals")?;
    r.reports_to = text("reports_to")?;
    if let Some(e) = &r.effort
        && !state::EFFORTS.contains(&e.as_str())
    {
        return Err(bad_agent(name, format!("no effort {e:?}")));
    }
    r.allow = list("allow")?;
    r.protect = list("protect")?;
    r.base = text("base")?;
    r.cwd = text("cwd")?.map(PathBuf::from);
    r.worktree = match o.get("worktree") {
        None | Some(Value::Null) => r.cwd.is_none() && matches!(r.role, Some(Role::Worker)),
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(bad_agent(name, "worktree must be true or false")),
    };
    if r.worktree && r.cwd.is_some() {
        return Err(bad_agent(name, "takes cwd or worktree, not both"));
    }
    Ok(r)
}

/// The refusal to run agent `name`, whose definition names a hosted
/// harness: its host launches it, never this launcher.
pub fn hosted(name: &str, harness: HostedHarness) -> GraphError {
    GraphError::usage(
        Code::RunUnsupported,
        format!(
            "agents.{name}: harness {} is launched by its host, not by this launcher",
            harness.as_str()
        ),
    )
    .with_hint(format!(
        "{name} is started by {} itself, outside `{BIN} agents`, which never prepares or \
         runs it; `{BIN} agents up` without names leaves it out",
        harness.as_str()
    ))
}

fn flags(a: &AgentArgs) -> SpecFlags {
    SpecFlags {
        definition: None,
        harness: a.harness,
        role: a.role,
        cwd: a
            .cwd
            .as_ref()
            // Stored canonical: the folder checked is the folder saved.
            .map(|c| {
                std::fs::canonicalize(c)
                    .or_else(|_| std::path::absolute(c))
                    .unwrap_or_else(|_| c.clone())
            }),
        model: a.model.clone(),
        effort: a.effort.clone(),
        mode: a.mode.clone(),
        sandbox: a.sandbox.clone(),
        approvals: a.approvals.clone(),
        reports_to: a.reports_to.clone(),
        allow: a.allow.clone(),
        protect: a.protect.clone(),
        base: a.base.clone(),
        fresh: a.fresh,
    }
}

fn options_with_config(
    a: &AgentArgs,
    mdkg: PathBuf,
    repo: &Repo,
    config: &Value,
) -> Result<TurnOptions, GraphError> {
    refuse_main_root(repo)?;
    crate::orchestration::agent::check_execution(config, &a.agent).map_err(graph_error)?;
    let policy = crate::policy::Policy::for_agent(config, &a.agent).map_err(graph_error)?;
    Ok(TurnOptions {
        names: Names::from_config(config).map_err(graph_error)?,
        // A person's run bills as the agent's policy says too: its
        // subscription, and the key only where the config allows it.
        auth: policy.auth,
        // Its turns' environment: the allowlist unless its policy says
        // otherwise ([`crate::env`]).
        env: policy.env,
        // The operator's standing instructions come on every turn, a
        // manual passes as well as automatic watches.
        instructions: instructions(&a.agent, config.get("agents").and_then(|g| g.get(&a.agent)))?,
        main_ref: turn_main_ref(&repo.top)?,
        roots: worktrees(&repo.top)?,
        task: a.prompt.clone(),
        reply_kind: a.reply_kind.clone(),
        dry_run: a.dry_run,
        timeout: a.timeout.map(Duration::from_secs),
        keep_logs: a.keep_logs,
        limit: usize::try_from(a.limit).unwrap_or(usize::MAX),
        mdkg,
        flags: flags(a),
        allow_zen: a.allow_zen,
        common_dir: Some(
            git::common_dir(&repo.top)
                .and_then(std::fs::canonicalize)
                .map_err(|e| {
                    graph_error(RunError::failure(
                        "run.cwd_outside",
                        format!("can't find this repository's git folder: {e}"),
                    ))
                })?,
        ),
        launcher_root: Some(repo.top.clone()),
        graph_root: Some(repo.root.clone()),
        // Where git places the graph root (the checked top): the pin every
        // mdkg the launcher starts for an agent must match.
        trusted_worktree: Some(repo.top.clone()),
        gate: gate_program()?,
        ..TurnOptions::default()
    })
}

/// An agent's standing instructions (`agents.<name>.instructions`), which
/// every automatic or manual turn shows before its mail.
pub fn instructions(name: &str, entry: Option<&Value>) -> Result<Option<String>, GraphError> {
    match entry.and_then(|e| e.get("instructions")) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(mdkg_api::agents::bad_agent(
            name,
            "instructions must be a string",
        )),
    }
}

/// The program that gates each harness's start: this binary, as
/// `agents turn gate` (never `MDKG_RUN_MDKG`'s, which may be a stub). A
/// binary that can't find its own path refuses the turn: without the gate
/// a harness would run before its record names it.
pub fn gate_program() -> Result<Option<PathBuf>, GraphError> {
    std::env::current_exe().map(Some).map_err(|e| {
        graph_error(RunError::failure(
            mdkg_session::error::CODE_AGENT_FAILED,
            format!("can't find this program's own path to gate the harness's start: {e}"),
        ))
    })
}

/// The turn's main ref. Ref mode: the code base as configured, a full ref
/// that may be `refs/remotes/origin/main`, from the config value only,
/// never `$MDKG_MAIN_REF`, since the turn's protected list reads it too;
/// without one, none: mdkg never requires main. Checkout mode reads it as
/// 0.7.0 does. Config that can't be read refuses the turn.
fn turn_main_ref(top: &Path) -> Result<Option<String>, GraphError> {
    match mdkg_graph::graphref::resolve(top) {
        Ok(Some(g)) => Ok(g.main_ref),
        Ok(None) => Ok(Some(git::main_ref(top))),
        Err(e) => Err(mdkg_api::leases::graph::graph_error(e.code, e.message)),
    }
}

/// git for the launcher's own checks of its checkout (`symbolic-ref`, a
/// `config --file` read, which run no hooks): found on the absolute entries
/// of $PATH only, with no GIT_* variable, and every hook event switched off
/// besides.
fn launcher_git() -> std::process::Command {
    let (program, path) = git::git_program();
    let mut c = std::process::Command::new(program);
    c.env("PATH", path).env("GIT_OPTIONAL_LOCKS", "0");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("GIT_") && k != "GIT_OPTIONAL_LOCKS" {
            c.env_remove(k);
        }
    }
    c.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
    ]);
    git::switch_off_hooks(&mut c, &[]);
    c
}

/// The launcher never runs from a checkout of main: main changes only
/// through a reviewed merge, and under the launcher's pins mdkg commits
/// nothing onto it. Its root is a worktree on its own branch
/// (`.worktrees/graph` on a graph branch), which reaches main through a pull
/// request. Read as a full ref, so a tag named main can't hide it, and in
/// any case where the disk ignores case.
///
/// Checkout mode only. In ref mode the launcher writes no checkout: graph
/// writes go to the graph ref, so it runs from any checkout, main's
/// included.
fn refuse_main_root(repo: &Repo) -> Result<(), GraphError> {
    // The launcher keeps its checkout as its root, so ref mode is read from
    // the clone's config. One that can't be read keeps the refusal.
    if repo.mode.is_some() || matches!(mdkg_graph::graphref::resolve(&repo.top), Ok(Some(_))) {
        return Ok(());
    }
    let main = git::main_ref(&repo.top);
    let main = main.strip_prefix("refs/heads/").unwrap_or(&main);
    let out = launcher_git()
        .arg("-C")
        .arg(&repo.top)
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()
        .map_err(|e| {
            graph_error(RunError::failure(
                "run.branch_refused",
                format!("can't read the branch of {}: {e}", repo.top.display()),
            ))
        })?;
    let head = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let want = format!("refs/heads/{main}");
    // Letter case counts as ready_to_write counts it: core.ignorecase, or a
    // platform whose disks fold by default.
    let folds = git::common_dir(&repo.top)
        .ok()
        .and_then(|c| {
            launcher_git()
                .arg("config")
                .arg("--file")
                .arg(c.join("config"))
                .args(["--get", "core.ignorecase"])
                .output()
                .ok()
        })
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "true")
        || cfg!(any(target_vendor = "apple", target_os = "windows"));
    let same = if folds {
        head.eq_ignore_ascii_case(&want)
    } else {
        head == want
    };
    if out.status.success() && same {
        return Err(graph_error(
            RunError::usage(
                "run.branch_refused",
                format!(
                    "the launcher runs from {}, which is checked out on {main}: main changes \
                     only through a reviewed merge",
                    repo.top.display()
                ),
            )
            .with_hint(format!(
                "run it from the graph worktree: `git -C {top} worktree add .worktrees/graph -b \
                 mdkg-sync {main}` once, then `{BIN} --root {top}/.worktrees/graph{sub} agents up \
                 …`",
                top = repo.top.display(),
                sub = match repo.prefix.trim_end_matches('/') {
                    "" => String::new(),
                    p => format!("/{p}"),
                }
            )),
        ));
    }
    Ok(())
}

/// The launcher's mail and lease calls, through `program`, with both pins
/// its turns use.
fn cli_mail(
    program: PathBuf,
    receipts: crate::mail::ReceiptCallbacks,
    root: &Path,
    launcher: String,
    opts: &TurnOptions,
) -> CliMail {
    let mut mail = CliMail::new(program, root.to_path_buf(), launcher);
    mail.trusted_common = opts.common_dir.clone();
    mail.trusted_worktree = opts.trusted_worktree.clone();
    mail.receipts = Some(receipts);
    mail
}

/// The program every MCP config and agent command names: `--binary` as
/// given, else this binary. Refused unless it's UTF-8: every config
/// states it as text, which would replace a stray byte and name another
/// program.
pub fn server_program(flag: Option<&Path>) -> Result<PathBuf, GraphError> {
    let program = flag.map_or_else(crate::program::this_binary, Path::to_path_buf);
    if program.to_str().is_none() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            format!(
                "{} isn't UTF-8, so no config can name it",
                program.display()
            ),
        )
        .with_hint("pass --binary <a UTF-8 path or name>"));
    }
    Ok(program)
}

/// `--limit`'s and `--worktree`'s own argument rules, before anything else.
fn check_worktree_args(a: &AgentArgs) -> Result<(), GraphError> {
    // The same code as every other limit, not clap's own refusal.
    if a.limit < 1 {
        return Err(
            GraphError::usage(Code::UsageBadLimit, "--limit must be a positive integer")
                .with_hint("pass 1 or more"),
        );
    }
    if a.worktree && a.cwd.is_some() {
        return Err(GraphError::usage(
            Code::UsageInvalidArguments,
            "--worktree picks the agent's folder: it doesn't take --cwd",
        ));
    }
    Ok(())
}

/// Gives the agent its `--worktree` folder. Called last, once the agent and
/// the run's options were accepted, so a refused run leaves no worktree or
/// branch behind. A dry run plans it, with every check, and makes nothing:
/// the plan shows where the first turn would run.
fn give_worktree(
    a: &AgentArgs,
    repo: &Repo,
    agent: &mut crate::AgentState,
    opts: &mut TurnOptions,
) -> Result<(), GraphError> {
    if !a.worktree {
        return Ok(());
    }
    let common = git::common_dir(&repo.top).map_err(|_| {
        GraphError::usage(
            Code::RunCwdOutside,
            "can't find this repository's git folder",
        )
    })?;
    // The code base workers start from: in ref mode the configured
    // mainRef (or `$MDKG_MAIN_REF`), possibly none; in checkout mode the
    // branch work settles on, as before. Ref mode also keeps `.worktrees/`
    // out of git in the clone's `info/exclude`, not the tracked `.gitignore`.
    let (main, ref_common) = match mdkg_graph::graphref::resolve(&repo.top) {
        Ok(Some(graph)) => (graph.main_ref_base, Some(graph.common)),
        Ok(None) => (Some(git::main_ref(&repo.top)), None),
        Err(e) => {
            return Err(GraphError::usage(
                Code::parse(e.code).unwrap_or(Code::RunCwdOutside),
                format!("can't read the graph-ref settings: {}", e.message),
            ));
        }
    };
    let inputs = worktree::BaseInputs {
        definition: agent.spec.base.as_deref(),
        dependencies: &[],
        main_ref: main.as_deref(),
    };
    // Init leaves the ignore rule alone; worktree creation owns this opt-in.
    let (planned, _) = worktree::plan_agent_worktree_from(
        &common,
        &a.agent,
        &inputs,
        &opts.names,
        &agent.spec.protect,
    )
    .map_err(graph_error)?;
    if !planned.exists() {
        match &ref_common {
            // Workers' worktrees are made in the primary checkout, so git
            // is asked there, whichever checkout runs this. A dry run
            // writes nothing.
            Some(common) if !a.dry_run => {
                let primary = mdkg_session::install::worktree::primary_checkout(&repo.top)
                    .map_err(graph_error)?
                    .unwrap_or_else(|| repo.top.clone());
                setup::exclude_worktrees(&primary, common)?;
            }
            Some(_) => {}
            None => mdkg_session::install::worktree::ignore_worktrees(&repo.top, a.dry_run)
                .map_err(graph_error)?,
        }
    }
    // Only a real creation records a base: a dry run's plan (and
    // `agents up`'s preview) may differ from what the creation finds.
    let (path, made) = if a.dry_run {
        Ok((planned, None))
    } else {
        worktree::agent_worktree_from(&common, &a.agent, &inputs, &opts.names)
    }
    .map_err(graph_error)?;
    let base = match made {
        // A branch made now: its base, always recorded.
        Some(mut base) => {
            base.turns = agent.turns;
            Some(base)
        }
        // An existing branch: what its reflog says it was made from, so a
        // record lost before the state was saved, or a branch made again,
        // is put right. Where the resolver still names that commit, its
        // source and notes are the record's (a lost note comes back).
        None if !a.dry_run => {
            match worktree::branch_base(&common, &a.agent, &opts.names).map_err(graph_error)? {
                Some(recovered)
                    if agent.work_base.as_ref().map(|b| &b.commit) != Some(&recovered.commit) =>
                {
                    let mut base = worktree::resolve_base(&common, &inputs)
                        .ok()
                        .filter(|now| now.commit == recovered.commit)
                        .unwrap_or(recovered);
                    base.turns = agent.turns;
                    Some(base)
                }
                _ => None,
            }
        }
        None => None,
    };
    if let Some(base) = base {
        agent.work_base = Some(base.clone());
        opts.work_base = Some(base);
    }
    // One the agent already has is checked as it is.
    opts.planned_worktree = a.dry_run && std::fs::symlink_metadata(&path).is_err();
    agent.spec.cwd = path.clone();
    agent.spec.pinned = None;
    // Listed before it was made: outside the main checkout (a pattern with
    // `..`), it's among the worktrees only now.
    if !opts.roots.contains(&path) {
        opts.roots.push(path.clone());
    }
    // Like --cwd: the turn applies its flags to the spec saved under the
    // lease, so an existing agent moves too.
    opts.flags.cwd = Some(path);
    Ok(())
}

/// Read-only preparation, captured once before any selected agent is written.
#[derive(Debug)]
pub struct WatchPlan {
    host: Host,
    repo: Repo,
    launcher: String,
    dir: PathBuf,
    existing: Option<state::AgentState>,
    pub agent: state::AgentState,
    opts: TurnOptions,
}

impl WatchPlan {
    pub(crate) fn mail(&self) -> CliMail {
        cli_mail(
            crate::program::this_binary(),
            self.host.receipts,
            &self.repo.root,
            self.launcher.clone(),
            &self.opts,
        )
    }
}

/// Plans `a`'s watch in the graph at `root` without writing anything: the
/// agent as it would run, its options and its `--worktree` folder.
pub fn plan_watch(
    host: &Host,
    root: &Path,
    actor: Option<String>,
    a: &AgentArgs,
    config: &Value,
) -> Result<WatchPlan, GraphError> {
    check_worktree_args(a)?;
    let repo = (host.open)(root)?;
    let launcher = (host.actor)(&repo, actor);
    let dir = mdkg_session::state::run_dir(&repo.top).map_err(graph_error)?;
    let existing = mdkg_session::state::load(&dir, &a.agent).map_err(graph_error)?;
    let mut agent = if a.definition {
        let initial = state::resolve(&a.agent, None, flags(a), &repo.top).map_err(graph_error)?;
        match existing.clone() {
            Some(existing) => {
                state::resolve_definition(existing, initial.spec, a.fresh).map_err(graph_error)?
            }
            None => initial,
        }
    } else {
        state::resolve(&a.agent, existing.clone(), flags(a), &repo.top).map_err(graph_error)?
    };
    let mut opts = options_with_config(a, server_program(a.binary.as_deref())?, &repo, config)?;
    let preview = AgentArgs {
        dry_run: true,
        ..a.clone()
    };
    give_worktree(&preview, &repo, &mut agent, &mut opts)?;
    if !opts.planned_worktree {
        check_cwd(&repo, &agent)?;
    }
    Ok(WatchPlan {
        host: *host,
        repo,
        launcher,
        dir,
        existing,
        agent,
        opts,
    })
}

/// Materialize the same planned worktree as a watch, recording the resolved
/// base without admitting a turn or creating supervisor progress. The caller
/// has already checked that this operation is outside an agent turn.
/// `graph` is the graph root the turn lease is claimed in: the checkout's in
/// checkout mode, and in ref mode the bound graph ref's cache, which the
/// caller keeps bound until this returns (a ref-mode checkout has no config
/// of its own to claim under). `not_in` is the calling turn's canonical
/// worktree when an agent prepares another from inside its turn: the
/// prepared worktree is refused if it is that one, before any state is saved.
pub fn prepare_worktree(
    mut plan: WatchPlan,
    args: &AgentArgs,
    graph: Option<&Path>,
    not_in: Option<&Path>,
) -> Result<PathBuf, GraphError> {
    let mut held = HeldTurns {
        host: plan.host,
        root: graph.map_or_else(|| plan.repo.root.clone(), Path::to_path_buf),
        dir: plan.dir.clone(),
        holder: format!("{}@prepare-{}", plan.launcher, std::process::id()),
        names: Vec::new(),
        marker: None,
    };
    hold_named_turn(&mut held, &args.agent)?;
    if mdkg_session::state::load(&plan.dir, &args.agent).map_err(graph_error)? != plan.existing {
        return Err(graph_error(RunError::usage(
            "run.unknown_agent",
            "agent state changed during preparation; retry agents prepare",
        )));
    }
    if args.definition
        && let Some(existing) = plan.existing.clone()
    {
        // The preview has now resolved the managed worktree cwd. Resolve
        // against the saved state again so the provisional launcher cwd
        // cannot discard its session or base. Real execution changes still
        // invalidate state through the same resolver used by a turn.
        plan.agent = state::resolve_definition(existing, plan.agent.spec.clone(), args.fresh)
            .map_err(graph_error)?;
    }
    give_worktree(args, &plan.repo, &mut plan.agent, &mut plan.opts)?;
    if let Some(existing) = &plan.existing
        && existing.spec.cwd == plan.agent.spec.cwd
    {
        plan.agent.spec.pinned = existing.spec.pinned.clone();
    }
    check_cwd(&plan.repo, &plan.agent)?;
    let cwd = std::fs::canonicalize(&plan.agent.spec.cwd)
        .map_err(|e| graph_error(RunError::io("can't resolve prepared worktree", e)))?;
    if not_in == Some(cwd.as_path()) {
        return Err(graph_error(RunError::usage(
            "run.cwd_outside",
            format!(
                "{} is the calling turn's own worktree; an agent prepares only another \
                 agent's worktree",
                cwd.display()
            ),
        )));
    }
    if plan.existing.as_ref() != Some(&plan.agent) {
        state::save(&plan.dir, &plan.agent).map_err(graph_error)?;
    }
    Ok(cwd)
}

/// Applies a plan: its worktree made, a new agent's state saved when
/// `create` (or a dry run's shown), and its turn options.
pub fn apply_watch(
    mut plan: WatchPlan,
    a: &AgentArgs,
    create: bool,
) -> Result<TurnOptions, GraphError> {
    let new = plan.existing.is_none();
    if mdkg_session::state::load(&plan.dir, &a.agent).map_err(graph_error)? != plan.existing
        || (new && !create && !a.dry_run)
    {
        return Err(graph_error(RunError::usage(
            "run.unknown_agent",
            "agent state changed during preparation; restart agents up",
        )));
    }
    give_worktree(a, &plan.repo, &mut plan.agent, &mut plan.opts)?;
    if !plan.opts.planned_worktree {
        check_cwd(&plan.repo, &plan.agent)?;
    }
    if new && !a.dry_run {
        state::save(&plan.dir, &plan.agent).map_err(graph_error)?;
    }
    Ok(TurnOptions {
        flags: if a.definition || (new && a.dry_run) {
            SpecFlags {
                definition: Some(plan.agent.spec),
                ..plan.opts.flags.clone()
            }
        } else {
            SpecFlags {
                fresh: a.fresh,
                ..SpecFlags::default()
            }
        },
        ..plan.opts
    })
}

/// Refuses a git variable inherited from the caller (a git hook exports
/// GIT_DIR and GIT_INDEX_FILE): it would point every git call the launcher
/// makes, and its folder checks, at another repository.
pub fn no_inherited_git_env() -> Result<(), GraphError> {
    match mdkg_session::launcher_git::GIT_ENV
        .iter()
        .find(|v| std::env::var_os(v).is_some())
    {
        None => Ok(()),
        Some(var) => Err(GraphError::usage(
            Code::RunUnsupported,
            format!("the launcher doesn't run with {var} set; it would redirect its git"),
        )
        .with_hint(format!("run it as `env -u {var} mdkg …`"))),
    }
}

/// The repository's worktrees, canonical (a bare repository's git folder
/// isn't one).
/// The repository's worktrees; fails closed: with none listed the folder
/// checks under the lease would be skipped.
fn worktrees(top: &Path) -> Result<Vec<PathBuf>, GraphError> {
    match git::worktrees(top) {
        Ok(w) if !w.is_empty() => Ok(w),
        Ok(_) => Err(graph_error(RunError::failure(
            "run.cwd_outside",
            "git lists no worktrees for this repository",
        ))),
        Err(e) => Err(graph_error(RunError::failure(
            "run.cwd_outside",
            format!("can't list this repository's worktrees: {e}"),
        ))),
    }
}

/// An agent's folder must be inside one of the repository's worktrees, so a
/// reviewer started from $HOME isn't confined to $HOME; a worker's may not
/// be the worktree the launcher runs from (the graph worktree, where
/// `--cwd` defaults to), checked before the agent is saved rather than at
/// its first mail. A reviewer, which can't write, may run there.
fn check_cwd(repo: &Repo, agent: &crate::AgentState) -> Result<(), GraphError> {
    let cwd = &agent.spec.cwd;
    // From the common dir and file checks alone, never git run through the
    // folder's own `.git`, which an agent could have pointed at a FIFO.
    let common = git::common_dir(&repo.top).map_err(|_| {
        GraphError::usage(
            Code::RunCwdOutside,
            "can't find this repository's git folder",
        )
    })?;
    let pin = turn::find_pin(&common, cwd)
        .map_err(|e| e.with_hint("pass --cwd <a worktree of this repository>"))
        .map_err(graph_error)?;
    turn::verify_pin(&common, &pin).map_err(graph_error)?;
    if agent.spec.role == Role::Worker && repo.top.starts_with(&pin.top) {
        // The main checkout holds the graph worktree: refused too, as a
        // worktree that holds another.
        let why = if pin.top == repo.top {
            format!(
                "{} is the checkout mdkg runs from, and no worker may use it",
                pin.top.display()
            )
        } else {
            format!(
                "{} holds the checkout mdkg runs from ({}), and no worker may use it",
                pin.top.display(),
                repo.top.display()
            )
        };
        return Err(graph_error(
            RunError::usage("run.cwd_outside", why).with_hint(format!(
                "set worktree: `{BIN} agents edit {name} --worktree` \
                 gives the worker a worktree of its own",
                name = agent.spec.name
            )),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hosted_harness_is_refused_as_unsupported_and_others_resolve() {
        let pass = PassArgs::default();
        let entry = |harness: &str| serde_json::json!({"schema": "mdkg.agent.v1", "harness": harness, "role": "reviewer"});
        let refused = run_args("r-neon-1", Some(&entry("agy")), &pass, true).expect_err("agy");
        assert_eq!(refused.diagnostic.code.as_str(), "run.unsupported");
        assert!(
            refused.diagnostic.message.contains("harness agy"),
            "{}",
            refused.diagnostic.message
        );
        let unknown = run_args("r", Some(&entry("neon-next")), &pass, true).expect_err("unknown");
        assert_eq!(unknown.diagnostic.code.as_str(), "usage.invalid_arguments");
        for h in Harness::ALL {
            let args = run_args("lane", Some(&entry(h.as_str())), &pass, true).expect("launched");
            assert_eq!(args.harness, Some(h));
        }
    }

    /// A legacy inline entry (no schema) for an agent with saved state
    /// otherwise runs as saved; naming agy, it's refused all the same.
    #[test]
    fn a_legacy_hosted_entry_with_saved_state_is_refused_before_the_saved_spec_runs() {
        let pass = PassArgs::default();
        let legacy = |harness: &str| serde_json::json!({"harness": harness, "role": "reviewer"});
        let refused = run_args("lane", Some(&legacy("agy")), &pass, false).expect_err("agy");
        assert_eq!(refused.diagnostic.code.as_str(), "run.unsupported");
        // A launched one still runs as saved, its fields unread.
        let saved = run_args("lane", Some(&legacy("claude")), &pass, false).expect("saved");
        assert_eq!(saved.harness, None);
    }

    /// Row 15: checkout mode refuses a launcher on main; ref mode, which
    /// writes no checkout, doesn't.
    #[test]
    fn only_checkout_mode_refuses_a_launcher_on_main() {
        let dir = std::env::temp_dir().join(format!("mdkg-main-root-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".mdkg")).expect("dir");
        let git = |args: &[&str]| {
            let out = launcher_git()
                .arg("-C")
                .arg(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "{args:?}: {out:?}");
        };
        crate::test_git::init(&dir, "main");
        std::fs::write(
            dir.join(".mdkg/config.json"),
            "{\"schema_version\": 3, \"format_version\": \"0.7\"}\n",
        )
        .expect("config");
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "c"]);
        let repo = Repo::open(&dir, None, None).expect("open");
        let refused = refuse_main_root(&repo).expect_err("checkout mode on main");
        assert_eq!(refused.diagnostic.code.as_str(), "run.branch_refused");
        git(&["config", "mdkg.graph.ref", "refs/heads/mdkg-graph"]);
        refuse_main_root(&repo).expect("ref mode runs from main");
        // The turn's main ref in ref mode: the config value, else none,
        // never the environment's, checked in a child process with
        // $MDKG_MAIN_REF set, so no other test shares that environment.
        let with_env = |want: &str| {
            let out = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "watch::tests::ref_mode_main_ref_ignores_the_environment",
                    "--test-threads=1",
                ])
                .env(mdkg_git::MAIN_REF_ENV, "refs/heads/other")
                .env("MDKG_TEST_MAIN_REF_DIR", &dir)
                .env("MDKG_TEST_MAIN_REF_WANT", want)
                .output()
                .expect("child");
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && text.contains("1 passed"), "{out:?}");
        };
        assert_eq!(turn_main_ref(&dir).expect("main ref"), None);
        with_env("");
        git(&["config", "mdkg.mainRef", "refs/remotes/origin/trunk"]);
        assert_eq!(
            turn_main_ref(&dir).expect("main ref").as_deref(),
            Some("refs/remotes/origin/trunk")
        );
        with_env("refs/remotes/origin/trunk");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The child half of `only_checkout_mode_refuses_a_launcher_on_main`:
    /// with $MDKG_MAIN_REF set, ref mode's main ref is still the config's.
    /// Run alone it has no repository to read, and passes.
    #[test]
    fn ref_mode_main_ref_ignores_the_environment() {
        let Some(dir) = std::env::var_os("MDKG_TEST_MAIN_REF_DIR") else {
            return;
        };
        let want = std::env::var("MDKG_TEST_MAIN_REF_WANT").expect("want");
        assert_eq!(
            std::env::var(mdkg_git::MAIN_REF_ENV).as_deref(),
            Ok("refs/heads/other")
        );
        // An empty want: none.
        let want = Some(want).filter(|w| !w.is_empty());
        assert_eq!(turn_main_ref(Path::new(&dir)).expect("main ref"), want);
    }

    #[test]
    fn the_launchers_mail_calls_carry_both_pins() {
        let opts = TurnOptions {
            common_dir: Some(PathBuf::from("/repo/.git")),
            trusted_worktree: Some(PathBuf::from("/repo/.worktrees/graph")),
            ..TurnOptions::default()
        };
        let receipts = crate::mail::ReceiptCallbacks {
            review_import: |_, _| unreachable!(),
            baseline: |_| unreachable!(),
            activity: |_, _, _| unreachable!(),
            deliver: |_, _| unreachable!(),
            fault: |_, _| unreachable!(),
            clear: |_, _, _| unreachable!(),
            clears: |_, _, _| unreachable!(),
            sent: |_, _, _, _| unreachable!(),
        };
        let mail = cli_mail(
            PathBuf::from("mdkg"),
            receipts,
            Path::new("/repo/.worktrees/graph"),
            "l".into(),
            &opts,
        );
        assert_eq!(
            mail.trusted_common.as_deref(),
            Some(Path::new("/repo/.git"))
        );
        assert_eq!(
            mail.trusted_worktree.as_deref(),
            Some(Path::new("/repo/.worktrees/graph"))
        );
    }
}
