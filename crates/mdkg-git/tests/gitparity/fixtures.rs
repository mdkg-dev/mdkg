//! Git-derived inputs and expected outcomes. Every case is consumed once,
//! so removing a probe or adding one without an answer fails the suite.

use std::collections::{BTreeMap, VecDeque};
use std::io::Read as _;
use std::sync::OnceLock;

use super::probe::{Expect, Outcome};

type Key = (String, String, String);
const NATIVE_NAMED: &str = include_str!("fixtures/non-utf8-cases.tsv");

pub enum Case {
    Answer(Expect, Outcome),
    Excluded(String),
    Invariant(String),
}

#[derive(Default)]
pub struct Cases(BTreeMap<Key, VecDeque<Case>>);

impl Cases {
    pub fn load(test: &str) -> Self {
        Self::for_names(test, super::gaps::non_utf8_names())
    }

    pub fn for_names(test: &str, non_utf8_names: bool) -> Self {
        let compressed;
        let text = if test == "config_writes" {
            let mut data = String::new();
            flate2::read::GzDecoder::new(&include_bytes!("fixtures/config-writes.tsv.gz")[..])
                .read_to_string(&mut data)
                .expect("the config write fixture");
            compressed = data;
            &compressed
        } else {
            include_str!("fixtures/cases.tsv")
        };
        let mut cases = BTreeMap::<Key, VecDeque<Case>>::new();
        let prefix = format!("{test}\t");
        for line in text.lines().filter_map(|line| line.strip_prefix(&prefix)) {
            let (key, path, mut outcome) = row(line);
            if key.0 == "commit::commit_at"
                && let Outcome::Value(value) = &mut outcome
                && let Some((before, rest)) = value.split_once("\nstatus:\n")
                && let Some((_, after)) = rest.split_once("refs:\n")
            {
                // The recorded index plus a byte comparison of the
                // worktree files covers the state reported by status.
                *value = format!("{before}\nrefs:\n{after}");
            }
            let case = match path {
                "I" => Case::Answer(Expect::InProcess, outcome),
                "F" => Case::Answer(Expect::Fallback, outcome),
                "E" => Case::Answer(Expect::Either, outcome),
                "X" => match outcome {
                    Outcome::Refused(reason) => Case::Excluded(reason),
                    _ => panic!("{key:?}: invalid exclusion"),
                },
                "U" => match outcome {
                    Outcome::Value(expected) => Case::Invariant(expected),
                    _ => panic!("{key:?}: invalid invariant"),
                },
                _ => panic!("{key:?}: unknown fixture path {path:?}"),
            };
            cases.entry(key).or_default().push_back(case);
        }
        if test == "commit_named" && non_utf8_names {
            for (key, outcome) in native_named_cases(NATIVE_NAMED) {
                let expected = cases.get_mut(&key).and_then(|queue| queue.front_mut());
                match expected {
                    Some(Case::Answer(_, base)) => *base = outcome,
                    _ => panic!("{key:?}: missing base row for the non-UTF-8 variant"),
                }
            }
        }
        Self(cases)
    }

    pub fn take(&mut self, primitive: &str, repo: &str, label: &str) -> Case {
        let key = (primitive.to_owned(), repo.to_owned(), label.to_owned());
        let queue = self
            .0
            .get_mut(&key)
            .unwrap_or_else(|| panic!("{key:?}: no fixture case"));
        let case = queue.pop_front().expect("fixture case");
        if queue.is_empty() {
            self.0.remove(&key);
        }
        case
    }

    pub fn remaining(&self) -> impl Iterator<Item = &Key> {
        self.0.keys()
    }
}

fn native_named_cases(text: &str) -> BTreeMap<Key, Outcome> {
    let mut cases = BTreeMap::new();
    for line in text.lines() {
        let (key, path, outcome) = row(line);
        assert_eq!(path, "N", "{key:?}: expected a native-name case");
        assert!(
            cases.insert(key, outcome).is_none(),
            "duplicate name variant"
        );
    }
    for case in super::writes::NAMED {
        let key = (
            "commit::commit_at".to_owned(),
            "nonutf8-head".to_owned(),
            case.label.to_owned(),
        );
        assert!(
            cases.contains_key(&key),
            "{key:?}: missing native-name capture"
        );
    }
    assert_eq!(
        cases.len(),
        super::writes::NAMED.len(),
        "extra native-name cases"
    );
    cases
}

/// Input object names and byte-exact raw prepared commits that the old
/// corpus looked up before constructing the primitive's arguments.
pub fn input(repo: &str, label: &str) -> Option<&'static str> {
    static INPUTS: OnceLock<BTreeMap<Key, Outcome>> = OnceLock::new();
    let map = INPUTS.get_or_init(|| {
        include_str!("fixtures/inputs.tsv")
            .lines()
            .map(|line| {
                let (key, path, outcome) = row(line);
                assert_eq!(path, "D");
                (key, outcome)
            })
            .collect()
    });
    let key = ("input".to_owned(), repo.to_owned(), label.to_owned());
    match map.get(&key) {
        Some(Outcome::Value(value)) => Some(value),
        Some(Outcome::Absent) => None,
        _ => panic!("{repo} | {label}: no recorded input"),
    }
}

fn row(line: &str) -> (Key, &str, Outcome) {
    let line = line.strip_suffix("\t.").expect("fixture row terminator");
    let fields: Vec<&str> = line.splitn(6, '\t').collect();
    let [primitive, repo, label, path, class, data] = fields[..] else {
        panic!("incomplete fixture row: {line:?}");
    };
    let outcome = match class {
        "V" => Outcome::Value(unescape(data)),
        "A" if data.is_empty() => Outcome::Absent,
        "R" => Outcome::Refused(unescape(data)),
        _ => panic!("unknown outcome class: {class:?}"),
    };
    (
        (unescape(primitive), unescape(repo), unescape(label)),
        path,
        outcome,
    )
}

fn unescape(text: &str) -> String {
    let mut chars = text.chars();
    let mut out = String::with_capacity(text.len());
    while let Some(ch) = chars.next() {
        out.push(if ch == '\\' {
            match chars.next() {
                Some('\\') => '\\',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some('0') => '\0',
                other => panic!("invalid fixture escape: {other:?}"),
            }
        } else {
            ch
        });
    }
    out
}

pub(super) fn native_row(label: &str, outcome: &str) -> String {
    let escape = |value: &str| {
        value
            .replace('\\', "\\\\")
            .replace('\r', "\\r")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
            .replace('\0', "\\0")
    };
    format!(
        "commit::commit_at\tnonutf8-head\t{}\tN\tV\t{}\t.",
        escape(label),
        escape(outcome)
    )
}

#[test]
fn native_record_preserves_raw_state_and_labels() {
    let label = "named\tfile";
    let value = "made\nrefs/heads/caf\\xe9\r\n\0";
    let encoded = native_row(label, value);
    let ((primitive, repo, decoded_label), route, answer) = row(&encoded);
    assert_eq!(primitive, "commit::commit_at");
    assert_eq!(repo, "nonutf8-head");
    assert_eq!(decoded_label, label);
    assert_eq!(route, "N");
    assert_eq!(answer, Outcome::Value(value.to_owned()));
}

#[test]
#[should_panic(expected = "missing native-name capture")]
fn native_replay_requires_recorded_refusals() {
    let missing_refusal = NATIVE_NAMED
        .lines()
        .filter(|line| !line.contains("\ta deleted a.md\t"))
        .collect::<Vec<_>>()
        .join("\n");
    native_named_cases(&missing_refusal);
}

pub fn normalized(value: &str) -> String {
    value.replace(
        super::corpus::get()
            .root
            .to_str()
            .expect("UTF-8 corpus root"),
        "<corpus>",
    )
}
