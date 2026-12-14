use super::*;

fn planned(root: &Path, key: &str) -> Value {
    let opened = cli_json(
        root,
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
    );
    assert_eq!(opened["ok"], true, "{opened}");
    json!({
        "session":opened["data"]["session"]["session"],
        "to":"done","reason":"abandoned","incarnation":"1",
        "expected_from":"planned","expected_turn":"0",
        "cause":"superseded","attestation":"Replacement confirmed"
    })
}

fn refused(server: &mut Server, body: &Value) {
    let reply = envelope(&server.call("session_transition", body.clone()));
    assert_eq!(
        reply["diagnostics"][0]["code"], "api.actor_not_allowed",
        "{reply}"
    );
}

#[test]
fn coordinator_must_be_named_and_act_as_itself() {
    let repo = repo();
    define_agents(
        &repo.0,
        json!({"svc":{"cwd":repo.0.as_path(),"harness":"claude"}}),
    );
    cli(&repo.0, "svc", &["session", "boot", "--boot-id", "boot"]);
    let body = planned(&repo.0, "coordinator");
    let mut mapped = server_in(&repo.0, &[], None);
    assert!(instructions(&mut mapped).contains("You act as `svc`"));
    refused(&mut mapped, &body);
    refused(
        &mut server_in(&repo.0, &["--as", "svc"], Some("svc")),
        &body,
    );
    refused(&mut server_in(&repo.0, &[], Some("lane")), &body);
    let mut coordinator = server_in(&repo.0, &[], Some("svc"));
    let moved = envelope(&coordinator.call("session_transition", body));
    assert_eq!(moved["data"]["receipt"]["actor"], "svc", "{moved}");
}

#[test]
fn a_person_can_only_abandon_outside_a_turn_and_cannot_send_mail() {
    let repo = repo();
    cli(&repo.0, "svc", &["session", "boot", "--boot-id", "boot"]);
    for (key, args, env) in [
        ("flag", &["--as", "human:peer"][..], None),
        ("env", &[][..], Some("human:peer")),
    ] {
        let body = planned(&repo.0, key);
        let mut inside = Server::spawn(
            mdkg_command()
                .current_dir(&repo.0)
                .args(args)
                .env("MDKG_ACTOR", env.unwrap_or("lane"))
                .env("MDKG_RUN_TURN", "active"),
        );
        refused(&mut inside, &body);
        let mut person = server_in(&repo.0, args, env);
        let listed = person.request("tools/list", json!({}));
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "session_transition");
        let mail = person.request("tools/call", json!({"name":"channel_post","arguments":{}}));
        assert_eq!(mail["error"]["code"], -32602, "{mail}");
        refused(
            &mut person,
            &json!({
                "session":body["session"],"to":"done","reason":"report","incarnation":"1"
            }),
        );
        let moved = envelope(&person.call("session_transition", body));
        assert_eq!(moved["data"]["receipt"]["actor"], "human:peer", "{moved}");
    }
}
