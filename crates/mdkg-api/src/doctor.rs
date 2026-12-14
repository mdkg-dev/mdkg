//! Setup diagnostics for the full doctor report and its standalone store check.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::ErrorKind;
use mdkg_session::projection::Projections;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) mod full;
mod mcp;
pub mod migration;
mod ref_graph;
pub mod remote;

pub use full::{checkout_topology, find_root, inspect_graph_checkout, require_git};
pub use ref_graph::tip_text;

/// Environment captured by the host for its local setup diagnostics.
/// An omitted value does not fall back to the embedding process's environment.
#[derive(Debug, Clone, Default)]
pub struct DoctorEnvironment {
    /// Executable search path.
    pub path: Option<OsString>,
    /// Home directory for resolving the user configuration.
    pub home: Option<PathBuf>,
    /// User configuration directory, when explicitly configured.
    pub xdg_config_home: Option<PathBuf>,
}

/// The local inputs a host check can inspect alongside the kernel checks.
#[derive(Debug)]
pub struct CheckContext<'a> {
    pub root: &'a Path,
    pub projection_root: &'a Path,
    pub projections: &'a Projections,
    pub graph_tip: Option<&'a str>,
    pub professional: bool,
}

impl CheckContext<'_> {
    /// Match the install planner even when tracking cannot be determined.
    pub fn preservation_note(&self, file: &str) -> Option<String> {
        use crate::skills::mirrors::{professional_keeps, tracked};

        let root = self.projection_root;
        let path = root.join(file);
        if !self.professional || professional_keeps(root, &path) {
            return None;
        }
        Some(match tracked(root, &path) {
            Ok(true) => format!("Professional install preserves tracked {file}"),
            Err(_) => format!(
                "Professional install preserves {file} because it cannot verify Git tracking"
            ),
            Ok(false) => format!(
                "Professional install preserves {file} because it is linked, a nonempty folder, or cannot be safely managed"
            ),
        })
    }
}

/// The point in the full report at which to run a host check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckPosition {
    BeforeMcp,
    BeforeTrustedCallers,
}

/// A local diagnostic supplied by the host.
#[derive(Debug, Clone, Copy)]
pub struct HostCheck {
    pub position: CheckPosition,
    pub run: fn(&CheckContext<'_>) -> Check,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Warning,
    Error,
    /// Not checked: what it needs isn't there (no graph, no git).
    Skip,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Check {
    /// The setup component, including `binary`, `path`, `git`, `config`,
    /// `graph`, `store`, `graph_names`, `mirrors`, `mcp`, `agents`, `context`, `env`, `hooks` or
    /// `builds`;
    /// in ref mode `code_base` and the `graph.*` checks, in checkout mode
    /// `main` and a `graph.ref` warning.
    pub name: String,
    pub status: Status,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The `store` check only: the coordinator store's schema version, as
    /// its summary's `schema <n>` names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store_schema: Option<u64>,
    /// The `store` check only: the store's mail schema version (`+msg<n>`),
    /// 0 for a store with no mail tables.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mail_schema: Option<u64>,
    /// The `store` check only: whether this build would upgrade the store
    /// when it next opens it (copying it first).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upgrade_needed: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DoctorData {
    /// The folder checked: the graph found at or above where doctor ran,
    /// or that folder when there's none. With `--only store` it's always
    /// the folder doctor ran in (or `--root`), whose git repository's
    /// store is read.
    pub root: String,
    pub checks: Vec<Check>,
    pub errors: usize,
    pub warnings: usize,
}

pub fn check(name: &str, status: Status, summary: impl Into<String>) -> Check {
    Check {
        name: name.into(),
        status,
        summary: summary.into(),
        hint: None,
        store_schema: None,
        mail_schema: None,
        upgrade_needed: None,
    }
}

impl Check {
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// The `work.committed` values for storing work definitions in git or locally.
const WORK_COMMITTED: &[&str] = &["definitions", "none"];

/// Whether a string is a lowercase hyphenated RFC 9562 UUID: init mints a
/// v7, and a migrated identity-v2 graph keeps its own, of any version.
pub fn is_graph_id(s: &str) -> bool {
    mdkg_format::Uuid::parse(s).is_ok()
}

/// The config check of a loaded config and its raw value: the checkout's
/// in checkout mode, the graph tip's in ref mode. `committed`, when
/// known, is the authority the mail settings are read from, and
/// `unmigrated` the hint for a graph with no `graph_id`.
pub fn judge_config(
    loaded: Result<mdkg_graph::Config, mdkg_graph::GraphError>,
    raw: Value,
    committed: Option<Result<Value, mdkg_graph::GraphError>>,
    unmigrated: Option<String>,
) -> (Check, Option<mdkg_graph::Config>) {
    let cfg = match loaded {
        Ok(c) => c,
        Err(e) => {
            let mut c = check("config", Status::Error, e.diagnostic.message.clone());
            if let Some(h) = &e.diagnostic.hint {
                c = c.hint(h.clone());
            }
            return (c, None);
        }
    };
    let mut problems = Vec::new();
    let mut warn = Vec::new();
    let mut hints = Vec::new();
    match raw.get("graph_id") {
        None => {
            warn.push("no graph_id: a 0.6.0-era graph".to_string());
            // What `migrate` itself says for this branch (e2e 0.7.1 B14).
            hints.push(unmigrated.unwrap_or_else(|| {
                format!("`{BIN} migrate` moves a 0.6.0 graph to 0.7 (dry run first)")
            }));
        }
        Some(Value::String(s)) if is_graph_id(s) => {}
        Some(_) => problems.push("graph_id isn't a lowercase UUID".to_string()),
    }
    match &committed {
        Some(Ok(config)) => problems.extend(
            crate::mail::mail_settings_errors(config)
                .into_iter()
                .chain(crate::entries::gate::blocking_severity(config).err())
                .chain(crate::context::session(config).err())
                .map(|e| format!("committed: {}", e.diagnostic.message)),
        ),
        Some(Err(e)) => problems.push(format!(
            "the committed config can't be read: {}",
            e.diagnostic.message
        )),
        None => {}
    }
    let committed = raw.pointer("/work/committed");
    match committed {
        None => {}
        Some(Value::String(s)) if WORK_COMMITTED.contains(&s.as_str()) => {}
        Some(_) => problems.push("work.committed must be `definitions` or `none`".to_string()),
    }
    // The launcher's own reading, so a config doctor passes is one it runs.
    match mdkg_session::orchestration::Names::from_config(&raw) {
        Err(e) => problems.push(e.message),
        Ok(names) if mdkg_session::orchestration::leaves_project(names.worktree_pattern()) => warn.push(
            "orchestration.worktree leads more than one folder above the main checkout, where the launcher makes no worktree"
                .to_string(),
        ),
        Ok(_) => {}
    }
    match Projections::from_config(&raw) {
        Err(e) => problems.push(e.message),
        // The old targets, where they still say what the list does, are
        // what migrate folded into it.
        Ok(p)
            if p.declared()
                && raw
                    .pointer("/customization/skill_mirrors/targets")
                    .is_some()
                && {
                    let mut targets = mdkg_session::projection::legacy_targets(&raw);
                    targets.sort_unstable();
                    targets.dedup();
                    targets != p.mirrors()
                } =>
        {
            warn.push(
                "customization.skill_mirrors.targets is ignored: the projections list names the skill mirrors, and they differ"
                    .to_string(),
            );
            hints.push("remove customization.skill_mirrors.targets from the config".to_string());
        }
        Ok(_) => {}
    }
    let profile = match committed.and_then(Value::as_str) {
        Some("none") => "C",
        _ => "B",
    };
    if !problems.is_empty() {
        return (
            check("config", Status::Error, problems.join("; ")),
            Some(cfg),
        );
    }
    if !warn.is_empty() {
        let mut c = check("config", Status::Warning, warn.join("; "));
        if !hints.is_empty() {
            c = c.hint(hints.join("; "));
        }
        return (c, Some(cfg));
    }
    let graph = raw.get("graph_id").and_then(Value::as_str).unwrap_or("");
    (
        check(
            "config",
            Status::Ok,
            format!(
                "graph {graph}, profile {profile}, config schema {}",
                cfg.schema_version
            ),
        ),
        Some(cfg),
    )
}

/// `2+msg3` as (2, Some(3)).
fn parse_label(label: &str) -> Option<(u64, Option<u64>)> {
    let (schema, mail) = match label.split_once("+msg") {
        Some((s, m)) => (s, Some(m.parse().ok()?)),
        None => (label, None),
    };
    Some((schema.parse().ok()?, mail))
}

/// Where the store of the repository at or above `root` lives, from the
/// filesystem alone: the `.git` folder, or a `.git` file's `gitdir:` and
/// that folder's `commondir`. No git process runs and no repository is
/// opened, so a caller can check a repository it doesn't trust yet.
/// `None` when no `.git` exists at `root` or above. A layout that could be
/// read more than one way is refused: a damaged `.git` file or folder, a
/// bare repository, a linked worktree its common folder doesn't list as
/// its own, and, inside a repository, `overrides` (the GIT_DIR or
/// GIT_COMMON_DIR the caller has), which git would follow but this
/// reading doesn't.
pub(crate) fn store_location(root: &Path, overrides: &[&str]) -> Result<Option<PathBuf>, String> {
    let Some(repo) = mdkg_format::settings::git::discover(root)? else {
        return Ok(None);
    };
    if !overrides.is_empty() {
        let verb = if overrides.len() == 1 { "is" } else { "are" };
        return Err(format!(
            "{} {verb} set: git would read the repository it names, not necessarily this folder's",
            overrides.join(" and ")
        ));
    }
    if repo.gitdir != repo.common {
        linked_worktree(&repo)?;
    }
    Ok(Some(mdkg_coord_sqlite::git::store_in(&repo.common)))
}

/// A linked worktree's git folder is `<common>/worktrees/<name>`, and its
/// `gitdir` file names this worktree's `.git` back: git's own two-way
/// record. Anything else is a commondir that leads to some other
/// repository, whose store this one's isn't.
fn linked_worktree(repo: &mdkg_format::settings::git::Repository) -> Result<(), String> {
    if repo.gitdir.parent() != Some(&repo.common.join("worktrees")) {
        return Err(format!(
            "{} isn't one of {}'s worktrees: its commondir leads to another repository",
            repo.gitdir.display(),
            repo.common.display()
        ));
    }
    let record = repo.gitdir.join("gitdir");
    let text = mdkg_format::settings::git::read_small(&record)?;
    let named = text.strip_suffix('\n').unwrap_or(&text);
    let named = named.strip_suffix('\r').unwrap_or(named);
    let dot_git = repo.top.join(".git");
    let same = match (
        std::fs::canonicalize(repo.gitdir.join(named)),
        std::fs::canonicalize(&dot_git),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if !same {
        return Err(format!(
            "{} names {named}, not {}: it's another worktree's git folder",
            record.display(),
            dot_git.display()
        ));
    }
    Ok(())
}

/// Why work can't settle on the main branch yet, and the commands that
/// fix it, in order.
#[derive(Debug)]
pub struct MainProblem {
    pub problem: String,
    pub hint: String,
    pub fix: Vec<String>,
}

/// What stops work settling on the main branch (`$MDKG_MAIN_REF`, then
/// `mdkg.mainRef`, then `main`, as the coordinator reads it): no commit
/// yet, a different branch checked out, or an override naming a branch
/// that isn't there. `None` when it resolves, or outside a git
/// repository. `new`, `claim` and `done` all need it.
pub fn main_branch_problem(dir: &Path, env: &crate::config::CallerEnv) -> Option<MainProblem> {
    if !in_git_repo(dir) {
        return None;
    }
    // The caller's `MDKG_MAIN_REF`, not this process's.
    let main = mdkg_coord_sqlite::git::main_ref_named(dir, env.main_ref.clone());
    if mdkg_coord_sqlite::git::has_ref(dir, &main) {
        return None;
    }
    let first_commit = "git add -A && git commit -m \"Start the graph\"".to_string();
    let unborn = mdkg_git::rev_verify(dir, "HEAD^{commit}")
        .ok()
        .flatten()
        .is_none();
    let steps = |fix: Vec<String>| {
        let quoted: Vec<String> = fix.iter().map(|c| format!("`{c}`")).collect();
        format!("run {}", quoted.join(", then "))
    };
    // The short name git prints, ambiguity rules and all: only when main
    // is missing.
    let head = git_out(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    // The user's own git honors an inherited location, which mdkg's
    // hardened git ignores: clear it first, or the repair runs elsewhere.
    let inherited = &env.git_location_vars;
    let with_env = |mut fix: Vec<String>| {
        if !inherited.is_empty() && !fix.is_empty() {
            fix.insert(0, format!("unset {}", inherited.join(" ")));
        }
        fix
    };
    let overridden = env.main_ref.as_ref().is_some_and(|v| !v.trim().is_empty());
    if overridden && !(unborn && head.as_deref() == Some(main.as_str())) {
        return Some(MainProblem {
            problem: format!("$MDKG_MAIN_REF names `{main}`, which doesn't exist"),
            hint: "set MDKG_MAIN_REF to your main branch, or unset it to use \
                   `git config mdkg.mainRef`"
                .into(),
            fix: Vec::new(),
        });
    }
    let fix = match head {
        // Checked out, but no commit yet.
        Some(branch) if branch == main => vec![first_commit],
        // Another branch checked out (`master`): name it as main.
        Some(branch) => {
            let name = format!(
                "git config mdkg.mainRef {}",
                mdkg_format::shell::plain_word(&branch)
            );
            if unborn {
                vec![name, first_commit]
            } else {
                vec![name]
            }
        }
        None => {
            return Some(MainProblem {
                problem: format!("work settles on `{main}`, which doesn't exist"),
                hint: format!(
                    "create `{main}`, or name your main branch: `git config mdkg.mainRef <branch>`"
                ),
                fix: Vec::new(),
            });
        }
    };
    let problem = if unborn {
        format!("the repository has no commit yet, so there's no `{main}` for work to settle on")
    } else {
        format!("work settles on `{main}`, which doesn't exist")
    };
    let fix = with_env(fix);
    Some(MainProblem {
        problem,
        hint: steps(fix.clone()),
        fix,
    })
}

/// Whether `dir` is in a git worktree mdkg reads, as `git rev-parse
/// --git-dir` run there answers: the checked worktree its git commands run
/// in, found in process, whose `HEAD` git would accept ([`plain_head`]).
/// Any other `HEAD` is git's to judge.
pub(crate) fn in_git_repo(dir: &Path) -> bool {
    let Ok(checkout) = mdkg_git::checked_worktree(dir) else {
        return false;
    };
    plain_head(&checkout.git_dir.join("HEAD"))
        || git_out(dir, &["rev-parse", "--git-dir"]).is_some()
}

/// Whether `head` is a `HEAD` git's repository check accepts
/// (`validate_headref`): a symbolic link into `refs/`, or a file of at
/// most 255 bytes read that is `ref:`, optional spaces, then `refs/...`,
/// or that starts with a full object id (40 or 64 hex digits).
fn plain_head(head: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(head) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return std::fs::read_link(head)
            .is_ok_and(|to| to.as_os_str().as_encoded_bytes().starts_with(b"refs/"));
    }
    if !meta.is_file() {
        return false;
    }
    let Ok(bytes) = mdkg_git::read_capped(head, 255) else {
        return false;
    };
    if let Some(rest) = bytes.strip_prefix(b"ref:") {
        let at = rest
            .iter()
            // git's own isspace: space, tab, LF and CR only.
            .position(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
            .unwrap_or(rest.len());
        if rest[at..].starts_with(b"refs/") {
            return true;
        }
    }
    let hex = bytes.iter().take_while(|b| b.is_ascii_hexdigit()).count();
    hex >= 40
}

/// git's output in `dir`, when it succeeds: the coordinator's own
/// hardened git, so an inherited GIT_DIR doesn't point it elsewhere.
/// Doctor's reads that no in-process primitive answers: the short branch
/// name (`symbolic-ref --short`), the worktree list, a reflog's date, the
/// view's status, a working-tree file's hash, the design diff and the
/// common config's values; and the cases the in-process reads leave to
/// git (an unusual `HEAD`, a tip entry `ls-tree`'s read doesn't answer).
pub fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = mdkg_coord_sqlite::git::command(dir)
        .args(args)
        .run(None)
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The coordinator store, read-only: whether this build reads it as it
/// is, would upgrade it (copying it first), or refuses it. It finds the
/// store with no git process ([`store_location`]), refusing a layout the
/// caller's git variables (`env`) would read differently.
pub fn store_check(root: &Path, env: &crate::config::CallerEnv) -> Check {
    // A folder that isn't there (a removed checkout, an unmounted volume) is
    // a failed read, never "not in a git repository".
    match std::fs::metadata(root) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return check(
                "store",
                Status::Error,
                format!("can't open {}: not a folder", root.display()),
            );
        }
        Err(e) => {
            return check(
                "store",
                Status::Error,
                format!("can't open {}: {e}", root.display()),
            );
        }
    }
    let path = match store_location(root, &env.git_overrides()) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return check(
                "store",
                Status::Skip,
                "not in a git repository: no coordinator",
            );
        }
        // A `.git` that can't be read as a checkout's is a failed read,
        // never "no repository".
        Err(e) => {
            return check("store", Status::Error, format!("can't find the store: {e}")).hint(
                "doctor reads the .git entry here or above without running git: repair it, \
                 or unset GIT_DIR and GIT_COMMON_DIR",
            );
        }
    };
    let versions = mdkg_coord_sqlite::Store::with_raw_read_only(&path, |conn| {
        let read = |key: &str| -> Result<Option<String>, rusqlite::Error> {
            use rusqlite::OptionalExtension;
            let has_meta = conn
                .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'")?
                .exists([])?;
            if !has_meta {
                return Ok(None);
            }
            conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .optional()
        };
        Ok((read("schema")?, read("msg_schema")?))
    });
    let (schema, mail) = match versions {
        Ok(None) => {
            return check(
                "store",
                Status::Ok,
                "no store yet: the first claim, `new` or message creates it",
            );
        }
        Ok(Some((s, m))) => (s, m),
        Err(e) => {
            return check(
                "store",
                Status::Error,
                format!("can't read {}: {e}", path.display()),
            )
            .hint(
                "stop other mdkg processes and run doctor again; `store snapshots` lists its copies",
            );
        }
    };
    let Some(schema) = schema else {
        return check(
            "store",
            Status::Error,
            format!("{} has no schema version", path.display()),
        );
    };
    let label = match &mail {
        Some(m) => format!("{schema}+msg{m}"),
        None => schema.clone(),
    };
    let build = mdkg_coord_sqlite::build_label();
    let copies = mdkg_coord_sqlite::backups(&path)
        .map(|b| b.len())
        .unwrap_or(0);
    let at = format!(
        "{} (schema {label}, {copies} pre-upgrade copies)",
        path.display()
    );
    let (Some((have, have_mail)), Some((want, want_mail))) =
        (parse_label(&label), parse_label(&build))
    else {
        return check(
            "store",
            Status::Error,
            format!("{at}: can't read its version"),
        );
    };
    let have_mail = have_mail.unwrap_or(0);
    let want_mail = want_mail.unwrap_or(0);
    let upgrade = have <= want && have_mail <= want_mail && (have < want || have_mail < want_mail);
    // A newer store is reported, not failed: its versions are the answer a
    // client asked for. Commands that use it still refuse it
    // (coord.store_failed).
    let c = if have > want || have_mail > want_mail {
        check(
            "store",
            Status::Warning,
            format!("{at}: newer than this build ({build})"),
        )
        .hint("a newer build upgraded this store, so this one refuses it: install that build")
    } else if upgrade {
        check("store", Status::Warning, format!("{at}: older than this build ({build})")).hint(format!(
            "the next command that opens the store for writing with upgrades allowed copies and upgrades it; `{BIN} store restore` puts a copy back"
        ))
    } else {
        check("store", Status::Ok, at)
    };
    // Structured, so no reader parses the summary.
    Check {
        store_schema: Some(have),
        mail_schema: Some(have_mail),
        upgrade_needed: Some(upgrade),
        ..c
    }
}

/// Whether the parsed config lacks an explicit projection list.
pub fn legacy_projections(config: &serde_json::Value) -> bool {
    mdkg_session::projection::Projections::from_config(config).is_ok_and(|p| !p.declared())
}

/// The warning `install` and `doctor` give a config with no `projections`
/// key. It changes nothing: the default is still written in 0.7.5 and 0.7.6.
pub fn legacy_projections_warning() -> Diagnostic {
    Diagnostic::warning(
        Code::InstallLegacyProjections,
        format!(
            "{} has no `{}` key, so install uses the legacy default list ({}); \
             in a future release a config without the key lists none of them",
            mdkg_graph::config::CONFIG_PATH,
            mdkg_session::projection::KEY,
            mdkg_session::projection::LEGACY.join(", "),
        ),
    )
    .with_hint(format!(
        "to keep them, set the key to today's list with the committed-config writer, then \
         run install: {}. In checkout mode, run it where the committed config is read \
         (config set names that checkout); other checkouts see it once the graph's commit \
         settles on main. If the checkout where the config is read already lists \
         projections, leave it: it reaches this checkout when it settles",
        legacy_projections_command(),
    ))
}

/// The command the hint names: `config set` publishes on the graph ref in ref
/// mode and commits where the committed config is read in checkout mode,
/// writes no projection file (so a setup's AGENTS.md is left alone), and
/// leaves no dirty config to freeze a later graph write.
fn legacy_projections_command() -> String {
    format!(
        "`{BIN} config set {} '{}'`",
        mdkg_session::projection::KEY,
        serde_json::json!(mdkg_session::projection::LEGACY),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graph_id_shape() {
        assert!(is_graph_id("0192f3a4-7b2c-7def-8a9b-1c2d3e4f5a6b"));
        assert!(is_graph_id("6f1c2b3a-4d5e-4f60-8a9b-9c0d1e2f3a4b"));
        assert!(!is_graph_id("0192F3A4-7b2c-7def-8a9b-1c2d3e4f5a6b"));
        assert!(!is_graph_id("0192f3a4-7b2c-7def-ca9b-1c2d3e4f5a6b"));
        assert!(!is_graph_id("0192f3a47b2c7def8a9b1c2d3e4f5a6b"));
        assert!(!is_graph_id("0192f3a4"));
    }

    /// A git folder at `git`, as git leaves one, written by hand: no git
    /// runs in these tests.
    fn git_folder(git: &Path) {
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    }

    /// The store is found from the `.git` entry alone, and every layout
    /// that could be read more than one way is refused with its reason.
    #[test]
    fn the_store_is_found_without_git_and_ambiguous_layouts_are_refused() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-store-{}", uuid::Uuid::now_v7()));
        let refused = |root: &Path, overrides: &[&str], why: &str| {
            let e = store_location(root, overrides).expect_err(why);
            assert!(e.contains(why), "{root:?}: {e}");
        };
        let found = |root: &Path| store_location(root, &[]).unwrap();

        // No `.git` here or above: no repository, at any depth.
        let plain = dir.join("plain/sub");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(found(&plain), None);
        // With GIT_DIR set too: it names no repository here.
        assert_eq!(store_location(&plain, &["GIT_DIR"]).unwrap(), None);

        // A main checkout, from its top and from a folder inside it.
        let main = dir.join("main");
        git_folder(&main.join(".git"));
        std::fs::create_dir_all(main.join("src")).unwrap();
        let store = main.join(".git/mdkg/coord.sqlite");
        assert_eq!(found(&main), Some(store.clone()));
        assert_eq!(found(&main.join("src")), Some(store.clone()));

        // A linked worktree: its gitdir is one of the main checkout's
        // worktrees, names it back, and its commondir leads to the main
        // checkout's git folder, whose store it shares.
        let worktree = |name: &str, back: &str| {
            let admin = main.join(".git/worktrees").join(name);
            git_folder(&admin);
            std::fs::write(admin.join("commondir"), "../..\n").unwrap();
            std::fs::write(admin.join("gitdir"), format!("{back}\n")).unwrap();
            admin
        };
        let linked = dir.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        let admin = worktree("w", &linked.join(".git").display().to_string());
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        assert_eq!(found(&linked), Some(store.clone()));
        // A relative gitdir is read from the .git file's folder, as git
        // reads it (a submodule's, say), and so is a relative back-pointer.
        let relative = dir.join("relative");
        std::fs::create_dir_all(&relative).unwrap();
        worktree("r", "../../../../relative/.git");
        std::fs::write(relative.join(".git"), "gitdir: ../main/.git/worktrees/r\n").unwrap();
        assert_eq!(found(&relative), Some(store.clone()));

        // A worktree whose git folder names another worktree back: refused.
        let borrowed = dir.join("borrowed");
        std::fs::create_dir_all(&borrowed).unwrap();
        std::fs::write(
            borrowed.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        refused(&borrowed, &[], "another worktree's git folder");
        // A git folder with no back-pointer: refused.
        let unnamed = dir.join("unnamed");
        std::fs::create_dir_all(&unnamed).unwrap();
        let bare_admin = worktree("u", "x");
        std::fs::remove_file(bare_admin.join("gitdir")).unwrap();
        std::fs::write(
            unnamed.join(".git"),
            format!("gitdir: {}\n", bare_admin.display()),
        )
        .unwrap();
        refused(&unnamed, &[], "worktrees/u/gitdir");
        // A FIFO where the back-pointer belongs: refused without blocking.
        #[cfg(unix)]
        {
            let piped = dir.join("piped");
            std::fs::create_dir_all(&piped).unwrap();
            let fifo_admin = worktree("p", "x");
            std::fs::remove_file(fifo_admin.join("gitdir")).unwrap();
            let made = std::process::Command::new("mkfifo")
                .arg(fifo_admin.join("gitdir"))
                .status()
                .expect("mkfifo");
            assert!(made.success());
            std::fs::write(
                piped.join(".git"),
                format!("gitdir: {}\n", fifo_admin.display()),
            )
            .unwrap();
            refused(&piped, &[], "isn't a regular file");
        }
        // A commondir leading to another, valid repository that doesn't
        // list this git folder among its worktrees: refused, not read as
        // that repository's store.
        let other = dir.join("other");
        git_folder(&other.join(".git"));
        let stray = dir.join("stray-admin");
        git_folder(&stray);
        std::fs::write(stray.join("commondir"), "../other/.git\n").unwrap();
        let foreign = dir.join("foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(
            stray.join("gitdir"),
            format!("{}\n", foreign.join(".git").display()),
        )
        .unwrap();
        std::fs::write(
            foreign.join(".git"),
            format!("gitdir: {}\n", stray.display()),
        )
        .unwrap();
        refused(&foreign, &[], "isn't one of");

        // GIT_DIR or GIT_COMMON_DIR inside a repository: refused, named.
        refused(&main, &["GIT_DIR"], "GIT_DIR is set");
        refused(&linked, &["GIT_COMMON_DIR"], "GIT_COMMON_DIR is set");
        refused(
            &main,
            &["GIT_DIR", "GIT_COMMON_DIR"],
            "GIT_DIR and GIT_COMMON_DIR are set",
        );

        // A .git file with no `gitdir:` line.
        let no_line = dir.join("no-line");
        std::fs::create_dir_all(&no_line).unwrap();
        std::fs::write(no_line.join(".git"), "worktree here\n").unwrap();
        refused(&no_line, &[], "isn't a gitdir file");
        // A gitdir that isn't there.
        let missing = dir.join("missing");
        std::fs::create_dir_all(&missing).unwrap();
        std::fs::write(missing.join(".git"), "gitdir: ../gone\n").unwrap();
        refused(&missing, &[], "gone");
        // A commondir leading out of any repository.
        let outside = dir.join("outside");
        let admin = dir.join("admin");
        git_folder(&admin);
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::fs::write(admin.join("commondir"), "../elsewhere\n").unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(
            outside.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();
        refused(&outside, &[], "elsewhere");
        // A git folder whose HEAD is damaged.
        let damaged = dir.join("damaged");
        git_folder(&damaged.join(".git"));
        std::fs::write(damaged.join(".git/HEAD"), "garbage\n").unwrap();
        refused(&damaged, &[], "invalid HEAD");
        // A bare repository: a git folder with no checkout.
        let bare = dir.join("bare.git");
        git_folder(&bare);
        refused(&bare, &[], "needs a checkout");
        // None of it wrote a store or anything else.
        assert!(!store.exists() && !main.join(".git/mdkg").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The store check follows the git variables its caller passes, never
    /// this process's own: an in-process host decides them.
    #[test]
    fn the_store_check_reads_the_callers_git_variables() {
        use crate::config::CallerEnv;
        let main = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-env-{}", uuid::Uuid::now_v7()));
        git_folder(&main.join(".git"));

        let plain = store_check(&main, &CallerEnv::default());
        assert!(!plain.summary.contains("is set"), "{plain:?}");

        let caller = CallerEnv {
            git_dir: Some(main.join("elsewhere/.git")),
            ..CallerEnv::default()
        };
        assert_eq!(caller.git_overrides(), vec!["GIT_DIR"]);
        let refused = store_check(&main, &caller);
        assert_eq!(refused.status, Status::Error, "{refused:?}");
        assert!(refused.summary.contains("GIT_DIR is set"), "{refused:?}");

        let both = CallerEnv {
            git_common_dir: Some(main.join("elsewhere/.git")),
            ..caller
        };
        assert_eq!(both.git_overrides(), vec!["GIT_DIR", "GIT_COMMON_DIR"]);
        std::fs::remove_dir_all(&main).unwrap();
    }

    /// A folder is a repository as `git rev-parse --git-dir` says: a plain or
    /// detached `HEAD` is read in process, and a malformed one is git's to
    /// judge, which refuses it.
    #[test]
    fn a_repository_needs_a_head_git_accepts() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-head-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        crate::test_git::init(&dir, "main");
        git(&[
            "-c",
            "user.name=Doctor Test",
            "-c",
            "user.email=doctor@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "start",
        ]);
        let head = dir.join(".git/HEAD");
        assert!(in_git_repo(&dir));
        let runs = mdkg_git::git_runs();
        assert!(in_git_repo(&dir), "ref: refs/heads/main");
        let commit = git(&["rev-parse", "HEAD"]);
        std::fs::write(&head, format!("{commit}\n")).unwrap();
        mdkg_git::fresh_reads();
        assert!(in_git_repo(&dir), "detached");
        std::fs::write(&head, "ref:\trefs/heads/main\n").unwrap();
        assert!(in_git_repo(&dir), "a tab after ref:");
        assert_eq!(mdkg_git::git_runs(), runs, "a plain HEAD started git");
        for bad in [
            "garbage\n",
            "ref: heads/main\n",
            "1234\n",
            "",
            "ref:\x0crefs/heads/main",
            "ref:\x0brefs/heads/main",
        ] {
            std::fs::write(&head, bad).unwrap();
            mdkg_git::fresh_reads();
            assert!(!plain_head(&head), "{bad:?}");
            let gits = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(["rev-parse", "--git-dir"])
                .env("GIT_CEILING_DIRECTORIES", dir.parent().unwrap())
                .output()
                .unwrap()
                .status
                .success();
            assert_eq!(in_git_repo(&dir), gits, "{bad:?}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn store_labels_parse() {
        assert_eq!(parse_label("2+msg3"), Some((2, Some(3))));
        assert_eq!(parse_label("1"), Some((1, None)));
        assert_eq!(parse_label("x"), None);
    }

    /// The main branch is the caller's `MDKG_MAIN_REF` (then
    /// `mdkg.mainRef`, then `main`), never this process's: an in-process
    /// caller's environment isn't the host's.
    #[test]
    fn the_main_branch_is_the_callers_not_the_hosts() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-doctor-main-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("git");
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        crate::test_git::init(&dir, "trunk");
        git(&[
            "-c",
            "user.name=Doctor Test",
            "-c",
            "user.email=doctor@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "start",
        ]);
        let env = |main_ref: Option<&str>| crate::config::CallerEnv {
            main_ref: main_ref.map(str::to_string),
            ..Default::default()
        };
        // The caller names `trunk`, which exists: nothing to fix, read in
        // process. The worktree check is cached, so the first call warms it.
        assert!(main_branch_problem(&dir, &env(Some("trunk"))).is_none());
        let runs = mdkg_git::git_runs();
        assert!(main_branch_problem(&dir, &env(Some("trunk"))).is_none());
        assert_eq!(mdkg_git::git_runs(), runs, "the main check started git");
        assert!(
            !in_git_repo(&dir.join("..")),
            "a folder outside a repository"
        );
        // The caller names a branch that isn't there: its override is
        // the problem.
        let missing = main_branch_problem(&dir, &env(Some("gone"))).expect("missing");
        assert!(missing.problem.contains("`gone`"), "{}", missing.problem);
        // No override from the caller: `main`, which this repository
        // lacks, with `trunk` checked out.
        let unset = main_branch_problem(&dir, &env(None)).expect("unset");
        assert!(!unset.fix.is_empty(), "{unset:?}");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// The options shared by the doctor reports.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreRequest {
    /// Fail on a warning too.
    #[serde(default)]
    pub strict: bool,
}

/// The `doctor.store` operation: the store check alone ([`store_check`]),
/// in the call's folder, with the caller's environment.
pub(crate) fn store(call: &crate::Call, req: &StoreRequest) -> crate::Report<DoctorData> {
    let root = call.folder();
    let checks = vec![store_check(root, call.env())];
    // The check's own diagnostic, as doctor gives every check's.
    let diagnostics = checks.iter().filter_map(diagnostic).collect();
    report(root.display().to_string(), checks, diagnostics, req.strict)
}

/// A check's diagnostic: `doctor.check_failed` for an error,
/// `doctor.check_warned` for a warning, none otherwise.
pub fn diagnostic(c: &Check) -> Option<Diagnostic> {
    let d = match c.status {
        Status::Error => Diagnostic::error(
            Code::DoctorCheckFailed,
            format!("{}: {}", c.name, c.summary),
        ),
        Status::Warning => Diagnostic::warning(
            Code::DoctorCheckWarned,
            format!("{}: {}", c.name, c.summary),
        ),
        Status::Ok | Status::Skip => return None,
    };
    Some(match &c.hint {
        Some(h) => d.with_hint(h.clone()),
        None => d,
    })
}

/// doctor's report of `checks` on `root`, after `diagnostics` (the
/// checks' own, and any notice): it fails on an error, or with `strict`
/// on a warning, which adds its own `doctor.check_failed`.
pub fn report(
    root: String,
    checks: Vec<Check>,
    mut diagnostics: Vec<Diagnostic>,
    strict: bool,
) -> crate::Report<DoctorData> {
    let errors = checks.iter().filter(|c| c.status == Status::Error).count();
    let warnings = checks
        .iter()
        .filter(|c| c.status == Status::Warning)
        .count();
    let strict_failed = errors == 0 && strict && warnings > 0;
    if strict_failed {
        // The output contract makes `ok` false exactly when there's an error.
        diagnostics.push(Diagnostic::error(
            Code::DoctorCheckFailed,
            format!("--strict: {} warned", plural(warnings, "check")),
        ));
    }
    let failed = errors > 0 || strict_failed;
    crate::Report {
        data: Some(DoctorData {
            root,
            checks,
            errors,
            warnings,
        }),
        diagnostics,
        failure: failed.then_some(ErrorKind::Validation),
        busy: false,
    }
}

/// `n` and `noun`, plural when it isn't one.
pub fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}
