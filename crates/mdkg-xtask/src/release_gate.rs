//! `xtask release-gate`: the single-host pre-release gate and its
//! versioned evidence, the host receipt `mdkg.release-gate.host.v1`
//! ([`receipt`]).
//!
//! `release-gate check --rules <file> --tree <E checkout> --bin
//! candidate=<path> --out <receipt.json>`:
//!
//! 1. the tree is a clean committed checkout, its HEAD `E`
//!    (`mdkg_git::committed::verify`);
//! 2. the rules file and each binary are hashed;
//! 3. each binary's `--version` is a clean build of `E` at the version
//!    the tree's `crates/mdkg-cli/Cargo.toml` gives ([`identity`]);
//! 4. `leaks.tree`: the leak scan of `E`'s committed tree; `leaks.mcp`:
//!    of the candidate's MCP `initialize` and `tools/list` answers (never
//!    `--tree-only`) and of every `--bin` binary's bytes, each finding
//!    naming its binary as `<role>=<path>`;
//! 5. `pin.identity`: the candidate's checkout-mode `context pin` probe
//!    ([`pin`]);
//! 6. the tree and binaries are checked unchanged, and the receipt is
//!    written whole. Any failure writes nothing.
//!
//! `release-gate verify --receipt <file> --expected-head <E>
//! --required-cases <ids>` parses the receipt strictly, requires `head ==
//! E`, every case `pass` (no duplicate ids) and every required case
//! present, and rehashes each recorded binary and rechecks its identity.
//! With `--rules <file>` it also requires the receipt to record that rules
//! file, so a receipt made with weaker rules doesn't pass; `check` removes
//! any receipt at `--out` before it starts, so a failed run leaves none.
//!
//! Known limit (single host): binaries are hashed, then run, by path, and
//! rehashed at the end; a swap undone between two reads isn't seen.
//!
//! `--probe-timeout-secs` sets the per-process timeout for a run. `check`
//! records the value it used as `probe_timeout_secs` in its host receipt.

pub mod identity;
pub mod pin;
pub mod receipt;
mod verify;

pub use verify::verify;

use std::ffi::OsStr;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::leaks::tree::sha256_hex;
use crate::leaks::{self, LeakError};
use receipt::{Binary, Case, Receipt, SCHEMA};

/// The case ids `check` records.
pub const CASE_TREE: &str = "leaks.tree";
pub const CASE_MCP: &str = "leaks.mcp";
pub const CASE_PIN: &str = "pin.identity";
/// The role every gate needs.
pub const CANDIDATE: &str = "candidate";
/// Supported timeout values at the CLI and in host receipts.
const PROBE_TIMEOUT_RANGE: RangeInclusive<u64> = 1..=3600;
/// Allows time for macOS to assess a binary on its first exec.
pub const DEFAULT_PROBE_TIMEOUT_SECS: ProbeTimeoutSecs =
    ProbeTimeoutSecs::new(30).expect("default probe timeout is in range");

/// A supported per-process probe bound, in whole seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct ProbeTimeoutSecs(u64);

impl ProbeTimeoutSecs {
    const fn new(seconds: u64) -> Option<Self> {
        if seconds >= *PROBE_TIMEOUT_RANGE.start() && seconds <= *PROBE_TIMEOUT_RANGE.end() {
            Some(Self(seconds))
        } else {
            None
        }
    }

    pub fn duration(self) -> Duration {
        Duration::from_secs(self.0)
    }
}

#[derive(Debug)]
pub struct InvalidProbeTimeout;

impl std::fmt::Display for InvalidProbeTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "expected an integer number of seconds in {PROBE_TIMEOUT_RANGE:?}"
        )
    }
}

impl std::error::Error for InvalidProbeTimeout {}

impl TryFrom<u64> for ProbeTimeoutSecs {
    type Error = InvalidProbeTimeout;

    fn try_from(seconds: u64) -> Result<Self, Self::Error> {
        Self::new(seconds).ok_or(InvalidProbeTimeout)
    }
}

impl From<ProbeTimeoutSecs> for u64 {
    fn from(timeout: ProbeTimeoutSecs) -> Self {
        timeout.0
    }
}

impl std::str::FromStr for ProbeTimeoutSecs {
    type Err = InvalidProbeTimeout;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::try_from(value.parse::<u64>().map_err(|_| InvalidProbeTimeout)?)
    }
}

impl std::fmt::Display for ProbeTimeoutSecs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// Why a gate failed, each with a stable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    /// A malformed argument.
    Usage(String),
    /// The tree isn't a clean committed checkout, or changed during the run.
    Unclean(String),
    /// The rules file is unreadable or invalid.
    Rules(LeakError),
    /// A binary's `--version` isn't a clean build of `E` at its version.
    Identity { role: String, why: String },
    /// A leak case failed.
    Leaks {
        case: &'static str,
        error: LeakError,
    },
    /// The `pin.identity` probe failed.
    Pin(String),
    /// The receipt couldn't be written.
    Write(String),
    /// The receipt isn't a well-formed v1 receipt.
    Invalid(String),
    /// The receipt names another schema.
    Unsupported(String),
    /// A recorded head or binary commit isn't the expected `E`.
    HeadMismatch {
        what: &'static str,
        expected: String,
        found: String,
    },
    /// A recorded binary's bytes or identity changed since the receipt.
    BinaryChanged { role: String, why: String },
    /// A case's status isn't `pass`.
    CaseFailed { id: String, status: String },
    /// A required case is missing.
    CaseMissing(String),
    /// A case id appears twice.
    DuplicateCase(String),
    /// The rules file given to verify isn't the one the receipt records.
    RulesMismatch { expected: String, found: String },
}

impl GateError {
    pub fn code(&self) -> &'static str {
        match self {
            GateError::Usage(_) => "release_gate.usage",
            GateError::Unclean(_) => "release_gate.unclean_tree",
            GateError::Rules(_) => "release_gate.rules_invalid",
            GateError::Identity { .. } => "release_gate.identity_mismatch",
            GateError::Leaks { .. } => "release_gate.leak",
            GateError::Pin(_) => "release_gate.pin_failed",
            GateError::Write(_) => "release_gate.receipt_write",
            GateError::Invalid(_) => "release_gate.receipt_invalid",
            GateError::Unsupported(_) => "release_gate.schema_unsupported",
            GateError::HeadMismatch { .. } => "release_gate.head_mismatch",
            GateError::BinaryChanged { .. } => "release_gate.binary_changed",
            GateError::CaseFailed { .. } => "release_gate.case_failed",
            GateError::CaseMissing(_) => "release_gate.case_missing",
            GateError::DuplicateCase(_) => "release_gate.duplicate_case",
            GateError::RulesMismatch { .. } => "release_gate.rules_mismatch",
        }
    }
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = self.code();
        match self {
            GateError::Usage(why)
            | GateError::Unclean(why)
            | GateError::Pin(why)
            | GateError::Write(why)
            | GateError::Invalid(why) => write!(f, "{code}: {why}"),
            GateError::Rules(e) => write!(f, "{code}: {e}"),
            GateError::Identity { role, why } | GateError::BinaryChanged { role, why } => {
                write!(f, "{code}: {role}: {why}")
            }
            GateError::Leaks { case, error } => write!(f, "{code}: {case}: {error}"),
            GateError::Unsupported(schema) => {
                write!(f, "{code}: schema {schema:?}, not {SCHEMA:?}")
            }
            GateError::HeadMismatch {
                what,
                expected,
                found,
            } => {
                write!(f, "{code}: {what} is {found}, not the expected {expected}")
            }
            GateError::CaseFailed { id, status } => {
                write!(f, "{code}: {id} is {status:?}, not \"pass\"")
            }
            GateError::CaseMissing(id) => write!(f, "{code}: required case {id} is missing"),
            GateError::DuplicateCase(id) => write!(f, "{code}: case {id} appears twice"),
            GateError::RulesMismatch { expected, found } => write!(
                f,
                "{code}: the rules file hashes to {found}, the receipt records {expected}"
            ),
        }
    }
}

/// Whether `role` is a role name: a lowercase letter, then lowercase
/// letters, digits, `-` or `_`.
fn is_role(role: &str) -> bool {
    role.starts_with(|c: char| c.is_ascii_lowercase())
        && role
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// The `--bin <role>=<path>` specs: well formed, no role twice, and a
/// `candidate`.
pub fn parse_bins(specs: &[String]) -> Result<Vec<(String, PathBuf)>, GateError> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for spec in specs {
        let (role, path) = spec
            .split_once('=')
            .filter(|(role, path)| is_role(role) && !path.is_empty())
            .ok_or_else(|| GateError::Usage(format!("--bin {spec:?} isn't <role>=<path>")))?;
        if out.iter().any(|(r, _)| r == role) {
            return Err(GateError::Usage(format!("--bin names role {role} twice")));
        }
        out.push((role.to_owned(), PathBuf::from(path)));
    }
    if !out.iter().any(|(r, _)| r == CANDIDATE) {
        return Err(GateError::Usage(
            "--bin candidate=<path> is required".into(),
        ));
    }
    Ok(out)
}

/// The `--required-cases` ids, comma-separated and/or repeated: none
/// empty, at least one.
pub fn parse_required(values: &[String]) -> Result<Vec<String>, GateError> {
    let mut ids = Vec::new();
    for id in values.iter().flat_map(|v| v.split(',')) {
        if id.trim().is_empty() || id.trim() != id {
            return Err(GateError::Usage(format!(
                "--required-cases has an empty or padded id: {values:?}"
            )));
        }
        if !ids.iter().any(|i| i == id) {
            ids.push(id.to_owned());
        }
    }
    if ids.is_empty() {
        return Err(GateError::Usage("--required-cases names no case".into()));
    }
    Ok(ids)
}

fn hash_file(path: &Path) -> std::io::Result<String> {
    Ok(sha256_hex(&std::fs::read(path)?))
}

/// `release-gate check`'s inputs.
#[derive(Debug)]
pub struct CheckArgs<'a> {
    pub rules: &'a Path,
    pub tree: &'a Path,
    pub bins: &'a [String],
    pub out: &'a Path,
    pub probe_timeout_secs: ProbeTimeoutSecs,
}

/// Refuses an `--out` inside the tree or naming the rules file or a
/// binary: check removes `--out` first, and writes it last.
fn guard_out(args: &CheckArgs, roles: &[(String, PathBuf)]) -> Result<(), GateError> {
    let usage = |why: String| GateError::Usage(why);
    let name = args
        .out
        .file_name()
        .ok_or_else(|| usage(format!("--out {} names no file", args.out.display())))?;
    let parent = args
        .out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let out_meta = match std::fs::symlink_metadata(args.out) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(usage(format!(
                "--out {} is a symbolic link",
                args.out.display()
            )));
        }
        Ok(metadata) => Some(metadata),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(usage(format!("--out {}: {e}", args.out.display()))),
    };
    let unresolved = std::path::absolute(args.out).map_err(|e| usage(e.to_string()))?;
    let resolved = parent
        .canonicalize()
        .map_err(|e| usage(format!("--out's folder {}: {e}", parent.display())))?
        .join(name);
    let aliases = |input: &Path| [std::path::absolute(input).ok(), input.canonicalize().ok()];
    let outs = [&unresolved, &resolved];
    if aliases(args.tree)
        .iter()
        .flatten()
        .any(|tree| outs.iter().any(|out| out.starts_with(tree)))
        || out_meta
            .as_ref()
            .is_some_and(|meta| same_file(meta, args.tree))
    {
        return Err(usage(format!(
            "--out {} is inside --tree",
            args.out.display()
        )));
    }
    let inputs = std::iter::once(args.rules).chain(roles.iter().map(|(_, p)| p.as_path()));
    for input in inputs {
        if aliases(input)
            .iter()
            .flatten()
            .any(|alias| outs.contains(&alias))
            || out_meta.as_ref().is_some_and(|meta| same_file(meta, input))
        {
            return Err(usage(format!(
                "--out {} names an input",
                args.out.display()
            )));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn same_file(out: &std::fs::Metadata, input: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let id = |m: &std::fs::Metadata| (m.dev(), m.ino());
    [std::fs::symlink_metadata(input), std::fs::metadata(input)]
        .into_iter()
        .flatten()
        .any(|m| id(&m) == id(out))
}

#[cfg(not(unix))]
fn same_file(_out: &std::fs::Metadata, _input: &Path) -> bool {
    false
}

/// `release-gate check` (see the module's docs); `path` is the PATH its
/// children get. Returns the receipt it wrote.
pub fn check(args: &CheckArgs, path: &OsStr) -> Result<Receipt, GateError> {
    let timeout = args.probe_timeout_secs.duration();
    let roles = parse_bins(args.bins)?;
    guard_out(args, &roles)?;
    // A failed run must not leave an earlier passing receipt in place.
    match std::fs::remove_file(args.out) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(GateError::Write(format!("{}: {e}", args.out.display()))),
    }
    let unclean = |e: std::io::Error| GateError::Unclean(format!("{}: {e}", args.tree.display()));
    let head = mdkg_git::committed::verify(args.tree, None).map_err(unclean)?;
    let (rules, rules_sha256) = leaks::load(args.rules).map_err(GateError::Rules)?;
    let version = identity::workspace_version(args.tree).map_err(|why| GateError::Identity {
        role: "tree".into(),
        why,
    })?;
    let mut binaries = Vec::new();
    for (role, given) in roles {
        let bad = |why: String| GateError::Identity {
            role: role.clone(),
            why,
        };
        let canon = given
            .canonicalize()
            .map_err(|e| bad(format!("{}: {e}", given.display())))?;
        let sha256 = hash_file(&canon).map_err(|e| bad(format!("{}: {e}", canon.display())))?;
        let found = identity::of(&canon, path, timeout).map_err(bad)?;
        if found.commit != head {
            return Err(bad(format!(
                "built from {}, not the tree's {head}",
                found.commit
            )));
        }
        if found.version != version {
            return Err(bad(format!(
                "version {}, not the tree's {version}",
                found.version
            )));
        }
        binaries.push(Binary {
            role: role.clone(),
            path: canon.to_string_lossy().into_owned(),
            sha256,
            version: found.version,
            commit: found.commit,
        });
    }
    let candidate = binaries
        .iter()
        .find(|b| b.role == CANDIDATE)
        .map(|b| PathBuf::from(&b.path))
        .ok_or_else(|| GateError::Usage("no candidate".into()))?;
    leaks::scan_tree(&rules, args.tree, Some(&head)).map_err(|error| GateError::Leaks {
        case: CASE_TREE,
        error,
    })?;
    // Every recorded binary ships, so each one's bytes are scanned; only
    // the candidate's MCP answers are probed.
    let scanned: Vec<(&str, &Path)> = binaries
        .iter()
        .map(|b| (b.role.as_str(), Path::new(&b.path)))
        .collect();
    leaks::scan_gate_bins(&rules, &scanned, CANDIDATE, path, timeout).map_err(|error| {
        GateError::Leaks {
            case: CASE_MCP,
            error,
        }
    })?;
    pin::probe(&candidate, path, timeout).map_err(GateError::Pin)?;
    mdkg_git::committed::verify(args.tree, Some(&head)).map_err(unclean)?;
    for binary in &binaries {
        if hash_file(Path::new(&binary.path)).ok().as_deref() != Some(binary.sha256.as_str()) {
            return Err(GateError::BinaryChanged {
                role: binary.role.clone(),
                why: "its bytes changed during the gate".into(),
            });
        }
    }
    let case = |id: &str| Case {
        id: id.into(),
        status: "pass".into(),
        binary_role: CANDIDATE.into(),
    };
    let receipt = Receipt {
        schema: SCHEMA.into(),
        head,
        rules_sha256,
        probe_timeout_secs: Some(args.probe_timeout_secs),
        binaries,
        cases: vec![case(CASE_TREE), case(CASE_MCP), case(CASE_PIN)],
    };
    receipt::write(args.out, &receipt).map_err(GateError::Write)?;
    Ok(receipt)
}

#[cfg(test)]
mod tests;
