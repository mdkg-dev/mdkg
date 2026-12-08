//! `channel create`, `join` and `leave` as operations: one handler each
//! that every interface runs through its call (the CLI, `serve` and a
//! linked host), so a membership change starts no mdkg
//! process. A request takes the CLI's arguments by their long names: the
//! channel's `name` and the `member` mailboxes.
//!
//! Who acts is the mail actor rules' ([`super::actor`]): an agent creates,
//! joins and leaves; a human only leaves, and only as themselves; an actor
//! named `graph:*`, which an older build allowed, still leaves, so it isn't
//! held in a channel it can no longer post to. Channels are open to join;
//! only members add or remove others, and only the human removes a
//! `human:*` member (the store's rules).

use mdkg_coord_sqlite::Store;
use mdkg_format::program::BIN;
use mdkg_format::{Code, Diagnostic};
use mdkg_graph::GraphError;
use mdkg_ops::Report;
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use super::forwarding::named_list_schema;
use super::reads::{opened, refuse_read_only};
use super::{
    ChannelData, actor, check_new_mailbox, check_room, mail_error, own_mailboxes, room_record,
    usage,
};
use crate::Call;
use crate::actor::has_person_prefix;
use crate::op::{failed, list};

/// A channel command's request (`channel create|join|leave`): the
/// channel, and the mailboxes to add or remove instead of the actor (for
/// create: besides it).
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChannelRequest {
    /// The channel's name: lowercase letters, digits, `.`, `_` and `-`.
    pub name: String,
    /// Mailboxes to add or remove instead of (for create: besides) the
    /// actor. Left out, the actor alone; given, it names someone: a null
    /// or an empty list is refused, never read as the actor.
    #[serde(default, deserialize_with = "named")]
    #[schemars(
        schema_with = "named_list_schema",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub member: Vec<String>,
}

/// `member` as a request gives it ([`list`]'s forms), refused when it's
/// there but names nobody: only a request that leaves it out acts on the
/// actor alone, so a null can't remove the caller from a channel.
fn named<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    use serde::de::Error as _;
    let names = list(Value::deserialize(d)?).map_err(D::Error::custom)?;
    if names.is_empty() {
        return Err(D::Error::custom(
            "`member` names nobody: give the mailboxes, or leave it out to act as yourself",
        ));
    }
    Ok(names)
}

/// `channel create`: creates the channel as the call's actor, a member of
/// it, with the named members besides.
pub(crate) fn create(call: &Call, req: &ChannelRequest) -> Report<ChannelData> {
    let created = || {
        let actor = actor::agent(call)?;
        check_room(&req.name)?;
        check_new_mailbox(&actor)?;
        req.member.iter().try_for_each(|m| check_new_mailbox(m))?;
        let mut store = store(call)?;
        let room = store
            .room_create(&req.name, &actor, &req.member, call.now_ms())
            .map_err(mail_error)?;
        Ok(channel(&room))
    };
    reported(created().map(|data| (data, Vec::new())))
}

/// `channel join`: adds the actor, or the named members, to the channel.
pub(crate) fn join(call: &Call, req: &ChannelRequest) -> Report<ChannelData> {
    let joined = || {
        let actor = actor::agent(call)?;
        check_room(&req.name)?;
        let now = call.now_ms();
        // Names are checked on the way in; `leave` takes any current
        // member, so a name an older build allowed can still go.
        let members = or_actor(&req.member, &actor);
        members.iter().try_for_each(|m| check_new_mailbox(m))?;
        let mut store = store(call)?;
        let own = own_mailboxes(&store, &actor, now)?;
        let room = store
            .room_join(&req.name, &members, &actor, &own, now)
            .map_err(mail_error)?;
        Ok(channel(&room))
    };
    reported(joined().map(|data| (data, Vec::new())))
}

/// `channel leave`: removes the actor, or the named members, from the
/// channel. Leaving a channel you aren't in is done already: a warning.
pub(crate) fn leave(call: &Call, req: &ChannelRequest) -> Report<ChannelData> {
    reported(left(call, req))
}

fn left(call: &Call, req: &ChannelRequest) -> Result<(ChannelData, Vec<Diagnostic>), GraphError> {
    let mut store = store(call)?;
    // A human leaves a channel themselves, and removes nobody else.
    let (actor, members) = match actor::human_actor(call)? {
        Some((human, _)) => {
            check_room(&req.name)?;
            if req.member.iter().any(|m| *m != human) {
                return Err(usage(
                    Code::MsgHumanActor,
                    "a human leaves a channel only as themselves",
                )
                .with_hint("drop --member"));
            }
            (human.clone(), vec![human])
        }
        None => {
            let actor = match actor::legacy_graph_actor(call)? {
                Some(legacy) => legacy,
                None => actor::agent(call)?,
            };
            check_room(&req.name)?;
            let members = or_actor(&req.member, &actor);
            (actor, members)
        }
    };
    let leaving_self = req.member.is_empty();
    let now = call.now_ms();
    // An explicit member that isn't one is refused; the actor leaving
    // again is only warned of.
    let own = own_mailboxes(&store, &actor, now)?;
    let (room, absent) = store
        .room_leave(&req.name, &members, &actor, &own, leaving_self)
        .map_err(mail_error)?;
    let mut warnings = Vec::new();
    if !absent.is_empty() {
        let hint = if has_person_prefix(&actor) {
            "nothing to do: you aren't in this channel".to_string()
        } else {
            format!(
                "to leave as a role or another mailbox, pass --member <mailbox>; see the members with `{BIN} channel list`"
            )
        };
        warnings.push(
            Diagnostic::warning(
                Code::ChannelNotMember,
                "you aren't a member of that channel; nothing to leave",
            )
            .with_hint(hint),
        );
    }
    Ok((channel(&room), warnings))
}

/// The named members, or the actor alone when none is named.
fn or_actor(members: &[String], actor: &str) -> Vec<String> {
    if members.is_empty() {
        vec![actor.to_owned()]
    } else {
        members.to_vec()
    }
}

/// The channel as a membership change answers it.
fn channel(room: &mdkg_coord_sqlite::mail::Room) -> ChannelData {
    ChannelData {
        channel: room_record(room, None).into(),
    }
}

/// The store for a membership change: writable, opened under the graph's
/// version checks and upgrade policy.
fn store(call: &Call) -> Result<Store, GraphError> {
    refuse_read_only(call)?;
    let graph = call.graph()?;
    crate::store::unreachable_store(graph.store()?)?;
    let store = opened(call, graph.open_store()?)?;
    call.record_store_notices(&store);
    Ok(store)
}

/// A handler's report: its data with its warnings, or the refusal.
fn reported(r: Result<(ChannelData, Vec<Diagnostic>), GraphError>) -> Report<ChannelData> {
    match r {
        Ok((data, diagnostics)) => Report {
            diagnostics,
            ..Report::ok(data)
        },
        Err(e) => failed(e),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use serde_json::{Value, json};

    use super::*;
    use crate::{CallInputs, Caller, Kernel, OpenOptions, Options, Request};

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A committed checkout-mode graph with no coordinator store yet,
    /// removed when dropped.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str) -> Self {
            let dir = std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .join(format!("mdkg-channels-{name}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(dir.join(".mdkg/work")).unwrap();
            let config = json!({
                "schema_version": 3, "format_version": "0.7",
                "graph_id": "01920000-0000-7000-8000-0000000000ac",
                "work": {"location": "git"}
            });
            std::fs::write(dir.join(".mdkg/config.json"), config.to_string()).unwrap();
            std::fs::write(dir.join(".gitignore"), ".mdkg/index/\n").unwrap();
            crate::test_git::init(&dir, "main");
            git(&dir, &["config", "user.name", "Test"]);
            git(&dir, &["config", "user.email", "test@example.invalid"]);
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "-q", "-m", "seed"]);
            Self(dir)
        }

        /// `op` run through the registry's handler, as every interface
        /// runs it, by `actor` with `body` as its request.
        fn run(&self, op: &str, actor: &str, body: Value) -> crate::Report {
            let op = crate::registry::find(op).unwrap();
            let kernel = Kernel::new(Options::default());
            let graph = kernel
                .open_for(&self.0, OpenOptions::default(), op, &CallInputs::default())
                .unwrap();
            let call = graph
                .call(Caller {
                    actor: Some(actor.into()),
                    ..Caller::this_process()
                })
                .unwrap();
            call.run(op.name, &Request { op: op.name, body })
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn members(report: &crate::Report) -> Vec<String> {
        let data = report.data.as_ref().expect("data");
        serde_json::from_value(data["channel"]["members"].clone()).unwrap()
    }

    fn code(report: &crate::Report) -> Code {
        report.diagnostics[0].code
    }

    /// A request takes the members as the CLI binds them and as a query's
    /// comma-separated text, and refuses what it doesn't take.
    #[test]
    fn a_request_takes_every_interface_s_forms() {
        for body in [
            json!({"name": "dev", "member": ["a", "b"]}),
            json!({"name": "dev", "member": "a,b"}),
        ] {
            let r: ChannelRequest = serde_json::from_value(body).unwrap();
            assert_eq!(
                (r.name.as_str(), r.member),
                ("dev", vec!["a".into(), "b".into()])
            );
        }
        let none: ChannelRequest = serde_json::from_value(json!({"name": "dev"})).unwrap();
        assert!(none.member.is_empty());
        // Given, it names someone: a null or an empty list is refused.
        for nobody in [json!(null), json!([])] {
            let body = json!({"name": "dev", "member": nobody});
            assert!(
                serde_json::from_value::<ChannelRequest>(body.clone()).is_err(),
                "{body}"
            );
        }
        assert!(
            serde_json::from_value::<ChannelRequest>(json!({"name": "dev", "members": "a"}))
                .is_err()
        );
        assert!(serde_json::from_value::<ChannelRequest>(json!({"member": "a"})).is_err());
    }

    /// Create, join and leave run as registry handlers, under the mail
    /// actor rules whatever the interface: an agent creates and joins, a
    /// human only leaves, as themselves, and leaving again is a warning.
    #[test]
    fn membership_runs_through_the_registry_s_handlers() {
        let f = Fixture::new("members");
        let created = f.run(
            "channel.create",
            "lane-a",
            json!({"name": "dev", "member": "human:peer"}),
        );
        assert_eq!(created.failure, None, "{:?}", created.diagnostics);
        assert_eq!(members(&created), ["human:peer", "lane-a"]);
        let again = f.run("channel.create", "lane-b", json!({"name": "dev"}));
        assert_eq!(code(&again), Code::ChannelExists, "{again:?}");

        let joined = f.run("channel.join", "lane-b", json!({"name": "dev"}));
        assert_eq!(joined.failure, None, "{:?}", joined.diagnostics);
        assert_eq!(members(&joined), ["human:peer", "lane-a", "lane-b"]);
        let unknown = f.run("channel.join", "lane-b", json!({"name": "nope"}));
        assert_eq!(code(&unknown), Code::ChannelUnknown, "{unknown:?}");
        let bad = f.run("channel.join", "lane-b", json!({"name": "Dev"}));
        assert_eq!(bad.failure, Some(crate::ErrorKind::Usage), "{bad:?}");

        // A human neither creates nor joins, and leaves only as themselves.
        for op in ["channel.create", "channel.join"] {
            let refused = f.run(op, "human:peer", json!({"name": "dev"}));
            assert_eq!(
                refused.failure,
                Some(crate::ErrorKind::Usage),
                "{op}: {refused:?}"
            );
        }
        let other = f.run(
            "channel.leave",
            "human:peer",
            json!({"name": "dev", "member": "lane-b"}),
        );
        assert_eq!(code(&other), Code::MsgHumanActor, "{other:?}");
        let left = f.run("channel.leave", "human:peer", json!({"name": "dev"}));
        assert_eq!(left.failure, None, "{:?}", left.diagnostics);
        assert_eq!(members(&left), ["lane-a", "lane-b"]);

        let left = f.run("channel.leave", "lane-b", json!({"name": "dev"}));
        assert!(left.diagnostics.is_empty(), "{:?}", left.diagnostics);
        assert_eq!(members(&left), ["lane-a"]);
        let again = f.run("channel.leave", "lane-b", json!({"name": "dev"}));
        assert_eq!(again.failure, None, "{:?}", again.diagnostics);
        assert_eq!(code(&again), Code::ChannelNotMember);
    }

    /// A leave whose `member` names nobody (a null, as a JSON body may
    /// send it, or an empty list) is refused as usage before anything
    /// changes: it never removes the caller as a leave leaving it out does.
    #[test]
    fn a_leave_naming_nobody_removes_nobody() {
        let f = Fixture::new("nobody");
        let created = f.run(
            "channel.create",
            "lane-a",
            json!({"name": "dev", "member": "lane-b"}),
        );
        assert_eq!(created.failure, None, "{:?}", created.diagnostics);
        for nobody in [json!(null), json!([])] {
            let refused = f.run(
                "channel.leave",
                "lane-b",
                json!({"name": "dev", "member": nobody}),
            );
            assert_eq!(
                refused.failure,
                Some(crate::ErrorKind::Usage),
                "{refused:?}"
            );
            assert_eq!(code(&refused), Code::UsageInvalidArguments, "{refused:?}");
        }
        let listed = f.run("channel.join", "lane-a", json!({"name": "dev"}));
        assert_eq!(members(&listed), ["lane-a", "lane-b"], "lane-b is still in");
    }
}
