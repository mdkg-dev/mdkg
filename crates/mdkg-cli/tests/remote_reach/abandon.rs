use super::*;

fn planned(f: &Fixture, key: &str) -> String {
    f.ok(
        &f.hub(),
        "svc",
        &[
            "session",
            "open",
            "--key",
            key,
            "--type",
            "worker",
            "--incarnation",
            "1",
        ],
    )["session"]["session"]
        .as_str()
        .expect("opened session id")
        .to_owned()
}

fn request(id: &str) -> Value {
    json!({
        "session":id, "to":"done", "reason":"abandoned", "incarnation":"1",
        "expected_from":"planned", "expected_turn":"0",
        "cause":"launcher_lost", "attestation":"Launcher gone"
    })
}

#[test]
fn routed_cli_and_mcp_cannot_establish_the_coordinators_ancestry() {
    let (f, graph) = Fixture::new();
    let near = f.clone("svc"); // Even a matching folder default is unnamed.
    f.route(&near, &graph, &[MDKG]);
    f.ok(&f.hub(), "svc", &["session", "boot", "--boot-id", "a"]);
    let id = planned(&f, "cli");
    let args = [
        "session",
        "transition",
        &id,
        "--to",
        "done",
        "--reason",
        "abandoned",
        "--incarnation",
        "1",
        "--expected-from",
        "planned",
        "--expected-turn",
        "0",
        "--cause",
        "launcher_lost",
        "--attestation",
        "Launcher gone",
        "--json",
    ];
    let run = |actor: Option<&str>, flags: &[&str]| {
        let mut cmd = Command::new(MDKG);
        isolated(&mut cmd)
            .current_dir(&near)
            .env_remove("MDKG_ACTOR");
        if let Some(name) = actor {
            cmd.env("MDKG_ACTOR", name);
        }
        let out = cmd
            .args(flags)
            .args(args)
            .output()
            .expect("routed transition");
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or_else(|_| panic!("{out:?}"))
    };
    for denied in [
        run(None, &[]),
        run(Some("lane"), &[]),
        run(Some("svc"), &["--as", "svc"]),
        run(Some("svc"), &[]),
    ] {
        assert_eq!(code(&denied), "api.actor_not_allowed", "{denied}");
    }
    assert_eq!(code(&run(Some("human:op"), &[])), "remote.unsupported");

    let body = request(&planned(&f, "mcp"));
    let mut overridden = Mcp::start(&f, &near, "svc");
    let denied = overridden.tool("session_transition", body.clone());
    assert_eq!(code(&denied), "api.actor_not_allowed", "{denied}");
    let mut person = Mcp::start(&f, &near, "human:op");
    let denied = person.tool("session_transition", body.clone());
    assert_eq!(code(&denied), "remote.unsupported", "{denied}");
    let mut cmd = Command::new(MDKG);
    isolated(&mut cmd)
        .current_dir(&near)
        .env("MDKG_ACTOR", "svc")
        .arg("mcp");
    let mut coordinator = Mcp::spawn(cmd);
    let denied = coordinator.tool("session_transition", body);
    assert_eq!(code(&denied), "api.actor_not_allowed", "{denied}");
    assert!(!store(&near).exists());
}

#[test]
fn stdio_refuses_abandonment_even_with_explicit_origin_but_allows_report() {
    let (f, graph) = Fixture::new();
    f.ok(&f.hub(), "svc", &["session", "boot", "--boot-id", "a"]);
    let id = planned(&f, "stdio");
    let hub = f.hub();
    let (mut child, mut ask) = far_side(&hub);
    let mut line = json!({"v":1,"id":"r","graph":graph,"op":"session.transition",
                          "actor":"svc","body":request(&id)});
    let denied = ask(line.clone());
    assert_eq!(
        code(&denied["envelope"]),
        "api.actor_not_allowed",
        "{denied}"
    );
    let mut legacy = line.clone();
    line["actor_origin"] = json!({"named":true,"overridden":false});
    let mut person = line.clone();
    person["actor"] = json!("human:op");
    let denied = ask(person);
    assert_eq!(code(&denied["envelope"]), "remote.unsupported", "{denied}");
    let denied = ask(line);
    assert_eq!(
        code(&denied["envelope"]),
        "api.actor_not_allowed",
        "{denied}"
    );
    legacy["body"] =
        json!({"session":planned(&f,"report"),"incarnation":1,"to":"done","reason":"report"});
    let report = ask(legacy);
    assert_eq!(report["exit"], 0, "{report}");
    drop(ask);
    assert!(child.wait().expect("stdio exit").success());
}
