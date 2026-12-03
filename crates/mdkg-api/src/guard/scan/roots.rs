//! Package-scoped `#[path]` resolution against `guard.toml`'s `scan_roots`.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};

use super::{CargoMetadata, Sources, find, matching};

/// Each `#[path = ".."]` in `sources`' product code (alone or inside a
/// `cfg_attr`) whose file, taken from the declaring file's folder, is
/// outside its declaring package's `roots`: the declaring file, the line
/// and the path it names. Only one at the file's top level (outside every
/// brace) is resolved, lexically from the file's own folder, as rustc
/// resolves it there. One inside braces (an inline module, a macro body, a
/// function), and a value that isn't a plain string literal, count as
/// outside. `#[cfg(test)]` modules are already stripped from `sources.code`,
/// so test-only fixtures remain allowed.
pub(super) fn path_modules_outside(
    top: &Path,
    dirs: &BTreeSet<PathBuf>,
    metadata: &CargoMetadata,
    sources: &Sources,
) -> io::Result<Vec<(String, usize, String)>> {
    let member_dirs = metadata.member_dirs(top)?;
    let owner = |path: &Path| member_dirs.iter().find(|pkg| path.starts_with(pkg));
    // A member can declare a target located under another member, and two
    // members can name the same entry point. Check every declaring package.
    let mut targets: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for (member, target) in metadata.source_targets(top, None, false)? {
        targets.entry(target).or_default().push(top.join(member));
    }
    let mut out = Vec::new();
    for (rel, code) in &sources.code {
        let raw = sources.raw.get(rel).map_or(&code[..], |r| r.as_bytes());
        let decl_path = top.join(rel);
        let decl_owner = owner(&decl_path);
        let folder = decl_path.parent().unwrap_or(top);
        for (at, named) in path_attributes(code, raw) {
            // Inside braces (an inline module, however it's written or a
            // macro builds it, a function, an impl), rustc may take it from
            // another folder than the file's: counted outside, never read.
            let nested = brace_depth(&code[..at]) > 0;
            let inside = named
                .as_deref()
                .filter(|_| !nested)
                .and_then(|named| lexical(&folder.join(named)));
            let allowed = inside.is_some_and(|file| {
                dirs.iter().any(|dir| file.starts_with(dir))
                    && match targets.get(&decl_path) {
                        Some(packages) => packages.iter().all(|pkg| owner(&file) == Some(pkg)),
                        None => match decl_owner {
                            Some(pkg) => owner(&file) == Some(pkg),
                            None => dirs
                                .iter()
                                .any(|dir| decl_path.starts_with(dir) && file.starts_with(dir)),
                        },
                    }
            });
            if !allowed {
                let line = code[..at].iter().filter(|&&c| c == b'\n').count() + 1;
                out.push((rel.clone(), line, named.unwrap_or_else(|| "?".to_owned())));
            }
        }
    }
    Ok(out)
}

/// How many braces `code` (masked: comments and literals blanked) leaves
/// open.
fn brace_depth(code: &[u8]) -> usize {
    code.iter().fold(0usize, |depth, c| match c {
        b'{' => depth + 1,
        b'}' => depth.saturating_sub(1),
        _ => depth,
    })
}

/// Each attribute naming `path = ..` in `code` (masked): its offset, and
/// the string it gives, read from `raw`, when it's a plain literal.
fn path_attributes(code: &[u8], raw: &[u8]) -> Vec<(usize, Option<String>)> {
    let skip = |mut at: usize| {
        while code.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        at
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < code.len() {
        if code[i] != b'#' {
            i += 1;
            continue;
        }
        let mut open = skip(i + 1);
        if code.get(open) == Some(&b'!') {
            open = skip(open + 1);
        }
        if code.get(open) != Some(&b'[') {
            i += 1;
            continue;
        }
        let end = matching(code, open, b'[', b']');
        let attr = &code[open..end];
        for k in find(attr, "path", true) {
            let eq = skip(open + k + "path".len());
            if code.get(eq) != Some(&b'=') || code.get(eq + 1) == Some(&b'=') {
                continue;
            }
            let quote = skip(eq + 1);
            let named = (code.get(quote) == Some(&b'"'))
                .then(|| code[quote + 1..end].iter().position(|&c| c == b'"'))
                .flatten()
                .and_then(|len| raw.get(quote + 1..quote + 1 + len))
                .and_then(|text| decode_path(std::str::from_utf8(text).ok()?));
            out.push((i, named));
        }
        i = end;
    }
    out
}

/// Decode the contents of an ordinary Rust string before comparing components.
fn decode_path(literal: &str) -> Option<String> {
    let normalized = literal.replace("\r\n", "\n");
    let mut chars = normalized.chars().peekable();
    let mut path = String::with_capacity(literal.len());
    while let Some(c) = chars.next() {
        if c != '\\' {
            path.push(c);
            continue;
        }
        path.push(match chars.next()? {
            c @ ('\\' | '"' | '\'') => c,
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            '0' => '\0',
            'x' => {
                let hi = chars.next()?.to_digit(16)?;
                let lo = chars.next()?.to_digit(16)?;
                if hi > 7 {
                    return None;
                }
                char::from_u32(hi * 16 + lo)?
            }
            'u' => {
                if chars.next()? != '{' {
                    return None;
                }
                let mut value = chars.next()?.to_digit(16)?;
                let mut digits = 1;
                loop {
                    match chars.next()? {
                        '}' => break,
                        '_' => continue,
                        c if digits < 6 => {
                            value = value * 16 + c.to_digit(16)?;
                            digits += 1;
                        }
                        _ => return None,
                    }
                }
                char::from_u32(value)?
            }
            '\n' => {
                while chars
                    .next_if(|c| matches!(c, ' ' | '\t' | '\n' | '\r'))
                    .is_some()
                {}
                continue;
            }
            _ => return None,
        });
    }
    Some(path)
}

/// `path` with `.` and `..` resolved by name; None when `..` climbs past
/// its root.
fn lexical(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            part => out.push(part),
        }
    }
    Some(out)
}
