//! Binary-bytes leak scan: catches embedded host toolchain paths
//! (`/Users/<user>/.cargo`, `/home/<user>/.cargo`, `/Users/<user>/.rustup`,
//! `/home/<user>/.rustup`, Windows case/separator variants, and UTF-8
//! usernames) and any absolute path rules from the private rules file
//! inside a candidate executable.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;

use super::LeakError;
use super::rules::{Finding, Rules};

/// The largest binary file this scan reads (256 MiB).
pub const MAX_BINARY: usize = 256 << 20;

/// Built-in rule id for an embedded Cargo home path.
pub const RULE_EMBEDDED_CARGO: &str = "binary.embedded_cargo_path";
/// Built-in rule id for an embedded Rustup toolchain path.
pub const RULE_EMBEDDED_RUSTUP: &str = "binary.embedded_rustup_path";

const MIN_TEXT_RUN: usize = 10;

/// Reads `bin` (bounded by [`MAX_BINARY`]) and scans its printable UTF-8
/// strings for embedded host/toolchain paths and absolute path rules.
pub fn scan_file(rules: &Rules, bin: &Path) -> Result<Vec<Finding>, LeakError> {
    let surface = format!("{} (binary)", bin.display());
    let mut bytes = Vec::new();
    std::fs::File::open(bin)
        .and_then(|f| f.take(MAX_BINARY as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| LeakError::Unreadable {
            surface: surface.clone(),
            why: e.to_string(),
        })?;
    if bytes.len() > MAX_BINARY {
        return Err(LeakError::Unreadable {
            surface,
            why: format!("over {MAX_BINARY} bytes"),
        });
    }
    Ok(scan_bytes(rules, &surface, &bytes))
}

/// Scans `bytes`'s printable UTF-8 runs for embedded host/toolchain paths
/// and any absolute-path rules (patterns starting with `/`) in `rules`.
pub fn scan_bytes(rules: &Rules, surface: &str, bytes: &[u8]) -> Vec<Finding> {
    let path_rules: Vec<_> = rules
        .rules
        .iter()
        .filter(|rule| rule.pattern.starts_with('/'))
        .collect();
    let min_rule_len = path_rules
        .iter()
        .map(|rule| rule.pattern.len())
        .min()
        .unwrap_or(usize::MAX);
    let min_scan_len = MIN_TEXT_RUN.min(min_rule_len);
    let mut found = BTreeSet::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && !is_text_byte(bytes[i]) {
            i += 1;
        }
        let start = i;
        while i < bytes.len() && is_text_byte(bytes[i]) {
            i += 1;
        }
        if i - start < min_scan_len {
            continue;
        }
        for chunk in bytes[start..i].utf8_chunks() {
            let run = chunk.valid();
            if run.len() < min_scan_len {
                continue;
            }
            if run.len() >= MIN_TEXT_RUN {
                if has_embedded_toolchain_path(run, ".cargo") {
                    found.insert(Finding {
                        surface: surface.to_owned(),
                        line: 1,
                        rule: RULE_EMBEDDED_CARGO.to_owned(),
                    });
                }
                if has_embedded_toolchain_path(run, ".rustup") {
                    found.insert(Finding {
                        surface: surface.to_owned(),
                        line: 1,
                        rule: RULE_EMBEDDED_RUSTUP.to_owned(),
                    });
                }
            }
            if !path_rules.is_empty() && run.contains('/') {
                let mut lower: Option<String> = None;
                for rule in &path_rules {
                    let hay = if rule.case_insensitive {
                        lower.get_or_insert_with(|| run.to_ascii_lowercase())
                    } else {
                        run
                    };
                    if !rule.spans(hay).is_empty() {
                        found.insert(Finding {
                            surface: surface.to_owned(),
                            line: 1,
                            rule: rule.id.clone(),
                        });
                    }
                }
            }
        }
    }
    found.into_iter().collect()
}

fn is_text_byte(b: u8) -> bool {
    (0x20..=0x7e).contains(&b) || b >= 0x80
}

fn is_sep(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// Whether `run` contains `<sep>(Users|home)<sep><utf8-user><sep><dotdir>`
/// (supporting Windows case variants on `Users` and `<dotdir>`, mixed `/` and
/// `\`, and UTF-8 usernames), with `<dotdir>` bounded by `/`, `\`, or end.
fn has_embedded_toolchain_path(run: &str, dotdir: &str) -> bool {
    let bytes = run.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if !is_sep(b) {
            continue;
        }
        let after_first_sep = &run[idx + 1..];
        let after_root = if after_first_sep.len() >= 6
            && after_first_sep.is_char_boundary(5)
            && after_first_sep[..5].eq_ignore_ascii_case("users")
            && is_sep(after_first_sep.as_bytes()[5])
        {
            &after_first_sep[6..]
        } else if b == b'/' && after_first_sep.len() >= 5 && after_first_sep.starts_with("home/") {
            &after_first_sep[5..]
        } else {
            continue;
        };
        let user_len: usize = after_root
            .chars()
            .take_while(|&c| !matches!(c, '/' | '\\' | '"') && !c.is_control())
            .map(char::len_utf8)
            .sum();
        if user_len == 0 || after_root[..user_len].trim().is_empty() {
            continue;
        }
        let after_user = &after_root[user_len..];
        let Some(&next_sep) = after_user.as_bytes().first() else {
            continue;
        };
        if !is_sep(next_sep) {
            continue;
        }
        let after_user_sep = &after_user[1..];
        if after_user_sep.len() >= dotdir.len()
            && after_user_sep.is_char_boundary(dotdir.len())
            && after_user_sep[..dotdir.len()].eq_ignore_ascii_case(dotdir)
        {
            let tail = &after_user_sep[dotdir.len()..];
            if tail.is_empty() || tail.starts_with('/') || tail.starts_with('\\') {
                return true;
            }
        }
    }
    false
}
