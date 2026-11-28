use std::fs;

use super::*;

const A: &str = "dec-01a20f4d-000a-7000-8000-00000000000a";
const B: &str = "dec-01a20f4d-0000-7000-8000-00000000000b";
const C: &str = "dec-01a20f4d-0000-7000-8000-00000000000c";
const D: &str = "dec-01a20f4d-0000-7000-8000-00000000000d";
const E: &str = "dec-01a20f4d-0000-7000-8000-00000000000e";
const R: &str = "rule-01a20f4d-0000-7000-8000-000000000001";
const P: &str = "dec-01a20f4d-0000-7000-8000-00000000000f";
const L: &str = "rule-01a20f4d-0000-7000-8000-000000000002";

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

/// R2: accepted decisions that aren't pinned render nothing; only the
/// pins' order and lifetimes count.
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

/// R5: a missing node, an unaccepted decision and one superseded are each
/// one warning line; the successor's expiry doesn't bring D back.
#[test]
fn missing_unaccepted_and_superseded_nodes_are_stale() {
    let g = graph();
    let gone = "dec-01a20f4d-0000-7000-8000-000000000099";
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

/// R6: over the limit, whole lines are left out and counted, the text
/// (that line included) stays within it, no line is cut, and the
/// structured pins and the warning name the ones left out.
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

/// F11: the smallest limit holds the header and the count of lines left
/// out with the longest command name, and stale lines count against it
/// too.
#[test]
fn the_smallest_limit_bounds_any_render() {
    let g = graph();
    let gone = |i: usize| format!("dec-01a20f4d-0000-7000-8000-{i:012}");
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

/// F10: an expired pin isn't drawn even when its node is stale too; the
/// staleness is still recorded, for doctor.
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

/// F4: an unpin of a pin already gone changes nothing, so a retry after
/// the change committed succeeds; an ambiguous prefix is refused.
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
    let done = unpinned(&one, &unpin("dec-01a20f4d-000a")).expect("by prefix");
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
    assert!(unpinned(&two, &unpin("dec-01a20f4d-0000")).is_err());
}

#[test]
fn a_title_can_t_close_the_block() {
    assert_eq!(
        one_line("a\nb <!-- mdkg:context:end --> c"),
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
    let foreign = PinRequest {
        id: "other:dec-1".into(),
        ..req(None, true)
    };
    assert_eq!(code(foreign), Some(Code::ContextForeignPin));
}

/// R10: an id resolves only against this graph's nodes, never by title.
#[test]
fn a_pin_resolves_by_id_in_this_graph_only() {
    let g = graph();
    let config = config(json!({"pins": []}));
    let index = fs_index(&g.0, &config);
    assert_eq!(resolve(&index, "dec-01a20f4d-000a").expect("prefix").id, A);
    for foreign in ["dec-01a20f4d-0000-7000-8000-000000000099", "rule one"] {
        let e = resolve(&index, foreign).expect_err("refused");
        assert_eq!(e.code(), Code::ContextForeignPin, "{foreign}");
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

/// R7: text outside the block is kept byte for byte, a second write
/// changes nothing, and line endings follow the file.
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

/// F12: a first block keeps every byte before it: a hard break's
/// trailing spaces, and a file of whitespace alone.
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

/// F13: in a CRLF AGENTS.md the block is written in CRLF, and read back
/// as the render's LF bytes, as doctor compares it with `context show`.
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

/// D3: `config set` and `unset` reach the pins through `context`,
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
        "context.session.command",
        "projections",
        "contexts.session.pins",
    ] {
        assert!(!reaches_pins(&parts(key)), "{key}");
    }
}
