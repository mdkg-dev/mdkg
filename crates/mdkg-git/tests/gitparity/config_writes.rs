//! `config::{set, unset, unset_all, check_set}` against `git config
//! --file <file>`'s writes: each case starts two copies of one config text,
//! writes one with mdkg-git and the other with git, and compares the exit
//! code git gives (mdkg-git's refusal mapped to it) and the bytes each file
//! holds after.

use std::path::{Path, PathBuf};

use mdkg_git::config::WriteError;

use super::corpus::{Corpus, Repo};

use super::probe::{Outcome, Report, observe_answer};

pub const CLAIMS: &[&str] = &[
    "config::write::set",
    "config::write::unset",
    "config::write::unset_all",
    "config::write::check_set",
];

#[derive(Clone, Copy)]
enum Op {
    Set(&'static str, &'static str),
    Unset(&'static str),
    UnsetAll(&'static str),
}

struct Case {
    label: &'static str,
    /// The file's text before the write; `None`: no file.
    text: Option<&'static [u8]>,
    op: Op,
    /// `<file>.lock` is there before the write.
    locked: bool,
    /// A `[pad]` section over 1 MiB comes before the text.
    big: bool,
}

const fn case(label: &'static str, text: &'static [u8], op: Op) -> Case {
    Case {
        label,
        text: Some(text),
        op,
        locked: false,
        big: false,
    }
}

/// [`case`] over 1 MiB: git reads and writes a config of any size.
const fn big(label: &'static str, text: &'static [u8], op: Op) -> Case {
    Case {
        big: true,
        ..case(label, text, op)
    }
}

/// A section of 18,000 keys, about 1.3 MiB.
fn pad() -> Vec<u8> {
    let mut out = b"[pad]\n".to_vec();
    for i in 0..18_000 {
        out.extend_from_slice(format!("\tk{i} = {}\n", "x".repeat(60)).as_bytes());
    }
    out
}

/// The file's bytes before the write; `None`: no file.
fn before(case: &Case) -> Option<Vec<u8>> {
    let text = case.text?;
    let mut out = if case.big { pad() } else { Vec::new() };
    out.extend_from_slice(text);
    Some(out)
}

use Op::{Set, Unset, UnsetAll};

const ONE: &[u8] = b"[core]\n\tbare = false\n";
const TWO: &[u8] = b"[a]\n\tk = 1\n\tk = 2\n";
const SUB: &[u8] = b"[remote \"origin\"]\n\turl = x\n";

const CASES: &[Case] = &[
    case("set in place", ONE, Set("core.bare", "true")),
    case("set in its section", ONE, Set("core.new", "x")),
    case("set in a new section", ONE, Set("other.key", "v")),
    case("set another case", ONE, Set("CORE.Bare", "true")),
    case("set a multivalue", TWO, Set("a.k", "3")),
    case("unset a multivalue", TWO, Unset("a.k")),
    case("unset-all a multivalue", TWO, UnsetAll("a.k")),
    case("unset the last key", b"[a]\n\tk = 1\n", Unset("a.k")),
    case(
        "unset beside a comment",
        b"[a]\n\t# kept\n\tk = 1\n",
        Unset("a.k"),
    ),
    case(
        "unset of two sections",
        b"[a]\n\tk = 1\n[b]\n\tj = 2\n[a]\n\tk = 3\n",
        UnsetAll("a.k"),
    ),
    case("unset a missing key", ONE, Unset("core.nope")),
    case("unset-all a missing key", ONE, UnsetAll("core.nope")),
    case("set in a bad file", b"[bad\n", Set("a.k", "v")),
    case("unset in a bad file", b"[bad\n", Unset("a.k")),
    case("set in an empty file", b"", Set("a.k", "v")),
    case("set a key with no section", ONE, Set("nosection", "v")),
    case("set a bad key", ONE, Set("a.in valid", "v")),
    case("set a bad section", ONE, Set("a b.k", "v")),
    case("set in a subsection", SUB, Set("remote.origin.url", "y")),
    case(
        "set in another subsection case",
        SUB,
        Set("remote.Origin.url", "z"),
    ),
    case(
        "set a quoted value",
        ONE,
        Set("core.v", " lead; and # hash"),
    ),
    case(
        "set a value with a newline",
        ONE,
        Set("core.v", "a\nb\tc\\d\"e"),
    ),
    case(
        "set into a repeated section",
        b"[a]\n\tk = 1\n[b]\n\tj = 2\n[a]\n\tl = 3\n",
        Set("a.new", "v"),
    ),
    case("set over CRLF", b"[a]\r\n\tk = 1\r\n", Set("a.k", "2")),
    case("set over an implicit true", b"[a]\n\tk\n", Set("a.k", "v")),
    case(
        "set past a continued value",
        b"[a]\n\tk = one \\\n two\n\tl = 1\n",
        Set("a.l", "2"),
    ),
    case(
        "set with no final newline",
        b"[a]\n\tk = 1",
        Set("a.j", "2"),
    ),
    case(
        "set after a key on the header line",
        b"[a] k = 1\n",
        Set("a.k", "2"),
    ),
    case(
        "set an include path",
        b"[include]\n\tpath = other\n",
        Set("a.k", "v"),
    ),
    big("big: set in the big section", b"", Set("pad.k17999", "y")),
    Case {
        label: "set with no file",
        text: None,
        op: Set("a.k", "v"),
        locked: false,
        big: false,
    },
    Case {
        label: "set under a lock",
        text: Some(ONE),
        op: Set("core.bare", "true"),
        locked: true,
        big: false,
    },
    Case {
        label: "unset under a lock",
        text: Some(ONE),
        op: Unset("core.bare"),
        locked: true,
        big: false,
    },
];

/// The exit code `git config` gives for what mdkg-git refused. git tells
/// a key with no section (2) from another bad key (1);
/// [`WriteError::InvalidKey`] is both, so git's 2 is read as 1.
fn code_of(e: &WriteError) -> Option<i32> {
    match e {
        WriteError::Locked(_) => Some(255),
        WriteError::Invalid => Some(3),
        WriteError::MultipleValues(_) => Some(5),
        WriteError::InvalidKey(_) => Some(1),
        WriteError::Diverged { .. } | WriteError::Io(_) => None,
    }
}

/// The exit code and what the file holds after.
fn state(code: Option<i32>, file: &Path) -> Outcome {
    let Some(code) = code else {
        return Outcome::Refused("no exit code".to_owned());
    };
    // The bytes as they are, escaped: a byte another decoding would
    // replace still compares.
    let bytes = std::fs::read(file).ok();
    Outcome::Value(format!(
        "exit {code}\n{}",
        bytes.map_or_else(|| "no file".to_owned(), |b| b.escape_ascii().to_string())
    ))
}

fn scratch(corpus: &Corpus, n: usize, side: &str, case: &Case) -> PathBuf {
    let dir = corpus
        .root
        .join("scratch")
        .join(format!("{}-config-{n}-{side}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a scratch folder");
    let file = dir.join("config");
    if let Some(text) = before(case) {
        std::fs::write(&file, text).expect("the config copy");
    }
    if case.locked {
        std::fs::write(dir.join("config.lock"), b"").expect("the lock");
    }
    file
}

fn primitive(op: Op) -> &'static str {
    match op {
        Set(..) => "config::write::set",
        Unset(_) => "config::write::unset",
        UnsetAll(_) => "config::write::unset_all",
    }
}

/// Inputs every write primitive runs over: over 1 MiB, and holding bytes
/// that aren't UTF-8 (a value, a subsection name, a comment). git reads
/// and writes each.
const STRESS: &[(&str, &[u8], bool)] = &[
    ("big", b"[a]\n\tk = 1\n\tj = 2\n", true),
    ("big multivalue", b"[a]\n\tk = 1\n\tk = 2\n", true),
    ("non-UTF-8 value", b"[a]\n\tk = caf\xe9\n\tj = 1\n", false),
    (
        "non-UTF-8 subsection",
        b"[x \"caf\xe9\"]\n\tk = 1\n[a]\n\tk = 1\n",
        false,
    ),
    ("non-UTF-8 comment", b"# caf\xe9\n[a]\n\tk = 1\n", false),
    ("big non-UTF-8", b"[a]\n\tk = caf\xe9\n\tk = 2\n", true),
];

/// Every write primitive's ops, each stress input run through all of
/// them (`check_set` with each set). [`run`] asserts the primitives they
/// reach are [`CLAIMS`], so a primitive added there without an op here
/// fails.
const STRESS_OPS: &[Op] = &[
    Set("a.k", "v"),
    Set("a.new", "v"),
    Set("x.caf", "v"),
    Unset("a.k"),
    Unset("a.j"),
    UnsetAll("a.k"),
];

/// The stress matrix: each input × each op.
fn stress_cases() -> Vec<Case> {
    let mut out = Vec::new();
    for (input, text, big) in STRESS {
        for &op in STRESS_OPS {
            let what = match op {
                Set(key, _) => format!("set {key}"),
                Unset(key) => format!("unset {key}"),
                UnsetAll(key) => format!("unset-all {key}"),
            };
            out.push(Case {
                label: Box::leak(format!("{input}: {what}").into_boxed_str()),
                text: Some(text),
                op,
                locked: false,
                big: *big,
            });
        }
    }
    out
}

pub fn run(corpus: &Corpus, report: &mut Report) {
    let Some(repo) = corpus.repos.iter().find(|r| r.name == "plain") else {
        return;
    };
    let stress = stress_cases();
    let mut reached = std::collections::BTreeSet::new();
    for (i, case) in stress.iter().enumerate() {
        let n = CASES.len() + i;
        write_case(corpus, report, repo, n, case);
        reached.insert(primitive(case.op));
        if let Set(key, _) = case.op {
            check_case(corpus, report, repo, n, case, key);
            reached.insert("config::write::check_set");
        }
    }
    let claims: std::collections::BTreeSet<&str> = CLAIMS.iter().copied().collect();
    assert_eq!(
        reached, claims,
        "every write primitive runs over the big and the non-UTF-8 inputs"
    );
    assert!(
        STRESS.iter().any(|(_, _, big)| *big) && STRESS.iter().any(|(_, _, big)| !big),
        "the stress inputs hold a big and a non-UTF-8 set"
    );
    for case in &stress {
        // A big case is over mdkg-git's 1 MiB own-config read cap.
        assert!(
            !case.big || before(case).is_some_and(|b| b.len() > 1 << 20),
            "{}: not over 1 MiB",
            case.label
        );
    }
    for (n, case) in CASES.iter().enumerate() {
        // A big case is over mdkg-git's 1 MiB own-config read cap.
        assert!(
            !case.big || before(case).is_some_and(|b| b.len() > 1 << 20),
            "{}: not over 1 MiB",
            case.label
        );
        write_case(corpus, report, repo, n, case);
        if let (Set(key, _), false) = (case.op, case.locked) {
            check_case(corpus, report, repo, n, case, key);
        }
    }
}

fn write_case(corpus: &Corpus, report: &mut Report, repo: &Repo, n: usize, case: &Case) {
    let ours_file = scratch(corpus, n, "ours", case);

    let ours = observe_answer(|| {
        let result = match case.op {
            Set(key, value) => mdkg_git::config::set(&ours_file, key, value).map(|()| true),
            Unset(key) => mdkg_git::config::unset(&ours_file, key),
            UnsetAll(key) => mdkg_git::config::unset_all(&ours_file, key),
        };
        let code = match result {
            Ok(true) => Some(0),
            // Nothing set to remove: git's exit 5.
            Ok(false) => Some(5),
            Err(e) => code_of(&e),
        };
        state(code, &ours_file)
    });

    report.recorded(primitive(case.op), repo, case.label, ours);
}

/// `check_set` says whether git's write of the key would be refused, for
/// the file as it is: git's exit code on a copy, the file left alone.
fn check_case(
    corpus: &Corpus,
    report: &mut Report,
    repo: &Repo,
    n: usize,
    case: &Case,
    key: &'static str,
) {
    let ours_file = scratch(corpus, n, "check", case);

    let ours = observe_answer(|| {
        let code = match mdkg_git::config::check_set(&ours_file, key) {
            Ok(()) => Some(0),
            Err(e) => code_of(&e),
        };
        state(code, &ours_file)
    });

    // check_set writes nothing: the file git didn't change.

    report.recorded("config::write::check_set", repo, case.label, ours);
}
