//! The guard's Rust scan: where product code starts a process, waits on
//! a timer or reads the process table, by file and by the function each
//! site sits in. Product code is every `.rs` file under the configured
//! packages' `src` directories (by default, `crates/*/src`), or under
//! guard.toml's `scan_roots` when it names them, less test code: `#[cfg(test)]` items, the files a `#[cfg(test)] mod
//! name;` declares, and the files guard.toml's `tests` globs match.
//! Comments, string literals and `use` items don't count.
//!
//! A site is a path, matched as whole words: a call or a function value
//! (`.map(thread::sleep)`) alike. A `use` that renames the item or its
//! module, or brings it in bare (`use std::process::Command as Process;`,
//! `use std::thread as worker;`, `use std::thread::sleep;`), makes its
//! new name a site in that file too, except in a binding or field-name
//! position (`name:`, `let name`, a pattern) and in a function that binds
//! that name itself, where it means the binding's value. The scan reads
//! text, not types: an item reached through a macro, or through a
//! re-export under another module's name, isn't seen.
//!
//! A timer kind also finds deadlines ([`Kind::deadlines`]): `Instant::now()`
//! with a duration added, `+` or `.checked_add(`, with space, comments or
//! line breaks between any of its tokens, and a `let` binding of
//! `Instant::now()` that the function binding it adds a duration to, up to
//! the name's first reassignment or `+=` and outside nested functions and
//! closures taking a parameter of that name. A deadline from any other
//! value (a parameter, a field, an earlier deadline) isn't seen: whoever
//! made that value from the clock is.
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use mdkg_format::glob::Glob;

use super::{CargoMetadata, repository_file, repository_path};

mod exec;
mod roots;

/// What one ratchet looks for.
#[derive(Debug)]
pub struct Kind {
    /// Paths matched as whole words (no identifier character on either
    /// side), anywhere in code.
    pub paths: &'static [&'static str],
    /// Items a `use` can bring in under a name of their own: the module
    /// (a word or a two-segment path), the item, and what follows the
    /// name at a site (`::new` for a constructor, nothing for a function).
    pub imports: &'static [(&'static str, &'static str, &'static str)],
    /// Methods whose definition is itself a site, counted under its own
    /// name, unless its body is just `None`: a subscription source's
    /// `look_within` asks for a timed look, though the timed wait it asks
    /// for runs in the subscription. Only a method (one taking `self`)
    /// counts: a free function of that name only computes a duration.
    pub defs: &'static [&'static str],
    /// Whether a deadline made from the clock is a site ([`deadlines`]):
    /// a timed wait for whatever the deadline is given to.
    pub deadlines: bool,
    /// A string literal that is itself a site, by its contents (a program
    /// to run, a path to read). None for a kind found in code alone.
    pub literal: Option<fn(&str) -> bool>,
    /// Whether POSIX spawn and exec calls are sites. Exec includes
    /// [`EXEC_CALLS`] and std's `CommandExt::exec` ([`exec`]).
    pub exec: bool,
}

/// The exec calls' names: libc's (`execv`, `execve`, `execvp`, `execvP`,
/// `execvpe`, `execl`, `execle`, `execlp`, `execlpe`, `exect`, `fexecve`,
/// `execveat`, every exec export of the pinned libc), which cover nix's
/// `unistd` and rustix's `runtime` ones. Each name is a site after any
/// `::` (whatever module or crate path leads to it, space and comments
/// allowed) and alone, and so is a name a `use` of one binds ([`exec`]):
/// the names are exec-specific, so any path to one is read as an exec,
/// which fails closed.
pub const EXEC_CALLS: &[&str] = &[
    "execv", "execve", "execvp", "execvP", "execvpe", "execl", "execle", "execlp", "execlpe",
    "exect", "fexecve", "execveat",
];

// Module rows also generate the canonical qualified paths when no
// import renames the module, so both spawn classes use this table alone.
const POSIX_SPAWN_IMPORTS: &[(&str, &str, &str)] = &[
    ("libc", "posix_spawn", ""),
    ("libc", "posix_spawnp", ""),
    ("libc", "libc", "::posix_spawn"),
    ("libc", "libc", "::posix_spawnp"),
    ("nix", "nix", "::spawn::posix_spawn"),
    ("nix", "nix", "::spawn::posix_spawnp"),
    ("nix::spawn", "posix_spawn", ""),
    ("nix::spawn", "posix_spawnp", ""),
    ("nix::spawn", "nix::spawn", "::posix_spawn"),
    ("nix::spawn", "nix::spawn", "::posix_spawnp"),
];

/// A process start: std's and tokio's `Command::new`, libc's and nix's
/// `posix_spawn` and `posix_spawnp`, an exec ([`Kind::exec`]), and a call
/// through a shared runner that starts one: the git runner's constructors (under
/// the module name `git` or `mdkg_git`, or a `use` rename of it), the
/// launcher git's `git_plain` and the mail client's `call_bounded`. A runner's own
/// helpers that call it count inside the runner's crate only where they
/// name it as a path.
pub const SPAWN: Kind = Kind {
    paths: &[
        "Command::new",
        "git::command",
        "git::common_command",
        "git::bare_command",
        "git::user_config_command",
        "git::network_command",
        "git::config_command",
        "mdkg_git::command",
        "mdkg_git::common_command",
        "mdkg_git::bare_command",
        "mdkg_git::user_config_command",
        "mdkg_git::network_command",
        "mdkg_git::config_command",
        "git_plain",
        "call_bounded",
    ],
    imports: &[
        ("process", "Command", "::new"),
        ("mdkg_git", "command", ""),
        ("mdkg_git", "common_command", ""),
        ("mdkg_git", "bare_command", ""),
        ("mdkg_git", "user_config_command", ""),
        ("mdkg_git", "network_command", ""),
        ("mdkg_git", "config_command", ""),
        ("git", "git", "::command"),
        ("git", "git", "::common_command"),
        ("git", "git", "::bare_command"),
        ("git", "git", "::user_config_command"),
        ("git", "git", "::network_command"),
        ("git", "git", "::config_command"),
        ("mdkg_git", "mdkg_git", "::command"),
        ("mdkg_git", "mdkg_git", "::common_command"),
        ("mdkg_git", "mdkg_git", "::bare_command"),
        ("mdkg_git", "mdkg_git", "::user_config_command"),
        ("mdkg_git", "mdkg_git", "::network_command"),
        ("mdkg_git", "mdkg_git", "::config_command"),
    ],
    defs: &[],
    deadlines: false,
    literal: None,
    exec: true,
};

/// A raw process start: std's and tokio's `Command::new`, libc's and nix's
/// `posix_spawn` and `posix_spawnp` (including `use` renames), or an exec
/// ([`Kind::exec`]). The one-spawner rule allows these only in the spawner
/// files guard.toml names.
pub const RAW_SPAWN: Kind = Kind {
    paths: &["Command::new"],
    imports: &[("process", "Command", "::new")],
    defs: &[],
    deadlines: false,
    literal: None,
    exec: true,
};

/// A timed wait: a sleep, a timed receive, a timed park or condvar wait,
/// an async timer or timeout (`tokio::time::timeout` and `timeout_at`
/// bound a future by a timer), a subscription source's timed look, or a
/// deadline made from the clock (`Instant::now() + d`), which whatever
/// it's given to waits until.
pub const TIMER: Kind = Kind {
    paths: &[
        "thread::sleep",
        "recv_timeout",
        "park_timeout",
        "wait_timeout",
        "wait_timeout_while",
        "time::sleep",
        "time::interval",
        "time::timeout",
        "time::timeout_at",
        "sleep_until",
    ],
    imports: &[
        ("thread", "sleep", ""),
        ("time", "sleep", ""),
        ("time", "interval", ""),
        ("time", "timeout", ""),
        ("time", "timeout_at", ""),
        // A renamed module: `use std::thread as worker;`, then
        // `worker::sleep`.
        ("thread", "thread", "::sleep"),
        ("time", "time", "::sleep"),
        ("time", "time", "::interval"),
        ("time", "time", "::timeout"),
        ("time", "time", "::timeout_at"),
    ],
    defs: &["look_within"],
    deadlines: true,
    literal: None,
    exec: false,
};

/// A read of the process table: running `ps`, `pgrep` or `pkill` (a
/// literal naming the program, alone or as a path, absolute or
/// relative); a literal naming `/proc` or a path under it, other than
/// `/proc/self/` (this process) and `/proc/sys/` (kernel settings);
/// libproc's process calls; the `procfs` crate and `sysinfo`'s process
/// lists; and sysctl's process reads (`KERN_PROC`, `KERN_PROCARGS2`, or
/// a literal starting `kern.proc`). A `use` renaming one makes its new name a site
/// too. The kernel learns of sessions from events and the pids it
/// recorded, never by crawling processes.
pub const PROCESS: Kind = Kind {
    paths: &[
        "KERN_PROC",
        "KERN_PROCARGS2",
        "pidinfo",
        "pidpath",
        "pids_by_type",
        "listpids",
        "listpidinfo",
        "proc_pidinfo",
        "proc_pidpath",
        "proc_listpids",
        "proc_listallpids",
        "procfs",
        "all_processes",
        "refresh_processes",
        "refresh_processes_specifics",
        "System::new_all",
    ],
    imports: &[
        ("libproc", "pidinfo", ""),
        ("libproc", "pidpath", ""),
        ("libproc", "pids_by_type", ""),
        ("libproc", "listpids", ""),
        ("libproc", "listpidinfo", ""),
        ("libproc", "proc_pidinfo", ""),
        ("libproc", "proc_pidpath", ""),
        ("libproc", "proc_listpids", ""),
        ("libproc", "proc_listallpids", ""),
        ("libc", "KERN_PROC", ""),
        ("libc", "KERN_PROCARGS2", ""),
        ("libc", "proc_pidinfo", ""),
        ("libc", "proc_listpids", ""),
        ("libc", "proc_listallpids", ""),
        ("procfs", "all_processes", ""),
        ("procfs", "Process", "::new"),
        ("sysinfo", "System", "::new_all"),
    ],
    defs: &[],
    deadlines: false,
    literal: Some(process_literal),
    exec: false,
};

/// A build path compiled into a binary: `file!()` (spaced or renamed by
/// a `use` too), or a literal naming
/// `OUT_DIR` or `CARGO_MANIFEST_DIR` (as `env!`, `option_env!` or
/// `concat!(env!(..))` read them). Each bakes the builder's folders into
/// every binary that links the crate, and rustc's `--remap-path-prefix`
/// rewrites neither an `env!` value nor a `concat!` of one (OUTDIR,
/// 2026-11-17: a release bundle refused a binary naming mdkg's
/// `target/release/build/..`).
pub const BUILD_PATH: Kind = Kind {
    paths: &["file!"],
    imports: &[("std", "file", "!"), ("core", "file", "!")],
    defs: &[],
    deadlines: false,
    literal: Some(build_path_literal),
    exec: false,
};

/// Whether a string literal names a build-path variable ([`BUILD_PATH`]).
/// The names are assembled, so this scan doesn't find itself.
pub fn build_path_literal(text: &str) -> bool {
    text == concat!("OUT", "_DIR") || text == concat!("CARGO_", "MANIFEST_DIR")
}

/// Whether a string literal's contents name the process table
/// ([`PROCESS`]).
pub fn process_literal(text: &str) -> bool {
    let program = text.rsplit('/').next().unwrap_or(text);
    let runs = matches!(program, "ps" | "pgrep" | "pkill") && !text.contains(char::is_whitespace);
    let proc = (text == "/proc" || text.starts_with("/proc/"))
        && !text.starts_with("/proc/self/")
        && text != "/proc/self"
        && !text.starts_with("/proc/sys/");
    runs || proc || text.starts_with("kern.proc")
}

fn ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Keep the UTF-8 bytes of a path identifier together in masked Rust source.
pub(super) fn path_ident(c: u8) -> bool {
    ident(c) || !c.is_ascii()
}

/// `text` with every comment and string or char literal's contents
/// blanked to spaces (newlines kept, so lines still count), so neither a
/// pattern nor a brace inside one is read as code.
pub fn mask(text: &str) -> Vec<u8> {
    mask_with(text, |_, _| {})
}

fn mask_with(text: &str, mut payload: impl FnMut(Range<usize>, bool)) -> Vec<u8> {
    let s = text.as_bytes();
    let n = s.len();
    let mut out = s.to_vec();
    let blank = |out: &mut Vec<u8>, a: usize, b: usize| {
        for c in out.iter_mut().take(b.min(n)).skip(a) {
            if *c != b'\n' {
                *c = b' ';
            }
        }
    };
    let mut i = 0;
    while i < n {
        if s[i..].starts_with(b"//") {
            let j = s[i..].iter().position(|&c| c == b'\n').map_or(n, |p| i + p);
            payload(i..j, true);
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        if s[i..].starts_with(b"/*") {
            let (mut depth, mut j) = (1, i + 2);
            while j < n && depth > 0 {
                if s[j..].starts_with(b"/*") {
                    depth += 1;
                    j += 2;
                } else if s[j..].starts_with(b"*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            payload(i..j, true);
            blank(&mut out, i, j);
            i = j;
            continue;
        }
        // A raw string: `r"…"`, `r#"…"#`, `br"…"`, `cr"…"`.
        if (i == 0 || !ident(s[i - 1]))
            && (s[i] == b'r' || s[i..].starts_with(b"br") || s[i..].starts_with(b"cr"))
        {
            let mut j = if s[i] == b'r' { i + 1 } else { i + 2 };
            let hashes = s[j..].iter().take_while(|&&c| c == b'#').count();
            j += hashes;
            if j < n && s[j] == b'"' {
                let mut close = vec![b'"'];
                close.extend(std::iter::repeat_n(b'#', hashes));
                let body = j + 1;
                let end = s[body..]
                    .windows(close.len())
                    .position(|w| w == close.as_slice())
                    .map_or(n, |p| body + p);
                payload(body..end, false);
                blank(&mut out, body, end);
                i = (end + close.len()).min(n);
                continue;
            }
        }
        if s[i] == b'"' {
            let mut j = i + 1;
            while j < n && s[j] != b'"' {
                j += if s[j] == b'\\' { 2 } else { 1 };
            }
            payload(i + 1..j.min(n), false);
            blank(&mut out, i + 1, j);
            i = j + 1;
            continue;
        }
        // A char literal (`'x'`, `'\n'`, `'\u{..}'`, `'é'`); a lifetime
        // (`'a`) has no closing quote where one would be.
        if s[i] == b'\'' && i + 2 < n {
            // An escape's first character (`\'` and `\\` too) is never the
            // closing quote: look from the one after it (`\u{..}` included).
            let close = if s[i + 1] == b'\\' {
                s[i + 3..]
                    .iter()
                    .take(10)
                    .position(|&c| c == b'\'')
                    .map(|p| i + 3 + p)
            } else {
                let len = match s[i + 1] {
                    c if c < 0x80 => 1,
                    c if c >= 0xF0 => 4,
                    c if c >= 0xE0 => 3,
                    _ => 2,
                };
                (i + 1 + len < n && s[i + 1 + len] == b'\'').then_some(i + 1 + len)
            };
            if let Some(end) = close {
                blank(&mut out, i + 1, end);
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The end (exclusive) of the bracketed span opening at `s[at]`.
pub(super) fn matching(s: &[u8], at: usize, open: u8, close: u8) -> usize {
    let mut depth = 0usize;
    for (k, &c) in s.iter().enumerate().skip(at) {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return k + 1;
            }
        }
    }
    s.len()
}

/// Whether the attribute `attr` (`#[...]`) compiles its item only under
/// test: a `cfg` naming `test`, alone or in an `all(..)`, and not in a
/// `not(..)` or `any(..)`.
fn test_only(attr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(attr);
    let words: Vec<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    words.first() == Some(&"cfg")
        && words.contains(&"test")
        && !words.contains(&"not")
        && !words.contains(&"any")
}

/// Where the item starting at `s[i]` ends (exclusive): its `;`, its
/// braced body, the `,` after it in a list (a field, a variant, a match
/// arm), or before the `}` that closes the list it's the last of.
/// Parentheses, brackets and generics nest; `->` and `=>` aren't
/// generics.
fn item_end(s: &[u8], i: usize) -> usize {
    let (mut round, mut angle) = (0usize, 0usize);
    let mut k = i;
    while k < s.len() {
        match s[k] {
            b'(' | b'[' => round += 1,
            b')' | b']' => round = round.saturating_sub(1),
            b'<' => angle += 1,
            b'>' if k > 0 && !matches!(s[k - 1], b'-' | b'=') => angle = angle.saturating_sub(1),
            b';' if round == 0 => return k + 1,
            b'{' if round == 0 => return matching(s, k, b'{', b'}'),
            b',' if round == 0 && angle == 0 => return k + 1,
            b'}' if round == 0 => return k,
            _ => {}
        }
        k += 1;
    }
    s.len()
}

/// `masked` with each test-only item (`#[cfg(test)]`, `#[cfg(all(test,
/// ..))]`) blanked, and the names of the test modules it declares in
/// files of their own (`mod name;`).
pub fn strip_tests(masked: &[u8]) -> (Vec<u8>, Vec<String>) {
    strip_tests_with(masked, |_| {})
}

fn strip_tests_with(masked: &[u8], mut test: impl FnMut(Range<usize>)) -> (Vec<u8>, Vec<String>) {
    let attr = b"#[";
    let mut out = masked.to_vec();
    let mut mods = Vec::new();
    let mut from = 0;
    while let Some(p) = masked[from..]
        .windows(attr.len())
        .position(|w| w == attr)
        .map(|p| from + p)
    {
        let mut attribute = p;
        let mut only_tests = false;
        let i = loop {
            let end = matching(masked, attribute + 1, b'[', b']');
            only_tests |=
                test_only(&masked[attribute + 2..end.saturating_sub(1).max(attribute + 2)]);
            let next = space(masked, end);
            if !masked[next..].starts_with(attr) {
                break next;
            }
            attribute = next;
        };
        if !only_tests {
            from = i;
            continue;
        }
        let end = item_end(masked, i);
        test(p..end);
        if masked[end.saturating_sub(1)] == b';' {
            let item = String::from_utf8_lossy(&masked[i..end - 1]);
            let words: Vec<&str> = item.split_whitespace().collect();
            if let [.., "mod", name] = words.as_slice() {
                mods.push((*name).to_string());
            }
        }
        for c in out.iter_mut().take(end).skip(p) {
            if *c != b'\n' {
                *c = b' ';
            }
        }
        from = end.max(p + 1);
    }
    (out, mods)
}

/// Comments and string literals in constant declarations, excluding test items.
pub(super) fn interim_text(raw: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut payloads = Vec::new();
    let masked = mask_with(raw, |range, comment| payloads.push((range, comment)));
    let mut tests = Vec::new();
    let (code, _) = strip_tests_with(&masked, |range| tests.push(range));
    let constants: Vec<_> = find(&code, "const", true)
        .into_iter()
        .filter_map(|start| {
            let name = space(&code, start + "const".len());
            let len = code[name..].iter().take_while(|&&c| ident(c)).count();
            (len > 0 && code.get(space(&code, name + len)) == Some(&b':'))
                .then(|| start..item_end(&code, name))
        })
        .collect();
    payloads.into_iter().filter_map(move |(range, comment)| {
        let at = range.start;
        let test = tests.get(tests.partition_point(|r| r.end <= at));
        let constant = constants.iter().any(|r| r.contains(&at));
        ((comment || constant) && !test.is_some_and(|r| r.contains(&at))).then(|| (at, &raw[range]))
    })
}

/// The word at `s[..end]`'s end, if any.
fn word_before(s: &[u8], end: usize) -> &[u8] {
    let mut a = end;
    while a > 0 && ident(s[a - 1]) {
        a -= 1;
    }
    &s[a..end]
}

/// `text` with each `use` item blanked, and the names `kind`'s imports
/// take in it, each with what follows it at a site (`Process::new` for
/// `use std::process::Command as Process;`). Each `use` item is read as
/// a tree ([`use_tree`]): paths, `{..}` groups at any depth, renames,
/// `self` and globs. A name a `use` binds stands for its path at the head
/// of the file's other `use` paths, alone or after `self`, through any
/// chain of renames (`use std::process as proc;`, then `use {std::fmt,
/// proc::Command as Child};`). A glob of a module (`use std::thread::*;`)
/// brings in its items bare. For a kind that finds deadlines, also the
/// names `Instant` goes by in the file ([`deadlines`]). For a kind that
/// finds execs, what its `use` items bring in for them ([`exec::imports`]).
fn strip_uses(text: &[u8], kind: &Kind) -> Stripped {
    let (out, uses) = code_and_imports(text);
    let mut names = Vec::new();
    let posix_spawn = if kind.exec { POSIX_SPAWN_IMPORTS } else { &[] };
    for (module, leaf, suffix) in kind.imports.iter().chain(posix_spawn) {
        let (modules, leaves) = bound(&uses, module, leaf);
        if leaf == module {
            // A module imported as itself (`git` for `git::command`)
            // keeps its renames as leaves.
            names.extend(modules.iter().map(|m| format!("{m}{suffix}")));
        } else {
            names.extend(leaves.iter().map(|l| format!("{l}{suffix}")));
        }
    }
    let exec = kind.exec.then(|| exec::imports(text, &uses));
    names.sort();
    names.dedup();
    let mut clocks = Vec::new();
    if kind.deadlines {
        clocks.push("Instant".to_string());
        clocks.extend(bound(&uses, "time", "Instant").1);
        clocks.sort();
        clocks.dedup();
    }
    Stripped {
        text: out,
        names,
        clocks,
        exec,
    }
}

/// Mask imports without moving offsets. An `extern crate` item binds its
/// crate name or alias just like a single-path `use`.
pub(super) fn code_and_imports(text: &[u8]) -> (Vec<u8>, Vec<Use>) {
    let mut out = text.to_vec();
    let mut uses = Vec::new();
    let mut scopes = Vec::new();
    let mut line = 1;
    let mut i = 0;
    while i < text.len() {
        if !path_ident(text[i]) {
            match text[i] {
                b'{' => scopes.push(i),
                b'}' => {
                    scopes.pop();
                }
                b'\n' => line += 1,
                _ => {}
            }
            i += 1;
            continue;
        }
        let start = i;
        while i < text.len() && path_ident(text[i]) {
            i += 1;
        }
        if text[..start].ends_with(b"r#") {
            continue;
        }
        let body = match &text[start..i] {
            b"use" => i,
            b"extern" => {
                let at = space(text, i);
                let Some(rest) = text[at..].strip_prefix(b"crate") else {
                    continue;
                };
                if rest.first().is_some_and(|&c| path_ident(c)) {
                    continue;
                }
                at + b"crate".len()
            }
            _ => continue,
        };
        let end = text[body..]
            .iter()
            .position(|&c| c == b';')
            .map_or(text.len(), |offset| body + offset + 1);
        uses.extend(use_tree(
            &text[body..end],
            line,
            has_pub_visibility(text, start),
            scopes.last().copied(),
        ));
        for c in &mut out[start..end] {
            if *c == b'\n' {
                line += 1;
            } else {
                *c = b' ';
            }
        }
        i = end;
    }
    (out, uses)
}

/// Visibility immediately preceding the import keyword, including `pub(in path)`.
fn has_pub_visibility(text: &[u8], start: usize) -> bool {
    let mut end = space_back(text, start);
    if text[..end].ends_with(b")") {
        let Some(open) = text[..end].iter().rposition(|&c| c == b'(') else {
            return false;
        };
        end = space_back(text, open);
    }
    word_before(text, end) == b"pub"
}

/// One file's code with its `use` items blanked, and what they bring in
/// ([`strip_uses`]).
struct Stripped {
    /// The code, each `use` item blanked.
    text: Vec<u8>,
    /// The names the kind's imports take, each with what follows it at a
    /// site.
    names: Vec<String>,
    /// The names `Instant` goes by, for a kind that finds deadlines.
    clocks: Vec<String>,
    /// For a kind that finds execs, what the file's `use` items bring in
    /// for them.
    exec: Option<exec::Imports>,
}

/// One name a `use` item brings in: its path as written (a leading
/// `self` dropped, `a::{self}` read as `a`), and the name it binds, or
/// none for a glob (`a::*`).
#[derive(Debug)]
pub(super) struct Use {
    pub(super) path: Vec<String>,
    pub(super) name: Option<String>,
    pub(super) line: usize,
    pub(super) reexport: bool,
    /// Offset of the enclosing brace, shared by imports in the same scope.
    pub(super) scope: Option<usize>,
}

/// The names one `use` item (`item`, the text from after `use` to its
/// `;`) brings in, by walking its tree: `a::b`, `a::b as c`, `a::{..}`
/// with groups at any depth, `self`, `*`, and a leading `::`.
fn use_tree(item: &[u8], line: usize, reexport: bool, scope: Option<usize>) -> Vec<Use> {
    let mut toks: Vec<String> = Vec::new();
    let mut k = 0;
    while k < item.len() {
        let c = item[k];
        if path_ident(c) {
            let a = k;
            if item[k..].starts_with(b"r#") {
                k += 2;
            }
            while k < item.len() && path_ident(item[k]) {
                k += 1;
            }
            toks.push(String::from_utf8_lossy(&item[a..k]).into_owned());
            continue;
        }
        if c == b':' && item.get(k + 1) == Some(&b':') {
            toks.push("::".into());
            k += 2;
            continue;
        }
        if matches!(c, b'{' | b'}' | b',' | b'*') {
            toks.push((c as char).to_string());
        }
        k += 1;
    }
    let mut out = Vec::new();
    let mut at = 0;
    walk_tree(&toks, &mut at, Vec::new(), &mut |path, name| {
        out.push(Use {
            path,
            name,
            line,
            reexport,
            scope,
        });
    });
    out
}

/// A raw keyword must keep its prefix at every reference. Other identifiers
/// can be written either way and share a binding.
fn import_name(token: &str) -> String {
    const KEYWORDS: &str = "as break const continue crate else enum extern false fn for if impl in
        let loop match mod move mut pub ref return self Self static struct super trait true type
        unsafe use where while async await dyn abstract become box do final gen macro override
        priv try typeof unsized virtual yield";
    match token.strip_prefix("r#") {
        Some(name) if !KEYWORDS.split_ascii_whitespace().any(|k| k == name) => name.to_owned(),
        _ => token.to_owned(),
    }
}

/// One tree of a `use` item from `toks[*at]`, under the path `prefix`.
fn walk_tree(
    toks: &[String],
    at: &mut usize,
    prefix: Vec<String>,
    emit: &mut impl FnMut(Vec<String>, Option<String>),
) {
    let mut path = prefix;
    let tok = |at: usize| toks.get(at).map(String::as_str);
    loop {
        match tok(*at) {
            Some("::") => *at += 1,
            Some("{") => {
                *at += 1;
                loop {
                    match tok(*at) {
                        None => return,
                        Some("}") => {
                            *at += 1;
                            return;
                        }
                        Some(",") => *at += 1,
                        Some(_) => {
                            let before = *at;
                            walk_tree(toks, at, path.clone(), emit);
                            if *at == before {
                                // Not a tree: skip the token.
                                *at += 1;
                            }
                        }
                    }
                }
            }
            Some("*") => {
                *at += 1;
                emit(strip_self(path), None);
                return;
            }
            Some(w) if w != "}" && w != "," && w != "as" => {
                path.push(import_name(w));
                *at += 1;
                if tok(*at) == Some("::") {
                    continue;
                }
                let mut name = None;
                if tok(*at) == Some("as") {
                    name = tok(*at + 1).map(import_name);
                    *at += 2;
                }
                if path.last().is_some_and(|w| w == "self") {
                    path.pop();
                }
                let path = strip_self(path);
                let Some(last) = path.last() else { return };
                let name = name.unwrap_or_else(|| last.clone());
                emit(path, Some(name));
                return;
            }
            _ => return,
        }
    }
}

/// `path` without a leading `self`.
fn strip_self(mut path: Vec<String>) -> Vec<String> {
    if path.first().is_some_and(|w| w == "self") {
        path.remove(0);
    }
    path
}

/// The names `uses` bind to `module` and to its item `leaf`, through any
/// chain of renames. A path names the module when the module's own name
/// is its last word, or when its head is a name already bound to the
/// module and it has one word; it names the leaf when it ends in `leaf`
/// and the module's name is an earlier word or its head is bound to the
/// module, or when it is one word already bound to the leaf. A name a
/// `use` binds is in the file's scope, so it counts only at a path's head:
/// `crate::proc` is another module than a file's `proc`. A glob of the
/// module brings `leaf` in bare. A two-segment module such as `nix::spawn`
/// requires both segments (or an alias); a glob of `nix` alone does not
/// import the members of `nix::spawn`.
fn bound(uses: &[Use], module: &str, leaf: &str) -> (Vec<String>, Vec<String>) {
    let parent = module
        .split_once("::")
        .map(|(root, child)| (bound(uses, root, root).0, child));
    let mut modules = if parent.is_some() {
        Vec::new()
    } else {
        vec![module.to_string()]
    };
    let names_module = |path: &[String]| match &parent {
        Some((roots, child)) => {
            matches!(path, [root, name] if roots.contains(root) && name == *child)
        }
        None => path.last().is_some_and(|word| word == module),
    };
    let mut leaves: Vec<String> = Vec::new();
    loop {
        let mut grew = false;
        for u in uses {
            let Some(head) = u.path.first() else { continue };
            let head_module = modules.contains(head);
            let prefix = &u.path[..u.path.len() - 1];
            let in_module = if parent.is_some() {
                (head_module && prefix.len() == 1) || names_module(prefix)
            } else {
                head_module || prefix.iter().any(|w| w == module)
            };
            let last = &u.path[u.path.len() - 1];
            let (is_module, is_leaf) = if u.path.len() == 1 {
                (head_module, leaves.contains(head))
            } else {
                (names_module(&u.path), in_module && last == leaf)
            };
            let name = match &u.name {
                Some(n) if n == "_" => continue,
                Some(n) => n.clone(),
                // A glob of the module: its leaf comes in bare.
                None if is_module && leaf != module => leaf.to_string(),
                None => continue,
            };
            let set = if u.name.is_none() {
                &mut leaves
            } else if is_module {
                &mut modules
            } else if is_leaf {
                &mut leaves
            } else {
                continue;
            };
            if !set.contains(&name) {
                set.push(name);
                grew = true;
            }
        }
        if !grew {
            return (modules, leaves);
        }
    }
}

/// The offsets of `pat` in `text` as whole words, not a definition (`fn
/// pat`). A `bare` name, one a `use` brought in, also doesn't count after
/// `::` or `.`, where it names something else; after one `:` (a field's
/// value, `run: name`) it is still the import. A macro (`pat` ending in
/// `!`) matches as its call, with any space between the name, the `!`
/// and the opening bracket (a comment is space in masked text), so
/// `name != x` isn't one.
pub fn find(text: &[u8], pat: &str, bare: bool) -> Vec<usize> {
    let (pat, call) = match pat.strip_suffix('!') {
        Some(name) => (name.as_bytes(), true),
        None => (pat.as_bytes(), false),
    };
    let space = |mut at: usize| {
        while text.get(at).is_some_and(u8::is_ascii_whitespace) {
            at += 1;
        }
        at
    };
    let mut out = Vec::new();
    for (k, w) in text.windows(pat.len()).enumerate() {
        if w != pat
            || (k > 0 && ident(text[k - 1]))
            || text.get(k + pat.len()).is_some_and(|c| ident(*c))
        {
            continue;
        }
        if call {
            let bang = space(k + pat.len());
            let called = text.get(bang) == Some(&b'!')
                && matches!(text.get(space(bang + 1)), Some(b'(' | b'[' | b'{'));
            if !called {
                continue;
            }
        }
        let mut b = k;
        while b > 0 && text[b - 1].is_ascii_whitespace() {
            b -= 1;
        }
        if word_before(text, b) == b"fn" {
            continue;
        }
        if bare && b > 0 && (text[b - 1] == b'.' || (b >= 2 && &text[b - 2..b] == b"::")) {
            continue;
        }
        out.push(k);
    }
    out
}

/// One `fn` with a body: where its `fn` keyword is (`sig`), its body's
/// `{` (`open`) and end (`end`, exclusive), and its name.
struct Function {
    sig: usize,
    open: usize,
    end: usize,
    name: String,
}

/// Each `fn` with a body.
fn functions(text: &[u8]) -> Vec<Function> {
    let mut out = Vec::new();
    for k in find(text, "fn", false) {
        let mut i = k + 2;
        while i < text.len() && text[i].is_ascii_whitespace() {
            i += 1;
        }
        let a = i;
        while i < text.len() && ident(text[i]) {
            i += 1;
        }
        if a == i {
            continue; // a `fn(..)` type
        }
        let name = String::from_utf8_lossy(&text[a..i]).into_owned();
        let Some(open) = text[i..]
            .iter()
            .position(|&c| c == b'{' || c == b';')
            .map(|q| i + q)
        else {
            continue;
        };
        if text[open] == b'{' {
            out.push(Function {
                sig: k,
                open,
                end: matching(text, open, b'{', b'}'),
                name,
            });
        }
    }
    out
}

/// One site: its line, and the function it sits in (the innermost one,
/// or `(top)` outside any).
pub type Site = (usize, String);

/// Each product file's sites of `kind`, by its path from the top (with
/// `/`), less the files the `tests` globs match.
pub fn sites(top: &Path, tests: &[Glob], kind: &Kind) -> io::Result<BTreeMap<String, Vec<Site>>> {
    Ok(of(&sources(top, tests)?, kind))
}

/// Each file's sites of `kind` in `sources` ([`sources`]' files).
pub fn of(sources: &Sources, kind: &Kind) -> BTreeMap<String, Vec<Site>> {
    sources
        .code
        .iter()
        .filter_map(|(rel, code)| {
            let raw = sources.raw.get(rel).map_or(&code[..], |r| r.as_bytes());
            let found = file_sites_in(code, raw, kind);
            (!found.is_empty()).then(|| (rel.clone(), found))
        })
        .collect()
}

/// The product files, by path from the top (with `/`).
#[derive(Debug, Default)]
pub struct Sources {
    /// Each file's code, masked and stripped of test items.
    pub code: BTreeMap<String, Vec<u8>>,
    /// Each file's text as read, for the string literals its code keeps.
    pub raw: BTreeMap<String, String>,
}

/// Each product file's code and text ([`Sources`]): every `.rs` file
/// under `crates/*/src`, less the test files a `#[cfg(test)] mod` declares
/// and those a `tests` glob matches (by the path from the top, with `/`).
pub fn sources(top: &Path, tests: &[Glob]) -> io::Result<Sources> {
    sources_in(top, tests, &Layout::default(), None)
}

/// Where the product sources are: guard.toml's `packages` or its
/// `scan_roots`, or neither (the conventional layout).
#[derive(Default, Clone, Copy)]
pub(super) struct Layout<'a> {
    pub(super) packages: Option<&'a [PathBuf]>,
    pub(super) roots: Option<&'a [String]>,
}

pub(super) fn sources_in(
    top: &Path,
    tests: &[Glob],
    layout: &Layout<'_>,
    metadata: Option<&CargoMetadata>,
) -> io::Result<Sources> {
    let (files, entry_points) = match layout.roots {
        Some(roots) => root_files(top, roots, metadata)?,
        None => source_files(top, layout.packages, metadata, false)?,
    };
    let mut product: BTreeMap<PathBuf, (Vec<u8>, String)> = BTreeMap::new();
    let mut test_files: Vec<PathBuf> = Vec::new();
    for f in &files {
        let raw = read_source(top, f)?;
        let (text, mods) = strip_tests(&mask(&raw));
        let stem = f.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
        let dir = f.parent().unwrap_or(top);
        let base = if entry_points.contains(f) || matches!(stem, "mod" | "lib" | "main") {
            dir.to_path_buf()
        } else {
            dir.join(stem)
        };
        for m in mods {
            test_files.push(base.join(format!("{m}.rs")));
            test_files.push(base.join(&m));
        }
        product.insert(f.clone(), (text, raw));
    }
    let mut out = Sources::default();
    for (f, (text, raw)) in product {
        let rel = slashed(f.strip_prefix(top).unwrap_or(&f));
        if !entry_points.contains(&f)
            && (test_files.iter().any(|t| f.starts_with(t))
                || tests.iter().any(|g| g.matches(&rel)))
        {
            continue;
        }
        out.raw.insert(rel.clone(), raw);
        out.code.insert(rel, text);
    }
    Ok(out)
}

/// The build scripts, examples and benches, masked and stripped of test items.
pub(super) fn other_targets_in(
    top: &Path,
    packages: Option<&[PathBuf]>,
    metadata: Option<&CargoMetadata>,
) -> io::Result<Sources> {
    let (files, _) = source_files(top, packages, metadata, true)?;
    let mut out = Sources::default();
    for f in files {
        let raw = read_source(top, &f)?;
        let rel = slashed(f.strip_prefix(top).unwrap_or(&f));
        out.code.insert(rel.clone(), strip_tests(&mask(&raw)).0);
        out.raw.insert(rel, raw);
    }
    Ok(out)
}

type Paths = std::collections::BTreeSet<PathBuf>;

/// The folders `roots` name at `top`: each part a name, or a glob that
/// every plain folder of that name in the folder before it matches.
fn root_dirs(top: &Path, roots: &[String]) -> io::Result<Paths> {
    let mut out = Paths::new();
    for root in roots {
        let mut dirs = vec![top.to_path_buf()];
        for part in root.split('/') {
            let mut next = Vec::new();
            for dir in dirs {
                if !part.contains(['*', '?']) {
                    let path = dir.join(part);
                    if optional_regular(&path)?.is_some_and(|kind| kind.is_dir()) {
                        next.push(path);
                    }
                    continue;
                }
                let glob = Glob::parse(part).map_err(io::Error::other)?;
                for entry in fs::read_dir(&dir)? {
                    let entry = entry?;
                    let named = entry.file_name().to_str().is_some_and(|n| glob.matches(n));
                    if named && plain_type(&entry)?.is_dir() {
                        next.push(entry.path());
                    }
                }
            }
            dirs = next;
        }
        out.extend(dirs);
    }
    Ok(out)
}

/// The `.rs` files under `roots`, and the workspace's target entry points
/// among them.
fn root_files(
    top: &Path,
    roots: &[String],
    metadata: Option<&CargoMetadata>,
) -> io::Result<(Paths, Paths)> {
    let mut files = Paths::new();
    for dir in root_dirs(top, roots)? {
        walk(&dir, &mut files)?;
    }
    let mut entries = Paths::new();
    for (_, file) in metadata.map_or(Ok(Vec::new()), |m| m.source_targets(top, None, false))? {
        if files.contains(&file) {
            entries.insert(file);
        }
    }
    Ok((files, entries))
}

/// The workspace targets' sources (build scripts, examples and benches
/// aside) outside `roots`, by path from the top (with `/`).
pub(super) fn outside_roots(
    top: &Path,
    roots: &[String],
    metadata: &CargoMetadata,
) -> io::Result<Vec<String>> {
    let dirs = root_dirs(top, roots)?;
    let mut outside = Vec::new();
    for (_, file) in metadata.source_targets(top, None, false)? {
        if !dirs.iter().any(|dir| file.starts_with(dir)) {
            outside.push(slashed(file.strip_prefix(top).unwrap_or(&file)));
        }
    }
    outside.sort();
    outside.dedup();
    Ok(outside)
}

/// Each `#[path = ".."]` in `sources`' product code whose resolved file
/// leaves its declaring package's `roots` (see [`roots::path_modules_outside`]).
pub(super) fn path_modules_outside(
    top: &Path,
    roots: &[String],
    metadata: &CargoMetadata,
    sources: &Sources,
) -> io::Result<Vec<(String, usize, String)>> {
    let dirs = root_dirs(top, roots)?;
    roots::path_modules_outside(top, &dirs, metadata, sources)
}

fn slashed(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn source_files(
    top: &Path,
    packages: Option<&[PathBuf]>,
    metadata: Option<&CargoMetadata>,
    extra: bool,
) -> io::Result<(Paths, Paths)> {
    let mut files = Paths::new();
    let mut entries = Paths::new();
    if let Some(metadata) = metadata {
        let mut folders = std::collections::BTreeSet::new();
        for (package, file) in metadata.source_targets(top, packages, extra)? {
            let parent = file.parent().expect("repository file has a parent");
            let src = top.join(package.join("src"));
            let folder = if !extra && parent.starts_with(&src) {
                &src
            } else {
                parent
            };
            if folder == top || folder == top.join(package) {
                if !extra {
                    root_modules(top, &file, &mut files)?;
                }
            } else {
                folders.insert(folder.to_path_buf());
            }
            entries.insert(file);
        }
        for dir in folders {
            walk(&dir, &mut files)?;
        }
        files.extend(entries.iter().cloned());
    } else {
        if packages.is_some() {
            return Err(io::Error::other(
                "configured packages require Cargo metadata",
            ));
        }
        let crates = repository_path(top, Path::new("crates"))?;
        for entry in fs::read_dir(crates)? {
            let entry = entry?;
            if !plain_type(&entry)?.is_dir() {
                continue;
            }
            let dir = entry.path();
            if extra {
                let build = dir.join("build.rs");
                if optional_regular(&build)?.is_some_and(|kind| kind.is_file()) {
                    files.insert(build);
                }
            }
            let names: &[_] = if extra {
                &["examples", "benches"]
            } else {
                &["src"]
            };
            for name in names {
                let path = dir.join(name);
                if optional_regular(&path)?.is_some_and(|kind| kind.is_dir()) {
                    walk(&path, &mut files)?;
                }
            }
        }
    }
    Ok((files, entries))
}

/// A target at a package root can have sibling modules. Follow its
/// ordinary `mod name;` declarations without traversing its entire package
/// (which can also contain a build cache and other packages).
fn root_modules(top: &Path, file: &Path, files: &mut Paths) -> io::Result<()> {
    let parent = file.parent().expect("repository file has a parent");
    let raw = read_source(top, file)?;
    let (code, _) = strip_tests(&mask(&raw));
    for at in find(&code, "mod", true) {
        let rest = code[at + "mod".len()..].trim_ascii_start();
        let len = rest.iter().take_while(|c| ident(**c)).count();
        if len == 0 || !rest[len..].trim_ascii_start().starts_with(b";") {
            continue;
        }
        let name = std::str::from_utf8(&rest[..len]).expect("an ASCII identifier");
        let module = parent.join(format!("{name}.rs"));
        if optional_regular(&module)?.is_some_and(|kind| kind.is_file()) {
            files.insert(module);
        }
        let sub = parent.join(name);
        if optional_regular(&sub)?.is_some_and(|kind| kind.is_dir()) {
            walk(&sub, files)?;
        }
    }
    Ok(())
}

fn read_source(top: &Path, path: &Path) -> io::Result<String> {
    let rel = path
        .strip_prefix(top)
        .map_err(|_| io::ErrorKind::PermissionDenied)?;
    repository_file(top, rel)
        .and_then(fs::read_to_string)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {}", rel.display(), e.kind())))
}

fn optional_regular(path: &Path) -> io::Result<Option<fs::FileType>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => regular_type(path, meta.file_type()).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn plain_type(entry: &fs::DirEntry) -> io::Result<fs::FileType> {
    regular_type(&entry.path(), entry.file_type()?)
}

fn regular_type(path: &Path, kind: fs::FileType) -> io::Result<fs::FileType> {
    if kind.is_file() || kind.is_dir() {
        Ok(kind)
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{}: symlink or special file", path.display()),
        ))
    }
}

/// The offsets of each string literal's opening quote in `code` (masked:
/// a literal keeps its quotes, its contents blanked) whose contents in
/// `raw`, the same text unmasked, `matches`.
fn literals(code: &[u8], raw: &[u8], matches: fn(&str) -> bool) -> Vec<usize> {
    let quotes: Vec<usize> = code
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c == b'"')
        .map(|(k, _)| k)
        .collect();
    quotes
        .chunks_exact(2)
        .filter(|pair| {
            raw.get(pair[0] + 1..pair[1])
                .is_some_and(|body| matches(&String::from_utf8_lossy(body)))
        })
        .map(|pair| pair[0])
        .collect()
}

/// The sites of `kind` in one file's text, masked and stripped of tests.
/// A kind with literal sites finds none here: use [`file_sites_in`].
pub fn file_sites(text: &[u8], kind: &Kind) -> Vec<Site> {
    file_sites_in(text, text, kind)
}

/// The sites of `kind` in one file's `code` (masked and stripped of
/// tests), reading string literals' contents from `raw`, the file's text
/// as read.
pub fn file_sites_in(code: &[u8], raw: &[u8], kind: &Kind) -> Vec<Site> {
    let Stripped {
        text,
        names,
        clocks,
        exec,
    } = strip_uses(code, kind);
    let fns = functions(&text);
    let mut at: Vec<usize> = Vec::new();
    if let Some(matches) = kind.literal {
        at.extend(literals(&text, raw, matches));
    }
    if let Some(imports) = &exec {
        at.extend(exec::sites(&text, imports));
    }
    for pat in kind.paths {
        at.extend(find(&text, pat, false));
    }
    for name in &names {
        if kind.paths.contains(&name.as_str()) {
            continue;
        }
        if name.contains("::") {
            at.extend(find_site_path(&text, name));
        } else {
            at.extend(imported(&text, name, &fns));
        }
    }
    at.extend(deadlines(&text, &clocks, &fns));
    at.sort_unstable();
    at.dedup();
    let line = |k: usize| text[..k].iter().filter(|&&c| c == b'\n').count() + 1;
    let mut found: Vec<Site> = at
        .into_iter()
        .map(|k| {
            let within = fns
                .iter()
                .filter(|f| f.open < k && k < f.end)
                .max_by_key(|f| f.open)
                .map_or("(top)", |f| f.name.as_str());
            (line(k), within.to_string())
        })
        .collect();
    for f in &fns {
        let body = String::from_utf8_lossy(&text[f.open + 1..f.end - 1]);
        // The signature: from the definition's `fn` to its body.
        let method = String::from_utf8_lossy(&text[f.sig..f.open]).contains("self");
        if kind.defs.contains(&f.name.as_str()) && method && body.trim() != "None" {
            found.push((line(f.open), f.name.clone()));
        }
    }
    found
}

/// Match qualified POSIX spawn paths across whitespace and masked
/// comments. Other site patterns keep their existing matching rules.
fn find_site_path(text: &[u8], path: &str) -> Vec<usize> {
    let Some((first, tail)) = path.split_once("::") else {
        return find(text, path, false);
    };
    if !matches!(
        tail.rsplit("::").next(),
        Some("posix_spawn" | "posix_spawnp")
    ) {
        return find(text, path, false);
    }
    find(text, first, false)
        .into_iter()
        .filter(|&at| {
            let mut end = at + first.len();
            tail.split("::").all(|word| {
                let sep = space(text, end);
                if !text[sep..].starts_with(b"::") {
                    return false;
                }
                let start = space(text, sep + 2);
                end = start + word.len();
                text[start..].starts_with(word.as_bytes())
                    && text.get(end).is_none_or(|c| !ident(*c))
            })
        })
        .collect()
}

/// The offsets of a name a `use` brought in bare (`name`, in `text`
/// masked and its `use` items blanked) that stand for the import:
/// [`find`]'s, less two kinds. A binding or field-name position isn't a
/// site: `name:` with one colon (a parameter, a typed `let`, a field), a
/// parameter of a function's signature, or a name in a `let`, `for` or
/// match-arm pattern or a closure's parameters ([`binding_spans`]). And
/// in a function that binds the name itself (its parameter, a `let`,
/// `for` or match-arm pattern, or a closure parameter in its body), the
/// name is that binding's throughout the function, not the import's.
fn imported(text: &[u8], name: &str, fns: &[Function]) -> Vec<usize> {
    let found = find(text, name, true);
    // The function a site or binding at `k` belongs to: the innermost
    // whose signature or body holds it.
    let owner = |k: usize| {
        fns.iter()
            .enumerate()
            .filter(|(_, f)| f.sig <= k && k < f.end)
            .max_by_key(|(_, f)| f.sig)
            .map(|(i, _)| i)
    };
    let (patterns, params) = binding_spans(text, name);
    let in_signature = |k: usize| fns.iter().any(|f| f.sig < k && k < f.open);
    let field = |k: usize| {
        let at = space(text, k + name.len());
        text.get(at) == Some(&b':') && text.get(at + 1) != Some(&b':')
    };
    let after_let = |k: usize| {
        let b = space_back(text, k);
        let word = word_before(text, b);
        word == b"let"
            || word == b"ref"
            || (word == b"mut" && {
                let m = space_back(text, b - word.len());
                m == 0 || text[m - 1] != b'&'
            })
    };
    let mut binders = Vec::new();
    let mut out = Vec::new();
    for &k in &found {
        let within = |spans: &[(usize, usize)]| spans.iter().any(|(a, b)| *a <= k && k < *b);
        let in_params = within(&params);
        let in_pattern = in_params || within(&patterns);
        // A field's name in a pattern (`Foo { name: x }`) binds nothing; a
        // closure's typed parameter (`|name: D|`) does.
        let binds = in_signature(k) || after_let(k) || in_params || (in_pattern && !field(k));
        if binds {
            binders.extend(owner(k));
        }
        if !(binds || field(k) || in_pattern) {
            out.push(k);
        }
    }
    out.retain(|&k| owner(k).is_none_or(|i| !binders.contains(&i)));
    out
}

/// Spans of text, each as (start, end).
type Spans = Vec<(usize, usize)>;

/// The spans of `text` holding patterns, where a name is a binding: each
/// `let` pattern (to its `=` or `;`), each `for` pattern (to its `in`)
/// and each match arm's pattern (from the arm's start to its guard's `if`
/// or its `=>`); and apart, the parameter list of each closure taking
/// `name` ([`closures_taking`]).
fn binding_spans(text: &[u8], name: &str) -> (Spans, Spans) {
    let mut out = Vec::new();
    // From a keyword, the pattern up to the first `stop` at its depth.
    let ahead = |from: usize, stop: &dyn Fn(usize) -> bool| -> Option<usize> {
        let mut depth = 0usize;
        let mut k = from;
        while k < text.len() {
            match text[k] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' if depth == 0 => return None,
                b')' | b']' | b'}' => depth -= 1,
                b';' if depth == 0 => return Some(k),
                _ if depth == 0 && stop(k) => return Some(k),
                _ => {}
            }
            k += 1;
        }
        None
    };
    let assign = |k: usize| {
        text[k] == b'='
            && !matches!(text.get(k + 1), Some(b'=' | b'>'))
            && (k == 0 || !b"=!<>+-*/%&|^".contains(&text[k - 1]))
    };
    for k in find(text, "let", false) {
        if let Some(end) = ahead(k + 3, &assign) {
            out.push((k + 3, end));
        }
    }
    let word_in = |k: usize| {
        text[k..].starts_with(b"in")
            && (k == 0 || !ident(text[k - 1]))
            && text.get(k + 2).is_none_or(|c| !ident(*c))
    };
    // A `for` pattern ends at `in`; `impl Trait for Type {` at a `{`.
    let for_end = |k: usize| text[k] == b'{' || word_in(k);
    for k in find(text, "for", false) {
        if let Some(end) = ahead(k + 3, &for_end)
            && word_in(end)
        {
            out.push((k + 3, end));
        }
    }
    // A match arm: back from its `=>` to the `{` or `,` before the arm,
    // or to the end of the block ending the arm before it (`=> { .. }`).
    let arrow = |q: usize| q + 1 < text.len() && &text[q..q + 2] == b"=>";
    for q in (0..text.len()).filter(|&q| arrow(q)) {
        let mut depth = 0usize;
        let mut end = q;
        let mut k = q;
        let mut closed = q;
        while k > 0 {
            k -= 1;
            match text[k] {
                b')' | b']' | b'}' => {
                    if depth == 0 {
                        closed = k;
                    }
                    depth += 1;
                }
                b'(' | b'[' | b'{' if depth == 0 => break,
                b'(' | b'[' | b'{' => {
                    depth -= 1;
                    let b = space_back(text, k);
                    if depth == 0 && text[k] == b'{' && b >= 2 && arrow(b - 2) {
                        k = closed;
                        break;
                    }
                }
                b',' | b';' if depth == 0 => break,
                b'>' if depth == 0 && k > 0 && arrow(k - 1) => break,
                b'i' if depth == 0
                    && text[k..].starts_with(b"if")
                    && (k == 0 || !ident(text[k - 1]))
                    && text.get(k + 2).is_some_and(|c| !ident(*c)) =>
                {
                    end = k;
                }
                _ => {}
            }
        }
        out.push((k, end));
    }
    let params = closures_taking(text, 0, name)
        .into_iter()
        .map(|(open, _)| {
            let close = text[open + 1..]
                .iter()
                .position(|&c| c == b'|')
                .map_or(text.len(), |p| open + 1 + p);
            (open, close)
        })
        .collect();
    (out, params)
}

/// The offset past the space (masked comments too) from `at`.
pub(super) fn space(text: &[u8], mut at: usize) -> usize {
    while text.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// Whether the code from `at` adds a duration to the value before it: a
/// `+` (`+=` too), or a `.checked_add(` call, after any space.
fn adds(text: &[u8], at: usize) -> bool {
    let at = space(text, at);
    match text.get(at) {
        Some(b'+') => true,
        Some(b'.') => {
            let name = space(text, at + 1);
            let call = b"checked_add";
            text[name..].starts_with(call)
                && text.get(name + call.len()).is_none_or(|c| !ident(*c))
                && text.get(space(text, name + call.len())) == Some(&b'(')
        }
        _ => false,
    }
}

/// The deadlines made from the clock in `text` (masked, its `use` items
/// blanked), as offsets: each `<clock>::now()` (`clocks`, the names
/// `Instant` goes by in the file; space, comments and line breaks allowed
/// between its tokens) that a duration is added to ([`adds`]), and each
/// deadline made from a name a `let` binds to `<clock>::now()` alone
/// ([`bound_now`]).
fn deadlines(text: &[u8], clocks: &[String], fns: &[Function]) -> Vec<usize> {
    let mut out = Vec::new();
    for clock in clocks {
        for k in find(text, clock, clock != "Instant") {
            let Some(end) = now_call(text, k + clock.len()) else {
                continue;
            };
            if adds(text, end) {
                out.push(k);
            } else if text.get(space(text, end)) == Some(&b';') {
                out.extend(bound_now(text, k, end, fns));
            }
        }
    }
    out
}

/// Where `::now()` after a clock's name at `at` ends, with any space
/// between its tokens; None when it doesn't follow.
fn now_call(text: &[u8], at: usize) -> Option<usize> {
    let sep = space(text, at);
    if !text[sep..].starts_with(b"::") {
        return None;
    }
    let now = space(text, sep + 2);
    if !text[now..].starts_with(b"now") || text.get(now + 3).is_some_and(|c| ident(*c)) {
        return None;
    }
    let open = space(text, now + 3);
    if text.get(open) != Some(&b'(') {
        return None;
    }
    let close = space(text, open + 1);
    (text.get(close) == Some(&b')')).then_some(close + 1)
}

/// The offset before the space ending at `at`.
fn space_back(text: &[u8], mut at: usize) -> usize {
    while at > 0 && text[at - 1].is_ascii_whitespace() {
        at -= 1;
    }
    at
}

/// The deadlines made from a `let` binding of the clock's now (`let [mut]
/// name[: T] = <path>::now();`, the clock's name at `path_at` and the
/// call's end at `end`): each later use of `name` in the function binding
/// it that a duration is added to ([`adds`]). It stops at the name's first
/// reassignment (`=`, `-=`), compound addition (`+=`, itself a deadline)
/// or `let` again: the value after that is another one. A use in a nested
/// function, or in a closure taking a parameter of that name, is another
/// value's. The binding is known by name: a deadline from a parameter, a
/// field or another deadline isn't seen.
fn bound_now(text: &[u8], path_at: usize, end: usize, fns: &[Function]) -> Vec<usize> {
    // The path's start: `std::time::Instant::now` from `Instant`.
    let mut start = path_at;
    loop {
        let b = space_back(text, start);
        if b < 2 || &text[b - 2..b] != b"::" {
            break;
        }
        let mut a = space_back(text, b - 2);
        while a > 0 && ident(text[a - 1]) {
            a -= 1;
        }
        start = a;
    }
    let eq = space_back(text, start);
    if eq == 0 || text[eq - 1] != b'=' || (eq >= 2 && b"=!<>+-*/%&|^".contains(&text[eq - 2])) {
        return Vec::new();
    }
    let from = text[..eq - 1]
        .iter()
        .rposition(|c| matches!(c, b';' | b'{' | b'}'))
        .map_or(0, |p| p + 1);
    let statement = String::from_utf8_lossy(&text[from..eq - 1]);
    let Some(rest) = statement.trim().strip_prefix("let") else {
        return Vec::new();
    };
    if !rest.starts_with(char::is_whitespace) {
        return Vec::new();
    }
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix("mut") {
        Some(r) if r.starts_with(char::is_whitespace) => r.trim_start(),
        _ => rest,
    };
    let len = rest.bytes().take_while(|c| ident(*c)).count();
    let (name, after) = rest.split_at(len);
    let after = after.trim_start();
    if name.is_empty()
        || name == "_"
        || !(after.is_empty() || (after.starts_with(':') && !after.starts_with("::")))
    {
        return Vec::new();
    }
    let innermost = |k: usize| {
        fns.iter()
            .filter(|f| f.open < k && k < f.end)
            .max_by_key(|f| f.open)
            .map(|f| (f.open, f.end))
    };
    let Some((fn_open, fn_end)) = innermost(path_at) else {
        return Vec::new();
    };
    let scope = &text[..fn_end];
    let shadowed = closures_taking(scope, end, name);
    let mut out = Vec::new();
    for k in find(scope, name, false) {
        if k < end
            || innermost(k).map(|(a, _)| a) != Some(fn_open)
            || shadowed.iter().any(|(a, b)| *a <= k && k < *b)
        {
            continue;
        }
        let b = space_back(scope, k);
        // A field (`x.now`) or another module's item (`m::now`) is
        // another value.
        if b > 0 && (scope[b - 1] == b'.' || (b >= 2 && &scope[b - 2..b] == b"::")) {
            continue;
        }
        // `let` again (`let now`, `let mut now`) binds another value.
        let word = word_before(scope, b);
        let rebinds = word == b"let"
            || (word == b"mut" && word_before(scope, space_back(scope, b - word.len())) == b"let");
        if rebinds {
            break;
        }
        let op = space(scope, k + name.len());
        let compound = scope.get(op + 1) == Some(&b'=');
        if adds(scope, k + name.len()) {
            out.push(k);
            if scope[op] == b'+' && compound {
                break;
            }
        } else if (scope.get(op) == Some(&b'=') && !compound)
            || (scope.get(op) == Some(&b'-') && compound)
        {
            break;
        }
    }
    out
}

/// The spans of the closures in `text` from `from` that take a parameter
/// named `name` (`|now| ..`, `move |a, now: D| { .. }`): each from its
/// parameter list to its body's end (its braces, or its expression up to
/// a `,`, `;` or closing bracket at its depth).
fn closures_taking(text: &[u8], from: usize, name: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = from;
    while i < text.len() {
        if text[i] != b'|' {
            i += 1;
            continue;
        }
        let b = space_back(text, i);
        let opens = b == 0
            || matches!(text[b - 1], b'(' | b',' | b'=' | b'{' | b';' | b'>' | b'[')
            || word_before(text, b) == b"move"
            || word_before(text, b) == b"return";
        if !opens {
            i += 1;
            continue;
        }
        let Some(close) = text[i + 1..]
            .iter()
            .position(|&c| c == b'|')
            .map(|p| i + 1 + p)
        else {
            break;
        };
        let params = &text[i + 1..close];
        let takes = find(params, name, false).into_iter().any(|k| {
            let b = space_back(params, k);
            b == 0 || !(params[b - 1] == b':' || params[b - 1] == b'.')
        });
        let body = space(text, close + 1);
        if takes {
            let body_end = if text.get(body) == Some(&b'{') {
                matching(text, body, b'{', b'}')
            } else {
                expression_end(text, body)
            };
            out.push((i, body_end));
        }
        i = close + 1;
    }
    out
}

/// The end of the expression from `at`: the first `,` or `;`, or closing
/// bracket, outside the brackets it opens.
fn expression_end(text: &[u8], at: usize) -> usize {
    let mut depth = 0usize;
    for (k, &c) in text.iter().enumerate().skip(at) {
        match c {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth == 0 => return k,
            b')' | b']' | b'}' => depth -= 1,
            b',' | b';' if depth == 0 => return k,
            _ => {}
        }
    }
    text.len()
}

fn walk(dir: &Path, out: &mut Paths) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let entry = e?;
        let p = entry.path();
        let kind = plain_type(&entry)?;
        if kind.is_dir() {
            walk(&p, out)?;
        } else if kind.is_file() && p.extension().is_some_and(|x| x == "rs") {
            out.insert(p);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{RAW_SPAWN, SPAWN, Site, file_sites_in, mask};

    fn assert_spawn_sites(src: &str, expected: &[Site]) {
        let code = mask(src);
        for kind in [&SPAWN, &RAW_SPAWN] {
            assert_eq!(
                file_sites_in(&code, src.as_bytes(), kind),
                expected,
                "{src}"
            );
        }
    }

    fn assert_posix_spawn_calls(src: &str, lines: [usize; 2]) {
        let expected = lines.map(|line| (line, "start".to_string()));
        assert_spawn_sites(src, &expected);
    }

    #[test]
    fn posix_spawn_qualified_calls() {
        for module in ["libc", "nix::spawn"] {
            let src = format!(
                "fn start() {{\n    {module}::posix_spawn();\n    {module}::posix_spawnp();\n}}"
            );
            assert_posix_spawn_calls(&src, [2, 3]);
        }
    }

    #[test]
    fn posix_spawn_bare_imports() {
        for module in ["libc", "nix::spawn"] {
            let src = format!(
                "use {module}::{{posix_spawn, posix_spawnp}};\n\
                 fn start() {{\n    posix_spawn();\n    posix_spawnp();\n}}"
            );
            assert_posix_spawn_calls(&src, [3, 4]);
        }
    }

    #[test]
    fn posix_spawn_renamed_imports() {
        for module in ["libc", "nix::spawn"] {
            let src = format!(
                "use {module}::{{posix_spawn as launch, posix_spawnp as launch_path}};\n\
                 fn start() {{\n    launch();\n    launch_path();\n}}"
            );
            assert_posix_spawn_calls(&src, [3, 4]);
        }
    }

    #[test]
    fn posix_spawn_module_aliases() {
        let src = "use libc as c;\n\
                   use nix as n;\n\
                   use n::spawn as ns;\n\
                   fn start() {\n\
                       c::posix_spawn();\n\
                       c::posix_spawnp();\n\
                       n::spawn::posix_spawn();\n\
                       n::spawn::posix_spawnp();\n\
                       ns::posix_spawn();\n\
                       ns::posix_spawnp();\n\
                   }";
        let expected = [5, 6, 7, 8, 9, 10].map(|line| (line, "start".to_string()));
        assert_spawn_sites(src, &expected);
    }

    #[test]
    fn posix_spawn_glob_imports() {
        for imports in [
            "use libc::*;",
            "use nix::spawn::*;",
            "use nix::spawn as ns; use ns::*;",
        ] {
            let src =
                format!("{imports}\nfn start() {{\n    posix_spawn();\n    posix_spawnp();\n}}");
            assert_posix_spawn_calls(&src, [3, 4]);
        }
    }

    #[test]
    fn posix_spawn_qualified_calls_with_trivia() {
        let src = "fn start() {\n\
                       libc /* gap */ :: posix_spawn();\n\
                       libc:: /* gap */ posix_spawnp();\n\
                       nix\n\
                           :: spawn /* gap */ :: posix_spawn();\n\
                       ::nix :: spawn ::\n\
                           posix_spawnp();\n\
                   }";
        let expected = [2, 3, 4, 6].map(|line| (line, "start".to_string()));
        assert_spawn_sites(src, &expected);
    }

    #[test]
    fn posix_spawn_unrelated_modules_are_not_sites() {
        let src = "use other::spawn as os;\n\
                   use other::spawn::*;\n\
                   fn start() {\n\
                       spawn::posix_spawn();\n\
                       os::posix_spawnp();\n\
                       posix_spawn();\n\
                       posix_spawnp();\n\
                   }";
        assert_spawn_sites(src, &[]);
    }

    #[test]
    fn posix_spawn_substrings_and_doc_comments_are_not_sites() {
        let src = r"
/// libc::posix_spawn() and nix::spawn::posix_spawnp()
fn retry_posix_spawn() {}
fn start() {
    retry_posix_spawn();
    other::retry_posix_spawnp();
}
";
        assert_spawn_sites(src, &[]);
    }

    #[test]
    fn posix_spawn_helpers_are_not_sites() {
        let src = r"
use libc::{posix_spawn_file_actions_init, posix_spawnattr_init as init_attr};
fn setup() {
    posix_spawn_file_actions_init();
    libc::posix_spawn_file_actions_destroy();
    init_attr();
    libc::posix_spawnattr_destroy();
}
";
        assert_spawn_sites(src, &[]);
    }

    #[test]
    fn posix_spawn_in_literals_and_comments_are_not_sites() {
        let src = r#"
use libc::posix_spawn as launch;
fn start() {
    let _ = "libc::posix_spawn()";
    let _ = r"nix::spawn::posix_spawnp()";
    // libc::posix_spawn();
    /* nix::spawn::posix_spawnp(); launch(); */
}
"#;
        assert_spawn_sites(src, &[]);
    }

    #[test]
    fn path_modules_must_stay_within_declaring_package_roots() {
        use super::{CargoMetadata, Layout, path_modules_outside, sources_in};
        use serde_json::json;
        use std::fs;

        let dir = std::env::temp_dir().join(format!("mdkg-scan-roots-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("crates/a/src")).unwrap();
        fs::create_dir_all(dir.join("crates/a/b/src")).unwrap();
        fs::write(dir.join("crates/a/Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        fs::write(
            dir.join("crates/a/b/Cargo.toml"),
            "[package]\nname = \"b\"\n",
        )
        .unwrap();
        fs::write(dir.join("crates/a/src/inner.rs"), "pub fn ok() {}\n").unwrap();
        fs::write(dir.join("crates/a/b/src/x.rs"), "pub fn secret() {}\n").unwrap();
        fs::write(dir.join("crates/a/b/src/lib.rs"), "pub mod x;\n").unwrap();
        // Same-package #[path] and test-only cross-package #[cfg(test)] #[path] both pass;
        // production cross-package #[path] fails.
        fs::write(
            dir.join("crates/a/src/lib.rs"),
            concat!(
                "#[path = \"inner.rs\"]\n",
                "mod inner;\n",
                "#[cfg(test)]\n",
                "#[path = \"../b/src/x.rs\"]\n",
                "mod test_fixture;\n",
                "#[path = \"../b/src/x.rs\"]\n",
                "mod prod_cross;\n",
                "#[path = \"../b/src/x.rs\"]\n#[cfg(test)] mod reversed;\n",
                r#"#[path = "\x2e\u{2e}/b/src/x.rs"] mod escaped_cross;"#,
                "\n",
                r#"#[path = "inn\x65r.rs"] mod escaped_local;"#,
                "\n",
            ),
        )
        .unwrap();
        // The outer package declares a second target inside the nested member.
        fs::write(
            dir.join("crates/a/b/src/outer.rs"),
            r#"#[path = "x.rs"] mod nested;"#,
        )
        .unwrap();
        let top = dir.canonicalize().unwrap();
        let metadata: CargoMetadata = serde_json::from_value(json!({
            "version": 1,
            "workspace_root": top,
            "workspace_members": ["path+file://a", "path+file://b"],
            "packages": [
                {
                    "id": "path+file://a",
                    "name": "a",
                    "manifest_path": top.join("crates/a/Cargo.toml"),
                    "dependencies": [],
                    "targets": [{"kind": ["lib"], "src_path": top.join("crates/a/src/lib.rs")},
                        {"kind": ["bin"], "src_path": top.join("crates/a/b/src/outer.rs")}]
                },
                {
                    "id": "path+file://b",
                    "name": "b",
                    "manifest_path": top.join("crates/a/b/Cargo.toml"),
                    "dependencies": [],
                    "targets": [{"kind": ["lib"], "src_path": top.join("crates/a/b/src/lib.rs")}]
                }
            ]
        }))
        .unwrap();
        let roots = vec!["crates/*/src".to_owned(), "crates/a/b/src".to_owned()];
        let layout = Layout {
            packages: None,
            roots: Some(&roots),
        };
        let sources = sources_in(&top, &[], &layout, Some(&metadata)).unwrap();
        let outside = path_modules_outside(&top, &roots, &metadata, &sources).unwrap();
        assert_eq!(
            outside,
            vec![
                ("crates/a/b/src/outer.rs".to_owned(), 1, "x.rs".to_owned()),
                (
                    "crates/a/src/lib.rs".to_owned(),
                    6,
                    "../b/src/x.rs".to_owned()
                ),
                (
                    "crates/a/src/lib.rs".to_owned(),
                    10,
                    "../b/src/x.rs".to_owned()
                ),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
