use super::*;

/// Whether harness `h` prints a structured protocol, the input its adapter
/// gives [`error_texts`] in a turn: Claude's stream-json and OpenCode's
/// JSON events are; Codex prints text.
fn structured(h: Harness) -> bool {
    match h {
        Harness::Claude | Harness::OpenCode => true,
        Harness::Codex => false,
    }
}

fn lines(of: &[&str]) -> Vec<String> {
    of.iter().map(|l| l.to_string()).collect()
}

/// The class of harness `h`'s failure that printed `line` as its own
/// error (a JSON line as its stdout's last event, else as its final error
/// line), with nothing else seen.
fn of(h: Harness, line: &str) -> Cause {
    let lines = if line.starts_with('{') {
        error_texts(h, structured(h), line, Some(line), true)
    } else {
        error_texts(h, structured(h), "", Some(line), true)
    };
    classify(
        h,
        &Seen {
            code: crate::error::CODE_AGENT_FAILED,
            lines: &lines,
            ..Seen::default()
        },
    )
}

/// Failures as each harness prints them: Claude's stream-json result,
/// Codex's final stderr line, OpenCode's JSON error event.
#[test]
fn recorded_failures_classify_per_harness() {
    let claude = [
        (
            r#"{"type":"result","subtype":"success","is_error":true,"result":"API Error: 529 {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"}"#,
            Cause::Provider5xx,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"API Error: 500 {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"Internal server error\"}}"}"#,
            Cause::Provider5xx,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"API Error: Connection error."}"#,
            Cause::Network,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"API Error: Request timed out."}"#,
            Cause::Timeout,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"Invalid API key · Please run /login"}"#,
            Cause::Auth,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"API Error: 401 {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"OAuth token has expired.\"}}"}"#,
            Cause::Auth,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"Prompt is too long"}"#,
            Cause::Context,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"API Error: 400 {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"messages.3: `tool_use` ids were found without `tool_result` blocks immediately after\"}}"}"#,
            Cause::Tool,
        ),
        (
            r#"{"type":"result","is_error":true,"result":"Claude AI usage limit reached|1794510000"}"#,
            Cause::Cap,
        ),
        (
            "FATAL ERROR: Reached heap limit Allocation failed - JavaScript heap out of memory",
            Cause::Oom,
        ),
    ];
    let codex = [
        (
            "ERROR: stream disconnected before completion: error sending request for url (https://api.example.test/v1/responses)",
            Cause::Network,
        ),
        (
            "ERROR: unexpected status 502 Bad Gateway: upstream connect error",
            Cause::Provider5xx,
        ),
        (
            "ERROR: unexpected status 401 Unauthorized: Your access token could not be refreshed",
            Cause::Auth,
        ),
        (
            "ERROR: Your input exceeds the context window of this model. Please adjust your input and try again.",
            Cause::Context,
        ),
        (
            "ERROR: You've hit your usage limit. Try again in 3 hours.",
            Cause::Cap,
        ),
        ("ERROR: Request timed out.", Cause::Timeout),
        ("ERROR: unsupported tool call: apply_patch_v9", Cause::Tool),
        ("thread 'main' panicked at src/main.rs:1:1", Cause::Unknown),
    ];
    let opencode = [
        (
            r#"{"type":"error","error":{"name":"APIError","data":{"message":"Internal Server Error","statusCode":500,"isRetryable":true}}}"#,
            Cause::Provider5xx,
        ),
        (
            r#"{"type":"error","error":{"name":"ProviderAuthError","data":{"providerID":"anthropic","message":"not logged in"}}}"#,
            Cause::Auth,
        ),
        (
            r#"{"type":"error","error":{"name":"UnknownError","data":{"message":"TypeError: fetch failed"}}}"#,
            Cause::Network,
        ),
        (
            r#"{"type":"error","error":{"name":"APIError","data":{"message":"prompt is too long: 210000 tokens > 200000 maximum context","statusCode":400}}}"#,
            Cause::Context,
        ),
        (
            r#"{"type":"error","error":{"name":"AI_InvalidToolArgumentsError","data":{"message":"Invalid arguments for tool bash"}}}"#,
            Cause::Tool,
        ),
        (
            r#"{"type":"error","error":{"name":"APIError","data":{"message":"Too Many Requests","statusCode":429}}}"#,
            Cause::Provider5xx,
        ),
    ];
    for (h, cases) in [
        (Harness::Claude, &claude[..]),
        (Harness::Codex, &codex[..]),
        (Harness::OpenCode, &opencode[..]),
    ] {
        for (line, want) in cases {
            assert_eq!(of(h, line), *want, "{h:?}: {line}");
        }
    }
}

/// What the launcher saw itself comes before any text.
#[test]
fn the_launchers_own_view_comes_first() {
    let busy = lines(&["ERROR: unexpected status 503 Service Unavailable"]);
    let seen = |f: &dyn Fn(&mut Seen<'_>)| {
        let mut s = Seen {
            code: crate::error::CODE_AGENT_FAILED,
            lines: &busy,
            ..Seen::default()
        };
        f(&mut s);
        classify(Harness::Codex, &s)
    };
    assert_eq!(seen(&|_| {}), Cause::Provider5xx);
    assert_eq!(seen(&|s| s.stopping = true), Cause::Stopped);
    assert_eq!(
        seen(&|s| s.signal = Some(rustix::process::Signal::TERM.as_raw())),
        Cause::Stopped
    );
    assert_eq!(seen(&|s| s.timed_out = true), Cause::Timeout);
    assert_eq!(
        seen(&|s| s.code = crate::error::CODE_LOGIN_REQUIRED),
        Cause::Auth
    );
    assert_eq!(
        seen(&|s| s.code = crate::error::CODE_LIMIT_REACHED),
        Cause::Cap
    );
    assert_eq!(seen(&|s| s.limited = true), Cause::Cap);

    // No words: the checks' flags, then an unexplained SIGKILL.
    let none: Vec<String> = Vec::new();
    let bare = |f: &dyn Fn(&mut Seen<'_>)| {
        let mut s = Seen {
            code: crate::error::CODE_AGENT_FAILED,
            lines: &none,
            ..Seen::default()
        };
        f(&mut s);
        classify(Harness::Claude, &s)
    };
    assert_eq!(bare(&|_| {}), Cause::Unknown);
    assert_eq!(bare(&|s| s.busy = true), Cause::Provider5xx);
    assert_eq!(
        bare(&|s| s.signal = Some(rustix::process::Signal::KILL.as_raw())),
        Cause::Oom
    );
}

/// A turn's class from harness `h`'s whole stdout and final error line.
fn of_stream(h: Harness, stdout: &str, signal: Option<i32>) -> Cause {
    let final_line = stdout.lines().rev().find(|l| !l.trim().is_empty());
    let lines = error_texts(h, structured(h), stdout, final_line, signal.is_none());
    classify(
        h,
        &Seen {
            code: crate::error::CODE_AGENT_FAILED,
            signal,
            lines: &lines,
            ..Seen::default()
        },
    )
}

/// Only the harness's error event counts: a Claude killed after an
/// assistant event that used a tool is an unexplained SIGKILL, not a tool
/// error, and a stream with no error result has no words at all.
#[test]
fn a_transcript_event_is_never_read_as_the_error() {
    let kill = Some(rustix::process::Signal::KILL.as_raw());
    let killed = concat!(
        r#"{"type":"system","subtype":"init","session_id":"s"}"#,
        "\n",
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 600 # API Error: 529 timed out"}}]}}"#,
        "\n",
    );
    assert_eq!(of_stream(Harness::Claude, killed, kill), Cause::Oom);
    assert!(error_texts(Harness::Claude, true, killed, killed.lines().last(), false).is_empty());
    // A result that isn't an error says nothing, whatever its text.
    let fine = r#"{"type":"result","is_error":false,"result":"fixed the network error"}"#;
    assert!(error_texts(Harness::Claude, true, fine, Some(fine), true).is_empty());
}

/// OpenCode may print more events after its error: the error still counts.
#[test]
fn opencodes_error_counts_wherever_it_falls() {
    let stream = concat!(
        r#"{"type":"step_start","part":{"type":"step-start"}}"#,
        "\n",
        r#"{"type":"error","error":{"name":"APIError","data":{"message":"Service Unavailable","statusCode":503,"isRetryable":true}}}"#,
        "\n",
        r#"{"type":"text","part":{"type":"text","text":"Context window exceeded? No: tool_use was fine"}}"#,
        "\n",
        r#"{"type":"step_finish","part":{"type":"step-finish","reason":"error"}}"#,
        "\n",
    );
    assert_eq!(
        of_stream(Harness::OpenCode, stream, None),
        Cause::Provider5xx
    );
    assert_eq!(
        error_texts(Harness::OpenCode, true, stream, None, true),
        ["APIError", "Service Unavailable", "status 503"]
    );
}

/// A field's name is never read: Claude's results carry `api_error_status`
/// and `api_error_origin` whatever went wrong, so a connection error or a
/// timeout with them is still that, not a provider error.
#[test]
fn field_names_are_never_read_as_error_words() {
    for (result, want) in [
        ("API Error: Connection error.", Cause::Network),
        ("API Error: Request timed out.", Cause::Timeout),
    ] {
        let line = serde_json::json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "api_error_status": null,
            "api_error_origin": "client",
            "result": result,
        })
        .to_string();
        assert_eq!(of(Harness::Claude, &line), want, "{result}");
    }
    // A status number under a status field reads as one.
    let line = r#"{"type":"result","is_error":true,"api_error_status":503,"result":"API Error"}"#;
    assert_eq!(of(Harness::Claude, line), Cause::Provider5xx);
}

/// Codex's stderr is its transcript too: a Codex killed mid-turn has no
/// error line, whatever its transcript last printed (a test name that
/// says "timed out", a 401 in command output), so its SIGKILL reads
/// `oom`. Its final line is its error only when it exited on its own.
#[test]
fn a_killed_codex_s_last_transcript_line_is_not_its_error() {
    let kill = Some(rustix::process::Signal::KILL.as_raw());
    for last in [
        "test a_turn_stopped_at_its_timeout_after_a_rate_limit_event_is_a_timeout ... ok",
        "curl: (22) The requested URL returned error: 401 Unauthorized",
    ] {
        assert!(error_texts(Harness::Codex, false, "", Some(last), false).is_empty());
        let lines = error_texts(Harness::Codex, false, "", Some(last), false);
        let killed = classify(
            Harness::Codex,
            &Seen {
                code: crate::error::CODE_AGENT_FAILED,
                signal: kill,
                lines: &lines,
                ..Seen::default()
            },
        );
        assert_eq!(killed, Cause::Oom, "{last}");
    }
    // Exited on its own, its final line is its error.
    assert_eq!(
        error_texts(
            Harness::Codex,
            false,
            "",
            Some("ERROR: Request timed out."),
            true
        ),
        ["ERROR: Request timed out."]
    );
}

#[test]
fn a_status_is_read_only_where_a_harness_prints_one() {
    assert!(status_in("api error: 529 {", 500..=599));
    assert!(status_in("\"statuscode\":503,", 500..=599));
    assert!(!status_in("api error: 5290", 500..=599));
    assert!(!status_in("took 512 ms", 500..=599));
    assert!(!status_in("status 200", 500..=599));
}

/// Each class's documented word, the value receipts (`result.cause`) and
/// `turn_ended` events (`cause`) record: serde and `as_str` each give it.
#[test]
fn causes_serialize_as_their_words_and_only_three_are_transient() {
    let documented = [
        (Cause::Cap, "cap"),
        (Cause::Context, "context"),
        (Cause::Oom, "oom"),
        (Cause::Network, "network"),
        (Cause::Provider5xx, "provider_5xx"),
        (Cause::Timeout, "timeout"),
        (Cause::Tool, "tool"),
        (Cause::Auth, "auth"),
        (Cause::Stopped, "stopped"),
        (Cause::Unknown, "unknown"),
    ];
    for (c, word) in documented {
        assert_eq!(serde_json::to_value(c).unwrap(), serde_json::json!(word));
        assert_eq!(
            serde_json::from_value::<Cause>(serde_json::json!(word)).unwrap(),
            c
        );
        assert_eq!(c.as_str(), word);
    }
    let transient: Vec<_> = documented
        .iter()
        .map(|(c, _)| c)
        .filter(|c| c.transient())
        .collect();
    assert_eq!(
        transient,
        [&Cause::Network, &Cause::Provider5xx, &Cause::Timeout]
    );
}
