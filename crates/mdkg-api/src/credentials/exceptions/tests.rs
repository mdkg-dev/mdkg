use super::Exceptions;

const OWNER: &str = "task-01a20a36-4cc8-77a2-8ba9-232f9e5cb169";

fn parse(text: &str) -> Result<Exceptions, String> {
    Exceptions::parse(text, "2026-11-24")
}

/// An AWS key id fixture, assembled so this file holds none.
fn key() -> String {
    concat!("AK", "IA").to_owned() + "IOSFODNN7EXAMPLE"
}

/// Another credential: a GitHub token.
fn token() -> String {
    concat!("gh", "p_").to_owned() + &"a1B2".repeat(9)
}

const VALUE: &str = "value = [\"AK\", \"IAIOSFODNN7EXAMPLE\"]";

/// A whole-file entry excuses its file; an entry whose file wasn't read
/// is absent; one that excused nothing in a file that was read is stale,
/// named by its row.
#[test]
fn entries_excuse_their_files_and_unused_ones_are_stale() {
    let text = format!(
        "[[exception]]\npath = \"a.rs\"\n{VALUE}\nowner = \"{OWNER}\"\n\
         expires = 2026-12-31\nreason = \"pending a split\"\n\n\
         [[exception]]\npath = \"scan.py\"\npermanent = \"the detector's own patterns\"\n\n\
         [[exception]]\npath = \"gone.sh\"\npermanent = \"exported elsewhere\"\n"
    );
    let mut list = parse(&text).expect("valid list");
    assert!(
        list.findings("a.rs", &format!("let x = \"{}\";", key()))
            .is_empty()
    );
    assert_eq!(
        list.findings("a.rs", &format!("let y = \"{}\";", token()))
            .len(),
        1
    );
    assert_eq!(list.findings("b.rs", &key()).len(), 1);
    let read = |p: &str| p != "gone.sh";
    assert_eq!(list.stale(read), ["exception 2"]);
    // A whole-file entry counts as used only once its file holds a finding.
    assert!(list.findings("scan.py", "anything").is_empty());
    assert_eq!(list.stale(read), ["exception 2"]);
    assert!(list.findings("scan.py", &token()).is_empty());
    assert!(list.stale(read).is_empty());
    assert!(parse("").expect("an empty list").stale(|_| true).is_empty());
}

/// The gate's recorded corpus (D2): each case is a tree of files and an
/// exception list, with the problems the gate reports or its refusal.
const CORPUS: &str = include_str!("../../../tests/fixtures/credentials/gate-corpus.json");

/// A corpus text: its fragments, joined.
fn joined(parts: &serde_json::Value) -> String {
    parts
        .as_array()
        .expect("fragments")
        .iter()
        .map(|p| p.as_str().expect("fragment"))
        .collect()
}

/// A case's `exceptions` as the list's TOML, each row permanent.
fn corpus_list(rows: &serde_json::Value) -> String {
    let mut text = String::new();
    for row in rows.as_array().into_iter().flatten() {
        text += &format!("[[exception]]\npath = {}\n", row["path"]);
        if let Some(parts) = row.get("value") {
            text += &format!("value = {parts}\n");
        }
        text += "permanent = \"a corpus case\"\n\n";
    }
    text
}

/// F4 and D2: every case of the recorded corpus that needs no link or
/// special file (a case with `runs` only when they name `detector`), read
/// by the one detector through the list, gives exactly its recorded
/// problems or its recorded refusal: an exact carried value
/// is excused, and a larger match holding it, a finding across lines
/// from it, a second finding beside or after it, another key of its
/// shape and its key in another file are not.
#[test]
fn the_recorded_corpus_holds_on_the_detector() {
    let corpus: serde_json::Value = serde_json::from_str(CORPUS).expect("corpus JSON");
    assert_eq!(corpus["version"], 1);
    let mut ran = 0;
    let mut wrong = Vec::new();
    for case in corpus["cases"].as_array().expect("cases") {
        let routed = case.get("runs").and_then(serde_json::Value::as_array);
        let runs_here = match routed {
            Some(runs) => runs.iter().any(|r| r == "detector"),
            None => case.get("outside").is_none() && case.get("replace").is_none(),
        };
        if !runs_here {
            continue;
        }
        let name = case["name"].as_str().expect("a name");
        let expect = &case["expect"];
        ran += 1;
        let mut list = match parse(&corpus_list(&case["exceptions"])) {
            Ok(list) => list,
            Err(err) => {
                let want = expect["refused"].as_str();
                if !want.is_some_and(|w| err.contains(w)) {
                    wrong.push(format!("{name}: refused: {err}"));
                }
                continue;
            }
        };
        if expect.get("refused").is_some() {
            wrong.push(format!("{name}: not refused"));
            continue;
        }
        let files = case["files"].as_object().expect("files");
        let mut problems: Vec<String> = Vec::new();
        for (path, text) in files {
            for finding in list.findings(path, &joined(text)) {
                problems.push(format!("{path}:{}: {}", finding.line, finding.shape));
            }
        }
        for row in list.stale(|p| files.contains_key(p)) {
            problems.push(format!("stale {row}"));
        }
        problems.sort();
        let want: Vec<&str> = expect["problems"]
            .as_array()
            .expect("problems")
            .iter()
            .map(|p| p.as_str().expect("a problem"))
            .collect();
        if problems != want {
            wrong.push(format!("{name}: {problems:?}"));
        }
    }
    assert!(ran >= 15, "{ran} cases ran");
    assert!(
        wrong.is_empty(),
        "cases that don't hold:\n{}",
        wrong.join("\n")
    );
}

/// F3: no problem quotes the list: a bad row, an unknown key, a bad path
/// or invalid TOML is named by row or line and a fixed reason.
#[test]
fn problems_never_quote_the_list() {
    let secret = token();
    for bad in [
        format!("[[exception]]\npath = \"a.rs\"\n{secret} = 1\npermanent = \"p\"\n"),
        format!("[[exception]]\npath = \"/{secret}\"\npermanent = \"p\"\n"),
        format!("[[exception]]\npath = \"a.rs\"\nvalue = [\"{secret}x\"\npermanent = \"p\"\n"),
        format!("[[exception]]\npath = \"a.rs\"\nline = \"{secret}\"\npermanent = \"p\"\n"),
        format!("{secret}\n"),
        format!("[[exception]]\npath = \"a.rs\"\nvalue = [\"not one {secret}"),
    ] {
        let err = parse(&bad).expect_err(&bad);
        assert!(!err.contains(&secret), "{err}");
        assert!(!err.contains("a.rs"), "{err}");
        assert!(
            err.starts_with("exception 1: ") || err.starts_with("line "),
            "{err}"
        );
    }
    let err = parse(&format!("\n\n{secret}\n")).expect_err("not TOML");
    assert_eq!(err, "line 3: not valid TOML");
}

/// A value must be one credential the gate reads, in nonempty fragments.
#[test]
fn a_value_is_one_credential_in_fragments() {
    let row = |value: &str| format!("[[exception]]\npath = \"a.rs\"\n{value}\npermanent = \"p\"\n");
    for (bad, why) in [
        (
            row("value = [\"plain\", \"text\"]"),
            "one credential key, whole",
        ),
        (
            row("value = [\"AK\", \"IAIOSFODNN7EXAMPLEzz\"]"),
            "one credential key, whole",
        ),
        (row("value = []"), "array of nonempty strings"),
        (row("value = [\"AK\", \"\"]"), "array of nonempty strings"),
        (row("value = \"AKIA\""), "array of nonempty strings"),
    ] {
        let err = parse(&bad).expect_err(&bad);
        assert!(err.contains(why), "{bad}: {err}");
    }
    assert!(parse(&row(VALUE)).is_ok());
}

/// Each entry needs a lifetime: a permanent reason, or an owner task,
/// an expiry not yet past and a reason; nothing else is accepted.
#[test]
fn entries_need_a_lifetime_and_known_keys() {
    let dated = |extra: &str| format!("[[exception]]\npath = \"a.rs\"\n{extra}\n");
    for (bad, why) in [
        (dated(""), "needs a full owner task id"),
        (dated("permanent = \"\""), "nonempty string"),
        (
            dated(&format!("owner = \"{OWNER}\"\nexpires = 2026-12-31")),
            "needs a `reason`",
        ),
        (
            dated(&format!(
                "owner = \"{OWNER}\"\nexpires = 2026-11-23\nreason = \"r\""
            )),
            "past its expiry date",
        ),
        (
            dated("owner = \"task-12\"\nexpires = 2026-12-31\nreason = \"r\""),
            "full owner task id",
        ),
        (
            dated(&format!(
                "owner = \"{OWNER}\"\nexpires = \"2026-12-31\"\nreason = \"r\""
            )),
            "expires date",
        ),
        (
            dated(&format!("permanent = \"p\"\nowner = \"{OWNER}\"")),
            "either permanent",
        ),
        (dated("permanent = \"p\"\nshape = \"x\""), "an unknown key"),
        (
            "[[exception]]\npath = \"../a.rs\"\npermanent = \"p\"\n".to_owned(),
            "relative",
        ),
        ("[other]\nx = 1\n".to_owned(), "only [[exception]] rows"),
        (
            format!("{0}{0}", dated("permanent = \"p\"")),
            "exception 2: listed twice",
        ),
    ] {
        let err = parse(&bad).expect_err(&bad);
        assert!(err.contains(why), "{bad}: {err}");
    }
    assert!(
        parse(&dated(&format!(
            "owner = \"{OWNER}\"\nexpires = 2026-11-24\nreason = \"r\""
        )))
        .is_ok(),
        "an entry is good through its expiry day"
    );
}

#[test]
fn today_is_a_date() {
    let today = super::today();
    assert!(mdkg_format::node::is_calendar_date(&today), "{today}");
}
