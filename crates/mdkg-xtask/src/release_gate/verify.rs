use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use super::{
    CANDIDATE, CASE_MCP, CASE_PIN, CASE_TREE, GateError, Receipt, hash_file, identity, is_role,
    parse_required, receipt,
};
use crate::leaks::LeakError;
use crate::leaks::rules::is_hex;

/// The receipt's own consistency: hashes and ids well formed, roles once
/// each with a candidate, cases once each, every case `pass` and naming a
/// recorded role.
fn consistent(receipt: &Receipt, expected: &str) -> Result<(), GateError> {
    let invalid = |why: String| GateError::Invalid(why);
    if receipt.head != expected {
        return Err(GateError::HeadMismatch {
            what: "the receipt's head",
            expected: expected.into(),
            found: receipt.head.clone(),
        });
    }
    if !is_hex(&receipt.rules_sha256, 64) {
        return Err(invalid("rules_sha256 isn't 64 lowercase hex digits".into()));
    }
    let candidate = receipt
        .binaries
        .iter()
        .find(|b| b.role == CANDIDATE)
        .ok_or_else(|| invalid("no candidate binary".into()))?;
    let mut roles = BTreeSet::new();
    for b in &receipt.binaries {
        if !is_role(&b.role) || !roles.insert(b.role.as_str()) {
            return Err(invalid(format!(
                "binary role {:?} is malformed or repeated",
                b.role
            )));
        }
        if !is_hex(&b.sha256, 64) || !identity::is_commit(&b.commit) || b.version.is_empty() {
            return Err(invalid(format!(
                "binary {}: malformed sha256, commit or version",
                b.role
            )));
        }
        if !Path::new(&b.path).is_absolute() {
            return Err(invalid(format!(
                "binary {}: its path isn't absolute",
                b.role
            )));
        }
        if b.commit != expected {
            return Err(GateError::HeadMismatch {
                what: "a recorded binary commit",
                expected: expected.into(),
                found: b.commit.clone(),
            });
        }
        if b.version != candidate.version {
            return Err(invalid(format!(
                "binary {}: version differs from the candidate",
                b.role
            )));
        }
    }
    if receipt.cases.is_empty() {
        return Err(invalid("no cases".into()));
    }
    let mut ids = BTreeSet::new();
    for case in &receipt.cases {
        if !ids.insert(case.id.as_str()) {
            return Err(GateError::DuplicateCase(case.id.clone()));
        }
        if matches!(case.id.as_str(), CASE_TREE | CASE_MCP | CASE_PIN)
            && case.binary_role != CANDIDATE
        {
            return Err(invalid(format!(
                "case {} must name the candidate role",
                case.id
            )));
        }
        if !roles.contains(case.binary_role.as_str()) {
            return Err(invalid(format!(
                "case {} names unrecorded role {:?}",
                case.id, case.binary_role
            )));
        }
    }
    if let Some(case) = receipt.cases.iter().find(|c| c.status != "pass") {
        return Err(GateError::CaseFailed {
            id: case.id.clone(),
            status: case.status.clone(),
        });
    }
    Ok(())
}

/// `release-gate verify` (see the module's docs); `path` is the PATH the
/// recorded binaries' `--version` runs get. Verification executes these
/// paths under the trusted-alpha model. With `rules`, that file must
/// be the one the receipt records (its SHA-256).
pub fn verify(
    file: &Path,
    expected: &str,
    required: &[String],
    rules: Option<&Path>,
    path: &OsStr,
    timeout: Duration,
) -> Result<Receipt, GateError> {
    if !identity::is_commit(expected) {
        return Err(GateError::Usage(format!(
            "--expected-head {expected:?} isn't a full commit id"
        )));
    }
    let required = parse_required(required)?;
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(
            std::fs::File::open(file)
                .map_err(|e| GateError::Invalid(format!("{}: {e}", file.display())))?,
            receipt::MAX_RECEIPT as u64 + 1,
        ),
        &mut bytes,
    )
    .map_err(|e| GateError::Invalid(format!("{}: {e}", file.display())))?;
    let receipt = receipt::parse(&bytes)?;
    consistent(&receipt, expected)?;
    if let Some(rules) = rules {
        let found = hash_file(rules)
            .map_err(|e| GateError::Rules(LeakError::Rules(format!("{}: {e}", rules.display()))))?;
        if found != receipt.rules_sha256 {
            return Err(GateError::RulesMismatch {
                expected: receipt.rules_sha256.clone(),
                found,
            });
        }
    } else {
        eprintln!("warning: --rules was omitted; the receipt's rules digest was not verified");
    }
    for id in &required {
        if !receipt.cases.iter().any(|c| &c.id == id) {
            return Err(GateError::CaseMissing(id.clone()));
        }
    }
    for b in &receipt.binaries {
        let changed = |why: String| GateError::BinaryChanged {
            role: b.role.clone(),
            why,
        };
        let sha = hash_file(Path::new(&b.path)).map_err(|e| changed(format!("{}: {e}", b.path)))?;
        if sha != b.sha256 {
            return Err(changed(format!(
                "{} now hashes to {sha}, not the recorded {}",
                b.path, b.sha256
            )));
        }
        let now = identity::of(Path::new(&b.path), path, timeout).map_err(changed)?;
        let after =
            hash_file(Path::new(&b.path)).map_err(|e| changed(format!("{}: {e}", b.path)))?;
        if after != sha {
            return Err(changed(format!("{} changed during --version", b.path)));
        }
        if (now.version.as_str(), now.commit.as_str()) != (b.version.as_str(), b.commit.as_str()) {
            return Err(changed(format!(
                "--version now reports {} at {}, not the recorded {} at {}",
                now.version, now.commit, b.version, b.commit
            )));
        }
    }
    Ok(receipt)
}
