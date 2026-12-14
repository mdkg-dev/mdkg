use super::*;

#[test]
fn abandonment_checks_the_header_actor_and_the_callers_transport() {
    let root = crate::dispatch::tests::graph("serve-abandon");
    let binary = Arc::new(Binary::fixed(Path::new("/nonexistent/mdkg")));
    let ops = Ops::new(crate::registry::ops(), &root, GRAPH, binary);
    let post = |path, body: Value| {
        let (status, v) = served(&ops, SOCKET, path, "svc", &body);
        assert!((200..300).contains(&status), "{v}");
        v["data"].clone()
    };
    post("/v1/sessions:boot", json!({"boot_id":"boot"}));
    for (key, actor) in [("socket", "svc"), ("operator", "human:op")] {
        let opened = post(
            "/v1/sessions",
            json!({"key":key,"type":"worker","incarnation":1}),
        );
        let id = opened["session"]["session"].as_str().unwrap();
        let path = format!("/v1/sessions/{id}:transition");
        let body = json!({
            "to":"done","reason":"abandoned","incarnation":1,
            "expected_from":"planned","expected_turn":0,
            "cause":"launcher_lost","attestation":"Launcher gone"
        });
        for (via, denied, expected) in [
            (SOCKET, "lane", 400),
            (Peer::Loopback, "svc", 400),
            (Peer::Loopback, "human:op", 403),
        ] {
            let (status, v) = served(&ops, via, &path, denied, &body);
            assert_eq!(status, expected, "{v}");
            assert_eq!(v["diagnostics"][0]["code"], "api.actor_not_allowed", "{v}");
        }
        let (status, v) = served(&ops, SOCKET, &path, actor, &body);
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["data"]["receipt"]["actor"], actor);
    }
    std::fs::remove_dir_all(root).unwrap();
}
