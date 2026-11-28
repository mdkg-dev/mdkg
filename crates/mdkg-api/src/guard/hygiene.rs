//! The `test-hygiene` check: three test habits that pass on a developer's
//! Mac and fail on public CI, caught by reading the text. Cheap and
//! incomplete by design: a run in CI's environment is the real check of
//! each.
//! - A git commit with no identity in reach. macOS's git makes one up
//!   from the account; Linux's refuses. A Rust file that runs a commit
//!   must name an identity itself (`user.name`/`user.email`, or the
//!   `GIT_AUTHOR_*`/`GIT_COMMITTER_*` variables), unless the baseline
//!   (`test-hygiene.txt`) lists it: a file whose commits get an identity
//!   from a helper in another file, or that only names a command. Each
//!   row needs a lifetime, and a row whose file no longer commits without
//!   an identity fails, so the list only shrinks.
//! - A path climbing to this repository's own `.mdkg`. The public
//!   export's graph is a fresh `mdkg init`, so a test reading it needs a
//!   guard within [`WINDOW`] lines: one that prints "skipped", or handles
//!   `NotFound`.
//! - `env` with a working-directory option (GNU's only; BSD's has none),
//!   or running the shell's `command` builtin (BSD's finds it as
//!   `/usr/bin/command`, GNU's can't).
//!
//! The files are those under [`ROOTS`] with a [`SUFFIXES`] extension,
//! read in process by walking the folders ([`sources`]); symbolic links
//! aren't read. It replaces check.sh's inline scan (XCHECK-C, row 20);
//! its self-test cases are this module's tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;

use super::Violation;
use super::kill::{at, space, spaces, word};

/// The folders both text checks walk, from the repository root: where
/// the repository's Rust, test and script sources are tracked.
pub(super) const ROOTS: [&str; 3] = ["crates", "conformance", "scripts"];

/// The extensions of the sources the text checks read.
pub(super) const SUFFIXES: [&str; 6] = ["rs", "sh", "py", "mjs", "js", "rb"];

/// How many lines before and after a read of the own graph its guard may
/// be.
pub(super) const WINDOW: usize = 15;

/// Each source under [`ROOTS`] with a [`SUFFIXES`] extension, by its path
/// from `top` (with `/`), and whether it's a symbolic link. Read by
/// walking the folders, without following links; a root that's missing
/// is skipped, and one that's a link is refused. Other special files
/// aren't sources.
pub(super) fn sources(top: &Path) -> io::Result<BTreeMap<String, bool>> {
    let mut out = BTreeMap::new();
    for root in ROOTS {
        let dir = match super::repository_path(top, Path::new(root)) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("{root}: {}", e.kind()))),
        };
        if fs::symlink_metadata(&dir)?.is_dir() {
            walk(&dir, root, &mut out)?;
        }
    }
    Ok(out)
}

fn walk(dir: &Path, rel: &str, out: &mut BTreeMap<String, bool>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        let path = format!("{rel}/{}", name.to_string_lossy());
        if kind.is_dir() {
            walk(&entry.path(), &path, out)?;
        } else if (kind.is_file() || kind.is_symlink())
            && Path::new(&name)
                .extension()
                .is_some_and(|x| SUFFIXES.iter().any(|s| x == *s))
        {
            out.insert(path, kind.is_symlink());
        }
    }
    Ok(())
}

/// What a line breaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Problem {
    /// A commit with no identity in the file.
    Identity,
    /// A read of the repository's own graph with no guard near.
    OwnGraph,
    /// `env` with a working-directory option, or running `command`.
    Env,
}

impl Problem {
    fn message(self) -> &'static str {
        match self {
            Problem::Identity => {
                "commits with no git identity in this file (CI's Linux git refuses; name one, as \
                 -c user.name=…)"
            }
            Problem::OwnGraph => {
                "reads this repository's own .mdkg with no guard (print \"skipped\" or handle \
                 NotFound: the public export's graph is fresh)"
            }
            Problem::Env => {
                "env's -C/--chdir is GNU-only, and env can't run the `command` builtin on Linux; \
                 use git -C or cd"
            }
        }
    }
}

/// `text`'s lines, split where Python's `str.splitlines` splits them, so
/// line numbers match the scan this replaces.
fn lines(text: &str) -> Vec<Vec<char>> {
    let t: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < t.len() {
        let c = t[i];
        if matches!(
            c,
            '\n' | '\r'
                | '\x0b'
                | '\x0c'
                | '\x1c'
                | '\x1d'
                | '\x1e'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        ) {
            out.push(t[start..i].to_vec());
            i += if c == '\r' && t.get(i + 1) == Some(&'\n') {
                2
            } else {
                1
            };
            start = i;
        } else {
            i += 1;
        }
    }
    if start < t.len() {
        out.push(t[start..].to_vec());
    }
    out
}

/// Whether `t` at `p` starts a word (`\b` before a word character).
fn boundary(t: &[char], p: usize) -> bool {
    p == 0 || !word(t[p - 1])
}

/// Whether `t` holds the whole word `w` at `p`.
fn whole_word(t: &[char], p: usize, w: &str) -> bool {
    boundary(t, p) && at(t, p, w) && t.get(p + w.chars().count()).is_none_or(|&c| !word(c))
}

/// Whether `t` names an identity for a commit.
fn identity(text: &str) -> bool {
    [
        "user.name",
        "user.email",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
    ]
    .iter()
    .any(|s| text.contains(s))
}

/// Whether the line runs a commit with an option: an argument list's
/// `"commit", "-…"`, or `git [-c x]… commit -…` in a command line.
fn commit(t: &[char]) -> bool {
    (0..t.len()).any(|p| {
        if at(t, p, "\"commit\",") {
            let q = spaces(t, p + "\"commit\",".len());
            return at(t, q, "\"-")
                && t.get(q + 2)
                    .is_some_and(|&c| c.is_ascii_lowercase() || c == '-');
        }
        if !(boundary(t, p) && at(t, p, "git")) {
            return false;
        }
        let mut q = p + 3;
        loop {
            let s = spaces(t, q);
            if s == q {
                return false;
            }
            if at(t, s, "-c") || at(t, s, "-C") {
                let v = spaces(t, s + 2);
                let end = (v..t.len()).find(|&i| space(t[i])).unwrap_or(t.len());
                if v == s + 2 || end == v {
                    return false;
                }
                q = end;
                continue;
            }
            if !at(t, s, "commit") {
                return false;
            }
            let dash = spaces(t, s + "commit".len());
            return dash > s + "commit".len() && t.get(dash) == Some(&'-');
        }
    })
}

/// The number of `../` at `q`, and where they end.
fn climbs(t: &[char], mut q: usize) -> (usize, usize) {
    let mut n = 0;
    while at(t, q, "../") {
        n += 1;
        q += 3;
    }
    (n, q)
}

/// Whether the line reads the own graph by a relative path: a `join`,
/// `include_str!` or `include_bytes!` of `"../…/.mdkg"`, or a
/// `join("../..")` followed by `.join(".mdkg…")`.
fn own_graph(t: &[char]) -> bool {
    (0..t.len()).any(|p| {
        let joined = boundary(t, p) && at(t, p, "join(");
        let open = if joined {
            p + "join(".len()
        } else if at(t, p, "include_str!(") {
            p + "include_str!(".len()
        } else if at(t, p, "include_bytes!(") {
            p + "include_bytes!(".len()
        } else {
            return false;
        };
        let quote = spaces(t, open);
        if t.get(quote) != Some(&'"') {
            return false;
        }
        let (n, after) = climbs(t, quote + 1);
        if n > 0 && at(t, after, ".mdkg") && matches!(t.get(after + 5), Some('/' | '"')) {
            return true;
        }
        if !joined || !at(t, after, "..\"") {
            return false;
        }
        let close = spaces(t, after + 3);
        if t.get(close) != Some(&')') {
            return false;
        }
        let next = spaces(t, close + 1);
        if !at(t, next, ".join(") {
            return false;
        }
        let quote = spaces(t, next + ".join(".len());
        at(t, quote, "\".mdkg")
    })
}

/// The names `text`'s `let` statements bind to the repository's top: a
/// value from `CARGO_MANIFEST_DIR`, climbed with `.join("../..")`.
fn tops(text: &str) -> BTreeSet<String> {
    let t: Vec<char> = text.chars().collect();
    let mut names = BTreeSet::new();
    let mut p = 0;
    while p < t.len() {
        match top_binding(&t, p) {
            Some((name, end)) => {
                names.insert(name);
                p = end;
            }
            None => p += 1,
        }
    }
    names
}

/// A `let [mut] name = …CARGO_MANIFEST_DIR….join("..[/..]")` at `p`
/// within one statement: the name, and where the climb ends.
fn top_binding(t: &[char], p: usize) -> Option<(String, usize)> {
    if !boundary(t, p) || !at(t, p, "let") {
        return None;
    }
    let s = spaces(t, p + 3);
    if s == p + 3 {
        return None;
    }
    let after_mut = (at(t, s, "mut") && spaces(t, s + 3) > s + 3).then(|| spaces(t, s + 3));
    after_mut
        .into_iter()
        .chain([s])
        .find_map(|n| top_value(t, n))
}

/// The variable cargo names a package's folder in, spelled in two parts
/// so this file holds no build path to the drift test.
const MANIFEST: &str = concat!("CARGO_MANIFEST", "_DIR");

/// The rest of [`top_binding`] from the name at `n`.
fn top_value(t: &[char], n: usize) -> Option<(String, usize)> {
    let end = (n..t.len()).find(|&i| !word(t[i])).unwrap_or(t.len());
    if end == n {
        return None;
    }
    let eq = spaces(t, end);
    if t.get(eq) != Some(&'=') {
        return None;
    }
    let stop = (eq + 1..t.len()).find(|&i| t[i] == ';').unwrap_or(t.len());
    let manifest = (eq + 1..stop).find(|&i| at(t, i, MANIFEST))?;
    let climb = (manifest + MANIFEST.len()..stop).find_map(|i| climb_up(t, i))?;
    Some((t[n..end].iter().collect(), climb))
}

/// A `.join("..")` (or `"../.."`, a trailing `/` allowed) at `i`: where
/// it ends.
fn climb_up(t: &[char], i: usize) -> Option<usize> {
    if !at(t, i, ".join(") {
        return None;
    }
    let quote = spaces(t, i + ".join(".len());
    if !at(t, quote, "\"..") {
        return None;
    }
    let mut q = quote + 3;
    while at(t, q, "/..") {
        q += 3;
    }
    if t.get(q) == Some(&'/') {
        q += 1;
    }
    if t.get(q) != Some(&'"') {
        return None;
    }
    let close = spaces(t, q + 1);
    (t.get(close) == Some(&')')).then_some(close + 1)
}

/// Whether the line joins `.mdkg` onto one of `tops`: `top.join(".mdkg…")`
/// or `top.join(format!(".mdkg…"))`.
fn joins_top(t: &[char], tops: &BTreeSet<String>) -> bool {
    (0..t.len()).any(|p| {
        boundary(t, p)
            && tops.iter().any(|name| {
                if !at(t, p, name) {
                    return false;
                }
                let dot = spaces(t, p + name.chars().count());
                if !at(t, dot, ".join(") {
                    return false;
                }
                let arg = spaces(t, dot + ".join(".len());
                let formatted = {
                    let f = if t.get(arg) == Some(&'&') {
                        arg + 1
                    } else {
                        arg
                    };
                    at(t, f, "format!(").then(|| spaces(t, f + "format!(".len()))
                };
                formatted
                    .into_iter()
                    .chain([arg])
                    .any(|q| at(t, q, "\".mdkg"))
            })
    })
}

/// Whether the line names a guard: the whole word `skipped` or
/// `NotFound`.
fn guarded(t: &[char]) -> bool {
    (0..t.len()).any(|p| whole_word(t, p, "skipped") || whole_word(t, p, "NotFound"))
}

/// Whether the line runs `env` with a working-directory option or the
/// `command` builtin, past any options and assignments before it.
fn gnu_env(t: &[char]) -> bool {
    (0..t.len()).any(|p| {
        if p > 0 && (word(t[p - 1]) || matches!(t[p - 1], '.' | '/' | '-')) {
            return false;
        }
        let start = if at(t, p, "/usr/bin/env") {
            p + "/usr/bin/env".len()
        } else if at(t, p, "env") {
            p + "env".len()
        } else {
            return false;
        };
        env_runs_away(t, start)
    })
}

/// From just after `env`: whether, past its options (`-x`, `-u NAME`) and
/// assignments, a word is `-…C…`, `--chdir` or `command`.
fn env_runs_away(t: &[char], start: usize) -> bool {
    let alnum = |c: &char| c.is_ascii_alphanumeric();
    let mut frontier = vec![start];
    let mut seen = BTreeSet::new();
    while let Some(q) = frontier.pop() {
        if !seen.insert(q) {
            continue;
        }
        let s = spaces(t, q);
        if s == q {
            continue;
        }
        // The word that ends the match.
        let run = t[(s + 1).min(t.len())..]
            .iter()
            .take_while(|c| alnum(c))
            .collect::<Vec<_>>();
        if t.get(s) == Some(&'-') && run.contains(&&'C') {
            return true;
        }
        for (w, len) in [("--chdir", 7), ("command", 7)] {
            if at(t, s, w) && t.get(s + len).is_none_or(|&c| !word(c)) {
                return true;
            }
        }
        // An option or assignment before it, each ending at white space.
        let nonspace_end = |from: usize| (from..t.len()).find(|&i| space(t[i])).unwrap_or(t.len());
        if t.get(s) == Some(&'-') && !run.is_empty() {
            frontier.push(s + 1 + run.len());
        }
        if at(t, s, "-u") {
            let v = spaces(t, s + 2);
            if v > s + 2 && v < t.len() {
                frontier.push(nonspace_end(v));
            }
        }
        if t.get(s)
            .is_some_and(|&c| c.is_ascii_alphabetic() || c == '_')
        {
            let name = (s + 1..t.len())
                .find(|&i| !(t[i].is_ascii_alphanumeric() || t[i] == '_'))
                .unwrap_or(t.len());
            if t.get(name) == Some(&'=') {
                frontier.push(nonspace_end(name + 1));
            }
        }
    }
    false
}

/// `text`'s problems, by line: in a Rust file (`path` ends `.rs`), its
/// first commit with no identity in the file (unless `exempt`), and each
/// unguarded read of the own graph; in any file, each line running GNU's
/// `env` habits.
pub(super) fn problems(path: &str, text: &str, exempt: bool) -> Vec<(usize, Problem)> {
    let lines = lines(text);
    let mut found = Vec::new();
    if path.ends_with(".rs") {
        if !exempt
            && !identity(text)
            && let Some(n) = lines.iter().position(|l| commit(l))
        {
            found.push((n + 1, Problem::Identity));
        }
        let tops = tops(text);
        for (i, line) in lines.iter().enumerate() {
            if own_graph(line) || (!tops.is_empty() && joins_top(line, &tops)) {
                let near = &lines[i.saturating_sub(WINDOW)..(i + 1 + WINDOW).min(lines.len())];
                if !near.iter().any(|l| guarded(l)) {
                    found.push((i + 1, Problem::OwnGraph));
                }
            }
        }
    }
    for (i, line) in lines.iter().enumerate() {
        if gnu_env(line) {
            found.push((i + 1, Problem::Env));
        }
    }
    found
}

/// Whether a Rust file's commits need the baseline: it commits, and
/// names no identity.
fn needs_identity(path: &str, text: &str) -> bool {
    path.ends_with(".rs") && !identity(text) && lines(text).iter().any(|l| commit(l))
}

/// The check at `top`: each file's problems, and each entry of the
/// baseline `name` (`listed`, the files exempt from the identity rule)
/// whose file no longer needs it.
pub(super) fn check(
    top: &Path,
    name: &str,
    listed: &BTreeSet<String>,
) -> io::Result<Vec<Violation>> {
    let mut wrong = Vec::new();
    let mut needed = BTreeSet::new();
    for (file, link) in sources(top)? {
        if link {
            continue;
        }
        let bytes = match fs::read(top.join(&file)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(io::Error::new(e.kind(), format!("{file}: {e}"))),
        };
        let text = String::from_utf8_lossy(&bytes);
        let exempt = listed.contains(&file);
        if exempt && needs_identity(&file, &text) {
            needed.insert(file.clone());
        }
        for (line, problem) in problems(&file, &text, exempt) {
            wrong.push(Violation {
                rule: name.to_owned(),
                path: Some(file.clone()),
                line: Some(line),
                entry: None,
                message: format!("{file}:{line}: {}", problem.message()),
            });
        }
    }
    for entry in listed.difference(&needed) {
        wrong.push(Violation {
            rule: name.to_owned(),
            path: Some(entry.clone()),
            line: None,
            entry: Some(entry.clone()),
            message: format!(
                "{entry} no longer commits without an identity: take it out of {name} (the list \
                 only shrinks)"
            ),
        });
    }
    Ok(wrong)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn any(path: &str, text: &str) -> bool {
        !problems(path, text, false).is_empty()
    }

    #[test]
    fn a_commit_needs_an_identity_in_its_file() {
        let commit = "run(&[\"commit\", \"-q\", \"-m\", \"x\"]);\n";
        assert!(any("a.rs", commit));
        assert!(!any(
            "a.rs",
            &format!("{commit}run(&[\"-c\", \"user.name=T\"]);\n")
        ));
        assert!(!any(
            "a.rs",
            &format!(".env(\"GIT_AUTHOR_NAME\", \"t\");\n{commit}")
        ));
        assert!(!any(
            "a.rs",
            "format!(\"git -c user.email=e commit -qm x\")\n"
        ));
        assert!(any("a.rs", "format!(\"cd {d} && git commit -qm x\")\n"));
        assert!(!any(
            "a.rs",
            "assert_eq!(data[\"commit\"], sha);\n(\"commit\", \"-\") => None,\n"
        ));
        // A file the baseline lists (doctor.rs, once): exempt.
        assert!(problems("crates/mdkg-cli/src/doctor.rs", commit, true).is_empty());
        assert_eq!(problems("a.rs", commit, false), [(1, Problem::Identity)]);
        // Not a Rust file: the rule doesn't read it.
        assert!(!any("a.sh", commit));
    }

    #[test]
    fn a_climb_to_the_own_graph_needs_a_guard() {
        let climb =
            "let s = Path::new(env!(\"CARGO_MANIFEST_DIR\")).join(\"../../.mdkg/templates\");\n";
        assert!(any("a.rs", climb));
        assert!(!any(
            "a.rs",
            &format!("{climb}if !s.is_dir() {{ eprintln!(\"skipped: none\"); }}\n")
        ));
        assert!(!any(
            "a.rs",
            &format!("{climb}Err(e) if e.kind() == ErrorKind::NotFound => {{}}\n")
        ));
        assert!(any(
            "a.rs",
            "root.join(\"../..\").join(\".mdkg/config.json\")\n"
        ));
    }

    #[test]
    fn a_top_bound_to_the_manifest_dir_needs_a_guard_where_it_joins_the_graph() {
        let top = "let repo = Path::new(env!(\"CARGO_MANIFEST_DIR\"))\n    .join(\"../..\");\n";
        assert!(any(
            "a.rs",
            &format!("{top}read(repo.join(format!(\".mdkg/t/{{k}}.md\")))\n")
        ));
        assert!(any(
            "a.rs",
            &format!("{top}read(repo.join(\".mdkg/config.json\"))\n")
        ));
        assert!(!any(
            "a.rs",
            &format!("{top}read(repo.join(\"Cargo.toml\"))\n")
        ));
        assert!(!any(
            "a.rs",
            &format!(
                "{top}if !repo.join(\".mdkg\").is_dir() {{\n    eprintln!(\"skipped: no graph\");\n}}\n"
            )
        ));
        assert!(!any(
            "a.rs",
            "dir.join(\".mdkg/config.json\")\n\"lnk/../.mdkg\",\n"
        ));
        assert!(!any(
            "a.rs",
            "include_str!(\"../../../conformance/base/.mdkg/config.json\")\n"
        ));
        assert_eq!(
            problems(
                "a.rs",
                &format!("{top}read(repo.join(\".mdkg/c\"))\n"),
                false
            ),
            [(3, Problem::OwnGraph)]
        );
    }

    #[test]
    fn the_guard_is_within_the_window() {
        let read = "x.join(\"../.mdkg\")\n";
        let far = format!(
            "{}{read}{}// skipped\n",
            "\n".repeat(20),
            "\n".repeat(WINDOW - 1)
        );
        assert!(!any("a.rs", &far), "{WINDOW} lines after");
        let too_far = format!("{read}{}// skipped\n", "\n".repeat(WINDOW));
        assert!(any("a.rs", &too_far));
        let before = format!("// NotFound\n{}{read}", "\n".repeat(WINDOW - 1));
        assert!(!any("a.rs", &before), "{WINDOW} lines before");
        assert!(any("a.rs", &format!("// NotFoundX\n{read}")));
    }

    #[test]
    fn gnu_env_habits_are_found_in_any_file() {
        // Spelled ENV here, so this file doesn't match itself.
        for bad in [
            "/usr/bin/ENV -C dir git",
            "ENV -i PATH=\"$PATH\" -C d x",
            "git() { ENV -i PATH=\"$PATH\" command git \"$@\"; }",
            "ENV command -v x",
            "ENV --chdir=d x",
            "ENV -iC d x",
            "ENV -u HOME -C d x",
        ] {
            let bad = bad.replace("ENV", "env");
            assert!(any("a.sh", &format!("{bad}\n")), "{bad}");
        }
        for good in [
            "env -i PATH=\"$PATH\" git -C d push",
            ".env(\"A\", \"b\")",
            "printenv -C",
            "env!(\"X\")",
            "BSD env has no `-C`",
            "my_env command",
            "cd d && command -v x",
        ] {
            assert!(!any("a.sh", &format!("{good}\n")), "{good}");
        }
    }

    #[test]
    fn lines_are_numbered_as_python_splits_them() {
        let text = "a\r\nb\rc\x0cd\n\ne";
        let split: Vec<String> = lines(text).iter().map(|l| l.iter().collect()).collect();
        assert_eq!(split, ["a", "b", "c", "d", "", "e"]);
        assert_eq!(lines("x\n").len(), 1);
    }

    /// A repository with guard.toml enabling `test-hygiene` and its
    /// baseline holding `listed`.
    fn repo(listed: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("mdkg-guard-hygiene-{}", mdkg_format::Uuid7::now()));
        fs::create_dir_all(dir.join("guard")).expect("baselines");
        fs::create_dir_all(dir.join("crates/a/tests")).expect("a crate");
        fs::create_dir_all(dir.join("scripts")).expect("scripts");
        fs::write(
            dir.join("guard.toml"),
            "baselines = \"guard\"\nchecks = [\"test-hygiene\"]\n",
        )
        .expect("guard.toml");
        fs::write(dir.join("guard/test-hygiene.txt"), listed).expect("the baseline");
        dir
    }

    fn run(dir: &Path) -> Vec<Violation> {
        super::super::check(dir, super::super::Check::TestHygiene, None)
            .expect("the check runs")
            .expect("it needs no measurement")
    }

    #[test]
    fn planted_habits_fail_the_guard() {
        let dir = repo("# none\n");
        assert_eq!(run(&dir), []);
        fs::write(
            dir.join("crates/a/tests/commit.rs"),
            "fn t() {\n    git(&[\"commit\", \"-qm\", \"x\"]);\n}\n",
        )
        .expect("a commit");
        fs::write(
            dir.join("crates/a/tests/graph.rs"),
            "fn t() {\n    read(root.join(\"../../.mdkg/config.json\"));\n}\n",
        )
        .expect("a read");
        fs::write(
            dir.join("scripts/run.sh"),
            "#!/bin/sh\nENV -C d make\n".replace("ENV", "env"),
        )
        .expect("a script");
        // Outside the roots: not read.
        fs::create_dir_all(dir.join("docs")).expect("docs");
        fs::write(
            dir.join("docs/x.sh"),
            "ENV -C d make\n".replace("ENV", "env"),
        )
        .expect("docs");
        let found: Vec<_> = run(&dir)
            .into_iter()
            .map(|v| (v.path.unwrap_or_default(), v.line, v.rule))
            .collect();
        let rule = "test-hygiene.txt".to_owned();
        assert_eq!(
            found,
            [
                ("crates/a/tests/commit.rs".to_owned(), Some(2), rule.clone()),
                ("crates/a/tests/graph.rs".to_owned(), Some(2), rule.clone()),
                ("scripts/run.sh".to_owned(), Some(2), rule),
            ]
        );
        fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn a_listed_file_is_exempt_from_the_identity_rule_until_it_needs_no_row() {
        let dir = repo(concat!(
            "crates/a/tests/commit.rs { permanent = \"a helper elsewhere sets user.*\" }\n",
            "crates/a/tests/gone.rs { owner = \"task-01a1f4db-e2e0-7588-9d70-44285c2ec959\", expires = 2999-01-01 }\n",
        ));
        fs::write(
            dir.join("crates/a/tests/commit.rs"),
            "fn t() {\n    git(&[\"commit\", \"-qm\", \"x\"]);\n}\n",
        )
        .expect("a commit");
        let found = run(&dir);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].entry.as_deref(), Some("crates/a/tests/gone.rs"));
        assert!(found[0].message.contains("the list only shrinks"));
        // A symbolic link isn't read.
        std::os::unix::fs::symlink("commit.rs", dir.join("crates/a/tests/link.rs"))
            .expect("a link");
        assert_eq!(run(&dir).len(), 1);
        fs::remove_dir_all(&dir).expect("cleanup");
    }
}
