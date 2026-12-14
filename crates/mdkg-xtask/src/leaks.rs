//! `xtask leaks`: the private leak check, over a tree and over an
//! MCP `tools/list` corpus, with the rules in the private rules file
//! (`scripts/export-private-rules.toml`, never exported; see [`rules`]).
//!
//! `xtask leaks --rules <file> --tree <dir> (--bin <path> | --corpus
//! <file> | --tree-only)` scans the tree ([`tree`]) and then, with
//! `--bin`, the corpus `<bin> mcp` answers ([`mcp::from_bin`]), or with
//! `--corpus`, a corpus file. `--tree-only` is for `xtask check`'s public
//! export step alone (`check_public_export`, which runs before any build),
//! never for `release-gate`; the corpus of the built `mdkg` is scanned in
//! `xtask check`'s test phase instead, with the rules file HEAD holds
//! (`check::scan_built_mdkg`).

pub mod binary;
pub mod mcp;
pub mod rules;
pub mod tar_check;
pub mod tree;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use rules::{Finding, Rules};

/// Why a leak check failed, each with a stable code. None of them carries
/// matched text: a finding names its rule, surface and line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeakError {
    /// The rules file is missing, unreadable or malformed.
    Rules(String),
    /// A file or folder couldn't be read as the scan reads it.
    Unreadable { surface: String, why: String },
    /// A symbolic link, a submodule or another special entry.
    Special { path: String, what: &'static str },
    /// A file that isn't UTF-8 and that the rules don't pin.
    Unpinned { path: String },
    /// A pinned binary fixture whose bytes don't match its pin.
    FixtureMismatch { path: String },
    /// The MCP corpus couldn't be gathered, or isn't a server's answers.
    Corpus(String),
    /// An `[[allow]]` exception matched nothing in a full export scan.
    StaleAllow { path: String },
    /// Matches no exception allows.
    Found(Vec<Finding>),
}

impl LeakError {
    pub fn code(&self) -> &'static str {
        match self {
            LeakError::Rules(_) => "leaks.rules_invalid",
            LeakError::Unreadable { .. } => "leaks.unreadable",
            LeakError::Special { .. } => "leaks.special_file",
            LeakError::Unpinned { .. } => "leaks.unpinned_binary",
            LeakError::FixtureMismatch { .. } => "leaks.fixture_mismatch",
            LeakError::Corpus(_) => "leaks.corpus_invalid",
            LeakError::StaleAllow { .. } => "leaks.stale_allow",
            LeakError::Found(_) => "leaks.found",
        }
    }
}

impl std::fmt::Display for LeakError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = self.code();
        match self {
            LeakError::Rules(why) | LeakError::Corpus(why) => write!(f, "{code}: {why}"),
            LeakError::Unreadable { surface, why } => write!(f, "{code}: {surface}: {why}"),
            LeakError::Special { path, what } => write!(f, "{code}: {path} is {what}"),
            LeakError::Unpinned { path } => {
                write!(
                    f,
                    "{code}: {path} isn't UTF-8 and no [[binary_fixture]] pins it"
                )
            }
            LeakError::FixtureMismatch { path } => {
                write!(f, "{code}: {path} doesn't match its pinned sha256")
            }
            LeakError::StaleAllow { path } => {
                write!(
                    f,
                    "{code}: {path}: allowed exception matched nothing; review the exception"
                )
            }
            LeakError::Found(found) => {
                write!(f, "{code}: {} leak(s)", found.len())?;
                for finding in found {
                    write!(f, "\n  {finding}")?;
                }
                Ok(())
            }
        }
    }
}

/// The PATH the leak check's and the release gate's children get: the
/// caller's, less any folder in the checkout `root`.
pub fn child_path(root: &Path) -> OsString {
    crate::env::trusted_path(root, &crate::check::var_os("PATH").unwrap_or_default())
}

/// The largest rules file the check reads (1 MiB).
pub const MAX_RULES_BYTES: usize = 1 << 20;

/// Reads and parses the rules file, and hashes its bytes. Refuses symbolic
/// links, non-regular files (such as FIFOs or folders), and files over
/// [`MAX_RULES_BYTES`] without blocking.
pub fn load(file: &Path) -> Result<(Rules, String), LeakError> {
    let bytes = read_rules_file(file, MAX_RULES_BYTES)?;
    parse_bytes(&file.display().to_string(), &bytes)
}

fn read_rules_file(file: &Path, cap: usize) -> Result<Vec<u8>, LeakError> {
    use rustix::fs::{CWD, FileType, Mode, OFlags};
    use std::io::Read as _;

    let shown = file.display();
    let flags =
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC;
    let fd = match rustix::fs::openat(CWD, file, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => {
            return Err(LeakError::Rules(format!("{shown}: is a symbolic link")));
        }
        Err(e) => return Err(LeakError::Rules(format!("{shown}: {e}"))),
    };
    let stat = rustix::fs::fstat(&fd).map_err(|e| LeakError::Rules(format!("{shown}: {e}")))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(LeakError::Rules(format!("{shown}: not a regular file")));
    }
    let cap_u64 = cap as u64;
    if u64::try_from(stat.st_size).unwrap_or(u64::MAX) > cap_u64 {
        return Err(LeakError::Rules(format!("{shown}: over {cap} bytes")));
    }
    let mut bytes = Vec::new();
    std::fs::File::from(fd)
        .take(cap_u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| LeakError::Rules(format!("{shown}: {e}")))?;
    if bytes.len() > cap {
        return Err(LeakError::Rules(format!("{shown}: over {cap} bytes")));
    }
    Ok(bytes)
}

/// Parses the rules file's bytes (`name` says where they came from), and
/// hashes them.
pub fn parse_bytes(name: &str, bytes: &[u8]) -> Result<(Rules, String), LeakError> {
    let text =
        std::str::from_utf8(bytes).map_err(|_| LeakError::Rules(format!("{name}: not UTF-8")))?;
    let rules = rules::parse(text).map_err(|e| LeakError::Rules(format!("{name}: {e}")))?;
    Ok((rules, tree::sha256_hex(bytes)))
}

fn found(findings: Vec<Finding>) -> Result<(), LeakError> {
    if findings.is_empty() {
        Ok(())
    } else {
        Err(LeakError::Found(findings))
    }
}

/// The tree scan alone, failing on any finding.
pub fn scan_tree(rules: &Rules, tree: &Path, head: Option<&str>) -> Result<(), LeakError> {
    found(tree::scan(rules, tree, head)?)
}

/// A corpus scan, failing on any finding. `surface` names the corpus.
pub fn scan_corpus(rules: &Rules, surface: &str, corpus: &str) -> Result<(), LeakError> {
    found(corpus_findings(
        rules,
        surface,
        &mcp::parse(corpus.to_owned())?,
    ))
}

fn corpus_findings(rules: &Rules, surface: &str, corpus: &mcp::Corpus) -> Vec<Finding> {
    let mut findings = rules.scan(surface, None, &corpus.raw);
    for (line, value) in &corpus.messages {
        scan_strings(value, &mut |text| {
            findings.extend(
                rules
                    .scan(surface, None, text)
                    .into_iter()
                    .map(|mut finding| {
                        // Decoding a JSON escape can insert newlines within a string.
                        finding.line = *line;
                        finding
                    }),
            );
        });
    }
    findings.sort();
    findings.dedup();
    findings
}

fn scan_strings(value: &serde_json::Value, scan: &mut impl FnMut(&str)) {
    use serde_json::Value;
    match value {
        Value::String(text) => scan(text),
        Value::Array(items) => items.iter().for_each(|item| scan_strings(item, scan)),
        Value::Object(fields) => {
            for (key, value) in fields {
                scan(key);
                scan_strings(value, scan);
            }
        }
        _ => {}
    }
}

/// `check_public_export`'s scan: the plain folder export-public.sh wrote,
/// walked as a folder whatever it holds, with no corpus (no binary is
/// built yet).
pub fn scan_tree_only(
    rules: &Rules,
    tree: &Path,
) -> Result<std::collections::BTreeSet<Vec<u8>>, LeakError> {
    let (findings, paths) = tree::scan_folder(rules, tree)?;
    found(findings)?;
    Ok(paths)
}

/// Strict full-export folder scan: like [`scan_tree_only`], and also fails
/// with [`LeakError::StaleAllow`] when any `[[allow]]` entry matched nothing.
pub fn scan_folder_strict(
    rules: &Rules,
    tree: &Path,
) -> Result<std::collections::BTreeSet<Vec<u8>>, LeakError> {
    let scan = tree::scan_folder_with_allows(rules, tree)?;
    found(scan.findings)?;
    if let Some(path) = scan.stale_allows.into_iter().next() {
        return Err(LeakError::StaleAllow { path });
    }
    Ok(scan.paths)
}

/// The surface name of a binary's MCP answers.
pub const MCP_SURFACE: &str = "mcp initialize+tools/list";

/// The binary's MCP corpus alone, scanned (used by `xtask check` on its
/// unremapped debug build).
pub fn scan_mcp(
    rules: &Rules,
    bin: &Path,
    path: &OsStr,
    timeout: Duration,
) -> Result<(), LeakError> {
    let corpus = mcp::from_bin(bin, path, timeout)?;
    found(corpus_findings(
        rules,
        &format!("{} {MCP_SURFACE}", bin.display()),
        &corpus,
    ))
}

/// `release-gate check`'s binary scans, failing on any finding: the MCP
/// answers of the binary whose role is `mcp_role`, and every binary's
/// bytes. Each surface names the binary's `--bin` role as `<role>=<path>`.
pub fn scan_gate_bins(
    rules: &Rules,
    bins: &[(&str, &Path)],
    mcp_role: &str,
    path: &OsStr,
    timeout: Duration,
) -> Result<(), LeakError> {
    let mut findings = Vec::new();
    for &(role, bin) in bins {
        let named = format!("{role}={}", bin.display());
        if role == mcp_role {
            let corpus = mcp::from_bin(bin, path, timeout)?;
            findings.extend(corpus_findings(
                rules,
                &format!("{named} {MCP_SURFACE}"),
                &corpus,
            ));
        }
        findings.extend(binary::scan_file_as(
            rules,
            bin,
            format!("{named} (binary)"),
        )?);
    }
    found(findings)
}

/// What `xtask leaks` scans besides the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Extra {
    Bin(PathBuf),
    Corpus(PathBuf),
    TreeOnly,
}

/// `xtask leaks`: the tree, then the corpus. Every failure is typed.
pub fn run(
    rules: &Path,
    tree: &Path,
    extra: &Extra,
    path: &OsStr,
    timeout: Duration,
) -> Result<(), LeakError> {
    let (rules, _) = load(rules)?;
    let mut findings = tree::scan(&rules, tree, None)?;
    match extra {
        Extra::Bin(bin) => {
            let corpus = mcp::from_bin(bin, path, timeout)?;
            findings.extend(corpus_findings(
                &rules,
                &format!("{} {MCP_SURFACE}", bin.display()),
                &corpus,
            ));
            findings.extend(binary::scan_file(&rules, bin)?);
        }
        Extra::Corpus(file) => {
            let corpus = mcp::from_file(file)?;
            findings.extend(corpus_findings(
                &rules,
                &file.display().to_string(),
                &corpus,
            ));
        }
        Extra::TreeOnly => {}
    }
    found(findings)
}

/// The private export tools at a commit: the exporter, its policy and the
/// rules file.
pub const EXPORT_TOOLS: [&str; 3] = [
    "scripts/export-public.sh",
    "scripts/export-public.policy",
    "scripts/export-private-rules.toml",
];

/// Which checkout `xtask check` runs in, by which of [`EXPORT_TOOLS`] its
/// HEAD holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    /// None: a public checkout, with nothing private to scan.
    Public,
    /// All three: the private checkout, whose export of HEAD is written
    /// and scanned, and whose built `mdkg` has its MCP corpus scanned.
    Private,
}

/// The mode for `(exporter, policy, rules)` at HEAD; any other set than
/// none or all is an error.
pub fn export_mode(exporter: bool, policy: bool, rules: bool) -> Result<ExportMode, String> {
    match (exporter, policy, rules) {
        (false, false, false) => Ok(ExportMode::Public),
        (true, true, true) => Ok(ExportMode::Private),
        _ => Err("incomplete public export tools at HEAD".into()),
    }
}

#[cfg(test)]
mod tests;
