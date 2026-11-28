//! [`CliMail`] against a stub of the M1 CLI (`tests/fixtures/fake-mdkg.sh`):
//! the command lines it builds, the envelopes it parses and the exit codes
//! it maps.

use std::fs;
use std::path::{Path, PathBuf};

use mdkg_run::CliMail;
use mdkg_run::mail::LauncherMail;
use mdkg_session::ErrorKind;
use mdkg_session::mail::{Import, Mail};

fn setup(name: &str) -> (PathBuf, CliMail) {
    // A short root, so the store's doorbell socket fits `sun_path` and waits
    // are armed, as with a repository's own store.
    let _ = name;
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from("/tmp").join(format!("mcm-{}", &id[20..]));
    fs::create_dir_all(&root).expect("root");
    let mail = CliMail {
        program: Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake-mdkg.sh"),
        root: root.clone(),
        launcher: "launcher".into(),
        holder: "launcher@run-1".into(),
        trusted_common: Some(root.join("common")),
        trusted_worktree: Some(root.join("top")),
        receipts: None,
        receipt_transport_overridden: false,
        wake_kinds: None,
        // These tests are of the CLI contract: every look a CLI child.
        in_process_looks: false,
        wake_safety_poll: None,
    };
    (root, mail)
}

fn log(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("fake.log"))
        .unwrap_or_default()
        .lines()
        .map(String::from)
        .collect()
}

#[test]
fn receipt_transport_override_refuses_before_the_installed_callback() {
    let (root, mut mail) = setup("receipt-override");
    mail.receipt_transport_overridden = true;
    mail.receipts = Some(mdkg_run::mail::ReceiptCallbacks {
        review_import: |_, _| panic!("must not bypass overridden transport"),
        baseline: |_| panic!("must not bypass overridden transport"),
        activity: |_, _, _| panic!("must not bypass overridden transport"),
        deliver: |_, _| panic!("must not bypass overridden transport"),
        fault: |_, _| panic!("must not bypass overridden transport"),
        clear: |_, _, _| panic!("must not bypass overridden transport"),
        clears: |_, _, _| panic!("must not bypass overridden transport"),
        sent: |_, _, _, _| panic!("must not bypass overridden transport"),
    });
    let error = mail
        .receipt_send(&mdkg_session::mail::Receipt {
            id: "unused",
            agent: "worker",
            to: "orchestrator",
            body: "receipt",
        })
        .unwrap_err();
    assert_eq!(
        error.message,
        "receipt delivery refused: MDKG_RUN_MDKG overrides the mail transport"
    );
    assert!(mail.receipt_baseline().is_err());
    assert!(
        mail.attest_review_import(&mdkg_session::mail::ReviewImport {
            reviewer: "reviewer",
            turn: "turn",
            message: "message",
            requests: &[],
            file: &root.join("reply"),
        })
        .is_err()
    );
    let fault = mdkg_run::fault::Fault::new(
        "worker",
        "run.agent_failed",
        "turn",
        vec!["orchestrator".into()],
        mdkg_run::fault::CLEARS_TURN,
        "none".into(),
    );
    assert!(mail.fault_send(&fault).is_err());
    assert!(
        mail.fault_clear("worker", mdkg_run::fault::CLEARS_TURN)
            .is_err()
    );
    assert!(mail.fault_clears("worker", "run.not_logged_in").is_err());
    assert!(log(&root).is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn every_call_names_the_trusted_common_dir_and_worktree() {
    let (root, mut mail) = setup("trusted");
    mail.inbox("agent", 5).expect("inbox");
    let seen = fs::read_to_string(root.join("trusted.log")).expect("log");
    assert_eq!(seen.trim(), root.join("common").display().to_string());
    let seen = fs::read_to_string(root.join("trusted-worktree.log")).expect("log");
    assert_eq!(seen.trim(), root.join("top").display().to_string());
}

#[test]
fn inbox_reads_as_the_agent_and_parses_the_contract() {
    let (root, mut mail) = setup("inbox");
    let inbox = mail.inbox("lane", 20).expect("inbox");
    assert_eq!(inbox.cursor, Some(5));
    assert_eq!(inbox.messages[0].message_id, "m1");
    assert_eq!(
        log(&root),
        [format!(
            "--root {} --as=lane msg inbox --lease-requests --limit 20 --json",
            root.display()
        )]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn import_uses_equals_flags_and_puts_the_file_after_a_separator() {
    let (root, mut mail) = setup("import");
    let id = mail
        .import(&Import {
            kind: "findings",
            from: "codex:pr1",
            reply_to: "-looks-like-a-flag",
            to: "orchestrator",
            room: None,
            context: Some("room:review"),
            file: Path::new("/tmp/reply"),
        })
        .expect("import");
    assert_eq!(id, "import:abc");
    assert_eq!(
        log(&root),
        [format!(
            "--root {} --as=launcher msg import --kind=findings --from=codex:pr1 \
             --reply-to=-looks-like-a-flag --to=orchestrator --context=room:review --json -- /tmp/reply",
            root.display()
        )]
    );
    let e = mail
        .import(&Import {
            kind: "note",
            from: "a",
            reply_to: "m1",
            to: "x,role:orchestrator",
            room: None,
            context: None,
            file: Path::new("/tmp/reply"),
        })
        .expect_err("comma");
    assert_eq!(e.code, "run.mail_failed");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_room_reply_goes_into_the_room_and_the_lease_is_held_per_process() {
    let (root, mut mail) = setup("room");
    mail.import(&Import {
        kind: "note",
        from: "lane",
        reply_to: "m1",
        to: "b",
        room: Some("review"),
        context: None,
        file: Path::new("/tmp/reply"),
    })
    .expect("import");
    mail.claim("run:lane").expect("claim");
    let log = log(&root);
    assert!(log[0].contains(" --room=review ") && !log[0].contains("--to="));
    assert!(log[1].contains("--as=launcher@run-1 claim run:lane"));
    let other = CliMail::new(PathBuf::from("x"), root.clone(), "launcher".into());
    let again = CliMail::new(PathBuf::from("x"), root.clone(), "launcher".into());
    assert!(other.holder.starts_with("launcher@run-") && other.holder != again.holder);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ack_ids_come_after_a_separator() {
    let (root, mut mail) = setup("ack");
    mail.ack("lane", &["-m1".into()], "replied x").expect("ack");
    assert_eq!(
        log(&root),
        [format!(
            "--root {} --as=lane msg ack --outcome=replied x --json -- -m1",
            root.display()
        )]
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn wake_kinds_filter_transport_waits_without_filtering_delivery_reads() {
    let (root, mut mail) = setup("wake-kinds");
    mail.wake_kinds = Some(vec!["question".into(), "note".into()]);
    mail.wait("lane", Some(3), 1).expect("wait");
    mail.wait_digest("lane", Some(3), 1).expect("digest wait");
    mail.wait_headers("lane", Some(3), 1).expect("header wait");
    mail.headers("lane", Some(3), 10).expect("headers");
    mail.inbox("lane", 10).expect("delivery");
    let calls = log(&root);
    for call in &calls[..4] {
        assert!(call.contains("--kind=question,note"), "{call}");
        assert!(!call.contains("--channel-kind"), "{call}");
    }
    assert!(
        !calls[4].contains("--kind"),
        "deferred mail is delivered too"
    );
    mail.wake_kinds = Some(vec![]);
    mail.wait("lane", Some(5), 1)
        .expect("empty filter still blocks on events");
    assert!(
        log(&root)
            .last()
            .unwrap()
            .contains("msg wait --no-mark --timeout 0")
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_wait_timeout_is_none_and_a_held_claim_is_a_conflict() {
    let (root, mut mail) = setup("codes");
    assert!(mail.wait("lane", Some(3), 1).expect("wait").is_some());
    let call = &log(&root)[0];
    assert!(
        call.contains("msg wait --no-mark --timeout 0 --channel-kind=")
            && call.contains(" --after 3"),
        "{call}"
    );
    fs::write(root.join("fake-wait"), "").expect("w");
    assert_eq!(mail.wait("lane", None, 1).expect("timeout"), None);
    fs::write(root.join("fake-claim"), "").expect("w");
    let e = mail.claim("run:lane").expect_err("held");
    assert_eq!(
        (e.kind, e.code.as_str()),
        (ErrorKind::Conflict, "coord.lease_held")
    );
    assert_eq!(e.hint.as_deref(), Some("pick other work"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn output_that_isnt_the_contract_is_a_mail_failure() {
    let (root, mut mail) = setup("garbage");
    mail.program = PathBuf::from("/bin/echo");
    let e = mail.release("run:lane").expect_err("not json");
    assert_eq!(e.code, "run.mail_failed");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn digest_reads_without_marking_and_marks_only_the_given_body() {
    let (root, mut mail) = setup("digest-mark");
    let page = mail
        .digest_inbox_after("lane", Some(2), 20)
        .expect("no mark");
    let mut m = page.messages[0].clone();
    m.digest = "sha256:0123".into();
    mail.mark_digest_shown("lane", &[m]).expect("mark");
    let calls = log(&root);
    assert!(
        calls[0].contains("msg inbox --no-mark --limit 20 --after 2"),
        "{:?}",
        calls
    );
    assert!(
        calls[1].contains("msg inbox --mark-shown=5/sha256:0123/m1"),
        "{:?}",
        calls
    );
    let _ = fs::remove_dir_all(root);
}

/// The live children of this process, by `pgrep -P`.
fn children() -> Vec<String> {
    let out = std::process::Command::new("pgrep")
        .args(["-P", &std::process::id().to_string()])
        .output()
        .expect("pgrep");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(String::from)
        .collect()
}

fn wait_calls(root: &Path) -> usize {
    log(root).iter().filter(|c| c.contains("msg wait")).count()
}

/// An idle wait with CLI looks holds no child process: it reads once (a
/// `--timeout 0` wait, which returns at once), waits in this process while
/// the store is quiet, and looks once more at its deadline.
#[test]
fn an_idle_wait_holds_no_child_process() {
    let (root, mail) = setup("idle");
    fs::create_dir_all(root.join("common/mdkg")).expect("store folder");
    fs::write(root.join("common/mdkg/coord.sqlite"), "db").expect("store");
    fs::write(root.join("fake-wait"), "").expect("no mail");
    let waiting = std::thread::spawn(move || {
        let mut mail = mail;
        mail.wait("lane", None, 4).expect("wait")
    });
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(children(), Vec::<String>::new(), "no child while idle");
    assert_eq!(wait_calls(&root), 1, "{:?}", log(&root));
    assert_eq!(waiting.join().expect("wait thread"), None);
    assert_eq!(
        wait_calls(&root),
        2,
        "no read until the deadline's last look"
    );
    let _ = fs::remove_dir_all(root);
}

/// A ring of the store's doorbell (as every commit rings it): the wait
/// reads again, after the CLI looks' gap, and returns the mail that read
/// finds.
#[test]
fn a_store_change_rings_a_read() {
    let (root, mail) = setup("ring");
    fs::create_dir_all(root.join("common/mdkg")).expect("store folder");
    fs::write(root.join("common/mdkg/coord.sqlite"), "db").expect("store");
    fs::write(root.join("fake-wait"), "").expect("no mail yet");
    let started = std::time::Instant::now();
    let waiting = std::thread::spawn(move || {
        let mut mail = mail;
        mail.wait("lane", None, 20).expect("wait")
    });
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert_eq!(wait_calls(&root), 1);
    // Mail lands: its commit rings the store's doorbell.
    fs::remove_file(root.join("fake-wait")).expect("mail");
    mdkg_api::wake::ring(&root.join("common/mdkg/coord.sqlite"));
    let found = waiting.join().expect("wait thread");
    assert!(found.is_some(), "the ring's read finds the mail");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(wait_calls(&root), 2, "{:?}", log(&root));
    let _ = fs::remove_dir_all(root);
}

/// CLI looks (the transport overridden by `MDKG_RUN_MDKG`) keep their gap
/// however often the doorbell rings: a writer committing 10 times a second
/// for 6 s gets at most one CLI child per 2 s (R6).
#[test]
fn cli_looks_keep_their_gap_under_a_busy_doorbell() {
    let (root, mail) = setup("busy-ring");
    fs::create_dir_all(root.join("common/mdkg")).expect("store folder");
    let store = root.join("common/mdkg/coord.sqlite");
    fs::write(&store, "db").expect("store");
    fs::write(root.join("fake-wait"), "").expect("no mail");
    let started = std::time::Instant::now();
    let waiting = std::thread::spawn(move || {
        let mut mail = mail;
        mail.wait("lane", None, 6).expect("wait")
    });
    while !waiting.is_finished() {
        mdkg_api::wake::ring(&store);
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(waiting.join().expect("wait thread"), None);
    let took = started.elapsed();
    let calls = wait_calls(&root);
    // The first look, then one per gap: 6 s allows 1 + 3, and the
    // deadline's last look may make one more.
    assert!(calls >= 2, "the rings were looked at: {:?}", log(&root));
    assert!(
        calls as u64 <= took.as_secs() / 2 + 2,
        "{calls} CLI looks in {took:?}: {:?}",
        log(&root)
    );
    let _ = fs::remove_dir_all(root);
}

/// The children a mail command starts count in the calling thread's spawn
/// tally, so the supervisor's spawn guard sees them.
#[test]
fn a_mail_commands_own_children_count_for_the_spawn_guard() {
    let (root, mail) = setup("tally");
    fs::write(root.join("fake-children"), "...").expect("three children");
    let counted = std::thread::spawn(move || {
        let mut mail = mail;
        let before = mdkg_git::children::spawned_here();
        mail.digest_inbox_after("lane", None, 5).expect("inbox");
        mdkg_git::children::spawned_here() - before
    })
    .join()
    .expect("thread");
    assert_eq!(counted, 4, "the command and its three children");
    let _ = fs::remove_dir_all(root);
}

/// A waking predicate ends the wait without another read.
#[test]
fn a_wake_ends_the_wait() {
    let (root, mut mail) = setup("woken");
    fs::write(root.join("fake-wait"), "").expect("no mail");
    let started = std::time::Instant::now();
    let woken = mail
        .wait_headers_waking("lane", None, 30, &|| {
            started.elapsed() > std::time::Duration::from_millis(500)
        })
        .expect("wait");
    assert!(woken.is_none());
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert_eq!(wait_calls(&root), 1);
    let _ = fs::remove_dir_all(root);
}
