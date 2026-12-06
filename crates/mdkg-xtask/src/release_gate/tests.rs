//! The receipt's strict parse, the version grammar and verify's refusals
//! that come before any binary runs. A changed binary and the full check
//! run through the built xtask, in tests/release_gate_proofs.rs.

use std::ffi::OsStr;

use super::receipt::{Binary, Case, Receipt, SCHEMA, parse};
use super::*;

const E: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn receipt() -> Receipt {
    let case = |id: &str| Case {
        id: id.into(),
        status: "pass".into(),
        binary_role: CANDIDATE.into(),
    };
    Receipt {
        schema: SCHEMA.into(),
        head: E.into(),
        rules_sha256: "a".repeat(64),
        probe_timeout_secs: Some(DEFAULT_PROBE_TIMEOUT_SECS),
        binaries: vec![Binary {
            role: CANDIDATE.into(),
            path: "/nonexistent/release-gate/mdkg".into(),
            sha256: "b".repeat(64),
            version: "9.9.9".into(),
            commit: E.into(),
        }],
        cases: vec![case(CASE_TREE), case(CASE_MCP), case(CASE_PIN)],
    }
}

fn json(r: &Receipt) -> String {
    serde_json::to_string_pretty(r).expect("json")
}

#[test]
fn a_written_receipt_parses_back() {
    let mut r = receipt();
    assert_eq!(parse(json(&r).as_bytes()).as_ref(), Ok(&r));
    r.probe_timeout_secs = None;
    let legacy = json(&r);
    assert!(!legacy.contains("probe_timeout_secs"));
    assert_eq!(parse(legacy.as_bytes()), Ok(r));
}

#[test]
fn a_present_probe_timeout_must_be_an_integer_in_range() {
    use serde_json::json;

    let mut receipt = serde_json::to_value(receipt()).expect("receipt");
    for seconds in [1, 3600] {
        receipt["probe_timeout_secs"] = json!(seconds);
        let read = parse(receipt.to_string().as_bytes()).expect("timeout in range");
        assert_eq!(read.probe_timeout_secs.map(u64::from), Some(seconds));
    }
    for value in [
        json!(0),
        json!(3601),
        json!(u64::MAX),
        json!(null),
        json!(1.0),
        json!("1"),
    ] {
        receipt["probe_timeout_secs"] = value;
        let error = parse(receipt.to_string().as_bytes()).expect_err("invalid timeout");
        assert_eq!(error.code(), "release_gate.receipt_invalid");
        assert!(error.to_string().contains("probe_timeout_secs"), "{error}");
    }
}

#[test]
fn the_parse_refuses_what_export_receipts_refuse() {
    let text = json(&receipt());
    let code = |bytes: &[u8]| parse(bytes).expect_err("refused").code();
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(text.as_bytes());
    assert_eq!(code(&bom), "release_gate.receipt_invalid");
    assert_eq!(code(b"[1]"), "release_gate.receipt_invalid");
    assert_eq!(code(&[b'{', 0xff, b'}']), "release_gate.receipt_invalid");
    assert_eq!(
        code(&vec![b' '; receipt::MAX_RECEIPT + 1]),
        "release_gate.receipt_invalid"
    );
    let unknown = text.replacen("\"head\"", "\"extra\": 1,\n  \"head\"", 1);
    assert!(
        parse(unknown.as_bytes())
            .expect_err("unknown")
            .to_string()
            .contains("unknown field")
    );
    let nested = text.replacen("\"role\"", "\"extra\": 1,\n      \"role\"", 1);
    assert!(
        parse(nested.as_bytes())
            .expect_err("nested unknown")
            .to_string()
            .contains("unknown field")
    );
    let top = text.replacen(
        "\"head\"",
        &format!("\"head\": \"{OTHER}\",\n  \"head\""),
        1,
    );
    let err = parse(top.as_bytes()).expect_err("duplicate");
    assert!(err.to_string().contains("duplicate key \"head\""), "{err}");
    let inner = text.replacen("\"status\"", "\"status\": \"fail\",\n      \"status\"", 1);
    let err = parse(inner.as_bytes()).expect_err("nested duplicate");
    assert!(
        err.to_string().contains("duplicate key \"status\""),
        "{err}"
    );
    let other = text.replace(SCHEMA, "mdkg.release-gate.host.v2");
    assert_eq!(code(other.as_bytes()), "release_gate.schema_unsupported");
    assert_eq!(code(br#"{"head":"x"}"#), "release_gate.receipt_invalid");
    assert_eq!(
        code(format!("{text} x").as_bytes()),
        "release_gate.receipt_invalid"
    );
}

#[test]
fn the_version_line_is_read_strictly() {
    let id = identity::parse(&format!(
        "mdkg 0.7.7 (commit {E}, built 2026-12-05T13:14:12Z)"
    ));
    assert_eq!(
        id,
        Ok(identity::Identity {
            version: "0.7.7".into(),
            commit: E.into()
        })
    );
    let no_fido2 = format!(
        "mdkg 0.7.7 (commit {E}, built 2026-12-05T00:00:00Z; no FIDO2 in this build: use a build for glibc \
         Linux or macOS (a gnu release archive, Homebrew, or cargo install there))"
    );
    assert!(identity::parse(&no_fido2).is_ok());
    let sha256 = "ab".repeat(32);
    assert_eq!(
        identity::parse(&format!(
            "mdkg 0.7.7 (commit {sha256}, built 2024-02-29T00:00:00Z)"
        ))
        .expect("SHA-256")
        .commit,
        sha256
    );
    for line in [
        format!("mdkg 0.7.7 (commit {E}, built 2026-12-05T00:00:00Z trailing)"),
        format!("mdkg 0.7.7 (commit {E}, built 2026-02-29T00:00:00Z)"),
        format!("mdkg 0.7.7 (commit {E}, built 2026-12-05T24:00:00Z)"),
        format!("mdkg 0.7.7 (commit {E}, dirty, built 2026-12-05T00:00:00Z)"),
        format!("mdkg 0.7.7 (commit {E}, dirty unknown, built 2026-12-05T00:00:00Z)"),
        "mdkg 0.7.7 (commit unknown, built 2026-12-05T00:00:00Z)".to_owned(),
        format!(
            "mdkg 0.7.7 (commit {}, built 2026-12-05T00:00:00Z)",
            &E[..12]
        ),
        format!("other 0.7.7 (commit {E}, built 2026-12-05T00:00:00Z)"),
        format!("mdkg 0.7.7 (commit {E}, built 2026-12-05; extra)"),
        format!("mdkg 0.7.7 (commit {E}, built 2026-12-05"),
    ] {
        assert!(identity::parse(&line).is_err(), "{line}");
    }
}

#[test]
fn bin_specs_and_required_cases_are_checked() {
    let specs = |s: &[&str]| parse_bins(&s.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
    assert_eq!(specs(&["candidate=/x"]).expect("ok").len(), 1);
    for bad in [
        &["candidate"][..],
        &["candidate="],
        &["=x"],
        &["Candidate=/x"],
        &["other=/x"],
        &["candidate=/x", "candidate=/y"],
    ] {
        assert_eq!(
            specs(bad).expect_err("bad").code(),
            "release_gate.usage",
            "{bad:?}"
        );
    }
    let req = |s: &[&str]| parse_required(&s.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>());
    assert_eq!(
        req(&["a,b", "c", "a"]),
        Ok(vec!["a".into(), "b".into(), "c".into()])
    );
    for bad in [&[][..], &[""], &["a,,b"], &["a, b"], &["a,"]] {
        assert_eq!(
            req(bad).expect_err("bad").code(),
            "release_gate.usage",
            "{bad:?}"
        );
    }
}

/// verify on a receipt written to a temp file, before any binary runs.
fn verify_code(r: &Receipt, expected: &str, required: &str) -> &'static str {
    let tmp = crate::env::PrivateTmp::in_temp_dir().expect("temp");
    let file = tmp.path.join("receipt.json");
    std::fs::write(&file, json(r)).expect("write");
    verify(
        &file,
        expected,
        &[required.to_owned()],
        None,
        OsStr::new("/usr/bin:/bin"),
        DEFAULT_PROBE_TIMEOUT_SECS.duration(),
    )
    .expect_err("refused")
    .code()
}

#[test]
fn verify_refuses_a_bad_receipt_before_running_anything() {
    let all = "leaks.tree,leaks.mcp,pin.identity";
    // A clean receipt gets as far as rehashing its (absent) binary.
    assert_eq!(
        verify_code(&receipt(), E, all),
        "release_gate.binary_changed"
    );
    assert_eq!(
        verify_code(&receipt(), OTHER, all),
        "release_gate.head_mismatch"
    );
    assert_eq!(verify_code(&receipt(), "abc", all), "release_gate.usage");
    let mut failed = receipt();
    failed.cases[2].status = "fail".into();
    assert_eq!(verify_code(&failed, E, all), "release_gate.case_failed");
    let mut missing = receipt();
    missing.cases.retain(|c| c.id != CASE_PIN);
    assert_eq!(verify_code(&missing, E, all), "release_gate.case_missing");
    let mut twice = receipt();
    twice.cases.push(twice.cases[0].clone());
    assert_eq!(verify_code(&twice, E, all), "release_gate.duplicate_case");
    let mut stray = receipt();
    stray.cases[0].binary_role = "other".into();
    assert_eq!(verify_code(&stray, E, all), "release_gate.receipt_invalid");
    let mut wrong = receipt();
    wrong.binaries[0].commit = OTHER.into();
    assert_eq!(verify_code(&wrong, E, all), "release_gate.head_mismatch");
    let mut roles = receipt();
    roles.binaries.push(roles.binaries[0].clone());
    assert_eq!(verify_code(&roles, E, all), "release_gate.receipt_invalid");
    let mut none = receipt();
    none.binaries[0].role = "other".into();
    none.cases
        .iter_mut()
        .for_each(|c| c.binary_role = "other".into());
    assert_eq!(verify_code(&none, E, all), "release_gate.receipt_invalid");
    let mut rules = receipt();
    rules.rules_sha256 = "A".repeat(64);
    assert_eq!(verify_code(&rules, E, all), "release_gate.receipt_invalid");
}

#[test]
fn nested_positional_arrays_are_invalid() {
    use serde_json::{json, to_value, to_vec};
    let valid = to_value(receipt()).expect("receipt JSON");
    for (field, element) in [
        ("cases", json!([CASE_PIN, "pass", CANDIDATE])),
        (
            "binaries",
            json!([CANDIDATE, "/bin/candidate", "b".repeat(64), "9.9.9", E]),
        ),
    ] {
        let mut bad = valid.clone();
        bad[field][0] = element;
        let err = parse(&to_vec(&bad).expect("JSON")).expect_err("sets must contain objects");
        assert_eq!(err.code(), "release_gate.receipt_invalid");
        assert!(err.to_string().contains(field));
    }
}

#[test]
fn verify_checks_all_binary_identities_and_the_slice_roles() {
    let required = "leaks.tree,leaks.mcp,pin.identity";
    let mut r = receipt();
    r.binaries.push(Binary {
        role: "additional".into(),
        commit: OTHER.into(),
        ..r.binaries[0].clone()
    });
    assert_eq!(verify_code(&r, E, required), "release_gate.head_mismatch");

    r.binaries[1].commit = E.into();
    r.binaries[1].version = "0.0.1".into();
    assert_eq!(verify_code(&r, E, required), "release_gate.receipt_invalid");

    r.binaries[1].version = r.binaries[0].version.clone();
    for i in 0..r.cases.len() {
        r.cases[i].binary_role = "additional".into();
        assert_eq!(verify_code(&r, E, required), "release_gate.receipt_invalid");
        r.cases[i].binary_role = CANDIDATE.into();
    }
    assert_eq!(verify_code(&r, E, required), "release_gate.binary_changed");
}

#[test]
fn an_existing_temporary_receipt_is_preserved() {
    let dir = crate::env::PrivateTmp::in_temp_dir().expect("temp");
    let out = dir.path.join("receipt.json");
    let tmp = dir
        .path
        .join(format!(".receipt.json.tmp-{}", std::process::id()));
    std::fs::write(&tmp, "existing data").expect("create collision");
    assert!(receipt::write(&out, &receipt()).is_err());
    assert_eq!(
        std::fs::read_to_string(tmp).expect("preserved"),
        "existing data"
    );
    assert!(!out.exists());
}
