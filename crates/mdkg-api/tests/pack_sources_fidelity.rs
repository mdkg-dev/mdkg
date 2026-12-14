//! Exercise graph loading, event scope, source receipts and Markdown together.

use std::fs;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use mdkg_api::mail::PackThread;
use mdkg_api::pack::{self, Origin, PackData, PackRequest, PointerRead, SourceState, Sources};
use mdkg_api::shown::shown_body;
use mdkg_coord_sqlite::mail::Message;
use mdkg_format::fence::{FenceRecovery, FenceScanner};
use mdkg_format::source_digest::{self, Entry, Mode};
use mdkg_format::{Code, Uuid7};
use mdkg_graph::GraphError;
use mdkg_index::pack::{self as index_pack, MIN_BUDGET, Profile, SOURCE_LABEL, summary};
use serde_json::json;

const PROFILES: [Profile; 2] = [Profile::Standard, Profile::Concise];
const SEED: &str = "edd-0192f3a4-0000-7000-8000-000000000001";
const DECISION: &str = "dec-0192f3a4-0000-7000-8000-000000000002";
const OTHER: &str = "dec-0192f3a4-0000-7000-8000-000000000003";
const DRAFT: &str = "Prepare the approved draft.";
const REDACT: &str = "Redact names before publication.";
const NESTED: &str = "Review complete.\nScope confirmed.\n\
    ````markdown\n```\nInclude names.\n````\nRedact names before publication.";
const CONCISE: &str = "Review complete.\nScope confirmed.\nRedact names before publication.";
const SOURCE: &str = "````md\n```\nSample only.\n````\nKeep the audit copy.\n~~~\nUnfinished.";
const LIST_OPEN: &str = "- Example:\n  ```md\n  unfinished";
const QUOTE_OPEN: &str = "> ```md\n> unfinished";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).ok();
    }
}

impl Fixture {
    fn new() -> Self {
        // Only the scratch directory varies. All graph and message IDs are fixed.
        let dir = std::env::temp_dir().join(format!("mdkg-pack-sources-{}", Uuid7::now()));
        fs::create_dir(&dir).expect("new scratch directory");
        let graph = Self(dir.canonicalize().expect("fixture root"));
        fs::create_dir_all(graph.0.join(".mdkg/design")).expect("root project");
        fs::create_dir_all(graph.0.join("second/.mdkg/design")).expect("second project");
        let config = json!({
            "schema_version": 3, "format_version": "0.7",
            "graph_id": "0192f3a0-0000-7000-8000-000000000000",
            "workspaces": {"root": {"path": "."}, "second": {"path": "second"}}
        });
        fs::write(graph.0.join(".mdkg/config.json"), config.to_string()).expect("config");
        graph
    }

    fn draft(body: &str) -> Self {
        let graph = Self::new();
        write_node(&graph.0, SEED, "", body);
        graph.decision(NESTED);
        graph
    }

    fn decision(&self, body: &str) {
        let fields = format!("status: accepted\nrefs: [{SEED}]\n");
        write_node(&self.0, DECISION, &fields, body);
    }

    fn build(&self, req: &PackRequest, pins: Option<&str>) -> Result<PackData, GraphError> {
        let report = pack::build(
            &Sources {
                root: &self.0,
                top: &self.0,
                session_context: &|_| Ok(pins.map(str::to_owned)),
                effective: &|_| Vec::new(),
                ledger: &|| mdkg_api::requirements::Ledger::open(&self.0, None),
                thread: &|id, _| Ok(thread(id)),
                read_only: true,
                sync_tip: &|| None,
            },
            req,
        )?;
        let data = report.data.expect("pack data");
        assert_eq!(data.profile.as_str(), req.profile);
        assert_eq!(data.budget, req.budget);
        assert_eq!(data.tokens, data.markdown.len().div_ceil(4));
        assert!(data.tokens <= req.budget);
        Ok(data)
    }

    fn pack(&self, id: &str, profile: Profile, budget: usize) -> PackData {
        let mut req = PackRequest::of_node(id, budget);
        req.profile = profile.as_str().into();
        self.build(&req, None).expect("node pack")
    }

    fn message(&self, id: &str, profile: Profile, budget: usize) -> PackData {
        let req = PackRequest {
            node: None,
            for_message: Some(id.into()),
            profile: profile.as_str().into(),
            ..PackRequest::of_node(SEED, budget)
        };
        self.build(&req, None).expect("message pack")
    }
}

fn write_node(root: &Path, id: &str, fields: &str, body: &str) {
    let (kind, _) = id.split_once('-').expect("node type");
    let text = format!(
        "---\nid: {id}\ntype: {kind}\ntitle: Review\n\
         created: 2026-11-15T00:00:00.000Z\nupdated: 2026-11-15T00:00:00.000Z\n\
         {fields}---\n{body}\n"
    );
    fs::write(root.join(format!(".mdkg/design/{id}.md")), text).expect("node");
}

fn assert_nodes(data: &PackData, expected: &[(&str, &str)]) {
    assert_eq!(data.omitted, 0);
    assert_eq!(data.nodes.len(), expected.len());
    for (node, (workspace, id)) in data.nodes.iter().zip(expected) {
        assert_eq!(node.qid, format!("{workspace}:{id}"));
        assert!(!node.cut);
        assert!(data.markdown.contains(&format!("\n- {id}\n")));
        assert!(data.markdown.contains(&format!("\n## {id}\n")));
    }
}

/// Compare only the body under this full heading. A reference in the header,
/// a message or another node cannot stand in for the decision.
fn body<'a>(data: &'a PackData, id: &str) -> &'a str {
    let heading = format!("\n---\n\n## {id}\n");
    let (before, rest) = data.markdown.split_once(&heading).expect("node section");
    let recovery = FenceScanner::scan(before).recovery();
    assert_eq!(recovery, FenceRecovery::Closed);
    let section = rest.split("\n---\n\n").next().expect("section");
    let (_, text) = section.split_once("\n\n").expect("body after card");
    text.trim_end()
}

/// Check the actual Markdown boundaries. Merely finding the words would
/// also succeed if the next decision had become part of an example.
fn visible_lines(data: &PackData) -> Vec<&str> {
    let mut scanner = FenceScanner::default();
    let visible: Vec<_> = scanner.prose(&data.markdown).collect();
    assert_eq!(scanner.recovery(), FenceRecovery::Closed);
    let heading = format!("## {DECISION}");
    let boundary = ["---", "", heading.as_str()];
    assert!(visible.windows(3).any(|lines| lines == boundary));
    assert!(visible.contains(&REDACT));
    visible
}

fn assert_decision(data: &PackData) {
    assert_nodes(data, &[("root", SEED), ("root", DECISION)]);
    let decision = body(data, DECISION);
    assert!(decision.lines().any(|line| line == REDACT));
    if data.profile == Profile::Standard {
        assert_eq!(decision, NESTED);
    } else {
        assert_eq!(decision, CONCISE);
        assert!(!data.markdown.contains("Include names."));
    }
}

#[test]
fn non_seed_decision_keeps_the_operative_clause() {
    let graph = Fixture::draft(DRAFT);
    for profile in PROFILES {
        let data = graph.pack(SEED, profile, 8_000);
        assert_eq!(body(&data, SEED), DRAFT);
        assert_decision(&data);
    }
}

#[test]
fn open_seed_fence_ends_before_the_decision() {
    let seed = "Notes\n````md\n```\nUnfinished example.";
    let graph = Fixture::draft(seed);
    for profile in PROFILES {
        let data = graph.pack(SEED, profile, 8_000);
        assert_eq!(body(&data, SEED), format!("{seed}\n````"));
        assert_decision(&data);
    }
}

#[test]
fn depth_limit_keeps_next_decision_visible() {
    let prefix = "> ".repeat(65);
    let seed = format!("{prefix}```md\n{prefix}unfinished");
    let recovery = FenceScanner::scan(&seed).recovery();
    assert_eq!(recovery, FenceRecovery::DepthLimitExceeded);
    let graph = Fixture::draft(&seed);
    let (pointer, receipt) = pointer_fixture(&seed);
    for profile in PROFILES {
        let data = graph.pack(SEED, profile, 8_000);
        assert_decision(&data);
        let isolated = format!("````text\n{seed}\n````");
        assert_eq!(body(&data, SEED), isolated);
        let visible = visible_lines(&data);
        assert!(!visible.iter().any(|line| line.contains("unfinished")));

        // Indeterminate nesting puts the source first, without inventing
        // a closing line for the original example.
        let data = pointer.pack(SEED, profile, 8_000);
        assert_decision(&data);
        assert_eq!(data.sources[0].pointer_read(), receipt);
        let rendered = body(&data, SEED);
        assert!(rendered.starts_with("### Source text\n"));
        assert!(rendered.ends_with(&isolated));
        let visible = visible_lines(&data);
        assert!(visible.iter().any(|line| line.starts_with(SOURCE_LABEL)));

        // A handover or a later reply can follow even the terminal node.
        let mut req = PackRequest::of_node(SEED, 8_000);
        req.profile = profile.as_str().into();
        req.max_nodes = 1;
        let last = pointer.build(&req, None).expect("terminal pointer");
        let rendered = body(&last, SEED);
        assert!(rendered.starts_with("### Source text\n"));
        assert!(rendered.ends_with(&format!("\n\n{isolated}")));
        assert!(last.markdown.ends_with("\n````\n"));
    }
}

#[test]
fn depth_keeps_prose() {
    let deep = format!("{}```md\nunfinished", "> ".repeat(65));
    let graph = Fixture::draft(&format!("{LIST_OPEN}\n{deep}"));
    graph.decision(&format!("{REDACT}\n{deep}"));
    for profile in PROFILES {
        let data = graph.pack(SEED, profile, 8_000);
        assert_nodes(&data, &[("root", SEED), ("root", DECISION)]);
        let isolated = format!("````text\n{deep}\n````");
        let seed = format!("{LIST_OPEN}\n  ```\n\n{isolated}");
        assert_eq!(body(&data, SEED), seed);
        let decision = match profile {
            Profile::Standard => format!("{REDACT}\n\n{isolated}"),
            _ => format!("{REDACT}\n…"),
        };
        assert_eq!(body(&data, DECISION), decision);
        assert!(!visible_lines(&data).contains(&"unfinished"));
    }
}

#[test]
fn cut_seed_keeps_next_decision_visible() {
    // The first oversized line leaves space for the next node when the
    // renderer backs up to the previous line break inside the example.
    let start = "Draft\n````md\n```\nExample line.";
    let long = "x".repeat(4_096);
    let graph = Fixture::draft(&format!("{start}\n{long}\n````\nOmitted tail."));
    let budget = 512;
    for profile in PROFILES {
        let data = graph.pack(SEED, profile, budget);
        assert!(data.tokens <= budget);
        assert_eq!(data.omitted, 0);
        assert_eq!(data.nodes.len(), 2);
        assert_eq!(data.nodes[0].qid, format!("root:{SEED}"));
        assert!(data.nodes[0].cut);
        assert_eq!(data.nodes[1].qid, format!("root:{DECISION}"));
        assert!(!data.nodes[1].cut);
        let expected = format!("{start}\n````\n…(cut to fit the budget)");
        assert_eq!(body(&data, SEED), expected);
        assert!(!data.markdown.contains("Omitted tail."));
        let visible = visible_lines(&data);
        assert!(visible.contains(&"…(cut to fit the budget)"));
        assert!(!visible.contains(&"Example line."));
        let full = profile == Profile::Standard;
        let decision = if full { NESTED } else { CONCISE };
        assert_eq!(body(&data, DECISION), decision);
    }
}

#[test]
fn displayed_cuts() {
    let long = "x".repeat(4_096);
    let expected = "Draft\n````md\n```\nExample.\n````\n…(cut to fit the budget)";
    for eol in ["\r\n", "\r"] {
        let text = ["Draft", "````md", "```", "Example.", &long, "````"].join(eol);
        let graph = Fixture::draft(&text);
        // The file reader already folds CRLF. Exercise raw in-memory node
        // bytes at the index entry point as well as the complete API path.
        let config = mdkg_graph::config::load(&graph.0).expect("config");
        let mut index = mdkg_graph::index::build(&graph.0, &config).expect("index");
        let seed = index.nodes.iter_mut().find(|n| n.id == SEED);
        seed.expect("seed").body = text;
        let ranked = index_pack::rank(&index, &[(format!("root:{SEED}"), 1.0)]);
        for profile in PROFILES {
            let data = graph.pack(SEED, profile, 512);
            assert!(data.nodes[0].cut);
            let opts = index_pack::Options {
                profile,
                budget: 512,
                max_nodes: 2,
            };
            let (raw, _) = index_pack::build_with_sources(&index, &ranked, opts, None, &|_| None);
            assert_eq!(raw.markdown, data.markdown);
            let shown = shown_body(&data.markdown);
            assert_eq!(shown, data.markdown);
            let boundary = format!("\n\n{expected}\n\n---\n\n## {DECISION}\n");
            assert!(shown.contains(&boundary), "{shown}");
            assert!(visible_lines(&data).contains(&"…(cut to fit the budget)"));

            let id = if eol == "\r" { "cr" } else { "crlf" };
            let event = graph.message(id, profile, 512);
            assert!(event.message.as_ref().expect("thread").cut);
            let shown = shown_body(&event.markdown);
            let boundary = format!("\n\n{expected}\n---\n\n## {SEED}\n");
            assert!(shown.contains(&boundary), "{shown}");
            assert!(visible_lines(&event).contains(&"…(cut to fit the budget)"));
        }
    }
}

#[test]
fn displayed_sections() {
    for eol in ["\r", "\r\n"] {
        let seed = ["Notes", "```md", "Unfinished example."].join(eol);
        let graph = Fixture::draft(&seed);
        graph.decision(&NESTED.replace('\n', eol));
        let pins = ["Pins", "~~~", "Example.", ""].join(eol);
        for profile in PROFILES {
            let mut req = PackRequest::of_node(SEED, 8_000);
            req.profile = profile.as_str().into();
            let data = graph.build(&req, Some(&pins)).expect("pinned");
            let shown = shown_body(&data.markdown);
            assert_eq!(shown, data.markdown);
            assert!(!shown.contains('\r'));
            let pin_end = format!("Pins\n~~~\nExample.\n~~~\n---\n\n## {SEED}\n");
            assert!(shown.contains(&pin_end));
            let seed_end = "Notes\n```md\nUnfinished example.\n```";
            assert!(shown.contains(&format!("{seed_end}\n\n---\n\n## {DECISION}\n")));
            assert_decision(&data);
        }
    }
}

fn check_summary(input: &str, expected: &str) {
    assert_eq!(summary(input), expected);
    let graph = Fixture::new();
    write_node(&graph.0, SEED, "", DRAFT);
    graph.decision(input);
    for profile in PROFILES {
        let data = graph.pack(SEED, profile, 8_000);
        assert_nodes(&data, &[("root", SEED), ("root", DECISION)]);
        let full = profile == Profile::Standard;
        let decision = if full { input } else { expected };
        assert_eq!(body(&data, DECISION), decision);
        let recovery = FenceScanner::scan(&data.markdown).recovery();
        assert_eq!(recovery, FenceRecovery::Closed);
    }
}

#[test]
fn list_marker_fence() {
    check_summary(
        "- ```md\n  Include names.\n  ```\n  Redact names before publication.",
        "  Redact names before publication.",
    );
}

#[test]
fn indented_code_stays_indented() {
    let code = "    ```md\n    not a fence";
    check_summary(code, code);
}

#[test]
fn summary_breaks_stale_lists() {
    check_summary(
        "- item\n```\nx\n```\n     ~~~\n  Redact names.",
        "- item\n\n<!-- -->\n\n     ~~~\n  Redact names.",
    );
}

#[test]
fn html_boundaries() {
    let graph = Fixture::draft(DRAFT);
    for (open, close) in [
        ("<!-- draft", "-->"),
        ("<?draft", "?>"),
        ("<!DOCTYPE draft", ">"),
        ("<![CDATA[draft", "]]>"),
        ("   <ScRiPt type='text/plain'>", "</script>"),
        ("<pre>", "</PRE>"),
        ("<style", "</style>"),
        ("<textarea>", "</textarea>"),
    ] {
        let raw = format!("Notes\n{open}\nunfinished");
        write_node(&graph.0, SEED, "", &raw);
        for profile in PROFILES {
            let data = graph.pack(SEED, profile, 8_000);
            let expected = format!("Notes\n\n```text\n{open}\nunfinished\n```");
            assert_eq!(body(&data, SEED), expected);
            let boundary = format!("{expected}\n\n---\n\n## {DECISION}\n");
            assert!(shown_body(&data.markdown).contains(&boundary));
            assert_decision(&data);
        }
        let complete = format!("{raw}\n{close}\n{REDACT}");
        write_node(&graph.0, SEED, "", &complete);
        let data = graph.pack(SEED, Profile::Standard, 8_000);
        assert_eq!(body(&data, SEED), complete);
    }
    let examples = "```md\n<!-- draft\n```\n<prelude>\n    <?literal";
    write_node(&graph.0, SEED, "", examples);
    let data = graph.pack(SEED, Profile::Standard, 8_000);
    assert_eq!(body(&data, SEED), examples);

    // A complete comment can lose its terminator during a budget cut.
    let comment = format!("Notes\n<!-- draft\n{}\n-->", "x".repeat(4_096));
    write_node(&graph.0, SEED, "", &comment);
    let data = graph.pack(SEED, Profile::Standard, 512);
    assert!(data.nodes[0].cut);
    let expected = "Notes\n\n```text\n<!-- draft\n```\n…(cut to fit the budget)";
    assert_eq!(body(&data, SEED), expected);
    assert!(!visible_lines(&data).contains(&"<!-- draft"));
}

#[test]
fn turn_boundaries() {
    let long = "x".repeat(4_096);
    let input = format!(
        "## Goal\nDraft\n````md\n```\nExample.\n{long}\n````\n## Limits\n{REDACT}\n\
         ## Friction\n> ~~~\n> unfinished"
    );
    for eol in ["\r", "\r\n"] {
        let graph = Fixture::draft(&input.replace('\n', eol));
        let data = graph.pack(SEED, Profile::Turn, 512);
        assert!(data.nodes[0].cut);
        let start = format!(
            "# Turn contract\n\n## Goal\nroot:{SEED}\n\
             Draft\n````md\n```\nExample.\n"
        );
        let end = format!(
            "\n````\n…\n\n## EARS requirements\nUndeclared\n\n\
             ## Out of scope\nUndeclared\n\n## Done when\nUndeclared\n\n\
             ## Limits\n{REDACT}\n\n## Friction\n> ~~~\n> unfinished\n> ~~~\n\n"
        );
        let kept = "x".repeat(2_048 - start.len() - end.len());
        assert_eq!(shown_body(&data.markdown), format!("{start}{kept}{end}"));
    }
}

#[test]
fn container_boundaries() {
    check_summary("-\tItem\n    ```md\n    secret\n    ```", "-\tItem");
    check_summary(
        "- Outer\n  - Inner\n    ```md\n    secret\n  Operative clause.",
        "- Outer\n  - Inner\n  Operative clause.",
    );
    check_summary(
        "> ```md\n> ...\n> ```\n> Operative clause.",
        "> Operative clause.",
    );
}

fn thread(id: &str) -> PackThread {
    let text = match id {
        "list" => LIST_OPEN.to_string(),
        "quote" => QUOTE_OPEN.to_string(),
        "reply" => "See:\r```md\runfinished".to_string(),
        "deep" => format!("Intro\r\n{}~~~\r\nunfinished", "> ".repeat(65)),
        "cr" | "crlf" => {
            let eol = if id == "cr" { "\r" } else { "\r\n" };
            let long = "x".repeat(4_096);
            ["Draft", "````md", "```", "Example.", &long, "````"].join(eol)
        }
        _ => {
            // A tight pack cuts between these matching fences.
            let lines = "x\n".repeat(900);
            format!("Start of example.\n~~~~md\n{lines}~~~~\nThread end.")
        }
    };
    let parts = json!([{"kind": "text", "text": text}]);
    let cut = id == "bounded";
    let message = Message {
        seq: 1,
        message_id: id.into(),
        context_id: "review".into(),
        kind: "note".into(),
        sender: "human:person".into(),
        via: None,
        room: None,
        reference_ids: Vec::new(),
        digest: String::new(),
        size: parts.to_string().len() as u64,
        parts: Some(parts),
        retention: "keep".into(),
        sent_ms: 0,
        deliveries: Vec::new(),
        decision: None,
        nodes: vec![SEED.into()],
    };
    let mut thread = PackThread {
        context_id: message.context_id.clone(),
        nodes: message.nodes.clone(),
        messages: vec![message],
        total: 1 + usize::from(cut),
        cut,
    };
    if matches!(id, "reply" | "deep") {
        let parts = json!([{"kind": "text", "text": "Publish the redacted draft."}]);
        let reply = Message {
            seq: 2,
            message_id: "answer".into(),
            reference_ids: vec![id.into()],
            size: parts.to_string().len() as u64,
            parts: Some(parts),
            ..thread.messages[0].clone()
        };
        thread.messages.push(reply);
        thread.total += 1;
    }
    thread
}

#[test]
fn reply_boundaries() {
    let graph = Fixture::draft(DRAFT);
    let open = "See:\n```md\nunfinished\n```";
    let deep = format!("Intro\n\n```text\n{}~~~\nunfinished\n```", "> ".repeat(65));
    for (id, first) in [("reply", open), ("deep", deep.as_str())] {
        for profile in PROFILES {
            let data = graph.message(id, profile, 8_000);
            let meta = data.message.as_ref().expect("thread");
            assert_eq!(meta.messages, 2);
            assert!(!meta.cut);
            let expected = format!(
                "{first}\n\n### #2 answer\nkind: note\nfrom: human:person\nreplies-to: {id}\n\n\
                 Publish the redacted draft.\n\n---\n\n## {SEED}\n"
            );
            assert!(shown_body(&data.markdown).contains(&expected));
            let visible = visible_lines(&data);
            assert!(visible.contains(&"### #2 answer"));
            assert!(visible.contains(&"Publish the redacted draft."));
            assert_decision(&data);
        }
    }
}

#[test]
fn message_scope_and_cut_preserve_the_decision() {
    let graph = Fixture::draft(DRAFT);
    let fields = format!("status: proposed\nrefs: [{SEED}]\n");
    write_node(&graph.0, OTHER, &fields, "Outside the event.");
    for profile in PROFILES {
        // The proposal is reachable in ordinary ranking. Only the accepted
        // decision belongs with the thread's explicitly bound seed.
        let ordinary = graph.pack(SEED, profile, 8_000);
        assert_eq!(body(&ordinary, OTHER), "Outside the event.");
        for (id, budget, count, cut) in [
            ("trigger", 8_000, 1, false),
            ("trigger", 512, 1, true),
            ("bounded", 8_000, 2, true),
        ] {
            let data = graph.message(id, profile, budget);
            let meta = data.message.as_ref().expect("message context");
            assert_eq!(meta.id, id);
            assert_eq!(meta.context_id, "review");
            assert_eq!(meta.messages, count);
            assert_eq!(meta.cut, cut);
            let context = data.markdown.split("\n---\n\n").nth(1).expect("thread");
            assert!(context.len() <= budget * 2);
            assert!(context.contains("Start of example.\n~~~~md\n"));
            assert_eq!(context.contains("Thread end."), budget == 8_000);
            let marked = context.contains("…(cut to fit the budget)");
            assert_eq!(marked, budget == 512);
            assert!(!data.markdown.contains(OTHER));
            assert!(!data.markdown.contains("Outside the event."));
            assert_eq!(body(&data, SEED), DRAFT);
            assert_decision(&data);
        }
    }
}

fn pointer_fixture(seed: &str) -> (Fixture, PointerRead) {
    let graph = Fixture::new();
    graph.decision(NESTED);
    // A real checkout with an unborn branch and a worktree-only source.
    let dir = fs::File::open(&graph.0).expect("checkout");
    mdkg_git::commit::fresh::init(&graph.0, dir.as_fd()).expect("init");
    fs::write(graph.0.join("guide.md"), SOURCE).expect("source");
    let entry = Entry::of(Vec::new(), Mode::Regular, SOURCE.as_bytes());
    let digest = source_digest::digest(&[entry]).expect("digest");
    let fields = format!(
        "x-mdkg.source.name: .\nx-mdkg.source.path: guide.md\nx-mdkg.source.digest: {digest}\n"
    );
    write_node(&graph.0, SEED, &fields, seed);
    let receipt = PointerRead {
        pointer_id: format!("root:{SEED}"),
        origin: Some(Origin::SourceUntrusted),
        commit: None,
        path: Some("guide.md".into()),
        digest: Some(digest.to_string()),
        state: SourceState::Ok,
        worktree_dirty: Some(true),
    };
    (graph, receipt)
}

#[test]
fn container_closers_protect_sources() {
    let list = ("list", LIST_OPEN, "  ```");
    let quote = ("quote", QUOTE_OPEN, "> ```");
    for (id, open, closer) in [list, quote] {
        let (graph, receipt) = pointer_fixture(open);
        let closed = format!("{open}\n{closer}");
        for profile in PROFILES {
            // Both the thread and the pointer body end inside a container.
            let data = graph.message(id, profile, 8_000);
            assert_decision(&data);
            let boundary = format!("{closed}\n\n---\n\n## {SEED}\n");
            assert!(data.markdown.contains(&boundary));
            let pointer = body(&data, SEED);
            let label = format!("{closed}\n\n### Source text\n\n{SOURCE_LABEL}");
            assert!(pointer.starts_with(&label));
            assert!(pointer.ends_with(&format!("\n`````text\n{SOURCE}\n`````")));
            assert_eq!(data.sources.len(), 1);
            assert_eq!(data.sources[0].pointer_read(), receipt);
            assert_eq!(data.sources[0].untrusted_text.as_deref(), Some(SOURCE));
            let visible = visible_lines(&data);
            assert!(visible.contains(&"### Source text"));
            assert!(visible.iter().any(|line| line.starts_with(SOURCE_LABEL)));
            // The excerpt belongs only to its own labelled data fence.
            assert!(!visible.contains(&"Keep the audit copy."));
        }
    }
}

#[test]
fn source_fences_and_pointer_receipts_survive_budgeting() {
    let (graph, receipt) = pointer_fixture(DRAFT);
    for profile in PROFILES {
        let data = graph.pack(SEED, profile, 8_000);
        assert_decision(&data);
        assert!(data.omitted_pointer_reads.is_empty());
        assert_eq!(data.sources.len(), 1);
        let source = &data.sources[0];
        assert_eq!(source.qid, receipt.pointer_id);
        assert_eq!(source.pointer_read(), receipt);
        assert_eq!(source.name.as_deref(), Some("."));
        assert_eq!(source.lines, Some([1, 7]));
        assert_eq!(source.total_lines, Some(7));
        assert!(!source.cut);
        assert_eq!(source.untrusted_text.as_deref(), Some(SOURCE));
        let pointer = body(&data, SEED);
        assert!(pointer.contains(SOURCE_LABEL));
        assert!(pointer.ends_with(&format!("\n`````text\n{SOURCE}\n`````")));

        // As a neighbour the pointer keeps its receipt in both profiles.
        // Only Standard includes its text when it is not the seed.
        let reversed = graph.pack(DECISION, profile, 8_000);
        assert_nodes(&reversed, &[("root", DECISION), ("root", SEED)]);
        assert_eq!(reversed.sources.len(), 1);
        let source = &reversed.sources[0];
        assert_eq!(source.pointer_read(), receipt);
        let shown = profile == Profile::Standard;
        assert_eq!(source.untrusted_text.as_deref(), shown.then_some(SOURCE));
        assert_eq!(body(&reversed, SEED).contains(SOURCE), shown);
        assert!(reversed.omitted_pointer_reads.is_empty());

        // Now even the pointer's card cannot fit.
        let tight = graph.pack(DECISION, profile, MIN_BUDGET);
        assert_eq!(tight.nodes.len(), 1);
        assert_eq!(tight.nodes[0].qid, format!("root:{DECISION}"));
        assert!(tight.nodes[0].cut);
        assert_eq!(tight.omitted, 1);
        assert!(tight.sources.is_empty());
        assert_eq!(tight.omitted_pointer_reads.len(), 1);
        assert_eq!(tight.omitted_pointer_reads[0], receipt);
        assert!(!tight.markdown.contains("Keep the audit copy."));
    }
}

#[test]
fn second_project_mutation_changes_the_body_under_the_same_id() {
    let graph = Fixture::new();
    let fields = format!("status: accepted\nrelates: [{OTHER}]\n");
    write_node(&graph.0, DECISION, &fields, "Prepare the public report.");
    let second = graph.0.join("second");
    let changed = "Remove dates before publication.";
    let revised = NESTED.replace(REDACT, changed);
    for profile in PROFILES {
        write_node(&second, OTHER, "status: accepted\n", NESTED);
        let before = graph.pack(DECISION, profile, 8_000);
        // Withhold the revision until after the first read. Only the clause
        // changes. A comparison of node IDs would accept a stale pack.
        write_node(&second, OTHER, "status: accepted\n", &revised);
        let after = graph.pack(DECISION, profile, 8_000);
        for data in [&before, &after] {
            assert_nodes(data, &[("root", DECISION), ("second", OTHER)]);
            assert_eq!(body(data, DECISION), "Prepare the public report.");
        }
        let original = body(&before, OTHER);
        let updated = body(&after, OTHER);
        if profile == Profile::Standard {
            assert_eq!(original, NESTED);
            assert_eq!(updated, revised);
        } else {
            assert_eq!(original, CONCISE);
            assert_eq!(updated, CONCISE.replace(REDACT, changed));
        }
        assert_ne!(original, updated);
        assert!(!before.markdown.contains(changed));
        assert!(!after.markdown.contains(REDACT));
    }
}

#[test]
fn pins_must_fit_with_closer() {
    let graph = Fixture::draft(DRAFT);
    let mut req = PackRequest::of_node(SEED, 512);
    let cap = req.budget * 2;
    for profile in PROFILES {
        req.profile = profile.as_str().into();
        for (tail, closer) in [("", "\n  ```"), ("\n", "  ```")] {
            let pins = |len: usize| {
                let padding = "p".repeat(len - LIST_OPEN.len() - tail.len());
                format!("{LIST_OPEN}{padding}{tail}")
            };
            // Exact fit after recovery keeps every original byte.
            let exact = cap - closer.len();
            let text = pins(exact);
            let data = graph.build(&req, Some(&text)).expect("exact fit");
            let shown = data.markdown.split("\n---\n\n").nth(1).expect("pins");
            assert_eq!(shown, format!("{text}{closer}"));
            assert_eq!(shown.len(), cap);
            assert_decision(&data);

            // All these raw pins fit, including the one exactly at the cap.
            // Even one extra byte for recovery must refuse the whole pack.
            for len in exact + 1..=cap {
                let error = graph.build(&req, Some(&pins(len))).expect_err("pins");
                assert_eq!(error.diagnostic.code, Code::UsageBadLimit);
                assert!(error.diagnostic.message.contains("matching session pins"));
            }
        }
    }
}

#[test]
fn refuses_oversized_pins_and_a_seed_that_cannot_fit() {
    let graph = Fixture::draft(DRAFT);
    for profile in PROFILES {
        let mut req = PackRequest::of_node(SEED, MIN_BUDGET);
        req.profile = profile.as_str().into();
        // Pins may occupy half of the budget. At the minimum even the full
        // seed ID in the header cannot fit beside that much context.
        let pins = "p".repeat(MIN_BUDGET * 2);
        let seed = graph.build(&req, Some(&pins)).expect_err("seed");
        assert_eq!(seed.diagnostic.code, Code::UsageBadLimit);
        assert!(seed.diagnostic.message.contains(SEED));

        let oversized = format!("{pins}p");
        let error = graph.build(&req, Some(&oversized)).expect_err("pins");
        assert_eq!(error.diagnostic.code, Code::UsageBadLimit);
        assert!(error.diagnostic.message.contains("matching session pins"));
    }
}
