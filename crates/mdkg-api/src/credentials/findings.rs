//! The credential gate's reading of a file ([`find`]): every credential
//! shape in it, by line and name, never by its text (docs/design/xcheck.md
//! §4). It reads what the export's scanner (scripts/leak-scan.py) read,
//! whose corpus is captured in tests/fixtures/credentials, and what
//! [`super::looks_secret`] reads on each line, so neither checker it
//! replaces loses a shape.

use super::{ALL_ROWS, KEY_BLOCK, Prefixes, SHAPES, any_start, word_shape};

/// One credential shape found in a text: the line it starts on (from 1)
/// and the shape's name. Never the matched text, so a finding can be
/// printed and logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Finding {
    pub line: usize,
    pub shape: &'static str,
}

/// Every credential shape in `text`, each (line, shape) once, in line
/// order:
///
/// - each row of [`SHAPES`] wherever its prefix stands, with no left
///   boundary, so no escape (`literal\nghp_…`), encoding or run-on text
///   hides a key;
/// - a private key block with a key in it: at least 16 base64 characters
///   after its header, counted across real and escaped (`\n`, `\r`)
///   newlines and past `Name: value` header lines ([`key_body`]); a header
///   alone is no key;
/// - each line [`super::looks_secret`] refuses, but for a key block's two
///   markers alone: the JWT, URL-password and assignment shapes, and every
///   decoding layer it reads.
pub fn find(text: &str) -> Vec<Finding> {
    let mut at: Vec<(usize, &'static str)> =
        anywhere(text).iter().map(|m| (m.start, m.shape)).collect();
    key_blocks(text, &mut at);
    at.sort_unstable();
    let mut out = Vec::with_capacity(at.len());
    let (mut line, mut counted) = (1, 0);
    for (offset, shape) in at {
        line += text.as_bytes()[counted..offset]
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        counted = offset;
        out.push(Finding { line, shape });
    }
    for (n, line) in text.split('\n').enumerate() {
        if let Some(shape) = word_shape(line, false) {
            out.push(Finding { line: n + 1, shape });
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// Whether `value` is one key, whole, as [`find`] reads one: a row of
/// [`SHAPES`] whose match (its prefix and its body's whole run) is all of
/// `value`, on one line. Only such a value can be a carried exception
/// ([`find_except`]).
pub(super) fn whole_key(value: &str) -> bool {
    !value.contains('\n')
        && anywhere(value)
            .iter()
            .any(|m| m.start == 0 && m.end == value.len())
}

/// The findings in `text` that the exact `values` (each a [`whole_key`])
/// don't account for, and for each value whether it accounted for one
/// (docs/design/xcheck.md §4, D2).
///
/// A value accounts for findings only at an exact occurrence: a place
/// `text` holds it where one shape's whole match is that text, and every
/// other match that touches it lies inside it. A larger match holding it
/// (the value with more body characters run on, or inside a longer key)
/// is no occurrence. Every exact occurrence is blanked in the whole text,
/// which is then read again whole, so a finding that needs other lines (a
/// key block whose body follows) is still read. A finding the blanked
/// text no longer holds is accounted for only when its line holds an exact
/// occurrence of a value that [`find`] reads, alone, as that shape; any
/// other finding stays, so a JWT, URL password or assignment built around
/// a value is still found, as is everything else the blanked text holds.
pub(super) fn find_except(text: &str, values: &[&str]) -> (Vec<Finding>, Vec<bool>) {
    let found = find(text);
    let mut used = vec![false; values.len()];
    if found.is_empty() || values.is_empty() {
        return (found, used);
    }
    let matches = anywhere(text);
    let mut exact: Vec<(usize, usize, usize)> = Vec::new();
    for (k, value) in values.iter().enumerate() {
        if value.is_empty() {
            continue;
        }
        for (start, _) in text.match_indices(value) {
            let end = start + value.len();
            let whole = matches.iter().any(|m| m.start == start && m.end == end);
            let alone = matches
                .iter()
                .all(|m| m.end <= start || end <= m.start || (start <= m.start && m.end <= end));
            if whole && alone {
                exact.push((start, end, k));
                used[k] = true;
            }
        }
    }
    if exact.is_empty() {
        return (found, used);
    }
    // Every match is ASCII, so blanking one keeps the text UTF-8, and its
    // lines where they were.
    let mut bytes = text.as_bytes().to_vec();
    for &(start, end, _) in &exact {
        bytes[start..end].fill(b' ');
    }
    let blanked = String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
    let mut left = find(&blanked);
    let line_of = |offset: usize| {
        1 + text.as_bytes()[..offset]
            .iter()
            .filter(|&&b| b == b'\n')
            .count()
    };
    let held: Vec<(usize, Vec<&'static str>)> = exact
        .iter()
        .map(|&(start, _, k)| {
            let shapes = find(values[k]).into_iter().map(|f| f.shape).collect();
            (line_of(start), shapes)
        })
        .collect();
    let still = left.clone();
    for finding in found {
        let accounted = still.binary_search(&finding).is_err()
            && held
                .iter()
                .any(|(line, shapes)| *line == finding.line && shapes.contains(&finding.shape));
        if !accounted {
            left.push(finding);
        }
    }
    left.sort_unstable();
    left.dedup();
    (left, used)
}

/// One row of [`SHAPES`] matched in a text: its prefix's first byte, the
/// byte after its body's whole run of body characters, and its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Match {
    start: usize,
    end: usize,
    shape: &'static str,
}

/// Each place a row of [`SHAPES`] matches: its prefix, then at least
/// `min` of its body characters, and for a typed key an upper-case letter
/// among them, to the end of that run. Each row keeps the run it read
/// last, and a typed key's [`Run`] is read once per run, so a long run of
/// prefixes is read in linear time.
fn anywhere(text: &str) -> Vec<Match> {
    const ALL: Prefixes = Prefixes::new(ALL_ROWS);
    let bytes = text.as_bytes();
    let mut run = Run::default();
    // Per row, the run of body characters it read last: [from, end).
    let mut runs = [(0usize, 0usize); SHAPES.len()];
    let mut at = Vec::new();
    any_start(text, &ALL, |&(prefix, row), i| {
        let shape = &SHAPES[row];
        let from = i + prefix.len();
        let end = if shape.upper {
            run.upper_after(bytes, i, from, shape).then_some(run.end)
        } else {
            let (low, high) = runs[row];
            let end = if low <= from && from < high {
                high
            } else {
                let end = from
                    + bytes[from..]
                        .iter()
                        .take_while(|&&b| (shape.body)(b))
                        .count();
                runs[row] = (from, end);
                end
            };
            (end - from >= shape.min).then_some(end)
        };
        if let Some(end) = end {
            at.push(Match {
                start: i,
                end,
                shape: shape.name,
            });
        }
        false
    });
    at
}

/// The run of a typed key's body characters that holds the place last
/// asked about: where it was read from, where it ends, and its last
/// upper-case letter. A typed key's prefix is made of its body
/// characters, so every place in one run shares its end.
#[derive(Default)]
struct Run {
    from: usize,
    end: usize,
    upper: Option<usize>,
}

impl Run {
    /// Whether the body after `from`, for a prefix at `i`, is at least
    /// `shape.min` long and holds an upper-case letter.
    fn upper_after(&mut self, bytes: &[u8], i: usize, from: usize, shape: &super::Shape) -> bool {
        if !(self.from <= i && i < self.end) {
            let mut end = i;
            let mut upper = None;
            while end < bytes.len() && (shape.body)(bytes[end]) {
                if bytes[end].is_ascii_uppercase() {
                    upper = Some(end);
                }
                end += 1;
            }
            *self = Run {
                from: i,
                end,
                upper,
            };
        }
        self.end >= from + shape.min && self.upper.is_some_and(|u| u >= from)
    }
}

/// A key block's header begins with this…
const BEGIN: &str = "-----BEGIN ";
/// …then upper-case words and spaces ending in this, then [`DASHES`].
const PRIVATE: &[u8] = b"PRIVATE KEY";
const DASHES: &[u8] = b"-----";

/// Each private key block with a key in it ([`key_body`]), by the offset
/// of its header (`-----BEGIN [A-Z ]*PRIVATE KEY-----`).
fn key_blocks(text: &str, at: &mut Vec<(usize, &'static str)>) {
    let bytes = text.as_bytes();
    for (i, _) in text.match_indices(BEGIN) {
        let name_at = i + BEGIN.len();
        let name = bytes[name_at..]
            .iter()
            .take_while(|&&b| b.is_ascii_uppercase() || b == b' ')
            .count();
        let after = name_at + name;
        if bytes[name_at..after].ends_with(PRIVATE)
            && bytes[after..].starts_with(DASHES)
            && key_body(bytes, after + DASHES.len()) >= KEY_BODY
        {
            at.push((i, KEY_BLOCK));
        }
    }
}

/// The base64 characters after a header that make a key.
const KEY_BODY: usize = 16;

/// How many base64 characters follow `pos`, up to [`KEY_BODY`], across
/// spaces, real and escaped (`\n`, `\r`) newlines and `Name: value`
/// header lines (`Proc-Type: …`), stopping at anything else.
fn key_body(bytes: &[u8], mut pos: usize) -> usize {
    let base64 = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=');
    let mut count = 0;
    while pos < bytes.len() && count < KEY_BODY {
        match bytes[pos] {
            b' ' | b'\t' | b'\r' | b'\n' => pos += 1,
            b'\\' if matches!(bytes.get(pos + 1), Some(b'n' | b'r')) => pos += 2,
            b if base64(b) => {
                if let Some(end) = header_line(bytes, pos) {
                    pos = end;
                    continue;
                }
                while pos < bytes.len() && base64(bytes[pos]) {
                    count += 1;
                    pos += 1;
                }
            }
            _ => break,
        }
    }
    count
}

/// Where a `Name: value` header line starting at `pos` ends (before its
/// newline or a backslash), or `None`: a letter, then letters and
/// dashes, then `: `.
fn header_line(bytes: &[u8], pos: usize) -> Option<usize> {
    if !bytes[pos].is_ascii_alphabetic() {
        return None;
    }
    let name = bytes[pos + 1..]
        .iter()
        .take_while(|&&b| b.is_ascii_alphabetic() || b == b'-')
        .count();
    let colon = pos + 1 + name;
    if !bytes[colon..].starts_with(b": ") {
        return None;
    }
    let value = bytes[colon + 2..]
        .iter()
        .take_while(|&&b| b != b'\n' && b != b'\\')
        .count();
    Some(colon + 2 + value)
}

/// The export scanner's corpus, captured once: its shared credential cases
/// (scripts/credential-cases.json) and its self-test's key-block cases,
/// each split into fragments.
#[cfg(test)]
pub(super) const CORPUS: &str = include_str!("../../tests/fixtures/credentials/leak-scan.json");

#[cfg(test)]
mod tests {
    use super::{CORPUS, Finding, find};

    fn joined(parts: &serde_json::Value) -> String {
        parts
            .as_array()
            .expect("fragments")
            .iter()
            .map(|p| p.as_str().expect("fragment"))
            .collect()
    }

    fn cases(key: &str) -> Vec<String> {
        let corpus: serde_json::Value = serde_json::from_str(CORPUS).expect("corpus JSON");
        assert_eq!(corpus["version"], 1);
        let mut at = &corpus;
        for part in key.split('.') {
            at = &at[part];
        }
        at.as_array()
            .expect(key)
            .iter()
            .map(|v| v.as_str().map_or_else(|| joined(v), str::to_owned))
            .collect()
    }

    /// Every case the export scanner's self-test finds is found, as it
    /// stands, after an escaped newline and after each separator; its
    /// ordinary text isn't.
    #[test]
    fn the_export_scanners_corpus_is_found() {
        let credentials = cases("credentials");
        assert!(credentials.len() >= 37, "{}", credentials.len());
        for text in &credentials {
            assert!(!find(text).is_empty(), "missed {:?}", &text[..8]);
            assert!(!find(&format!("literal\\n{text}")).is_empty());
            for sep in cases("separators") {
                assert!(
                    !find(&format!("literal{sep}{text}")).is_empty(),
                    "separator {sep:?} hid {:?}",
                    &text[..8]
                );
            }
        }
        for text in cases("ordinary")
            .iter()
            .chain(&cases("key_blocks.not_found"))
        {
            assert!(find(text).is_empty(), "{text:?}");
        }
        for text in cases("key_blocks.found") {
            assert_eq!(
                find(&text),
                [Finding {
                    line: 1,
                    shape: "private key"
                }]
            );
        }
    }

    /// A key embedded in a word, which [`super::super::looks_secret`]
    /// lets pass in a message, is still found in a file.
    #[test]
    fn a_key_inside_a_word_is_found_by_line_and_name() {
        let text = concat!(
            "one\ntwo literalnghp_",
            "abcdefghijklmnopqrstuvwxyz0123456789\n"
        );
        assert!(!super::super::looks_secret(text));
        assert_eq!(
            find(text),
            [Finding {
                line: 2,
                shape: "GitHub token"
            }]
        );
        // A UUID-tailed id, a short body and a typed key with no
        // upper-case letter aren't keys.
        for text in [
            "task-01a20a36-4cc8-77a2-8ba9-232f9e5cb169",
            "risk-assessment",
            "task-proj-migrate-the-coordinator-store-to-schema-three",
        ] {
            assert!(find(text).is_empty(), "{text}");
        }
        let typed = concat!("x", "sk-proj-", "abc-def-ghi-jkl-mnoP");
        assert_eq!(
            find(typed),
            [Finding {
                line: 1,
                shape: "typed API key"
            }]
        );
    }

    /// The message reading's shapes count on each line, but a key block's
    /// markers alone don't; a block's body is counted across lines and
    /// past its header fields.
    #[test]
    fn word_shapes_count_per_line_and_key_blocks_need_a_body() {
        let text = concat!("a\npassword=Zx9kq2LmQ7", "vB4nT8rW1y\n");
        assert_eq!(
            find(text),
            [Finding {
                line: 2,
                shape: "password or token assignment"
            }]
        );
        let header = concat!("-----BEGIN RSA PRIV", "ATE KEY-----");
        assert!(find(header).is_empty());
        assert!(find(&format!("{header}\n-----END")).is_empty());
        let body = "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES\n\nMIIEow\\nIBAAKCAQEA\n";
        assert_eq!(
            find(&format!("x\n{header}\n{body}")),
            [Finding {
                line: 2,
                shape: "private key"
            }]
        );
    }

    /// A long run of prefixes, typed or not, is read in linear time.
    #[test]
    fn repeated_prefixes_are_read_in_linear_time() {
        let started = std::time::Instant::now();
        for unit in ["sk-proj-", "AIza", "sk-", "ghp_", "-----BEGIN "] {
            let _ = find(&format!("x{}", unit.repeat(100_000)));
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
    }

    /// A typed key's prefix is made of its body characters: [`super::Run`]
    /// relies on it.
    #[test]
    fn typed_prefixes_are_made_of_their_body() {
        for shape in super::SHAPES.iter().filter(|s| s.upper) {
            assert!(shape.prefix.bytes().all(shape.body), "{}", shape.prefix);
        }
    }
}
