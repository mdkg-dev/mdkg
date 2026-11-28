//! The turn policy (docs/agents.md): when `mdkg agents up` wakes an
//! agent, and what bounds its turns. It lives in `.mdkg/config.json`, as
//! defaults under `agents.defaults` and per agent under
//! `agents.<name>.policy`, field by field over the 0.7.0 defaults:
//!
//! ```json
//! {"agents": {
//!   "defaults": {"loop_guard": {"turns": 10, "window_secs": 3600}},
//!   "reviewer": {"harness": "codex", "role": "reviewer",
//!                "policy": {"timeout": 900}}
//! }}
//! ```
//!
//! | Field | 0.7.0 | Later (accepted now, refused until built) |
//! |---|---|---|
//! | `trigger` | `mail`, or `manual` (a named `agents up --once` wakes it) | `schedule`, `claim`, `file-change` |
//! | `shape` | `batch` (default), or `digest` with a rendered byte budget | `until-done`, `per-message` |
//! | `session` | `fresh-per-task` (default): a turn that begins on a task its session hasn't worked starts a fresh session; `resume`: every turn resumes (`--fresh` starts over either way) | `fresh-each-turn`, `resume-until` |
//! | `loop_guard` | on: 10 automatic turns per thread per hour, then the thread pauses until a person runs the agent or the hour cools down; `false` turns it off | per-thread budgets |
//! | `concurrency` | unset: no cap; a number caps this supervisor's turns at once | per-role, per-harness caps |
//! | `timeout` | unset: none; seconds per turn | per role |
//! | `retry` | `backoff` (default): a turn that failed for a transient cause runs again on a schedule; `none`: the mail stays unacked, the next trigger retries | `escalate` |
//! | `budget` | unset: none | tokens or cost per turn or day |
//!
//! Every field takes a string (its kind) or an object with a `kind` and
//! that kind's settings, so a later option adds settings without a new
//! field. A kind no release knows is refused when the config is read; one
//! planned for later is read, and refused only by `agents up`.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use mdkg_session::digest::DIGEST_BUDGET;
use mdkg_session::error::RunError;
use mdkg_session::policy_shape::{bad, check_fields, kind, number, section};

/// A kind a later release adds, read now so the config doesn't break.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Later {
    pub field: String,
    /// The kind as written (`schedule`); the field's own `kind` says
    /// `later`.
    #[serde(rename = "later_kind")]
    pub kind: String,
    /// Its settings, as written.
    #[schemars(with = "serde_json::Value")]
    pub settings: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Trigger {
    /// Mail to the agent or its rooms wakes it.
    Mail,
    /// Run explicitly with `mdkg agents up <name> --once`.
    Manual,
    Later(Later),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Shape {
    /// One run shows the agent's unacked mail (one conversation, up to
    /// `max` messages) and replies once; mail left over wakes the next.
    Batch {
        max: usize,
    },
    /// A computed view over all unacknowledged mail.
    Digest {
        budget: usize,
    },
    Later(Later),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Session {
    /// The default: a turn resumes the agent's session, unless it begins
    /// on a task that session hasn't worked, which starts a fresh one
    /// ([`crate::turn::session`]).
    FreshPerTask,
    /// Each turn resumes the agent's session.
    Resume,
    Later(Later),
}

/// At most `turns` automatic turns per thread in any `window`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LoopGuard {
    pub turns: usize,
    #[serde(with = "secs")]
    #[schemars(with = "u64")]
    pub window: Duration,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Retry {
    /// A failed turn leaves its mail unacked; the next trigger retries.
    None,
    /// A failed turn leaves its mail unacked, and by its cause runs again
    /// on this schedule, waits for a usage cap's reset, or never retries
    /// ([`crate::supervise::retry`]).
    Backoff(Backoff),
    Later(Later),
}

/// When a turn that failed for a transient cause runs again: after each
/// of `delays` in turn, then every `every`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Backoff {
    #[serde(rename = "delays_secs", with = "secs_list")]
    #[schemars(rename = "delays_secs", with = "Vec<u64>")]
    pub delays: Vec<Duration>,
    #[serde(rename = "every_secs", with = "secs")]
    #[schemars(rename = "every_secs", with = "u64")]
    pub every: Duration,
}

/// The default schedule: 1, 5 and 15 minutes, then every 30.
impl Default for Backoff {
    fn default() -> Self {
        Self {
            delays: [60, 300, 900].map(Duration::from_secs).to_vec(),
            every: Duration::from_secs(1800),
        }
    }
}

impl Backoff {
    /// The wait before retry number `attempt` (from 0).
    pub fn delay(&self, attempt: u32) -> Duration {
        usize::try_from(attempt)
            .ok()
            .and_then(|a| self.delays.get(a))
            .copied()
            .unwrap_or(self.every)
    }
}

/// Which account an agent's turns bill: its harness's subscription login,
/// and an API key from the Keychain only for a turn `mdkg agents use-key`
/// marks, which `api_key_fallback` permits.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct Auth {
    /// Always `subscription` in 0.7.0.
    pub prefer: Prefer,
    /// Permits `mdkg agents use-key`, which bills one turn on the key. It
    /// never uses the key automatically: not for a harness that isn't
    /// logged in, and not after a usage limit (decided 2026-10-29).
    pub api_key_fallback: bool,
}

/// Which environment an agent's turns start with ([`crate::env`]): the
/// allowlist plus `allow`'s names, or with `inherit: true` the launcher's
/// whole environment less provider keys. Names only: a value is never
/// stored in config.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Env {
    /// Variable names a turn inherits besides the allowlist; a final `*`
    /// is a prefix, which never admits a credential-shaped name.
    /// `agents.defaults` and the agent's own policy add to each other.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// `true` inherits the launcher's whole environment, warned on every
    /// turn. Unset is `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit: Option<bool>,
}

impl Env {
    pub fn mode(&self) -> crate::env::Mode {
        if self.inherit == Some(true) {
            crate::env::Mode::Inherit
        } else {
            crate::env::Mode::Allowlist
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Prefer {
    #[default]
    Subscription,
}

/// An agent's policy, every field resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Policy {
    pub trigger: Trigger,
    pub shape: Shape,
    pub session: Session,
    /// `None` is off.
    pub loop_guard: Option<LoopGuard>,
    /// The most turns this supervisor runs at once; `None` is no cap.
    pub concurrency: Option<usize>,
    /// How long one turn may run; `None` is no limit.
    #[serde(with = "opt_secs")]
    #[schemars(with = "Option<u64>")]
    pub timeout: Option<Duration>,
    pub retry: Retry,
    /// Planned: tokens or cost. 0.7.0 has none, so any value is a later
    /// kind.
    pub budget: Option<Later>,
    /// Which account turns bill ([`crate::auth`]).
    pub auth: Auth,
    /// Which environment turns start with ([`crate::env`]).
    #[serde(default)]
    pub env: Env,
    /// Later kinds of `loop_guard`, `concurrency` and `timeout`, whose
    /// 0.7.0 values have no room for one: kept here, so `agents status`
    /// shows them and an agent's own value can replace a default's.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub later: Vec<Later>,
}

/// The 0.7.0 loop guard: 10 automatic turns per thread per hour.
pub const LOOP_GUARD: LoopGuard = LoopGuard {
    turns: 10,
    window: Duration::from_secs(3600),
};

/// The most messages a batch shows by default.
pub const BATCH_MAX: usize = 20;

impl Default for Policy {
    /// The defaults: the loop guard, and retry by backoff.
    fn default() -> Self {
        Self {
            trigger: Trigger::Mail,
            shape: Shape::Batch { max: BATCH_MAX },
            session: Session::FreshPerTask,
            loop_guard: Some(LOOP_GUARD),
            concurrency: None,
            timeout: None,
            retry: Retry::Backoff(Backoff::default()),
            budget: None,
            auth: Auth::default(),
            env: Env::default(),
            later: Vec::new(),
        }
    }
}

mod secs {
    use std::time::Duration;
    pub fn serialize<S: serde::Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(d.as_secs())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        <u64 as serde::Deserialize>::deserialize(d).map(Duration::from_secs)
    }
}

mod secs_list {
    use std::time::Duration;
    pub fn serialize<S: serde::Serializer>(d: &[Duration], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(d.iter().map(Duration::as_secs))
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Duration>, D::Error> {
        let secs = <Vec<u64> as serde::Deserialize>::deserialize(d)?;
        Ok(secs.into_iter().map(Duration::from_secs).collect())
    }
}

mod opt_secs {
    use std::time::Duration;
    pub fn serialize<S: serde::Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
        match d {
            Some(d) => s.serialize_some(&d.as_secs()),
            None => s.serialize_none(),
        }
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Duration>, D::Error> {
        <Option<u64> as serde::Deserialize>::deserialize(d).map(|s| s.map(Duration::from_secs))
    }
}

/// A kind this release doesn't run, which [`check_fields`] found planned
/// for later: kept, and refused by `agents up`.
fn later(field: &str, v: &Value) -> Later {
    Later {
        field: field.into(),
        kind: kind(v).0.into(),
        settings: v.clone(),
    }
}

/// `retry: backoff`'s settings over the default schedule: `delays_secs`, a
/// list of seconds (empty: straight to `every_secs`), and `every_secs`.
fn backoff(o: Option<&Map<String, Value>>) -> Backoff {
    let mut b = Backoff::default();
    let secs = |v: &Value| Duration::from_secs(number(v) as u64);
    if let Some(items) = o
        .and_then(|o| o.get("delays_secs"))
        .and_then(Value::as_array)
    {
        b.delays = items.iter().map(secs).collect();
    }
    if let Some(v) = o.and_then(|o| o.get("every_secs")).filter(|v| !v.is_null()) {
        b.every = secs(v);
    }
    b
}

/// `base` with the `env` object `v` over it: `allow` adds its names to
/// `base`'s, and a set `inherit` replaces `base`'s. A well-formed name the
/// launcher never passes (a provider key, a variable only it sets) is the
/// launcher's to refuse.
fn env(base: &Env, v: &Value) -> Result<Env, RunError> {
    let mut out = base.clone();
    let names = v
        .get("allow")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for name in names.filter_map(Value::as_str) {
        if let Some(why) = crate::env::refused_entry(name) {
            return Err(bad("env.allow", format!("{name} {why}")));
        }
        if !out.allow.iter().any(|n| n == name) {
            out.allow.push(name.to_string());
        }
    }
    if let Some(b) = v.get("inherit").and_then(Value::as_bool) {
        out.inherit = Some(b);
    }
    Ok(out)
}

impl Policy {
    /// This policy with the fields `o` sets put over it. The shape is
    /// [`check_fields`]'s alone to judge, as `config set` judges it; this
    /// reads the checked values, and refuses only what the launcher alone
    /// judges (an `env.allow` name it never passes).
    pub fn apply(mut self, o: &Map<String, Value>) -> Result<Self, RunError> {
        check_fields(o)?;
        for (field, v) in o {
            let field = field.as_str();
            // This field's value replaces a later kind set before it.
            self.later.retain(|l| l.field != field);
            // null puts the 0.7.0 default back.
            if v.is_null() {
                let d = Policy::default();
                match field {
                    "trigger" => self.trigger = d.trigger,
                    "shape" => self.shape = d.shape,
                    "session" => self.session = d.session,
                    "loop_guard" => self.loop_guard = d.loop_guard,
                    "concurrency" => self.concurrency = d.concurrency,
                    "timeout" => self.timeout = d.timeout,
                    "retry" => self.retry = d.retry,
                    "auth" => self.auth = d.auth,
                    "env" => self.env = d.env,
                    _ => self.budget = d.budget,
                }
                continue;
            }
            let (kind, s) = kind(v);
            let setting = |key: &str| s.and_then(|s| s.get(key)).map(number);
            match field {
                "trigger" => {
                    self.trigger = match kind {
                        "mail" => Trigger::Mail,
                        "manual" => Trigger::Manual,
                        _ => Trigger::Later(later(field, v)),
                    };
                }
                "shape" => {
                    self.shape = match kind {
                        "batch" => Shape::Batch {
                            max: setting("max").unwrap_or(BATCH_MAX),
                        },
                        "digest" => Shape::Digest {
                            budget: setting("budget").unwrap_or(DIGEST_BUDGET),
                        },
                        _ => Shape::Later(later(field, v)),
                    };
                }
                "session" => {
                    self.session = match kind {
                        "fresh-per-task" => Session::FreshPerTask,
                        "resume" => Session::Resume,
                        _ => Session::Later(later(field, v)),
                    };
                }
                "loop_guard" => {
                    self.loop_guard = match v {
                        Value::Bool(on) => on.then_some(LOOP_GUARD),
                        Value::String(s) if s == "off" => None,
                        Value::String(s) if s == "on" => Some(LOOP_GUARD),
                        Value::Object(o) if !o.contains_key("kind") || o["kind"] == "on" => {
                            Some(LoopGuard {
                                turns: o.get("turns").map_or(LOOP_GUARD.turns, number),
                                window: o.get("window_secs").map_or(LOOP_GUARD.window, |w| {
                                    Duration::from_secs(number(w) as u64)
                                }),
                            })
                        }
                        _ => {
                            // Kept as the field's later kind; the guard
                            // stays as it was, and `agents up` refuses the
                            // policy.
                            self.later.push(later(field, v));
                            continue;
                        }
                    };
                }
                "concurrency" | "timeout" if !v.is_number() => self.later.push(later(field, v)),
                "concurrency" => self.concurrency = Some(number(v)),
                "timeout" => self.timeout = Some(Duration::from_secs(number(v) as u64)),
                "auth" => {
                    self.auth.prefer = Prefer::Subscription;
                    self.auth.api_key_fallback = v
                        .get("api_key_fallback")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                }
                "env" => self.env = env(&self.env, v)?,
                "retry" => {
                    self.retry = match kind {
                        "none" => Retry::None,
                        "backoff" => Retry::Backoff(backoff(s)),
                        _ => Retry::Later(later(field, v)),
                    };
                }
                _ => {
                    self.budget = (kind != "none").then(|| later(field, v));
                }
            }
        }
        Ok(self)
    }

    /// An agent's policy from a parsed `.mdkg/config.json`: the 0.7.0
    /// defaults, then `agents.defaults`, then `agents.<name>.policy`.
    pub fn for_agent(config: &Value, name: &str) -> Result<Self, RunError> {
        let agents = config.get("agents");
        let mut p = Policy::default();
        if let Some(d) = section(agents.and_then(|a| a.get("defaults")), "agents.defaults")? {
            p = p.apply(d)?;
        }
        if let Some(a) = section(agents.and_then(|a| a.get(name)), &format!("agents.{name}"))?
            && let Some(own) = section(a.get("policy"), &format!("agents.{name}.policy"))?
        {
            p = p.apply(own)?;
        }
        Ok(p)
    }

    /// The later kinds this policy names, which `agents up` can't run yet.
    pub fn unsupported(&self) -> Vec<&Later> {
        let mut out = Vec::new();
        if let Trigger::Later(l) = &self.trigger {
            out.push(l);
        }
        if let Shape::Later(l) = &self.shape {
            out.push(l);
        }
        if let Session::Later(l) = &self.session {
            out.push(l);
        }
        if let Retry::Later(l) = &self.retry {
            out.push(l);
        }
        if let Some(l) = &self.budget {
            out.push(l);
        }
        out.extend(&self.later);
        out
    }

    /// Refuses a policy naming a later kind, naming each.
    pub fn check_supported(&self, agent: &str) -> Result<(), RunError> {
        let later = self.unsupported();
        if later.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = later
            .iter()
            .map(|l| format!("{} {}", l.field, l.kind))
            .collect();
        Err(RunError::usage(
            mdkg_session::error::CODE_UNSUPPORTED,
            format!(
                "{agent}'s policy names {}, which comes in a later release",
                names.join(", ")
            ),
        )
        .with_hint("remove it from .mdkg/config.json, or use a kind 0.7.0 runs (the turn policy in docs/agents.md)"))
    }

    /// The most messages one turn shows.
    pub fn batch_max(&self) -> usize {
        match self.shape {
            Shape::Batch { max } => max,
            Shape::Digest { .. } | Shape::Later(_) => BATCH_MAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn digest_is_opt_in_and_has_a_configurable_budget() {
        let batch = Policy::for_agent(&json!({}), "a").unwrap();
        assert_eq!(batch.shape, Shape::Batch { max: BATCH_MAX });
        let digest =
            Policy::for_agent(&json!({"agents":{"a":{"policy":{"shape":"digest"}}}}), "a").unwrap();
        assert_eq!(
            digest.shape,
            Shape::Digest {
                budget: DIGEST_BUDGET
            }
        );
        assert!(digest.check_supported("a").is_ok());
        let custom = Policy::for_agent(
            &json!({"agents":{"a":{"policy":{"shape":{"kind":"digest","budget":1024}}}}}),
            "a",
        )
        .unwrap();
        assert_eq!(custom.shape, Shape::Digest { budget: 1024 });
        assert!(
            Policy::for_agent(
                &json!({"agents":{"a":{"policy":{"shape":{"kind":"digest","budget":0}}}}}),
                "a"
            )
            .is_err()
        );
    }

    #[test]
    fn the_0_7_0_defaults_have_only_the_loop_guard_on() {
        let p = Policy::for_agent(&json!({}), "a").expect("defaults");
        assert_eq!(p, Policy::default());
        assert_eq!(p.trigger, Trigger::Mail);
        assert_eq!(p.batch_max(), 20);
        assert_eq!(p.session, Session::FreshPerTask);
        assert_eq!(
            p.loop_guard,
            Some(LoopGuard {
                turns: 10,
                window: Duration::from_secs(3600)
            })
        );
        assert_eq!(
            (p.concurrency, p.timeout, &p.retry, &p.budget),
            (None, None, &Retry::Backoff(Backoff::default()), &None)
        );
        assert!(p.check_supported("a").is_ok());
    }

    #[test]
    fn an_agents_policy_goes_over_the_defaults_field_by_field() {
        let cfg = json!({"agents": {
            "defaults": {"timeout": 600, "loop_guard": {"turns": 3}},
            "rev": {"harness": "codex", "policy": {"trigger": "manual", "loop_guard": null}},
        }});
        let rev = Policy::for_agent(&cfg, "rev").expect("rev");
        assert_eq!(rev.trigger, Trigger::Manual);
        assert_eq!(rev.timeout, Some(Duration::from_secs(600)));
        assert_eq!(
            rev.loop_guard,
            Some(LOOP_GUARD),
            "null is the default again"
        );
        let other = Policy::for_agent(&cfg, "other").expect("other");
        assert_eq!(other.loop_guard.map(|g| g.turns), Some(3));
        assert_eq!(
            other.loop_guard.map(|g| g.window),
            Some(Duration::from_secs(3600))
        );
        let off = Policy::for_agent(&json!({"agents": {"defaults": {"loop_guard": false}}}), "a")
            .expect("off");
        assert_eq!(off.loop_guard, None);
        let objects = Policy::for_agent(
            &json!({"agents": {"defaults": {
                "trigger": {"kind": "mail"}, "shape": {"kind": "batch", "max": 5},
                "concurrency": 2, "retry": "none", "budget": "none",
            }}}),
            "a",
        )
        .expect("objects");
        assert_eq!(objects.batch_max(), 5);
        assert_eq!(objects.concurrency, Some(2));
    }

    #[test]
    fn retry_is_backoff_by_default_with_its_schedule_and_none_turns_it_off() {
        let d = Policy::for_agent(&json!({}), "a").expect("defaults");
        let Retry::Backoff(b) = &d.retry else {
            panic!("{:?}", d.retry)
        };
        let secs: Vec<u64> = (0..5).map(|n| b.delay(n).as_secs()).collect();
        assert_eq!(secs, [60, 300, 900, 1800, 1800]);
        let own = Policy::for_agent(
            &json!({"agents": {"defaults": {"retry": "none"},
                "a": {"policy": {"retry": {"kind": "backoff", "delays_secs": [10], "every_secs": 20}}}}}),
            "a",
        )
        .expect("own");
        let Retry::Backoff(b) = &own.retry else {
            panic!("{:?}", own.retry)
        };
        assert_eq!((b.delay(0).as_secs(), b.delay(1).as_secs()), (10, 20));
        assert!(own.check_supported("a").is_ok());
        let off = Policy::for_agent(&json!({"agents": {"defaults": {"retry": "none"}}}), "a")
            .expect("off");
        assert_eq!(off.retry, Retry::None);
        for bad in [
            json!({"kind": "backoff", "max": 3}),
            json!({"kind": "backoff", "delays_secs": [0]}),
            json!({"kind": "backoff", "delays_secs": 60}),
            json!({"kind": "backoff", "every_secs": -1}),
        ] {
            let cfg = json!({"agents": {"defaults": {"retry": bad.clone()}}});
            assert!(Policy::for_agent(&cfg, "a").is_err(), "{bad}");
        }
        assert_eq!(
            serde_json::to_value(&d.retry).unwrap(),
            json!({"kind": "backoff", "delays_secs": [60, 300, 900], "every_secs": 1800})
        );
    }

    /// A fresh session per task is the default (decided 2026-11-13); an
    /// agent's own policy, in its committed definition, turns it off with
    /// `resume`, and either kind runs.
    #[test]
    fn session_defaults_to_fresh_per_task_and_an_agent_can_resume_instead() {
        let cfg = json!({"agents": {
            "defaults": {},
            "lane": {"policy": {"session": "resume"}},
            "other": {"policy": {"session": {"kind": "fresh-per-task"}}},
        }});
        for (agent, session) in [
            ("a", Session::FreshPerTask),
            ("lane", Session::Resume),
            ("other", Session::FreshPerTask),
        ] {
            let p = Policy::for_agent(&cfg, agent).expect("read");
            assert_eq!(p.session, session, "{agent}");
            p.check_supported(agent).expect("runs");
        }
        assert_eq!(
            serde_json::to_value(Session::FreshPerTask).unwrap(),
            json!({"kind": "fresh-per-task"})
        );
        let bad =
            json!({"agents": {"a": {"policy": {"session": {"kind": "fresh-per-task", "x": 1}}}}});
        assert!(Policy::for_agent(&bad, "a").is_err());
    }

    #[test]
    fn later_kinds_are_read_now_and_refused_only_when_run() {
        let cfg = json!({"agents": {"defaults": {
            "trigger": {"kind": "schedule", "cron": "0 * * * *"},
            "shape": "until-done",
            "session": {"kind": "resume-until", "context_tokens": 100000},
            "retry": {"kind": "escalate", "to": "lead"},
            "budget": {"kind": "cost", "usd_per_day": 5},
        }}});
        let p = Policy::for_agent(&cfg, "a").expect("read");
        let later: Vec<String> = p
            .unsupported()
            .iter()
            .map(|l| format!("{} {}", l.field, l.kind))
            .collect();
        assert_eq!(
            later,
            [
                "trigger schedule",
                "shape until-done",
                "session resume-until",
                "retry escalate",
                "budget cost"
            ]
        );
        // Fields whose 0.7.0 value has no room for a later kind keep it
        // too, and an agent's own value replaces a default's.
        let cfg = json!({"agents": {
            "defaults": {"concurrency": {"kind": "per-role", "worker": 2},
                         "loop_guard": {"kind": "per-thread-budget"}},
            "b": {"policy": {"concurrency": 3}},
        }});
        let a = Policy::for_agent(&cfg, "a").expect("read");
        let later: Vec<&str> = a.unsupported().iter().map(|l| l.field.as_str()).collect();
        assert_eq!(later, ["concurrency", "loop_guard"]);
        assert_eq!(a.loop_guard, Some(LOOP_GUARD), "the guard stays on");
        let b = Policy::for_agent(&cfg, "b").expect("read");
        assert_eq!(b.concurrency, Some(3));
        assert_eq!(b.unsupported().len(), 1, "only the guard's later kind");
        let e = p.check_supported("a").expect_err("later");
        assert_eq!(e.code, mdkg_session::error::CODE_UNSUPPORTED);
        assert!(e.message.contains("trigger schedule"), "{}", e.message);
    }

    #[test]
    fn auth_is_subscription_only_unless_an_agent_turns_the_fallback_on() {
        assert!(!Policy::default().auth.api_key_fallback);
        let cfg = json!({"agents": {
            "defaults": {"auth": {"prefer": "subscription"}},
            "k": {"policy": {"auth": {"api_key_fallback": true}}},
        }});
        assert!(
            !Policy::for_agent(&cfg, "a")
                .expect("a")
                .auth
                .api_key_fallback
        );
        assert!(
            Policy::for_agent(&cfg, "k")
                .expect("k")
                .auth
                .api_key_fallback
        );
        for bad in [
            json!({"auth": "api-key"}),
            json!({"auth": {"prefer": "api_key"}}),
            json!({"auth": {"api_key_fallback": "yes"}}),
            json!({"auth": {"key": "sk-x"}}),
        ] {
            assert!(
                Policy::for_agent(&json!({"agents": {"defaults": bad}}), "a").is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn unknown_fields_kinds_settings_and_bad_numbers_are_refused() {
        for bad in [
            json!({"triger": "mail"}),
            json!({"trigger": "sometimes"}),
            json!({"trigger": {"kind": "mail", "when": "now"}}),
            json!({"shape": {"kind": "batch", "max": 0}}),
            json!({"timeout": -1}),
            json!({"timeout": "soon"}),
            json!({"concurrency": 1.5}),
            json!({"loop_guard": {"turns": 0}}),
            json!({"loop_guard": {"kind": "per-thread"}}),
            json!({"trigger": 3}),
        ] {
            let cfg = json!({"agents": {"defaults": bad}});
            assert!(Policy::for_agent(&cfg, "a").is_err(), "{cfg}");
        }
        assert!(Policy::for_agent(&json!({"agents": {"defaults": 3}}), "a").is_err());
    }

    #[test]
    fn loop_guard_takes_true_on_and_off_and_refuses_other_strings() {
        let guard = |v: Value| {
            Policy::for_agent(&json!({"agents": {"defaults": {"loop_guard": v}}}), "a")
                .map(|p| p.loop_guard)
        };
        assert_eq!(guard(json!(true)).expect("true"), Some(LOOP_GUARD));
        assert_eq!(guard(json!("on")).expect("on"), Some(LOOP_GUARD));
        assert_eq!(guard(json!("off")).expect("off"), None);
        assert!(guard(json!("sometimes")).is_err());
    }

    #[test]
    fn env_is_the_allowlist_unless_set_and_allow_adds_across_layers() {
        use crate::env::Mode;
        let p = Policy::for_agent(&json!({}), "a").expect("defaults");
        assert_eq!(p.env, Env::default());
        assert_eq!(p.env.mode(), Mode::Allowlist);
        let cfg = json!({"agents": {
            "defaults": {"env": {"allow": ["GITHUB_TOKEN", "TOOL_*"]}},
            "a": {"policy": {"env": {"allow": ["TOOL_*", "DATABASE_URL"], "inherit": true}}},
            "b": {"policy": {"env": null}},
        }});
        let a = Policy::for_agent(&cfg, "a").expect("a");
        assert_eq!(a.env.allow, ["GITHUB_TOKEN", "TOOL_*", "DATABASE_URL"]);
        assert_eq!(a.env.mode(), Mode::Inherit);
        // null puts the default back, the defaults' names too.
        assert_eq!(Policy::for_agent(&cfg, "b").expect("b").env, Env::default());
        let inherit_off = json!({"agents": {
            "defaults": {"env": {"inherit": true}},
            "c": {"policy": {"env": {"inherit": false}}},
        }});
        let c = Policy::for_agent(&inherit_off, "c").expect("c");
        assert_eq!(c.env.mode(), Mode::Allowlist);
    }

    #[test]
    fn env_refuses_values_keys_and_unknown_settings_without_echoing_them() {
        let refused = |env: Value| {
            Policy::for_agent(&json!({"agents": {"defaults": {"env": env}}}), "a")
                .expect_err("refused")
                .message
        };
        let value = concat!("FAKE_TOKEN=", "not-a-secret");
        let m = refused(json!({"allow": [value]}));
        assert!(!m.contains("not-a-secret"), "{m}");
        assert!(m.contains("names only"), "{m}");
        for bad in [
            json!({"allow": "PATH"}),
            json!({"allow": [1]}),
            json!({"allow": ["*"]}),
            json!({"inherit": "yes"}),
            json!({"pass": ["PATH"]}),
            json!(["PATH"]),
        ] {
            refused(bad);
        }
        let m = refused(json!({"allow": ["ANTHROPIC_API_KEY"]}));
        assert!(m.contains("provider key"), "{m}");
        let m = refused(json!({"allow": [mdkg_git::TRUSTED_WORKTREE_ENV]}));
        assert!(m.contains("only by the launcher"), "{m}");
    }

    /// The launcher refuses what the kernel's shape check passes (C11, G5
    /// option b): a well-formed `env.allow` name it never passes, which
    /// `config set` no longer refuses, is refused when `agents up` reads
    /// the policy. Every shape error is refused here too, by the same check
    /// and message.
    #[test]
    fn an_env_allow_name_only_the_launcher_refuses_passes_the_shape_and_is_refused_here() {
        for name in ["ANTHROPIC_API_KEY", mdkg_git::TRUSTED_WORKTREE_ENV] {
            let config = json!({"agents": {"defaults": {"env": {"allow": [name]}}}});
            assert!(
                mdkg_session::policy_shape::check(&config, "a").is_ok(),
                "{name}"
            );
            assert!(Policy::for_agent(&config, "a").is_err(), "{name}");
        }
        let config = json!({"agents": {"a": {"policy": {"env": {"inherit": "yes"}}}}});
        let shape = mdkg_session::policy_shape::check(&config, "a").expect_err("shape");
        let launcher = Policy::for_agent(&config, "a").expect_err("launcher");
        assert_eq!(shape.message, launcher.message);
    }
}
