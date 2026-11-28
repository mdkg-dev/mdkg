//! The exec sites of a kind that finds execs ([`Kind::exec`](super::Kind)):
//! the calls named in [`EXEC_CALLS`], and std's `CommandExt::exec`
//! (KEXECSCAN, docs/design/kexecscan.md). The names are exec-specific, so
//! a reference is read by its name, not by the module it's reached
//! through, the way `Command::new` is matched by its own text:
//! - a table name counts after any `::` (`libc::execve`,
//!   `nix::unistd::execv`, `crate::sys::execve`, `$crate::sys::execv`,
//!   an `extern crate libc as c;` rename's `c::execv`), with space or
//!   comments around the `::`, and alone (`execve(..)` after any `use`
//!   or glob bringing it in);
//! - a name a `use` whose last segment is a table name binds (`use
//!   libc::execvp as run;`, renames followed) counts alone or after
//!   `self::`;
//! - no local binding hides one and no binding position is excluded, so a
//!   local, parameter or associated function of that name over-counts,
//!   which fails closed; only a field or method after `.` and a
//!   definition (`fn execve`) don't count;
//! - `exec` counts as a method call or after `::` in a file with
//!   `CommandExt` in scope ([`Imports::command_ext`]).

use super::{EXEC_CALLS, Use, bound, find, space, space_back, word_before};

/// What a file's `use` items bring in for its execs.
#[derive(Debug, Default)]
pub(super) struct Imports {
    /// The names a `use` of a table name binds under a name of its own.
    renames: Vec<String>,
    /// Whether std's `CommandExt` is in scope: the file's code names it
    /// anywhere (a `use`, `as _` too, or a path), or a glob of a module
    /// named `process` or `prelude` brings it in, renames followed.
    command_ext: bool,
}

/// What `uses`, a file's `use` items, bring in for its execs; `text` is
/// the file's code with its `use` items.
pub(super) fn imports(text: &[u8], uses: &[Use]) -> Imports {
    // A `use` whose last segment is a table name, or a name already bound
    // to one, binds its own name to it; follow chains of renames.
    let mut names: Vec<String> = EXEC_CALLS.iter().map(|n| (*n).to_owned()).collect();
    loop {
        let before = names.len();
        for u in uses {
            let (Some(last), Some(name)) = (u.path.last(), &u.name) else {
                continue;
            };
            if name != "_" && names.contains(last) && !names.contains(name) {
                names.push(name.clone());
            }
        }
        if names.len() == before {
            break;
        }
    }
    let renames = names.split_off(EXEC_CALLS.len());
    let command_ext = !find(text, "CommandExt", false).is_empty()
        || ["process", "prelude"]
            .iter()
            .any(|module| !bound(uses, module, "CommandExt").1.is_empty());
    Imports {
        renames,
        command_ext,
    }
}

/// The exec sites in `text` (masked, its `use` items blanked), as offsets.
pub(super) fn sites(text: &[u8], imports: &Imports) -> Vec<usize> {
    let mut at = Vec::new();
    for name in EXEC_CALLS {
        at.extend(
            find(text, name, false)
                .into_iter()
                .filter(|&k| !after_dot(text, k)),
        );
    }
    for name in &imports.renames {
        at.extend(
            find(text, name, false)
                .into_iter()
                .filter(|&k| match qualifier(text, k) {
                    Some(word) => word == "self",
                    None => !after_dot(text, k),
                }),
        );
    }
    if imports.command_ext {
        at.extend(command_ext_execs(text));
    }
    at
}

/// Whether the name at `k` follows a `.` (a field or a method).
fn after_dot(text: &[u8], k: usize) -> bool {
    let b = space_back(text, k);
    b > 0 && text[b - 1] == b'.'
}

/// The word before `::` ahead of the name at `k`, space allowed around
/// the `::`; None when no `::` comes before it.
fn qualifier(text: &[u8], k: usize) -> Option<&str> {
    let b = space_back(text, k);
    if b < 2 || &text[b - 2..b] != b"::" {
        return None;
    }
    let word = word_before(text, space_back(text, b - 2));
    std::str::from_utf8(word).ok()
}

/// The offsets of std's `CommandExt::exec` in `text`, a file with the
/// trait in scope: each `exec` called as a method (`.exec(`, space and
/// line breaks allowed), and each `exec` after `::`, a call or a function
/// value (`CommandExt::exec`, `<Command as CommandExt>::exec`, a renamed
/// trait's `Ext::exec`). The receiver's type isn't read: in such a file
/// every type's `exec` counts. A field (`.exec` with no call), a
/// definition (`fn exec`) and a bare name don't.
fn command_ext_execs(text: &[u8]) -> Vec<usize> {
    find(text, "exec", false)
        .into_iter()
        .filter(|&k| {
            let b = space_back(text, k);
            let path = b >= 2 && &text[b - 2..b] == b"::";
            let method = b >= 1
                && text[b - 1] == b'.'
                && text.get(space(text, k + "exec".len())) == Some(&b'(');
            path || method
        })
        .collect()
}
