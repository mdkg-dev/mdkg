use super::*;

#[test]
fn abandonment_over_the_socket_requires_the_coordinator_or_a_person_outside_turns() {
    let f = Fixture::new();
    let (exit, boot) = cli_as(&f, "svc", &["session", "boot", "--boot-id", "a"]);
    assert_eq!(exit, 0, "{boot}");
    let server = f.serve(&[]);
    assert_eq!(server.envelope["ok"], true, "{}", server.envelope);
    let socket = server.socket();
    for (key, actor) in [("one", "svc"), ("two", "human:op")] {
        let (status, opened) = ask(
            &socket,
            "POST",
            "/v1/sessions",
            Some("svc"),
            Some(&json!({"key":key,"type":"worker","incarnation":1})),
        );
        assert_eq!(status, 201, "{opened}");
        let id = opened["data"]["session"]["session"].as_str().unwrap();
        let path = format!("/v1/sessions/{id}:transition");
        let body = json!({
            "to":"done","reason":"abandoned","incarnation":1,
            "expected_from":"planned","expected_turn":0,
            "cause":"launcher_lost","attestation":"Launcher gone"
        });
        let abandon = |by| ask(&socket, "POST", &path, Some(by), Some(&body));
        let (status, refused) = abandon("lane");
        assert_eq!(
            (status, code(&refused)),
            (400, "api.actor_not_allowed"),
            "{refused}"
        );
        let turn = live_turn(&f, "lane", std::process::id());
        let (status, refused) = abandon(actor);
        assert_eq!(
            (status, code(&refused)),
            (403, "api.actor_not_allowed"),
            "{refused}"
        );
        drop(turn);
        let (status, moved) = abandon(actor);
        assert_eq!(status, 200, "{moved}");
        assert_eq!(moved["data"]["receipt"]["actor"], actor);
    }
    server.signal("-TERM");
    assert_eq!(server.wait(Duration::from_secs(30)), Some(0));
}
