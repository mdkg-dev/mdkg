//! CI child environment and temporary homes.

use super::{Args, CARGO_CACHES, Env, Failure, Flags, MAX_DIR_BYTES, PASSED, exit, stop};
use crate::env::seed_git_config;
use crate::machine::Machine;
use mdkg_api::export_receipt::Limits;
use mdkg_api::host::ProfileValue;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

/// What step 2 resolved: the budgets, the canonical `<dir>`, the child's
/// whole environment, and where the fresh homes go.
#[derive(Debug)]
pub(super) struct Plan {
    pub(super) limits: Limits,
    pub(super) dir: PathBuf,
    pub(super) env: BTreeMap<OsString, OsString>,
    pub(super) seed: PathBuf,
    pub(super) cargo_home: Option<PathBuf>,
    pub(super) cargo: PathBuf,
}

fn not_ci(message: impl std::fmt::Display) -> Failure {
    stop(exit::NOT_CI, format!("not CI-like: {message}"))
}

fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|p| p.is_absolute())
}

impl Plan {
    /// Resolves the child's environment from the caller's (step 2, exit
    /// 18), then checks it with the child's own profile read.
    pub(super) fn resolve(args: &Args<'_>, env: Env<'_>) -> Result<Plan, Failure> {
        Self::resolve_in(args, env, Path::new("/tmp"))
    }

    pub(super) fn resolve_in(args: &Args<'_>, env: Env<'_>, tmp: &Path) -> Result<Plan, Failure> {
        let set = |name: &str| env(name).filter(|v| !v.is_empty());
        let outer = Machine::load(args.flags, &|name| env(name)).map_err(not_ci)?;
        outer
            .lock
            .check_reentrancy(set("MDKG_TEST_LOCK_HELD").as_deref())
            .map_err(|e| {
                not_ci(format!(
                    "{e}: --ci-env never runs under the machine test lock"
                ))
            })?;
        let limits = mdkg_api::host::export_receipt_limits_of(&outer.settings).map_err(not_ci)?;
        let home = absolute(set("HOME")).ok_or_else(|| not_ci("no absolute HOME"))?;
        let dir = args
            .dir
            .canonicalize()
            .map_err(|e| stop(exit::TREE, format!("{}: {e}", args.dir.display())))?;
        if dir.as_os_str().len() > MAX_DIR_BYTES {
            return Err(not_ci(format!(
                "{} is over {MAX_DIR_BYTES} bytes: export into a short folder under /tmp (the tests' socket paths must fit)",
                dir.display()
            )));
        }
        let seed = seed_name(tmp)?;
        let mut child: BTreeMap<OsString, OsString> = BTreeMap::new();
        let mut put = |name: &str, value: &OsStr| {
            child.insert(name.into(), value.to_owned());
        };
        put("HOME", seed.join("home").as_os_str());
        put("CARGO_HOME", seed.join("cargo").as_os_str());
        put("CARGO_TARGET_DIR", dir.join("target").as_os_str());
        let rustup = match set("RUSTUP_HOME") {
            Some(value) => {
                absolute(Some(value)).ok_or_else(|| not_ci("RUSTUP_HOME isn't absolute"))?
            }
            None => home.join(".rustup"),
        };
        put("RUSTUP_HOME", rustup.as_os_str());
        let path = crate::env::trusted_path(&dir, &env("PATH").unwrap_or_default());
        let cargo = trusted_cargo(&dir, &path)?;
        put("PATH", &path);
        // `user.useConfigOnly` lives in the fresh HOME's `.gitconfig`
        // (`Seed`), never in `GIT_CONFIG_COUNT`: the launcher refuses to
        // run under a command-scope git config.
        for (name, value) in [("CI", "true"), ("GIT_CONFIG_NOSYSTEM", "1")] {
            put(name, OsStr::new(value));
        }
        let oracle = |limit: &crate::machine::Limit<PathBuf>| {
            limit
                .value
                .clone()
                .filter(|p| p.is_absolute() && std::fs::metadata(p).is_ok_and(|m| m.is_file()))
        };
        let (Some(node), Some(cli)) = (oracle(&outer.oracle_node), oracle(&outer.oracle_cli))
        else {
            return Err(not_ci(
                "the 0.6.0 oracle is required: set MDKG_NODE24 (Node 24) and MDKG_TS_CLI (mdkg@0.6.0's dist/cli.js), or the profile's oracle_node and oracle_cli, to existing files",
            ));
        };
        put("MDKG_NODE24", node.as_os_str());
        put("MDKG_TS_CLI", cli.as_os_str());
        let profile = match &outer.profile {
            Some((path, _)) if path.is_absolute() => path.clone(),
            _ => {
                return Err(not_ci(
                    "no absolute machine profile path (MDKG_MACHINE_PROFILE or HOME)",
                ));
            }
        };
        put("MDKG_MACHINE_PROFILE", profile.as_os_str());
        if let Some(jobs) = &outer.jobs.value {
            put("CARGO_BUILD_JOBS", OsStr::new(jobs));
        }
        if let Some(threads) = &outer.test_threads.value {
            put("NEXTEST_TEST_THREADS", OsStr::new(threads));
        }
        let first_launch = set("FIRST_LAUNCH_DIR").map(PathBuf::from).or_else(|| {
            let Some(ProfileValue::String(text)) = outer.settings.get("first_launch_dir") else {
                return None;
            };
            match text.strip_prefix("~/") {
                Some(rest) => Some(home.join(rest)),
                None => Some(PathBuf::from(text)).filter(|p| !p.as_os_str().is_empty()),
            }
        });
        if let Some(dir) = &first_launch {
            put("FIRST_LAUNCH_DIR", dir.as_os_str());
        }
        if let Some(wait) = set("FIRST_LAUNCH_WAIT") {
            put("FIRST_LAUNCH_WAIT", &wait);
        }
        for name in PASSED {
            if let Some(value) = env(name) {
                put(name, &value);
            }
        }
        preflight(&outer, &child)?;
        let cargo_home = absolute(set("CARGO_HOME")).or_else(|| Some(home.join(".cargo")));
        Ok(Plan {
            limits,
            dir,
            env: child,
            seed,
            cargo_home,
            cargo,
        })
    }
}

/// The absolute `cargo` the child runs: the first regular executable on
/// the trusted PATH, resolving outside the export (exit 18). An empty
/// PATH would leave a bare `cargo` to the export's own folder.
fn trusted_cargo(dir: &Path, path: &OsStr) -> Result<PathBuf, Failure> {
    if path.is_empty() {
        return Err(not_ci(
            "no PATH folder is left outside the export: run with cargo on an absolute PATH",
        ));
    }
    let root = std::fs::metadata(dir)
        .map(|m| (m.dev(), m.ino()))
        .map_err(|e| stop(exit::TREE, format!("{}: {e}", dir.display())))?;
    let cargo = std::env::split_paths(path)
        .map(|folder| folder.join("cargo"))
        .find(|c| std::fs::metadata(c).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0))
        .ok_or_else(|| not_ci("no cargo executable on the PATH outside the export"))?;
    if crate::env::within(&cargo, root) {
        return Err(not_ci(format!(
            "{} resolves into the export",
            cargo.display()
        )));
    }
    Ok(cargo)
}

/// The child's own reading of the profile, with its exact environment,
/// resolves the outer's test lock and oracle (exit 18): a `~/` in the
/// profile would move under the new HOME.
fn preflight(outer: &Machine, child: &BTreeMap<OsString, OsString>) -> Result<(), Failure> {
    let inner = Machine::load(&Flags::default(), &|name| {
        child.get(OsStr::new(name)).cloned()
    })
    .map_err(|e| not_ci(format!("the child's machine profile: {e}")))?;
    let absolute_paths = "name it by an absolute path in the machine profile";
    if inner.lock.path != outer.lock.path {
        return Err(not_ci(format!(
            "the machine test lock is {} for the child but {} here: {absolute_paths}",
            inner.lock.path.display(),
            outer.lock.path.display()
        )));
    }
    // A profile's or a required lock is never created by its taker (the
    // kernel lock), and the taker refuses a directory, a symlink or a
    // linked file: the inner check would fail after its build.
    if outer.lock.configured_path || outer.lock.required {
        let outer_ids = outer.lock.identities().map_err(|e| {
            not_ci(format!(
                "the machine test lock {}: {e}; a configured lock is provisioned as one regular file per slot, never made by its taker",
                outer.lock.path.display()
            ))
        })?;
        if inner.lock.identities().ok().as_ref() != Some(&outer_ids) {
            return Err(not_ci("the machine test lock changed while it was read"));
        }
    }
    if inner.oracle_node.value != outer.oracle_node.value
        || inner.oracle_cli.value != outer.oracle_cli.value
    {
        return Err(not_ci(format!(
            "the child resolves another 0.6.0 oracle: {absolute_paths}"
        )));
    }
    Ok(())
}

/// [`Seed::new`] claims the name. Resolve /tmp first because it's a symlink
/// on macOS and the peer map walk refuses symlinks anywhere in HOME.
fn seed_name(tmp: &Path) -> Result<PathBuf, Failure> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let tmp = tmp
        .canonicalize()
        .map_err(|e| not_ci(format!("resolving {}: {e}", tmp.display())))?;
    let pid = std::process::id();
    for _ in 0..64 {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = tmp.join(format!("mci.{pid:x}{n}"));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(stop(
        exit::WRITE,
        format!("no free seed name under {}", tmp.display()),
    ))
}

/// The child's fresh HOME and CARGO_HOME (step 9), removed on drop:
/// `home/.gitconfig` with CI's identity and `user.useConfigOnly` (on
/// macOS git otherwise makes one up from the account and host name), and
/// `cargo/` linking only the caller's download caches. The caller's Cargo
/// config, credentials and installed programs stay out.
#[derive(Debug)]
pub(super) struct Seed {
    pub(super) base: PathBuf,
}

impl Seed {
    pub(super) fn new(base: &Path, cargo_home: Option<&Path>) -> std::io::Result<Seed> {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new().mode(0o700).create(base)?;
        let seed = Seed {
            base: base.to_owned(),
        };
        std::fs::create_dir(base.join("home"))?;
        seed_git_config(&base.join("home/.gitconfig"))?;
        std::fs::create_dir(base.join("cargo"))?;
        if let Some(cargo_home) = cargo_home {
            for cache in CARGO_CACHES {
                let source = cargo_home.join(cache);
                if std::fs::symlink_metadata(&source).is_ok() {
                    std::os::unix::fs::symlink(&source, base.join("cargo").join(cache))?;
                }
            }
        }
        Ok(seed)
    }
}

impl Drop for Seed {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_dir_all(&self.base) {
            eprintln!("warning: couldn't remove {}: {e}", self.base.display());
        }
    }
}
