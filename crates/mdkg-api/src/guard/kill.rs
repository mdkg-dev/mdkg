//! The `negative-kill` check: a process group is signalled by naming it
//! as a negative process id, and `kill` reads an operand that starts with
//! `-` as an option unless an option separator (`--`) comes before it. So
//! every direct negative operand needs a `--` before it, in Rust and in
//! the repository's scripts. It reads shell lines (in scripts, and in the
//! string literals of Rust, Python and JavaScript code) and native
//! argument lists (`Command::new` with `.arg`/`.args`, a Python or
//! JavaScript argument array), including Rust's raw strings, `format!`
//! operands split over lines, comments between arguments, and the signal
//! after `-s`, `-n` or `--signal`.
//!
//! The files are every `.rs` file under the folders [`hygiene::ROOTS`]
//! names, and the scripts under `scripts/` ([`hygiene::sources`]). A
//! symbolic link there fails: it needs a person's review. The baseline
//! (`negative-kill.txt`) lists files allowed to hold such operands, each
//! with its lifetime; a listed file that holds none fails, so the list
//! only shrinks. It replaces check.sh's inline scan (XCHECK-C, row 19);
//! its self-test cases are this module's tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use super::Violation;
use super::hygiene;

/// The program's name, spelled in two parts so this file's own text holds
/// no call of it.
const KILL: &str = concat!("ki", "ll");

/// The folders a program path may start with, longest first.
const PREFIXES: [&str; 3] = ["/usr/bin/", "/bin/", ""];

/// What a line holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Finding {
    /// A negative operand with no `--` before it.
    Negative,
    /// A native call whose argument list can't be read.
    Unread,
}

/// Whether `c` is a word character (a regular expression's `\w`).
pub(super) fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether `c` is white space (a regular expression's `\s`): Unicode's,
/// and the four ASCII separators.
pub(super) fn space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// Whether `t` holds `s` at `pos`.
pub(super) fn at(t: &[char], pos: usize, s: &str) -> bool {
    (pos..).zip(s.chars()).all(|(i, c)| t.get(i) == Some(&c))
}

/// The first position at or after `pos` past white space.
pub(super) fn spaces(t: &[char], mut pos: usize) -> usize {
    while t.get(pos).is_some_and(|&c| space(c)) {
        pos += 1;
    }
    pos
}

/// `t` with white space trimmed from both ends.
fn strip(t: &[char]) -> &[char] {
    let start = t.iter().position(|&c| !space(c)).unwrap_or(t.len());
    let end = t.iter().rposition(|&c| !space(c)).map_or(start, |i| i + 1);
    &t[start..end]
}

/// The line `offset` is on, from 1.
fn line_of(t: &[char], offset: usize) -> usize {
    t[..offset].iter().filter(|&&c| c == '\n').count() + 1
}

/// A hashed Rust raw string at `pos` (`r#"…"#`, `br#`, `cr#`): its value
/// and where it ends, read without taking its contents for comments. None
/// when `pos` doesn't start one, or sits inside a word.
fn raw_literal(t: &[char], pos: usize) -> Option<(&[char], usize)> {
    if pos > 0 && word(t[pos - 1]) {
        return None;
    }
    let mut i = pos
        + if at(t, pos, "br") || at(t, pos, "cr") {
            2
        } else if at(t, pos, "r") {
            1
        } else {
            return None;
        };
    let hashes = i;
    while t.get(i) == Some(&'#') {
        i += 1;
    }
    let hashes = i - hashes;
    if hashes == 0 || t.get(i) != Some(&'"') {
        return None;
    }
    let start = i + 1;
    let end =
        (start..t.len()).find(|&j| t[j] == '"' && (1..=hashes).all(|k| t.get(j + k) == Some(&'#')));
    Some(match end {
        Some(end) => (&t[start..end], end + 1 + hashes),
        None => (&t[start..], t.len()),
    })
}

/// The first position at or after `pos` past white space and comments
/// (`//`, `#` and nested `/* */`), outside string literals.
fn skip_trivia(t: &[char], mut pos: usize) -> usize {
    while pos < t.len() {
        if space(t[pos]) {
            pos += 1;
        } else if at(t, pos, "//") || t[pos] == '#' {
            pos = (pos..t.len()).find(|&i| t[i] == '\n').unwrap_or(t.len());
        } else if at(t, pos, "/*") {
            let mut depth = 1;
            pos += 2;
            while pos < t.len() && depth > 0 {
                if at(t, pos, "/*") {
                    depth += 1;
                    pos += 2;
                } else if at(t, pos, "*/") {
                    depth -= 1;
                    pos += 2;
                } else {
                    pos += 1;
                }
            }
        } else {
            break;
        }
    }
    pos
}

/// The comma-separated expressions from `start` to the `closing`
/// character at their own level (or the end), each trimmed: nested
/// brackets, string literals and comments keep their commas.
fn expressions(t: &[char], start: usize, closing: char) -> Vec<&[char]> {
    let mut parts = Vec::new();
    let mut stack = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    let (mut begin, mut pos) = (start, start);
    while pos < t.len() {
        if quote.is_none() {
            pos = skip_trivia(t, pos);
            if pos == t.len() {
                break;
            }
            if let Some((_, end)) = raw_literal(t, pos) {
                pos = end;
                continue;
            }
        }
        let c = t[pos];
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
        } else if matches!(c, '"' | '\'' | '`') {
            quote = Some(c);
        } else if stack.is_empty() && (c == ',' || c == closing) {
            let part = strip(&t[begin..pos]);
            if !part.is_empty() {
                parts.push(part);
            }
            if c == closing {
                return parts;
            }
            begin = pos + 1;
        } else if let Some(close) = match c {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            _ => None,
        } {
            stack.push(close);
        } else if stack.last() == Some(&c) {
            stack.pop();
        }
        pos += 1;
    }
    let rest = strip(&t[begin..]);
    if !rest.is_empty() {
        parts.push(rest);
    }
    parts
}

/// The literal value of one argument expression: a string, raw string,
/// formatted string or `format!` template, through `&` and parentheses.
/// Anything else is empty, keeping its place (the signal after `-s`).
fn argument_value(e: &[char]) -> String {
    let pos = skip_trivia(e, 0);
    match e.get(pos) {
        Some('&') => return argument_value(&e[pos + 1..]),
        Some('(') => {
            let parts = expressions(e, pos + 1, ')');
            return match parts.as_slice() {
                [one] => argument_value(one),
                _ => String::new(),
            };
        }
        _ => {}
    }
    let e = &e[pos..];
    if let Some((value, _)) = raw_literal(e, 0) {
        return value.iter().collect();
    }
    if at(e, 0, "format!") {
        let open = spaces(e, "format!".len());
        if e.get(open) == Some(&'(') {
            let parts = expressions(e, open + 1, ')');
            return parts.first().map(|p| argument_value(p)).unwrap_or_default();
        }
    }
    let mut i = 0;
    while matches!(e.get(i), Some('f' | 'r' | 'b')) {
        i += 1;
    }
    match e.get(i) {
        Some(&q @ ('"' | '\'' | '`')) => e[i + 1..].iter().take_while(|&&c| c != q).collect(),
        _ => String::new(),
    }
}

/// Where an argument array starts in `t`, past `&`, `(` and `vec!`.
fn array_start(t: &[char]) -> Option<usize> {
    let mut pos = skip_trivia(t, 0);
    while matches!(t.get(pos), Some('&' | '(')) {
        pos = skip_trivia(t, pos + 1);
    }
    if at(t, pos, "vec!") {
        pos = skip_trivia(t, pos + "vec!".len());
    }
    (t.get(pos) == Some(&'[')).then_some(pos + 1)
}

/// A native call's arguments: Rust's `.arg`/`.args` chain, or the array
/// after a Python or JavaScript call's executable. None when a Python or
/// JavaScript call has no argument after its executable.
fn native_args(chunk: &[char], rust: bool) -> Option<Vec<String>> {
    if !rust {
        let comma = chunk.iter().position(|&c| c == ',')?;
        let rest = &chunk[comma + 1..];
        let start = array_start(rest).unwrap_or(0);
        return Some(
            expressions(rest, start, ']')
                .into_iter()
                .map(argument_value)
                .collect(),
        );
    }
    let mut args = Vec::new();
    let mut i = 0;
    while i < chunk.len() {
        if !at(chunk, i, ".arg") {
            i += 1;
            continue;
        }
        let plural = chunk.get(i + 4) == Some(&'s');
        let open = spaces(chunk, i + 4 + usize::from(plural));
        if chunk.get(open) != Some(&'(') {
            i += 1;
            continue;
        }
        let end = spaces(chunk, open + 1);
        let rest = &chunk[end..];
        match plural.then(|| array_start(rest)).flatten() {
            Some(array) => args.extend(
                expressions(rest, array, ']')
                    .into_iter()
                    .map(argument_value),
            ),
            None => args.push(
                expressions(rest, 0, ')')
                    .first()
                    .map(|p| argument_value(p))
                    .unwrap_or_default(),
            ),
        }
        i = end;
    }
    Some(args)
}

/// Whether `arg` is the program, by any of its paths.
fn program(arg: &str) -> bool {
    PREFIXES.iter().any(|p| arg.strip_prefix(p) == Some(KILL))
}

/// A signal option's value given in one word: `-TERM`, `-9`.
fn signal(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    let mut chars = rest.chars();
    match chars.next() {
        Some('A'..='Z') => chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
        Some('0'..='9') => rest.len() <= 2 && chars.all(|c| c.is_ascii_digit()),
        _ => false,
    }
}

/// Whether `arg` is a negative process id: `-` and a digit, or the start
/// of an expansion (`$`, `{`, `%`).
fn negative(arg: &str) -> bool {
    let mut chars = arg.chars();
    chars.next() == Some('-') && matches!(chars.next(), Some('0'..='9' | '$' | '{' | '%'))
}

/// Whether the arguments (the program's name first, or not) pass a
/// negative operand before any `--`.
fn unsafe_args(args: &[String]) -> bool {
    let mut args = args;
    if args.first().is_some_and(|a| program(a)) {
        args = &args[1..];
    }
    match args.first().map(String::as_str) {
        Some("-s" | "-n" | "--signal") => args = &args[args.len().min(2)..],
        Some(first) if signal(first) => args = &args[1..],
        _ => {}
    }
    for arg in args {
        if arg == "--" {
            return false;
        }
        if negative(arg) {
            return true;
        }
    }
    false
}

/// A POSIX shell's words of `s`, `#` comments dropped, as Python's
/// `shlex.split(s, comments=True)` splits them (a `#` inside a word starts
/// a comment too). None for an unclosed quote or a trailing escape.
fn shell_words(s: &[char]) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Between,
        Word,
        Quote(char),
        Escape,
    }
    let blank = |c: char| matches!(c, ' ' | '\t' | '\r' | '\n');
    let mut words = Vec::new();
    let mut i = 0;
    loop {
        let mut token = String::new();
        let mut quoted = false;
        let mut state = State::Between;
        let mut resume = State::Word;
        loop {
            let c = s.get(i).copied();
            if c.is_some() {
                i += 1;
            }
            match (state, c) {
                (State::Quote(_), None) | (State::Escape, None) => return None,
                (_, None) => break,
                (State::Between | State::Word, Some(c)) if blank(c) => {
                    state = State::Between;
                    if !token.is_empty() || quoted {
                        break;
                    }
                }
                (State::Between | State::Word, Some('#')) => {
                    while i < s.len() && s[i] != '\n' {
                        i += 1;
                    }
                    i = (i + 1).min(s.len());
                    let word = state == State::Word;
                    state = State::Between;
                    if word && (!token.is_empty() || quoted) {
                        break;
                    }
                }
                (State::Between | State::Word, Some('\\')) => {
                    resume = State::Word;
                    state = State::Escape;
                }
                (State::Between | State::Word, Some(q @ ('"' | '\''))) => state = State::Quote(q),
                (State::Between | State::Word, Some(c)) => {
                    token.push(c);
                    state = State::Word;
                }
                (State::Quote(q), Some(c)) => {
                    quoted = true;
                    if c == q {
                        state = State::Word;
                    } else if c == '\\' && q == '"' {
                        resume = state;
                        state = State::Escape;
                    } else {
                        token.push(c);
                    }
                }
                (State::Escape, Some(c)) => {
                    if let State::Quote(q) = resume
                        && c != '\\'
                        && c != q
                    {
                        token.push('\\');
                    }
                    token.push(c);
                    state = resume;
                }
            }
        }
        if token.is_empty() && !quoted {
            return Some(words);
        }
        words.push(token);
    }
}

/// The words of `s` when its quotes don't close (a fragment of a host
/// language's string): each run of characters that are neither space nor
/// a quote, so the operands' starts are still read.
fn loose_words(s: &[char]) -> Vec<String> {
    s.split(|&c| space(c) || c == '"' || c == '\'')
        .filter(|w| !w.is_empty())
        .map(|w| w.iter().collect())
        .collect()
}

/// `t` as a shell reads it out of a string literal: a backslash-newline
/// joined, `\"` a quote and `\n` a newline. Each character's offset in `t`.
fn shell_text(t: &[char]) -> (Vec<char>, Vec<usize>) {
    let mut chars = Vec::with_capacity(t.len());
    let mut offsets = Vec::with_capacity(t.len());
    let mut pos = 0;
    while pos < t.len() {
        if at(t, pos, "\\\n") {
            pos += 2;
            continue;
        }
        if t[pos] == '\\' && matches!(t.get(pos + 1), Some('"' | 'n')) {
            chars.push(if t[pos + 1] == '"' { '"' } else { '\n' });
            offsets.push(pos);
            pos += 2;
        } else {
            chars.push(t[pos]);
            offsets.push(pos);
            pos += 1;
        }
    }
    (chars, offsets)
}

/// A shell call of the program at `p`, not inside a word, a file name or
/// an option: where its arguments start and end (at a newline, `;`, `|`
/// or `&`).
fn shell_call(t: &[char], p: usize) -> Option<(usize, usize)> {
    if p > 0 && (word(t[p - 1]) || matches!(t[p - 1], '.' | '-')) {
        return None;
    }
    let prefix = PREFIXES
        .iter()
        .find(|prefix| at(t, p, prefix) && at(t, p + prefix.len(), KILL))?;
    let mut start = p + prefix.len() + KILL.len();
    if !matches!(t.get(start), Some(' ' | '\t')) {
        return None;
    }
    while matches!(t.get(start), Some(' ' | '\t')) {
        start += 1;
    }
    let end = (start..t.len())
        .find(|&i| matches!(t[i], '\n' | ';' | '|' | '&'))
        .unwrap_or(t.len());
    Some((start, end))
}

/// A native call of the program at `p`: Rust's `Command::new("…")`
/// (directly or through `system_tool(…)`), or a quoted program name
/// followed by a comma (Python's or JavaScript's argument list). Where
/// the match ends, and whether it's Rust's.
fn native_call(t: &[char], p: usize) -> Option<(usize, bool)> {
    let quoted_program = |q: usize, quotes: &[char]| {
        if !t.get(q).is_some_and(|c| quotes.contains(c)) {
            return None;
        }
        let prefix = PREFIXES
            .iter()
            .find(|prefix| at(t, q + 1, prefix) && at(t, q + 1 + prefix.len(), KILL))?;
        let close = q + 1 + prefix.len() + KILL.len();
        t.get(close)
            .is_some_and(|c| quotes.contains(c))
            .then_some(close + 1)
    };
    if (p == 0 || !word(t[p - 1])) && at(t, p, "Command::new") {
        let open = spaces(t, p + "Command::new".len());
        if t.get(open) == Some(&'(') {
            let mut q = spaces(t, open + 1);
            if at(t, q, "system_tool") {
                let inner = spaces(t, q + "system_tool".len());
                if t.get(inner) == Some(&'(') {
                    q = spaces(t, inner + 1);
                }
            }
            if let Some(end) = quoted_program(q, &['"']) {
                return Some((end, true));
            }
        }
    }
    let end = quoted_program(p, &['"', '\''])?;
    let comma = spaces(t, end);
    (t.get(comma) == Some(&',')).then_some((comma + 1, false))
}

/// Where a native call's argument construction ends: its first
/// `.status(`, `.spawn(` or `.output(`.
fn construction_end(chunk: &[char]) -> usize {
    (0..chunk.len())
        .find(|&i| {
            chunk[i] == '.'
                && ["status", "spawn", "output"].iter().any(|name| {
                    at(chunk, i + 1, name)
                        && chunk.get(spaces(chunk, i + 1 + name.len())) == Some(&'(')
                })
        })
        .unwrap_or(chunk.len())
}

/// Each line of `text` with a negative operand and no `--` before it: in
/// a shell call (a script's, or a string literal's), or in a native
/// call's arguments up to its statement's `;`.
pub(super) fn violations(text: &str) -> BTreeMap<usize, Finding> {
    let t: Vec<char> = text.chars().collect();
    let mut found = BTreeMap::new();
    let (shell, offsets) = shell_text(&t);
    let mut p = 0;
    while p < shell.len() {
        let Some((start, end)) = shell_call(&shell, p) else {
            p += 1;
            continue;
        };
        let operands = &shell[start..end];
        let words = shell_words(operands).unwrap_or_else(|| loose_words(operands));
        if unsafe_args(&words) {
            found.insert(line_of(&t, offsets[p]), Finding::Negative);
        }
        p = end;
    }
    let mut p = 0;
    while p < t.len() {
        let Some((end, rust)) = native_call(&t, p) else {
            p += 1;
            continue;
        };
        let parts = expressions(&t, p, ';');
        let mut chunk: Vec<char> = Vec::new();
        for (i, part) in parts.iter().enumerate() {
            if i > 0 {
                chunk.push(',');
            }
            chunk.extend_from_slice(part);
        }
        chunk.truncate(construction_end(&chunk));
        let line = line_of(&t, p);
        match native_args(&chunk, rust) {
            Some(args) if unsafe_args(&args) => {
                found.insert(line, Finding::Negative);
            }
            Some(_) => {}
            None => {
                found.entry(line).or_insert(Finding::Unread);
            }
        }
        p = end;
    }
    found
}

/// A scanned file's text, or None when it's gone since the walk. Any
/// other error, a folder's included, is the caller's: an unreadable source
/// is never skipped.
fn read_source(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// The check at `top`: each file's lines with a negative operand and no
/// `--`, a symbolic link where a source should be, and each entry of the
/// baseline `name` (`listed`) whose file holds no such operand.
pub(super) fn check(
    top: &Path,
    name: &str,
    listed: &BTreeSet<String>,
) -> io::Result<Vec<Violation>> {
    let at = |file: &str, line: Option<usize>, entry: Option<String>, message: String| Violation {
        rule: name.to_owned(),
        path: Some(file.to_owned()),
        line,
        entry,
        message,
    };
    let mut wrong = Vec::new();
    let mut holding = BTreeSet::new();
    for (file, link) in hygiene::sources(top)? {
        if !(file.ends_with(".rs") || file.starts_with("scripts/")) {
            continue;
        }
        if link {
            let message = format!("{file}: source symlink needs review");
            wrong.push(at(&file, None, None, message));
            continue;
        }
        let Some(text) = read_source(&top.join(&file))? else {
            continue;
        };
        let found = violations(&text);
        if found.is_empty() {
            continue;
        }
        holding.insert(file.clone());
        if listed.contains(&file) {
            continue;
        }
        for (line, finding) in found {
            let message = match finding {
                Finding::Negative => {
                    format!("{file}:{line}: negative process id requires -- before the operand")
                }
                Finding::Unread => format!(
                    "{file}:{line}: the arguments of this call of the program can't be read: \
                     write them as a literal list"
                ),
            };
            wrong.push(at(&file, Some(line), None, message));
        }
    }
    for entry in listed.difference(&holding) {
        let message = format!(
            "{entry} holds no negative process id without -- now: take it out of {name} (the \
             list only shrinks)"
        );
        wrong.push(at(entry, None, Some(entry.clone()), message));
    }
    Ok(wrong)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `template` with each `@` the program's name, so this file's text
    /// holds no call of it (as the scan it replaces spelled its cases).
    fn k(template: &str) -> String {
        template.replace('@', KILL)
    }

    fn flagged(text: &str) -> bool {
        !violations(text).is_empty()
    }

    /// Rust's call of the program.
    fn command() -> String {
        k("Command::new(\"@\")")
    }

    #[test]
    fn a_shell_signal_needs_the_separator() {
        for signal in ["-TERM", "-9", "-s TERM"] {
            let bad = k(&format!("@ {signal} \"-$group\""));
            let good = k(&format!("@ {signal} -- \"-$group\""));
            assert!(flagged(&bad), "{bad}");
            assert!(!flagged(&good), "{good}");
        }
    }

    #[test]
    fn a_rust_format_operand_over_lines_needs_the_separator() {
        for operand in ["-1234", "-{pgid}", "-{}"] {
            let bad = format!(
                "{}\n.args([\"-KILL\", &format!(\"{operand}\", id)]).status();",
                command()
            );
            let good = format!(
                "{}\n.args([\"-KILL\", \"--\", &format!(\"{operand}\", id)]).status();",
                command()
            );
            assert!(flagged(&bad), "{bad}");
            assert!(!flagged(&good), "{good}");
        }
    }

    #[test]
    fn a_python_array_needs_the_separator() {
        let bad = k("subprocess.run([\"@\", \"-9\", f\"-{group}\"])");
        assert!(flagged(&bad));
        assert!(!flagged(&bad.replace("\"-9\",", "\"-9\", \"--\",")));
    }

    #[test]
    fn a_liveness_probe_and_a_late_separator() {
        assert!(!flagged(&format!(
            "{}.args([\"-0\", pid]).status();",
            command()
        )));
        assert!(!flagged(&k("@ -0 \"$pid\"")));
        assert!(
            flagged(&k("@ -TERM -1234 --")),
            "late separator must not waive a negative operand"
        );
    }

    #[test]
    fn a_signal_option_with_an_unknown_value_keeps_its_place() {
        let forms = [
            (k("subprocess.run([\"@\", {args}])"), "f\"-{group}\""),
            (k("spawn(\"@\", [{args}]);"), "`-${group}`"),
            (
                format!("{}.args([{{args}}]).status();", command()),
                "&format!(\"-{}\", group)",
            ),
        ];
        for (form, operand) in &forms {
            for signal in ["signal", "choose_signal(a, b)"] {
                for option in ["-s", "-n", "--signal"] {
                    let args = format!("\"{option}\", {signal}, {operand}");
                    let bad = form.replace("{args}", &args);
                    let good = form.replace(
                        "{args}",
                        &args.replace(&format!(", {operand}"), &format!(", \"--\", {operand}")),
                    );
                    assert!(flagged(&bad), "{bad}");
                    assert!(!flagged(&good), "{good}");
                }
            }
        }
    }

    #[test]
    fn a_chain_of_single_arguments_needs_the_separator() {
        let bad = format!(
            "{}.arg(\"-s\").arg(signal).arg(format!(\"-{{}}\", group)).status();",
            command()
        );
        assert!(flagged(&bad), "{bad}");
        assert!(!flagged(
            &bad.replace(".arg(format!", ".arg(\"--\").arg(format!")
        ));
    }

    #[test]
    fn comments_between_arguments_keep_their_commas() {
        for comment in [
            "/* process group */",
            "/* nested /* ,; */ comment */",
            "// process group,;\n",
        ] {
            let bad = format!(
                "{}.args([\"-s\", signal, {comment} &format!(\"-{{}}\", group)]).status();",
                command()
            );
            let good = bad.replace("signal,", "signal, \"--\",");
            assert!(flagged(&bad), "{bad}");
            assert!(!flagged(&good), "{good}");
            let bad = format!(
                "{}.arg(\"-s\").arg(signal).arg(format!({comment} \"-{{}}\", group)).status();",
                command()
            );
            assert!(flagged(&bad), "{bad}");
            assert!(!flagged(
                &bad.replace(".arg(format!", ".arg(\"--\").arg(format!")
            ));
        }
    }

    #[test]
    fn a_parenthesized_operand_is_read_through() {
        for wrapper in ["({operand})", "(({operand}))", "(# group,;\n {operand})"] {
            let operand = wrapper.replace("{operand}", "f\"-{group}\"");
            let bad = k(&format!(
                "subprocess.run([\"@\", \"-s\", signal, {operand}])"
            ));
            assert!(flagged(&bad), "{bad}");
            assert!(!flagged(&bad.replace("signal,", "signal, \"--\",")));
        }
    }

    #[test]
    fn an_array_behind_a_comment_a_reference_or_vec_is_read() {
        for header in [" /* group,; */ [", "(& [", "vec!["] {
            let trailer = if header.starts_with('(') { "))" } else { ")" };
            let bad = format!(
                "{}.args({header}\"-s\", signal, format!(\"-{{}}\", group)]{trailer}.status();",
                command()
            );
            assert!(flagged(&bad), "{bad}");
            assert!(!flagged(&bad.replace("signal,", "signal, \"--\",")));
        }
    }

    #[test]
    fn raw_strings_are_read_by_their_hashes() {
        for hashes in ["", "#", "##", "###"] {
            let raw = |value: &str| format!("r{hashes}\"{value}\"{hashes}");
            let args = format!("{}, signal, {}", raw("-s"), raw("-1234"));
            let bad = format!("{}.args([{args}]).status();", command());
            let good = bad.replace("signal,", &format!("signal, {},", raw("--")));
            assert!(flagged(&bad), "{bad}");
            assert!(!flagged(&good), "{good}");
        }
        let args = "r##\"-s\"##, r##\"TERM \"# // /* ,;\"##, r##\"-1234\"##";
        let bad = format!("{}.args([{args}]).status();", command());
        assert!(flagged(&bad), "{bad}");
        assert!(!flagged(
            &bad.replace(", r##\"-1234\"##", ", r#\"--\"#, r##\"-1234\"##")
        ));
    }

    #[test]
    fn a_source_gone_since_the_walk_is_skipped_and_a_folder_is_not() {
        let dir =
            std::env::temp_dir().join(format!("mdkg-guard-kill-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(&dir).expect("a temporary folder");
        let path = dir.join("deleted.rs");
        fs::write(&path, "ordinary source").expect("a source");
        assert_eq!(
            read_source(&path).expect("readable").as_deref(),
            Some("ordinary source")
        );
        fs::remove_file(&path).expect("removed");
        assert_eq!(read_source(&path).expect("gone"), None);
        assert!(
            read_source(&dir).is_err(),
            "unreadable source must not be skipped"
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn shell_words_split_as_a_posix_shell() {
        let words = |s: &str| shell_words(&s.chars().collect::<Vec<_>>());
        assert_eq!(
            words("-s TERM -- \"-$g\" # a, b").expect("closed"),
            ["-s", "TERM", "--", "-$g"]
        );
        assert_eq!(words("a#b c").expect("closed"), ["a"]);
        assert_eq!(
            words("'' \"x\\\"y\" \\z").expect("closed"),
            ["", "x\"y", "z"]
        );
        assert_eq!(words("\"a\\b\"").expect("closed"), ["a\\b"]);
        assert_eq!(words("\"open"), None);
        assert_eq!(words("end\\"), None);
        assert_eq!(
            loose_words(&"-9 \"-$g".chars().collect::<Vec<_>>()),
            ["-9", "-$g"]
        );
    }

    #[test]
    fn an_unquoted_or_mismatched_operand_list_still_reads_its_operands() {
        // The surrounding string's quote doesn't close: the loose words
        // still find the operand.
        assert!(flagged(&k("\"@ -9 \"-$group\" x\"")));
        let line = k("let a = 1;\nlet b = \"sudo @ -9 -$pid\";\n");
        assert_eq!(
            violations(&line).into_iter().collect::<Vec<_>>(),
            [(2, Finding::Negative)]
        );
        assert!(!flagged(&k("pkill -9 -1; x.@ -9 -1; my-@ -9 -1")));
    }

    /// A repository with guard.toml enabling `negative-kill` and its
    /// baseline holding `listed`.
    fn repo(listed: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mdkg-guard-kill-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(dir.join("guard")).expect("baselines");
        fs::create_dir_all(dir.join("crates/a/src")).expect("a crate");
        fs::create_dir_all(dir.join("scripts")).expect("scripts");
        fs::write(
            dir.join("guard.toml"),
            "baselines = \"guard\"\nchecks = [\"negative-kill\"]\n",
        )
        .expect("guard.toml");
        fs::write(dir.join("guard/negative-kill.txt"), listed).expect("the baseline");
        fs::write(dir.join("crates/a/src/lib.rs"), "pub fn a() {}\n").expect("a source");
        dir
    }

    fn run(dir: &Path) -> Vec<Violation> {
        super::super::check(dir, super::super::Check::NegativeKill, None)
            .expect("the check runs")
            .expect("it needs no measurement")
    }

    #[test]
    fn planted_operands_fail_the_guard_until_listed() {
        let dir = repo("# none\n");
        assert_eq!(run(&dir), []);
        // A script's shell call.
        fs::write(
            dir.join("scripts/stop.sh"),
            k("#!/bin/sh\n\n@ -TERM \"-$pgid\"\n"),
        )
        .expect("a script");
        // A Rust call, in a test file outside src too.
        fs::create_dir_all(dir.join("crates/a/tests")).expect("tests");
        fs::write(
            dir.join("crates/a/tests/t.rs"),
            format!(
                "fn f() {{\n    {}\n        .args([\"-9\", &format!(\"-{{}}\", g)])\n        .status();\n}}\n",
                command()
            ),
        )
        .expect("a test");
        // Not scanned: a script outside scripts/, and a Python file in a crate.
        fs::write(dir.join("crates/a/x.py"), k("os.system('@ -9 -1')\n")).expect("python");
        let found = run(&dir);
        let at: Vec<_> = found
            .iter()
            .map(|v| (v.path.clone().unwrap_or_default(), v.line))
            .collect();
        assert_eq!(
            at,
            [
                ("crates/a/tests/t.rs".to_owned(), Some(2)),
                ("scripts/stop.sh".to_owned(), Some(3)),
            ],
            "{found:?}"
        );
        assert!(found[0].message.contains("requires -- before the operand"));
        assert_eq!(found[0].rule, "negative-kill.txt");
        // Listed with a lifetime, the script passes; an entry holding
        // none fails.
        fs::write(
            dir.join("guard/negative-kill.txt"),
            "scripts/stop.sh { permanent = \"reviewed\" }\ncrates/a/src/lib.rs { permanent = \"x\" }\n",
        )
        .expect("the baseline");
        let found = run(&dir);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].path.as_deref(), Some("crates/a/tests/t.rs"));
        assert_eq!(found[1].entry.as_deref(), Some("crates/a/src/lib.rs"));
        assert!(found[1].message.contains("the list only shrinks"));
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_symlinked_source_fails_the_guard() {
        let dir = repo("# none\n");
        std::os::unix::fs::symlink("../crates/a/src/lib.rs", dir.join("scripts/link.rs"))
            .expect("a link");
        let found = run(&dir);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path.as_deref(), Some("scripts/link.rs"));
        assert!(found[0].message.contains("source symlink needs review"));
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}
