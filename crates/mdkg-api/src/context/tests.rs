use std::fs;

use super::*;

const A: &str = "dec-01920f4d-000a-7000-8000-00000000000a";
const B: &str = "dec-01920f4d-0000-7000-8000-00000000000b";
const C: &str = "dec-01920f4d-0000-7000-8000-00000000000c";
const D: &str = "dec-01920f4d-0000-7000-8000-00000000000d";
const E: &str = "dec-01920f4d-0000-7000-8000-00000000000e";
const R: &str = "rule-01920f4d-0000-7000-8000-000000000001";
const P: &str = "dec-01920f4d-0000-7000-8000-00000000000f";
const L: &str = "rule-01920f4d-0000-7000-8000-000000000002";

/// 2026-11-24T12:00:00Z.
const NOON: u64 = 1_795_521_600_000;

struct Graph(PathBuf);

impl Drop for Graph {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

fn dec(id: &str, title: &str, status: &str, supersedes: Option<&str>) -> String {
    let supersedes = supersedes.map_or(String::new(), |s| format!("supersedes: {s}\n"));
    format!(
        "---\nid: {id}\ntype: dec\ntitle: {title}\nstatus: {status}\n{supersedes}created: \
         2026-11-20\nupdated: 2026-11-20\n---\n# Overview\n\nWords.\n"
    )
}

/// A format 0.7 graph: A, B and C accepted; D superseded by E; P only
/// proposed; R a rule.
fn graph() -> Graph {
    let dir = std::env::temp_dir().join(format!("mdkg-context-{}", mdkg_format::Uuid7::now()));
    fs::create_dir_all(dir.join(".mdkg/design")).expect("design");
    fs::create_dir_all(dir.join(".mdkg/core")).expect("core");
    let g = Graph(fs::canonicalize(&dir).expect("canonical"));
    let design = g.0.join(".mdkg/design");
    for (id, title, status, sup) in [
        (A, "Rule one", "accepted", None),
        (B, "Tonight's budget", "accepted", None),
        (C, "Last week's budget", "accepted", None),
        (D, "The old stop line", "accepted", None),
        (E, "The new stop line", "accepted", Some(D)),
        (P, "A proposal", "proposed", None),
    ] {
        fs::write(design.join(format!("{id}.md")), dec(id, title, status, sup)).expect("dec");
    }
    let long = "a long practice ".repeat(40);
    for (id, title) in [(R, "Root's practice"), (L, long.trim_end())] {
        fs::write(
            g.0.join(format!(".mdkg/core/{id}.md")),
            format!(
                "---\nid: {id}\ntype: rule\ntitle: {title}\ncreated: 2026-11-20\nupdated: \
                 2026-11-20\n---\n# Rule\n\nText.\n"
            ),
        )
        .expect("rule");
    }
    g
}

/// The fixture's nodes, read from its files: the render takes an index
/// however it was read (a call reads the committed one, [`index_at`]).
fn fs_index(root: &Path, config: &Value) -> Index {
    let config = mdkg_graph::config::from_snapshot(config.clone()).expect("config");
    mdkg_graph::index::build(root, &config).expect("index")
}

fn config(session: Value) -> Value {
    json!({
        "schema_version": 3,
        "format_version": "0.7",
        "graph_id": "0192f3a0-0000-7000-8000-000000000000",
        "context": {"session": session},
    })
}

fn pin(id: &str, by: &str, since: &str, until: Option<&str>) -> Value {
    match until {
        Some(u) => json!({"id": id, "by": by, "since": since, "until": u}),
        None => json!({"id": id, "by": by, "since": since, "permanent": true}),
    }
}

fn rendered(g: &Graph, session: Value, now_ms: u64) -> Render {
    let config = config(session);
    let parsed = super::session(&config).expect("valid").expect("configured");
    render(&fs_index(&g.0, &config), &parsed, today(now_ms))
}

/// R4 and R5's golden render: a permanent, a future, an expired and a
/// superseded pin give two lines, under their headings, and one warning.
#[test]
fn a_permanent_a_future_an_expired_and_a_superseded_pin_give_two_lines_and_one_warning() {
    let g = graph();
    let r = rendered(
        &g,
        json!({"pins": [
            pin(A, "human:alice", "2026-11-24", None),
            pin(B, "orchestrator", "2026-11-24", Some("2026-11-25")),
            pin(C, "human:alice", "2026-11-17", Some("2026-11-23")),
            pin(D, "human:alice", "2026-11-10", None),
        ]}),
        NOON,
    );
    let expected = format!(
        "## Session context\n\nThe rulings and working practices in force, one line each: \
         since · node id · until or permanent · title. Pinned with `mdkg context pin`; live \
         read: `mdkg context show`; a line's node: `mdkg show <node id>`.\n\n### Rulings\n\n- \
         2026-11-24 · {A} · permanent · Rule one\n\n### Working practices\n\n- \
         2026-11-24 · {B} · until 2026-11-25 · Tonight's budget\n\n### Stale pins\n\nNot in \
         force; `mdkg doctor` fails until each is unpinned.\n\n- 2026-11-10 · {D} · \
         superseded: `mdkg context unpin {D}`\n"
    );
    assert_eq!(r.text, expected);
    let states: Vec<State> = r.pins.iter().map(|j| j.state).collect();
    assert_eq!(
        states,
        [State::InForce, State::InForce, State::Expired, State::Stale]
    );
    assert_eq!(warnings(&r).len(), 1);
}

/// A one-night pin is in force through its `until` day (UTC) and gone at
/// the next midnight.
#[test]
fn a_one_night_pin_disappears_at_its_boundary() {
    let g = graph();
    let session = json!({"pins": [pin(B, "human:alice", "2026-11-24", Some("2026-11-24"))]});
    let last_ms = NOON + 12 * 3_600_000 - 1;
    assert!(rendered(&g, session.clone(), last_ms).text.contains(B));
    let after = rendered(&g, session, last_ms + 1);
    assert!(!after.text.contains(B), "{}", after.text);
    assert!(after.text.ends_with("\nNo pins are in force.\n"));
    assert_eq!(after.pins[0].state, State::Expired);
}

/// Accepted decisions that aren't pinned render nothing; only the pins' order
/// and lifetimes count.
#[test]
fn accepted_but_unpinned_decisions_render_nothing() {
    let g = graph();
    let r = rendered(
        &g,
        json!({"pins": [pin(R, "orchestrator", "2026-11-20", None)]}),
        NOON,
    );
    for id in [A, B, C, E] {
        assert!(!r.text.contains(id), "{id} rendered");
    }
    assert!(r.text.contains(&format!(
        "- 2026-11-20 · {R} · permanent · Root's practice\n"
    )));
    assert!(!r.text.contains("### Rulings"));
}

/// A missing node, an unaccepted decision and one superseded are each one
/// warning line; the successor's expiry doesn't bring D back.
#[test]
fn missing_unaccepted_and_superseded_nodes_are_stale() {
    let g = graph();
    let gone = "dec-01920f4d-0000-7000-8000-000000000099";
    let r = rendered(
        &g,
        json!({"pins": [
            pin(gone, "human:alice", "2026-11-24", None),
            pin(P, "human:alice", "2026-11-24", None),
            pin(D, "human:alice", "2026-11-24", None),
            pin(E, "human:alice", "2026-11-01", Some("2026-11-02")),
        ]}),
        NOON,
    );
    let stale: Vec<(&str, &str)> = r
        .with(State::Stale)
        .map(|j| (j.pin.id.as_str(), j.stale.as_deref().unwrap_or_default()))
        .collect();
    assert_eq!(
        stale,
        [(gone, "missing"), (P, "not accepted"), (D, "superseded")]
    );
    assert_eq!(r.pins[3].state, State::Expired);
    assert!(!r.text.contains("### Rulings"), "{}", r.text);
}

/// Over the limit, whole lines are left out and counted, the text (that line
/// included) stays within it, no line is cut, and the structured pins and the
/// warning name the ones left out.
#[test]
fn over_its_limit_a_read_leaves_whole_pins_out_and_stays_within_it() {
    let g = graph();
    let pins = json!([
        pin(A, "human:alice", "2026-11-24", None),
        pin(L, "orchestrator", "2026-11-24", None),
        pin(R, "orchestrator", "2026-11-24", None),
    ]);
    let full = rendered(&g, json!({"pins": pins}), NOON).text;
    assert!(full.len() > 1024, "{}", full.len());
    let r = rendered(&g, json!({"max_bytes": 1024, "pins": pins}), NOON);
    let states: Vec<State> = r.pins.iter().map(|j| j.state).collect();
    assert_eq!(states, [State::InForce, State::LeftOut, State::InForce]);
    assert!(r.text.len() <= 1024, "{}", r.text.len());
    assert!(r.text.ends_with(
        "\n1 line(s) left out to stay within 1024 bytes; `mdkg context show --json` lists every \
         pin.\n"
    ));
    for line in r.text.lines().filter(|l| l.starts_with("- ")) {
        assert!(full.contains(line), "a cut line: {line}");
    }
    let w = warnings(&r);
    assert_eq!(w.len(), 1);
    assert!(w[0].message.contains(L), "{}", w[0].message);
}

/// The smallest limit holds the header and the count of lines left out with
/// the longest command name, and stale lines count against it too.
#[test]
fn the_smallest_limit_bounds_any_render() {
    let g = graph();
    let gone = |i: usize| format!("dec-01920f4d-0000-7000-8000-{i:012}");
    let pins: Vec<Value> = (0..40)
        .map(|i| pin(&gone(i), "human:alice", "2026-11-24", None))
        .collect();
    let command = "m".repeat(64);
    let r = rendered(
        &g,
        json!({"max_bytes": 1024, "command": command, "pins": pins}),
        NOON,
    );
    assert!(r.text.len() <= 1024, "{}", r.text.len());
    assert!(r.text.contains("line(s) left out"), "{}", r.text);
    assert!(r.pins.iter().all(|j| j.state == State::Stale));
}

/// An expired pin isn't drawn even when its node is stale too; the staleness
/// is still recorded, for doctor.
#[test]
fn an_expired_stale_pin_is_not_drawn() {
    let g = graph();
    let r = rendered(
        &g,
        json!({"pins": [pin(D, "human:alice", "2026-11-01", Some("2026-11-02"))]}),
        NOON,
    );
    assert_eq!(r.pins[0].state, State::Expired);
    assert_eq!(r.pins[0].stale.as_deref(), Some("superseded"));
    assert!(!r.text.contains(D), "{}", r.text);
    assert!(warnings(&r).is_empty());
}

/// An unpin of a pin already gone changes nothing, so a retry after the
/// change committed succeeds; an ambiguous prefix is refused.
#[test]
fn an_unpin_of_a_pin_already_gone_changes_nothing() {
    let unpin = |id: &str| UnpinRequest {
        id: id.into(),
        ruling: None,
    };
    let one = config(json!({"pins": [pin(A, "human:alice", "2026-11-24", None)]}));
    let gone = unpinned(&one, &unpin(B)).expect("nothing to do");
    assert!(!gone.changed && gone.pin.is_none());
    assert_eq!(&gone.value, one.get(KEY).expect("context"));
    let done = unpinned(&one, &unpin("dec-01920f4d-000a")).expect("by prefix");
    assert!(done.changed);
    assert_eq!(done.pin.expect("the pin").id, A);
    assert!(
        !unpinned(&json!({}), &unpin(A))
            .expect("unconfigured")
            .changed
    );
    let two = config(json!({"pins": [
        pin(B, "human:alice", "2026-11-24", None),
        pin(C, "human:alice", "2026-11-24", None),
    ]}));
    assert!(unpinned(&two, &unpin("dec-01920f4d-0000")).is_err());
}

#[test]
fn a_title_can_t_close_the_block() {
    assert_eq!(
        render::one_line("a\nb <!-- mdkg:context:end --> c"),
        "a b <\\!-- mdkg:context:end --\\> c"
    );
}

/// R3's refusals that need no graph: no lifetime, both, a past date.
#[test]
fn a_pin_needs_exactly_one_lifetime_not_past() {
    let today = today(NOON);
    let req = |until: Option<&str>, permanent| PinRequest {
        id: A.into(),
        by: "human:alice".into(),
        until: until.map(str::to_owned),
        permanent,
        ruling: None,
        ..PinRequest::default()
    };
    let code = |r: PinRequest| requested(&r, today).err().map(|e| e.code());
    assert_eq!(code(req(None, false)), Some(Code::ContextNoLifetime));
    assert_eq!(
        code(req(Some("2026-11-25"), true)),
        Some(Code::ContextNoLifetime)
    );
    assert_eq!(
        code(req(Some("2026-11-23"), false)),
        Some(Code::ContextPastUntil)
    );
    assert_eq!(code(req(Some("2026-11-24"), false)), None);
    assert_eq!(code(req(None, true)), None);
    // Another graph's id, or a path, is refused before anything is read; a
    // workspace-qualified legacy id is checked against the graph.
    for foreign in [
        "0192f3a0-0000-7000-8000-000000000099:dec-1",
        "mdkg://0192f3a0-0000-7000-8000-000000000099/dec-1",
        "a:b:dec-1",
    ] {
        let foreign = PinRequest {
            id: foreign.into(),
            ..req(None, true)
        };
        assert_eq!(code(foreign), Some(Code::ContextForeignPin));
    }
    let qualified = PinRequest {
        id: "AUX:dec-1".into(),
        ..req(None, true)
    };
    assert_eq!(code(qualified), None);
}

/// An id resolves only against this graph's nodes, never by title.
#[test]
fn a_pin_resolves_by_id_in_this_graph_only() {
    let g = graph();
    let config = config(json!({"pins": []}));
    let index = fs_index(&g.0, &config);
    assert_eq!(resolve(&index, "dec-01920f4d-000a").expect("prefix").id, A);
    for foreign in [
        "dec-01920f4d-0000-7000-8000-000000000099",
        "rule one",
        "other:dec-1",
    ] {
        let e = resolve(&index, foreign).expect_err("refused");
        assert_eq!(e.code(), Code::ContextForeignPin, "{foreign}");
    }
}

/// A migrated legacy id pins its node, qualified with its workspace too
/// (`aux:dec-1`), even when two workspaces share it; a workspace the graph
/// doesn't have names nothing, never a node whose title holds the handle.
#[test]
fn a_workspace_qualified_legacy_id_pins_that_workspace_s_node() {
    let g = graph();
    let aux = g.0.join("aux/.mdkg/design");
    fs::create_dir_all(&aux).expect("aux");
    let legacy = |id: &str, title: &str| {
        dec(id, title, "accepted", None).replace("\ntype: dec\n", "\nlegacy_id: dec-1\ntype: dec\n")
    };
    const X: &str = "dec-01920f4d-0000-7000-8000-0000000000a1";
    const Y: &str = "dec-01920f4d-0000-7000-8000-0000000000a2";
    fs::write(aux.join(format!("{X}.md")), legacy(X, "Aux ruling")).expect("aux dec");
    fs::write(
        g.0.join(format!(".mdkg/design/{Y}.md")),
        legacy(Y, "nope:dec-1"),
    )
    .expect("root dec");
    let mut config = config(json!({"pins": []}));
    config["workspaces"] = json!({
        "root": {"path": ".", "enabled": true, "mdkg_dir": ".mdkg", "visibility": "private"},
        "aux": {"path": "aux", "enabled": true, "mdkg_dir": ".mdkg", "visibility": "private"},
    });
    let index = fs_index(&g.0, &config);
    assert_eq!(resolve(&index, "aux:dec-1").expect("aux").id, X);
    assert_eq!(resolve(&index, " AUX:DEC-1 ").expect("any case").id, X);
    assert_eq!(resolve(&index, "root:dec-1").expect("root").id, Y);
    let e = resolve(&index, "dec-1").expect_err("two workspaces have it");
    assert_eq!(e.code(), Code::NodeAmbiguous, "{e:?}");
    for foreign in ["nope:dec-1", "aux:dec-2"] {
        let e = resolve(&index, foreign).expect_err(foreign);
        assert_eq!(e.code(), Code::ContextForeignPin, "{foreign}: {e:?}");
    }
}

#[test]
fn the_config_shape_is_checked() {
    assert!(super::session(&json!({})).expect("ok").is_none());
    assert!(
        super::session(&json!({"context": {}}))
            .expect("ok")
            .is_none()
    );
    for bad in [
        json!({"context": []}),
        json!({"context": {"home": "~/x"}}),
        json!({"context": {"session": {"pins": [{"id": A, "by": "x", "since": "2026-11-24"}]}}}),
        json!({"context": {"session": {"pins": [{"id": A, "by": "x", "since": "2026-11-24", "until": "2026-11-25", "permanent": true}]}}}),
        json!({"context": {"session": {"pins": [pin(A, "x", "2026-11-24", None), pin(A, "y", "2026-11-24", None)]}}}),
        json!({"context": {"session": {"pins": [pin("ws:dec-1", "x", "2026-11-24", None)]}}}),
        json!({"context": {"session": {"pins": [pin(A, "Example Operator", "2026-11-24", None)]}}}),
        json!({"context": {"session": {"max_bytes": 0}}}),
        json!({"context": {"session": {"max_bytes": 1023}}}),
        json!({"context": {"session": {"command": "mdkg; rm"}}}),
    ] {
        assert!(super::session(&bad).is_err(), "{bad}");
    }
}

/// Text outside the block is kept byte for byte, a second write changes
/// nothing, and line endings follow the file.
#[test]
fn the_block_keeps_the_rest_of_agents_md() {
    let before = "# Guide\r\n\r\nOwn words.\r\n";
    let once = with_block(Some(before), "one\n").expect("written");
    assert!(once.starts_with("# Guide\r\n\r\nOwn words.\r\n\r\n"));
    assert!(once.ends_with(&format!("{BLOCK_START}\r\none\r\n{BLOCK_END}\r\n")));
    assert_eq!(with_block(Some(&once), "one\n").expect("again"), once);
    let around = format!("top\n{BLOCK_START}\nold\n{BLOCK_END}\nbottom\n");
    assert_eq!(
        with_block(Some(&around), "new\n").expect("replaced"),
        format!("top\n{BLOCK_START}\nnew\n{BLOCK_END}\nbottom\n")
    );
    assert_eq!(
        block_in(&around).expect("one block").as_deref(),
        Some("old\n")
    );
    let doubled = format!("{around}{BLOCK_START}\n");
    assert!(with_block(Some(&doubled), "x\n").is_err());
    assert!(
        with_block(None, "x\n")
            .expect("new")
            .starts_with("# Agent guide\n\n")
    );
}

/// A first block keeps every byte before it: a hard break's trailing spaces,
/// and a file of whitespace alone.
#[test]
fn a_first_block_trims_nothing() {
    for before in ["# Guide\n\nA hard break  \n", "line  ", "  \n\n", "\n"] {
        let after = with_block(Some(before), "x\n").expect("written");
        assert!(after.starts_with(before), "{before:?} -> {after:?}");
        assert!(after.ends_with(&format!("{BLOCK_START}\nx\n{BLOCK_END}\n")));
    }
    assert_eq!(
        with_block(Some("a\n\n"), "x\n").expect("written"),
        format!("a\n\n{BLOCK_START}\nx\n{BLOCK_END}\n")
    );
}

/// In a CRLF AGENTS.md the block is written in CRLF, and read back as the
/// render's LF bytes, as doctor compares it with `context show`.
#[test]
fn a_crlf_block_reads_back_as_the_render() {
    let render = "## Session context\n\n- one\n";
    let written = with_block(Some("# Guide\r\n"), render).expect("written");
    assert!(!written.replace("\r\n", "").contains('\n'), "{written:?}");
    assert_eq!(
        block_in(&written).expect("one block").as_deref(),
        Some(render)
    );
}

/// `config set` and `unset` reach the pins through `context`,
/// `context.session` or `context.session.pins`; the limits stay settable.
#[test]
fn config_set_reaches_the_pins_only_through_their_keys() {
    let parts = |key: &str| key.split('.').map(str::to_owned).collect::<Vec<_>>();
    for key in [
        "context",
        "context.session",
        "context.session.pins",
        "context.session.pins.0",
        "context.session.pins.0.by",
    ] {
        assert!(reaches_pins(&parts(key)), "{key}");
    }
    for key in [
        "context.session.max_bytes",
        "context.session.agents_md_max_bytes",
        "context.session.warn_bytes",
        "context.session.repo",
        "context.session.command",
        "projections",
        "contexts.session.pins",
    ] {
        assert!(!reaches_pins(&parts(key)), "{key}");
    }
}

#[test]
fn legacy_pins_and_session_serialize_byte_identically() {
    let legacy = json!({
        "max_bytes": 8192,
        "command": "mdkg",
        "pins": [
            {"id": A, "by": "human:alice", "since": "2026-11-24", "permanent": true},
            {"id": B, "by": "orchestrator", "since": "2026-11-24", "until": "2026-11-25"}
        ]
    });
    let parsed: Session = serde_json::from_value(legacy.clone()).expect("legacy parses");
    assert_eq!(parsed.pins[0].scopes, vec!["global"]);
    assert_eq!(parsed.pins[0].priority, Priority::Normal);
    assert_eq!(parsed.agents_md_max_bytes, None);
    assert_eq!(parsed.warn_bytes, None);
    assert_eq!(parsed.repo, None);
    let roundtrip = serde_json::to_value(&parsed).expect("serializes");
    assert_eq!(
        roundtrip, legacy,
        "legacy config must serialize identically"
    );

    // Non-default scopes and priority serialize explicitly and round-trip.
    let mut scoped_pin = parsed.pins[0].clone();
    scoped_pin.scopes = vec!["tag:web".into()];
    scoped_pin.priority = Priority::Safety;
    let encoded = serde_json::to_value(&scoped_pin).expect("scoped serializes");
    assert_eq!(encoded["scopes"], json!(["tag:web"]));
    assert_eq!(encoded["priority"], json!("safety"));
    let decoded: Pin = serde_json::from_value(encoded).expect("scoped round-trips");
    assert_eq!(decoded, scoped_pin);
}

#[test]
fn scope_grammar_and_session_limits_validation() {
    for good in [
        "global",
        "orchestrator",
        "repo:mdkg-beta",
        "tag:web_2.0",
        "task:task-1",
        &format!("task:{A}"),
    ] {
        assert!(valid_scope(good), "expected valid scope: {good}");
    }
    for bad in [
        "",
        "unknown",
        "repo:",
        "tag:",
        "repo:../escape",
        "tag:.hidden",
        "tag:trailing.",
        "tag:UPPER",
        "tag:a..b",
        "task:nohyphen",
        "task:ws:task-1",
    ] {
        assert!(!valid_scope(bad), "expected invalid scope: {bad}");
    }

    // Default warn_bytes scales with agents_md_max_bytes: min(16384, cap * 4/5).
    let default_sess = Session::default();
    assert_eq!(default_sess.max_bytes(), 8192);
    assert_eq!(default_sess.agents_md_max_bytes(), 20480);
    assert_eq!(default_sess.effective_warn_bytes(), 16384);

    let tight = Session {
        agents_md_max_bytes: Some(12_000),
        ..Session::default()
    };
    assert_eq!(tight.effective_warn_bytes(), 9_600);

    for bad in [
        json!({"context": {"session": {"agents_md_max_bytes": 512}}}),
        json!({"context": {"session": {"warn_bytes": 0}}}),
        json!({"context": {"session": {"agents_md_max_bytes": 4096, "warn_bytes": 4097}}}),
        json!({"context": {"session": {"repo": "../bad"}}}),
        json!({"context": {"session": {"pins": [
            {"id": A, "by": "orchestrator", "since": "2026-11-24", "permanent": true, "scopes": ["bad:scope"]}
        ]}}}),
    ] {
        assert!(super::session(&bad).is_err(), "{bad}");
    }
}

#[test]
fn safety_priority_renders_first_and_command_hint_replaces_dead_link_and_imports() {
    let g = graph();
    let cfg = config(json!({
        "max_bytes": 1024,
        "pins": [
            {"id": L, "by": "orchestrator", "since": "2026-11-24", "permanent": true, "scopes": ["global"]},
            {"id": A, "by": "human:alice", "since": "2026-11-24", "permanent": true, "scopes": ["global"], "priority": "safety"},
            {"id": B, "by": "orchestrator", "since": "2026-11-24", "permanent": true, "scopes": ["tag:web"]}
        ]
    }));
    let parsed = super::session(&cfg).expect("valid").expect("session");
    let r = render(&fs_index(&g.0, &cfg), &parsed, today(NOON));

    // Safety pin A wins over normal long pin L under tight max_bytes.
    assert!(r.text.contains("### Safety rulings"), "{}", r.text);
    assert!(r.text.contains(A), "{}", r.text);
    // Non-global pin B never appears in global AGENTS.md render.
    assert!(!r.text.contains(B), "{}", r.text);
    // Ref-mode command hint is reserved and present; no dead index link or
    // @import.
    assert!(
        r.text
            .contains("Scoped context: `mdkg context show --scope task:<id>` or `mdkg pack <id>`."),
        "{}",
        r.text
    );
    assert!(!r.text.contains(".mdkg/context/index.md"), "{}", r.text);
    assert!(!r.text.contains("@import"), "{}", r.text);
    assert!(
        r.text.len() as u64 <= r.max_bytes,
        "{} > {}",
        r.text.len(),
        r.max_bytes
    );
    // `@import` in a title is neutralized.
    assert!(!render::one_line("@import /etc/passwd").contains("@import"));
}

#[test]
fn pin_replacement_compares_canonical_scopes_and_priority() {
    let g = graph();
    let base = config(json!({
        "pins": [
            {"id": A, "by": "orchestrator", "since": "2026-11-20", "permanent": true, "scopes": ["tag:b", "tag:a"]}
        ]
    }));
    let index = fs_index(&g.0, &base);
    let same = PinRequest {
        id: A.into(),
        by: "orchestrator".into(),
        scope: vec!["tag:a".into(), "tag:b".into()],
        permanent: true,
        ..PinRequest::default()
    };
    let noop = pinned(&index, &base, &same, today(NOON), None).expect("noop");
    assert!(noop.replaced.is_none());
    assert_eq!(noop.pin.expect("pin").since, "2026-11-20");

    let rescoped = PinRequest {
        id: A.into(),
        by: "orchestrator".into(),
        scope: vec!["global".into(), "tag:a".into()],
        permanent: true,
        ..PinRequest::default()
    };
    let updated = pinned(&index, &base, &rescoped, today(NOON), None).expect("rescoped");
    assert!(updated.changed);
    assert!(updated.replaced.is_some());
    assert_eq!(updated.pin.expect("pin").scopes, vec!["global", "tag:a"]);
}

#[test]
fn safety_priority_requires_human_by_and_warn_total_emits_near_limit_and_over_limit() {
    let req = PinRequest {
        id: A.into(),
        by: "orchestrator".into(),
        priority: Priority::Safety,
        permanent: true,
        ..PinRequest::default()
    };
    let err = requested(&req, today(NOON)).expect_err("refused");
    assert_eq!(err.code(), Code::ContextNotRuled);

    // Session() config validation also rejects non-human priority: safety
    // pins introduced via hand edit or merge.
    let bad_cfg = config(json!({
        "pins": [
            {
                "id": A,
                "by": "orchestrator",
                "since": "2026-11-23",
                "permanent": true,
                "priority": "safety"
            }
        ]
    }));
    let err = super::session(&bad_cfg).expect_err("non-human safety in config must refuse");
    assert_eq!(err.code(), Code::ConfigInvalid);
    assert!(err.diagnostic.message.contains("safety"), "{err:?}");

    let ok_cfg = config(json!({
        "pins": [
            {
                "id": A,
                "by": "human:alice",
                "since": "2026-11-23",
                "permanent": true,
                "priority": "safety"
            }
        ]
    }));
    assert!(super::session(&ok_cfg).is_ok());

    let mut r = empty_render();
    r.agents_md_max_bytes = 20_480;
    r.warn_bytes = 16_384;
    warn_total(&mut r, 16_384);
    assert!(r.size_warning.is_none());
    warn_total(&mut r, 16_385);
    assert_eq!(
        r.size_warning.as_ref().map(|d| d.code),
        Some(Code::ContextNearLimit)
    );
    warn_total(&mut r, 20_481);
    assert_eq!(
        r.size_warning.as_ref().map(|d| d.code),
        Some(Code::ContextOverLimit)
    );
}

#[test]
fn pack_scopes_derives_from_committed_identifiers_and_deduplicates() {
    let g = graph();
    let cfg = config(json!({
        "repo": "alpha-repo",
        "pins": []
    }));
    let index = fs_index(&g.0, &cfg);
    let mut seed = index.nodes[0].clone();
    seed.ws = "Backend".into();
    seed.legacy_id = Some("dec-1".into());
    seed.tags = vec!["Web".into(), "web".into(), "api".into(), "team:docs".into()];
    let sess = super::session(&cfg).expect("valid").expect("session");
    let scopes = pack_scopes(Some(&seed), &sess, &cfg);
    assert!(scopes.contains(&"global".to_owned()));
    assert!(scopes.contains(&format!("task:{}", seed.id)));
    assert!(scopes.contains(&"task:dec-1".to_owned()));
    assert!(scopes.contains(&"repo:alpha-repo".to_owned()));
    assert!(scopes.contains(&"repo:backend".to_owned()));
    assert!(scopes.contains(&"repo:0192f3a0-0000-7000-8000-000000000000".to_owned()));
    assert!(scopes.contains(&"tag:web".to_owned()));
    assert!(scopes.contains(&"tag:api".to_owned()));
    assert!(scopes.contains(&"tag:team:docs".to_owned()));
    let unique: BTreeSet<_> = scopes.iter().collect();
    assert_eq!(unique.len(), scopes.len(), "scopes must be deduplicated");

    // Uncommitted seed (None) derives only committed repo/global scopes.
    let draft_scopes = pack_scopes(None, &sess, &cfg);
    assert_eq!(
        draft_scopes,
        vec![
            "global".to_owned(),
            "repo:0192f3a0-0000-7000-8000-000000000000".to_owned(),
            "repo:alpha-repo".to_owned(),
        ]
    );
}

#[test]
fn colonized_tag_scopes_validate_and_map_collision_free() {
    assert!(valid_scope("tag:team:docs"));
    assert!(valid_scope("tag:a:b:c"));
    assert!(!valid_scope("tag::docs"));
    assert!(!valid_scope("tag:team:"));
    assert!(!valid_scope("tag:team::docs"));
    assert!(!valid_scope("tag:team.:docs"));
    assert!(!valid_scope("repo:a:b"));

    let colonized = scoped::scope_filename("tag:team:docs");
    let hyphenated = scoped::scope_filename("tag:team-docs");
    assert_eq!(colonized, "tag-team~docs.md");
    assert_eq!(hyphenated, "tag-team-docs.md");
    assert_ne!(colonized, hyphenated);
    assert_eq!(scoped::scope_filename("tag:web"), "tag-web.md");
    assert_eq!(scoped::scope_filename("orchestrator"), "orchestrator.md");
}

#[test]
fn stale_pin_dropped_by_max_bytes_becomes_left_out_and_blocks_new_non_global_pin() {
    let g = graph();
    // Base config has stale (missing) global pins sized >= MIN_LIMIT (512)
    // so they fit alone, but adding the first non-global pin (which appends
    // the scoped command hint footer) pushes the block over max_bytes and
    // drops a stale-pin line.
    let stale_pins: Vec<_> = (1..=6)
        .map(|n| {
            json!({
                "id": format!("dec-01920f4d-0000-7000-8000-0000000000f{n}"),
                "by": "human:alice",
                "since": "2026-11-23",
                "permanent": true
            })
        })
        .collect();
    let base_cfg = config(json!({ "pins": stale_pins }));
    let index = fs_index(&g.0, &base_cfg);
    let sess = super::session(&base_cfg).expect("valid").expect("session");
    let alone = render(&index, &sess, today(NOON));
    assert!(alone.text.len() as u64 >= MIN_LIMIT, "{}", alone.text.len());
    assert!(alone.left_out.is_empty());
    let tight_max = alone.text.len() as u64;

    let tight_cfg = config(json!({
        "max_bytes": tight_max,
        "pins": stale_pins
    }));
    let req = PinRequest {
        id: A.into(),
        by: "orchestrator".into(),
        scope: vec!["tag:web".into()],
        permanent: true,
        ..PinRequest::default()
    };
    let err = pinned(&index, &tight_cfg, &req, today(NOON), None)
        .err()
        .expect("adding scoped hint that drops stale pin must refuse");
    assert_eq!(err.code(), Code::ContextOverLimit);

    // Also verify render_selected records dropped stale pins in left_out while
    // warnings() emits both ContextStalePin and ContextLeftOut.
    let mut sess_with_scoped = super::session(&tight_cfg).expect("valid").expect("session");
    sess_with_scoped.pins.push(Pin {
        id: A.into(),
        by: "orchestrator".into(),
        since: "2026-11-23".into(),
        until: None,
        permanent: true,
        scopes: vec!["tag:web".into()],
        priority: Priority::Normal,
    });
    let r = render(&index, &sess_with_scoped, today(NOON));
    assert!(!r.left_out.is_empty(), "dropped stale pins must be tracked");
    let warn_codes: Vec<_> = warnings(&r).into_iter().map(|d| d.code).collect();
    assert!(
        warn_codes.contains(&Code::ContextStalePin),
        "{warn_codes:?}"
    );
    assert!(warn_codes.contains(&Code::ContextLeftOut), "{warn_codes:?}");
}

#[test]
fn generated_marker_and_trusted_descriptor_walk_refuse_symlinks() {
    use std::os::fd::AsFd as _;
    assert!(scoped::is_generated_doc(
        b"<!-- mdkg:generated context -->\n# Scoped\n"
    ));
    assert!(!scoped::is_generated_doc(b"# Hand written\n"));

    let g = graph();
    let outside =
        std::env::temp_dir().join(format!("mdkg-ctx-outside-{}", mdkg_format::Uuid7::now()));
    fs::create_dir_all(&outside).expect("outside");
    fs::write(outside.join("tag-secret.md"), "secret").expect("secret");
    std::os::unix::fs::symlink(&outside, g.0.join(".mdkg/context")).expect("symlink");

    let root_fd = mdkg_git::walk::open_tree(&g.0, None).expect("open root");
    let err = mdkg_git::walk::open_dir_at(root_fd.as_fd(), Path::new(".mdkg/context"))
        .expect_err("symlinked context dir must be refused");
    assert!(matches!(err, mdkg_git::Refusal::Unreadable { .. }));
    fs::remove_dir_all(&outside).ok();
}
