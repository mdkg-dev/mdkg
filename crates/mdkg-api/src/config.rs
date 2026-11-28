//! Settings as the operations show them: `config show`'s layered and
//! redacted settings, an agent's effective settings, and the layer each
//! value came from; and the ref-mode root graph's folder checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_format::settings::{self, Environment, Input, Layer, Layers, Paths};
use mdkg_graph::{GraphError, config::layers};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::redact::{self, display_text};

pub mod set;

/// Whether a folder holds a graph config (`.mdkg/config.json`), and the
/// check that refuses a config this build can't read (a newer
/// `schema_version` or format), for a host's gates before it runs a
/// command.
pub use mdkg_graph::config::{check_version, has_config};

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceLayer {
    BuiltIn,
    User,
    Project,
    Local,
    Flags,
}

impl From<Layer> for SourceLayer {
    fn from(layer: Layer) -> Self {
        match layer {
            Layer::BuiltIn => Self::BuiltIn,
            Layer::User => Self::User,
            Layer::Project => Self::Project,
            Layer::Local => Self::Local,
            Layer::Flags => Self::Flags,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct OriginData {
    pub layer: SourceLayer,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

/// Whether the JSON pointer `pointer` is `root` or under it.
pub fn at_or_below(pointer: &str, root: &str) -> bool {
    pointer == root
        || pointer
            .strip_prefix(root)
            .is_some_and(|s| s.starts_with('/'))
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SourcePaths {
    /// Selected user location, including when its optional file is absent.
    pub user: Option<PathBuf>,
    /// The graph authority and pinned commit, or null when no project is selected.
    pub project: Option<PathBuf>,
    /// Selected machine-local location, including when its file is absent.
    pub local: Option<PathBuf>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ShowData {
    pub defaults_version: String,
    /// Versioned defaults and authored settings, merged by precedence.
    /// Conditional filesystem behavior remains with the settings' consumers.
    pub values: Value,
    /// Source of each leaf (including empty containers), keyed by JSON pointer.
    pub origins: BTreeMap<String, OriginData>,
    pub sources: SourcePaths,
    /// Configuration notices, including discovery and runtime limitations.
    pub warnings: Vec<String>,
    /// JSON pointers whose leaf values are hidden in both output formats.
    pub redacted: Vec<String>,
    /// In ref mode, the graph these settings were read from, as mdkg
    /// resolves it; absent in checkout mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<GraphData>,
    /// The coordinator store's own id, as `anchor` names it: stable for the
    /// store's life, across restores of its snapshots, and the same from
    /// every worktree of the repository. Null outside a repository, or
    /// before anything has created the store.
    pub store_id: Option<String>,
}

/// The coordinator store's id, read without creating or upgrading it.
pub fn store_id(root: &Path) -> Option<String> {
    let path = mdkg_coord_sqlite::git::store_path(root).ok()?;
    mdkg_coord_sqlite::Store::open_read_only(&path)
        .ok()??
        .store_id()
        .ok()
}

/// Where a ref-mode graph's committed config lives, from the resolver
/// every command uses, so a manual change targets exactly that
/// (Terra #15782).
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GraphData {
    /// The repository's common git folder: pass it as `git --git-dir`.
    pub common_dir: PathBuf,
    /// The graph ref's full name.
    #[serde(rename = "ref")]
    pub graph_ref: String,
    /// The commit the settings were read from.
    pub commit: String,
    /// The graph's root, repository-relative (`""` is the top).
    pub root: String,
    /// The graph folder under that root.
    pub dir: String,
    /// `<root>/<dir>/config.json` in the ref's tree.
    pub config_path: String,
}

fn ancestor_notice(root: &Path) -> Vec<String> {
    for ancestor in root.ancestors().skip(1) {
        // Existence only: don't read or import the enclosing configuration.
        if std::fs::symlink_metadata(ancestor.join(".mdkg/config.json")).is_ok() {
            return vec![format!(
                "showing user-only settings; a project exists at {}; pass --root to select it",
                ancestor.display()
            )];
        }
    }
    Vec::new()
}

fn settings_error(error: settings::Error) -> GraphError {
    let code = match error.kind {
        settings::ErrorKind::Invalid => Code::ConfigInvalid,
        settings::ErrorKind::Read | settings::ErrorKind::TooLarge => Code::ConfigUnreadable,
    };
    let mut result = GraphError::failure(code, error.to_string());
    result.diagnostic.path = error.origin.path.map(|p| p.to_string_lossy().into_owned());
    result
}

/// Absence is not an unreadable, partial or linked project. In particular,
/// `is_file` would hide a dangling link and accidentally select the user view.
fn has_project(root: &Path) -> Result<bool, GraphError> {
    let mdkg = root.join(".mdkg");
    match std::fs::symlink_metadata(&mdkg) {
        Ok(meta) if meta.is_dir() => (),
        Ok(_) => {
            return Err(GraphError::failure(
                Code::ConfigUnreadable,
                ".mdkg must be a directory, not a link or file",
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(_) => {
            return Err(GraphError::failure(
                Code::ConfigUnreadable,
                "cannot inspect the project configuration directory",
            ));
        }
    }
    // Capture will perform the bounded no-follow read. An existing .mdkg
    // without its config is a damaged/incomplete project, not a user-only view.
    Ok(true)
}

/// The ref-mode root graph's folder. Ref mode keeps the repository-root
/// graph at `.mdkg` (graph_git's bind, `graphref::graph_paths`;
/// orchestrator #19410 on #16095): no mdkg writer records a root
/// `mdkg.graph.<id>.dir`, so only a hand-set key names another folder. So
/// doctor, config show, every bound command and the setup move into ref
/// mode refuse one naming another folder, saying where the graph's config
/// is on `tip` when there is one, and which key to unset.
/// Records that disagree keep `GraphRef::folder`'s own refusal.
pub fn root_graph_folder(
    top: &Path,
    graph: &mdkg_graph::graphref::GraphRef,
    tip: Option<&str>,
) -> Result<String, GraphError> {
    let dir = graph.folder("").map_err(|e| {
        GraphError::failure(
            Code::parse(e.code).unwrap_or(Code::ConfigInvalid),
            e.message,
        )
    })?;
    let default = mdkg_graph::committed::DEFAULT_DIR;
    if dir == default {
        return Ok(dir);
    }
    let keys = graph
        .graph_ids
        .iter()
        .filter(|id| graph.graph_roots.get(*id).is_none_or(String::is_empty))
        .filter(|id| graph.graph_dirs.get(*id) == Some(&dir))
        .map(|id| format!("mdkg.graph.{id}.dir"))
        .collect::<Vec<_>>();
    let key = if keys.is_empty() {
        "mdkg.graph.<id>.dir".to_owned()
    } else {
        keys.join(", ")
    };
    Err(unsupported_root_folder(top, &dir, &key, tip, &graph.name))
}

/// Whether the ref-mode clone at `top` registers its repository-root graph
/// in a folder [`root_graph_folder`] refuses (another folder, or records
/// that disagree), so no command binds it.
pub fn root_folder_unsupported(top: &Path) -> bool {
    matches!(
        mdkg_graph::graphref::resolve(top),
        Ok(Some(graph)) if !graph
            .folder("")
            .is_ok_and(|dir| dir == mdkg_graph::committed::DEFAULT_DIR)
    )
}

/// The refusal [`root_graph_folder`] and the setup move share: what is
/// registered, where the config is on the graph's tip, and the two ways on.
pub fn unsupported_root_folder(
    top: &Path,
    dir: &str,
    key: &str,
    tip: Option<&str>,
    graph_ref: &str,
) -> GraphError {
    let default = mdkg_graph::committed::DEFAULT_DIR;
    // Each key's own command (`key` may list several, comma-separated).
    let unset = key
        .split(", ")
        .map(|k| format!("`git config --unset {k}`"))
        .collect::<Vec<_>>()
        .join(" and ");
    let has = |folder: &str| {
        tip.and_then(|tip| {
            mdkg_graph::committed::config_file_if_present_dir(top, tip, "", folder)
                .ok()
                .map(|f| f.is_some())
        })
    };
    let found = match (has(dir), has(default)) {
        (Some(true), Some(true)) => format!(
            "; {graph_ref} has a config in both `{dir}` and `{default}`, so check which is current"
        ),
        (Some(true), _) => format!("; on {graph_ref} the graph's config is `{dir}/config.json`"),
        (Some(false), Some(true)) => {
            format!(
                "; on {graph_ref} the graph's config is `{default}/config.json`, not in `{dir}`"
            )
        }
        (Some(false), Some(false)) => {
            format!("; {graph_ref} has no config in `{dir}` or `{default}`")
        }
        _ => String::new(),
    };
    GraphError::failure(
        Code::ConfigInvalid,
        format!(
            "{key} registers the repository-root graph in `{dir}`, but ref mode keeps that \
             graph in `{default}`{found}"
        ),
    )
    .with_hint(match (has(dir), has(default)) {
        // The move is done on the ref: only the record is left (Terra
        // #16224).
        (Some(false), Some(true)) => format!(
            "the graph is already in `{default}` on {graph_ref}, so remove the key: {unset}; or \
             stay in checkout mode (`{BIN} install --checkout-mode` moves back)"
        ),
        _ => format!(
            "move the graph's `{dir}` folder to `{default}` in a commit to the graph, and only \
             then remove the key: {unset}; or stay in checkout mode (`{BIN} install \
             --checkout-mode` moves back)"
        ),
    })
}

/// [`root_graph_folder`] for the ref-mode graph at `top`, at its tip.
pub fn check_ref_root_folder(top: &Path) -> Result<(), GraphError> {
    let failed = |e: mdkg_graph::graphref::Error| {
        GraphError::failure(
            Code::parse(e.code).unwrap_or(Code::ConfigUnreadable),
            e.message,
        )
    };
    let trust = mdkg_git::WorktreeTrust::current();
    let Some(graph) = mdkg_graph::graphref::with_git_trust(trust.common, trust.worktree, || {
        mdkg_graph::graphref::resolve(top)
    })
    .map_err(failed)?
    else {
        return Ok(());
    };
    let tip = mdkg_graph::graphref::tip(top, &graph).ok();
    root_graph_folder(top, &graph, tip.as_deref()).map(drop)
}

/// [`GraphData`] for the ref-mode graph at the repository top `top`,
/// whose settings were read at `commit`.
pub fn graph_data(top: &Path, commit: String) -> Result<GraphData, GraphError> {
    let failed = |e: mdkg_graph::graphref::Error| {
        GraphError::failure(
            Code::parse(e.code).unwrap_or(Code::ConfigUnreadable),
            e.message,
        )
    };
    let trust = mdkg_git::WorktreeTrust::current();
    let graph = mdkg_graph::graphref::with_git_trust(trust.common, trust.worktree, || {
        mdkg_graph::graphref::resolve(top)
    })
    .map_err(failed)?
    .ok_or_else(|| GraphError::failure(Code::ConfigUnreadable, "ref mode is no longer set"))?;
    let dir = root_graph_folder(top, &graph, Some(&commit))?;
    Ok(GraphData {
        common_dir: graph.common,
        config_path: format!("{dir}/config.json"),
        graph_ref: graph.name,
        commit,
        root: String::new(),
        dir,
    })
}

/// The caller's environment, as the settings and the store check read it.
/// The kernel reads no ambient environment: an interface supplies these
/// (the CLI from its own process), so an in-process host decides them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallerEnv {
    /// `HOME`, for the user settings.
    pub home: Option<PathBuf>,
    /// The home folder the account's own lookups fall back to when `HOME`
    /// is unset or empty: only the configured lease-authority file reads it,
    /// so a bare process still finds the same file. The user settings never
    /// read it.
    pub account_home: Option<PathBuf>,
    /// `XDG_CONFIG_HOME`, for the user settings.
    pub xdg_config_home: Option<PathBuf>,
    /// `GIT_DIR`, which git discovery follows.
    pub git_dir: Option<PathBuf>,
    /// `GIT_COMMON_DIR`, which git discovery follows.
    pub git_common_dir: Option<PathBuf>,
    /// The current directory; `None` when the caller can't name one.
    pub cwd: Option<PathBuf>,
    /// The git location variables set ([`GIT_LOCATION_VARS`]), by name and
    /// in that order: the user's own git honours them, mdkg's hardened git
    /// doesn't.
    pub git_location_vars: Vec<&'static str>,
    /// `MDKG_MAIN_REF`, the branch work settles on when it names one.
    pub main_ref: Option<String>,
    /// `MDKG_SHAPE_ENTRY_LIMIT`, a lower limit on the graph-shape walk that
    /// only a debug build reads, for tests.
    pub shape_entry_limit: Option<String>,
    /// The variables a harness login check's child may take
    /// ([`mdkg_session::env::Source`]): by default this process's
    /// environment, as the CLI's; a host that gives its own set keeps the
    /// kernel from reading this process's for the child.
    pub child: mdkg_session::env::Source,
    /// `MDKG_PROJECTION_REBUILD_MS`, the per-machine budget a projection
    /// rebuild is measured against.
    pub projection_rebuild_ms: Option<String>,
    /// `MDKG_SESSION`, the session a launcher started this process for: a
    /// path or node claimed with no session named is held for it.
    pub session: Option<String>,
}

/// The process variable a host may capture for `CallerEnv::projection_rebuild_ms`.
pub const PROJECTION_REBUILD_BUDGET_ENV: &str = mdkg_coord_sqlite::projection::REBUILD_BUDGET_ENV;

/// The variables that point git at another repository, index or object
/// store than a folder's own.
pub const GIT_LOCATION_VARS: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
];

impl CallerEnv {
    /// The git variables set here that would point git at another
    /// repository than a folder's own.
    pub fn git_overrides(&self) -> Vec<&'static str> {
        [
            ("GIT_DIR", self.git_dir.is_some()),
            ("GIT_COMMON_DIR", self.git_common_dir.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect()
    }
}

/// The settings `config show` reads, layered, before any display rule:
/// shared by `config show` and `agents list`.
#[derive(Debug)]
pub struct Layered {
    pub effective: settings::Effective,
    pub sources: SourcePaths,
    pub warnings: Vec<String>,
    pub definition_names: BTreeSet<String>,
    pub authored_names: BTreeSet<String>,
    /// The names the project layer defines: `authored_names` less an
    /// inline entry that is `null` with no definition file, since a `null`
    /// removes an agent rather than defining it.
    pub project_defines: BTreeSet<String>,
    pub ref_root: Option<PathBuf>,
    pub read_commit: Option<String>,
    /// The committed project config, as read; `None` without a project.
    pub project_value: Option<Value>,
}

/// `env` is the caller's environment, which the user layer and git
/// discovery read. `ref_mode_root` is the caller's ref-mode probe of
/// `root`: it names the repository top in ref mode and `None` in checkout
/// mode.
pub fn layered(
    root: &Path,
    env: &CallerEnv,
    ref_mode_root: impl FnOnce(&Path) -> Result<Option<PathBuf>, GraphError>,
) -> Result<Layered, GraphError> {
    if !std::fs::metadata(root)
        .map_err(|_| GraphError::failure(Code::IoReadFailed, "cannot inspect the selected root"))?
        .is_dir()
    {
        return Err(GraphError::failure(
            Code::ConfigInvalid,
            "the selected root must be a directory",
        ));
    }
    let cwd = env.cwd.as_deref().ok_or_else(|| {
        GraphError::failure(Code::IoReadFailed, "cannot determine the current directory")
    })?;
    let environment = Environment {
        home: env.home.as_deref(),
        xdg_config_home: env.xdg_config_home.as_deref(),
        git: Some(settings::git::Environment {
            cwd,
            dir: env.git_dir.as_deref(),
            common_dir: env.git_common_dir.as_deref(),
        }),
    };
    let ref_root = ref_mode_root(root)?;
    if let Some(top) = &ref_root {
        // Before any authority read, so a graph kept in another folder is
        // named rather than reported missing from `.mdkg` (#16095).
        check_ref_root_folder(top)?;
    }
    let project_root = ref_root.as_deref().unwrap_or(root);
    let has_project = ref_root.is_some() || has_project(root)?;
    let mut read_commit = None;
    let mut project_value = None;
    let (effective, sources, warnings, definition_names, authored_names, project_defines) =
        if has_project {
            // Definitions and configuration share one committed authority. The
            // project identity is checked before any optional sources are read.
            let authority = mdkg_session::orchestration::authority(project_root)
                .map_err(crate::agents::run_error)?;
            read_commit = Some(authority.commit.clone());
            let project = layers::Project::from_authority(&authority, project_root, environment)?;
            project_value = Some(project.project_input().value.clone());
            let additions = mdkg_session::orchestration::agent::authority_layer_inputs(&authority)
                .map_err(crate::agents::run_error)?;
            let definition_names = additions
                .iter()
                .filter_map(|input| input.value.get("agents").and_then(Value::as_object))
                .flat_map(|agents| agents.keys().cloned())
                .collect::<BTreeSet<_>>();
            let authored_names = project
                .project_input()
                .value
                .get("agents")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|agents| agents.keys().cloned())
                .chain(definition_names.iter().cloned())
                .collect::<BTreeSet<_>>();
            let project_defines = project
                .project_input()
                .value
                .get("agents")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|agents| agents.iter())
                .filter(|(_, v)| !v.is_null())
                .map(|(k, _)| k.clone())
                .chain(definition_names.iter().cloned())
                .collect::<BTreeSet<_>>();
            let resolved = mdkg_session::orchestration::agent::resolve_layers(
                &project, &additions, None, None,
            )?;
            let paths = project.paths();
            (
                resolved.effective,
                SourcePaths {
                    user: paths.user.clone(),
                    project: project.project_input().origin.path.clone(),
                    local: paths.local.clone(),
                },
                resolved.warnings.iter().map(ToString::to_string).collect(),
                definition_names,
                authored_names,
                project_defines,
            )
        } else {
            // A user-only view never imports an enclosing repository's local
            // settings or discovers Git. It also works outside a checkout.
            let user = Paths::user_path(environment).map_err(settings_error)?;
            let input = user
                .as_deref()
                .map(|p| Input::read(Layer::User, p))
                .transpose()
                .map_err(settings_error)?
                .flatten()
                .map(layers::normalize)
                .transpose()?;
            let effective = Layers {
                user: input,
                project: None,
                local: None,
            }
            .resolve(&settings::defaults().map_err(settings_error)?, &[], None)
            .map_err(settings_error)?;
            (
                effective,
                SourcePaths {
                    user,
                    project: None,
                    local: None,
                },
                ancestor_notice(root),
                BTreeSet::new(),
                BTreeSet::new(),
                BTreeSet::new(),
            )
        };
    Ok(Layered {
        effective,
        sources,
        warnings,
        definition_names,
        authored_names,
        project_defines,
        ref_root,
        read_commit,
        project_value,
    })
}

/// `config show`'s request.
#[derive(Debug, Clone, Default, serde::Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowRequest {
    /// The effective view, which is also the default.
    #[serde(default)]
    pub effective: bool,
}

/// The `config.show` operation, in its folder ([`crate::Call::folder`]):
/// [`show`] with the call's environment, and ref mode as the folder's own
/// repository sets it ([`ref_mode_root`]).
pub(crate) fn show_op(call: &crate::Call, _req: &ShowRequest) -> crate::Report<ShowData> {
    show(call.folder(), call.env(), ref_mode_root).map_or_else(crate::op::failed, crate::Report::ok)
}

/// The repository top when `folder`'s repository is in ref mode (it sets
/// `mdkg.graph.ref`), else `None`: also for a folder no repository holds.
/// It reads the clone's common config under the call's worktree trust,
/// with no git process. A repository git can't read, or a graph-ref
/// setting that can't be read, is refused, so no checkout copy stands in
/// for a graph ref that may be configured.
pub fn ref_mode_root(folder: &Path) -> Result<Option<PathBuf>, GraphError> {
    let found = settings::git::discover(folder)
        .map_err(|e| GraphError::failure(Code::ConfigUnreadable, e))?;
    let Some(found) = found else {
        return Ok(None);
    };
    configured_ref(&found.top).map(|is_ref| is_ref.then_some(found.top))
}

/// Whether a checked repository has opted into graph-ref mode.
pub(crate) fn configured_ref(top: &Path) -> Result<bool, GraphError> {
    let trust = mdkg_git::WorktreeTrust::current();
    mdkg_graph::graphref::with_git_trust(trust.common, trust.worktree, || {
        mdkg_graph::graphref::resolve(top)
    })
    .map(|graph| graph.is_some())
    .map_err(|e| {
        GraphError::failure(
            Code::parse(e.code).unwrap_or(Code::ConfigUnreadable),
            e.message,
        )
    })
}

/// In ref mode the repository-top graph is authoritative even when this
/// checkout has no `.mdkg`. A non-Git folder keeps the user-only view, but a
/// present, unreadable Git marker is an error rather than an absent graph.
pub(crate) fn metadata_ref_root(
    root: &Path,
    git_config_files: Option<&[PathBuf]>,
) -> Result<Option<PathBuf>, GraphError> {
    match ref_mode_probe(root, git_config_files) {
        RefProbe::Checkout => Ok(None),
        RefProbe::Ref(top) => Ok(Some(top)),
        RefProbe::Unreadable(e) | RefProbe::Broken(e) => Err(e),
    }
}

/// What the entry gate learns about ref mode from `root`'s repository.
#[derive(Debug)]
pub enum RefProbe {
    /// No repository, or one in checkout mode: the checkout's `.mdkg` is
    /// the graph.
    Checkout,
    /// Ref mode: the graph ref is the graph, and this is the repository top.
    Ref(PathBuf),
    /// Git can't read the repository itself (a stray or unreadable `.git`,
    /// a moved worktree, inherited trust pins that don't match), so the
    /// mode can't be known; the command's own checks report it.
    Unreadable(GraphError),
    /// The repository reads, but its graph-ref settings don't: ref mode may
    /// be configured, so no checkout copy may stand in for the graph.
    Broken(GraphError),
}

pub fn ref_mode_probe(root: &Path, git_config_files: Option<&[PathBuf]>) -> RefProbe {
    let found = match settings::git::discover(root) {
        Ok(Some(found)) => found,
        Ok(None) => return RefProbe::Checkout,
        Err(e) => return RefProbe::Unreadable(GraphError::failure(Code::ConfigUnreadable, e)),
    };
    // The coordinator's own open, so the command's later open reuses its
    // checks instead of repeating them.
    let repo = match crate::leases::repo::Repo::open(root, git_config_files, None) {
        Ok(repo) => repo,
        Err(e) => return refused_open(&found.common, e),
    };
    match configured_ref(&repo.top) {
        Ok(true) => RefProbe::Ref(repo.place.top),
        Ok(false) => RefProbe::Checkout,
        Err(e) => RefProbe::Broken(e),
    }
}

/// The coordinator refused a repository git found (an old git, a worktree
/// link it doesn't trust, a skipped `.git`). Its common config, read through
/// git's isolated parser, says whether ref mode may be configured
/// (orchestrator #11014): a graph ref named, or a config that can't be read
/// or parsed, refuses with the open's error, so no checkout copy stands in.
/// No config, or no graph ref named, is checkout mode, and the command's own
/// checks report the refusal.
fn refused_open(common: &Path, open: GraphError) -> RefProbe {
    const CAP: u64 = 1 << 20;
    let bytes = match mdkg_git::read_capped(&common.join("config"), CAP + 1) {
        Ok(bytes) if bytes.len() as u64 <= CAP => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return RefProbe::Checkout,
        _ => return RefProbe::Broken(open),
    };
    match mdkg_git::parse_config_snapshot(common, &bytes) {
        Ok(listed) if !names_graph_ref(&listed) => RefProbe::Checkout,
        _ => RefProbe::Broken(open),
    }
}

/// Whether `git config --null --list` output sets `mdkg.graph.ref`, in any
/// spelling git accepts for it (names are matched without regard to case,
/// which can only refuse more).
fn names_graph_ref(listed: &[u8]) -> bool {
    listed
        .split(|b| *b == 0)
        .filter_map(|entry| entry.split(|b| *b == b'\n').next())
        .any(|key| key.eq_ignore_ascii_case(b"mdkg.graph.ref"))
}

/// `config show`: the settings, layered and redacted, with where each
/// value came from. `env` and `ref_mode_root` are as [`layered`] takes
/// them.
pub fn show(
    root: &Path,
    env: &CallerEnv,
    ref_mode_root: impl FnOnce(&Path) -> Result<Option<PathBuf>, GraphError>,
) -> Result<ShowData, GraphError> {
    let Layered {
        effective,
        sources,
        mut warnings,
        definition_names,
        authored_names,
        ref_root,
        read_commit,
        ..
    } = layered(root, env, ref_mode_root)?;
    let optional = effective
        .origins
        .iter()
        .filter(|(_, o)| matches!(o.layer, Layer::User | Layer::Local));
    let mut notices = BTreeSet::new();
    let mut runtime_overrides = false;
    for (pointer, _) in optional {
        runtime_overrides |= at_or_below(pointer, "/orchestration");
        if at_or_below(pointer, "/projections") {
            notices.insert("projections are project-only: user and machine-local values shown here do not control shared repository files".to_string());
        }
        if at_or_below(pointer, "/coordination") {
            notices.insert("coordination is project-only: user and machine-local values shown here do not change mail or lease settings, which come from the committed project config".to_string());
        }
        if pointer == "/agents" {
            notices.insert(if definition_names.is_empty() {
                "optional agents root replacements are not applied in 0.7.0; only named overrides of file-backed definitions are supported"
            } else {
                "this optional agents root replacement removes a file-backed definition; runtime startup refuses it"
            }.to_string());
        }
        if let Some(tail) = pointer.strip_prefix("/agents/") {
            let name = tail
                .split('/')
                .next()
                .unwrap_or("")
                .replace("~1", "/")
                .replace("~0", "~");
            if name == "defaults" {
                notices.insert("agents.defaults from user and machine-local layers are not applied in 0.7.0; project defaults still apply".to_string());
            } else if !authored_names.contains(&name) {
                notices.insert(format!(
                    "agent {:?} is inactive: no graph definition exists for it",
                    display_text(&name)
                ));
            } else if !definition_names.contains(&name) {
                notices.insert(format!("optional overrides for agent {name:?} are not applied without a definition file; migrate a legacy agent with `{} agents edit <name>`", BIN));
            } else {
                runtime_overrides = true;
            }
        }
    }
    if sources.project.is_some() && runtime_overrides {
        notices.insert("agents up captures these settings at startup; active watches retain that snapshot, including receiver policy; restart the watch to apply changes".to_string());
    }
    warnings.extend(notices);
    let mut values = effective.values;
    let mut redacted = Vec::new();
    let renames = redact::tree(&mut values, "", &mut redacted);
    let graph = match (&ref_root, read_commit) {
        (Some(top), Some(commit)) => Some(graph_data(top, commit)?),
        _ => None,
    };
    Ok(ShowData {
        defaults_version: settings::DEFAULTS_VERSION.into(),
        values,
        origins: effective
            .origins
            .into_iter()
            .map(|(pointer, origin)| {
                (
                    renames.pointer(&pointer),
                    OriginData {
                        layer: origin.layer.into(),
                        path: origin.path,
                    },
                )
            })
            .collect(),
        sources,
        warnings,
        redacted,
        graph,
        store_id: store_id(root),
    })
}

/// Metadata has no arguments beyond the call's folder and environment.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct MetadataRequest {}

pub(crate) fn metadata_op(
    call: &crate::Call,
    _req: &MetadataRequest,
) -> crate::Report<MetadataData> {
    metadata(call)
        .map_err(without_reason)
        .map_or_else(crate::op::failed, crate::Report::ok)
}

/// One agent in `config metadata`: its name and where it is defined,
/// with none of its settings.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct MetadataAgent {
    /// The agent's name; one that looks like a credential is
    /// `[redacted key <n>]`, numbered within this list.
    pub name: String,
    /// The layer that defines it, as `agents list` reports it.
    pub defined_in: SourceLayer,
    /// Defined by its own committed file rather than inline in the config.
    pub file_backed: bool,
    /// Every layer whose own settings have an entry for it, in precedence
    /// order.
    pub layers: Vec<SourceLayer>,
}

/// What the settings describe, without their values (`config metadata`).
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct MetadataData {
    pub defaults_version: String,
    /// The graph's id from the committed project config; null with no
    /// project, or when the config's entry isn't an id.
    pub graph_id: Option<String>,
    /// The graph's `format_version` (`0.7`); null with no project, or when
    /// the entry isn't a version.
    pub format_version: Option<String>,
    /// The project config's `schema_version`; null with no project.
    pub schema_version: Option<i64>,
    /// The workspace aliases the graph uses, sorted: those the committed
    /// project config declares, or the implied `root` when it declares
    /// none. An alias that looks like a credential is `[redacted key <n>]`,
    /// numbered within this list.
    pub workspaces: Vec<String>,
    /// The subgraph aliases the committed project config registers, sorted,
    /// shown as `workspaces` are.
    pub subgraphs: Vec<String>,
    /// The agents the settings name, sorted by name (`defaults` is not an
    /// agent).
    pub agents: Vec<MetadataAgent>,
    /// Where each layer was read from, as `config show` reports it.
    pub sources: SourcePaths,
    /// In ref mode, the graph these settings were read from; absent in
    /// checkout mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph: Option<GraphData>,
    /// The coordinator store's id, as `config show` reports it.
    pub store_id: Option<String>,
}

/// Names, sorted, each shown as itself unless it looks like a credential.
fn shown_names<'a>(names: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let names: BTreeSet<&String> = names.into_iter().collect();
    let taken: BTreeSet<String> = names
        .iter()
        .filter(|n| !redact::key_looks_secret(n))
        .map(|n| (*n).clone())
        .collect();
    let mut count = 0;
    names
        .into_iter()
        .map(|name| {
            if !redact::key_looks_secret(name) {
                return name.clone();
            }
            loop {
                count += 1;
                let label = redact::key_name(count);
                if !taken.contains(&label) {
                    break label;
                }
            }
        })
        .collect()
}

/// The canonical spelling of a UUID, or nothing: the config is echoed only
/// when its entry is an id.
fn shown_id(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let id = uuid::Uuid::try_parse(text).ok()?;
    let canonical = id.hyphenated().to_string();
    (canonical == text).then_some(canonical)
}

/// A version such as `0.7`: digits separated by single dots, or nothing.
fn shown_version(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let well_formed = text.len() <= 16
        && text
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    well_formed.then(|| text.to_owned())
}

/// A failure of `config metadata`, without its reason: a reason can quote
/// the value it refuses (an invalid alias, say), and this read never shows
/// one. The code, kind and file location stay; `config show` and `doctor`
/// give the reason.
fn without_reason(error: GraphError) -> GraphError {
    let found = &error.diagnostic;
    let mut diagnostic = mdkg_format::Diagnostic::new(
        found.code,
        found.severity,
        format!(
            "the settings can't be read ({}); this read never shows the reason, which may quote a value",
            found.code.as_str()
        ),
    );
    diagnostic.path = found.path.clone();
    diagnostic.line = found.line;
    diagnostic.hint = Some(format!(
        "`{BIN} config show` or `{BIN} doctor` names the cause"
    ));
    GraphError::new(error.kind, diagnostic)
}

fn metadata(call: &crate::Call) -> Result<MetadataData, GraphError> {
    let root = call.folder();
    let layered = layered(root, call.env(), |folder| {
        metadata_ref_root(folder, call.inputs.git_config_files.as_deref())
    })?;
    let agents = crate::agents::list::listed(&layered)
        .into_iter()
        .map(|a| MetadataAgent {
            name: a.name,
            defined_in: a.defined_in,
            file_backed: a.file_backed,
            layers: a.layers,
        })
        .collect();
    let Layered {
        sources,
        ref_root,
        read_commit,
        project_value,
        ..
    } = layered;
    // Identity, workspaces and subgraphs are the committed project
    // config's, as the graph reads them: its own parser gives the implied
    // `root` workspace, and optional layers never add one.
    let (workspaces, subgraphs) = match &project_value {
        Some(value) => {
            let config = mdkg_graph::config::from_snapshot(value.clone())?;
            (
                shown_names(config.workspaces.iter().map(|w| &w.alias)),
                shown_names(&config.subgraphs),
            )
        }
        None => (Vec::new(), Vec::new()),
    };
    let field = |key: &str| project_value.as_ref().and_then(|v| v.get(key));
    let graph = match (&ref_root, read_commit) {
        (Some(top), Some(commit)) => Some(graph_data(top, commit)?),
        _ => None,
    };
    Ok(MetadataData {
        defaults_version: settings::DEFAULTS_VERSION.into(),
        graph_id: shown_id(field("graph_id")),
        format_version: shown_version(field("format_version")),
        schema_version: field("schema_version").and_then(Value::as_i64),
        workspaces,
        subgraphs,
        agents,
        sources,
        graph,
        store_id: store_id(root),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The settings read the caller's environment, never this process's:
    /// the user layer is found from the caller's `XDG_CONFIG_HOME`, and a
    /// caller with no current directory is refused after the root check.
    #[test]
    fn layered_reads_the_callers_environment() {
        let dir = std::fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("mdkg-config-env-{}", uuid::Uuid::now_v7()));
        let root = dir.join("folder");
        std::fs::create_dir_all(&root).unwrap();
        let env = CallerEnv {
            home: Some(dir.join("home")),
            xdg_config_home: Some(dir.join("xdg")),
            cwd: Some(root.clone()),
            ..CallerEnv::default()
        };
        let read = layered(&root, &env, |_| Ok(None)).unwrap();
        let user = read.sources.user.expect("a user location");
        assert!(user.starts_with(dir.join("xdg")), "{user:?}");

        let no_cwd = CallerEnv { cwd: None, ..env };
        let e = layered(&root, &no_cwd, |_| Ok(None)).unwrap_err();
        assert_eq!(e.diagnostic.code, Code::IoReadFailed, "{e:?}");
        // The root is checked first, as before.
        let e = layered(&dir.join("missing"), &no_cwd, |_| Ok(None)).unwrap_err();
        assert!(e.diagnostic.message.contains("selected root"), "{e:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod probe_tests {
    use super::*;

    fn refused() -> GraphError {
        GraphError::failure(Code::CoordStoreFailed, "the open's own refusal")
    }

    fn classify(config: Option<&[u8]>) -> &'static str {
        let dir = std::env::temp_dir().join(format!(
            "mdkg-refused-open-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(config) = config {
            std::fs::write(dir.join("config"), config).unwrap();
        }
        let probe = refused_open(&dir, refused());
        std::fs::remove_dir_all(&dir).ok();
        match probe {
            RefProbe::Checkout => "checkout",
            RefProbe::Broken(e) => {
                assert_eq!(
                    e.diagnostic.code,
                    Code::CoordStoreFailed,
                    "the open's error"
                );
                "broken"
            }
            RefProbe::Ref(_) => "ref",
            RefProbe::Unreadable(_) => "unreadable",
        }
    }

    #[test]
    fn a_refused_open_refuses_whenever_ref_mode_may_be_configured() {
        assert_eq!(classify(None), "checkout", "no common config");
        assert_eq!(
            classify(Some(b"[core]\n\tbare = false\n")),
            "checkout",
            "no graph ref named"
        );
        for named in [
            &b"[mdkg \"graph\"]\n\tref = refs/heads/mdkg-graph\n"[..],
            b"[MDKG \"graph\"]\n\tREF = refs/heads/mdkg-graph\n",
            b"[mdkg.graph]\n\tref = refs/heads/mdkg-graph\n",
        ] {
            assert_eq!(
                classify(Some(named)),
                "broken",
                "{}",
                String::from_utf8_lossy(named)
            );
        }
        assert_eq!(classify(Some(b"[[[ not a config")), "broken", "unparseable");
        assert_eq!(
            classify(Some(&vec![b'#'; (1 << 20) + 1])),
            "broken",
            "over the cap"
        );
    }
}
