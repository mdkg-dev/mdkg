//! The full setup report. Only identity repair writes clone-local records.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use mdkg_format::{Code, Diagnostic, program::BIN};
use mdkg_graph::{ErrorKind, GraphError, config};
use mdkg_ops::GraphRef as _;
use mdkg_session::program::{npm_launcher, runs_program};
use mdkg_session::{
    Harness,
    install::worktree::{self, RepairStatus},
    projection::Projections,
};
use serde_json::Value;

use super::ref_graph::{Mode, RefGraph, graph_ref_checks, short, tip_blob, tip_text};
use super::{
    Check, CheckPosition, DoctorEnvironment, Status, check, diagnostic, judge_config, plural,
    report, store_check,
};
use crate::leases::repo::Repo;
use mdkg_coord_sqlite::git::{
    MIN_VERSION as GIT_MIN, minimum_version as git_minimum, upgrade_hint as git_upgrade_hint,
};

/// The graph's folder: the nearest at or above `start` with a config, as
/// git finds its repository, or `start` itself.
pub fn find_root(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|d| config::has_config(d))
        .map_or_else(|| start.to_path_buf(), Path::to_path_buf)
}

/// Full diagnostics for the call's exact folder.
pub(crate) fn all(
    call: &crate::Call,
    req: &super::StoreRequest,
) -> crate::Report<super::DoctorData> {
    full_report(call, req.strict, false)
}

/// The full report after attempting clone-local identity repair.
pub(crate) fn repair(
    call: &crate::Call,
    req: &super::StoreRequest,
) -> crate::Report<super::DoctorData> {
    if call.read_only() {
        return crate::op::failed(GraphError::usage(
            Code::StoreReadOnly,
            "doctor --repair writes clone-local identity records; open the call for writes",
        ));
    }
    full_report(call, req.strict, true)
}

fn full_report(call: &crate::Call, strict: bool, repair: bool) -> crate::Report<super::DoctorData> {
    let mut legacy = false;
    let checks = all_checks(call, repair, &mut legacy);
    let mut diagnostics = checks.iter().filter_map(diagnostic).collect::<Vec<_>>();
    // A notice, not a check: it doesn't affect the warning count or strict mode.
    if legacy {
        diagnostics.push(super::legacy_projections_warning());
    }
    report(
        call.folder().display().to_string(),
        checks,
        diagnostics,
        strict,
    )
}

fn host_checks(
    call: &crate::Call,
    checks: &mut Vec<Check>,
    position: CheckPosition,
    context: &super::CheckContext<'_>,
) {
    checks.extend(
        call.host()
            .doctor_checks
            .iter()
            .filter(|check| check.position == position)
            .map(|check| (check.run)(context)),
    );
}

/// Every check, in order; `legacy` is set when the config has no projections
/// key.
fn all_checks(call: &crate::Call, repair: bool, legacy: &mut bool) -> Vec<Check> {
    let root = call.folder();
    let config_files = call.inputs.git_config_files.as_deref();
    let environment = &call.host().doctor_environment;
    let path = environment.path.as_deref();
    let (git, git_path) = mdkg_git::find_git(path);
    let mut checks = vec![binary(call), path_check(path), git_check(&git, &git_path)];
    let mode = graph_ref_checks(root, &mut checks, call.env(), path);
    // The projections' files are the checkout's in either mode.
    let mut files = root.to_path_buf();
    let projections = match &mode {
        Mode::Checkout => {
            checks.push(identity_check(root, repair));
            checks.push(graph_worktree_check(root, config_files, call.read_only()));
            let (config_check, cfg) = config_check(root, call.env(), config_files);
            checks.push(config_check);
            match &cfg {
                Some(cfg) => {
                    checks.push(graph_check(root, cfg));
                    checks.push(mirrors_check(root, cfg));
                }
                None => {
                    checks.push(check("graph", Status::Skip, "no readable config"));
                    checks.push(check("mirrors", Status::Skip, "no readable config"));
                }
            }
            *legacy = std::fs::read_to_string(root.join(config::CONFIG_PATH))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .is_some_and(|c| c.is_object() && super::legacy_projections(&c));
            // A config with unreadable projections fails the config check;
            // the checks below then check none.
            Projections::read(root).unwrap_or_else(|_| Projections::none())
        }
        Mode::Ref(Some(found)) => {
            files = found.top.clone();
            let (config_check, cfg) = judge_config(
                config::from_snapshot(found.config.clone()),
                found.config.clone(),
                Some(Ok(found.config.clone())),
                None,
            );
            checks.push(config_check);
            checks.push(match &cfg {
                Some(cfg) => ref_graph_check(found, cfg),
                None => check("graph", Status::Skip, "no readable config"),
            });
            checks.push(match &cfg {
                Some(cfg) => ref_mirrors_check(found, cfg),
                None => check("mirrors", Status::Skip, "no readable config"),
            });
            *legacy = found.config.is_object() && super::legacy_projections(&found.config);
            Projections::from_config(&found.config).unwrap_or_else(|_| Projections::none())
        }
        Mode::Ref(None) => {
            for name in ["config", "graph", "mirrors"] {
                checks.push(check(
                    name,
                    Status::Skip,
                    "the graph ref can't be read (see graph.ref); no checkout copy stands in",
                ));
            }
            Projections::none()
        }
    };
    checks.push(store_check(&files, call.env()));
    checks.push(graph_names_check(&files, config_files));
    let context = super::CheckContext {
        root,
        projection_root: &files,
        projections: &projections,
        graph_tip: match &mode {
            Mode::Ref(Some(found)) => Some(found.tip.as_str()),
            _ => None,
        },
    };
    host_checks(call, &mut checks, CheckPosition::BeforeMcp, &context);
    checks.push(mcp_check(&files, &projections, path));
    let ref_graph = match &mode {
        Mode::Ref(Some(found)) => Some(found.as_ref()),
        _ => None,
    };
    checks.push(agents_check(&files, &projections, ref_graph));
    checks.push(match &mode {
        Mode::Checkout => crate::context::doctor_check(root, &projections, call.clock().now_ms),
        Mode::Ref(Some(found)) => {
            crate::context::doctor_check(&found.top, &projections, call.clock().now_ms)
        }
        Mode::Ref(None) => check(
            crate::context::KEY,
            Status::Skip,
            "the graph ref can't be read (see graph.ref)",
        ),
    });
    host_checks(
        call,
        &mut checks,
        CheckPosition::BeforeTrustedCallers,
        &context,
    );
    checks.push(trusted_callers_check(environment));
    checks
}

/// `coordination.trusted_callers` in the user config: a warning for each
/// entry `--as-caller-pid` ignores (a folder that is a link, isn't yours
/// or others can write; a program others can write), and a warning for a
/// setting that can't be read (a user config in a Git worktree is
/// ignored for it), never an error: doctor fails for no one who doesn't
/// use the setting.
fn trusted_callers_check(environment: &DoctorEnvironment) -> Check {
    use mdkg_format::settings::{Environment, Paths};

    let user = Paths::user_path(Environment {
        home: environment
            .home
            .as_deref()
            .filter(|home| !home.as_os_str().is_empty()),
        xdg_config_home: environment.xdg_config_home.as_deref(),
        git: None,
    })
    .map_err(|e| e.to_string());
    trusted_callers_judge(
        user.and_then(|path| mdkg_session::caller::trusted_callers(path.as_deref())),
    )
}

fn trusted_callers_judge(read: Result<mdkg_session::caller::Trusted, String>) -> Check {
    match read {
        Err(why) => check("trusted_callers", Status::Warning, why).hint(
            "fix coordination.trusted_callers in your user config (~/.config/mdkg/config.json)",
        ),
        Ok(t) if t.ignored.is_empty() && t.is_empty() => {
            check("trusted_callers", Status::Skip, "no trusted callers listed")
        }
        Ok(t) if t.ignored.is_empty() => check(
            "trusted_callers",
            Status::Ok,
            format!(
                "{} and {} listed",
                plural(t.programs.len(), "program"),
                plural(t.folders.len(), "folder")
            ),
        ),
        Ok(t) => check(
            "trusted_callers",
            Status::Warning,
            t.ignored
                .iter()
                .map(|(p, why)| {
                    // An entry is shown as listed, unless it looks like a
                    // credential (one pasted into the setting by mistake).
                    let listed = p.to_string_lossy();
                    let shown = if crate::credentials::looks_secret(&listed) {
                        "<redacted>"
                    } else {
                        &listed
                    };
                    format!("{shown} is ignored: {why}")
                })
                .collect::<Vec<_>>()
                .join("; "),
        )
        .hint(
            "list a program, or a folder of yours that only you can write, by its own \
             path; --as-caller-pid ignores the rest",
        ),
    }
}
pub fn checkout_topology(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<Option<Repo>, GraphError> {
    // Init may create several missing folders. Inspect the nearest existing
    // ancestor without treating a present, damaged entry as an absent folder.
    let mut existing = root;
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = existing.parent() else {
                    break;
                };
                existing = parent;
            }
            Err(e) => return Err(crate::store::git_error(e)),
        }
    }
    match Repo::open(existing, config_files, None) {
        Ok(repo) => Ok(Some(repo)),
        // A present but damaged Git entry must not bypass the freeze gate.
        Err(e)
            if existing
                .ancestors()
                .any(|p| std::fs::symlink_metadata(p.join(".git")).is_ok()) =>
        {
            Err(e)
        }
        Err(_) => Ok(None),
    }
}

/// Non-repositories retain each command's existing missing-graph/git error.
/// In a repository, no graph config or coordinator store is read here.
pub fn inspect_graph_checkout(
    root: &Path,
    config_files: Option<&[PathBuf]>,
) -> Result<Option<RepairStatus>, GraphError> {
    // Repo::open checks only Git topology and caches that check; it does
    // not parse config. Keep the ordinary command's Git error on failure.
    let Some(repo) = checkout_topology(root, config_files)? else {
        return Ok(None);
    };
    worktree::repair_status(&repo.top).map_err(mdkg_session::RunError::into_graph_error)
}

fn identity_check(root: &Path, repair: bool) -> Check {
    if mdkg_coord_sqlite::git::common_dir(root).is_err() {
        return check("graph_identity", Status::Skip, "no git common directory");
    }
    match mdkg_session::install::worktree::repair_identities(root, repair) {
        Ok(writes) if writes.is_empty() => check(
            "graph_identity",
            Status::Ok,
            "no missing graph identity records",
        ),
        Ok(writes) if repair => check(
            "graph_identity",
            Status::Ok,
            format!("wrote: {}", writes.join("; ")),
        ),
        Ok(writes) => check(
            "graph_identity",
            Status::Warning,
            format!("identity repair would write: {}", writes.join("; ")),
        )
        .hint(format!(
            "run {BIN} doctor --repair to add only these records"
        )),
        Err(e) => {
            let mut c = check("graph_identity", Status::Error, e.message);
            c.hint = e.hint;
            c
        }
    }
}

fn graph_worktree_check(root: &Path, config_files: Option<&[PathBuf]>, read_only: bool) -> Check {
    match inspect_graph_checkout(root, config_files) {
        Ok(Some(state)) => {
            let hint = state.hint();
            check("graph_worktree", Status::Error, state.reason).hint(hint)
        }
        Ok(None) => graph_sync_check(root, read_only),
        Err(e) => check("graph_worktree", Status::Error, e.diagnostic.message)
            .hint("inspect the shared graph checkout with git -C .worktrees/graph status"),
    }
}

/// A graph checkout that can no longer follow main by fast-forward: after
/// a squash or rebase merge of the graph branch it stays behind for good,
/// which only install said (e2e UX). The sync runs as a dry run. The
/// content comparison may write Git objects, so a read-only call skips it.
fn graph_sync_check(root: &Path, read_only: bool) -> Check {
    let ok = || check("graph_worktree", Status::Ok, "no frozen graph checkout");
    let Ok(Some(graph)) = worktree::registered_graph_checkout(root) else {
        return ok();
    };
    let main = mdkg_coord_sqlite::git::main_ref(root);
    match worktree::sync_graph(&graph, &main, true) {
        Ok(sync)
            if sync
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("diverged")) =>
        {
            if read_only {
                return check(
                    "graph_worktree",
                    Status::Skip,
                    "a read-only call cannot check whether main already holds the diverged graph",
                );
            }
            match already_merged(&graph, &main) {
                Ok(false) => ok(),
                Ok(true) => check(
                    "graph_worktree",
                    Status::Warning,
                    format!(
                        "the graph checkout has diverged from {main}, so it no longer follows \
                         it (a squash or rebase merge of the graph branch)"
                    ),
                )
                // Everything it holds is in main, so moving the branch to main
                // loses nothing, and --keep refuses if it would; merging main
                // into it would still not fast-forward.
                .hint(graph_sync_recovery_hint(&graph, &main)),
                Err(why) => check(
                    "graph_worktree",
                    Status::Warning,
                    format!(
                        "the graph checkout has diverged from {main}, and doctor could not \
                         compare its content against {main}: {why}"
                    ),
                ),
            }
        }
        _ => ok(),
    }
}

fn graph_sync_recovery_hint(graph: &Path, main: &str) -> String {
    format!(
        "{main} already holds its content: move the graph branch to {main} \
         (`git -C {} reset --keep {main}`), and merge the graph branch into \
         {main} with a merge commit from now on",
        mdkg_format::shell::hint_word(&graph.to_string_lossy())
    )
}

/// Quotes a directory path for `GIT_ALTERNATE_OBJECT_DIRECTORIES` using Git's
/// C-style quoting rule when the path contains `:` or quoting metacharacters,
/// so a colon in a repository path never splits the alternate entry.
fn quote_git_alternate_dir(path: &Path) -> std::ffi::OsString {
    let Some(s) = path.to_str() else {
        return path.as_os_str().to_os_string();
    };
    let needs_quote = s
        .bytes()
        .any(|b| matches!(b, b':' | b'"' | b'\\' | b'\n' | b'\r'));
    if !needs_quote {
        return path.as_os_str().to_os_string();
    }
    let mut quoted = String::with_capacity(s.len() + 4);
    quoted.push('"');
    for ch in s.chars() {
        match ch {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    std::ffi::OsString::from(quoted)
}

/// Whether merging the graph checkout's HEAD into `main` would change
/// nothing: its commits are in main by content, not ancestry, as a squash
/// or rebase merge leaves them. A graph branch with work main lacks yet
/// is the normal state, not this.
///
/// Writes any ephemeral merge-tree objects into a disposable temporary object
/// directory (reading the repository's objects via alternates) so `doctor`
/// never adds loose objects to the repository's `.git/objects`.
fn already_merged(graph: &Path, main: &str) -> Result<bool, String> {
    struct TempObjects(PathBuf);
    impl Drop for TempObjects {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let common =
        mdkg_git::common_dir(graph).map_err(|e| format!("resolving git common dir: {e}"))?;
    let tmp_objects = std::env::temp_dir().join(format!(
        "mdkg-doctor-objects-{}-{}",
        std::process::id(),
        mdkg_format::Uuid7::now()
    ));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
        .create(&tmp_objects)
        .map_err(|e| format!("creating temporary object dir: {e}"))?;
    let _guard = TempObjects(tmp_objects.clone());
    let alt_objects = quote_git_alternate_dir(&common.join("objects"));
    let run = |args: &[&str], isolate: bool| -> Result<String, String> {
        let mut cmd = mdkg_git::command(graph);
        if isolate {
            cmd = cmd
                .env("GIT_OBJECT_DIRECTORY", &tmp_objects)
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alt_objects);
        }
        let out = cmd
            .args(args)
            .run(None)
            .map_err(|e| format!("running git {}: {e}", args.first().copied().unwrap_or("")))?;
        if !out.status.success() {
            return Err(format!(
                "git {} exited {}: {}",
                args.first().copied().unwrap_or(""),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let merged = run(
        &["merge-tree", "--write-tree", "--no-messages", main, "HEAD"],
        true,
    )?;
    let tree = run(
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{main}^{{tree}}"),
        ],
        false,
    )?;
    Ok(merged.lines().next() == Some(tree.as_str()))
}

/// This build: version, commit and where it runs from.
fn binary(call: &crate::Call) -> Check {
    let exe = std::env::current_exe()
        .ok()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "an unknown path".into());
    check(
        "binary",
        Status::Ok,
        format!(
            "{BIN} {} at {exe}",
            call.host()
                .doctor_version
                .unwrap_or(&call.host().build.version)
        ),
    )
}

/// Every `name` on the host-supplied search path, in order (absolute entries only, as the
/// coordinator's git search does).
fn on_path(name: &str, path: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(path) = path else {
        return Vec::new();
    };
    let exts: Vec<String> = if cfg!(windows) {
        vec![".exe".into(), ".cmd".into(), String::new()]
    } else {
        vec![String::new()]
    };
    let mut found = Vec::new();
    for dir in std::env::split_paths(path).filter(|d| d.is_absolute()) {
        for ext in &exts {
            let p = dir.join(format!("{name}{ext}"));
            if p.is_file() && !found.contains(&p) {
                found.push(p);
            }
        }
    }
    found
}

/// Whether a program is mdkg 0.6.0, the TypeScript CLI (npm's link into
/// `node_modules/mdkg`, or a script run by node). The 0.7 npm package,
/// also `mdkg`, is a script too, but one with binaries beside it.
fn is_typescript_mdkg(p: &Path) -> bool {
    if npm_launcher(p).is_some() {
        return false;
    }
    let real = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = real.to_string_lossy().replace('\\', "/");
    if s.contains("node_modules/mdkg/") {
        return true;
    }
    let head = std::fs::File::open(&real).ok().and_then(|f| {
        use std::io::Read;
        let mut buf = [0u8; 128];
        let n = f.take(128).read(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    });
    head.is_some_and(|h| {
        h.starts_with("#!") && h.lines().next().is_some_and(|l| l.contains("node"))
    })
}

/// Whether running `mdkg` (and this build's own name) runs this build.
fn path_check(path: Option<&OsStr>) -> Check {
    let exe = std::env::current_exe().ok();
    let mine = on_path(BIN.as_str(), path);
    let mut problems = Vec::new();
    let mut hints = Vec::new();
    match (mine.first(), &exe) {
        (None, _) => {
            problems.push(format!("`{BIN}` isn't on PATH"));
            hints.push(
                "add the folder holding it to PATH (cargo installs into ~/.cargo/bin)".to_string(),
            );
        }
        (Some(first), Some(exe)) if !runs_program(first, exe) => {
            problems.push(format!(
                "`{BIN}` on PATH is {}, not this build",
                first.display()
            ));
            hints.push(format!(
                "run `{BIN} doctor` with the one on PATH, or reorder PATH"
            ));
        }
        _ => {}
    }
    // Until the rename, `mdkg` may still be 0.6.0; after it, 0.6.0 ahead
    // of this build on PATH runs instead of it.
    let mdkg = on_path("mdkg", path);
    if let Some(first) = mdkg.first()
        && is_typescript_mdkg(first)
    {
        if BIN == "mdkg" {
            problems.push(format!(
                "`mdkg` on PATH is mdkg 0.6.0 (TypeScript) at {}",
                first.display()
            ));
            hints.push(
                "remove it with `npm uninstall -g mdkg`, or put this build's folder first on PATH"
                    .to_string(),
            );
        } else if problems.is_empty() {
            return check(
                "path",
                Status::Ok,
                format!("`{BIN}` on PATH is this build; `mdkg` is still 0.6.0 (TypeScript)"),
            );
        }
    }
    if problems.is_empty() {
        check("path", Status::Ok, format!("`{BIN}` on PATH is this build"))
    } else {
        check("path", Status::Warning, problems.join("; ")).hint(hints.join("; "))
    }
}

/// `git version 2.47.1 (Apple Git-154)` as (2, 47, 1).
fn git_version(line: &str) -> Option<(u64, u64, u64)> {
    let v = line.trim().strip_prefix("git version ")?;
    let mut parts = v.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    // Source builds without release tags can report e.g. 2.45.GIT. The
    // major/minor still establish the floor; an unspecified patch is zero.
    let patch = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    Some((major, minor, patch))
}

fn git_check(program: &Path, path: &OsStr) -> Check {
    let out = std::process::Command::new(program)
        .arg("--version")
        .env("PATH", path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let line = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => {
            let minimum = git_minimum();
            return check(
                "git",
                Status::Error,
                format!(
                    "git at {} isn't installed, or doesn't run; mdkg requires Git {minimum} or later",
                    program.display()
                ),
            )
            .hint(git_upgrade_hint());
        }
    };
    git_version_check(program, &line)
}

fn git_version_check(program: &Path, line: &str) -> Check {
    let minimum = git_minimum();
    match git_version(line) {
        Some(v) if v >= GIT_MIN => check(
            "git",
            Status::Ok,
            format!("{line} at {}", program.display()),
        ),
        Some(_) => check(
            "git",
            Status::Error,
            format!(
                "{line} at {} is too old; mdkg requires Git {minimum} or later \
                 (`--attr-source`)",
                program.display()
            ),
        )
        .hint(git_upgrade_hint()),
        None => check(
            "git",
            Status::Error,
            format!(
                "can't read git's version from {line:?} at {}; mdkg requires Git {minimum} or later",
                program.display()
            ),
        )
        .hint(git_upgrade_hint()),
    }
}

/// Install and doctor must agree before install opens a coordinator or writes
/// projections: an older Git cannot safely set up worker worktrees.
pub fn require_git() -> Result<(), mdkg_graph::GraphError> {
    let (program, path) = mdkg_coord_sqlite::git::git_program();
    let check = git_check(program, path);
    if check.status == Status::Ok {
        Ok(())
    } else {
        Err(mdkg_graph::GraphError::new(
            ErrorKind::Validation,
            Diagnostic::error(Code::IoGitFailed, check.summary),
        )
        .with_hint(format!(
            "{}; install and install --undo both need supported Git to access the coordinator",
            check.hint.unwrap_or_else(git_upgrade_hint)
        )))
    }
}

/// The config: present, readable by this build, and the 0.7.0 keys
/// (`graph_id`, `work.committed`) well formed.
fn config_check(
    root: &Path,
    env: &crate::config::CallerEnv,
    config_files: Option<&[PathBuf]>,
) -> (Check, Option<mdkg_graph::Config>) {
    if !config::has_config(root) {
        return (
            check(
                "config",
                Status::Error,
                format!("no {} here or above", config::CONFIG_PATH),
            )
            .hint(crate::init::missing_config_hint(
                root,
                crate::setup::entry_limit(env),
            )),
            None,
        );
    }
    let raw: Value = std::fs::read_to_string(root.join(config::CONFIG_PATH))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    // The mail settings run from the committed authority, not this file.
    let repo = Repo::open(root, config_files, None).ok();
    let committed = repo.as_ref().map(Repo::committed_config);
    let unmigrated = repo.as_ref().map(super::migration::unmigrated_hint);
    judge_config(config::load(root), raw, committed, unmigrated)
}

fn graph_check(root: &Path, cfg: &mdkg_graph::Config) -> Check {
    match mdkg_graph::validate::validate_tasks_at(
        root,
        root,
        cfg,
        &std::collections::HashMap::new(),
    ) {
        Ok(r) if r.ok() => check(
            "graph",
            Status::Ok,
            format!("valid, {}", plural(r.warnings.len(), "warning")),
        ),
        Ok(r) => check(
            "graph",
            Status::Error,
            format!(
                "{}, {}",
                plural(r.errors.len(), "error"),
                plural(r.warnings.len(), "warning")
            ),
        )
        .hint(format!("`{BIN} validate` lists them")),
        Err(e) => check("graph", Status::Error, e.diagnostic.message.clone()),
    }
}

/// Canonical task and graph validation on the committed ref tip (plus any
/// clone-local work), materialized in a disposable temporary folder so
/// ref-mode `doctor` matches `mdkg validate` without writing to the clone.
fn ref_graph_check(found: &RefGraph, cfg: &mdkg_graph::Config) -> Check {
    use mdkg_graph::cache::{self, Cache};
    struct Guard(PathBuf);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = cache::discard_materialized(&self.0);
        }
    }
    let paths = match mdkg_graph::graphref::graph_paths(cfg) {
        Ok(paths) => paths,
        Err(e) => return check("graph", Status::Error, e.message),
    };
    let base = std::env::temp_dir();
    let temp = std::fs::canonicalize(&base).unwrap_or(base);
    let folder = temp.join(format!(
        "{}{}",
        cache::MATERIALIZED_PREFIX,
        mdkg_format::Uuid7::now()
    ));
    // `Cache::materialize` owns cleanup on partial population failure; take
    // cleanup ownership here only once `materialize` created `folder`.
    if let Err(e) =
        Cache::open_read_only(&found.top).and_then(|c| c.materialize(&found.tip, &paths, &folder))
    {
        return check("graph", Status::Error, e.to_string());
    }
    let _guard = Guard(folder.clone());
    let mat_cfg = match mdkg_graph::config::load(&folder) {
        Ok(c) => c,
        Err(e) => return check("graph", Status::Error, e.diagnostic.message.clone()),
    };
    match mdkg_graph::validate::validate_tasks_at(
        &folder,
        &found.top,
        &mat_cfg,
        &std::collections::HashMap::new(),
    ) {
        Ok(mut r) => {
            r.warnings.retain(|d| {
                !matches!(
                    d.code,
                    mdkg_format::Code::SkillMirrorDrift | mdkg_format::Code::SkillMirrorMissing
                )
            });
            if r.ok() {
                check(
                    "graph",
                    Status::Ok,
                    format!("valid at {} (read from the graph ref)", short(&found.tip)),
                )
            } else {
                check(
                    "graph",
                    Status::Error,
                    format!(
                        "{}, {}",
                        plural(r.errors.len(), "error"),
                        plural(r.warnings.len(), "warning")
                    ),
                )
                .hint(format!("`{BIN} validate` lists them"))
            }
        }
        Err(e) => check("graph", Status::Error, e.diagnostic.message.clone()),
    }
}

fn mirrors_check(root: &Path, cfg: &mdkg_graph::Config) -> Check {
    let diags = crate::skills::mirrors::mirror_check(
        root,
        crate::leases::graph::for_root(root).as_deref(),
        cfg,
        None,
    );
    judge_mirrors(root, cfg, diags, crate::skills::SKILLS_DIR)
}

fn ref_skill_count(top: &Path, tip: &str) -> usize {
    let Ok(mut objects) = mdkg_git::ObjectReader::open(top) else {
        return 0;
    };
    let spec = format!("{tip}:{}", crate::skills::SKILLS_DIR);
    objects
        .tree(&spec, 4 << 20)
        .ok()
        .flatten()
        .map(|(_, entries)| entries.into_iter().filter(|e| e.mode == "40000").count())
        .unwrap_or(0)
}

fn ref_mirrors_check(found: &RefGraph, cfg: &mdkg_graph::Config) -> Check {
    if cfg.skill_mirror_targets.is_empty() {
        let skills = ref_skill_count(&found.top, &found.tip);
        return check(
            "mirrors",
            Status::Ok,
            format!(
                "{} in the graph ref; no skill mirror is enabled",
                plural(skills, "skill")
            ),
        );
    }
    let snapshot = match crate::setup::ProjectionSource::read(&found.top, &found.tip) {
        Ok(s) => s,
        Err(e) => {
            return check(
                "mirrors",
                Status::Warning,
                format!(
                    "can't read skills from the graph tip: {}",
                    e.diagnostic.message
                ),
            )
            .hint(format!("`{BIN} skills validate` checks the mirrors"));
        }
    };
    let diags =
        crate::skills::mirrors::mirror_check_ref(&found.top, snapshot.path(), &found.tip, cfg);
    judge_mirrors(snapshot.path(), cfg, diags, "the graph ref")
}

fn judge_mirrors(
    root: &Path,
    cfg: &mdkg_graph::Config,
    diags: Vec<Diagnostic>,
    where_: &str,
) -> Check {
    let skills = std::fs::read_dir(root.join(crate::skills::SKILLS_DIR))
        .map(|e| {
            e.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .count()
        })
        .unwrap_or(0);
    let mut problems = Vec::new();
    let mut info = Vec::new();
    for d in diags {
        if d.severity == mdkg_format::Severity::Info {
            info.push(d);
        } else {
            problems.push(d);
        }
    }
    if problems.is_empty() && cfg.skill_mirror_targets.is_empty() {
        return check(
            "mirrors",
            Status::Ok,
            format!(
                "{} in {where_}; no skill mirror is enabled",
                plural(skills, "skill")
            ),
        );
    }
    if problems.is_empty() {
        let summary = if info.is_empty() {
            format!(
                "{} mirrored to {}",
                plural(skills, "skill"),
                cfg.skill_mirror_targets.join(", ")
            )
        } else {
            let mut codes: Vec<&str> = info.iter().map(|d| d.code.as_str()).collect();
            codes.sort_unstable();
            codes.dedup();
            format!(
                "{} mirrored to {} ({}: {})",
                plural(skills, "skill"),
                cfg.skill_mirror_targets.join(", "),
                plural(info.len(), "note"),
                codes.join(", ")
            )
        };
        let mut out = check("mirrors", Status::Ok, summary);
        if !info.is_empty() {
            out = out.hint(format!(
                "`{BIN} skills validate` lists the informational mirror notes"
            ));
        }
        return out;
    }
    let mut codes: Vec<&str> = problems.iter().map(|d| d.code.as_str()).collect();
    codes.sort_unstable();
    codes.dedup();
    let summary = if info.is_empty() {
        format!(
            "{}: {}",
            plural(problems.len(), "problem"),
            codes.join(", ")
        )
    } else {
        let mut info_codes: Vec<&str> = info.iter().map(|d| d.code.as_str()).collect();
        info_codes.sort_unstable();
        info_codes.dedup();
        format!(
            "{}: {}; {}: {}",
            plural(problems.len(), "problem"),
            codes.join(", "),
            plural(info.len(), "note"),
            info_codes.join(", ")
        )
    };
    check("mirrors", Status::Warning, summary).hint(format!(
        "`{BIN} skills validate` lists them, each with its fix"
    ))
}

/// Local names the store holds that start with `graph:`, which names an
/// actor in another graph from 0.7.5 on: mailboxes mail was delivered to,
/// channel members, and senders (a relayed sender,
/// `graph:<graph_id>/<actor>`, has a `/` no local name can, so it isn't
/// one). Read-only, as the store check is; mail to and from such a name
/// stays readable, but nothing new can be sent to it.
fn graph_names_check(root: &Path, config_files: Option<&[PathBuf]>) -> Check {
    const NAME: &str = "graph_names";
    // The store check reports a store that can't be found or read.
    let skip = || check(NAME, Status::Skip, "no readable store");
    let Ok(repo) = Repo::open(root, config_files, None) else {
        return skip();
    };
    let Ok(path) = mdkg_coord_sqlite::git::store_path(&repo.top) else {
        return skip();
    };
    let names = match mdkg_coord_sqlite::Store::with_raw_read_only(&path, |conn| {
        Ok(stored_graph_names(conn))
    }) {
        Ok(Some(names)) => names,
        Ok(None) => return check(NAME, Status::Ok, "no store yet"),
        Err(_) => return skip(),
    };
    match names {
        Ok(names) if names.is_empty() => check(
            NAME,
            Status::Ok,
            "no local name starts with `graph:`, which names another graph",
        ),
        Ok(names) => {
            let shown: Vec<String> = names
                .iter()
                .take(GRAPH_NAMES_SHOWN)
                .map(|n| n.escape_default().to_string())
                .collect();
            let more = names.len().saturating_sub(GRAPH_NAMES_SHOWN);
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            check(
                NAME,
                Status::Warning,
                format!(
                    "the store holds {} starting with `graph:`, which names an actor in \
                     another graph: {}{more}",
                    plural(names.len(), "local name"),
                    shown.join(", ")
                ),
            )
            .hint(
                "its mail stays readable and can be acked, but nothing new can be sent to it; \
                 use a name without the `graph:` prefix from now on",
            )
        }
        Err(e) => check(
            NAME,
            Status::Warning,
            format!("can't read {}: {e}", path.display()),
        ),
    }
}

/// How many names the `graph_names` warning lists.
const GRAPH_NAMES_SHOWN: usize = 10;

/// Distinct names of the shape [`graph_names_check`] warns about, sorted;
/// none in a store with no mail tables.
fn stored_graph_names(conn: &rusqlite::Connection) -> Result<Vec<String>, rusqlite::Error> {
    let has_mail = conn
        .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'msg_messages'")?
        .exists([])?;
    if !has_mail {
        return Ok(Vec::new());
    }
    // `graph:` and `role:graph:`, in any case (SQLite's lower() folds
    // ASCII only, as the name checks do).
    let mut stmt = conn.prepare(
        "SELECT name FROM (
             SELECT mailbox AS name FROM msg_deliveries
             UNION SELECT mailbox FROM msg_members
             UNION SELECT sender FROM msg_messages WHERE instr(sender, '/') = 0
         )
         WHERE lower(substr(name, 1, 6)) = 'graph:'
            OR lower(substr(name, 1, 11)) = 'role:graph:'
         ORDER BY name",
    )?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

/// A server command read from a projected config file, as doctor shows
/// it: `<redacted>` when it looks like a credential (an inline token, a
/// URL with a password), by the detector mail and the git hook use, or
/// when it holds whitespace. A command names one program; one with
/// arguments in it may carry a token no detector knows (`--token
/// <opaque>`; review of 40fbd146). Checks compare the real value; only
/// what's shown is redacted.
fn shown_config_value(value: &str) -> &str {
    if value.chars().any(char::is_whitespace) || crate::credentials::looks_secret(value) {
        "<redacted>"
    } else {
        value
    }
}

/// The `mdkg` server command each agent's MCP config starts: (harness,
/// config file, command).
fn mcp_commands(root: &Path) -> Vec<(Harness, &'static str, String)> {
    let json = |rel: &str| -> Option<Value> {
        serde_json::from_str(&std::fs::read_to_string(root.join(rel)).ok()?).ok()
    };
    let mut found = Vec::new();
    if let Some(v) = json(".mcp.json")
        && let Some(c) = v
            .pointer("/mcpServers/mdkg/command")
            .and_then(Value::as_str)
    {
        found.push((Harness::Claude, ".mcp.json", c.to_string()));
    }
    if let Some(v) = json("opencode.json")
        && let Some(c) = v.pointer("/mcp/mdkg/command/0").and_then(Value::as_str)
    {
        found.push((Harness::OpenCode, "opencode.json", c.to_string()));
    }
    if let Ok(text) = std::fs::read_to_string(root.join(".codex/config.toml"))
        && let Ok(doc) = text.parse::<toml_edit::DocumentMut>()
        && let Some(c) = doc
            .get("mcp_servers")
            .and_then(|t| t.get("mdkg"))
            .and_then(|t| t.get("command"))
            .and_then(|c| c.as_str())
    {
        found.push((Harness::Codex, ".codex/config.toml", c.to_string()));
    }
    found
}

/// Whether the agents' instructions match the shipped workflow skill and
/// the enabled AGENTS.md projection. Ref mode reads the skill from the graph tip.
fn agents_check(root: &Path, projections: &Projections, graph: Option<&RefGraph>) -> Check {
    use mdkg_session::projection::{BLOCK_END, BLOCK_START, agents_block};
    let mut problems = Vec::new();
    let mut hints = Vec::new();
    let mut block_ok = false;
    // Before projections were declared, a missing block was a skip; once
    // agents-md is declared, it's a sync install hasn't run.
    let missing = |what: &str| -> Check {
        if projections.declared() {
            check(
                "agents",
                Status::Warning,
                format!("agents-md is enabled, but {what}"),
            )
            .hint(format!("run `{BIN} install` to write it"))
        } else {
            check("agents", Status::Skip, what.to_string())
                .hint(format!("`{BIN} install` writes it"))
        }
    };
    let text = if projections.agents_md() {
        let Ok(text) = std::fs::read_to_string(root.join("AGENTS.md")) else {
            return missing("there's no AGENTS.md");
        };
        let Some(start) = text.find(BLOCK_START) else {
            return missing("AGENTS.md has no mdkg block");
        };
        Some((text, start))
    } else {
        None
    };
    match text
        .as_ref()
        .map(|(t, start)| (t, *start, t[*start..].find(BLOCK_END)))
    {
        None => {}
        Some((text, start, Some(i))) => {
            // As install writes it, whichever line endings the file keeps.
            let block = text[start..start + i + BLOCK_END.len()].replace("\r\n", "\n");
            let mut commands: Vec<String> =
                mcp_commands(root).into_iter().map(|(_, _, c)| c).collect();
            commands.extend([BIN.to_string(), "mdkg".to_string()]);
            if commands
                .iter()
                .any(|c| agents_block(c).trim_end() == block.trim_end())
            {
                block_ok = true;
            } else {
                problems.push("AGENTS.md's mdkg block isn't this build's".to_string());
                hints.push(format!("run `{BIN} install` to rewrite it"));
            }
        }
        Some((_, _, None)) => {
            problems.push("AGENTS.md's mdkg block has no end marker".to_string());
            hints.push(format!("run `{BIN} install` to rewrite it"));
        }
    }
    // The skill by its version: another build's warns; this build's version
    // with other content is the project's own additions.
    let rel = format!("{}/mdkg-workflow/SKILL.md", crate::skills::SKILLS_DIR);
    // Absent and unreadable are told apart, so neither is called this
    // build's.
    let mut absent = false;
    let mut not_file = false;
    let text = match graph {
        Some(found) => {
            let text = tip_text(&found.top, &found.tip, &rel, SKILL_CAP);
            absent = text.is_none() && tip_blob(found, &rel).is_none();
            text
        }
        // The path itself first: a link (even a dangling one) or a folder
        // there is neither absent nor something `skills add` replaces.
        None => match std::fs::symlink_metadata(root.join(&rel)) {
            Err(e) => {
                absent = e.kind() == std::io::ErrorKind::NotFound;
                None
            }
            Ok(m) if !m.is_file() => {
                not_file = true;
                None
            }
            Ok(_) => std::fs::read_to_string(root.join(&rel)).ok(),
        },
    };
    let where_ = if graph.is_some() {
        " on the graph ref"
    } else {
        ""
    };
    if not_file {
        problems.push(format!(
            "the mdkg-workflow skill's {rel} is a link or a folder, not a file"
        ));
        hints.push(format!(
            "move the link or folder at {rel} aside and leave that path empty, then `{BIN} skills add mdkg-workflow` adds this build's"
        ));
    } else if text.is_none() && !absent {
        problems.push(format!(
            "the mdkg-workflow skill{where_} can't be read as text (over {SKILL_CAP} bytes, not UTF-8, or not a file)"
        ));
        hints.push(format!("check {rel}{where_}, or take this build's with `{BIN} skills add mdkg-workflow --replace`"));
    }
    let shipped = skill_version(crate::init::WORKFLOW_SKILL);
    let mut extended = false;
    if let Some(t) = text {
        let t = t.replace("\r\n", "\n");
        let found = skill_version(&t);
        if found != shipped {
            problems.push(format!(
                "the mdkg-workflow skill{} is version {}, not this build's {}",
                if graph.is_some() {
                    " on the graph ref"
                } else {
                    ""
                },
                found.as_deref().unwrap_or("none"),
                shipped.as_deref().unwrap_or("none")
            ));
            hints.push(if graph.is_some() {
                format!(
                    "bring in this build's: `{BIN} skills add mdkg-workflow --replace` publishes it to the graph ref (it replaces the project's own additions, so re-apply them after), then `{BIN} install` mirrors it"
                )
            } else {
                format!(
                    "bring in this build's: `{BIN} skills add mdkg-workflow --replace` (it replaces the project's own additions, so re-apply them after)"
                )
            });
        } else if !workflow_frontmatter_is_valid_yaml(&t) {
            problems.push(format!(
                "the mdkg-workflow skill{} has frontmatter that fails standard YAML parsers",
                if graph.is_some() {
                    " on the graph ref"
                } else {
                    ""
                },
            ));
            hints.push(if graph.is_some() {
                format!(
                    "refresh with this build's valid-YAML skill: `{BIN} skills add mdkg-workflow --replace` publishes it to the graph ref (it replaces the project's own additions, so re-apply them after), then `{BIN} install` mirrors it"
                )
            } else {
                format!(
                    "refresh with this build's valid-YAML skill: `{BIN} skills add mdkg-workflow --replace` (it replaces the project's own additions, so re-apply them after)"
                )
            });
        } else if t != crate::init::WORKFLOW_SKILL {
            extended = true;
        }
    }
    if !problems.is_empty() {
        return check("agents", Status::Warning, problems.join("; ")).hint(hints.join("; "));
    }
    let skill = if absent {
        "there's no mdkg-workflow skill (`skills add mdkg-workflow` adds it)"
    } else if extended {
        "the mdkg-workflow skill is this build's version, with the project's own changes"
    } else {
        "the mdkg-workflow skill is this build's"
    };
    let summary = if block_ok {
        format!("AGENTS.md's mdkg block is this build's; {skill}")
    } else {
        format!("{skill}; the agents-md projection isn't enabled")
    };
    check("agents", Status::Ok, summary)
}

/// Whether each enabled hook projection's file holds its canonical hooks.
/// The most of a skill's SKILL.md doctor reads from the graph tip.
const SKILL_CAP: u64 = 1 << 20;
fn skill_version(text: &str) -> Option<String> {
    let parsed = mdkg_format::frontmatter::parse(text, "SKILL.md").ok()?;
    let version = parsed.frontmatter.get("version")?.as_str()?;
    Some(version.to_string())
}

fn workflow_frontmatter_is_valid_yaml(text: &str) -> bool {
    let (canon, _) = mdkg_session::install::skill_md::canonical(text);
    mdkg_session::install::skill_md::yaml::parse_frontmatter(&canon)
        .is_ok_and(|p| p.unquoted_list_colons.is_empty())
}

/// Whether each enabled MCP projection's config starts a program that's
/// there.
fn mcp_check(root: &Path, projections: &Projections, path: Option<&OsStr>) -> Check {
    let enabled: Vec<Harness> = Harness::ALL
        .into_iter()
        .filter(|h| projections.mcp(*h))
        .collect();
    if enabled.is_empty() {
        return check("mcp", Status::Skip, "no MCP projection is enabled").hint(format!(
            "`{BIN} install --enable mcp:claude,mcp:codex,mcp:opencode` writes them"
        ));
    }
    let commands: Vec<_> = mcp_commands(root)
        .into_iter()
        .filter(|(h, _, _)| enabled.contains(h))
        .collect();
    // Declared projections whose config names no mdkg server: a sync
    // install hasn't run. Before they were declared, only what's there.
    let unsynced: Vec<String> = if projections.declared() {
        enabled
            .iter()
            .filter(|h| !commands.iter().any(|(c, _, _)| c == *h))
            .map(|h| {
                format!(
                    "mcp:{} is enabled, but its config names no mdkg server",
                    h.name()
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    if commands.is_empty() && unsynced.is_empty() {
        return check(
            "mcp",
            Status::Skip,
            "no agent MCP config names an mdkg server",
        )
        .hint(format!(
            "`{BIN} install` writes them for Claude Code, Codex and OpenCode"
        ));
    }
    let mut missing: Vec<String> = commands
        .iter()
        .filter(|(_, _, c)| {
            let p = Path::new(c);
            if p.components().count() > 1 {
                !p.is_file()
            } else {
                on_path(c, path).is_empty()
            }
        })
        .map(|(_, file, c)| {
            format!(
                "{file} runs `{}`, which isn't on PATH",
                shown_config_value(c)
            )
        })
        .collect();
    missing.extend(unsynced);
    if missing.is_empty() {
        let files: Vec<&str> = commands.iter().map(|(_, f, _)| *f).collect();
        check(
            "mcp",
            Status::Ok,
            format!("mdkg server found for {}", files.join(", ")),
        )
    } else {
        check("mcp", Status::Warning, missing.join("; ")).hint(format!(
            "run `{BIN} install` again to point them at `{BIN}`"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_uses_explicit_host_environment() {
        let dir = std::env::temp_dir().join(format!("mdkg-doctor-host-{}", uuid::Uuid::now_v7()));
        let bin = dir.join("bin");
        let home = dir.join("home");
        let xdg = dir.join("xdg");
        for folder in [
            &bin,
            &home.join(".config/mdkg"),
            &xdg.join("mdkg"),
            &dir.join(".mdkg"),
        ] {
            std::fs::create_dir_all(folder).unwrap();
        }
        std::fs::write(bin.join(BIN.as_str()), "").unwrap();
        std::fs::write(bin.join("mdkg-doctor-fixture-server"), "").unwrap();
        std::fs::write(
            dir.join(config::CONFIG_PATH),
            r#"{"projections":["mcp:claude"]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join(".mcp.json"),
            r#"{"mcpServers":{"mdkg":{"command":"mdkg-doctor-fixture-server"}}}"#,
        )
        .unwrap();
        std::fs::write(home.join(".config/mdkg/config.json"), "{}").unwrap();
        std::fs::write(
            xdg.join("mdkg/config.json"),
            r#"{"coordination":{"trusted_callers":false}}"#,
        )
        .unwrap();
        let run = |doctor_environment| {
            let kernel = crate::Kernel::new(crate::Options {
                doctor_environment,
                ..crate::Options::default()
            });
            let call = kernel
                .at(&dir, crate::OpenOptions::default())
                .unwrap()
                .call_as(crate::Caller::this_process(), None)
                .unwrap();
            let op = crate::registry::find("doctor.all").unwrap();
            let report = call.run(
                op.name,
                &crate::Request {
                    op: op.name,
                    body: serde_json::json!({}),
                },
            );
            serde_json::from_value::<super::super::DoctorData>(report.data.unwrap())
                .unwrap()
                .checks
        };
        let supplied = run(DoctorEnvironment {
            path: Some(bin.clone().into_os_string()),
            home: Some(home),
            xdg_config_home: Some(xdg),
        });
        let omitted = run(DoctorEnvironment::default());
        std::fs::remove_dir_all(dir).unwrap();

        fn named<'a>(checks: &'a [Check], name: &str) -> &'a Check {
            checks.iter().find(|row| row.name == name).unwrap()
        }
        assert!(
            named(&supplied, "path")
                .summary
                .contains(&bin.display().to_string())
        );
        assert_eq!(named(&supplied, "mcp").status, Status::Ok);
        let trusted = named(&supplied, "trusted_callers");
        assert_eq!(trusted.status, Status::Warning);
        assert!(
            trusted.summary.contains("must be a list of absolute paths"),
            "{trusted:?}"
        );
        assert_eq!(named(&omitted, "mcp").status, Status::Warning);
        assert_eq!(named(&omitted, "trusted_callers").status, Status::Skip);
    }

    #[test]
    fn graph_recovery_hint_keeps_a_comma_in_an_unquoted_shell_word() {
        let hint = graph_sync_recovery_hint(Path::new("/tmp/with,comma/.worktrees/graph"), "main");
        assert!(
            hint.contains("(`git -C /tmp/with,comma/.worktrees/graph reset --keep main`)"),
            "{hint}"
        );
    }

    #[test]
    fn the_registered_full_report_runs_host_checks_in_order() {
        use crate::doctor::HostCheck;

        let options = crate::Options {
            doctor_checks: &[
                HostCheck {
                    position: CheckPosition::BeforeMcp,
                    run: |_| check("host_first", Status::Ok, "first"),
                },
                HostCheck {
                    position: CheckPosition::BeforeMcp,
                    run: |_| check("host_second", Status::Warning, "second"),
                },
                HostCheck {
                    position: CheckPosition::BeforeTrustedCallers,
                    run: |_| check("host_last", Status::Ok, "last"),
                },
            ],
            ..crate::Options::default()
        };
        let kernel = crate::Kernel::new(options);
        let path = std::env::temp_dir().join(format!("mdkg-no-graph-{}", uuid::Uuid::now_v7()));
        let call = kernel
            .at(&path, crate::OpenOptions::default())
            .unwrap()
            .call_as(crate::Caller::this_process(), None)
            .unwrap();
        let op = crate::registry::find("doctor.all").unwrap();
        let report = call.run(
            op.name,
            &crate::Request {
                op: op.name,
                body: serde_json::json!({}),
            },
        );
        let data: super::super::DoctorData = serde_json::from_value(report.data.unwrap()).unwrap();
        let names = data
            .checks
            .iter()
            .map(|check| check.name.as_str())
            .collect::<Vec<_>>();
        assert!(
            names.ends_with(&[
                "graph_names",
                "host_first",
                "host_second",
                "mcp",
                "agents",
                "context",
                "host_last",
                "trusted_callers",
            ]),
            "{names:?}"
        );
        assert!(
            report
                .diagnostics
                .iter()
                .any(|d| d.message == "host_second: second")
        );

        let store = crate::registry::find("doctor.store").unwrap();
        let report = call.run(
            store.name,
            &crate::Request {
                op: store.name,
                body: serde_json::json!({}),
            },
        );
        let data: super::super::DoctorData = serde_json::from_value(report.data.unwrap()).unwrap();
        assert_eq!(data.checks.len(), 1);
        assert_eq!(data.checks[0].name, "store");
    }

    /// `doctor` names each trusted_callers entry `--as-caller-pid` ignores,
    /// as a warning; none listed is skipped, and an unreadable setting is
    /// a warning too.
    #[test]
    fn trusted_callers_warns_for_each_ignored_entry() {
        use mdkg_session::caller::Trusted;
        let none = trusted_callers_judge(Ok(Trusted::default()));
        assert_eq!(none.status, Status::Skip);
        let kept = trusted_callers_judge(Ok(Trusted {
            folders: vec!["/opt/svc".into()],
            ..Trusted::default()
        }));
        assert_eq!(
            (kept.status, kept.summary.as_str()),
            (Status::Ok, "0 programs and 1 folder listed")
        );
        let ignored = trusted_callers_judge(Ok(Trusted {
            ignored: vec![
                (
                    "/opt/link/".into(),
                    "it is a link to a folder; list the folder itself".into(),
                ),
                (
                    "/opt/open".into(),
                    "the folder can be written by group or others".into(),
                ),
            ],
            ..Trusted::default()
        }));
        assert_eq!(ignored.status, Status::Warning);
        assert!(
            ignored
                .summary
                .contains("/opt/link/ is ignored: it is a link"),
            "{}",
            ignored.summary
        );
        assert!(
            ignored.summary.contains("/opt/open is ignored"),
            "{}",
            ignored.summary
        );
        assert!(ignored.hint.is_some());
        // A credential pasted in as an entry is never shown.
        let token = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz0123456789");
        let secret = trusted_callers_judge(Ok(Trusted {
            ignored: vec![(
                format!("/opt/{token}").into(),
                "it can't be read: not found".into(),
            )],
            ..Trusted::default()
        }));
        assert_eq!(secret.status, Status::Warning);
        assert!(!secret.summary.contains(token), "{}", secret.summary);
        assert!(
            secret.summary.contains("<redacted> is ignored"),
            "{}",
            secret.summary
        );
        // A setting that can't be read, as when the user config sits in a
        // Git worktree, warns rather than failing doctor.
        let bad = trusted_callers_judge(Err("not a list".into()));
        assert_eq!(bad.status, Status::Warning);
    }

    #[test]
    fn git_versions_parse() {
        assert_eq!(
            git_version("git version 2.47.1 (Apple Git-154)"),
            Some((2, 47, 1))
        );
        assert_eq!(
            git_version("git version 2.40.0.windows.1"),
            Some((2, 40, 0))
        );
        assert_eq!(git_version("hello"), None);
        assert_eq!(git_version("git version 2.45.GIT"), Some((2, 45, 0)));
    }

    #[test]
    fn git_floor_requires_attribute_isolation() {
        let program = Path::new("/fixture/bin/git");
        for line in [
            "git version 2.39.5 (Apple Git-154)",
            "git version 2.40.9",
            "unknown",
        ] {
            let check = git_version_check(program, line);
            assert_eq!(check.status, Status::Error, "{line}");
            assert!(check.summary.contains(line), "{}", check.summary);
            assert!(check.summary.contains("2.41.0"), "{}", check.summary);
            assert!(check.hint.unwrap().contains("brew install git"));
        }
        for line in [
            "git version 2.41.0",
            "git version 2.41.0.windows.1",
            "git version 2.41.GIT",
            "git version 3.0.0",
        ] {
            assert_eq!(
                git_version_check(program, line).status,
                Status::Ok,
                "{line}"
            );
        }
    }

    #[test]
    fn npm_launchers_run_their_binaries() {
        let dir = std::env::temp_dir().join(format!("mdkg-doctor-npm-{}", uuid::Uuid::now_v7()));
        let pkg = dir.join("lib/node_modules/mdkg");
        let real = pkg.join("node_modules/.bin_real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let launcher = pkg.join("run-mdkg.js");
        // cargo-dist 0.32.0's launcher, as its npm package ships it.
        std::fs::write(
            &launcher,
            "#!/usr/bin/env node\n\nconst { run } = require(\"./binary\");\nrun(\"mdkg\");\n",
        )
        .unwrap();
        std::fs::write(
            pkg.join("install.js"),
            "#!/usr/bin/env node\n\nconst { install } = require(\"./binary\");\ninstall(false);\n",
        )
        .unwrap();
        std::fs::write(pkg.join("run-other.js"), "#!/usr/bin/env node\n").unwrap();
        std::fs::write(real.join("mdkg"), "").unwrap();
        std::fs::write(dir.join("other/mdkg"), "").unwrap();
        let link = |name: &str, target: &Path| {
            let l = dir.join("bin").join(name);
            std::os::unix::fs::symlink(target, &l).unwrap();
            l
        };
        let bin = link("mdkg", &launcher);
        let exe = real.join("mdkg");

        assert!(runs_program(&bin, &exe));
        assert!(runs_program(&exe, &exe));
        assert!(!runs_program(&bin, &dir.join("other/mdkg")));
        assert!(!is_typescript_mdkg(&bin));
        // The package's other scripts start something else.
        assert!(!runs_program(
            &link("install", &pkg.join("install.js")),
            &exe
        ));
        assert!(!runs_program(
            &link("noop", &pkg.join("run-other.js")),
            &exe
        ));
        // The right name with the wrong body: a no-op, or one line missing.
        let genuine = std::fs::read_to_string(&launcher).unwrap();
        for body in [
            "#!/usr/bin/env node\n",
            "#!/usr/bin/env node\n\nrun(\"mdkg\");\n",
            "#!/usr/bin/env node\n\nconst { run } = require(\"./binary\");\n",
        ] {
            std::fs::write(&launcher, body).unwrap();
            assert!(!runs_program(&bin, &exe), "{body:?}");
        }
        std::fs::write(&launcher, genuine).unwrap();
        assert!(runs_program(&bin, &exe));
        // A launcher for another of the package's binaries.
        std::fs::write(real.join("mdkg-other"), "").unwrap();
        assert!(!runs_program(&bin, &real.join("mdkg-other")));

        // 0.6.0's script, with no binaries beside it.
        std::fs::remove_dir_all(pkg.join("node_modules")).unwrap();
        assert!(!runs_program(&bin, &exe));
        assert!(is_typescript_mdkg(&bin));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
