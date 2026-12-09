//! Public-export content policy checks for this repository:
//!
//! - **Home folders** (`/Users/<name>`, `/home/<name>/`, excluding the two
//!   placeholders `/home/linuxbrew/` and `/Users/u`) and **personal email
//!   addresses** (`@(?:gmail|icloud|outlook|yahoo|hotmail|proton)\.(?:com|me)`)
//!   in any judged file or symlink target; email addresses inside closed
//!   license blocks of `THIRD_PARTY_NOTICES.md` are excluded.
//! - **Markdown local links** in `.md`/`.markdown` files: every local link
//!   must resolve to a shipped file inside the export (excluding node-id
//!   handles in conformance fixture records), and ambiguous Markdown is
//!   refused for review ([`super::markdown`]).
//! - **Internal node IDs** in shipped manifests, schemas, specs, CI, scripts,
//!   build scripts and command docs, except the single allowed example
//!   `` (`task-4`) `` under `schemas/`, which must match at least once.
//! - **Opaque and pinned binary files**: every file must be valid UTF-8 with
//!   no NUL byte unless its exact relative path is pinned in the supplied pin
//!   map and its SHA-256 matches (as a regular file). An absent pin map is
//!   treated as empty, refusing every opaque file.
//!
//! Findings omit raw broken link destinations and redact home folders and
//! personal email addresses before formatting.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Read as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use mdkg_session::install::at::{self, Folder, Kind};
use rustix::fs::{Mode, OFlags};

use super::markdown::{self, starts, word};
use crate::leaks::tree::{MAX_FILE, sha256_hex};

const PLACEHOLDERS: [&str; 2] = ["/home/linuxbrew/", "/Users/u"];
const ALLOWED_PREFIX: &str = "schemas/";
const ALLOWED_TEXT: &str = "(`task-4`)";
const NOTICES: &str = "THIRD_PARTY_NOTICES.md";
const REDACTED: &str = "[redacted]";
const MAIL_HOSTS: [&str; 6] = ["gmail", "icloud", "outlook", "yahoo", "hotmail", "proton"];
const ID_KINDS: &[&str] = &[
    "rule",
    "prd",
    "edd",
    "dec",
    "prop",
    "goal",
    "loop",
    "epic",
    "feat",
    "task",
    "bug",
    "spike",
    "chk",
    "checkpoint",
    "test",
    "archive",
    "manifest",
    "spec",
    "work",
    "work_order",
    "receipt",
    "feedback",
    "dispute",
    "proposal",
];

/// Every public-export content finding at `root`: empty when it passes.
///
/// Opaque/non-UTF-8/NUL files are always refused unless their exact relative
/// path is present in `pinned` and its SHA-256 matches (as a regular file).
/// Passing `None` treats the pin map as empty.
pub fn findings(root: &Path, pinned: Option<&BTreeMap<String, String>>) -> Vec<String> {
    let base = match std::fs::canonicalize(root) {
        Ok(base) => base,
        Err(e) => return vec![redact_finding(format!("{}: {e}", root.display()))],
    };
    let top = match open_root(&base) {
        Ok(top) => top,
        Err(e) => return vec![redact_finding(format!("{}: {e}", root.display()))],
    };
    let empty = BTreeMap::new();
    let mut scan = Scan {
        pinned: pinned.unwrap_or(&empty),
        found: Vec::new(),
        allowed_used: false,
        files: BTreeSet::new(),
        links: BTreeMap::new(),
        pending_links: Vec::new(),
    };
    scan.walk(&top, &[]);
    scan.resolve_markdown_links();
    if !scan.allowed_used {
        scan.report(format!(
            "{ALLOWED_PREFIX}: allowed id text {ALLOWED_TEXT} matched nothing; remove the entry"
        ));
    }
    scan.found.into_iter().map(redact_finding).collect()
}

/// Checks the public-export content policy at `root`: `Ok(())` when clean,
/// `Err` listing up to ten findings when refused.
pub fn check(root: &Path, pinned: Option<&BTreeMap<String, String>>) -> Result<(), String> {
    let found = findings(root, pinned);
    match found.len() {
        0 => Ok(()),
        n => Err(format!(
            "{n} export policy finding(s): {}{}",
            found
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("; "),
            if n > 10 { "; …" } else { "" }
        )),
    }
}

/// Runs the public-export content policy check and, when `rules` is supplied,
/// the strict private leak check (including pinned binaries, tar ownership and
/// unused-allow refusal).
pub fn check_with_rules(root: &Path, rules: Option<&crate::leaks::Rules>) -> Result<(), String> {
    check(root, rules.map(|r| &r.fixtures))?;
    if let Some(rules) = rules {
        crate::leaks::scan_folder_strict(rules, root).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn open_root(canon: &Path) -> std::io::Result<Folder> {
    let fd = rustix::fs::open(
        canon,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    Ok(Folder {
        fd,
        rel: PathBuf::new(),
    })
}

struct PendingLink {
    rel: String,
    parent: Vec<String>,
    line: usize,
    target: String,
}

struct Scan<'a> {
    pinned: &'a BTreeMap<String, String>,
    found: Vec<String>,
    allowed_used: bool,
    /// Every shipped regular file's relative path segments, collected strictly
    /// through the FD-relative walk (never containing `.git`).
    files: BTreeSet<Vec<String>>,
    /// Every symlink's relative path segments -> raw target (from `readlinkat`).
    links: BTreeMap<Vec<String>, String>,
    /// Markdown local links collected during the walk and resolved against
    /// `files` and `links` once the FD-relative inventory is complete.
    pending_links: Vec<PendingLink>,
}

impl Scan<'_> {
    fn report(&mut self, message: String) {
        self.found.push(message);
    }

    fn is_pinned(&self, rel: &str) -> Option<&str> {
        self.pinned.get(rel).map(String::as_str)
    }

    fn walk(&mut self, folder: &Folder, dir: &[String]) {
        let listed = match at::entries(folder) {
            Ok(listed) => listed,
            Err(e) => {
                self.report(format!("{}: {e}", dir.join("/")));
                return;
            }
        };
        for (name, kind) in listed {
            if kind == Kind::Dir && name == ".git" {
                continue;
            }
            let name_str = String::from_utf8_lossy(name.as_bytes()).into_owned();
            let mut segs = dir.to_vec();
            segs.push(name_str);
            let rel = segs.join("/");
            match kind {
                Kind::Dir => {
                    if self.is_pinned(&rel).is_some() {
                        self.report(format!("{rel}: pinned binary must be a regular file"));
                        continue;
                    }
                    match at::child(folder, &name) {
                        Ok(child) => self.walk(&child, &segs),
                        Err(e) => self.report(format!("{rel}: {e}")),
                    }
                }
                Kind::Link => {
                    if self.is_pinned(&rel).is_some() {
                        self.report(format!("{rel}: pinned binary must be a regular file"));
                    }
                    match rustix::fs::readlinkat(&folder.fd, &name, Vec::new()) {
                        Ok(target) => {
                            let target = String::from_utf8_lossy(target.as_bytes()).into_owned();
                            let chars: Vec<char> = target.chars().collect();
                            for (_, _, class) in leak_spans(&rel, &chars) {
                                self.report(format!("{rel} (link): {class}"));
                            }
                            self.links.insert(segs, target);
                        }
                        Err(e) => self.report(format!("{rel}: {e}")),
                    }
                }
                Kind::File => {
                    self.files.insert(segs);
                    self.file(folder, &name, dir, &rel);
                }
                Kind::Other => {
                    if self.is_pinned(&rel).is_some() {
                        self.report(format!("{rel}: pinned binary must be a regular file"));
                    } else {
                        self.report(format!("{rel}: not a regular file, folder or link"));
                    }
                }
            }
        }
    }

    fn file(&mut self, folder: &Folder, name: &std::ffi::OsStr, parent: &[String], rel: &str) {
        let mut data = Vec::new();
        let read = at::open_file(&folder.fd, name)
            .and_then(|f| f.take(MAX_FILE as u64 + 1).read_to_end(&mut data));
        if let Err(e) = read {
            self.report(format!("{rel}: {e}"));
            return;
        }
        if data.len() > MAX_FILE {
            self.report(format!("{rel}: over {MAX_FILE} bytes"));
            return;
        }
        let Some(strict) = self.judged(rel, &data) else {
            return;
        };
        let text: Vec<char> = strict.chars().collect();
        // Char index of every `\n`: a position's line is one more than the
        // newlines before it, found by binary search instead of a rescan.
        let newlines: Vec<usize> = (0..text.len()).filter(|&i| text[i] == '\n').collect();
        let line = |pos: usize| newlines.partition_point(|&i| i < pos) + 1;
        let lower = rel.to_lowercase();
        if lower.ends_with(".md") || lower.ends_with(".markdown") {
            match markdown::links(&text) {
                Ok(links) => {
                    for (target, pos) in links {
                        self.pending_links.push(PendingLink {
                            rel: rel.to_owned(),
                            parent: parent.to_vec(),
                            line: line(pos),
                            target: target.into_iter().collect(),
                        });
                    }
                }
                Err(review) => self.report(format!(
                    "{rel}:{}: Markdown needs review: {}",
                    line(review.pos),
                    review.reason
                )),
            }
        }
        for (at, _, class) in leak_spans(rel, &text) {
            self.report(format!("{rel}:{}: {class}", line(at)));
        }
        if provenance_path(rel) {
            self.check_provenance_ids(rel, &text, &line);
        }
    }

    fn resolve_markdown_links(&mut self) {
        let pending = std::mem::take(&mut self.pending_links);
        for link in pending {
            if self.broken(&link.rel, &link.parent, &link.target) {
                self.report(format!(
                    "{}:{}: broken local link; target must be a shipped file",
                    link.rel, link.line
                ));
            }
        }
    }

    fn judged<'d>(&mut self, rel: &str, data: &'d [u8]) -> Option<&'d str> {
        if let Some(sha) = self.is_pinned(rel) {
            if sha256_hex(data) != sha {
                self.report(format!("{rel}: pinned binary does not match its SHA-256"));
            }
            return None;
        }
        match std::str::from_utf8(data) {
            Ok(text) if !text.contains('\0') => Some(text),
            _ => {
                self.report(format!(
                    "{rel}: binary or non-UTF-8 file requires an exact export exception"
                ));
                None
            }
        }
    }

    fn check_provenance_ids(&mut self, rel: &str, text: &[char], line: &impl Fn(usize) -> usize) {
        let mut scanned = text.to_vec();
        let allowed: Vec<char> = ALLOWED_TEXT.chars().collect();
        if rel.starts_with(ALLOWED_PREFIX) {
            let mut i = 0;
            while i + allowed.len() <= scanned.len() {
                if scanned[i..i + allowed.len()] == allowed[..] {
                    self.allowed_used = true;
                    scanned[i..i + allowed.len()].fill(' ');
                    i += allowed.len();
                } else {
                    i += 1;
                }
            }
        }
        for (pos, id) in ids(&scanned) {
            self.report(format!(
                "{rel}:{}: internal id {id}; say it in public words",
                line(pos)
            ));
        }
    }

    /// Whether `target`, a link in the Markdown file `rel`, is a local link
    /// that fails to resolve to a shipped file in the FD-walked inventory.
    fn broken(&self, rel: &str, parent: &[String], target: &str) -> bool {
        if conformance_record(rel) && is_id(target) {
            return false;
        }
        let Some(path) = local_path(target) else {
            return true;
        };
        let Some(path) = path else {
            return false;
        };
        let path = unquote(&path);
        if path.contains('\0') {
            return true;
        }
        !resolve_in_inventory(parent, &path, &self.files, &self.links)
    }
}

/// Resolves `target_path` relative to `parent` strictly in memory against the
/// FD-walked inventory (`files` and `links`). Rejects root escapes (`..`),
/// `.git` components, absolute symlink targets, and symlink loops (>40 hops).
fn resolve_in_inventory(
    parent: &[String],
    target_path: &str,
    files: &BTreeSet<Vec<String>>,
    links: &BTreeMap<Vec<String>, String>,
) -> bool {
    if target_path.starts_with('/') {
        return false;
    }
    let mut cur: Vec<String> = parent.to_vec();
    let mut todo: VecDeque<String> = target_path.split('/').map(str::to_owned).collect();
    let mut hops = 0usize;
    while let Some(part) = todo.pop_front() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if cur.pop().is_none() {
                return false;
            }
            continue;
        }
        if part == ".git" {
            return false;
        }
        cur.push(part);
        if let Some(link_target) = links.get(&cur) {
            if hops >= 40 || link_target.starts_with('/') || link_target.contains('\0') {
                return false;
            }
            hops += 1;
            cur.pop();
            for piece in link_target.split('/').rev() {
                todo.push_front(piece.to_owned());
            }
        }
    }
    !cur.is_empty() && files.contains(&cur)
}

fn redact_finding(text: String) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut spans = leak_spans("", &chars);
    if spans.is_empty() {
        return text;
    }
    spans.sort_unstable();
    let mut out = String::new();
    let mut kept = 0;
    for (from, to, _) in spans {
        if from >= kept {
            out.extend(&chars[kept..from]);
            out.push_str(REDACTED);
        }
        kept = kept.max(to);
    }
    out.extend(&chars[kept..]);
    out
}

/// Home folders and personal email addresses in `text` for the file at `rel`.
pub(crate) fn leak_spans(rel: &str, text: &[char]) -> Vec<(usize, usize, &'static str)> {
    let mut found = Vec::new();
    for (prefix, slash) in [("/Users/", false), ("/home/", true)] {
        let mut i = 0;
        while i < text.len() {
            if !starts(text, i, prefix) {
                i += 1;
                continue;
            }
            let at = i + prefix.len();
            let class = |c: char| {
                c.is_ascii_lowercase()
                    || c.is_ascii_digit()
                    || matches!(c, '_' | '-')
                    || (!slash && c == '.')
            };
            let first = text.get(at).is_some_and(char::is_ascii_lowercase);
            let run = text[at.min(text.len())..]
                .iter()
                .skip(1)
                .take_while(|c| class(**c))
                .count();
            let mut end = at + 1 + run;
            let hit = first && run >= 1 && (!slash || text.get(end) == Some(&'/'));
            if hit {
                end += usize::from(slash);
                if !PLACEHOLDERS
                    .iter()
                    .any(|p| text[i..end].iter().copied().eq(p.chars()))
                {
                    found.push((i, end, "personal home folder"));
                }
                i = end;
            } else {
                i += 1;
            }
        }
    }
    let emails = match rel == NOTICES {
        true => blank_licenses(text),
        false => text.to_vec(),
    };
    for (from, to) in personal_emails(&emails) {
        found.push((from, to, "personal email address"));
    }
    found
}

/// `[A-Za-z0-9._%+-]+@(?:gmail|...|proton)\.(?:com|me)`.
fn personal_emails(text: &[char]) -> Vec<(usize, usize)> {
    let local = |c: char| c.is_ascii_alphanumeric() || "._%+-".contains(c);
    let mut found = Vec::new();
    let mut taken = 0;
    for at in (0..text.len()).filter(|i| text[*i] == '@') {
        let mut from = at;
        while from > taken && local(text[from - 1]) {
            from -= 1;
        }
        if from == at {
            continue;
        }
        let end = MAIL_HOSTS.iter().find_map(|host| {
            let dot = at + 1 + host.len();
            (starts(text, at + 1, host) && text.get(dot) == Some(&'.'))
                .then(|| ["com", "me"].iter().find(|tld| starts(text, dot + 1, tld)))
                .flatten()
                .map(|tld| dot + 1 + tld.len())
        });
        if let Some(end) = end {
            found.push((from, end));
            taken = end;
        }
    }
    found
}

/// `THIRD_PARTY_NOTICES.md` with each closed license block blanked when its
/// envelope starts a Markdown block of its own (not inside a fence or comment).
fn blank_licenses(text: &[char]) -> Vec<char> {
    let starts_at: BTreeSet<usize> = markdown::blocks(text)
        .map(|blocks| {
            blocks
                .iter()
                .flatten()
                .filter(|(_, line)| starts(line, 0, "<a id=\"notice-"))
                .map(|(at, _)| *at)
                .collect()
        })
        .unwrap_or_default();
    let mut out = text.to_vec();
    let mut p = 0;
    while p < text.len() {
        let line_start = p == 0 || text[p - 1] == '\n';
        match line_start.then(|| license(text, p)).flatten() {
            Some((body, end)) => {
                if starts_at.contains(&p) {
                    for c in &mut out[body..end - 4] {
                        if *c != '\n' {
                            *c = ' ';
                        }
                    }
                }
                p = end;
            }
            None => p += 1,
        }
    }
    out
}

/// The notices envelope at `p`: where its body starts, and its end (past the closing fence).
fn license(t: &[char], p: usize) -> Option<(usize, usize)> {
    let mut i = p;
    let expect = |i: &mut usize, s: &str| starts(t, *i, s).then(|| *i += s.chars().count());
    expect(&mut i, "<a id=\"notice-")?;
    let key: Vec<char> = t.get(i..i + 12)?.to_vec();
    if !key
        .iter()
        .all(|c| c.is_ascii_digit() || ('a'..='f').contains(c))
    {
        return None;
    }
    i += 12;
    let key: String = key.into_iter().collect();
    expect(&mut i, "\"></a>\n### ")?;
    expect(&mut i, &key)?;
    expect(&mut i, ": ")?;
    let rest = |i: usize| t[i..].iter().take_while(|c| **c != '\n').count();
    let n = rest(i);
    if n == 0 {
        return None;
    }
    i += n;
    expect(&mut i, "\n\nCarried by: ")?;
    let n = rest(i);
    if n < 2 || t[i + n - 1] != '.' {
        return None;
    }
    i += n;
    expect(&mut i, "\n\n```text\n")?;
    let body = i;
    // Stop at the very first closing fence that Markdown's fence parser
    // recognizes (0..=3 leading spaces, >=3 backticks), and accept the notice
    // exemption only when that first closing fence matches the exact generated
    // unindented format ("```\n").
    let fence_mark = ['`', '`', '`'];
    let mut pos = body;
    while pos < t.len() {
        let line_end = markdown::next_line_end(t, pos);
        let line = &t[pos..line_end];
        if markdown::closes_fence(line, &fence_mark) {
            let exact_generated = line.len() == 4 && starts(t, pos, "```\n");
            return exact_generated.then_some((body, line_end));
        }
        pos = line_end;
    }
    None
}

/// The paths whose node IDs are internal provenance a reader would see.
fn provenance_path(rel: &str) -> bool {
    if rel.contains('\n') {
        return false;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let crate_file = |name: &str| {
        parts.len() == 3 && parts[0] == "crates" && !parts[1].is_empty() && parts[2] == name
    };
    ["schemas/", "spec/", ".github/", "scripts/"]
        .iter()
        .any(|p| rel.starts_with(p))
        || matches!(
            rel,
            "Cargo.toml" | "dist-workspace.toml" | "pyproject.toml" | "docs/commands.md"
        )
        || crate_file("Cargo.toml")
        || crate_file("build.rs")
}

/// `conformance/(?:v07/)?cases/[^/]+/\.mdkg/(?:work|design)/[^/]+\.md`.
fn conformance_record(rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let parts = match parts.as_slice() {
        ["conformance", "v07", rest @ ..] | ["conformance", rest @ ..] => rest,
        _ => return false,
    };
    matches!(parts, ["cases", case, ".mdkg", "work" | "design", file]
        if !case.is_empty() && file.len() > 3 && file.ends_with(".md"))
}

/// The node ID at `i` (a kind, `-`, a number or a UUID, bounded by non-word
/// characters): its end offset.
fn id_at(s: &[char], i: usize) -> Option<usize> {
    if i > 0 && word(s[i - 1]) {
        return None;
    }
    ID_KINDS.iter().find_map(|kind| {
        let dash = i + kind.len();
        if !starts(s, i, kind) || s.get(dash) != Some(&'-') {
            return None;
        }
        let at = dash + 1;
        let bounded = |end: usize| !s.get(end).is_some_and(|c| word(*c));
        let digits = s[at.min(s.len())..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        if digits > 0 && bounded(at + digits) {
            return Some(at + digits);
        }
        let mut j = at;
        for (n, group) in [8, 4, 4, 4, 12].iter().enumerate() {
            if n > 0 {
                if s.get(j) != Some(&'-') {
                    return None;
                }
                j += 1;
            }
            let hex = s[j.min(s.len())..]
                .iter()
                .take(*group)
                .take_while(|c| c.is_ascii_digit() || ('a'..='f').contains(*c))
                .count();
            if hex != *group {
                return None;
            }
            j += group;
        }
        bounded(j).then_some(j)
    })
}

/// Every node ID in `s`, left to right: where, and the ID.
fn ids(s: &[char]) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    let mut i = 0;
    while i < s.len() {
        match id_at(s, i) {
            Some(end) => {
                found.push((i, s[i..end].iter().collect()));
                i = end;
            }
            None => i += 1,
        }
    }
    found
}

fn is_id(target: &str) -> bool {
    let s: Vec<char> = target.chars().collect();
    id_at(&s, 0) == Some(s.len())
}

/// A link target's local path, as `urlsplit` reads it: `Some(None)` for a
/// link with a scheme, a host or no path (not a file link), `None` for one
/// `urlsplit` refuses.
fn local_path(target: &str) -> Option<Option<String>> {
    let url: String = target
        .trim_start_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
        .collect();
    let mut url = url.as_str();
    if let Some(i) = url.find(':')
        && i > 0
        && url.as_bytes()[0].is_ascii_alphabetic()
        && url[..i]
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
    {
        return Some(None);
    }
    if let Some(rest) = url.strip_prefix("//") {
        let delim = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let netloc = &rest[..delim];
        if netloc.contains('[') != netloc.contains(']') {
            return None;
        }
        if !netloc.is_empty() {
            return Some(None);
        }
        url = &rest[delim..];
    }
    let url = url.split('#').next().unwrap_or("");
    let path = url.split('?').next().unwrap_or("");
    Some((!path.is_empty()).then(|| path.to_owned()))
}

/// `urllib.parse.unquote`: `%XX` decoded, then read as UTF-8 with replacement.
pub(crate) fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (
                b.get(i + 1).and_then(|c| hex(*c)),
                b.get(i + 2).and_then(|c| hex(*c)),
            )
        {
            out.push(u8::try_from(h * 16 + l).unwrap_or(0));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    fn leaks(rel: &str, text: &[char]) -> Vec<String> {
        leak_spans(rel, text)
            .into_iter()
            .map(|(from, to, _)| text[from..to].iter().take(60).collect())
            .collect()
    }

    #[test]
    fn ids_homes_and_addresses_match_policy_patterns() {
        let id = |s: &str| {
            ids(&chars(s))
                .into_iter()
                .map(|(_, i)| i)
                .collect::<Vec<_>>()
        };
        assert_eq!(id("see task-12, and edd-3."), ["task-12", "edd-3"]);
        assert_eq!(
            id("task-0192f3a4-0000-7000-8000-00000000a001"),
            ["task-0192f3a4-0000-7000-8000-00000000a001"]
        );
        assert!(id("subtask-1 task-1a task_1 task-").is_empty());
        assert_eq!(id("x work_order-5"), ["work_order-5"]);
        let leak = |s: &str| leaks("a.md", &chars(s));
        let home_dir = format!("/{}/alice", "Users");
        let home = format!("{home_dir}/x");
        assert_eq!(leak(&home), [home_dir]);
        assert!(leak("/Users/u /home/linuxbrew/bin /Users/A /home/x/").is_empty());
        let runner_dir = format!("/{}/runner/", "home");
        let runner = format!("{runner_dir}work");
        assert_eq!(leak(&runner), [runner_dir]);
        let mail_addr = format!("some.one@{}.com", "gmail");
        let mail = format!("me at {mail_addr}");
        assert_eq!(leak(&mail), [mail_addr]);
        assert!(leak("a@example.com").is_empty());
    }

    #[test]
    fn urls_split_as_expected() {
        assert_eq!(local_path("https://x.y/z"), Some(None));
        assert_eq!(local_path("mailto:a"), Some(None));
        assert_eq!(local_path("#top"), Some(None));
        assert_eq!(local_path("//host/x"), Some(None));
        assert_eq!(local_path("//[bad/x"), None);
        assert_eq!(local_path("a/b.md#x?y"), Some(Some("a/b.md".into())));
        assert_eq!(local_path("1a:b"), Some(Some("1a:b".into())));
        assert_eq!(unquote("my%20guide%2Emd%zz"), "my guide.md%zz");
    }
}
