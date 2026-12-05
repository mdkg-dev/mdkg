//! The full doctor's checkout and ref-mode graph checks.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::remote::{self, Level, Row};
use super::{Check, Status, check, git_out, main_branch_problem, plural};
use crate::config::CallerEnv;
use mdkg_format::program::BIN;
use mdkg_format::shell::plain_word;
use mdkg_graph::config;
use serde_json::Value;

/// Whether the branch work settles on is there.
fn main_check(root: &Path, env: &CallerEnv) -> Check {
    match main_branch_problem(root, env) {
        Some(p) => check("main", Status::Warning, p.problem).hint(p.hint),
        None if !super::in_git_repo(root) => check("main", Status::Skip, "not in a git repository"),
        None => check(
            "main",
            Status::Ok,
            format!(
                "work settles on `{}`",
                mdkg_coord_sqlite::git::main_ref(root)
            ),
        ),
    }
}

/// The graph doctor reads in ref mode: the committed config at the graph
/// tip, as git objects. Doctor never binds the command to the graph ref,
/// which could replay an intent or refresh the cache: it stays a read.
pub(super) struct RefGraph {
    graph: mdkg_graph::graphref::GraphRef,
    pub(super) top: PathBuf,
    pub(super) tip: String,
    graph_id: String,
    pub(super) config: Value,
}

/// Which graph the remaining checks read.
pub(super) enum Mode {
    /// 0.7.0's: the checkout's `.mdkg`, settled on main.
    Checkout,
    /// The graph ref, or `None` when it can't be read (`graph.ref` says
    /// why); no checkout copy stands in.
    Ref(Option<Box<RefGraph>>),
}

/// A value from the clone's common git config file only.
fn common_value(top: &Path, common: &Path, key: &str) -> Option<String> {
    git_out(
        top,
        &[
            "config",
            "--file",
            &common.join("config").to_string_lossy(),
            "--get",
            key,
        ],
    )
}

/// The graph-ref checks of the Config section's doctor table
/// (edd-01a18867, R37), and the code base in place of 0.7.0's `main`
/// check (row 14). In checkout mode: `graph.ref` warns and the `main`
/// check stays, since checkout mode still settles on main.
pub(super) fn graph_ref_checks(
    root: &Path,
    checks: &mut Vec<Check>,
    env: &CallerEnv,
    path: Option<&OsStr>,
) -> Mode {
    if !super::in_git_repo(root) {
        checks.push(main_check(root, env));
        return Mode::Checkout;
    }
    if let Ok(common) = mdkg_git::common_dir(root) {
        match mdkg_graph::graphref::migrate::read_journal(&common) {
            Ok(Some(j)) => {
                checks.push(
                    check(
                        "graph.migrating_ref",
                        Status::Error,
                        format!(
                            "an interrupted graph ref migration ({} -> {} at {}) is in progress",
                            j.from,
                            j.to,
                            short(&j.oid)
                        ),
                    )
                    .hint(format!(
                        "run `{BIN} graph migrate-ref` to finish the interrupted ref migration; \
                         if a ref diverged from {}, inspect both refs with `git rev-parse`/`git \
                         log`, reconcile to the intended graph tip, and remove \
                         `<common>/mdkg/graph/{}` only after refs and `mdkg.graph.*` config agree",
                        short(&j.oid),
                        mdkg_graph::graphref::migrate::MIGRATING_FILE
                    )),
                );
                return Mode::Ref(None);
            }
            Err(e) => {
                checks.push(
                    check("graph.migrating_ref", Status::Error, e.to_string()).hint(format!(
                        "inspect <common>/mdkg/graph/{} before rerunning `{BIN} graph migrate-ref`",
                        mdkg_graph::graphref::migrate::MIGRATING_FILE
                    )),
                );
                return Mode::Ref(None);
            }
            Ok(None) => {}
        }
    }
    let graph = match mdkg_graph::graphref::resolve(root) {
        Ok(Some(graph)) => graph,
        Ok(None) => {
            checks.push(
                // Info, not a warning: checkout mode stays supported until an
                // explicit `--setup`, so `--strict` passes it (dec-01a18ee0
                // item 10).
                check(
                    "graph.ref",
                    Status::Ok,
                    "info: checkout mode: the graph is this checkout's .mdkg, settled on main",
                )
                .hint(format!(
                    "`{BIN} install --setup local` (or `personal`, `professional`) moves this \
                     clone to the graph ref"
                )),
            );
            checks.push(main_check(root, env));
            return Mode::Checkout;
        }
        Err(e) => {
            checks.push(
                check("graph.ref", Status::Error, e.to_string())
                    .hint("fix the mdkg.graph.* keys in the repository's own git config"),
            );
            return Mode::Ref(None);
        }
    };
    let Ok(top) = mdkg_coord_sqlite::git::toplevel(root) else {
        checks.push(check(
            "graph.ref",
            Status::Error,
            "can't find this checkout's top folder",
        ));
        return Mode::Ref(None);
    };
    if let Some(step) = common_value(&top, &graph.common, "mdkg.graph.migrating") {
        checks.push(
            check(
                "graph.migrating",
                Status::Error,
                format!("a migration to the graph ref is part-way through (step {step})"),
            )
            .hint(format!("run `{BIN} install` to finish it")),
        );
    }
    checks.push(code_base_check(&top, &graph));
    let read = graph_ref_read(&top, &graph);
    let found = match read {
        Ok(found) => {
            checks.push(check(
                "graph.ref",
                Status::Ok,
                format!(
                    "{} at {}, graph {}",
                    graph.name,
                    short(&found.tip),
                    found.graph_id
                ),
            ));
            found
        }
        Err(e) => {
            let mut c = check("graph.ref", Status::Error, e.message);
            c.hint = Some(e.hint);
            checks.push(c);
            return Mode::Ref(None);
        }
    };
    checks.extend([shape_check(&found, env), remote_check(&found)]);
    checks.extend(secret_scan_check(&found, path));
    checks.extend([
        intents_check(&found),
        cache_check(&found),
        view_check(&found),
        hand_edits_check(&found),
        design_drift_check(&found),
        exclude_check(&found),
    ]);
    Mode::Ref(Some(Box::new(found)))
}

pub(super) fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

struct Refused {
    message: String,
    hint: String,
}

/// The `graph.ref` errors: missing, symbolic, equal to `mainRef`, checked
/// out on a branch, a tip that doesn't validate strictly, or an identity
/// this clone doesn't record.
fn graph_ref_read(top: &Path, graph: &mdkg_graph::graphref::GraphRef) -> Result<RefGraph, Refused> {
    let refused = |message: String, hint: &str| Refused {
        message,
        hint: hint.into(),
    };
    let install = format!("run `{BIN} install` to set up the graph ref");
    if graph.main_ref.as_deref() == Some(graph.name.as_str()) {
        return Err(refused(
            format!("{} is also mdkg.mainRef, the code base", graph.name),
            "name the code base with `git config mdkg.mainRef <ref>`, or another graph ref",
        ));
    }
    let tip = mdkg_graph::graphref::tip(top, graph).map_err(|e| refused(e.message, &install))?;
    if let Some(branch) = graph.name.strip_prefix("refs/heads/")
        && let Some(path) = checked_out(top, branch)
    {
        return Err(refused(
            format!("{} is checked out in {path}", graph.name),
            &format!("detach it: `git -C {} switch --detach`", plain_word(&path)),
        ));
    }
    // Ref mode binds the root graph at `.mdkg`; a registered folder
    // elsewhere is refused: no command reads it there (#16095).
    crate::config::root_graph_folder(top, graph, Some(&tip)).map_err(|e| Refused {
        message: e.diagnostic.message.clone(),
        hint: e.diagnostic.hint.clone().unwrap_or_default(),
    })?;
    let authority = mdkg_graph::graphref::authority_at(top, &tip)
        .map_err(|e| refused(e.message, "repair the graph's committed config"))?;
    graph
        .check_identity(&authority.graph_id)
        .map_err(|e| refused(e.message, &install))?;
    mdkg_graph::committed::load_strict(top, &tip, "", &authority.graph_id).map_err(|e| {
        refused(
            format!("the tip doesn't validate: {}", e.diagnostic.message),
            "repair the graph with a commit to the graph ref",
        )
    })?;
    Ok(RefGraph {
        graph: graph.clone(),
        top: top.to_path_buf(),
        tip,
        graph_id: authority.graph_id,
        config: authority.config,
    })
}

/// The worktree a branch is checked out in, if any.
fn checked_out(top: &Path, branch: &str) -> Option<String> {
    let list = git_out(top, &["worktree", "list", "--porcelain"])?;
    let mut path = None;
    for line in list.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(p.to_string());
        } else if line.strip_prefix("branch ") == Some(&format!("refs/heads/{branch}")) {
            return path;
        }
    }
    None
}

/// `code_base`, info only: `mainRef` is what workers branch from, and no
/// command but worker worktree creation needs it (R2).
fn code_base_check(top: &Path, graph: &mdkg_graph::graphref::GraphRef) -> Check {
    let Some(main) = &graph.main_ref else {
        return check(
            "code_base",
            Status::Ok,
            "none (mdkg.mainRef is unset): nothing needs one but worker worktrees",
        )
        .hint("name it with `git config mdkg.mainRef <ref>` (`origin/main` is allowed)");
    };
    let Some(at) = mdkg_git::rev_verify(top, &format!("{main}^{{commit}}"))
        .ok()
        .flatten()
    else {
        return check(
            "code_base",
            Status::Warning,
            format!("mdkg.mainRef names {main}, which doesn't resolve"),
        )
        .hint("fetch it, or name another with `git config mdkg.mainRef <ref>`");
    };
    if main.starts_with("refs/remotes/")
        && let Some(age) = fetched_days_ago(top, main)
        && age > 7
    {
        return check(
            "code_base",
            Status::Warning,
            format!("{main} at {}, last fetched {age} days ago", short(&at)),
        )
        .hint("fetch it: `git fetch`");
    }
    check("code_base", Status::Ok, format!("{main} at {}", short(&at)))
}

/// Days since the reflog's newest entry for `name`.
fn fetched_days_ago(top: &Path, name: &str) -> Option<u64> {
    let line = git_out(
        top,
        &["log", "-g", "-n1", "--date=unix", "--format=%gd", name],
    )?;
    let secs: u64 = line.rsplit_once("@{")?.1.strip_suffix('}')?.parse().ok()?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some(now.saturating_sub(secs) / 86_400)
}

fn graph_config(found: &RefGraph) -> Option<mdkg_graph::Config> {
    config::from_snapshot(found.config.clone()).ok()
}

/// `graph.shape`: graph-only, or the full shape G20 keeps for a personal
/// graph pushed to the code's own remote (G7).
fn shape_check(found: &RefGraph, env: &CallerEnv) -> Check {
    let Some(cfg) = graph_config(found) else {
        return check(
            "graph.shape",
            Status::Error,
            "the committed config can't be read",
        );
    };
    let paths = match mdkg_graph::graphref::graph_paths(&cfg) {
        Ok(p) => p,
        Err(e) => {
            return check("graph.shape", Status::Error, e.message)
                .hint("give each workspace a graph folder of its own, never `.`");
        }
    };
    use crate::setup::Shape;
    // A full shape found before the walk's budget ran out: the rest of the
    // tree wasn't checked, which a personal graph warns about rather than
    // failing on (Terra #14932). Any other remote is refused below anyway.
    let unchecked = match crate::setup::shape(
        &found.top,
        &found.tip,
        &paths,
        crate::setup::entry_limit(env),
    ) {
        Ok(Shape::GraphOnly) => return check("graph.shape", Status::Ok, "graph-only"),
        Ok(Shape::Full) => None,
        Ok(Shape::FullUnchecked(why)) => Some(why),
        Err(e) => return check("graph.shape", Status::Error, e.diagnostic.message),
    };
    let code_remote = found
        .graph
        .main_ref
        .as_deref()
        .and_then(|m| m.strip_prefix("refs/remotes/"))
        .and_then(|r| r.split('/').next())
        .unwrap_or("origin");
    match &found.graph.remote {
        Some(r) if r.name != code_remote => check(
            "graph.shape",
            Status::Error,
            format!(
                "the graph ref holds code too (full shape), and graph.remote {} isn't the code's \
                 remote {code_remote}",
                r.name
            ),
        )
        .hint("a remote other than the code's must receive a graph-only ref"),
        _ => match unchecked {
            None => check(
                "graph.shape",
                Status::Ok,
                "full shape (kept for a personal graph)",
            ),
            Some(why) => check(
                "graph.shape",
                Status::Warning,
                format!(
                    "full shape (kept for a personal graph), but the rest of the tree wasn't \
                     checked: {why}"
                ),
            )
            .hint(
                "doctor checks a graph ref's tree only up to that limit, so a path past it \
                 wasn't checked; a smaller tree is checked whole",
            ),
        },
    }
}

/// `graph.remote`: local only, or a remote that exists, isn't a code ref,
/// and keeps its approved destination (G23).
fn remote_check(found: &RefGraph) -> Check {
    let Some(remote) = &found.graph.remote else {
        return check("graph.remote", Status::Ok, "none: local only");
    };
    let url = common_value(
        &found.top,
        &found.graph.common,
        &format!("remote.{}.url", remote.name),
    );
    if url.is_none() {
        return check(
            "graph.remote",
            Status::Error,
            format!(
                "mdkg.graph.remote names {}, which isn't a remote here",
                remote.name
            ),
        )
        .hint("name an existing remote: mdkg never creates one");
    }
    let short_ref = remote
        .remote_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&remote.remote_ref);
    // The turn's and the hook's own list (R33), so the three agree on a
    // mainRef like refs/remotes/origin/release/1.0. Compared without case,
    // lowercased as the hook does (non-ASCII too): a case-folding disk
    // makes `Main` `main`.
    let protected = mdkg_session::branch::protected_refs(
        &mdkg_session::branch::ProtectedRefs {
            main_ref: found.graph.main_ref.as_deref(),
            ..Default::default()
        },
        &[],
    );
    let short_ref = short_ref.to_lowercase();
    if protected.iter().any(|p| p.to_lowercase() == short_ref) {
        return check(
            "graph.remote",
            Status::Error,
            format!(
                "mdkg.graph.remoteRef {} is a protected code branch",
                remote.remote_ref
            ),
        )
        .hint(
            "give the graph its own ref: `git config mdkg.graph.remoteRef refs/heads/mdkg-sync`",
        );
    }
    // The guard, the approval (G23) and the last sync (graph::rows).
    let r = remote::remote_row(&found.top, &found.graph).expect("graph.remote is set");
    rows_check("graph.remote", r)
}

/// A graph sync row as a doctor check.
fn rows_check(name: &str, r: Row) -> Check {
    let status = match r.level {
        Level::Ok => Status::Ok,
        Level::Warning => Status::Warning,
        Level::Error => Status::Error,
    };
    let c = check(name, status, r.message);
    match r.hint {
        Some(h) => c.hint(h),
        None => c,
    }
}

/// `graph.secret_scan`, with a graph remote only: pushes need the scanner.
fn secret_scan_check(found: &RefGraph, path: Option<&OsStr>) -> Option<Check> {
    remote::secret_scan_row(&found.graph, path).map(|r| rows_check("graph.secret_scan", r))
}

/// `graph.intents`: writes recorded but not yet published.
fn intents_check(found: &RefGraph) -> Check {
    match mdkg_graph::intent::Journal::open(&found.graph.common).and_then(|j| j.pending()) {
        Ok(p) if p.is_empty() => check("graph.intents", Status::Ok, "none pending"),
        Ok(p) => check(
            "graph.intents",
            Status::Warning,
            format!("{} pending", plural(p.len(), "intent")),
        )
        .hint(format!(
            "the next graph command replays them; `{BIN} status` runs one"
        )),
        Err(e) => check("graph.intents", Status::Warning, format!("can't read: {e}")),
    }
}

/// `graph.cache`: folders set aside from the graph cache, by kind, each
/// with its own advice (one classifier, shared with `status`).
fn cache_check(found: &RefGraph) -> Check {
    use crate::leases::graph::{Rescue, edit_hint, rescued};
    let folders = rescued(&found.graph.common);
    if folders.is_empty() {
        return check("graph.cache", Status::Ok, "no rescued edits");
    }
    let mut kinds: Vec<(Rescue, &str, usize)> = Vec::new();
    for (kind, label) in [
        (Rescue::HandEdit, "of hand edits"),
        (Rescue::Unclassified, "unclassified"),
        (Rescue::Unfinished, "from an unfinished write"),
    ] {
        let n = folders.iter().filter(|(k, _)| *k == kind).count();
        if n > 0 {
            kinds.push((kind, label, n));
        }
    }
    let summary: Vec<String> = kinds
        .iter()
        .map(|(_, label, n)| format!("{n} {label}"))
        .collect();
    let dir = found.graph.common.join("mdkg/graph/rescued");
    let hint: Vec<String> = kinds
        .iter()
        .map(|(kind, _, _)| edit_hint(Some(&dir), *kind))
        .collect();
    check(
        "graph.cache",
        Status::Warning,
        format!(
            "{} rescued from the graph cache ({})",
            plural(folders.len(), "folder"),
            summary.join(", ")
        ),
    )
    .hint(hint.join("\n"))
}

/// `graph.view`: the optional `.worktrees/graph`, detached at the tip.
fn view_check(found: &RefGraph) -> Check {
    let view = found.top.join(".worktrees/graph");
    if !view.join(".git").exists() {
        return check("graph.view", Status::Ok, "no view");
    }
    if let Some(branch) = view_branch(&view) {
        return check(
            "graph.view",
            Status::Error,
            format!(
                "{} is checked out on {branch}, not detached",
                view.display()
            ),
        )
        .hint(format!(
            "detach it: `git -C {} switch --detach`",
            plain_word(&view.to_string_lossy())
        ));
    }
    if git_out(&view, &["status", "--porcelain"]).is_some_and(|s| !s.is_empty()) {
        return check(
            "graph.view",
            Status::Warning,
            "the view holds hand edits, which are never read",
        );
    }
    if mdkg_git::rev_verify(&view, "HEAD")
        .ok()
        .flatten()
        .as_deref()
        != Some(found.tip.as_str())
    {
        return check("graph.view", Status::Warning, "the view is behind the tip").hint(format!(
            "`git -C {} switch --detach {}`",
            plain_word(&view.to_string_lossy()),
            found.graph.name
        ));
    }
    check("graph.view", Status::Ok, "detached at the tip")
}

/// The branch the view's HEAD is attached to, as `git symbolic-ref -q
/// HEAD` prints it: the end of the symbolic-ref chain, read in process
/// ([`mdkg_git::symbolic_ref`]). A target the in-process read refuses (one
/// that isn't UTF-8) is git's to print, as doctor showed it before.
fn view_branch(view: &Path) -> Option<String> {
    match mdkg_git::symbolic_ref(view, "HEAD") {
        Ok(found) => found,
        Err(_) => git_out(view, &["symbolic-ref", "-q", "HEAD"]),
    }
}

/// `graph.hand_edits`: this checkout's uncommitted graph-folder changes
/// whose content isn't the graph tip's; they're never read.
fn hand_edits_check(found: &RefGraph) -> Check {
    let paths = graph_config(found)
        .and_then(|c| mdkg_graph::graphref::graph_paths(&c).ok())
        .unwrap_or_else(|| vec![".mdkg".into()]);
    // The shared in-process reader answers `git status --porcelain -z
    // --no-renames --untracked-files=all` over the graph folders; git
    // lists them only for a layout it returns `None` for (or can't read).
    let listed = match mdkg_git::hand_edits::checkout_paths(&found.top, &paths) {
        Ok(Some(listed)) => listed,
        Ok(None) | Err(_) => {
            let mut args = vec![
                "status",
                "--porcelain",
                "-z",
                "--no-renames",
                "--untracked-files=all",
                "--",
            ];
            let specs: Vec<String> = paths.iter().map(|p| format!(":(literal){p}")).collect();
            args.extend(specs.iter().map(String::as_str));
            // Untrimmed: the first entry's status may start with a space.
            let out = mdkg_coord_sqlite::git::command(&found.top)
                .args(&args)
                .run(None)
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
            let Some(out) = out else {
                return check("graph.hand_edits", Status::Skip, "git status failed");
            };
            out.split('\0')
                .filter_map(|e| e.get(3..))
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        }
    };
    // Of the uncommitted changes, those whose content isn't the tip's: an
    // edit that matches the graph exactly isn't one.
    let differ = listed
        .iter()
        .filter(|p| worktree_blob(&found.top, p) != tip_blob(found, p))
        .count();
    if differ == 0 {
        return check("graph.hand_edits", Status::Ok, "none");
    }
    check(
        "graph.hand_edits",
        Status::Warning,
        format!(
            "{} uncommitted in this checkout's graph folders differ from the graph; they're never read",
            plural(differ, "path")
        ),
    )
    .hint(crate::leases::graph::hand_edit_hint(None))
}

/// The blob id `path` would have in this checkout, `None` when it's gone.
/// Hashed by git (`hash-object`), which applies the conversions the
/// repository's own attributes and config ask for.
fn worktree_blob(top: &Path, path: &str) -> Option<String> {
    top.join(path)
        .is_file()
        .then(|| git_out(top, &["hash-object", "--", path]))
        .flatten()
        .map(|s| s.trim().to_owned())
}

/// The id of the entry at `path` in the graph tip's tree, `None` when the
/// tip lacks it, as `git rev-parse --verify -q <tip>:<path>` names it: from
/// the tree entry alone, so a gitlink or an entry whose object is missing
/// still has its id. Read in process (`ls-tree` of the one path,
/// [`mdkg_git::history::read`]); git answers a path or layout that read
/// leaves to it.
pub(super) fn tip_blob(found: &RefGraph, path: &str) -> Option<String> {
    tip_entry(&found.graph.common, &found.top, &found.tip, path)
}

/// [`tip_blob`] for the commit `tip` of the repository whose common
/// folder is `common`, git running in the checkout `top` when it must.
fn tip_entry(common: &Path, top: &Path, tip: &str, path: &str) -> Option<String> {
    let listed = mdkg_git::history::read(
        common,
        &[
            "--literal-pathspecs",
            "ls-tree",
            "-z",
            "--full-tree",
            tip,
            "--",
            path,
        ],
    );
    match listed {
        Ok(Some(out)) if out.success() => {
            // `<mode> <type> <id>\t<path>\0`, or nothing for no entry.
            let entry = out.stdout.split(|b| *b == 0).next().unwrap_or_default();
            let meta = entry.split(|b| *b == b'\t').next().unwrap_or_default();
            let id = meta.rsplit(|b| *b == b' ').next().unwrap_or_default();
            (!id.is_empty()).then(|| String::from_utf8_lossy(id).into_owned())
        }
        _ => git_out(
            top,
            &["rev-parse", "--verify", "-q", &format!("{tip}:{path}")],
        )
        .filter(|s| !s.is_empty()),
    }
}

/// `graph.design_drift`, info only (G16, R43): the code base's design
/// folders against the graph tip's.
fn design_drift_check(found: &RefGraph) -> Check {
    let Some(main) = &found.graph.main_ref else {
        return check("graph.design_drift", Status::Skip, "no code base");
    };
    let Some(cfg) = graph_config(found) else {
        return check(
            "graph.design_drift",
            Status::Skip,
            "the committed config can't be read",
        );
    };
    let Ok(design) = mdkg_graph::graphref::design_paths(&cfg) else {
        return check("graph.design_drift", Status::Skip, "no design folders");
    };
    let mut args = vec![
        "diff",
        "--name-only",
        "--no-renames",
        main.as_str(),
        found.tip.as_str(),
        "--",
    ];
    let specs: Vec<String> = design.iter().map(|p| format!(":(literal){p}")).collect();
    args.extend(specs.iter().map(String::as_str));
    let Some(out) = git_out(&found.top, &args) else {
        return check(
            "graph.design_drift",
            Status::Skip,
            format!("{main} doesn't resolve"),
        );
    };
    let differ: Vec<&str> = out.lines().filter(|l| !l.is_empty()).collect();
    if differ.is_empty() {
        return check(
            "graph.design_drift",
            Status::Ok,
            format!("{main}'s design matches the graph"),
        );
    }
    let mut shown = differ
        .iter()
        .take(5)
        .copied()
        .collect::<Vec<_>>()
        .join(", ");
    if differ.len() > 5 {
        shown.push_str(", …");
    }
    let c = check(
        "graph.design_drift",
        Status::Ok,
        format!(
            "info: {} differ from {main}: {shown}",
            plural(differ.len(), "design file")
        ),
    );
    if found.graph.publish_design {
        c.hint("publishing design to the code base arrives with a later release")
    } else {
        c
    }
}

/// The exclusion check: `node edit`'s `.mdkg-edit/` copies stay out of
/// every commit (R45).
fn exclude_check(found: &RefGraph) -> Check {
    let path = found.graph.common.join("info/exclude");
    // The shared reader, by bytes: a non-UTF-8 file can hold the rule.
    // Asked of git itself: a rule a later negation undoes isn't one.
    let held = crate::setup::excluded(&found.top, crate::setup::EDIT_IGNORE).unwrap_or(false);
    if held {
        return check(
            "graph.exclude",
            Status::Ok,
            format!("{} is excluded", crate::setup::EDIT_IGNORE),
        );
    }
    check(
        "graph.exclude",
        Status::Warning,
        format!(
            "{} doesn't exclude {}, where `node edit` keeps its copies",
            path.display(),
            crate::setup::EDIT_IGNORE
        ),
    )
    .hint(format!("run `{BIN} install`, which adds it"))
}
/// The UTF-8 text of `path` on the graph tip, when it is a blob of at most
/// `cap` bytes. The tip is immutable: its type and size are checked before
/// the blob's contents are read, and the exact bytes are kept. Read through
/// the worktree's object reader ([`mdkg_git::ObjectReader`]), in process.
pub fn tip_text(top: &Path, tip: &str, path: &str, cap: u64) -> Option<String> {
    let object = format!("{tip}:{path}");
    let mut reader = mdkg_git::ObjectReader::open(top).ok()?;
    let info = reader.info(&object).ok()??;
    if info.kind != "blob" || info.size > cap {
        return None;
    }
    let (_, bytes) = reader.contents(&object, cap).ok()??;
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// The tip's file reads (`tip_text`, `tip_entry`) answer as git's
    /// `cat-file` and `rev-parse <tip>:<path>` did, exact bytes kept, and
    /// start no git (GITSPAWNS-DOCTOR).
    #[test]
    fn the_tips_files_are_read_in_process_with_their_exact_bytes() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-tip-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        std::fs::write(dir.join("skill.md"), "exact\n\n").unwrap();
        std::fs::write(dir.join("folder/big.md"), "x".repeat(64)).unwrap();
        crate::test_git::init(&dir, "main");
        git(&dir, &["add", "-A"]);
        git(
            &dir,
            &[
                "-c",
                "user.name=Doctor Test",
                "-c",
                "user.email=doctor@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "start",
            ],
        );
        let tip = git(&dir, &["rev-parse", "HEAD"]);
        let blob = git(&dir, &["rev-parse", "HEAD:skill.md"]);
        let tree = git(&dir, &["rev-parse", "HEAD:folder"]);
        // Warm the worktree check, which is cached, then count.
        assert!(super::super::in_git_repo(&dir));
        let runs = mdkg_git::git_runs();
        assert_eq!(
            tip_text(&dir, &tip, "skill.md", 1024).as_deref(),
            Some("exact\n\n"),
            "the trailing newlines are kept"
        );
        assert_eq!(
            tip_text(&dir, &tip, "folder/big.md", 63),
            None,
            "over the cap"
        );
        assert!(
            tip_text(&dir, &tip, "folder/big.md", 64).is_some(),
            "at the cap"
        );
        assert_eq!(tip_text(&dir, &tip, "folder", 1 << 20), None, "a tree");
        assert_eq!(tip_text(&dir, &tip, "gone.md", 1024), None, "absent");
        let common = dir.join(".git");
        assert_eq!(tip_entry(&common, &dir, &tip, "skill.md"), Some(blob));
        assert_eq!(tip_entry(&common, &dir, &tip, "folder"), Some(tree));
        assert_eq!(tip_entry(&common, &dir, &tip, "gone.md"), None);
        assert_eq!(mdkg_git::git_runs(), runs, "a tip read started git");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// An entry's id comes from the tree alone, as git's `rev-parse
    /// <tip>:<path>` gives it: a gitlink whose commit isn't here, and a
    /// path holding a newline, still name their ids (GITSPAWNS-DOCTOR F2).
    #[test]
    fn a_tip_entry_is_named_from_its_tree_entry_alone() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-entry-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::test_git::init(&dir, "main");
        std::fs::write(dir.join("line\nbreak.md"), "x\n").unwrap();
        git(&dir, &["add", "-A"]);
        let dangling = "1234567890123456789012345678901234567890";
        git(
            &dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{dangling},skill"),
            ],
        );
        git(
            &dir,
            &[
                "-c",
                "user.name=Doctor Test",
                "-c",
                "user.email=doctor@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "start",
            ],
        );
        let tip = git(&dir, &["rev-parse", "HEAD"]);
        let newline = git(&dir, &["rev-parse", "HEAD:line\nbreak.md"]);
        assert_eq!(git(&dir, &["rev-parse", "HEAD:skill"]), dangling);
        let common = dir.join(".git");
        assert!(super::super::in_git_repo(&dir));
        let runs = mdkg_git::git_runs();
        assert_eq!(
            tip_entry(&common, &dir, &tip, "skill").as_deref(),
            Some(dangling),
            "a dangling gitlink"
        );
        assert_eq!(
            tip_entry(&common, &dir, &tip, "line\nbreak.md"),
            Some(newline),
            "a newline in the path"
        );
        assert_eq!(mdkg_git::git_runs(), runs, "an entry read started git");
        assert_eq!(tip_text(&dir, &tip, "skill", 1024), None, "not a blob");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The view's branch is git's answer: a chained HEAD names the end of
    /// the chain, and a target that isn't UTF-8 is still named, as git
    /// prints it (GITSPAWNS-DOCTOR F3).
    #[test]
    fn the_views_branch_is_the_one_git_names() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-view-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        crate::test_git::init(&dir, "main");
        git(
            &dir,
            &[
                "-c",
                "user.name=Doctor Test",
                "-c",
                "user.email=doctor@example.invalid",
                "commit",
                "--quiet",
                "--allow-empty",
                "-m",
                "start",
            ],
        );
        let gits = |dir: &Path| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["symbolic-ref", "-q", "HEAD"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        assert_eq!(view_branch(&dir), gits(&dir), "plain");
        assert_eq!(view_branch(&dir).as_deref(), Some("refs/heads/main"));
        // HEAD -> refs/heads/alias -> refs/heads/main.
        git(
            &dir,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/main"],
        );
        git(&dir, &["symbolic-ref", "HEAD", "refs/heads/alias"]);
        mdkg_git::fresh_reads();
        assert_eq!(view_branch(&dir), gits(&dir), "chained");
        assert_eq!(view_branch(&dir).as_deref(), Some("refs/heads/main"));
        // A target that isn't UTF-8.
        std::fs::write(dir.join(".git/HEAD"), b"ref: refs/heads/caf\xe9\n").unwrap();
        mdkg_git::fresh_reads();
        let named = gits(&dir);
        assert!(
            named
                .as_deref()
                .is_some_and(|n| n.starts_with("refs/heads/caf"))
        );
        assert_eq!(view_branch(&dir), named, "not UTF-8");
        std::fs::remove_dir_all(&dir).ok();
    }
}
