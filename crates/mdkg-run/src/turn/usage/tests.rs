use super::*;

fn prior(session: &str, cost: Option<f64>, tokens: Option<u64>) -> Prior {
    Prior {
        session_id: session.into(),
        session_cost_usd: cost,
        session_total_tokens: tokens,
    }
}

fn seed(prior: Option<Prior>, resumed: Option<&str>) -> Seed {
    Seed {
        harness: Harness::Claude,
        prior,
        resumed: resumed.map(String::from),
    }
}

#[test]
fn a_running_totals_share_is_its_difference_or_a_new_sessions_whole() {
    let cost = |p: &Prior| p.session_cost_usd;
    let kept = seed(Some(prior("a", Some(1.5), None)), Some("a"));
    // The same session: the difference from the kept total.
    assert_eq!(
        kept.share(Some("a"), Some(2.25), cost),
        (Some(0.75), DERIVED)
    );
    // Another session than the one resumed is new: its whole total.
    assert_eq!(
        kept.share(Some("b"), Some(0.25), cost),
        (Some(0.25), REPORTED)
    );
    // A fresh turn (nothing resumed), with or without a kept total.
    assert_eq!(
        seed(None, None).share(Some("c"), Some(0.5), cost),
        (Some(0.5), REPORTED)
    );
    assert_eq!(
        seed(None, None).share(None, Some(0.5), cost),
        (Some(0.5), REPORTED)
    );
    // Resumed, with no kept total for it: unknown, never the whole total.
    assert_eq!(
        seed(None, Some("a")).share(Some("a"), Some(9.0), cost),
        (None, UNKNOWN)
    );
    assert_eq!(
        seed(None, Some("a")).share(None, Some(9.0), cost),
        (None, UNKNOWN)
    );
    // A kept session with no total of this kind, or a total that fell.
    let no_cost = seed(Some(prior("a", None, Some(7))), Some("a"));
    assert_eq!(no_cost.share(Some("a"), Some(1.0), cost), (None, UNKNOWN));
    assert_eq!(kept.share(Some("a"), Some(1.0), cost), (None, UNKNOWN));
    // No total at all.
    assert_eq!(kept.share(Some("a"), None::<f64>, cost), (None, UNKNOWN));
    // Tokens the same way.
    let tokens = seed(Some(prior("a", None, Some(1000))), Some("a"));
    assert_eq!(
        tokens.share(Some("a"), Some(1500u64), |p| p.session_total_tokens),
        (Some(500), DERIVED)
    );
}

#[test]
fn advancing_moves_the_share_to_the_last_reading() {
    let mut s = seed(None, None);
    s.advance(Some(prior("a", Some(0.5), None)));
    assert_eq!(
        s.share(Some("a"), Some(0.75), |p| p.session_cost_usd),
        (Some(0.25), DERIVED)
    );
    // A reading with no session id changes nothing.
    s.advance(None);
    assert_eq!(s.resumed.as_deref(), Some("a"));
}

#[test]
fn a_blank_names_every_part_and_why_each_harness_leaves_it_out() {
    for h in Harness::ALL {
        let b = blank(h);
        for part in PARTS {
            assert!(b[part].is_null(), "{h:?} {part}");
            let why = b["breakdown"][part].as_str().expect("breakdown");
            assert_eq!(why == UNKNOWN, gives(h, part), "{h:?} {part}");
            assert!(why == UNKNOWN || why == UNREPORTED, "{h:?} {part}");
        }
    }
    assert_eq!(blank(Harness::Codex)["breakdown"]["cost_usd"], UNREPORTED);
    assert_eq!(
        blank(Harness::OpenCode)["breakdown"]["session_cost_usd"],
        UNREPORTED
    );
    assert_eq!(blank(Harness::Claude)["breakdown"]["cost_usd"], UNKNOWN);
}

#[test]
fn the_receipt_block_adds_model_effort_and_times_and_drops_the_limit() {
    let mut event = blank(Harness::Claude);
    set(&mut event, "cost_usd", 0.25.into(), DERIVED);
    event["limit"] = Value::Null;
    event["limit_reason"] = "none".into();
    let configured = Ran {
        model: Some("configured-model".into()),
        effort: Some("high".into()),
    };
    let reported = Ran {
        model: Some("reported-model".into()),
        effort: None,
    };
    let b = block(
        Harness::Claude,
        Some(event),
        &reported,
        &configured,
        1_000,
        3_500,
    );
    assert_eq!(b["cost_usd"], 0.25);
    assert_eq!(b["model"], "reported-model");
    assert_eq!(b["breakdown"]["model"], REPORTED);
    assert_eq!(b["effort"], "high");
    assert_eq!(b["breakdown"]["effort"], CONFIGURED);
    assert_eq!(b["duration_ms"], 2_500);
    assert_eq!(b["started_at"], mdkg_format::time::rfc3339_ms(1_000));
    assert_eq!(b["ended_at"], mdkg_format::time::rfc3339_ms(3_500));
    assert!(b.get("limit").is_none() && b.get("limit_reason").is_none());
    // No usage event and nothing configured: every part null, and why.
    let none = block(
        Harness::OpenCode,
        None,
        &Ran::default(),
        &Ran::default(),
        5,
        5,
    );
    assert!(none["model"].is_null() && none["effort"].is_null());
    assert_eq!(none["breakdown"]["model"], UNKNOWN);
    assert_eq!(none["breakdown"]["cost_usd"], UNKNOWN);
    assert_eq!(none["duration_ms"], 0);
}

#[test]
fn kept_totals_round_trip_once_and_a_bad_file_is_none() {
    let dir = std::env::temp_dir().join(format!("mdkg-usage-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir(&dir).unwrap();
    assert_eq!(super::prior(&dir, "lane"), None);
    let p = prior("s-1", Some(26.6), Some(1234));
    keep(&dir, "lane", &p).unwrap();
    assert_eq!(super::prior(&dir, "lane"), Some(p));
    // Taken: a turn after one that kept nothing gets none, never an
    // older total to subtract.
    assert_eq!(super::prior(&dir, "lane"), None);
    assert!(!dir.join("usage/lane.json").exists());
    std::fs::write(dir.join("usage/other.json"), b"not json").unwrap();
    assert_eq!(super::prior(&dir, "other"), None);
    assert!(!dir.join("usage/other.json").exists());
    std::fs::remove_dir_all(&dir).ok();
}
