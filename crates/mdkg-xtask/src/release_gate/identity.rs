//! A binary's identity: what its `--version` reports, read strictly in the
//! grammar `build.rs` writes and `scripts/release-identity.py` accepts:
//! `mdkg <version> (commit <40 or 64 hex>, built <date>[<no-FIDO2 note>])`.
//! An unknown commit or a dirty flag doesn't fit it, so it's refused.

use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

use mdkg_session::bounded::run_bounded;

use crate::leaks::rules::is_hex;

/// The note build.rs adds to a build without FIDO2, as written.
const NO_FIDO2: &str = "; no FIDO2 in this build: use a build for glibc Linux or macOS \
     (a gnu release archive, Homebrew, or cargo install there)";

/// A binary's version and the clean commit it was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub version: String,
    pub commit: String,
}

/// Whether `s` is a full commit id: 40 or 64 lowercase hex digits.
pub fn is_commit(s: &str) -> bool {
    is_hex(s, 40) || is_hex(s, 64)
}

/// Parses one `--version` line.
pub fn parse(line: &str) -> Result<Identity, String> {
    let odd = || format!("{line:?} doesn't fit build.rs's version line grammar");
    let rest = line.strip_prefix("mdkg ").ok_or_else(odd)?;
    let (version, rest) = rest.split_once(" (commit ").ok_or_else(odd)?;
    if version.is_empty() || version.contains(char::is_whitespace) {
        return Err(odd());
    }
    let (commit, rest) = rest.split_once(", built ").ok_or_else(odd)?;
    if commit.contains("dirty") {
        return Err(format!("a dirty build: {line:?}"));
    }
    if commit == "unknown" {
        return Err(format!("its commit is unknown: {line:?}"));
    }
    if !is_commit(commit) {
        return Err(odd());
    }
    let rest = rest.strip_suffix(')').ok_or_else(odd)?;
    let built = rest.strip_suffix(NO_FIDO2).unwrap_or(rest);
    if !utc_timestamp(built) {
        return Err(odd());
    }
    Ok(Identity {
        version: version.to_owned(),
        commit: commit.to_owned(),
    })
}

/// The build emits UTC with seconds and no fractional part or offset.
fn utc_timestamp(built: &str) -> bool {
    let [
        y1,
        y2,
        y3,
        y4,
        b'-',
        m1,
        m2,
        b'-',
        d1,
        d2,
        b'T',
        h1,
        h2,
        b':',
        n1,
        n2,
        b':',
        s1,
        s2,
        b'Z',
    ] = *built.as_bytes()
    else {
        return false;
    };
    let digits = [y1, y2, y3, y4, m1, m2, d1, d2, h1, h2, n1, n2, s1, s2];
    if !digits.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let pair = |a, b| u16::from(a - b'0') * 10 + u16::from(b - b'0');
    let year = pair(y1, y2) * 100 + pair(y3, y4);
    let days = match pair(m1, m2) {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        _ => return false,
    };
    (1..=days).contains(&pair(d1, d2))
        && pair(h1, h2) < 24
        && pair(n1, n2) < 60
        && pair(s1, s2) < 60
}

/// Runs `<bin> --version` in its own folder, with only PATH in its
/// environment (no `GIT_*` or `MDKG_*`), and parses the one line it prints.
pub fn of(bin: &Path, path: &OsStr, timeout: Duration) -> Result<Identity, String> {
    let mut command = crate::check::command(bin);
    command.arg("--version").env_clear().env("PATH", path);
    if let Some(dir) = bin.parent() {
        command.current_dir(dir);
    }
    let out = run_bounded(&mut command, None, 4 << 10, timeout)
        .map_err(|e| format!("{} --version: {e}", bin.display()))?;
    if !out.status.success() {
        return Err(format!("{} --version exited {}", bin.display(), out.status));
    }
    let text = String::from_utf8(out.stdout)
        .map_err(|_| format!("{} --version printed non-UTF-8", bin.display()))?;
    let line = text.strip_suffix('\n').unwrap_or(&text);
    if line.contains('\n') {
        return Err(format!(
            "{} --version printed more than one line",
            bin.display()
        ));
    }
    parse(line)
}

/// The version `<tree>/crates/mdkg-cli/Cargo.toml` gives the `mdkg`
/// package: its own, or the workspace's when it inherits it.
pub fn workspace_version(tree: &Path) -> Result<String, String> {
    let read = |rel: &str| -> Result<toml_edit::DocumentMut, String> {
        let text = std::fs::read_to_string(tree.join(rel)).map_err(|e| format!("{rel}: {e}"))?;
        text.parse().map_err(|e| format!("{rel}: {e}"))
    };
    let package = read("crates/mdkg-cli/Cargo.toml")?;
    let version = package
        .get("package")
        .and_then(|p| p.get("version"))
        .ok_or("crates/mdkg-cli/Cargo.toml: no package version")?;
    if let Some(v) = version.as_str() {
        return Ok(v.to_owned());
    }
    if version.get("workspace").and_then(toml_edit::Item::as_bool) != Some(true) {
        return Err("crates/mdkg-cli/Cargo.toml: package.version isn't a string".into());
    }
    read("Cargo.toml")?
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(toml_edit::Item::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "Cargo.toml: no workspace.package.version".into())
}
