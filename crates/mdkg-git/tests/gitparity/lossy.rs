//! No comparison decodes bytes lossily (GITPARITY F12, F16): a lossy
//! decoding renders git's `e9` and U+FFFD's `ef bf bd` alike, so a probe
//! comparing through it passes a primitive that changed the byte. Every
//! comparison renders bytes through [`super::probe::lossless`]; a lossy
//! decoding is allowed only where it reaches a person (a message, a log
//! line) or builds the corpus, each site listed here.

use std::path::Path;

/// The message-only and setup sites, each by its file and a fragment of
/// its line, with why it compares nothing.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "corpus.rs",
        ".to_string_lossy()",
        "picks this binary's own scratch folders by name prefix",
    ),
    (
        "scrub.rs",
        "key.to_string_lossy()",
        "an environment variable's name, in the scrub's refusal",
    ),
    (
        "scrub.rs",
        "let stdout = String::from_utf8_lossy(&out.stdout);",
        "a scrubbed child's output, printed on failure",
    ),
    (
        "scrub.rs",
        "let stderr = String::from_utf8_lossy(&out.stderr);",
        "a scrubbed child's output, printed for the run's log",
    ),
    (
        "registry.rs",
        ".to_string_lossy().replace('/', \"::\")",
        "a source file's path under src, as a registry key",
    ),
];

/// The lossy decodings, spelled so this file holds neither.
fn needles() -> [String; 2] {
    [
        ["from_utf8", "_lossy"].concat(),
        ["to_string", "_lossy"].concat(),
    ]
}

/// Lines in `files` (name and text) that decode lossily outside
/// [`ALLOWED`], and allowed sites that no line holds any more.
pub fn problems(files: &[(String, String)]) -> Vec<String> {
    let needles = needles();
    let mut out = Vec::new();
    let mut used = vec![false; ALLOWED.len()];
    for (name, text) in files {
        // This file's allowed fragments name the decodings; it compares
        // nothing.
        if name == "lossy.rs" {
            continue;
        }
        for (n, line) in text.lines().enumerate() {
            if !needles.iter().any(|w| line.contains(w.as_str())) {
                continue;
            }
            // The most specific allowed site the line holds.
            let site = ALLOWED
                .iter()
                .enumerate()
                .filter(|(_, (f, frag, _))| f == name && line.contains(frag))
                .max_by_key(|(_, (_, frag, _))| frag.len())
                .map(|(at, _)| at);
            match site {
                Some(at) => used[at] = true,
                None => out.push(format!(
                    "{name}:{}: a lossy decoding outside a message: {}",
                    n + 1,
                    line.trim()
                )),
            }
        }
    }
    for ((file, frag, _), used) in ALLOWED.iter().zip(used) {
        if !used {
            out.push(format!(
                "{file}: allowed site {frag:?} is gone: remove its row"
            ));
        }
    }
    out
}

/// The harness's own sources.
pub fn sources() -> Vec<(String, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/gitparity");
    let mut files: Vec<(String, String)> = std::fs::read_dir(&dir)
        .expect("the harness's folder")
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "rs"))
        .map(|e| {
            (
                e.file_name().into_string().expect("an ASCII file name"),
                std::fs::read_to_string(e.path()).expect("a source file"),
            )
        })
        .collect();
    files.sort();
    files
}

pub fn check() {
    // The renderer tells git's byte from its replacement.
    let lossless = super::probe::lossless;
    assert_ne!(lossless(b"caf\xe9"), lossless("caf\u{fffd}".as_bytes()));
    assert_ne!(lossless(b"a\\xe9"), lossless(b"a\xe9"));
    let files = sources();
    assert!(files.len() > 10, "the harness's sources were read");
    let bad = problems(&files);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    // A planted comparison through a lossy decoding fails.
    let mut planted = files.clone();
    planted.push((
        "planted.rs".to_owned(),
        format!(
            "    let theirs = Outcome::Value(String::{}(o).into_owned());\n",
            needles()[0]
        ),
    ));
    assert_eq!(
        problems(&planted).len(),
        1,
        "a planted lossy comparison fails"
    );
}
