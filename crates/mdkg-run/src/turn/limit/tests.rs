//! Fixtures are real harness output, with session ids, message ids and
//! workspace ids replaced: the turns the weekly limit refused on
//! 2026-11-09 (Claude, at 22:37 MST, "resets 11pm"), an earlier Claude turn
//! with both windows reported, and OpenCode's quota error for its 5-hour
//! window. Codex printed no limit error on this machine; its line is the
//! form its CLI prints.

use super::*;

/// The rejected `rate_limit_event` of a turn the weekly limit refused.
pub(crate) const CLAUDE_WEEKLY_REJECTED: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1794290400,"rateLimitType":"seven_day","overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,"unifiedWindows":{"five_hour":{"utilization":0.13,"resetsAt":1794291600,"status":"allowed"},"seven_day":{"utilization":1,"resetsAt":1794290400,"status":"rejected","surpassedThreshold":1}}},"uuid":"00000000-0000-4000-8000-000000000001","session_id":"00000000-0000-4000-8000-000000000002"}"#;

/// That turn's result: an error with the limit wording.
pub(crate) const CLAUDE_WEEKLY_RESULT: &str = r#"{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"api_error_origin":"first_party","api_error":"usage_limit_reached","duration_ms":329,"duration_api_ms":0,"num_turns":1,"result":"You've hit your weekly limit · resets 11pm (America/Denver)","stop_reason":"stop_sequence","session_id":"00000000-0000-4000-8000-000000000002","total_cost_usd":0,"usage":{"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0},"terminal_reason":"api_error","uuid":"00000000-0000-4000-8000-000000000003"}"#;

/// An allowed turn's event, both windows reported.
pub(crate) const CLAUDE_ALLOWED_WARNING: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed_warning","resetsAt":1794895200,"rateLimitType":"seven_day","utilization":0.29,"overageStatus":"rejected","overageDisabledReason":"org_level_disabled","isUsingOverage":false,"unifiedWindows":{"five_hour":{"utilization":0.01,"resetsAt":1794381000,"status":"allowed"},"seven_day":{"utilization":0.29,"resetsAt":1794895200,"status":"allowed"}}},"uuid":"00000000-0000-4000-8000-000000000004","session_id":"00000000-0000-4000-8000-000000000005"}"#;

/// OpenCode's quota error for its 5-hour window.
pub(crate) const OPENCODE_QUOTA: &str = r#"{"type":"error","timestamp":1793414696624,"sessionID":"ses_0","error":{"type":"provider.quota","message":"Go usage limit exceeded","status":429,"response":{"body":"{\"type\":\"error\",\"error\":{\"type\":\"GoUsageLimitError\",\"message\":\"Go usage limit exceeded\"},\"metadata\":{\"workspace\":\"org_0\",\"limitName\":\"5 hour\"}}"}}}"#;

/// Codex's limit error, as its CLI prints it.
pub(crate) const CODEX_LIMIT: &str = "ERROR: You've hit your usage limit. Try again later.";

fn lines(ls: &[&str]) -> Vec<String> {
    ls.iter().map(|l| l.to_string()).collect()
}

#[test]
fn window_names_are_normalized_and_others_kept() {
    assert_eq!(window_name("seven_day"), "weekly");
    assert_eq!(window_name("five_hour"), "five_hour");
    assert_eq!(window_name("5 hour"), "five_hour");
    assert_eq!(window_name("5-hour"), "five_hour");
    assert_eq!(window_name("seven_day_opus"), "seven_day_opus");
}

#[test]
fn the_2026_11_09_weekly_refusal_reads_weekly_full_and_resetting_at_23_00() {
    let r = refusal(
        Harness::Claude,
        &lines(&[CLAUDE_WEEKLY_REJECTED, CLAUDE_WEEKLY_RESULT]),
        None,
    );
    assert_eq!(r.window.as_deref(), Some("weekly"));
    assert_eq!(r.used_pct, Some(100.0));
    // 23:00 MST on 2026-11-09.
    assert_eq!(r.reset_at.as_deref(), Some("2026-11-10T06:00:00.000Z"));
    assert_eq!(r.status.as_deref(), Some("rejected"));
    assert_eq!(r.reason, None);
    let five = r.windows.iter().find(|w| w.window == "five_hour").unwrap();
    assert_eq!(five.used_pct, Some(13.0));
    assert_eq!(five.status.as_deref(), Some("allowed"));
}

#[test]
fn a_claude_refusal_with_only_its_wording_names_the_window_and_why_the_rest_is_null() {
    let r = refusal(Harness::Claude, &lines(&[CLAUDE_WEEKLY_RESULT]), None);
    assert_eq!(r.window.as_deref(), Some("weekly"));
    assert_eq!((r.used_pct, r.reset_at.as_deref()), (None, None));
    assert_eq!(r.status.as_deref(), Some("rejected"));
    let reason = r.reason.expect("a reason for the nulls");
    assert!(reason.contains("used_pct, reset_at"), "{reason}");
    let five = refusal(
        Harness::Claude,
        &[],
        Some("You\u{2019}ve hit your 5-hour limit · resets 7:40pm"),
    );
    assert_eq!(five.window.as_deref(), Some("five_hour"));
}

#[test]
fn opencode_and_codex_refusals_say_what_they_left_out() {
    let oc = refusal(Harness::OpenCode, &lines(&[OPENCODE_QUOTA]), None);
    assert_eq!(oc.window.as_deref(), Some("five_hour"));
    assert_eq!(oc.reset_at, None);
    assert!(oc.reason.unwrap().contains("used_pct, reset_at"));
    let cx = refusal(Harness::Codex, &[], Some(CODEX_LIMIT));
    assert_eq!((cx.window, cx.used_pct, cx.reset_at), (None, None, None));
    assert_eq!(cx.status.as_deref(), Some("rejected"));
    assert!(cx.reason.unwrap().contains("window, used_pct, reset_at"));
}

#[test]
fn an_allowed_turn_reads_its_binding_window_and_both_windows() {
    let r = last_reading(Harness::Claude, &lines(&[CLAUDE_ALLOWED_WARNING])).unwrap();
    assert_eq!(r.window.as_deref(), Some("weekly"));
    assert_eq!(r.used_pct, Some(29.0));
    assert_eq!(r.status.as_deref(), Some("allowed_warning"));
    assert_eq!(r.windows.len(), 2);
    assert_eq!(r.reason, None);
    // Only Claude reports readings.
    assert_eq!(
        last_reading(Harness::OpenCode, &lines(&[CLAUDE_ALLOWED_WARNING])),
        None
    );
    assert_eq!(
        last_reading(Harness::Claude, &lines(&[CLAUDE_WEEKLY_RESULT])),
        None
    );
}

#[test]
fn readings_are_kept_per_login_and_status_names_each_login() {
    let dir = std::env::temp_dir().join(format!("mdkg-limit-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&dir).unwrap();
    let (none, problems) = status(&dir, &[Harness::Codex]);
    assert!(problems.is_empty());
    assert_eq!(none.len(), 1);
    assert_eq!(none[0].login, "codex");
    assert!(none[0].last.is_none());
    assert!(none[0].reason.as_deref().unwrap().contains("--json"));

    let kept_of = |agent: &str, h: Harness, reached: bool, reading: Reading| Kept {
        login: login(h),
        harness: h,
        agent: agent.into(),
        turn: 5,
        at: "2026-11-10T05:37:00.000Z".into(),
        reached,
        reading,
    };
    let weekly = refusal(
        Harness::Claude,
        &lines(&[CLAUDE_WEEKLY_REJECTED, CLAUDE_WEEKLY_RESULT]),
        None,
    );
    keep(&dir, &kept_of("a", Harness::Claude, false, weekly.clone())).unwrap();
    // The same login's later reading replaces it.
    keep(&dir, &kept_of("b", Harness::Claude, true, weekly.clone())).unwrap();
    keep(
        &dir,
        &kept_of(
            "c",
            Harness::Codex,
            true,
            refusal(Harness::Codex, &[], None),
        ),
    )
    .unwrap();
    std::fs::write(dir.join("limits").join("broken.json"), "{").unwrap();
    let (all, problems) = status(&dir, &[Harness::Claude, Harness::Codex, Harness::OpenCode]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    let logins: Vec<&str> = all.iter().map(|s| s.login.as_str()).collect();
    assert_eq!(logins, ["claude", "codex", "opencode"]);
    let claude = all[0].last.as_ref().unwrap();
    assert_eq!((claude.agent.as_str(), claude.reached), ("b", true));
    assert_eq!(claude.reading, weekly);
    assert!(all[1].last.as_ref().unwrap().reached);
    assert!(all[2].last.is_none() && all[2].reason.is_some());
    std::fs::remove_dir_all(&dir).ok();
}
