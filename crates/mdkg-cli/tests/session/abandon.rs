use super::{Command, Fixture, Value, code, fs, isolated};
use serde_json::json;

fn abandon_args(id: &str) -> [&str; 17] {
    [
        "session",
        "transition",
        id,
        "--to",
        "done",
        "--reason",
        "abandoned",
        "--expected-from",
        "planned",
        "--expected-turn",
        "0",
        "--incarnation",
        "1",
        "--cause",
        "superseded",
        "--attestation",
        "Replacement confirmed",
    ]
}

#[test]
fn operator_abandonment_returns_the_receipt_and_prints_the_cause() {
    let f = Fixture::new();
    f.boot("boot");
    let id = f.open(1, "worker", None);
    let args = abandon_args(&id);
    let (denied, _) = f.run(&args);
    assert_eq!(denied["diagnostics"][0]["code"], "api.actor_not_allowed");
    let (body, exit) = f.run_as("human:op", None, &args);
    assert_eq!(exit, 0, "{body}");
    assert_eq!(body["data"]["receipt"]["actor"], "human:op");
    for cmd in [vec!["session", "show", &id], vec!["session", "list"]] {
        let (text, code) = f.text(&cmd);
        assert_eq!(code, 0);
        assert!(text.contains("cause superseded"), "{text}");
    }
}

#[test]
fn coordinator_name_without_a_session_does_not_allow_abandonment_inside_a_turn() {
    let f = Fixture::new();
    f.boot("boot");
    let id = f.open(1, "worker", None);
    let abandon = |marked: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mdkg"));
        isolated(&mut cmd)
            .current_dir(&f.0)
            .env("MDKG_ACTOR", "svc")
            .env_remove("MDKG_SESSION");
        if marked {
            cmd.env("MDKG_RUN_TURN", "active");
        }
        let out = cmd
            .args(abandon_args(&id))
            .arg("--json")
            .output()
            .expect("mdkg runs");
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    let denied = abandon(true);
    assert_eq!(code(&denied), "api.actor_not_allowed", "{denied}");

    // Without a mark, the live launcher is the parent of the CLI process.
    let pid = std::process::id();
    let started = mdkg_session::host::started(pid).unwrap().unwrap();
    let dir = mdkg_session::hooks::dir(&f.0.join(".git")).join("turns");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lane.json");
    let turn = json!({
        "actor":"lane", "harness":"claude", "cwd":f.0.as_path(),
        "launcher_process":{"pid":pid,"started":started}
    });
    fs::write(&path, turn.to_string()).unwrap();
    let lock = fs::File::open(path).unwrap();
    #[expect(clippy::disallowed_methods, reason = "simulates a live turn")]
    lock.lock().unwrap();
    let denied = abandon(false);
    assert_eq!(code(&denied), "api.actor_not_allowed", "{denied}");
    drop(lock);
    let moved = abandon(false);
    assert_eq!(moved["data"]["receipt"]["actor"], "svc", "{moved}");
    assert_eq!(moved["data"]["replayed"], false);
}
