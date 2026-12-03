//! The in-process config writer against `git config --file` itself: the
//! same bytes and mode for set, replace and unset across the layouts a
//! config may hold, and git's lock file honoured.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use gix::bstr::ByteSlice as _;

use super::{WriteError, check_set, set, unset, unset_all};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

fn scratch() -> Scratch {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mdkg-git-config-{}-{n}", std::process::id()));
    fs::create_dir_all(dir.join("home/xdg")).unwrap();
    fs::write(dir.join("home/gitconfig"), "").unwrap();
    Scratch(fs::canonicalize(dir).unwrap())
}

/// `git config --file <file> <args>` with nothing of the user's read: its
/// exit code.
fn git_config(s: &Scratch, file: &Path, args: &[&str]) -> i32 {
    git_config_out(s, file, args).0
}

/// The exit code and the error output.
fn git_config_out(s: &Scratch, file: &Path, args: &[&str]) -> (i32, String) {
    let home = s.0.join("home");
    let out = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("config")
        .arg("--file")
        .arg(file)
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().unwrap(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[derive(Debug, Clone, Copy)]
enum Op<'a> {
    Set(&'a str, &'a str),
    Unset(&'a str),
    UnsetAll(&'a str),
}

/// What git's run left: its exit code mapped to ours, the bytes (`None`:
/// no file) and the mode.
type Outcome = (&'static str, Option<Vec<u8>>, Option<u32>);

fn left(file: &Path) -> (Option<Vec<u8>>, Option<u32>) {
    (
        fs::read(file).ok(),
        fs::metadata(file)
            .ok()
            .map(|m| m.permissions().mode() & 0o7777),
    )
}

fn by_git(s: &Scratch, start: Option<&[u8]>, mode: u32, op: Op<'_>) -> Outcome {
    let file = s.0.join("git-config");
    fs::remove_file(&file).ok();
    if let Some(bytes) = start {
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
    }
    let (code, stderr) = match op {
        Op::Set(key, value) => git_config_out(s, &file, &[key, value]),
        Op::Unset(key) => git_config_out(s, &file, &["--unset", key]),
        Op::UnsetAll(key) => git_config_out(s, &file, &["--unset-all", key]),
    };
    let outcome = match (op, code) {
        (_, 0) => "written",
        (Op::Unset(_), 5) if start.is_some_and(|b| count(s, b, op) > 1) => "multiple",
        (Op::Unset(_) | Op::UnsetAll(_), 5) => "unset nothing",
        (Op::Set(..), 5) => "multiple",
        (_, 1 | 2) => "invalid key",
        (_, 3) => "invalid file",
        // Some refusals are git's `die`.
        (_, 128) if stderr.contains("bad config") => "invalid file",
        (_, code) => panic!("git exited {code} for {op:?}: {stderr}"),
    };
    let (bytes, mode) = left(&file);
    (outcome, bytes, mode)
}

/// How many values git reads for the op's key in `bytes`.
fn count(s: &Scratch, bytes: &[u8], op: Op<'_>) -> usize {
    let (Op::Set(key, _) | Op::Unset(key) | Op::UnsetAll(key)) = op;
    let file = s.0.join("count-config");
    fs::write(&file, bytes).unwrap();
    let home = s.0.join("home");
    let out = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("GIT_CONFIG_GLOBAL", home.join("gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["config", "--file"])
        .arg(&file)
        .args(["--get-all", key])
        .output()
        .unwrap();
    out.stdout.lines().count()
}

fn by_us(s: &Scratch, start: Option<&[u8]>, mode: u32, op: Op<'_>) -> Outcome {
    let file = s.0.join("our-config");
    fs::remove_file(&file).ok();
    if let Some(bytes) = start {
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
    }
    let result = match op {
        Op::Set(key, value) => set(&file, key, value).map(|()| true),
        Op::Unset(key) => unset(&file, key),
        Op::UnsetAll(key) => unset_all(&file, key),
    };
    let outcome = match result {
        Ok(true) => "written",
        Ok(false) => "unset nothing",
        Err(WriteError::MultipleValues(_)) => "multiple",
        Err(WriteError::InvalidKey(_)) => "invalid key",
        Err(WriteError::Invalid) => "invalid file",
        Err(e) => panic!("{op:?}: {e}"),
    };
    assert!(
        !s.0.join("our-config.lock").exists(),
        "{op:?} left its lock"
    );
    let (bytes, mode) = left(&file);
    (outcome, bytes, mode)
}

/// [`check_set`]'s verdict on `start`, in [`by_git`]'s words: "written"
/// when it would let the write go ahead.
fn checked(s: &Scratch, start: Option<&[u8]>, key: &str) -> &'static str {
    let file = s.0.join("check-config");
    fs::remove_file(&file).ok();
    if let Some(bytes) = start {
        fs::write(&file, bytes).unwrap();
    }
    let verdict = match check_set(&file, key) {
        Ok(()) => "written",
        Err(WriteError::MultipleValues(_)) => "multiple",
        Err(WriteError::InvalidKey(_)) => "invalid key",
        Err(WriteError::Invalid) => "invalid file",
        Err(e) => panic!("check_set {key}: {e}"),
    };
    assert_eq!(fs::read(&file).ok().as_deref(), start, "check_set wrote");
    verdict
}

const GID: &str = "01a1febb-0236-72c7-97e1-3afdffaa7445";
const ID: &str = "mdkg.graph.01a1febb-0236-72c7-97e1-3afdffaa7445";

/// The layouts: git's own (`git init`'s, git-written records) and the
/// ones a hand edit leaves.
fn layouts() -> Vec<(&'static str, Option<Vec<u8>>)> {
    let sub = "[mdkg \"graph.01a1febb-0236-72c7-97e1-3afdffaa7445\"]";
    let dotted = format!("[mdkg.graph \"{GID}\"]");
    let raw: Vec<(&str, String)> = vec![
        ("empty", String::new()),
        (
            "git init",
            "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n\tignorecase = true\n\tprecomposeunicode = true\n".into(),
        ),
        ("one record", format!("[core]\n\tbare = false\n{sub}\n\troot = sub\n[remote \"origin\"]\n\turl = x\n")),
        ("records", format!("[core]\n\tbare = false\n{sub}\n\tdir = .mdkg\n\troot = sub\n\tref = refs/heads/mdkg-graph\n")),
        ("at the end", format!("[core]\n\tbare = false\n{sub}\n\troot = sub\n")),
        ("no newline", format!("[core]\n\tbare = false\n{sub}\n\troot = sub")),
        ("no newline, other", "[core]\n\tbare = false".into()),
        ("blank lines", format!("[core]\n\tbare = false\n\n{sub}\n\troot = sub\n\n[remote \"origin\"]\n\turl = x\n")),
        ("trailing blanks", "[core]\n\tbare = false\n\n\n".into()),
        ("comment after", format!("[core]\n\tbare = false\n{sub}\n\troot = sub\n# note\n[x]\n")),
        ("comment before", format!("[core]\n\tbare = false\n# about mdkg\n{sub}\n\troot = sub\n[x]\n")),
        ("comment on header", format!("[core] ; c\n{sub}\n\troot = sub\n[x]\n")),
        ("comment on own header", format!("[core]\n{sub} # c\n\troot = sub\n[x]\n")),
        ("empty before", format!("[core]\n{sub}\n\troot = sub\n[x]\n\tk = v\n")),
        ("first", format!("{sub}\n\troot = sub\n[x]\n\tk = v\n")),
        ("blank first", format!("\n\n{sub}\n\troot = sub\n\n[core]\n")),
        ("split", format!("{sub}\n\troot = sub\n[core]\n\tbare = false\n{sub}\n\tdir = d\n")),
        ("twin headers", format!("{sub}\n{sub}\n\troot = sub\n[core]\n")),
        ("empty section", format!("[core]\n{sub}\n[x]\n")),
        ("empty section, comment", format!("[core]\n{sub}\n# note\n[x]\n")),
        ("hand edited", format!("[core]\n    bare=false\n{sub}\n  root=sub   # c\n[x]\n")),
        ("indented header", format!("[core]\n\tbare = false\n  {sub}\n\troot = sub\n  [x]\n")),
        ("inline", format!("[core]\n\tbare = false\n{sub} root = sub\n[x]\n")),
        ("crlf", format!("[core]\r\n\tbare = false\r\n{sub}\r\n\troot = sub\r\n")),
        ("crlf empty section", format!("[core]\r\n{sub}\r\n[x]\r\n")),
        ("crlf empty before", format!("[core]\r\n{sub}\r\n\troot = sub\r\n[x]\r\n")),
        ("crlf comment", format!("[core]\r\n{sub}\r\n\troot = sub ; c\r\n# n\r\n[x]\r\n")),
        ("legacy header", "[core]\n\tbare = false\n[mdkg.graph.01A1FEBB-0236-72c7-97e1-3afdffaa7445]\n\troot = sub\n".into()),
        ("multiple values", format!("{sub}\n\troot = a\n\troot = b\n")),
        // Several values, for --unset-all: each removed, a section left
        // empty with them (git's maybe_remove_section over later matches).
        ("multiple values, then others", format!("[core]\n\tbare = false\n{sub}\n\troot = a\n\troot = b\n[x]\n\tk = v\n")),
        ("three values, at the end", format!("[core]\n{sub}\n\troot = a\n\troot = b\n\troot = c")),
        ("values between others", format!("{sub}\n\troot = a\n\tdir = d\n\troot = b\n[x]\n")),
        ("values, other first", format!("{sub}\n\tdir = d\n\troot = a\n\troot = b\n")),
        ("values, comment between", format!("{sub}\n\troot = a\n# n\n\troot = b\n[x]\n")),
        ("values, comment on a line", format!("{sub}\n\troot = a ; c\n\troot = b\n[x]\n")),
        ("values in split sections", format!("{sub}\n\troot = a\n[core]\n\tbare = false\n{sub}\n\troot = b\n")),
        ("values in twin headers", format!("{sub}\n\troot = a\n{sub}\n\troot = b\n[core]\n")),
        ("values, both spellings", format!("{dotted}\n\troot = a\n{sub}\n\troot = b\n[x]\n")),
        ("values, indented", format!("[core]\n  {sub}\n    root = a\n    root = b  \n  [x]\n")),
        ("values, crlf", format!("[core]\r\n{sub}\r\n\troot = a\r\n\troot = b\r\n[x]\r\n")),
        ("values, inline", format!("{sub} root = a\n\troot = b\n[x]\n")),
        ("same values", format!("[core]\n{sub}\n\tworktree = /w\n\tworktree = /w\n")),
        ("continued", format!("{sub}\n\troot = a\\\n b\n[x]\n")),
        ("quoted", format!("{sub}\n\troot = \"a # b\" ; c\n\tref = r\n")),
        ("implicit true", format!("{sub}\n\troot\n\tref = r\n")),
        ("key before a section", format!("k = v\n{sub}\n\troot = sub\n")),
        ("other case", "[MDKG \"graph.01a1febb-0236-72c7-97e1-3afdffaa7445\"]\n\tROOT = sub\n".into()),
        ("other subsection case", "[mdkg \"graph.01A1FEBB-0236-72c7-97e1-3afdffaa7445\"]\n\troot = sub\n".into()),
        ("plain mdkg", "[mdkg]\n\tmainRef = main\n[core]\n\tbare = false\n".into()),
        // A dotted section name with a quoted subsection names the same
        // section (review 1 F1).
        ("dotted section", format!("[core]\n\tbare = false\n{dotted}\n\troot = sub\n[x]\n")),
        ("dotted, upper case", format!("[MDKG.Graph \"{GID}\"]\n\troot = sub\n")),
        ("dotted, other subsection case", "[mdkg.graph \"01A1FEBB-0236-72c7-97e1-3afdffaa7445\"]\n\troot = sub\n".into()),
        ("both spellings", format!("{dotted}\n\troot = a\n{sub}\n\tdir = d\n")),
        ("both spellings, one key", format!("{dotted}\n\troot = a\n{sub}\n\troot = b\n")),
        ("both spellings, reversed", format!("{sub}\n\troot = a\n{dotted}\n\tdir = d\n[x]\n")),
        ("legacy, lower case", format!("[core]\n[mdkg.graph.{GID}]\n\troot = sub\n")),
        ("escaped subsection", format!("[mdkg \"graph\\.{GID}\"]\n\troot = sub\n")),
        // What git refuses (review 1 F2): a name followed by anything but
        // `=` or the line's end, a bad name, an unknown escape, an open
        // quote, a malformed header.
        ("comment after a bare name", "[core]\n\tbare # keep\n".into()),
        ("comment after the key", format!("[core]\n{sub}\n\troot # keep\n[x]\n")),
        ("semicolon after the key", format!("{sub}\n\troot ; keep\n")),
        ("carriage return after a name", format!("{sub}\n\troot\r = sub\n")),
        ("underscore in a name", format!("{sub}\n\tro_ot = sub\n")),
        ("digit first", format!("{sub}\n\t1root = sub\n")),
        ("unknown escape", format!("{sub}\n\troot = a\\x\n")),
        ("open quote", format!("{sub}\n\troot = \"a\n")),
        ("open quote at the end", format!("{sub}\n\troot = \"a")),
        ("underscore in a section", "[co_re]\n\tk = v\n".into()),
        ("empty section name", "[]\n\tk = v\n".into()),
        ("space before the bracket", "[core \"x\" ]\n\tk = v\n".into()),
        ("open header", "[core \"x\n\tk = v\n".into()),
        ("unclosed header", "[core\n".into()),
        ("stray bracket", "[core] ]\n".into()),
        ("stray character", format!("{sub}\n\troot = sub\n=\n")),
        // What git reads that a looser parser might not.
        ("escapes", format!("{sub}\n\troot = a\\b\\t\\n\\\"\\\\b\n\tref = r\n")),
        ("carriage return in a value", format!("{sub}\n\troot = a\rb\n")),
        ("tab before =", format!("{sub}\n\troot\t= sub\n")),
        ("continued at the end", format!("{sub}\n\troot = a\\")),
        ("crlf blank lines", format!("[core]\r\n\tbare = false\r\n\r\n{sub}\r\n\troot = sub\r\n\r\n[x]\r\n")),
    ];
    let mut out: Vec<(&str, Option<Vec<u8>>)> = vec![("absent", None)];
    out.extend(raw.into_iter().map(|(n, b)| (n, Some(b.into_bytes()))));
    // A byte order mark is skipped, a partial one refused.
    let bom = |rest: &str| [b"\xef\xbb\xbf".as_slice(), rest.as_bytes()].concat();
    out.push(("byte order mark", Some(bom("[core]\n\tbare = false\n"))));
    out.push((
        "byte order mark, then the section",
        Some(bom(&format!("{sub}\n\troot = sub\n"))),
    ));
    out.push((
        "partial byte order mark",
        Some([b"\xef\xbb".as_slice(), b"[core]\n"].concat()),
    ));
    out
}

fn ops() -> Vec<(String, Option<String>)> {
    let mut ops: Vec<(String, Option<String>)> = ["root", "ref", "dir"]
        .iter()
        .flat_map(|var| {
            let key = format!("{ID}.{var}");
            [
                (key.clone(), Some("refs/heads/mdkg-graph".to_owned())),
                (key, None),
            ]
        })
        .collect();
    ops.push((format!("{ID}.ROOT"), Some("r".into())));
    ops.push(("mdkg.mainRef".into(), Some("origin/trunk".into())));
    ops.push(("mdkg.mainRef".into(), None));
    ops.push(("MDKG.graph.New.ref".into(), Some("r".into())));
    ops
}

#[test]
fn set_replace_and_unset_write_what_git_writes() {
    let s = scratch();
    let mut cases = 0;
    let mut differ = Vec::new();
    for (name, start) in layouts() {
        for (key, value) in ops() {
            let ops = match &value {
                Some(v) => vec![Op::Set(&key, v)],
                None => vec![Op::Unset(&key), Op::UnsetAll(&key)],
            };
            for op in ops {
                let git = by_git(&s, start.as_deref(), 0o644, op);
                if let Op::Set(key, _) = op {
                    // The check refuses exactly what the write refuses.
                    let checked = checked(&s, start.as_deref(), key);
                    if checked != git.0 {
                        differ.push(format!(
                            "{name}: check_set {op:?}: {checked}, git {}",
                            git.0
                        ));
                    }
                }
                let ours = by_us(&s, start.as_deref(), 0o644, op);
                if ours != git {
                    differ.push(format!(
                        "{name}: {op:?} on {:?}\n  git:  {} {:?} {:o}\n  ours: {} {:?} {:o}",
                        start.as_ref().map(|b| b.as_bstr()),
                        git.0,
                        git.1.as_ref().map(|b| b.as_bstr()),
                        git.2.unwrap_or(0),
                        ours.0,
                        ours.1.as_ref().map(|b| b.as_bstr()),
                        ours.2.unwrap_or(0),
                    ));
                }
                cases += 1;
            }
        }
    }
    assert!(differ.is_empty(), "{}", differ.join("\n"));
    assert!(cases > 1000, "{cases} cases");
}

/// The values mdkg writes (roots and folders are paths, refs are names):
/// quoted and escaped as git does.
#[test]
fn values_are_quoted_and_escaped_as_git_does() {
    let s = scratch();
    let values = [
        "sub",
        "a dir/with spaces",
        "a#b",
        "a;b",
        "say \"hi\"",
        "back\\slash",
        "C:\\Users\\x y",
        " leading",
        "trailing ",
        " both ",
        "\ttab",
        "tab\t",
        "line\nbreak",
        "line\n",
        "car\riage",
        "",
        "=",
        "a = b",
        "\"",
        "\\",
        "#",
        "ünï cödé",
    ];
    let start = b"[core]\n\tbare = false\n".as_slice();
    for value in values {
        for key in [format!("{ID}.root"), "mdkg.mainRef".to_owned()] {
            for base in [Some(start), None] {
                let op = Op::Set(&key, value);
                let git = by_git(&s, base, 0o644, op);
                let ours = by_us(&s, base, 0o644, op);
                assert_eq!(
                    ours.1.as_ref().map(|b| b.as_bstr()),
                    git.1.as_ref().map(|b| b.as_bstr()),
                    "{value:?} at {key}"
                );
                // Replacing it again, from the file git wrote.
                let op = Op::Set(&key, "next value");
                let again = git.1.as_deref();
                let git2 = by_git(&s, again, 0o644, op);
                let ours2 = by_us(&s, again, 0o644, op);
                assert_eq!(ours2.1, git2.1, "replacing {value:?} at {key}");
                // And unsetting it.
                let op = Op::Unset(&key);
                let git3 = by_git(&s, again, 0o644, op);
                let ours3 = by_us(&s, again, 0o644, op);
                assert_eq!(ours3.1, git3.1, "unsetting {value:?} at {key}");
            }
        }
    }
}

/// The file's mode is kept, as git keeps it.
#[test]
fn the_mode_is_kept() {
    let s = scratch();
    let start = b"[core]\n\tbare = false\n".as_slice();
    for mode in [0o600, 0o640, 0o644, 0o664] {
        let op = Op::Set("mdkg.mainRef", "main");
        let git = by_git(&s, Some(start), mode, op);
        let ours = by_us(&s, Some(start), mode, op);
        assert_eq!(ours, git, "mode {mode:o}");
        assert_eq!(ours.2, Some(mode));
    }
}

/// A key git refuses, and a file git can't parse, are refused unchanged.
#[test]
fn what_git_refuses_is_refused() {
    let s = scratch();
    let start = b"[core]\n\tbare = false\n".as_slice();
    for key in ["nodot", ".x", "a.", "a.1x", "a_b.c", "a.b.c_d", "a.b\nc.d"] {
        let op = Op::Set(key, "v");
        let ours = by_us(&s, Some(start), 0o644, op);
        assert_eq!(ours.0, "invalid key", "{key:?}");
        assert_eq!(ours.1.as_deref(), Some(start));
        // git refuses it too.
        assert_eq!(
            by_git(&s, Some(start), 0o644, op).0,
            "invalid key",
            "{key:?}"
        );
    }
    let bad = b"[core\n\tbare = false\n".as_slice();
    let op = Op::Set("mdkg.mainRef", "main");
    assert_eq!(by_git(&s, Some(bad), 0o644, op).0, "invalid file");
    let ours = by_us(&s, Some(bad), 0o644, op);
    assert_eq!(ours.0, "invalid file");
    assert_eq!(ours.1.as_deref(), Some(bad));
}

/// A config that's a symbolic link: the file it names is written and the
/// link stays, as git's lock resolves it.
#[test]
fn a_linked_config_writes_its_target() {
    let s = scratch();
    let start = b"[core]\n\tbare = false\n";
    for who in ["git", "ours"] {
        let target = s.0.join(format!("{who}-target"));
        let link = s.0.join(format!("{who}-link"));
        fs::write(&target, start).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        if who == "git" {
            assert_eq!(git_config(&s, &link, &["mdkg.mainRef", "main"]), 0);
        } else {
            set(&link, "mdkg.mainRef", "main").unwrap();
        }
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
    assert_eq!(
        fs::read(s.0.join("ours-target")).unwrap(),
        fs::read(s.0.join("git-target")).unwrap()
    );
    assert!(!s.0.join("ours-target.lock").exists());
}

/// A lock another writer holds is refused at once, the file and the lock
/// left as they were.
#[test]
fn a_held_lock_is_refused() {
    let s = scratch();
    let file = s.0.join("config");
    let start = b"[core]\n\tbare = false\n";
    fs::write(&file, start).unwrap();
    let held = crate::lockfile::acquire(&file, true).unwrap();
    let lock = s.0.join("config.lock");
    assert!(lock.exists());
    let started = std::time::Instant::now();
    for result in [
        set(&file, "mdkg.mainRef", "main").map(drop),
        unset(&file, "core.bare").map(drop),
        unset_all(&file, "core.bare").map(drop),
    ] {
        match result {
            Err(WriteError::Locked(path)) => assert_eq!(path, lock),
            other => panic!("not refused: {other:?}"),
        }
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "waited"
    );
    assert_eq!(fs::read(&file).unwrap(), start);
    assert!(lock.exists(), "the holder's lock was taken away");
    // git refuses it the same way.
    assert_ne!(git_config(&s, &file, &["mdkg.mainRef", "main"]), 0);
    drop(held);
    set(&file, "mdkg.mainRef", "main").unwrap();
    assert!(
        fs::read(&file)
            .unwrap()
            .ends_with(b"[mdkg]\n\tmainRef = main\n")
    );
}

/// A lock left by a writer that died (its partial new contents in it) is
/// refused the same way: never removed, never renamed into place.
#[test]
fn a_dead_writers_lock_is_refused() {
    let s = scratch();
    let file = s.0.join("config");
    let start = b"[core]\n\tbare = false\n";
    fs::write(&file, start).unwrap();
    let lock = s.0.join("config.lock");
    fs::write(&lock, b"[core]\n\tbare = fa").unwrap();
    let err = set(&file, "mdkg.graph.x.ref", "r").unwrap_err();
    assert!(
        matches!(&err, WriteError::Locked(p) if *p == lock),
        "{err:?}"
    );
    assert!(err.to_string().contains("config.lock exists"), "{err}");
    assert!(matches!(
        unset(&file, "core.bare"),
        Err(WriteError::Locked(_))
    ));
    assert_eq!(fs::read(&file).unwrap(), start);
    assert_eq!(fs::read(&lock).unwrap(), b"[core]\n\tbare = fa");
    // A config that doesn't exist yet is refused too, and not created.
    let new = s.0.join("new-config");
    fs::write(s.0.join("new-config.lock"), b"").unwrap();
    assert!(matches!(set(&new, "a.b", "c"), Err(WriteError::Locked(_))));
    assert!(!new.exists());
}

/// A bare file name is a file in the current folder, whose entries are
/// flushed: the call succeeds, as git's does (review 1 F3).
#[test]
fn a_bare_file_name_is_written_in_the_current_folder() {
    const CHILD_DIR: &str = "MDKG_TEST_BARE_CONFIG_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        assert_eq!(std::env::current_dir().unwrap(), Path::new(&dir));
        let file = Path::new("rel-config");
        set(file, "mdkg.mainRef", "main").unwrap();
        assert!(unset(file, "mdkg.mainRef").unwrap());
        return;
    }

    let s = scratch();
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "config::write_tests::a_bare_file_name_is_written_in_the_current_folder",
        ])
        .current_dir(&s.0)
        .env(CHILD_DIR, &s.0)
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert_eq!(fs::read(s.0.join("rel-config")).unwrap(), b"");
    assert!(!s.0.join("rel-config.lock").exists());
}
