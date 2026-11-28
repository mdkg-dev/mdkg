//! The corpus is checked in, so no trace may hold a credential, a key, the
//! recording machine's paths or its user: every scenario ran in a scratch
//! HOME with a made-up environment, and this test fails if anything that
//! looks like a secret got into a trace anyway.

use std::path::Path;

use serde_json::Value;

/// What in `text` looks like a credential, if anything.
fn credential(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let starts_word = |i: usize| i == 0 || !b[i - 1].is_ascii_alphanumeric();
    for (i, _) in text.char_indices() {
        let rest = &text[i..];
        let hit = |what: &str| Some(format!("{what} at byte {i}"));
        if starts_word(i) {
            if rest.starts_with("sk-") {
                return hit("an `sk-` key");
            }
            if rest.starts_with("ghp_")
                || rest.starts_with("gho_")
                || rest.starts_with("github_pat_")
            {
                return hit("a GitHub token");
            }
            if rest.len() > 4 && rest.starts_with("xox") && rest.as_bytes()[4] == b'-' {
                return hit("a Slack token");
            }
            if rest.starts_with("AKIA")
                && rest.len() >= 20
                && rest.as_bytes()[4..20]
                    .iter()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            {
                return hit("an AWS access key id");
            }
        }
        if rest.starts_with("Bearer ") {
            return hit("a bearer token");
        }
        if rest.starts_with("-----BEGIN") {
            return hit("a PEM block");
        }
    }
    None
}

/// The longest run of base64 or hex characters in `text`, but for the ids
/// mdkg itself writes there: a body fence's nonce (`mdkg-<32 hex>`, also
/// `mdkg-work-item-<64 hex>`), a digest (`sha256:<64 hex>`), an imported
/// message's id (`import:<32 hex>`) and a git
/// object id (40 lowercase hex: a prompt names the turn's commits).
fn longest_key_run(text: &str) -> usize {
    let key = |c: u8| c.is_ascii_alphanumeric() || c == b'+' || c == b'/' || c == b'=' || c == b'_';
    let b = text.as_bytes();
    let mut best = 0;
    let mut i = 0;
    while i < b.len() {
        if !key(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && key(b[i]) {
            i += 1;
        }
        let run = &text[start..i];
        let before = &text[..start];
        let hex = run
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
        let fenced = ["mdkg-", "mdkg-work-item-", "sha256:", "import:"]
            .iter()
            .any(|p| before.ends_with(p));
        let id = hex && (run.len() == 40 || ((run.len() == 32 || run.len() == 64) && fenced));
        if !id {
            best = best.max(run.len());
        }
    }
    best
}

fn strings<'a>(v: &'a Value, path: String, out: &mut Vec<(String, &'a str)>) {
    match v {
        Value::String(s) => out.push((path, s)),
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                strings(x, format!("{path}[{i}]"), out);
            }
        }
        Value::Object(m) => {
            for (k, x) in m {
                out.push((format!("{path}.<key>"), k));
                strings(x, format!("{path}.{k}"), out);
            }
        }
        _ => {}
    }
}

/// This machine's host name, in full and before its first dot.
fn host_names() -> Vec<String> {
    let full = std::process::Command::new("/bin/hostname")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let short = full.split('.').next().unwrap_or_default().to_string();
    [full, short].into_iter().filter(|h| h.len() > 2).collect()
}

/// The findings for one trace file's text.
fn findings(text: &str) -> Vec<String> {
    let v: Value = serde_json::from_str(text).expect("a trace is JSON");
    let mut all = Vec::new();
    strings(&v, String::new(), &mut all);
    let mut out = Vec::new();
    for (path, s) in &all {
        if let Some(what) = credential(s) {
            out.push(format!("{path}: {what}"));
        }
    }
    // A harness call's environment value, argument or stdin is a path, a
    // flag, an id or prose: a long run of key characters there is a key.
    // (The fake drops credential-shaped variable names, but redacts only
    // paths in argv and stdin.)
    for (path, s) in &all {
        let harness = path.starts_with(".harness_calls[")
            && (path.contains("].env.") || path.contains("].argv[") || path.ends_with("].stdin"))
            && !path.ends_with("<key>");
        if harness && longest_key_run(s) >= 32 {
            out.push(format!(
                "{path}: a {}-character key-like value",
                longest_key_run(s)
            ));
        }
    }
    // The recording machine's home folder and user never appear.
    if let Some(home) = std::env::var_os("HOME").filter(|h| h.len() > 1) {
        let home = home.to_string_lossy().into_owned();
        if text.contains(&home) {
            out.push(format!("names this machine's HOME ({home})"));
        }
    }
    if let Some(user) = std::env::var_os("USER").filter(|u| u.len() > 2) {
        let user = user.to_string_lossy().into_owned();
        if text.contains(&user) {
            out.push(format!("names this machine's user ({user})"));
        }
    }
    // Nor the machine's host name (a launcher's turn journal names it).
    for host in host_names() {
        if text.contains(&host) {
            out.push(format!("names this machine's host ({host})"));
        }
    }
    // A placeholder is a whole path element: `${home}mp` would be a
    // redaction that cut a path in two.
    let mut at = 0;
    while let Some(i) = text[at..].find("${") {
        let i = at + i;
        if let Some(end) = text[i..].find('}') {
            let next = text[i + end + 1..].chars().next();
            if next.is_some_and(|c| c.is_ascii_alphanumeric() || "._-~".contains(c)) {
                out.push(format!(
                    "a placeholder runs into a path: {}",
                    &text[i..(i + end + 8).min(text.len())]
                ));
            }
        }
        at = i + 2;
    }
    // A home folder by its usual spelling (a placeholder's `${scratch}/home`
    // isn't one).
    for home in ["/Users/", "/home/", "/private/"] {
        let mut at = 0;
        while let Some(i) = text[at..].find(home) {
            let i = at + i;
            if !text[..i].ends_with('}') {
                out.push(format!("names a home folder ({home}...)"));
                break;
            }
            at = i + 1;
        }
    }
    out
}

#[test]
fn no_trace_holds_a_credential_a_home_folder_or_the_user() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("traces");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("the corpus")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    files.sort();
    assert!(!files.is_empty(), "no traces in {}", dir.display());
    let mut bad = Vec::new();
    for f in &files {
        let text = std::fs::read_to_string(f).expect("a trace is text");
        for finding in findings(&text) {
            bad.push(format!("{}: {finding}", name(f)));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

fn name(p: &Path) -> String {
    p.file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

/// The scan finds each kind it looks for, and passes the ids a trace holds.
#[test]
fn the_scan_catches_planted_secrets_and_passes_ids() {
    let env =
        |k: &str, v: &str| serde_json::json!({"harness_calls": [{"env": {k: v}}]}).to_string();
    // Assembled, so no whole fake credential sits in the source for the
    // repository's own leak scan to find.
    for planted in [
        concat!("sk", "-ant-api03-abcdefghijklmnop"),
        concat!("token gh", "p_abcdefghijklmnopqrstuvwxyz0123456789"),
        concat!("xo", "xb-1234-5678"),
        concat!("AK", "IAABCDEFGHIJKLMNOP"),
        "Authorization: Bearer abc.def",
        concat!("-----BEGIN OPENSSH PRIV", "ATE KEY-----"),
    ] {
        let text = serde_json::json!({"steps": [{"note": planted}]}).to_string();
        assert!(!findings(&text).is_empty(), "missed {planted}");
    }
    assert!(!findings(&env("API_KEY", "0123456789abcdef0123456789abcdef01")).is_empty());
    for field in ["argv", "stdin"] {
        let value = if field == "argv" {
            serde_json::json!(["--api-key", "0123456789abcdef0123456789abcdef01"])
        } else {
            serde_json::json!("use 0123456789abcdef0123456789abcdef01")
        };
        let text = serde_json::json!({"harness_calls": [{field: value}]}).to_string();
        assert!(!findings(&text).is_empty(), "missed a key in {field}");
    }
    // Split so the public export's path-leak check doesn't flag the fixture.
    assert!(!findings(&env("HOME", concat!("/", "Users/someone/x"))).is_empty());
    assert!(!findings(&env("TMPDIR", "/private/var/folders/x")).is_empty());
    assert!(!findings(&env("TMPDIR", "${home}mp/x")).is_empty());
    // What traces do hold: task ids (`task-`), UUIDs, digests, and body
    // fences' nonces in a prompt.
    let fine = serde_json::json!({
        "kernel_calls": [{"actor": "task-01a1f4db-f5b5", "body": {"digest": format!("sha256:{}", "a".repeat(64))}}],
        "harness_calls": [{"env": {"MDKG_RUN_TURN": "01a1f6e8-b76e-7091-af09-be0f0599593a", "HOME": "${scratch}/home"},
                           "argv": ["--session-id", "01a1f6e8-b76e-7091-af09-be0f0599593a"],
                           "stdin": format!("BEGIN BODY mdkg-{h}\nhi\nEND BODY mdkg-{h}\n{d} at {c}, id: import:{h}", h = "0123456789abcdef".repeat(2), d = format!("sha256:{}", "e".repeat(64)), c = "0a".repeat(20))}],
    })
    .to_string();
    assert_eq!(findings(&fine), Vec::<String>::new());
}
