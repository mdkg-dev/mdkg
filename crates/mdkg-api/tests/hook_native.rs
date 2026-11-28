//! The native hook corpus golden (KHOOKMAP R2, R6): every recorded harness
//! payload under `crates/mdkg-api/tests/fixtures/hook-native/<harness>-<version>/`
//! parses to the canonical input it names, parses the same with an unknown
//! field added, is refused with any required field removed, and each
//! outcome renders as the file records. The expectations were recorded once
//! from mdkg-run's own parse and render, before the move into mdkg-api; a
//! render is what mdkg-run's callers print, so a pair the harness has no
//! response for (`native::Unsupported`) is recorded as an empty one. Each
//! payload is also refused one byte over the caller's limit, and no
//! diagnostic carries a payload's content (R4).

use std::path::{Path, PathBuf};

use mdkg_api::hook::native::{self, Event, Input, Outcome, Rendered};
use mdkg_session::Harness;
use serde_json::{Value, json};

/// The `mdkg hooks` router's limit.
const LIMIT: usize = 1 << 20;

const MARKER: &str = "PRIVATE_PAYLOAD_MARKER";

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hook-native")
}

/// Every string in `v` with the marker appended, but the protocol names a
/// parse matches on (the event, the tool, the start source).
fn marked(v: &Value) -> Value {
    const NAMES: &[&str] = &["hook_event_name", "tool_name", "tool", "source"];
    match v {
        Value::String(s) => Value::String(format!("{s}{MARKER}")),
        Value::Array(a) => Value::Array(a.iter().map(marked).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, v)| {
                    let v = if NAMES.contains(&k.as_str()) {
                        v.clone()
                    } else {
                        marked(v)
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

fn cases() -> Vec<(PathBuf, Value)> {
    let mut out = Vec::new();
    let mut dirs: Vec<_> = std::fs::read_dir(corpus())
        .expect("the corpus folder")
        .map(|e| e.expect("entry").path())
        .collect();
    dirs.sort();
    for dir in dirs {
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .expect("a harness folder")
            .map(|e| e.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file).expect("a corpus file");
            out.push((file, serde_json::from_str(&text).expect("corpus JSON")));
        }
    }
    out
}

fn event(name: &str) -> Event {
    match name {
        "start" => Event::Start,
        "stop" => Event::Stop,
        "wait" => Event::Wait,
        "edit" => Event::Edit,
        other => panic!("no mdkg event {other}"),
    }
}

fn parse(harness: Harness, event: Event, payload: &Value) -> Result<Input, String> {
    let bytes = serde_json::to_vec(payload).expect("bytes");
    native::parse(harness, event, &bytes, LIMIT)
}

fn canonical(parsed: &Result<Input, String>) -> Value {
    match parsed {
        Ok(i) => json!({"input": {
            "cwd": i.cwd,
            "session": i.session,
            "turn": i.turn,
            "harness_event": i.harness_event,
            "start_provenance": i.start_provenance,
            "stop_active": i.stop_active,
            "tool": i.tool,
            "command": i.command,
            "paths": i.paths,
        }}),
        Err(why) => json!({"refused": why}),
    }
}

fn outcomes() -> [(&'static str, Outcome); 5] {
    [
        ("silent", Outcome::Silent),
        ("context", Outcome::Context("You have mdkg mail: #7".into())),
        (
            "block",
            Outcome::Block("Claim src/a.rs before stopping.".into()),
        ),
        (
            "deny",
            Outcome::Deny("Claim src/a.rs: `mdkg claim src/a.rs`".into()),
        ),
        ("wake", Outcome::Wake("mdkg mail #7".into())),
    ]
}

fn rendered(r: &Rendered) -> Value {
    json!({"stdout": r.stdout, "stderr": r.stderr, "exit": r.exit})
}

fn render_all(harness: Harness, event: Event) -> Value {
    let mut out = serde_json::Map::new();
    for (name, outcome) in outcomes() {
        let r = native::render(harness, event, &outcome).unwrap_or_else(|u| u.legacy);
        out.insert(name.into(), rendered(&r));
    }
    Value::Object(out)
}

/// Removes the field `pointer` names; false when it isn't there.
fn remove(v: &mut Value, pointer: &str) -> bool {
    let (parent, key) = pointer.rsplit_once('/').expect("a JSON pointer");
    v.pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .is_some_and(|o| o.remove(key).is_some())
}

#[test]
fn every_corpus_payload_parses_and_renders_as_recorded() {
    let cases = cases();
    assert!(cases.len() >= 24, "the corpus is there: {}", cases.len());
    for (file, case) in cases {
        let name = file.display();
        let harness = Harness::parse(case["harness"].as_str().expect("harness")).expect("known");
        let event = event(case["event"].as_str().expect("event"));
        let payload = &case["payload"];
        let parsed = parse(harness, event, payload);
        let got = canonical(&parsed);
        assert_eq!(got, case["expect"]["parse"], "{name}: canonical input");
        // Today's callers' path reads it the same.
        assert_eq!(
            canonical(&native::parse_value_as_before(harness, event, payload)),
            got,
            "{name}: read as before"
        );
        // R3: the typed state the recorded input doesn't carry.
        if let Ok(input) = &parsed {
            assert_eq!(
                input.tool_unknown,
                case["tool_unknown"].as_bool().unwrap_or(false),
                "{name}: tool_unknown"
            );
        }

        // An unknown field is ignored.
        let mut extra = payload.clone();
        extra["mdkg_corpus_unknown_field"] = json!({"nested": [1, "x"]});
        assert_eq!(
            canonical(&parse(harness, event, &extra)),
            got,
            "{name}: an unknown field"
        );

        // A required field removed is refused, naming no content.
        for pointer in case["required"].as_array().expect("required") {
            let pointer = pointer.as_str().expect("a pointer");
            let mut missing = payload.clone();
            assert!(
                remove(&mut missing, pointer),
                "{name}: {pointer} is in the payload"
            );
            assert!(
                parse(harness, event, &missing).is_err(),
                "{name}: {pointer} removed"
            );
            let mut missing = marked(payload);
            remove(&mut missing, pointer);
            let err = parse(harness, event, &missing).expect_err(pointer);
            assert!(!err.contains(MARKER), "{name}: {pointer} removed: {err}");
        }
        if let Err(err) = parse(harness, event, &marked(payload)) {
            assert!(!err.contains(MARKER), "{name}: {err}");
        }

        // One byte over the caller's limit is refused before it's read.
        let bytes = serde_json::to_vec(payload).expect("bytes");
        assert!(native::parse(harness, event, &bytes, bytes.len() - 1).is_err());
        assert_eq!(
            canonical(&native::parse(harness, event, &bytes, bytes.len())),
            got,
            "{name}: at the limit"
        );

        assert_eq!(
            render_all(harness, event),
            case["expect"]["render"],
            "{name}: rendered outcomes"
        );
    }
}
