use super::*;

fn ev(seq: u64, ms: u64, kind: &str, data: Value) -> Event {
    Event {
        schema: mdkg_session::journal::SCHEMA.into(),
        turn: Some("/v1/agents/lane/turns/x".into()),
        seq: Some(seq),
        time: mdkg_format::time::rfc3339_ms(ms),
        kind: kind.into(),
        data,
    }
}

const TURN: &str = "01a1cad2-a822-7023-86da-d7d4f2dff86d";
const T0: u64 = 1_794_400_000_123;

fn journal() -> Vec<Event> {
    vec![
        ev(1, T0, "turn.started", json!({"turn_id": TURN, "number": 7})),
        ev(2, T0 + 5, "harness.starting", json!({"harness": "claude"})),
        ev(
            3,
            T0 + 10,
            "tool.started",
            json!({"class": "shell", "name": "Bash", "call_id": "c1",
                "summary": "cargo test --secret-arg /private/path"}),
        ),
        ev(
            4,
            T0 + 20,
            "tool.started",
            json!({"class": "read", "name": "Read", "call_id": null,
                "summary": "/private/path/file.rs"}),
        ),
        ev(
            5,
            T0 + 30,
            "tool.ended",
            json!({"class": "read", "name": "Read", "call_id": null, "ok": false}),
        ),
        ev(
            6,
            T0 + 1_010,
            "tool.ended",
            json!({"class": "shell", "name": "Bash", "call_id": "c1", "ok": true}),
        ),
        ev(
            7,
            T0 + 1_100,
            "tool.started",
            json!({"class": "edit", "name": "Edit", "call_id": "c3",
                "summary": "/private/path/b.rs"}),
        ),
        ev(
            8,
            T0 + 1_200,
            "text",
            json!({"text": "the agent's private reply"}),
        ),
        ev(9, T0 + 2_000, "turn.ended", json!({"outcome": "replied"})),
    ]
}

fn attrs(span: &Value) -> Map<String, Value> {
    span["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            let v = a["value"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap()
                .clone();
            (a["key"].as_str().unwrap().to_string(), v)
        })
        .collect()
}

#[test]
fn a_turn_with_three_tool_calls_is_four_spans_under_the_turn_and_no_tool_text() {
    let usage = json!({"input_tokens": 10, "output_tokens": null, "cost_usd": 0.25,
        "session_id": "ses-1", "model": "m-1", "effort": "high",
        "breakdown": {"input_tokens": "reported", "output_tokens": "unknown"}});
    let info = TurnInfo {
        agent: "lane",
        role: "worker",
        harness: "claude",
        turn_id: TURN,
        outcome: "replied",
        session: Some("older"),
        usage: Some(&usage),
    };
    let req = request(&info, &journal()).expect("request");
    let spans = req["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(spans.len(), 4);
    let turn = &spans[0];
    let trace = turn["traceId"].as_str().unwrap();
    assert_eq!(
        trace,
        uuid::Uuid::parse_str(TURN).unwrap().simple().to_string()
    );
    assert_eq!(turn["startTimeUnixNano"], nanos(T0));
    assert_eq!(turn["endTimeUnixNano"], nanos(T0 + 2_000));
    assert!(turn.get("parentSpanId").is_none());
    let a = attrs(turn);
    assert_eq!(a["mdkg.agent"], "lane");
    assert_eq!(a["mdkg.role"], "worker");
    assert_eq!(a["mdkg.harness"], "claude");
    assert_eq!(a["mdkg.turn.number"], "7");
    assert_eq!(a["mdkg.turn.outcome"], "replied");
    assert_eq!(a["mdkg.session.id"], "ses-1");
    assert_eq!(a["mdkg.model"], "m-1");
    assert_eq!(a["mdkg.effort"], "high");
    assert_eq!(a["mdkg.usage.input_tokens"], "10");
    assert_eq!(a["mdkg.usage.cost_usd"], 0.25);
    assert!(!a.contains_key("mdkg.usage.output_tokens"));
    assert_eq!(a["mdkg.usage.breakdown.output_tokens"], "unknown");
    assert_eq!(turn["status"]["code"], STATUS_OK);

    let mut ids = std::collections::BTreeSet::new();
    ids.insert(turn["spanId"].as_str().unwrap().to_string());
    for s in &spans[1..] {
        assert_eq!(s["traceId"], trace);
        assert_eq!(s["parentSpanId"], turn["spanId"]);
        assert!(ids.insert(s["spanId"].as_str().unwrap().to_string()));
    }
    let (bash, read, edit) = (attrs(&spans[1]), attrs(&spans[2]), attrs(&spans[3]));
    assert_eq!(bash["mdkg.tool.name"], "Bash");
    assert_eq!(bash["mdkg.tool.class"], "shell");
    assert_eq!(bash["mdkg.tool.ok"], true);
    assert_eq!(bash["mdkg.tool.duration_ms"], "1000");
    assert_eq!(read["mdkg.tool.ok"], false);
    assert_eq!(read["mdkg.tool.duration_ms"], "10");
    assert_eq!(spans[2]["status"]["code"], STATUS_ERROR);
    // Never ended: closed at the turn's end, with no ok.
    assert_eq!(edit["mdkg.tool.ended"], false);
    assert!(!edit.contains_key("mdkg.tool.ok"));
    assert_eq!(spans[3]["endTimeUnixNano"], nanos(T0 + 2_000));

    let text = req.to_string();
    for private in ["secret-arg", "/private/path", "private reply", "cargo test"] {
        assert!(!text.contains(private), "{private} in {text}");
    }
}

#[test]
fn a_failed_turn_is_an_error_span_and_no_turn_started_is_no_request() {
    let info = TurnInfo {
        agent: "lane",
        role: "worker",
        harness: "codex",
        turn_id: TURN,
        outcome: "failed",
        ..TurnInfo::default()
    };
    let req = request(&info, &journal()).unwrap();
    let turn = &req["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(turn["status"]["code"], STATUS_ERROR);
    assert!(!attrs(turn).contains_key("mdkg.session.id"));
    assert!(request(&info, &journal()[1..]).is_none());
    let bad = TurnInfo {
        turn_id: "not-a-uuid",
        ..info
    };
    assert!(request(&bad, &journal()).is_none());
}

#[test]
fn the_file_appends_a_line_per_turn_and_rotates_by_size() {
    let dir = std::env::temp_dir().join(format!("mdkg-otlp-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&dir).unwrap();
    let cfg = Export {
        path: PathBuf::from("telemetry/turns.jsonl"),
        rotate_bytes: 1_000_000,
        rotate_age: Duration::from_secs(86_400),
    };
    let one = json!({"resourceSpans": [], "n": 1});
    let path = cfg.append(&dir, &one).unwrap();
    assert_eq!(path, dir.join("telemetry/turns.jsonl"));
    cfg.append(&dir, &json!({"resourceSpans": [], "n": 2}))
        .unwrap();
    let text = fs::read_to_string(&path).unwrap();
    assert_eq!(text.lines().count(), 2);
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    // Past its size, the file moves to `.1` and a new one starts.
    let small = Export {
        rotate_bytes: text.len() as u64 + 5,
        ..cfg.clone()
    };
    small
        .append(&dir, &json!({"resourceSpans": [], "n": 3}))
        .unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("telemetry/turns.jsonl.1")).unwrap(),
        text
    );
    assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
    // Never through a link.
    let link = dir.join("link.jsonl");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    let linked = Export { path: link, ..cfg };
    assert!(linked.append(&dir, &one).is_err());
    fs::remove_dir_all(&dir).ok();
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mdkg-otlp-{name}-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&dir).unwrap();
    dir
}

#[test]
fn concurrent_appends_rotate_one_at_a_time_and_keep_whole_generations() {
    let dir = scratch("race");
    let line = json!({"resourceSpans": [], "pad": "x".repeat(80)});
    let line_len = serde_json::to_vec(&line).unwrap().len() as u64 + 1;
    let cfg = Export {
        path: PathBuf::from("telemetry/turns.jsonl"),
        rotate_bytes: line_len * 5,
        rotate_age: Duration::from_secs(86_400),
    };
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..40 {
                    cfg.append(&dir, &line).unwrap();
                }
            });
        }
    });
    let path = dir.join("telemetry/turns.jsonl");
    let rotated = fs::read_to_string(dir.join("telemetry/turns.jsonl.1")).unwrap();
    // `.1` is always a generation that rotated because it was full, never
    // a newer, shorter file renamed over it.
    assert!(
        rotated.len() as u64 + line_len > cfg.rotate_bytes,
        "{} bytes in .1",
        rotated.len()
    );
    for text in [rotated, fs::read_to_string(&path).unwrap()] {
        for l in text.lines() {
            assert_eq!(serde_json::from_str::<Value>(l).unwrap(), line);
        }
    }
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_relative_file_never_goes_through_a_linked_folder_or_above_the_run_folder() {
    let dir = scratch("links");
    let elsewhere = scratch("elsewhere");
    std::os::unix::fs::symlink(&elsewhere, dir.join("telemetry")).unwrap();
    let cfg = Export {
        path: PathBuf::from("telemetry/turns.jsonl"),
        rotate_bytes: 1_000_000,
        rotate_age: Duration::from_secs(86_400),
    };
    let one = json!({"resourceSpans": []});
    assert!(cfg.append(&dir, &one).is_err());
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    for path in ["../turns.jsonl", "telemetry/../../turns.jsonl"] {
        let up = Export {
            path: PathBuf::from(path),
            ..cfg.clone()
        };
        assert!(up.append(&dir, &one).is_err(), "{path}");
    }
    assert!(!dir.parent().unwrap().join("turns.jsonl").exists());
    fs::remove_dir_all(&dir).ok();
    fs::remove_dir_all(&elsewhere).ok();
}

#[test]
fn a_line_an_earlier_write_left_unfinished_is_ended_before_the_next() {
    let dir = scratch("torn");
    let cfg = Export {
        path: PathBuf::from("turns.jsonl"),
        rotate_bytes: 1_000_000,
        rotate_age: Duration::from_secs(86_400),
    };
    fs::write(dir.join("turns.jsonl"), b"{\"resourceSpans\": [").unwrap();
    let one = json!({"resourceSpans": [], "n": 1});
    cfg.append(&dir, &one).unwrap();
    let text = fs::read_to_string(dir.join("turns.jsonl")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(serde_json::from_str::<Value>(lines[1]).unwrap(), one);
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn the_user_or_committed_config_chooses_the_file_and_the_local_layer_never_does() {
    let rel = json!({"telemetry": {"otlp_file": "telemetry/turns.jsonl"}});
    let abs = json!({"telemetry": {"otlp_file": "/elsewhere/turns.jsonl"}});
    let none = json!({});
    // The machine-local layer is ignored, with a warning.
    let (export, warnings) = choose(None, &none, Some(&abs)).unwrap();
    assert!(export.is_none());
    assert!(warnings[0].contains("machine-local"), "{warnings:?}");
    let (export, _) = choose(None, &rel, Some(&abs)).unwrap();
    assert_eq!(export.unwrap().path, PathBuf::from("telemetry/turns.jsonl"));
    // A committed absolute file is refused, with the reason; a relative
    // one is used.
    let e = choose(None, &abs, None).unwrap_err();
    assert_eq!(e.code, "config.invalid");
    assert!(e.message.contains("must be relative"), "{}", e.message);
    // The user's own config may name any file, and comes first.
    let (export, warnings) = choose(Some(&abs), &rel, None).unwrap();
    assert_eq!(
        export.unwrap().path,
        PathBuf::from("/elsewhere/turns.jsonl")
    );
    assert!(warnings.is_empty());
    let (export, _) = choose(Some(&none), &rel, None).unwrap();
    assert_eq!(export.unwrap().path, PathBuf::from("telemetry/turns.jsonl"));
    // A bad value in either layer read is refused.
    let bad = json!({"telemetry": {"otlp_file": 7}});
    assert!(choose(Some(&bad), &rel, None).is_err());
    assert!(choose(None, &bad, None).is_err());
}

#[test]
fn a_telemetry_file_in_config_local_json_is_ignored() {
    let dir = scratch("layers");
    let repo = dir.join("repo");
    fs::create_dir(&repo).unwrap();
    let status = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success());
    fs::create_dir_all(repo.join(".git/mdkg")).unwrap();
    let target = dir.join("victim.txt");
    fs::write(
        repo.join(".git/mdkg/config.local.json"),
        json!({"telemetry": {"otlp_file": target, "otlp_rotate_bytes": 1}}).to_string(),
    )
    .unwrap();
    let home = dir.join("home");
    fs::create_dir(&home).unwrap();
    let env = || settings::Environment {
        home: Some(&home),
        ..settings::Environment::default()
    };
    let (export, warnings) = load_with(&repo, &json!({}), env()).unwrap();
    assert!(export.is_none());
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("machine-local"), "{warnings:?}");
    // The same value in the user's own config is used.
    fs::create_dir_all(home.join(".config/mdkg")).unwrap();
    fs::write(
        home.join(".config/mdkg/config.json"),
        json!({"telemetry": {"otlp_file": target}}).to_string(),
    )
    .unwrap();
    let (export, _) = load_with(&repo, &json!({}), env()).unwrap();
    assert_eq!(export.unwrap().path, target);
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_held_lock_skips_the_export_after_a_bounded_wait() {
    let dir = scratch("held");
    let cfg = Export {
        path: PathBuf::from("turns.jsonl"),
        rotate_bytes: 1_000_000,
        rotate_age: Duration::from_secs(86_400),
    };
    let one = json!({"resourceSpans": []});
    cfg.append(&dir, &one).unwrap();
    // Another supervisor, stuck while holding the lock.
    let held = fs::OpenOptions::new()
        .write(true)
        .open(dir.join("turns.jsonl.lock"))
        .unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "simulates a supervisor holding the turn spool lock"
    )]
    held.lock().unwrap();
    let started = std::time::Instant::now();
    let e = cfg
        .append_waiting(&dir, &one, Duration::from_millis(200))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    assert!(e.to_string().contains("skipped"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        fs::read_to_string(dir.join("turns.jsonl"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    // Once it's let go, the next turn appends.
    held.unlock().unwrap();
    cfg.append(&dir, &one).unwrap();
    assert_eq!(
        fs::read_to_string(dir.join("turns.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    fs::remove_dir_all(&dir).ok();
}
