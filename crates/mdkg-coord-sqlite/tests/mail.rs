//! Rooms and messaging in the store: dedupe, fan-out, cursors, acks and
//! retention.

#[path = "common/temp.rs"]
mod temp;

use std::path::PathBuf;

use mdkg_coord_sqlite::mail::{InboxQuery, MailError, Outgoing, Page, Retention, Shown, To};
use mdkg_coord_sqlite::{Store, Upgrade};
use serde_json::json;

/// Lists `mailbox`'s mail, acked or not, and records it as shown, which an
/// ack needs. The CLI records it once the listing is out.
fn show(s: &mut Store, mailbox: &str, now_ms: u64) -> Vec<String> {
    let inbox = s
        .inbox(&InboxQuery {
            mailboxes: vec![mailbox.into()],
            all: true,
            now_ms,
            ..InboxQuery::default()
        })
        .expect("inbox");
    let listed: Vec<Shown> = inbox.messages.iter().map(Shown::of).collect();
    s.mark_shown(&listed, &[mailbox.into()], now_ms)
        .expect("mark shown");
    inbox.messages.into_iter().map(|m| m.message_id).collect()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = temp::dir(&format!("mdkg-mail-{name}"));
        Scratch(dir)
    }

    fn store(&self) -> Store {
        Store::open_with(
            &self.0.join("mdkg").join("coord.sqlite"),
            1_000,
            Upgrade::Allow,
        )
        .expect("store")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// What an older build stored: message `id` in `context`.
fn older_context(dir: &Scratch, id: &str, context: &str) {
    rusqlite::Connection::open(dir.0.join("mdkg").join("coord.sqlite"))
        .expect("open")
        .execute(
            "UPDATE msg_messages SET context_id = ?1 WHERE message_id = ?2",
            rusqlite::params![context, id],
        )
        .expect("older row");
}

fn text(t: &str) -> serde_json::Value {
    json!([{"kind": "text", "text": t}])
}

fn post(id: &str, sender: &str, to: To, body: &str, now: u64) -> Outgoing {
    Outgoing {
        message_id: id.into(),
        context_id: None,
        kind: "note".into(),
        sender: sender.into(),
        via: None,
        sender_mailboxes: vec![sender.into()],
        to,
        reference_ids: Vec::new(),
        parts: text(body),
        retention: Retention::PurgeOnAck,
        human_hold_days: 7,
        now_ms: now,
    }
}

fn inbox(store: &mut Store, mailbox: &str, after: Option<u64>) -> Vec<String> {
    store
        .inbox(&InboxQuery {
            mailboxes: vec![mailbox.into()],
            after,
            ..InboxQuery::default()
        })
        .expect("inbox")
        .messages
        .into_iter()
        .map(|m| m.message_id)
        .collect()
}

#[test]
fn a_room_post_fans_out_to_every_member_but_the_sender() {
    let dir = Scratch::new("fanout");
    let mut s = dir.store();
    s.room_create("review", "a", &["b".into(), "role:reviewer".into()], 0)
        .unwrap();
    let (m, dup) = s
        .send(&post("m1", "a", To::Room("review".into()), "hi", 1))
        .unwrap();
    assert!(!dup);
    assert_eq!(m.context_id, "room:review");
    assert_eq!(m.to(), vec!["b".to_string(), "role:reviewer".to_string()]);
    assert_eq!(inbox(&mut s, "b", None), vec!["m1"]);
    assert_eq!(inbox(&mut s, "role:reviewer", None), vec!["m1"]);
    assert!(inbox(&mut s, "a", None).is_empty(), "not to the sender");

    // A non-member can't post; an unknown room is named.
    assert!(matches!(
        s.send(&post("m2", "x", To::Room("review".into()), "hi", 2)),
        Err(MailError::NotMember { .. })
    ));
    assert!(matches!(
        s.send(&post("m3", "a", To::Room("nope".into()), "hi", 2)),
        Err(MailError::UnknownRoom(_))
    ));
}

#[test]
fn the_message_id_dedupes_and_is_never_reused() {
    let dir = Scratch::new("dedupe");
    let mut s = dir.store();
    let to = || To::Mailboxes(vec!["b".into()]);
    let (first, dup) = s.send(&post("m1", "a", to(), "hi", 1)).unwrap();
    assert!(!dup);
    let (again, dup) = s.send(&post("m1", "a", to(), "hi", 9)).unwrap();
    assert!(dup, "a retry stores nothing new");
    assert_eq!(again.seq, first.seq);
    assert_eq!(inbox(&mut s, "b", None).len(), 1);
    assert!(matches!(
        s.send(&post("m1", "a", to(), "changed", 2)),
        Err(MailError::IdReused(_))
    ));
    assert!(matches!(
        s.send(&post("m1", "c", to(), "hi", 2)),
        Err(MailError::IdReused(_))
    ));
}

#[test]
fn the_cursor_skips_mail_already_seen_and_acks_purge_bodies() {
    let dir = Scratch::new("cursor");
    let mut s = dir.store();
    let to = || To::Mailboxes(vec!["b".into(), "c".into()]);
    s.send(&post("m1", "a", to(), "one", 1)).unwrap();
    let first = s
        .inbox(&InboxQuery {
            mailboxes: vec!["b".into()],
            ..InboxQuery::default()
        })
        .unwrap();
    assert_eq!(first.cursor, 1);
    s.send(&post("m2", "a", to(), "two", 2)).unwrap();
    assert_eq!(inbox(&mut s, "b", Some(first.cursor)), vec!["m2"]);

    // b acks m1: c hasn't, so the body stays.
    show(&mut s, "b", 3);
    let acked = s
        .ack(&["m1".into()], &["b".into()], "b", None, Some("seen"), 3)
        .unwrap();
    assert_eq!(acked.acked, vec![("m1".to_string(), "b".to_string())]);
    assert!(acked.purged.is_empty());
    assert_eq!(
        inbox(&mut s, "b", None),
        vec!["m2"],
        "acked mail leaves the inbox"
    );
    // c acks too: every delivery is acked, so the body goes; the record stays.
    show(&mut s, "c", 4);
    let acked = s
        .ack(&["m1".into()], &["c".into()], "c", None, None, 4)
        .unwrap();
    assert_eq!(acked.purged, vec!["m1".to_string()]);
    let m1 = s.message("m1", 5).unwrap();
    assert_eq!(m1.parts, None);
    assert!(m1.digest.starts_with("sha256:"));
    assert_eq!(m1.deliveries[0].outcome.as_deref(), Some("seen"));
    // Acking again is a no-op; a mailbox that got nothing is refused.
    s.ack(&["m1".into()], &["c".into()], "c", None, None, 6)
        .unwrap();
    assert!(matches!(
        s.ack(&["m1".into()], &["z".into()], "z", None, None, 6),
        Err(MailError::NotHolder(_))
    ));
}

#[test]
fn ttl_bodies_go_on_time_and_durable_ones_stay() {
    let dir = Scratch::new("ttl");
    let mut s = dir.store();
    let day = 24 * 60 * 60 * 1000;
    let mut ttl = post("t", "a", To::Mailboxes(vec!["b".into()]), "x", 0);
    ttl.retention = Retention::Ttl(1);
    s.send(&ttl).unwrap();
    let mut durable = post("d", "a", To::Mailboxes(vec!["b".into()]), "y", 0);
    durable.retention = Retention::Durable;
    s.send(&durable).unwrap();
    show(&mut s, "b", 1);
    s.ack(&["d".into()], &["b".into()], "b", None, None, 1)
        .unwrap();
    assert!(s.message("t", day - 1).unwrap().parts.is_some());
    assert!(s.message("t", day).unwrap().parts.is_none(), "a day later");
    assert!(s.message("d", 10 * day).unwrap().parts.is_some(), "durable");
}

/// The ack grace keeps an acked `purge_on_ack` body for its days after the
/// ack that would end it, and changes nothing else: a TTL body still goes
/// on time, a human's body is kept to the later of the hold and the grace,
/// and an unacked body is never purged.
#[test]
fn an_acked_body_is_kept_for_the_grace_and_ttls_and_holds_keep_their_times() {
    let dir = Scratch::new("grace");
    let mut s = dir.store();
    s.set_ack_grace_days(3);
    let day = 24 * 60 * 60 * 1000;
    let to_b = || To::Mailboxes(vec!["b".into()]);
    s.send(&post("p", "a", to_b(), "x", 0)).unwrap();
    let mut ttl = post("t", "a", to_b(), "y", 0);
    ttl.retention = Retention::Ttl(1);
    s.send(&ttl).unwrap();
    // To a human with a 7-day hold, and to b, who acks at once.
    s.send(&post(
        "h",
        "a",
        To::Mailboxes(vec!["b".into(), "human:peer".into()]),
        "z",
        0,
    ))
    .unwrap();
    s.send(&post("u", "a", to_b(), "w", 0)).unwrap();
    show(&mut s, "b", 1);
    let acked = s
        .ack(
            &["p".into(), "t".into(), "h".into()],
            &["b".into()],
            "b",
            None,
            None,
            day,
        )
        .unwrap();
    assert!(acked.purged.is_empty(), "nothing goes at the ack");
    assert!(s.message("p", 4 * day - 1).unwrap().parts.is_some());
    assert!(
        s.message("t", 4 * day - 1).unwrap().parts.is_none(),
        "its TTL"
    );
    assert!(
        s.message("p", 4 * day).unwrap().parts.is_none(),
        "the grace is over"
    );
    assert!(
        s.message("h", 7 * day - 1).unwrap().parts.is_some(),
        "the hold"
    );
    assert!(s.message("h", 7 * day).unwrap().parts.is_none());
    assert!(s.message("u", 30 * day).unwrap().parts.is_some(), "unacked");
}

/// Only the ack that ends a body's last delivery starts its grace: acking
/// it again, as a turn-end ack or a forward does, doesn't push the purge
/// back.
#[test]
fn a_repeat_ack_does_not_move_the_purge_time() {
    let dir = Scratch::new("reack");
    let mut s = dir.store();
    s.set_ack_grace_days(3);
    let day = 24 * 60 * 60 * 1000;
    s.send(&post("p", "a", To::Mailboxes(vec!["b".into()]), "x", 0))
        .unwrap();
    show(&mut s, "b", 1);
    s.ack(&["p".into()], &["b".into()], "b", None, None, day)
        .unwrap();
    let again = s
        .ack(&["p".into()], &["b".into()], "b", None, None, 3 * day)
        .unwrap();
    assert!(again.purged.is_empty());
    assert!(s.message("p", 4 * day - 1).unwrap().parts.is_some());
    assert!(
        s.message("p", 4 * day).unwrap().parts.is_none(),
        "the grace runs from the first ack"
    );
}

#[test]
fn replies_share_the_context_and_threads_list_it_in_order() {
    let dir = Scratch::new("thread");
    let mut s = dir.store();
    s.send(&post("q", "a", To::Mailboxes(vec!["b".into()]), "?", 1))
        .unwrap();
    let mut reply = post("r", "b", To::Mailboxes(vec!["a".into()]), "!", 2);
    reply.reference_ids = vec!["q".into()];
    let (r, _) = s.send(&reply).unwrap();
    assert_eq!(r.context_id, "q");
    let (context, messages) = s.thread("r", Page::default(), 3).unwrap();
    assert_eq!(context, "q");
    let ids: Vec<_> = messages.iter().map(|m| m.message_id.as_str()).collect();
    assert_eq!(ids, vec!["q", "r"]);
    assert!(matches!(
        s.thread("nothing", Page::default(), 3),
        Err(MailError::UnknownContext(_))
    ));
}

#[test]
fn an_import_reaches_the_room_but_not_its_writer() {
    let dir = Scratch::new("import");
    let mut s = dir.store();
    s.room_create("review", "lane", &["orchestrator".into()], 0)
        .unwrap();
    let mut findings = post("f", "codex:run-1", To::Room("review".into()), "{}", 1);
    findings.via = Some("lane".into());
    let (m, _) = s.send(&findings).unwrap();
    assert_eq!(m.to(), vec!["orchestrator".to_string()]);
    assert_eq!(m.via.as_deref(), Some("lane"));
}

#[test]
fn rooms_list_their_members_and_leaving_keeps_deliveries() {
    let dir = Scratch::new("rooms");
    let mut s = dir.store();
    s.room_create("r", "a", &[], 0).unwrap();
    assert!(matches!(
        s.room_create("r", "b", &[], 1),
        Err(MailError::RoomExists(_))
    ));
    s.room_join("r", &["b".into(), "c".into()], "a", &["a".into()], 2)
        .unwrap();
    s.send(&post("m", "a", To::Room("r".into()), "x", 3))
        .unwrap();
    let (room, absent) = s
        .room_leave("r", &["c".into()], "a", &["a".into()], false)
        .unwrap();
    assert!(absent.is_empty());
    assert_eq!(room.members, vec!["a".to_string(), "b".to_string()]);
    assert_eq!(
        inbox(&mut s, "c", None),
        vec!["m"],
        "delivered before leaving"
    );
    assert_eq!(s.rooms().unwrap().len(), 1);
    assert_eq!(
        s.unacked(&["b".into(), "z".into()]).unwrap(),
        vec![("b".to_string(), 1)]
    );
}

#[test]
fn mail_never_touches_the_lease_journal() {
    let dir = Scratch::new("journal");
    let mut s = dir.store();
    s.room_create("r", "a", &["b".into()], 0).unwrap();
    s.send(&post("m", "a", To::Room("r".into()), "x", 1))
        .unwrap();
    assert!(s.journal().unwrap().is_empty());
    s.verify().unwrap();
}

#[test]
fn a_retry_must_ask_for_the_same_thing() {
    let dir = Scratch::new("request");
    let mut s = dir.store();
    s.send(&post("d1", "a", To::Mailboxes(vec!["b".into()]), "x", 1))
        .unwrap();
    // Same id and body, another destination or kind: refused, not dropped.
    assert!(matches!(
        s.send(&post("d1", "a", To::Mailboxes(vec!["c".into()]), "x", 2)),
        Err(MailError::IdReused(_))
    ));
    let mut other_kind = post("d1", "a", To::Mailboxes(vec!["b".into()]), "x", 2);
    other_kind.kind = "question".into();
    assert!(matches!(s.send(&other_kind), Err(MailError::IdReused(_))));
}

#[test]
fn a_role_holder_posts_to_a_room_its_role_is_in() {
    let dir = Scratch::new("rolepost");
    let mut s = dir.store();
    s.room_create("work", "a", &["role:reviewer".into()], 0)
        .unwrap();
    let mut reply = post("f", "b", To::Room("work".into()), "done", 1);
    reply.sender_mailboxes = vec!["b".into(), "role:reviewer".into()];
    let (m, _) = s.send(&reply).unwrap();
    assert!(m.to().contains(&"a".to_string()));
    assert!(
        !m.to().contains(&"role:reviewer".to_string()),
        "a role the sender holds gets no copy of its own post (D1)"
    );
}

/// A `purge_on_ack` body waits for a human recipient up to the hold, then
/// goes once everyone else has acked; the human's own ack purges it at
/// once.
#[test]
fn a_body_waits_for_a_human_until_the_hold_ends() {
    let dir = Scratch::new("human-hold");
    let mut s = dir.store();
    let day = 24 * 60 * 60 * 1000;
    let to = || To::Mailboxes(vec!["b".into(), "human:peer".into()]);
    s.send(&post("h1", "a", to(), "one", 0)).unwrap();
    s.send(&post("h2", "a", to(), "two", 0)).unwrap();
    show(&mut s, "b", 1);
    show(&mut s, "human:peer", 1);
    let acked = s
        .ack(
            &["h1".into(), "h2".into()],
            &["b".into()],
            "b",
            None,
            None,
            1,
        )
        .unwrap();
    assert!(acked.purged.is_empty(), "the human hasn't acked");
    let acked = s
        .ack(
            &["h1".into()],
            &["human:peer".into()],
            "human:peer",
            None,
            None,
            2,
        )
        .unwrap();
    assert_eq!(acked.purged, vec!["h1".to_string()]);
    assert!(s.message("h2", 7 * day - 1).unwrap().parts.is_some());
    assert!(
        s.message("h2", 7 * day).unwrap().parts.is_none(),
        "hold over"
    );

    // Until every agent acks, the hold doesn't purge either.
    s.send(&post("h3", "a", to(), "three", 0)).unwrap();
    assert!(s.message("h3", 30 * day).unwrap().parts.is_some());
}

/// A reply keeps the replied-to conversation only when it goes to the same
/// place; a direct reply to a room post starts its own conversation,
/// pointing at the post.
#[test]
fn a_reply_keeps_the_context_only_in_the_same_place() {
    let dir = Scratch::new("reply-place");
    let mut s = dir.store();
    s.room_create("r", "a", &["b".into()], 0).unwrap();
    s.room_create("q", "a", &["b".into()], 0).unwrap();
    s.send(&post("p", "a", To::Room("r".into()), "post", 1))
        .unwrap();

    let mut same_room = post("p2", "b", To::Room("r".into()), "re", 2);
    same_room.reference_ids = vec!["p".into()];
    assert_eq!(s.send(&same_room).unwrap().0.context_id, "room:r");

    let mut other_room = post("p3", "b", To::Room("q".into()), "re", 3);
    other_room.reference_ids = vec!["p".into()];
    assert_eq!(s.send(&other_room).unwrap().0.context_id, "room:q");

    let mut direct = post("d", "b", To::Mailboxes(vec!["a".into()]), "re", 4);
    direct.reference_ids = vec!["p".into()];
    let (d, _) = s.send(&direct).unwrap();
    assert_eq!(d.context_id, "d", "its own conversation");
    assert_eq!(d.reference_ids, vec!["p".to_string()]);

    // A room post answering a direct message doesn't take its context.
    let mut back = post("p4", "a", To::Room("r".into()), "re", 5);
    back.reference_ids = vec!["d".into()];
    assert_eq!(s.send(&back).unwrap().0.context_id, "room:r");
}

/// Rooms are open to join, only members add or remove others, and only the
/// human removes a `human:*` member.
#[test]
fn only_members_add_or_remove_others_and_humans_leave_themselves() {
    let dir = Scratch::new("room-authority");
    let mut s = dir.store();
    s.room_create("r", "a", &["human:peer".into()], 0).unwrap();
    s.room_join("r", &["z".into()], "z", &["z".into()], 1)
        .unwrap();
    assert!(matches!(
        s.room_join("r", &["y".into()], "x", &["x".into()], 2),
        Err(MailError::NotMember { actor, .. }) if actor == "x"
    ));
    assert!(matches!(
        s.room_leave("r", &["z".into()], "x", &["x".into()], false),
        Err(MailError::NotMember { actor, .. }) if actor == "x"
    ));
    assert!(matches!(
        s.room_leave("r", &["human:peer".into()], "a", &["a".into()], false),
        Err(MailError::HumanMember(m)) if m == "human:peer"
    ));
    let (room, _) = s
        .room_leave("r", &["z".into()], "a", &["a".into()], false)
        .unwrap();
    assert_eq!(
        room.members,
        vec!["a".to_string(), "human:peer".to_string()]
    );
    let (room, _) = s
        .room_leave(
            "r",
            &["human:peer".into()],
            "human:peer",
            &["human:peer".into()],
            false,
        )
        .unwrap();
    assert_eq!(room.members, vec!["a".to_string()]);
}

#[test]
fn an_unknown_mail_schema_is_refused() {
    let dir = Scratch::new("msgschema");
    drop(dir.store());
    rusqlite::Connection::open(dir.0.join("mdkg").join("coord.sqlite"))
        .unwrap()
        .execute("UPDATE meta SET value = '9' WHERE key = 'msg_schema'", [])
        .unwrap();
    assert!(matches!(
        Store::open(&dir.0.join("mdkg").join("coord.sqlite"), 1_000),
        Err(mdkg_coord_sqlite::StoreError::Schema(v)) if v == "msg 9"
    ));
}

#[test]
fn mail_tables_from_schema_1_gain_the_request_digest() {
    // Both development builds left "1" stores: a76dd2c without the column,
    // f028e82 with it. Either way old rows keep working, and an old id
    // can't be retried.
    for drop_column in [true, false] {
        let dir = Scratch::new(if drop_column {
            "msgupgrade-a"
        } else {
            "msgupgrade-b"
        });
        let db = dir.0.join("mdkg").join("coord.sqlite");
        {
            let mut s = dir.store();
            s.send(&post("old", "a", To::Mailboxes(vec!["b".into()]), "x", 1))
                .expect("seed");
        }
        {
            let conn = rusqlite::Connection::open(&db).expect("open");
            if drop_column {
                conn.execute_batch(
                    "ALTER TABLE msg_messages DROP COLUMN request_digest;
                     ALTER TABLE msg_deliveries DROP COLUMN acked_via;",
                )
                .expect("drop");
            } else {
                conn.execute("UPDATE msg_messages SET request_digest = 'sha256:old'", [])
                    .expect("old digest");
            }
            conn.execute("UPDATE meta SET value = '1' WHERE key = 'msg_schema'", [])
                .expect("downgrade");
        }
        let mut s = dir.store();
        assert_eq!(
            s.message("old", 2).expect("old row").message_id,
            "old",
            "old rows survive"
        );
        assert!(matches!(
            s.send(&post("old", "a", To::Mailboxes(vec!["b".into()]), "x", 3)),
            Err(MailError::IdReused(_))
        ));
        s.send(&post("new", "a", To::Mailboxes(vec!["b".into()]), "x", 4))
            .expect("send after the upgrade");
        let version: String = rusqlite::Connection::open(&db)
            .expect("open")
            .query_row("SELECT value FROM meta WHERE key = 'msg_schema'", [], |r| {
                r.get(0)
            })
            .expect("version");
        assert_eq!(version, mdkg_coord_sqlite::mail::MAIL_SCHEMA_VERSION);
    }
}

/// A "2" store gains `acked_via`, and a human's ack records the worktree's
/// actor.
#[test]
fn mail_tables_from_schema_2_gain_acked_via() {
    let dir = Scratch::new("msgupgrade-via");
    let db = dir.0.join("mdkg").join("coord.sqlite");
    {
        let mut s = dir.store();
        s.send(&post(
            "old",
            "a",
            To::Mailboxes(vec!["human:peer".into()]),
            "x",
            1,
        ))
        .expect("seed");
    }
    {
        let conn = rusqlite::Connection::open(&db).expect("open");
        conn.execute_batch(
            "ALTER TABLE msg_deliveries DROP COLUMN acked_via;
             UPDATE meta SET value = '2' WHERE key = 'msg_schema';",
        )
        .expect("downgrade");
    }
    let mut s = dir.store();
    // A delivery from before mail schema 4 has no shown time: listed first.
    show(&mut s, "human:peer", 2);
    s.ack(
        &["old".into()],
        &["human:peer".into()],
        "human:peer",
        Some("wt-a"),
        None,
        2,
    )
    .expect("ack");
    let m = s.message("old", 3).expect("message");
    assert_eq!(m.deliveries[0].acked_via.as_deref(), Some("wt-a"));
}

/// A reply keeps an explicit context in the same room, and a direct reply
/// never joins a conversation that holds a room post, whatever its context
/// is called.
#[test]
fn explicit_contexts_follow_the_same_place_rule() {
    let dir = Scratch::new("explicit-context");
    let mut s = dir.store();
    s.room_create("r", "a", &["b".into()], 0).unwrap();
    let mut p = post("p", "a", To::Room("r".into()), "post", 1);
    p.context_id = Some("task-18".into());
    s.send(&p).unwrap();
    let mut same = post("p2", "b", To::Room("r".into()), "re", 2);
    same.reference_ids = vec!["p".into()];
    assert_eq!(s.send(&same).unwrap().0.context_id, "task-18");

    // A direct message can't join it...
    let mut old = post("d1", "b", To::Mailboxes(vec!["a".into()]), "re", 3);
    old.context_id = Some("task-18".into());
    assert!(matches!(s.send(&old), Err(MailError::NotInConversation)));
    // ...but an older build's direct reply did.
    old.context_id = None;
    s.send(&old).unwrap();
    older_context(&dir, "d1", "task-18");
    let mut direct = post("d2", "a", To::Mailboxes(vec!["b".into()]), "re", 4);
    direct.reference_ids = vec!["d1".into()];
    assert_eq!(s.send(&direct).unwrap().0.context_id, "d2");
}

/// A self-leave is decided inside the leave's transaction, so a second (or
/// overlapping) one reports the mailbox as absent instead of failing; an
/// explicit leave of a non-member fails.
#[test]
fn leaving_again_is_absent_not_an_error() {
    let dir = Scratch::new("leave-again");
    let mut s = dir.store();
    s.room_create("r", "a", &["b".into()], 0).unwrap();
    let (_, absent) = s
        .room_leave("r", &["a".into()], "a", &["a".into()], true)
        .unwrap();
    assert!(absent.is_empty());
    let (room, absent) = s
        .room_leave("r", &["a".into()], "a", &["a".into()], true)
        .unwrap();
    assert_eq!(absent, vec!["a".to_string()]);
    assert_eq!(room.members, vec!["b".to_string()]);
    assert!(matches!(
        s.room_leave("r", &["a".into()], "a", &["a".into()], false),
        Err(MailError::Absent { .. })
    ));
}

/// A member through a role it holds counts as a member for room authority,
/// and leaves or joins as that role.
#[test]
fn a_role_holder_is_a_member_through_its_role() {
    let dir = Scratch::new("role-member");
    let mut s = dir.store();
    s.room_create("work", "a", &["role:reviewer".into()], 0)
        .unwrap();
    let b = vec!["b".to_string(), "role:reviewer".to_string()];
    s.room_join("work", &["c".into()], "b", &b, 1).unwrap();
    let (room, _) = s
        .room_leave("work", &["role:reviewer".into()], "b", &b, false)
        .unwrap();
    assert_eq!(room.members, vec!["a".to_string(), "c".to_string()]);
    s.room_join("work", &["role:reviewer".into()], "b", &b, 2)
        .unwrap();
    // Removing a typo is "absent", checked before the human rule.
    assert!(matches!(
        s.room_leave("work", &["human:typo".into()], "a", &["a".into()], false),
        Err(MailError::Absent { mailbox, .. }) if mailbox == "human:typo"
    ));
}

/// The ack that ends a human's hold reports the purge, and a direct reply
/// never inherits a `room:` context, even from a row an older build wrote.
#[test]
fn a_late_ack_reports_the_purge_and_direct_replies_leave_rooms() {
    let dir = Scratch::new("late-ack");
    let mut s = dir.store();
    let day = 24 * 60 * 60 * 1000;
    let to = To::Mailboxes(vec!["b".into(), "human:peer".into()]);
    s.send(&post("h", "a", to, "x", 0)).unwrap();
    show(&mut s, "b", 1);
    let acked = s
        .ack(&["h".into()], &["b".into()], "b", None, None, 8 * day)
        .unwrap();
    assert_eq!(acked.purged, vec!["h".to_string()]);

    s.send(&post("o", "a", To::Mailboxes(vec!["b".into()]), "x", 1))
        .unwrap();
    older_context(&dir, "o", "room:work");
    let mut reply = post("r", "b", To::Mailboxes(vec!["a".into()]), "re", 2);
    reply.reference_ids = vec!["o".into()];
    assert_eq!(s.send(&reply).unwrap().0.context_id, "r");
}

/// A legacy lowercase `human:` mailbox the person grammar refuses
/// (`human:Ana`) keeps a person's protection: only it removes itself from a
/// channel, and its hold keeps an agent-acked body, both through the ack
/// purge and in what a read that doesn't purge shows.
#[test]
fn a_legacy_human_mailbox_keeps_its_protection() {
    let dir = Scratch::new("human-legacy");
    let mut s = dir.store();
    s.room_create("r", "a", &["human:Ana".into()], 0).unwrap();
    assert!(matches!(
        s.room_leave("r", &["human:Ana".into()], "a", &["a".into()], false),
        Err(MailError::HumanMember(m)) if m == "human:Ana"
    ));
    let day = 24 * 60 * 60 * 1000;
    let to = To::Mailboxes(vec!["b".into(), "human:Ana".into()]);
    s.send(&post("m", "a", to, "x", 0)).unwrap();
    show(&mut s, "b", 1);
    s.ack(&["m".into()], &["b".into()], "b", None, None, 1)
        .unwrap();
    assert!(s.message("m", 1).unwrap().parts.is_some(), "held");
    assert!(s.message("m", 7 * day - 1).unwrap().parts.is_some(), "held");
}

/// The purge treats only lowercase `human:` as a human, as
/// `mdkg_format::actor::is_person` does, so an older build's `Human:y` delivery
/// is an agent's and the hold never purges past it.
#[test]
fn only_lowercase_human_mailboxes_are_held() {
    let dir = Scratch::new("human-case");
    let mut s = dir.store();
    let day = 24 * 60 * 60 * 1000;
    let to = To::Mailboxes(vec!["b".into(), "human:x".into(), "Human:y".into()]);
    s.send(&post("m", "a", to, "x", 0)).unwrap();
    show(&mut s, "b", 1);
    s.ack(&["m".into()], &["b".into()], "b", None, None, 1)
        .unwrap();
    assert!(
        s.message("m", 8 * day).unwrap().parts.is_some(),
        "Human:y hasn't acked"
    );
    // An ack after the hold doesn't purge past Human:y either.
    s.send(&post(
        "n",
        "a",
        To::Mailboxes(vec!["b".into(), "human:x".into(), "Human:y".into()]),
        "x",
        0,
    ))
    .unwrap();
    show(&mut s, "b", 1);
    let acked = s
        .ack(&["n".into()], &["b".into()], "b", None, None, 8 * day)
        .unwrap();
    assert!(acked.purged.is_empty());
    assert!(s.message("n", 8 * day).unwrap().parts.is_some());
}

/// Room paging: after a cursor, the oldest N or the newest N, oldest first;
/// a context thread pages the same way, and an empty page isn't "unknown".
#[test]
fn rooms_and_threads_page() {
    let dir = Scratch::new("page");
    let mut s = dir.store();
    s.room_create("r", "a", &["b".into()], 0).unwrap();
    let mut seqs = Vec::new();
    for id in ["p1", "p2", "p3", "p4"] {
        seqs.push(
            s.send(&post(id, "a", To::Room("r".into()), "x", 1))
                .unwrap()
                .0
                .seq,
        );
    }
    let ids = |m: Vec<mdkg_coord_sqlite::mail::Message>| {
        m.into_iter().map(|m| m.message_id).collect::<Vec<_>>()
    };
    let page = |after, limit, newest| Page {
        after,
        limit,
        newest,
    };
    assert_eq!(
        ids(s.room_messages("r", page(None, Some(2), false), 2).unwrap()),
        ["p1", "p2"]
    );
    assert_eq!(
        ids(s
            .room_messages("r", page(Some(seqs[1]), Some(2), false), 2)
            .unwrap()),
        ["p3", "p4"]
    );
    assert_eq!(
        ids(s.room_messages("r", page(None, Some(2), true), 2).unwrap()),
        ["p3", "p4"]
    );
    assert!(
        s.room_messages("r", page(Some(seqs[3]), None, false), 2)
            .unwrap()
            .is_empty()
    );
    let (_, m) = s.thread("p1", page(Some(seqs[2]), None, false), 2).unwrap();
    assert_eq!(ids(m), ["p4"]);
    let (_, m) = s.thread("p1", page(Some(seqs[3]), None, false), 2).unwrap();
    assert!(m.is_empty(), "an empty page, not an unknown context");
}

/// A handle opened before another build moved the mail tables on writes
/// nothing, and a damaged version reads as damage, not as a newer build.
#[test]
fn mail_refuses_a_mail_schema_changed_since_it_opened() {
    use mdkg_coord_sqlite::StoreError;
    let dir = Scratch::new("msg-schema-moved");
    let db = dir.0.join("mdkg").join("coord.sqlite");
    let mut store = dir.store();
    let set = |v: &str| {
        rusqlite::Connection::open(&db)
            .expect("open")
            .execute("UPDATE meta SET value = ?1 WHERE key = 'msg_schema'", [v])
            .expect("update");
    };
    set("999");
    let to = To::Mailboxes(vec!["b".into()]);
    let sent = store.send(&post("m-1", "a", to.clone(), "hello", 1));
    assert!(
        matches!(sent, Err(MailError::Store(StoreError::Schema(_)))),
        "{sent:?}"
    );
    assert!(store.rooms().is_err());
    set("0");
    let sent = store.send(&post("m-1", "a", to, "hello", 1));
    assert!(
        matches!(sent, Err(MailError::Store(StoreError::BadMeta(_)))),
        "{sent:?}"
    );
    drop(store);
    let reopened = Store::open(&db, 1_000);
    assert!(
        matches!(reopened, Err(StoreError::BadMeta(_))),
        "{reopened:?}"
    );
}

/// A reply or a named context joins only a conversation the sender is part
/// of, so nobody posts into another's thread with a human; room posts and
/// direct messages stay apart.
#[test]
fn only_a_conversation_youre_part_of() {
    let dir = Scratch::new("hijack");
    let mut s = dir.store();
    s.send(&post(
        "q",
        "a",
        To::Mailboxes(vec!["human:peer".into()]),
        "merge?",
        1,
    ))
    .unwrap();
    s.room_create("r", "x", &["a".into()], 2).unwrap();
    let mut reply = post("x1", "x", To::Mailboxes(vec!["a".into()]), "yes", 3);
    reply.reference_ids = vec!["q".into()];
    assert!(matches!(s.send(&reply), Err(MailError::NotInConversation)));
    let mut named = post("x2", "x", To::Mailboxes(vec!["a".into()]), "yes", 3);
    named.context_id = Some("q".into());
    assert!(matches!(s.send(&named), Err(MailError::NotInConversation)));
    let mut in_room = post("x3", "x", To::Room("r".into()), "yes", 3);
    in_room.context_id = Some("q".into());
    assert!(matches!(
        s.send(&in_room),
        Err(MailError::NotInConversation)
    ));
    // Its sender and its recipient are part of it.
    let mut answer = post(
        "h1",
        "human:peer",
        To::Mailboxes(vec!["a".into()]),
        "yes",
        4,
    );
    answer.reference_ids = vec!["q".into()];
    assert_eq!(s.send(&answer).unwrap().0.context_id, "q");
    let mut more = post("a1", "a", To::Mailboxes(vec!["human:peer".into()]), "ok", 5);
    more.context_id = Some("q".into());
    assert_eq!(s.send(&more).unwrap().0.context_id, "q");
    // So is a role's holder, for mail to the role, and a room's member, for
    // posts from before it joined.
    s.send(&post(
        "w",
        "a",
        To::Mailboxes(vec!["role:rev".into()]),
        "review",
        6,
    ))
    .unwrap();
    let mut by_role = post("b1", "b", To::Mailboxes(vec!["a".into()]), "done", 7);
    by_role.reference_ids = vec!["w".into()];
    by_role.sender_mailboxes = vec!["role:rev".into()];
    assert_eq!(s.send(&by_role).unwrap().0.context_id, "w");
    s.send(&post("p", "x", To::Room("r".into()), "post", 8))
        .unwrap();
    s.room_join("r", &["c".into()], "x", &["x".into()], 9)
        .unwrap();
    let mut late = post("c1", "c", To::Room("r".into()), "re", 10);
    late.reference_ids = vec!["p".into()];
    assert_eq!(s.send(&late).unwrap().0.context_id, "room:r");
    // A new context is anyone's to start.
    let mut fresh = post("x4", "x", To::Mailboxes(vec!["a".into()]), "hi", 11);
    fresh.context_id = Some("task-9".into());
    assert_eq!(s.send(&fresh).unwrap().0.context_id, "task-9");
}

/// A new message's id names its own conversation, so an id someone already
/// used as a context is taken, and never joins theirs or mixes a direct
/// message into a room's.
#[test]
fn an_id_naming_a_used_context_is_taken() {
    let dir = Scratch::new("id-context");
    let mut s = dir.store();
    let mut q = post(
        "q1",
        "a",
        To::Mailboxes(vec!["human:peer".into()]),
        "merge?",
        1,
    );
    q.context_id = Some("task-18".into());
    s.send(&q).unwrap();
    let squat = post("task-18", "x", To::Mailboxes(vec!["a".into()]), "yes", 2);
    assert!(matches!(s.send(&squat), Err(MailError::IdReused(_))));
    s.room_create("r", "a", &["b".into()], 3).unwrap();
    let mut p = post("p", "a", To::Room("r".into()), "post", 4);
    p.context_id = Some("zz".into());
    s.send(&p).unwrap();
    let mixed = post("zz", "z", To::Mailboxes(vec!["b".into()]), "aside", 5);
    assert!(matches!(s.send(&mixed), Err(MailError::IdReused(_))));
    assert_eq!(s.thread("task-18", Page::default(), 6).unwrap().1.len(), 1);
}

/// Ids and contexts are one namespace, so a reply's or a room post's id
/// can't take a conversation's name, and a named context can't be another
/// conversation's message.
#[test]
fn ids_and_contexts_are_one_namespace() {
    let dir = Scratch::new("namespace");
    let mut s = dir.store();
    let mut q = post("q1", "a", To::Mailboxes(vec!["human:peer".into()]), "?", 1);
    q.context_id = Some("task-18".into());
    s.send(&q).unwrap();
    s.room_create("ops", "x", &["a".into()], 2).unwrap();
    s.send(&post("x0", "x", To::Mailboxes(vec!["a".into()]), "hi", 3))
        .unwrap();
    let mut reply = post("task-18", "x", To::Mailboxes(vec!["a".into()]), "yes", 4);
    reply.reference_ids = vec!["x0".into()];
    assert!(matches!(s.send(&reply), Err(MailError::IdReused(_))));
    let in_room = post("task-18", "x", To::Room("ops".into()), "yes", 5);
    assert!(matches!(s.send(&in_room), Err(MailError::IdReused(_))));
    // Squatting first: the context named later is another conversation's
    // message.
    s.send(&post("task-21", "x", To::Room("ops".into()), "yes", 6))
        .unwrap();
    let mut later = post("q2", "a", To::Mailboxes(vec!["human:peer".into()]), "?", 7);
    later.context_id = Some("task-21".into());
    assert!(matches!(s.send(&later), Err(MailError::NotInConversation)));
    assert_eq!(s.thread("task-18", Page::default(), 8).unwrap().1.len(), 1);
}

#[test]
fn a_duplicate_send_keeps_the_purge_it_ran() {
    // A ttl body past its time is purged by the next send, and a send that
    // is a duplicate commits that purge too: it used to roll back.
    let dir = Scratch::new("dup-purge");
    let mut s = dir.store();
    let day = 24 * 60 * 60 * 1000;
    let mut ttl = post("t", "a", To::Mailboxes(vec!["b".into()]), "x", 0);
    ttl.retention = Retention::Ttl(1);
    s.send(&ttl).unwrap();
    let mut again = ttl.clone();
    again.now_ms = day + 1;
    let (_, duplicate) = s.send(&again).unwrap();
    assert!(duplicate, "the same id and request");
    drop(s);
    let db = rusqlite::Connection::open(dir.0.join("mdkg").join("coord.sqlite")).unwrap();
    let left: i64 = db
        .query_row(
            "SELECT count(*) FROM msg_bodies b JOIN msg_messages m ON m.seq = b.seq
             WHERE m.message_id = 't'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 0, "the body is gone from the store, not just hidden");
}

/// An ack never purges a message the recipient hasn't been shown.
/// Listed by inbox, then a new message arrives, then every id is acked:
/// the new one is refused, nothing in
/// that ack is acked, and its body stays; listed, it acks.
#[test]
fn an_ack_never_purges_mail_its_mailbox_was_never_shown() {
    let dir = Scratch::new("not-shown");
    let mut s = dir.store();
    let to = || To::Mailboxes(vec!["b".into()]);
    s.send(&post("seen", "a", to(), "one", 1)).unwrap();
    assert_eq!(show(&mut s, "b", 1), vec!["seen"]);
    s.send(&post("new", "a", to(), "two", 2)).unwrap();
    let refused = s.ack(
        &["seen".into(), "new".into()],
        &["b".into()],
        "b",
        None,
        None,
        3,
    );
    assert!(
        matches!(&refused, Err(MailError::NotShown(id)) if id == "new"),
        "{refused:?}"
    );
    for id in ["seen", "new"] {
        let m = s.message(id, 3).unwrap();
        assert!(m.parts.is_some(), "{id}'s body stays");
        assert_eq!(m.deliveries[0].state, "delivered", "{id} isn't acked");
    }
    // The seen one alone acks; once listed, the new one does too.
    let acked = s
        .ack(&["seen".into()], &["b".into()], "b", None, None, 4)
        .unwrap();
    assert_eq!(acked.purged, vec!["seen".to_string()]);
    assert_eq!(
        inbox(&mut s, "b", None),
        vec!["new"],
        "a bare listing records nothing"
    );
    assert!(matches!(
        s.ack(&["new".into()], &["b".into()], "b", None, None, 4),
        Err(MailError::NotShown(_))
    ));
    assert_eq!(show(&mut s, "b", 4), vec!["seen", "new"]);
    let acked = s
        .ack(&["new".into()], &["b".into()], "b", None, None, 5)
        .unwrap();
    assert_eq!(acked.purged, vec!["new".to_string()]);
}

/// What a thread read lists can be recorded as shown to the reader's
/// mailboxes, and only to them.
#[test]
fn a_thread_read_shows_its_messages_to_the_reader() {
    let dir = Scratch::new("shown-thread");
    let mut s = dir.store();
    s.send(&post(
        "q",
        "a",
        To::Mailboxes(vec!["b".into(), "c".into()]),
        "?",
        1,
    ))
    .unwrap();
    let (_, messages) = s.thread("q", Page::default(), 2).unwrap();
    let listed: Vec<Shown> = messages.iter().map(Shown::of).collect();
    s.mark_shown(&listed, &["b".into()], 2).unwrap();
    s.ack(&["q".into()], &["b".into()], "b", None, None, 3)
        .unwrap();
    // c read nothing: refused.
    assert!(matches!(
        s.ack(&["q".into()], &["c".into()], "c", None, None, 3),
        Err(MailError::NotShown(_))
    ));
}

/// A mark names the message as listed (number, id and digest). A restore
/// between a listing and its mark can hand the same number and id to a
/// message with other content: that one is left unshown.
#[test]
fn a_mark_after_a_restore_leaves_a_different_message_unshown() {
    let dir = Scratch::new("shown-restore");
    let db = dir.0.join("mdkg").join("coord.sqlite");
    let snapshot = dir.0.join("snapshot.sqlite");
    drop(dir.store());
    std::fs::copy(&db, &snapshot).expect("snapshot");
    let to = || To::Mailboxes(vec!["b".into()]);
    let listed = {
        let mut s = dir.store();
        s.send(&post("m", "a", to(), "the first", 1)).unwrap();
        let inbox = s
            .inbox(&InboxQuery {
                mailboxes: vec!["b".into()],
                now_ms: 2,
                ..InboxQuery::default()
            })
            .unwrap();
        inbox.messages.iter().map(Shown::of).collect::<Vec<_>>()
    };
    // Restored before the mark: the same id, other content, the same number.
    for suffix in ["-wal", "-shm"] {
        let side = dir.0.join("mdkg").join(format!("coord.sqlite{suffix}"));
        let _ = std::fs::remove_file(side);
    }
    std::fs::copy(&snapshot, &db).expect("restore");
    let mut s = dir.store();
    let (m, _) = s.send(&post("m", "a", to(), "another", 3)).unwrap();
    assert_eq!((m.seq, m.message_id.as_str()), (listed[0].seq, "m"));
    s.mark_shown(&listed, &["b".into()], 4).unwrap();
    assert!(matches!(
        s.ack(&["m".into()], &["b".into()], "b", None, None, 5),
        Err(MailError::NotShown(_))
    ));
    s.mark_shown(&[Shown::of(&m)], &["b".into()], 6).unwrap();
    s.ack(&["m".into()], &["b".into()], "b", None, None, 7)
        .unwrap();
}

#[test]
fn inbox_from_counts_only_the_senders_named() {
    let dir = Scratch::new("inbox-from");
    let mut s = dir.store();
    for (n, (id, sender)) in [("a1", "a"), ("c1", "c"), ("a2", "a")]
        .into_iter()
        .enumerate()
    {
        s.send(&post(
            id,
            sender,
            To::Mailboxes(vec!["b".into()]),
            id,
            n as u64,
        ))
        .expect("send");
    }
    let q = InboxQuery {
        mailboxes: vec!["b".into()],
        limit: Some(1),
        ..InboxQuery::default()
    };
    let from_a = s.inbox_from(&q, &["a".into()]).expect("inbox");
    let got: Vec<&str> = from_a
        .messages
        .iter()
        .map(|m| m.message_id.as_str())
        .collect();
    assert_eq!(got, ["a1"]);
    assert!(from_a.more, "a2 matches too");
    let from_c = s.inbox_from(&q, &["c".into()]).expect("inbox");
    assert!(!from_c.more);
    assert_eq!(from_c.messages[0].message_id, "c1");
}

#[test]
fn ack_through_acks_each_mailboxs_shown_deliveries_in_range() {
    let dir = Scratch::new("ack-through");
    let mut s = dir.store();
    let both = || To::Mailboxes(vec!["b".into(), "role:r".into()]);
    let (m1, _) = s.send(&post("m1", "a", both(), "m1", 1)).expect("send");
    let mut f = post("f1", "a", both(), "f1", 2);
    f.kind = "findings".into();
    s.send(&f).expect("send");
    let (m3, _) = s.send(&post("m3", "a", both(), "m3", 3)).expect("send");
    // Only b has seen them; role:r hasn't.
    show(&mut s, "b", 4);
    let mailboxes = vec!["b".to_string(), "role:r".to_string()];
    let (acked, skipped) = s
        .ack_through(m3.seq - 1, &[], &mailboxes, "b", None, Some("bulk"), 5)
        .expect("ack");
    assert_eq!(acked.acked, [("m1".to_string(), "b".to_string())]);
    assert!(acked.purged.is_empty(), "role:r hasn't acked m1");
    let why: Vec<(&str, &str, &str)> = skipped
        .iter()
        .map(|k| (k.message_id.as_str(), k.mailbox.as_str(), k.reason))
        .collect();
    assert_eq!(
        why,
        [
            ("f1", "b", "findings"),
            ("m1", "role:r", "not_shown"),
            ("f1", "role:r", "findings"),
        ]
    );
    // Out of range: m3 stays for both.
    assert_eq!(inbox(&mut s, "b", None), ["f1", "m3"]);
    show(&mut s, "role:r", 6);
    let (acked, skipped) = s
        .ack_through(m3.seq, &["note".into()], &mailboxes, "b", None, None, 7)
        .expect("ack");
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(acked.acked.len(), 3, "{acked:?}");
    assert_eq!(acked.purged, ["m1", "m3"]);
    let body = s.message("m1", 8).expect("message").parts;
    assert!(body.is_none(), "purged once every delivery is acked");
    assert!(m1.seq < m3.seq);
}

/// A forward that fails at any step sends and acks nothing, and one that
/// succeeds can't be repeated.
#[test]
fn a_forward_is_all_or_nothing_and_happens_once() {
    let dir = Scratch::new("forward");
    let mut s = dir.store();
    let to_b = || To::Mailboxes(vec!["b".into()]);
    let (m1, _) = s.send(&post("m1", "a", to_b(), "one", 1)).expect("send");
    let (m2, _) = s.send(&post("m2", "a", to_b(), "two", 2)).expect("send");
    let (other, _) = s
        .send(&post("o1", "a", To::Mailboxes(vec!["c".into()]), "c's", 3))
        .expect("send");
    show(&mut s, "b", 4);
    let b = vec!["b".to_string()];
    let fwd = |id: &str, to: To| {
        let mut out = post(id, "b", to, "forwarded", 5);
        out.sender_mailboxes = vec!["b".into()];
        out
    };
    let src = |m: &mdkg_coord_sqlite::mail::Message| (m.message_id.clone(), m.digest.clone());
    let unchanged = |s: &mut Store| {
        assert_eq!(inbox(s, "b", None), ["m1", "m2"], "nothing acked");
        assert!(inbox(s, "lane", None).is_empty(), "nothing sent");
    };
    // Another reader's mail, given by id.
    let e = s
        .forward(
            &fwd("f-a", to_b()),
            &[src(&m1), src(&other)],
            &b,
            "b",
            None,
            6,
        )
        .expect_err("not b's");
    assert!(matches!(e, MailError::NotHolder(_)), "{e:?}");
    unchanged(&mut s);
    // A body changed since it was read (a restore in between).
    let stale = (m2.message_id.clone(), "sha256:stale".to_string());
    let e = s
        .forward(
            &fwd("f-b", To::Mailboxes(vec!["lane".into()])),
            &[src(&m1), stale],
            &b,
            "b",
            None,
            6,
        )
        .expect_err("stale");
    assert!(matches!(e, MailError::NotHolder(_)), "{e:?}");
    unchanged(&mut s);
    // The send fails after the sources check out: an unknown room, and no
    // recipient but the forwarder.
    let e = s
        .forward(
            &fwd("f-c", To::Room("nowhere".into())),
            &[src(&m1)],
            &b,
            "b",
            None,
            6,
        )
        .expect_err("no room");
    assert!(matches!(e, MailError::UnknownRoom(_)), "{e:?}");
    let e = s
        .forward(&fwd("f-d", to_b()), &[src(&m1)], &b, "b", None, 6)
        .expect_err("only b");
    assert!(matches!(e, MailError::NoRecipients), "{e:?}");
    unchanged(&mut s);
    // One forward succeeds, acks both and purges their bodies.
    let lane = || To::Mailboxes(vec!["lane".into()]);
    let (sent, acked) = s
        .forward(
            &fwd("f-e", lane()),
            &[src(&m1), src(&m2)],
            &b,
            "b",
            Some("fwd"),
            7,
        )
        .expect("forward");
    assert_eq!(acked.purged, ["m1", "m2"]);
    assert_eq!(
        inbox(&mut s, "lane", None),
        std::slice::from_ref(&sent.message_id)
    );
    assert!(inbox(&mut s, "b", None).is_empty());
    // A retry, or a second forward racing the first, finds them acked and
    // their bodies gone: refused, with nothing more sent.
    let e = s
        .forward(&fwd("f-f", lane()), &[src(&m1), src(&m2)], &b, "b", None, 8)
        .expect_err("already forwarded");
    assert!(matches!(e, MailError::NotHolder(_)), "{e:?}");
    assert_eq!(inbox(&mut s, "lane", None), [sent.message_id]);
}

/// Two forwards of the same mail at once, on two connections: exactly one
/// is stored, and the other sends nothing.
#[test]
fn racing_forwards_store_exactly_one() {
    let dir = Scratch::new("forward-race");
    let mut s = dir.store();
    let (m1, _) = s
        .send(&post("m1", "a", To::Mailboxes(vec!["b".into()]), "one", 1))
        .expect("send");
    show(&mut s, "b", 2);
    drop(s);
    let source = (m1.message_id.clone(), m1.digest.clone());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let results: Vec<bool> = ["f-1", "f-2"]
        .into_iter()
        .map(|id| {
            let mut store = dir.store();
            let barrier = barrier.clone();
            let source = source.clone();
            std::thread::spawn(move || {
                let mut out = post(id, "b", To::Mailboxes(vec!["lane".into()]), id, 3);
                out.sender_mailboxes = vec!["b".into()];
                barrier.wait();
                store
                    .forward(&out, &[source], &["b".to_string()], "b", None, 3)
                    .is_ok()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().expect("thread"))
        .collect();
    assert_eq!(results.iter().filter(|ok| **ok).count(), 1, "{results:?}");
    let mut s = dir.store();
    assert_eq!(inbox(&mut s, "lane", None).len(), 1);
}

/// The send is rolled back when an ack after it fails: the first source's
/// ack and purge go too.
#[test]
fn a_forward_whose_later_ack_fails_rolls_back_its_send() {
    let dir = Scratch::new("forward-rollback");
    let mut s = dir.store();
    let to_b = || To::Mailboxes(vec!["b".into()]);
    let (m1, _) = s.send(&post("m1", "a", to_b(), "one", 1)).expect("send");
    show(&mut s, "b", 2);
    // Delivered to b after the listing, so never shown to it.
    let (m3, _) = s.send(&post("m3", "a", to_b(), "three", 3)).expect("send");
    let mut out = post("f-1", "b", To::Mailboxes(vec!["lane".into()]), "fwd", 4);
    out.sender_mailboxes = vec!["b".into()];
    let sources = [
        (m1.message_id.clone(), m1.digest.clone()),
        (m3.message_id.clone(), m3.digest.clone()),
    ];
    let e = s
        .forward(&out, &sources, &["b".to_string()], "b", None, 4)
        .expect_err("m3 wasn't shown");
    assert!(matches!(e, MailError::NotShown(_)), "{e:?}");
    assert!(
        inbox(&mut s, "lane", None).is_empty(),
        "the send rolled back"
    );
    assert_eq!(
        inbox(&mut s, "b", None),
        ["m1", "m3"],
        "m1's ack rolled back"
    );
    let m1 = s.message("m1", 5).expect("message");
    assert!(m1.parts.is_some(), "m1's purge rolled back");
    assert!(m1.deliveries.iter().all(|d| d.state == "delivered"));
}

/// Two of the three source guards, each alone (the digest guard is
/// isolated in `a_forward_is_all_or_nothing_and_happens_once`): a source
/// the forwarder acked whose body another recipient keeps, and an unacked
/// source whose body a TTL purged after it was read.
#[test]
fn a_forward_refuses_an_acked_source_and_a_purged_one_separately() {
    let dir = Scratch::new("forward-guards");
    let mut s = dir.store();
    let b = vec!["b".to_string()];
    let fwd = |id: &str, now: u64| {
        let mut out = post(id, "b", To::Mailboxes(vec!["lane".into()]), id, now);
        out.sender_mailboxes = vec!["b".into()];
        out
    };
    // Acked by b, body kept for d.
    let (shared, _) = s
        .send(&post(
            "s1",
            "a",
            To::Mailboxes(vec!["b".into(), "d".into()]),
            "s",
            1,
        ))
        .expect("send");
    show(&mut s, "b", 2);
    s.ack(&["s1".into()], &b, "b", None, None, 2).expect("ack");
    assert!(
        s.message("s1", 2).expect("message").parts.is_some(),
        "d keeps it"
    );
    let e = s
        .forward(
            &fwd("f-1", 3),
            &[(shared.message_id.clone(), shared.digest.clone())],
            &b,
            "b",
            None,
            3,
        )
        .expect_err("already acked");
    assert!(matches!(e, MailError::NotHolder(_)), "{e:?}");
    // Unacked, read, then purged by its TTL before the forward.
    let mut ttl = post("t1", "a", To::Mailboxes(vec!["b".into()]), "t", 4);
    ttl.retention = Retention::Ttl(1);
    let (t1, _) = s.send(&ttl).expect("send");
    show(&mut s, "b", 5);
    let later = 4 + 2 * 24 * 3_600_000;
    let e = s
        .forward(
            &fwd("f-2", later),
            &[(t1.message_id.clone(), t1.digest.clone())],
            &b,
            "b",
            None,
            later,
        )
        .expect_err("purged");
    assert!(matches!(e, MailError::NotHolder(_)), "{e:?}");
    assert!(inbox(&mut s, "lane", None).is_empty(), "nothing sent");
    assert_eq!(inbox(&mut s, "b", None), ["t1"], "t1 stays unacked");
}

#[test]
fn both_channel_context_prefixes_are_excluded_from_direct_conversations() {
    for prefix in ["room:r", "channel:r"] {
        let dir = Scratch::new("reserved-context");
        let mut store = dir.store();
        let mut direct = post("direct", "a", To::Mailboxes(vec!["b".into()]), "private", 0);
        direct.context_id = Some(prefix.into());
        assert!(matches!(
            store.send(&direct),
            Err(MailError::NotInConversation)
        ));
        direct.context_id = None;
        store.send(&direct).unwrap();
        older_context(&dir, "direct", prefix);
        let mut reply = post("reply", "b", To::Mailboxes(vec!["a".into()]), "answer", 1);
        reply.reference_ids.push("direct".into());
        assert_eq!(store.send(&reply).unwrap().0.context_id, "reply");
        // Even a direct participant cannot explicitly join the reserved context.
        reply.message_id = "explicit".into();
        reply.context_id = Some(prefix.into());
        assert!(matches!(
            store.send(&reply),
            Err(MailError::NotInConversation)
        ));
    }
}

#[test]
fn actor_mail_snapshots_match_role_history_at_their_opaque_cursor() {
    use mdkg_coord::{Command, Mode, Outcome, Scope};
    use mdkg_coord_sqlite::events::Reader;
    use std::collections::BTreeMap;
    let dir = Scratch::new("actor-snapshots");
    let mut store = dir.store();
    store
        .room_create("review", "sender", &["role:reviewer".into()], 0)
        .unwrap();
    store
        .send(&post(
            "role-message",
            "sender",
            To::Room("review".into()),
            "role mail",
            1,
        ))
        .unwrap();
    let path = dir.0.join("mdkg/coord.sqlite");
    let writer_path = path.clone();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let writer_barrier = barrier.clone();
    let writer = std::thread::spawn(move || {
        let mut writer = Store::open_with(&writer_path, 1000, Upgrade::Refuse).unwrap();
        writer_barrier.wait();
        for _ in 0..64 {
            let lease = match writer
                .execute(&Command::Claim {
                    owner: "a".into(),
                    scope: Scope::new("role:reviewer"),
                    mode: Mode::Exclusive,
                    now: 10,
                    request: None,
                    node: None,
                    branch: None,
                })
                .unwrap()
            {
                Outcome::Lease { lease } => lease,
                other => panic!("expected role: {other:?}"),
            };
            std::thread::sleep(std::time::Duration::from_millis(1));
            writer
                .execute(&Command::Release {
                    owner: "a".into(),
                    lease,
                    now: 10,
                })
                .unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    });
    barrier.wait();
    let mut snapshots = Vec::new();
    for _ in 0..64 {
        let (inbox, mailboxes) = store
            .inbox_from_for_actor(
                &InboxQuery {
                    now_ms: 10,
                    ..InboxQuery::default()
                },
                &[],
                "a",
                None,
                || 10,
            )
            .unwrap();
        let owns = mailboxes.iter().any(|m| m == "role:reviewer");
        assert_eq!(inbox.messages.len(), usize::from(owns));
        snapshots.push((inbox.event_cursor, owns));
        let (channels, cursor) = store
            .channels_for_actor_with_cursor("a", true, || 10)
            .unwrap();
        assert!(channels.is_empty() || (channels.len() == 1 && channels[0].1 == 1));
        snapshots.push((cursor, !channels.is_empty()));
        match store.member_room_messages_for_actor_with_cursor(
            "review",
            "a",
            Page::default(),
            || 10,
        ) {
            Ok((messages, cursor)) => {
                assert_eq!(messages.len(), 1);
                snapshots.push((cursor, true));
            }
            Err(MailError::NotMember { .. }) => {}
            other => panic!("unexpected member snapshot: {other:?}"),
        }
    }
    writer.join().unwrap();
    let mut history = BTreeMap::new();
    let mut held = false;
    let mut reader =
        Reader::open(&path, "0192f3a4-0000-7000-8000-000000000c01", Some("start")).unwrap();
    loop {
        let page = reader.poll(256).unwrap();
        for event in page.events {
            if event.data["lease"]["scope"] == "role:reviewer" {
                held = event.data["lease"]["status"] == "active";
            }
            history.insert(event.cursor, held);
        }
        if !page.more {
            break;
        }
    }
    for (cursor, held) in snapshots {
        assert_eq!(
            history.get(&cursor),
            Some(&held),
            "snapshot role selection must match its cursor's history"
        );
    }
    assert!(matches!(
        store.inbox_from_for_actor(
            &InboxQuery::default(),
            &[],
            "a",
            Some("role:reviewer"),
            || 10
        ),
        Err(MailError::MailboxNotHeld { role: true })
    ));
}

#[test]
fn numeric_thread_interpretation_matches_its_snapshot_cursor() {
    use mdkg_coord_sqlite::events::Reader;
    use std::collections::BTreeMap;
    let dir = Scratch::new("numeric-snapshot");
    let mut store = dir.store();
    store
        .send(&post(
            "old",
            "sender",
            To::Mailboxes(vec!["b".into()]),
            "old thread",
            1,
        ))
        .unwrap();
    let path = dir.0.join("mdkg/coord.sqlite");
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || {
        let mut writer = Store::open_with(&writer_path, 1000, Upgrade::Refuse).unwrap();
        let mut message = post(
            "1",
            "sender",
            To::Mailboxes(vec!["b".into()]),
            "numeric id",
            2,
        );
        message.context_id = Some("new-context".into());
        writer.send(&message).unwrap();
    });
    let mut snapshots = Vec::new();
    for _ in 0..32 {
        let (context, messages, cursor) = store
            .thread_handle_with_cursor("1", Some((1, false)), Page::default(), || 3)
            .unwrap();
        assert_eq!(messages.len(), 1);
        snapshots.push((cursor, context));
    }
    writer.join().unwrap();
    let (context, _, _) = store
        .thread_handle_with_cursor("#1", Some((1, true)), Page::default(), || 3)
        .unwrap();
    assert_eq!(
        context, "old",
        "forced number keeps the sequence interpretation"
    );
    let (context, _, _) = store
        .thread_handle_with_cursor("1", Some((1, false)), Page::default(), || 3)
        .unwrap();
    assert_eq!(context, "new-context", "literal ids keep precedence");
    let mut reader =
        Reader::open(&path, "0192f3a4-0000-7000-8000-000000000c01", Some("start")).unwrap();
    let mut numeric_exists = false;
    let mut history = BTreeMap::new();
    loop {
        let page = reader.poll(256).unwrap();
        for event in page.events {
            if event.data["message"]["messageId"] == "1" {
                numeric_exists = true;
            }
            history.insert(
                event.cursor,
                if numeric_exists { "new-context" } else { "old" },
            );
        }
        if !page.more {
            break;
        }
    }
    for (cursor, context) in snapshots {
        assert_eq!(
            history.get(&cursor).copied(),
            Some(context.as_str()),
            "handle interpretation must match the cursor's history"
        );
    }
}

#[test]
fn fault_ids_and_new_fault_conversations_are_reserved_to_mdkg_senders() {
    let dir = Scratch::new("reserved-fault-id");
    let mut s = dir.store();
    let to = || To::Mailboxes(vec!["b".into()]);
    for id in ["fault.x.r0", "FAULT.x.r0", "Fault.y"] {
        assert!(
            matches!(
                s.send(&post(id, "a", to(), "preclaim", 1)),
                Err(MailError::ReservedId)
            ),
            "{id}"
        );
    }
    let mut named = post("m1", "a", to(), "new conversation", 1);
    named.context_id = Some("fault.x.r0".into());
    assert!(matches!(s.send(&named), Err(MailError::ReservedId)));
    assert!(inbox(&mut s, "b", None).is_empty(), "nothing was stored");
    // mdkg's own sender takes the id, and a reply may then join its
    // conversation by naming it.
    let mut fault = post("fault.x.r0", "mdkg:supervisor", to(), "fault", 2);
    fault.sender_mailboxes = Vec::new();
    s.send(&fault).unwrap();
    let mut reply = post("m2", "b", To::Mailboxes(vec!["c".into()]), "seen", 3);
    reply.reference_ids = vec!["fault.x.r0".into()];
    reply.context_id = Some("fault.x.r0".into());
    s.send(&reply).unwrap();
}

#[test]
fn an_empty_kind_list_hides_only_receipts_and_keeps_unknown_kinds() {
    let dir = Scratch::new("kinds");
    let mut s = dir.store();
    for (id, kind, n) in [("n1", "note", 1), ("r1", "receipt", 2), ("x1", "x_new", 3)] {
        let mut out = post(id, "a", To::Mailboxes(vec!["b".into()]), "hi", n);
        out.kind = kind.into();
        s.send(&out).unwrap();
    }
    // A kind a later build added still reads; a receipt is left out.
    assert_eq!(inbox(&mut s, "b", None), vec!["n1", "x1"]);
    let named = |s: &mut Store, kinds: &[&str]| -> Vec<String> {
        s.inbox(&InboxQuery {
            mailboxes: vec!["b".into()],
            kinds: kinds.iter().map(|k| k.to_string()).collect(),
            ..InboxQuery::default()
        })
        .unwrap()
        .messages
        .into_iter()
        .map(|m| m.message_id)
        .collect()
    };
    assert_eq!(named(&mut s, &["receipt"]), vec!["r1"]);
    assert_eq!(named(&mut s, &["x_new", "receipt"]), vec!["r1", "x1"]);
    // `status` counts what a plain read shows: the receipt isn't counted.
    assert_eq!(
        s.unacked(&["b".into()]).unwrap(),
        vec![("b".to_string(), 2)]
    );
}

/// The store file and its WAL as they are now, byte for byte. A missing
/// WAL reads as an empty one: SQLite's read-only open of a WAL store may
/// create an empty WAL file, which holds nothing.
fn store_bytes(path: &std::path::Path) -> (Vec<u8>, Vec<u8>) {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    (
        std::fs::read(path).expect("store file"),
        std::fs::read(wal).unwrap_or_default(),
    )
}

/// Bodies still held in the store, read without writing.
fn bodies(path: &std::path::Path) -> i64 {
    Store::open_raw_read_only(path)
        .expect("read-only open")
        .expect("a store")
        .query_row("SELECT COUNT(*) FROM msg_bodies", [], |r| r.get(0))
        .expect("body count")
}

/// Which listed messages still show their body.
fn with_body(messages: &[mdkg_coord_sqlite::mail::Message]) -> Vec<(String, bool)> {
    messages
        .iter()
        .map(|m| (m.message_id.clone(), m.parts.is_some()))
        .collect()
}

/// Pure reads (a read-only open, or `set_pure_reads`) purge nothing and
/// append no log record, yet show a body due for purging as purged, by
/// the same rule the purge deletes by: past its TTL, past its ack grace,
/// or once a human's hold is over.
#[test]
fn pure_reads_purge_nothing_and_show_due_bodies_as_purged() {
    let dir = Scratch::new("pure");
    let path = dir.0.join("mdkg").join("coord.sqlite");
    let day = 24 * 60 * 60 * 1000;
    let to_b = || To::Mailboxes(vec!["b".into()]);
    {
        let mut s = dir.store();
        s.set_ack_grace_days(3);
        s.send(&post("p", "a", to_b(), "grace", 0)).unwrap();
        let mut ttl = post("t", "a", to_b(), "ttl", 0);
        ttl.retention = Retention::Ttl(1);
        s.send(&ttl).unwrap();
        s.send(&post(
            "h",
            "a",
            To::Mailboxes(vec!["b".into(), "human:peer".into()]),
            "hold",
            0,
        ))
        .unwrap();
        s.send(&post("u", "a", to_b(), "unacked", 0)).unwrap();
        show(&mut s, "b", 1);
        s.ack(&["p".into(), "h".into()], &["b".into()], "b", None, None, 1)
            .unwrap();
    }
    let now = 7 * day;
    let query = InboxQuery {
        mailboxes: vec!["b".into()],
        all: true,
        now_ms: now,
        ..InboxQuery::default()
    };
    let expected = vec![
        ("p".to_string(), false),
        ("t".to_string(), false),
        ("h".to_string(), false),
        ("u".to_string(), true),
    ];
    let bytes = store_bytes(&path);
    let head = mdkg_coord_sqlite::events::head(&path).unwrap();
    assert_eq!(bodies(&path), 4);

    // A read-only open reads purely from the start.
    let mut reader = Store::open_read_only(&path).unwrap().unwrap();
    assert_eq!(with_body(&reader.inbox(&query).unwrap().messages), expected);
    let (_, thread, _) = reader
        .thread_with_cursor("t", Page::default(), now)
        .unwrap();
    assert_eq!(with_body(&thread), vec![("t".to_string(), false)]);
    assert!(reader.message("p", now).unwrap().parts.is_none());
    assert!(reader.message("u", now).unwrap().parts.is_some());
    assert!(reader.message("p", 3 * day).unwrap().parts.is_some());
    drop(reader);
    assert!(store_bytes(&path) == bytes, "the store is byte-identical");

    // A writable store asked for pure reads: the same, and still no purge
    // and no record (opening it for writing may write, so no byte check).
    let mut pure = dir.store();
    pure.set_pure_reads();
    assert_eq!(with_body(&pure.inbox(&query).unwrap().messages), expected);
    drop(pure);
    assert_eq!(bodies(&path), 4, "no body was purged");
    assert_eq!(mdkg_coord_sqlite::events::head(&path).unwrap(), head);

    // A plain read purges them, and lists exactly what the pure ones did.
    let mut writer = dir.store();
    assert_eq!(with_body(&writer.inbox(&query).unwrap().messages), expected);
    drop(writer);
    assert_eq!(bodies(&path), 1);
    assert_ne!(mdkg_coord_sqlite::events::head(&path).unwrap(), head);
}

#[test]
fn pending_includes_decisions_and_keeps_reply_evidence_after_purge() {
    let dir = Scratch::new("pending");
    let mut store = dir.store();
    let mut out = post(
        "choice",
        "human:operator",
        To::Mailboxes(vec!["worker".into()]),
        "choice",
        10,
    );
    out.kind = "decision".into();
    let grant = mdkg_coord_sqlite::mail::DecisionGrant {
        human: "human:operator".into(),
        source_file: "decision.md".into(),
        action: "implement".into(),
        node_ref: "decision".into(),
        node_commit: "a".repeat(40),
        node_path: "decision.md".into(),
        node_digest: "b".repeat(64),
        graph_config_path: ".mdkg/config.json".into(),
    };
    store.send_decision(&out, &grant).unwrap();
    let (pending, _) = store.pending_for_actor("worker", 0, 10, || 20).unwrap();
    assert_eq!(pending.messages[0].message_id, "choice");
    let mut reply = post(
        "answer",
        "worker",
        To::Mailboxes(vec!["human:operator".into()]),
        "answer",
        30,
    );
    reply.reference_ids = vec!["choice".into()];
    store.send(&reply).unwrap();
    show(&mut store, "human:operator", 31);
    store
        .ack(
            &["answer".into()],
            &["human:operator".into()],
            "human:operator",
            None,
            None,
            32,
        )
        .unwrap();
    assert!(store.message("answer", 40).unwrap().parts.is_none());
    let (pending, _) = store.pending_for_actor("worker", 0, 10, || 40).unwrap();
    assert!(pending.messages.is_empty());
}

#[test]
fn message_thread_pages_follow_only_channel_ancestors_and_descendants() {
    let dir = Scratch::new("thread-pages");
    let mut store = dir.store();
    store
        .room_create("dev", "sender", &["worker".into()], 0)
        .unwrap();
    for (id, parent, channel) in [
        ("noise", None, true),
        ("parent", None, true),
        ("trigger", Some("parent"), true),
        ("sibling", Some("parent"), true),
        ("child", Some("trigger"), true),
        ("cross", Some("child"), false),
    ] {
        let mut out = post(
            id,
            "sender",
            if channel {
                To::Room("dev".into())
            } else {
                To::Mailboxes(vec!["worker".into()])
            },
            "body",
            1,
        );
        out.reference_ids = parent.into_iter().map(String::from).collect();
        store.send(&out).unwrap();
    }
    let (_, first, total) = store.message_thread_page("trigger", 0, 2, 2).unwrap();
    assert_eq!(total, 4);
    assert_eq!(
        first
            .iter()
            .map(|m| m.message_id.as_str())
            .collect::<Vec<_>>(),
        ["parent", "trigger"]
    );
    let (_, second, total) = store
        .message_thread_page("trigger", first.last().unwrap().seq, 2, 2)
        .unwrap();
    assert_eq!(total, 4);
    assert_eq!(
        second
            .iter()
            .map(|m| m.message_id.as_str())
            .collect::<Vec<_>>(),
        ["child", "cross"]
    );
    let (_, direct, _) = store.message_thread_page("cross", 0, 2, 2).unwrap();
    assert_eq!(
        direct
            .iter()
            .map(|m| m.message_id.as_str())
            .collect::<Vec<_>>(),
        ["cross"]
    );
}

#[test]
fn pending_answers_require_a_delivered_sender_or_importing_writer() {
    let dir = Scratch::new("pending-sender");
    let mut store = dir.store();
    for (id, recipient) in [("ask", "worker"), ("role-ask", "reviewer")] {
        let mut out = post(
            id,
            "asker",
            To::Mailboxes(vec![recipient.into()]),
            "question",
            0,
        );
        out.kind = "question".into();
        store.send(&out).unwrap();
    }
    let mut nudge = post(
        "nudge",
        "asker",
        To::Mailboxes(vec!["worker".into()]),
        "still waiting",
        1,
    );
    nudge.reference_ids = vec!["ask".into()];
    store.send(&nudge).unwrap();
    assert_eq!(
        store
            .pending_for_actor("worker", 0, 10, || 2)
            .unwrap()
            .0
            .messages
            .len(),
        1
    );
    let mut imported = post(
        "imported",
        "external:run",
        To::Mailboxes(vec!["asker".into()]),
        "answer",
        2,
    );
    imported.reference_ids = vec!["ask".into()];
    imported.via = Some("worker".into());
    imported.sender_mailboxes = vec!["worker".into()];
    store.send(&imported).unwrap();
    assert!(
        store
            .pending_for_actor("worker", 0, 10, || 3)
            .unwrap()
            .0
            .messages
            .is_empty()
    );
    let mut role_answer = post(
        "role-answer",
        "reviewer",
        To::Mailboxes(vec!["asker".into()]),
        "answer",
        3,
    );
    role_answer.reference_ids = vec!["role-ask".into()];
    store.send(&role_answer).unwrap();
    assert!(
        store
            .pending_for_actor("reviewer", 0, 10, || 4)
            .unwrap()
            .0
            .messages
            .is_empty()
    );
}

mod look {
    //! The pure look a waiter makes between doorbell rings
    //! (`mdkg_coord_sqlite::look`).

    use super::*;
    use mdkg_coord_sqlite::look::{Look, LookError, LookQuery, Seen};

    fn path(dir: &Scratch) -> PathBuf {
        dir.0.join("mdkg").join("coord.sqlite")
    }

    fn query(after: Option<u64>) -> InboxQuery {
        InboxQuery {
            after,
            now_ms: 10,
            ..InboxQuery::default()
        }
    }

    fn look_as(look: &mut Look, actor: &str, q: &InboxQuery) -> Result<Seen, LookError> {
        look.look(
            &LookQuery {
                actor,
                mailbox: None,
                senders: &[],
                query: q,
            },
            10,
        )
    }

    fn data_version(dir: &Scratch) -> i64 {
        rusqlite::Connection::open(path(dir))
            .expect("open")
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .expect("data version")
    }

    #[test]
    fn a_look_finds_mail_skips_unchanged_stores_and_follows_the_cursor() {
        let dir = Scratch::new("look-basic");
        let mut look = Look::new(&path(&dir));
        assert_eq!(
            look_as(&mut look, "b", &query(None)).unwrap(),
            Seen::Nothing
        );
        let mut s = dir.store();
        assert_eq!(
            look_as(&mut look, "b", &query(None)).unwrap(),
            Seen::Nothing,
            "a store with no mail"
        );
        s.send(&post("m1", "a", To::Mailboxes(vec!["b".into()]), "hi", 1))
            .unwrap();
        let Seen::Mail(inbox) = look_as(&mut look, "b", &query(None)).unwrap() else {
            panic!("the look finds the mail");
        };
        assert_eq!(inbox.messages[0].message_id, "m1");
        assert_eq!(
            look_as(&mut look, "b", &query(None)).unwrap(),
            Seen::Unchanged,
            "no commit since the last look: nothing read"
        );
        s.send(&post("m2", "a", To::Mailboxes(vec!["c".into()]), "hi", 2))
            .unwrap();
        assert_eq!(
            look_as(&mut look, "b", &query(Some(inbox.cursor))).unwrap(),
            Seen::Nothing,
            "another mailbox's mail, past the cursor"
        );
    }

    /// No look holds a transaction or snapshot across a wait: with 25
    /// waiters looking between rings, a writer's TRUNCATE checkpoint
    /// completes and empties the log.
    #[test]
    fn a_checkpoint_truncates_with_25_waiters() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        use std::time::{Duration, Instant};
        let dir = Scratch::new("look-ckpt");
        let mut s = dir.store();
        s.send(&post("m0", "a", To::Mailboxes(vec!["c".into()]), "hi", 1))
            .unwrap();
        let p = path(&dir);
        let stop = AtomicBool::new(false);
        let looked = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..25 {
                scope.spawn(|| {
                    let mut look = Look::new(&p);
                    let stopped = || stop.load(SeqCst);
                    let deadline = Instant::now() + Duration::from_secs(60);
                    let waited = mdkg_coord_sqlite::wake::wait_for(
                        &p,
                        deadline,
                        None,
                        Some(&stopped),
                        &mut |_| {},
                        || {
                            looked.fetch_add(1, SeqCst);
                            look_as(&mut look, "b", &query(None))
                                .map(|seen| matches!(seen, Seen::Mail(_)).then_some(()))
                        },
                    );
                    assert!(waited.is_ok());
                });
            }
            let started = Instant::now();
            while looked.load(SeqCst) < 25 {
                assert!(started.elapsed() < Duration::from_secs(20), "waiters look");
                std::thread::sleep(Duration::from_millis(10));
            }
            // Commits the waiters look at again, none of it theirs.
            for n in 1..=5 {
                s.send(&post(
                    &format!("m{n}"),
                    "a",
                    To::Mailboxes(vec!["c".into()]),
                    "hi",
                    1 + n,
                ))
                .unwrap();
                std::thread::sleep(Duration::from_millis(50));
            }
            // The waiters looked at them (a ring, or the poll where the
            // doorbell can't arm), and block again.
            while looked.load(SeqCst) < 50 {
                assert!(
                    started.elapsed() < Duration::from_secs(30),
                    "waiters look again"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(Duration::from_millis(100));
            let writer = rusqlite::Connection::open(&p).expect("open");
            let (busy, log, _done): (i64, i64, i64) = writer
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .expect("checkpoint");
            stop.store(true, SeqCst);
            assert_eq!(busy, 0, "no waiter holds a snapshot");
            assert_eq!(log, 0, "the log is truncated");
        });
    }

    #[test]
    fn looks_are_pure_reads() {
        let dir = Scratch::new("look-pure");
        let mut s = dir.store();
        s.send(&post("m1", "a", To::Mailboxes(vec!["b".into()]), "hi", 1))
            .unwrap();
        let before = data_version(&dir);
        let mut look = Look::new(&path(&dir));
        for _ in 0..100 {
            assert!(matches!(
                look_as(&mut look, "b", &query(None)).unwrap(),
                Seen::Mail(_) | Seen::Unchanged
            ));
        }
        assert_eq!(data_version(&dir), before, "a look commits nothing");
        // Nothing was marked shown, so the mail can't be acked yet.
        assert!(matches!(
            s.ack(&["m1".into()], &["b".into()], "b", None, Some("done"), 20),
            Err(MailError::NotShown(_))
        ));
    }

    #[test]
    fn a_look_takes_msg_waits_whole_selection() {
        let dir = Scratch::new("look-select");
        let mut s = dir.store();
        s.send(&post(
            "h1",
            "a",
            To::Mailboxes(vec!["human:pat".into()]),
            "hi",
            1,
        ))
        .unwrap();
        s.send(&post("m1", "a", To::Mailboxes(vec!["b".into()]), "hi", 2))
            .unwrap();
        let mut look = Look::new(&path(&dir));
        let q = query(None);
        let mut select = |mailbox: Option<&str>, senders: &[String]| {
            look.close();
            look.look(
                &LookQuery {
                    actor: "b",
                    mailbox,
                    senders,
                    query: &q,
                },
                10,
            )
        };
        let Seen::Mail(human) = select(Some("human:pat"), &[]).unwrap() else {
            panic!("a person's mailbox, selected");
        };
        assert_eq!(human.messages[0].message_id, "h1");
        assert!(matches!(
            select(Some("role:reviewer"), &[]),
            Err(LookError::Mail(MailError::MailboxNotHeld { .. }))
        ));
        assert_eq!(select(None, &["z".into()]).unwrap(), Seen::Nothing);
        assert!(matches!(
            select(None, &["a".into()]).unwrap(),
            Seen::Mail(_)
        ));
    }

    #[test]
    fn a_replaced_store_resets_and_a_newer_one_is_never_read() {
        let dir = Scratch::new("look-versions");
        let s = dir.store();
        let mut look = Look::new(&path(&dir));
        assert_eq!(
            look_as(&mut look, "b", &query(None)).unwrap(),
            Seen::Nothing
        );
        drop(s);
        for suffix in ["", "-wal", "-shm"] {
            let mut file = path(&dir).into_os_string();
            file.push(suffix);
            std::fs::remove_file(file).ok();
        }
        let mut s = dir.store();
        assert_eq!(look_as(&mut look, "b", &query(None)).unwrap(), Seen::Reset);
        assert_eq!(
            look_as(&mut look, "b", &query(None)).unwrap(),
            Seen::Nothing
        );
        // A newer build moves the schema during the wait: the next look's
        // own transaction refuses it.
        s.send(&post("m1", "a", To::Mailboxes(vec!["b".into()]), "hi", 1))
            .unwrap();
        rusqlite::Connection::open(path(&dir))
            .expect("open")
            .execute("UPDATE meta SET value = '999' WHERE key = 'schema'", [])
            .expect("newer schema");
        assert!(matches!(
            look_as(&mut look, "b", &query(None)),
            Err(LookError::Newer(_))
        ));
        // And at the open.
        assert!(matches!(
            look_as(&mut Look::new(&path(&dir)), "b", &query(None)),
            Err(LookError::Newer(_))
        ));
    }

    /// An ordinary writer never blocks a WAL reader: a connection holding
    /// the store in exclusive locking mode does.
    #[test]
    fn a_store_held_exclusively_is_a_busy_look() {
        let dir = Scratch::new("look-busy");
        drop(dir.store());
        let holder = rusqlite::Connection::open(path(&dir)).expect("open");
        holder
            .execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
            .expect("hold");
        let plain = rusqlite::Connection::open(path(&dir)).expect("open");
        assert!(
            plain
                .query_row("SELECT count(*) FROM meta", [], |r| r.get::<_, i64>(0))
                .is_err(),
            "the fixture keeps other readers out"
        );
        let mut look = Look::new(&path(&dir));
        assert!(matches!(
            look_as(&mut look, "b", &query(None)),
            Err(LookError::Store(_))
        ));
        drop(holder);
    }
}

#[cfg(unix)]
mod targeted_rings {
    //! A commit rings only the waiters of the mailboxes it delivered to,
    //! plus the watchers (`mdkg_coord_sqlite::wake`).

    use super::*;
    use mdkg_coord::{Command, Mode, Outcome, Scope};
    use mdkg_coord_sqlite::wake::{Waiter, Woke, last_rung_here};
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// Under `/tmp`, so the doorbell's socket paths fit beside the store.
    struct Short(PathBuf);
    impl Short {
        fn new() -> Self {
            let dir = temp::create_in(
                Path::new("/tmp"),
                "mtr",
                &std::sync::atomic::AtomicU64::new(0),
            )
            .expect("dir");
            Self(dir)
        }
        fn path(&self) -> PathBuf {
            self.0.join("coord.sqlite")
        }
        fn store(&self) -> Store {
            Store::open_with(&self.path(), 1_000, Upgrade::Allow).expect("store")
        }
    }
    impl Drop for Short {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    /// Not rung: the wait runs to its short deadline.
    fn quiet(w: &mut Waiter) {
        let until = Instant::now() + Duration::from_millis(300);
        assert_eq!(w.wait(until, None), Woke::Deadline);
    }

    fn armed(path: &Path, mailbox: Option<&str>) -> Waiter {
        let mut w = Waiter::arm_for(path, mailbox);
        assert!(!w.polls(), "{:?}", w.take_notes());
        w
    }

    fn claim(owner: &str, scope: &str) -> Command {
        Command::Claim {
            owner: owner.into(),
            scope: Scope::new(scope),
            mode: Mode::Exclusive,
            now: 10,
            request: None,
            node: None,
            branch: None,
        }
    }

    #[test]
    fn a_send_rings_only_its_recipients_waiters_and_the_watchers() {
        let dir = Short::new();
        let mut store = dir.store();
        let path = dir.path();
        let mut a = armed(&path, Some("a"));
        let mut b = armed(&path, Some("b"));
        let mut c = armed(&path, Some("c"));
        let mut watcher = armed(&path, None);
        store
            .send(&post("m1", "x", To::Mailboxes(vec!["b".into()]), "hi", 10))
            .expect("send");
        assert_eq!(last_rung_here(), Some(2), "b's waiter and the watcher");
        assert_eq!(b.wait(soon(), None), Woke::Rung);
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        quiet(&mut a);
        quiet(&mut c);
    }

    #[test]
    fn a_lease_renewal_rings_no_mail_waiter() {
        let dir = Short::new();
        let mut store = dir.store();
        let path = dir.path();
        let lease = match store.execute(&claim("a", "w/fix-login.md")).expect("claim") {
            Outcome::Lease { lease } => lease,
            other => panic!("{other:?}"),
        };
        let mut a = armed(&path, Some("a"));
        let mut watcher = armed(&path, None);
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease,
                now: 20,
            })
            .expect("renew");
        assert_eq!(last_rung_here(), Some(1), "the watcher only");
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        quiet(&mut a);
        store
            .send(&post("m1", "x", To::Mailboxes(vec!["a".into()]), "hi", 30))
            .expect("send");
        assert_eq!(a.wait(soon(), None), Woke::Rung);
        // Reading it (which marks it shown) and acking it show no one new
        // mail either.
        assert_eq!(show(&mut store, "a", 35), ["m1"]);
        assert_eq!(last_rung_here(), Some(1), "the watcher only");
        store
            .ack(&["m1".into()], &["a".into()], "a", None, None, 40)
            .expect("ack");
        assert_eq!(last_rung_here(), Some(1), "the watcher only");
        quiet(&mut a);
    }

    /// A role's mailbox is read by whoever holds the role: taking one rings
    /// every waiter, renewing it rings the watchers only, and mail to it
    /// rings the role's waiters and its holders', plus the watchers.
    #[test]
    fn a_role_taken_rings_everyone_and_its_mail_rings_its_holders() {
        let dir = Short::new();
        let mut store = dir.store();
        let path = dir.path();
        let mut a = armed(&path, Some("a"));
        let mut b = armed(&path, Some("b"));
        let mut role = armed(&path, Some("role:reviewer"));
        let mut watcher = armed(&path, None);
        let lease = match store.execute(&claim("a", "role:reviewer")).expect("role") {
            Outcome::Lease { lease } => lease,
            other => panic!("{other:?}"),
        };
        assert_eq!(last_rung_here(), Some(4));
        for w in [&mut a, &mut b, &mut role, &mut watcher] {
            assert_eq!(w.wait(soon(), None), Woke::Rung);
        }
        store
            .execute(&Command::Heartbeat {
                owner: "a".into(),
                lease,
                now: 20,
            })
            .expect("renew");
        assert_eq!(last_rung_here(), Some(1), "the watcher only");
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        store
            .send(&post(
                "m1",
                "x",
                To::Mailboxes(vec!["role:reviewer".into()]),
                "hi",
                30,
            ))
            .expect("send");
        assert_eq!(
            last_rung_here(),
            Some(3),
            "a, the role's waiter and the watcher"
        );
        assert_eq!(a.wait(soon(), None), Woke::Rung);
        assert_eq!(role.wait(soon(), None), Woke::Rung);
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        quiet(&mut b);
    }
}

/// A claim of `role` by `owner` at `now`, as `mdkg claim role:<name>` makes
/// it: the store's lease time (1 s in [`Scratch::store`]) from `now`.
fn hold(s: &mut Store, owner: &str, role: &str, now: u64) {
    s.execute(&mdkg_coord::Command::Claim {
        owner: owner.into(),
        scope: mdkg_coord::Scope::new(role),
        mode: mdkg_coord::Mode::Exclusive,
        now,
        request: None,
        node: None,
        branch: None,
    })
    .expect("claim");
}

/// Role reads, in the store: the holder of `role:orchestrator` reads and
/// acks mailbox `orchestrator` by naming it, checked in the read's and the
/// ack's own snapshot, so a read or ack after the lease's deadline is
/// refused, as is anyone without it.
#[test]
fn the_orchestrator_role_holder_reads_and_acks_its_mailbox_while_it_holds_the_role() {
    let dir = Scratch::new("role-mailbox");
    let mut s = dir.store();
    // This test's own clock decides: the lock never waits here.
    s.set_role_clock(|| 0);
    let to = || To::Mailboxes(vec!["orchestrator".into()]);
    s.send(&post("q1", "lane", to(), "q1", 1)).expect("q1");
    s.send(&post("q2", "lane", to(), "q2", 2)).expect("q2");
    let q = |now_ms| InboxQuery {
        now_ms,
        ..InboxQuery::default()
    };
    let read = |s: &mut Store, actor: &str, now: u64| {
        s.inbox_from_for_actor(&q(now), &[], actor, Some("orchestrator"), || now)
    };
    let not_held = |r: Result<_, MailError>| matches!(r, Err(MailError::MailboxNotHeld { .. }));
    // Without the role: no read, and no ack even with the mailbox passed.
    assert!(not_held(read(&mut s, "host", 10).map(|_| ())));
    show(&mut s, "orchestrator", 10);
    assert!(not_held(
        s.ack(
            &["q1".into()],
            &["orchestrator".into()],
            "host",
            None,
            None,
            11
        )
        .map(|_| ())
    ));
    // The holder reads it by name, and acks as itself.
    hold(&mut s, "host", "role:orchestrator", 100);
    let (inbox, mailboxes) = read(&mut s, "host", 200).expect("read");
    assert_eq!(mailboxes, ["orchestrator"]);
    assert_eq!(inbox.messages.len(), 2);
    let acked = s
        .ack(
            &["q1".into()],
            &["orchestrator".into()],
            "host",
            None,
            None,
            300,
        )
        .expect("ack");
    assert_eq!(
        acked.acked,
        [("q1".to_string(), "orchestrator".to_string())]
    );
    // Never among its own mailboxes: its default read is unchanged.
    let (_, own) = s
        .inbox_from_for_actor(&q(300), &[], "host", None, || 300)
        .expect("own");
    assert_eq!(own, ["host", "role:orchestrator"]);
    // Past the lease's deadline (claimed at 100 for 1 s), in the same
    // store: refused, read and ack alike, with nothing acked.
    assert!(not_held(read(&mut s, "host", 1_200).map(|_| ())));
    assert!(not_held(
        s.ack(
            &["q2".into()],
            &["orchestrator".into()],
            "host",
            None,
            None,
            1_200
        )
        .map(|_| ())
    ));
    assert!(not_held(
        s.ack_through(10, &[], &["orchestrator".into()], "host", None, None, 1_200)
            .map(|_| ())
    ));
    // The mailbox's own actor needs no role.
    let acked = s
        .ack(
            &["q2".into()],
            &["orchestrator".into()],
            "orchestrator",
            None,
            None,
            1_300,
        )
        .expect("own ack");
    assert_eq!(acked.acked.len(), 1);
    // Only mailbox `orchestrator` opens by role: a `role:lane` holder
    // doesn't read mailbox `lane`.
    s.send(&post(
        "l1",
        "host",
        To::Mailboxes(vec!["lane".into()]),
        "l1",
        1_400,
    ))
    .expect("l1");
    hold(&mut s, "host", "role:lane", 1_400);
    assert!(not_held(
        s.inbox_from_for_actor(&q(1_500), &[], "host", Some("lane"), || 1_500)
            .map(|_| ())
    ));
}

/// Role reads: a forward from mailbox `orchestrator` reads and acks it, so
/// it takes the live role as an ack does; and a role ack or forward is
/// checked by the clock read once the write lock is held, so one that
/// waited past the lease's deadline is refused even though the caller's own
/// time was inside it.
#[test]
fn a_role_ack_or_forward_is_checked_once_the_write_lock_is_held() {
    let dir = Scratch::new("role-mailbox-late");
    let mut s = dir.store();
    s.set_role_clock(|| 0);
    let to = || To::Mailboxes(vec!["orchestrator".into()]);
    let (q1, _) = s.send(&post("q1", "lane", to(), "q1", 1)).expect("q1");
    let (q2, _) = s.send(&post("q2", "lane", to(), "q2", 2)).expect("q2");
    show(&mut s, "orchestrator", 10);
    let mailbox = vec!["orchestrator".to_string()];
    let src = |m: &mdkg_coord_sqlite::mail::Message| (m.message_id.clone(), m.digest.clone());
    let fwd = |id: &str| {
        let mut out = post(id, "host", To::Mailboxes(vec!["lane".into()]), "fwd", 20);
        out.sender_mailboxes = vec!["host".into()];
        out
    };
    let not_held = |r: Result<(), MailError>| matches!(r, Err(MailError::MailboxNotHeld { .. }));
    // Without the role: no forward, so nothing sent and nothing acked.
    assert!(not_held(
        s.forward(&fwd("f1"), &[src(&q1)], &mailbox, "host", None, 20)
            .map(|_| ())
    ));
    // The holder forwards, and acks the source as itself.
    hold(&mut s, "host", "role:orchestrator", 100);
    let (_, acked) = s
        .forward(&fwd("f2"), &[src(&q1)], &mailbox, "host", None, 200)
        .expect("forward");
    assert_eq!(
        acked.acked,
        [("q1".to_string(), "orchestrator".to_string())]
    );
    // The caller's time (300) is inside the lease, claimed at 100 for 1 s,
    // but the lock came at 1 200: refused, ack and forward alike.
    s.set_role_clock(|| 1_200);
    assert!(not_held(
        s.ack(&["q2".into()], &mailbox, "host", None, None, 300)
            .map(|_| ())
    ));
    assert!(not_held(
        s.ack_through(10, &[], &mailbox, "host", None, None, 300)
            .map(|_| ())
    ));
    assert!(not_held(
        s.forward(&fwd("f3"), &[src(&q2)], &mailbox, "host", None, 300)
            .map(|_| ())
    ));
    assert_eq!(inbox(&mut s, "orchestrator", None), ["q2"], "q2 unacked");
    assert_eq!(inbox(&mut s, "lane", None), ["f2"], "only f2 sent");
}

/// A store at `dir` with `n` messages from `a` to mailbox `b`, each listed
/// to `b` (shown), so `b` may ack them; returns their ids, oldest first.
fn scale_store(dir: &std::path::Path, n: usize) -> (Store, Vec<String>) {
    let mut s = Store::open_with(&dir.join("coord.sqlite"), 1_000, Upgrade::Allow).expect("store");
    let to = To::Mailboxes(vec!["b".into(), "c".into()]);
    let ids: Vec<String> = (0..n).map(|i| format!("m{i}")).collect();
    for (i, id) in ids.iter().enumerate() {
        s.send(&post(id, "a", to.clone(), "body", i as u64 + 1))
            .expect("send");
    }
    show(&mut s, "b", 10_000_000);
    (s, ids)
}

/// Ack and read timings on a mailbox of 5k messages, the drain's store also
/// holding 5k headers of expired history (bodies gone, purge time left).
/// Ignored by default; run it with `cargo test --release -p
/// mdkg-coord-sqlite --test mail -- --ignored --nocapture
/// ack_and_read_at_5k`. `MDKG_ACK_BENCH_DIR` names the scratch folder (else
/// the temp folder), `MDKG_ACK_BENCH_RUNS` the run count (5) and
/// `MDKG_ACK_BENCH_N` the mailbox size (5000).
#[test]
#[ignore = "a timing, not a check: run by hand for ACKEXACT's measurement"]
fn ack_and_read_at_5k() {
    use std::time::Instant;
    let env = |k: &str, d: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(d)
    };
    let n = env("MDKG_ACK_BENCH_N", 5_000);
    let runs = env("MDKG_ACK_BENCH_RUNS", 5);
    let parent =
        std::env::var_os("MDKG_ACK_BENCH_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    std::fs::create_dir_all(&parent).expect("bench dir");
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1e3;
    for run in 0..runs {
        let dir = temp::create_in(&parent, "ackexact", &std::sync::atomic::AtomicU64::new(0))
            .expect("scratch");
        let b = vec!["b".to_string()];
        let now = 20_000_000;
        // The read path: the whole mailbox in one listing, and 100 shows.
        let (mut s, ids) = scale_store(&dir.join("drain"), n);
        let t = Instant::now();
        let all = s
            .inbox(&InboxQuery {
                mailboxes: b.clone(),
                all: true,
                now_ms: now,
                ..InboxQuery::default()
            })
            .expect("inbox");
        let read = ms(t);
        assert_eq!(all.messages.len(), n, "the listing read every message");
        assert!(all.messages.iter().all(|m| m.deliveries.len() == 2));
        let t = Instant::now();
        for id in ids.iter().step_by((n / 100).max(1)) {
            assert_eq!(&s.message(id, now).expect("show").message_id, id);
        }
        let show = ms(t);
        // Expired history: as many headers again whose bodies are gone,
        // with the purge time an older build left on them.
        {
            let raw = rusqlite::Connection::open(dir.join("drain").join("coord.sqlite"))
                .expect("raw store");
            raw.execute(
                "WITH RECURSIVE k(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM k WHERE x < ?1)
                 INSERT INTO msg_messages(message_id, context_id, kind, sender, reference_ids,
                     digest, request_digest, size, retention, sent_ms, purge_after_ms)
                 SELECT 'h'||x, 'history', 'note', 'a', '[]', '', '', 0, 'ttl', 1, 1 FROM k",
                rusqlite::params![n as i64],
            )
            .expect("history");
        }
        // Drain: one ack call per message, as a caller acking each.
        let t = Instant::now();
        for id in &ids {
            let acked = s
                .ack(std::slice::from_ref(id), &b, "b", None, None, now)
                .expect("ack");
            assert_eq!(acked.acked.len(), 1);
        }
        let drain = ms(t);
        assert!(inbox(&mut s, "b", None).is_empty(), "every message acked");
        drop(s);
        // One call acking every id, and one acking through the last.
        let (mut s, ids) = scale_store(&dir.join("batch"), n);
        let t = Instant::now();
        let acked = s.ack(&ids, &b, "b", None, None, now).expect("ack all");
        let batch = ms(t);
        assert_eq!(acked.acked.len(), n);
        drop(s);
        let (mut s, _) = scale_store(&dir.join("through"), n);
        let t = Instant::now();
        let (acked, skipped) = s
            .ack_through(u64::MAX >> 1, &[], &b, "b", None, None, now)
            .expect("ack through");
        let through = ms(t);
        assert_eq!((acked.acked.len(), skipped.len()), (n, 0));
        drop(s);
        std::fs::remove_dir_all(&dir).ok();
        println!(
            "ackexact n={n} run={run} read_all_ms={read:.1} show100_ms={show:.1} \
             drain_ms={drain:.1} per_ack_us={:.1} batch_ms={batch:.1} through_ms={through:.1}",
            drain * 1e3 / n as f64
        );
    }
}

/// A purged body leaves no purge time behind, and a time an older build
/// left on a purged body is cleared by the next mail write, so retained
/// history never costs a later purge.
#[test]
fn purged_bodies_leave_no_purge_time() {
    let dir = Scratch::new("purge-time");
    let mut s = dir.store();
    let day = 24 * 60 * 60 * 1000;
    for id in ["t1", "t2"] {
        let mut ttl = post(id, "a", To::Mailboxes(vec!["b".into()]), "x", 0);
        ttl.retention = Retention::Ttl(1);
        s.send(&ttl).unwrap();
    }
    s.send(&post("p", "a", To::Mailboxes(vec!["b".into()]), "y", 0))
        .unwrap();
    show(&mut s, "b", 1);
    // A write a day later purges the TTL bodies; the ack purges `p`'s.
    let acked = s
        .ack(&["p".into()], &["b".into()], "b", None, None, day)
        .unwrap();
    assert_eq!(acked.purged, ["p"]);
    let raw = rusqlite::Connection::open(dir.0.join("mdkg").join("coord.sqlite")).unwrap();
    let timed = |raw: &rusqlite::Connection| -> i64 {
        raw.query_row(
            "SELECT count(*) FROM msg_messages WHERE purge_after_ms IS NOT NULL",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert!(s.message("t1", day).unwrap().parts.is_none(), "purged");
    assert_eq!(timed(&raw), 0, "no purged body keeps a time");
    // What an older build left: purged bodies with their times.
    raw.execute("UPDATE msg_messages SET purge_after_ms = 5", [])
        .unwrap();
    assert_eq!(timed(&raw), 3);
    s.send(&post("q", "a", To::Mailboxes(vec!["b".into()]), "z", day))
        .unwrap();
    show(&mut s, "b", day);
    s.ack(&["q".into()], &["b".into()], "b", None, None, day)
        .unwrap();
    assert_eq!(timed(&raw), 0, "the next write's purge cleared them");
    assert!(s.message("t2", day).unwrap().parts.is_none());
}

/// A delivery its sender superseded, by `--supersedes` or by `--slot`,
/// after its recipient was shown it, keeps mdkg's own ack, and the
/// recipient's ack of it (alone, or overlapping with mail it may ack)
/// reports it skipped as `superseded`, never in `acked`, on every retry. A
/// delivery the recipient acked before the supersession stays acked by it,
/// and acking it again still answers `acked`.
#[test]
fn an_ack_of_superseded_mail_is_skipped_never_acked() {
    use mdkg_coord_sqlite::ledger::{ExpiryPolicy, SendFlow};
    let dir = Scratch::new("superseded-ack");
    let mut s = dir.store();
    let send = |s: &mut Store, id: &str, supersedes: &[&str], slot: Option<&str>, now| {
        let flow = SendFlow {
            supersedes: supersedes.iter().map(|x| (*x).to_owned()).collect(),
            slot: slot.map(str::to_owned),
            ..SendFlow::default()
        };
        let out = post(id, "a", To::Mailboxes(vec!["b".into()]), id, now);
        let policy = ExpiryPolicy::default();
        s.send_flow(&out, &flow, &policy, &mut |_, _| Ok(()))
            .expect(id)
            .2
            .superseded
    };
    let b = || vec!["b".to_string()];
    let names = |ids: &[&str]| ids.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
    send(&mut s, "old", &[], None, 1_000);
    send(&mut s, "kept", &[], None, 1_000);
    send(&mut s, "brief-1", &[], Some("brief"), 1_000);
    show(&mut s, "b", 1_100);
    // b acks `kept` before its sender supersedes it.
    let first = s
        .ack(&names(&["kept"]), &b(), "b", None, None, 1_150)
        .expect("ack kept");
    assert_eq!(first.acked, [("kept".to_string(), "b".to_string())]);
    assert!(first.skipped.is_empty(), "{first:?}");
    // The sender's supersession retires only what b hadn't acked.
    let retired = send(&mut s, "new", &["old", "kept"], None, 1_200);
    assert_eq!(retired, ["old"]);
    assert_eq!(
        send(&mut s, "brief-2", &[], Some("brief"), 1_200),
        ["brief-1"]
    );
    let marker = |s: &mut Store, id: &str| {
        let d = s.message(id, 1_300).expect(id).deliveries.remove(0);
        (d.state, d.acked_by, d.acked_via, d.outcome)
    };
    let mdkg = |by: &str| {
        let outcome = Some(format!("superseded by {by}"));
        (
            "acked".to_string(),
            Some("mdkg".to_string()),
            Some("supersede".to_string()),
            outcome,
        )
    };
    // b's overlapping ack of all three, then its retries.
    let asked = names(&["old", "kept", "brief-1"]);
    for now in [1_300, 1_400] {
        let r = s.ack(&asked, &b(), "b", None, None, now).expect("ack");
        assert_eq!(r.acked, [("kept".to_string(), "b".to_string())], "{r:?}");
        let why: Vec<(&str, &str, &str, &str)> = r
            .skipped
            .iter()
            .map(|k| {
                (
                    k.message_id.as_str(),
                    k.mailbox.as_str(),
                    k.kind.as_str(),
                    k.reason,
                )
            })
            .collect();
        assert_eq!(
            why,
            [
                ("old", "b", "note", "superseded"),
                ("brief-1", "b", "note", "superseded"),
            ]
        );
        assert!(r.purged.is_empty(), "{r:?}");
        // The supersession stands: the recipient's ack wrote nothing over it.
        assert_eq!(marker(&mut s, "old"), mdkg("new"));
        assert_eq!(marker(&mut s, "brief-1"), mdkg("brief-2"));
    }
    let kept = marker(&mut s, "kept");
    assert_eq!((kept.1.as_deref(), kept.2), (Some("b"), None));
    // A superseded delivery alone is skipped too, not refused.
    let alone = s
        .ack(&names(&["old"]), &b(), "b", None, None, 1_500)
        .expect("ack old");
    assert!(alone.acked.is_empty(), "{alone:?}");
    assert_eq!(alone.skipped.len(), 1);
}

/// An ack whose every named delivery its sender superseded changes nothing,
/// so it never purges the body: not while the grace the supersession set
/// still runs, even from a store with no grace. The body goes when that
/// grace is over, as any acked body's does.
#[test]
fn an_ack_of_only_superseded_mail_never_purges_its_body() {
    use mdkg_coord_sqlite::ledger::{ExpiryPolicy, SendFlow};
    let dir = Scratch::new("superseded-purge");
    let mut s = dir.store();
    let day = 24 * 60 * 60 * 1000;
    let b = || vec!["b".to_string()];
    s.set_ack_grace_days(7);
    s.send(&post("old", "a", To::Mailboxes(b()), "old body", 1))
        .expect("old");
    show(&mut s, "b", 2);
    let flow = SendFlow {
        supersedes: vec!["old".into()],
        ..SendFlow::default()
    };
    let new = post("new", "a", To::Mailboxes(b()), "new", 3);
    s.send_flow(&new, &flow, &ExpiryPolicy::default(), &mut |_, _| Ok(()))
        .expect("supersede");
    // The recipient's store keeps no grace; its ack changes nothing.
    s.set_ack_grace_days(0);
    let r = s
        .ack(&["old".into()], &b(), "b", None, None, day)
        .expect("ack");
    assert!(r.acked.is_empty() && r.purged.is_empty(), "{r:?}");
    assert_eq!(r.skipped.len(), 1, "{r:?}");
    let body = s.message("old", day).expect("old").parts;
    assert!(body.is_some(), "the supersession's grace still runs");
    // Past the grace the next write purges it, as for any acked body.
    s.ack(&["old".into()], &b(), "b", None, None, 8 * day)
        .expect("ack");
    assert!(s.message("old", 8 * day).expect("old").parts.is_none());
}

/// An actor's ack never forges mdkg's supersession marker (`via`
/// `supersede` as `mdkg`), so a recipient's own ack is never later taken
/// for a supersession; nothing is acked.
#[test]
fn an_ack_never_forges_the_supersession_marker() {
    let dir = Scratch::new("superseded-forge");
    let mut s = dir.store();
    let b = || vec!["b".to_string()];
    s.send(&post("m", "a", To::Mailboxes(b()), "m", 1))
        .expect("send");
    show(&mut s, "b", 2);
    let forged = s.ack(&["m".into()], &b(), "mdkg", Some("supersede"), None, 3);
    assert!(matches!(forged, Err(MailError::Store(_))), "{forged:?}");
    let through = s.ack_through(9, &[], &b(), "mdkg", Some("supersede"), None, 3);
    assert!(matches!(through, Err(MailError::Store(_))), "{through:?}");
    let ok = s
        .ack(&["m".into()], &b(), "b", Some("supersede"), None, 4)
        .expect("a recipient's own ack");
    assert_eq!(ok.acked, [("m".to_string(), "b".to_string())]);
    let again = s
        .ack(&["m".into()], &b(), "b", None, None, 5)
        .expect("again");
    assert_eq!(again.acked, ok.acked, "N2: still acked, never skipped");
}

/// Malformed `human:` spellings never receive person standing at the public
/// `Store` boundary (either as a selected mailbox or as an actor reading a
/// foreign `graph:` mailbox); canonical `mdkg_format::actor::is_person` names
/// still work.
#[test]
fn malformed_human_names_do_not_get_person_standing_in_inbox_selector() {
    let dir = Scratch::new("malformed-human-selector");
    let mut s = dir.store();
    let q = InboxQuery::default();
    for bad in ["human:", "human:Ana", "human:bad space", "human:a/b"] {
        let as_mailbox = s.inbox_from_for_actor(&q, &[], "lane-a", Some(bad), || 1);
        assert!(
            matches!(as_mailbox, Err(MailError::MailboxNotHeld { role: false })),
            "malformed selected mailbox {bad:?} must be refused: {as_mailbox:?}"
        );
        let as_actor = s.inbox_from_for_actor(&q, &[], bad, Some("graph:other"), || 1);
        assert!(
            matches!(as_actor, Err(MailError::MailboxNotHeld { role: false })),
            "malformed actor {bad:?} must not read foreign graph mailbox: {as_actor:?}"
        );
    }
    let (_, boxes) = s
        .inbox_from_for_actor(&q, &[], "lane-a", Some("human:alice"), || 1)
        .expect("canonical person mailbox");
    assert_eq!(boxes, ["human:alice"]);
    let (_, boxes) = s
        .inbox_from_for_actor(&q, &[], "human:alice", Some("graph:other"), || 1)
        .expect("canonical person reading graph mailbox");
    assert_eq!(boxes, ["graph:other"]);
}
