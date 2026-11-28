//! Retry by cause, for an agent whose policy says `retry: backoff`.
//!
//! A failed turn's mail stays unacked, as with `retry: none`. By the turn's
//! cause ([`mdkg_session::cause`]), the agent then runs again on its own:
//! - `network`, `provider_5xx` and `timeout` are transient, and back off
//!   on the policy's schedule (1, 5 and 15 minutes, then every 30);
//! - `cap` waits for the login's limit to reset, when its last reading
//!   says when, else backs off on the schedule;
//! - `context` and `oom` run once more with a note to narrow the turn's
//!   scope; a second such failure asks for a person;
//! - `auth`, `stopped`, `tool` and `unknown` never retry on a schedule:
//!   newer mail or a person runs the agent again, as with `retry: none`.
//!
//! A due retry only has the loop look at its inbox again, which still
//! holds the failed turn's mail. The wait for it is a deadline on the idle
//! wait the loop already makes for mail, so an agent with no failed turn
//! pending does nothing extra. A turn that succeeds starts the schedule
//! over.
//!
//! Retries are spaced per login ([`gate`]): when a provider is down, one
//! agent on that login probes it while the others wait, and once the
//! probe's turn succeeds the waiting agents are released over a minute,
//! not all at once: each takes the next start time as it next reads the
//! file, so starts stay apart however late each one reads. A waiting
//! agent reads its login's file once a minute while it waits; nothing is
//! read when no retry is pending.
//!
//! An agent's pending retry (its count, cause and due time) is kept in a
//! file of its own ([`load`], [`store`]), written when it changes, so a
//! supervisor that restarts keeps the retry's time, cause and gate: a
//! usage limit's retry still waits for the reset.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::policy::Backoff;
use mdkg_session::cause::Cause;

/// What a failed turn's cause asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// Run again at `at_ms` (ms since the epoch); with `narrow`, with a
    /// note to narrow the turn's scope.
    At { at_ms: u64, narrow: bool },
    /// No retry on a schedule: the next trigger runs the agent.
    Never,
    /// Narrowed once already and failed the same way: a person decides.
    NeedsPerson,
}

/// One agent's pending retry.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retry {
    /// Transient failures in a row, which picks the schedule's delay.
    #[serde(default)]
    attempt: u32,
    /// A narrowed retry ran since the last success.
    #[serde(default)]
    narrowed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    due: Option<Due>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Due {
    at_ms: u64,
    narrow: bool,
    cause: Cause,
}

impl Retry {
    /// Plans the retry after a turn failed for `cause` at `now_ms`.
    /// `reset_ms` is when the login's usage limit resets, if known.
    pub fn failed(
        &mut self,
        schedule: &Backoff,
        cause: Cause,
        now_ms: u64,
        reset_ms: Option<u64>,
    ) -> Plan {
        let mut backoff = || {
            let delay = schedule.delay(self.attempt);
            self.attempt = self.attempt.saturating_add(1);
            now_ms.saturating_add(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX))
        };
        let plan = match cause {
            Cause::Network | Cause::Provider5xx | Cause::Timeout => Plan::At {
                at_ms: backoff(),
                narrow: false,
            },
            Cause::Cap => Plan::At {
                at_ms: reset_ms
                    .filter(|r| *r > now_ms)
                    .unwrap_or_else(&mut backoff),
                narrow: false,
            },
            Cause::Context | Cause::Oom if self.narrowed => Plan::NeedsPerson,
            Cause::Context | Cause::Oom => {
                self.narrowed = true;
                Plan::At {
                    at_ms: now_ms.saturating_add(
                        u64::try_from(schedule.delay(0).as_millis()).unwrap_or(u64::MAX),
                    ),
                    narrow: true,
                }
            }
            Cause::Auth | Cause::Stopped | Cause::Tool | Cause::Unknown => Plan::Never,
        };
        self.due = match plan {
            Plan::At { at_ms, narrow } => Some(Due {
                at_ms,
                narrow,
                cause,
            }),
            Plan::Never | Plan::NeedsPerson => None,
        };
        plan
    }

    /// A turn succeeded: the schedule starts over.
    pub fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// How long until the pending retry is due; none when none is pending.
    pub fn until_due(&self, now_ms: u64) -> Option<Duration> {
        self.due
            .map(|d| Duration::from_millis(d.at_ms.saturating_sub(now_ms)))
    }

    /// The pending retry's cause, if one is pending.
    pub fn cause(&self) -> Option<Cause> {
        self.due.map(|d| d.cause)
    }

    /// Moves the pending retry to `at_ms`: its login's gate holds it.
    pub fn defer(&mut self, at_ms: u64) {
        if let Some(d) = self.due.as_mut() {
            d.at_ms = at_ms;
        }
    }

    /// Whether a retry is pending, due or not.
    pub fn is_pending(&self) -> bool {
        self.due.is_some()
    }

    /// Whether the pending retry is due at `now_ms`.
    pub fn is_due(&self, now_ms: u64) -> bool {
        self.due.is_some_and(|d| d.at_ms <= now_ms)
    }

    /// Takes the pending retry, due or not, for the turn about to run
    /// (newer mail may wake the agent first; that turn is the retry): the
    /// cause its note names when the turn should narrow its scope. The
    /// count stays, so that turn's end plans the next retry on the
    /// schedule. Also drops a retry whose mail is gone, so nothing waits
    /// for it.
    pub fn take(&mut self) -> Option<Option<Cause>> {
        self.due.take().map(|d| d.narrow.then_some(d.cause))
    }
}

/// The folder of the agents' pending retries, under the run dir.
const PENDING: &str = "retry-pending";

/// `agent`'s pending retry as its supervisor last kept it; none pending
/// when there's no file or it can't be read.
pub fn load(run_dir: &Path, agent: &str) -> Retry {
    let Ok(Some(dir)) = super::files::folder(run_dir, PENDING, false) else {
        return Retry::default();
    };
    std::fs::read(dir.join(format!("{}.json", mdkg_session::state::file_name(agent))))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Keeps `agent`'s pending retry for a supervisor that restarts; nothing
/// pending removes the file. Best effort: a retry that isn't kept is
/// lost only if the supervisor restarts.
pub fn store(run_dir: &Path, agent: &str, retry: &Retry) {
    let Ok(Some(dir)) = super::files::folder(run_dir, PENDING, true) else {
        return;
    };
    let path = dir.join(format!("{}.json", mdkg_session::state::file_name(agent)));
    if *retry == Retry::default() {
        let _ = std::fs::remove_file(path);
    } else if let Ok(bytes) = serde_json::to_vec(retry) {
        let _ = super::files::replace(&path, &bytes);
    }
}

/// The span a probe's success releases its login's waiting agents over.
pub const RELEASE_SPAN: Duration = Duration::from_secs(60);
/// How often an agent waiting on its login's probe reads the login's file.
pub const WAIT_CHECK: Duration = Duration::from_secs(60);
/// A probe that hasn't ended in this long is taken to be gone: another
/// agent probes instead.
pub const PROBE_STALE: Duration = Duration::from_secs(30 * 60);
/// The folder of the logins' files, under the run dir.
const FOLDER: &str = "retry";

/// Whether a cause's retries are spaced per login: the provider's
/// trouble, not the agent's.
pub fn gated(cause: Cause) -> bool {
    matches!(
        cause,
        Cause::Network | Cause::Provider5xx | Cause::Timeout | Cause::Cap
    )
}

/// What a login's gate says to an agent whose retry is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// Run the retry now; `probe`: as the login's probe, whose end
    /// [`ended`] records.
    Go { probe: bool },
    /// Wait until `at_ms`, then ask again.
    Wait { at_ms: u64 },
}

/// One login's retries: its probe, the agents waiting on it, the agents a
/// probe's success released that haven't started yet, and the start times
/// they took.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
struct Login {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    probe: Option<String>,
    #[serde(default)]
    probe_since_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    waiting: BTreeSet<String>,
    /// Released by the last probe's success, and not yet read since.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    released: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    release: BTreeMap<String, u64>,
    /// After a probe's success, the gap between the released agents'
    /// starts (ms); 0 while none are being released.
    #[serde(default, skip_serializing_if = "is_zero")]
    gap_ms: u64,
    /// The earliest start the next released agent takes.
    #[serde(default, skip_serializing_if = "is_zero")]
    next_ms: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Login {
    fn due(&mut self, agent: &str, now_ms: u64) -> Gate {
        self.expire(now_ms);
        if let Some(at) = self.release.get(agent).copied() {
            if at <= now_ms {
                self.release.remove(agent);
                return Gate::Go { probe: false };
            }
            return Gate::Wait { at_ms: at };
        }
        // Released by a probe's success: this agent takes the next start,
        // a gap after the last one taken, so starts stay apart however
        // late each agent reads the file.
        if self.released.remove(agent) {
            let at = self.next_ms.max(now_ms);
            self.next_ms = at.saturating_add(self.gap_ms);
            if self.released.is_empty() {
                self.gap_ms = 0;
            }
            if at <= now_ms {
                return Gate::Go { probe: false };
            }
            self.release.insert(agent.into(), at);
            return Gate::Wait { at_ms: at };
        }
        let stale = self.probe_since_ms.saturating_add(ms(PROBE_STALE)) <= now_ms;
        if self.probe.is_none() || stale || self.probe.as_deref() == Some(agent) {
            self.probe = Some(agent.into());
            self.probe_since_ms = now_ms;
            self.waiting.remove(agent);
            return Gate::Go { probe: true };
        }
        self.waiting.insert(agent.into());
        Gate::Wait {
            at_ms: now_ms.saturating_add(ms(WAIT_CHECK)),
        }
    }

    fn ended(&mut self, agent: &str, ok: bool, now_ms: u64) {
        if self.probe.as_deref() != Some(agent) {
            return;
        }
        self.probe = None;
        if !ok || self.waiting.is_empty() {
            return;
        }
        // The waiting agents start a gap apart, the last a full span after
        // this success, each taking its start when it next reads the file.
        // Agents that wait from now on wait for the next probe's success.
        let waiting = std::mem::take(&mut self.waiting);
        self.released.extend(waiting);
        let n = u64::try_from(self.released.len()).unwrap_or(u64::MAX);
        self.gap_ms = (ms(RELEASE_SPAN) / n).max(1);
        self.next_ms = now_ms.saturating_add(self.gap_ms);
    }

    /// `agent`'s retry ended without the gate (newer mail ran its turn,
    /// its mail went, or it probed and its mail went): it no longer waits,
    /// is released or probes.
    fn left(&mut self, agent: &str) {
        self.waiting.remove(agent);
        self.release.remove(agent);
        if self.released.remove(agent) && self.released.is_empty() {
            self.gap_ms = 0;
        }
        if self.probe.as_deref() == Some(agent) {
            self.probe = None;
        }
    }

    /// Forgets what a supervisor that stopped left behind: a release whose
    /// agents didn't read it within a span of their last start (a waiting
    /// agent reads at least once a [`WAIT_CHECK`]), and start times a span
    /// past.
    fn expire(&mut self, now_ms: u64) {
        let span = ms(RELEASE_SPAN);
        if !self.released.is_empty() && self.next_ms.saturating_add(span) < now_ms {
            self.released.clear();
            self.gap_ms = 0;
        }
        self.release
            .retain(|_, at| at.saturating_add(span) >= now_ms);
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Asks `login`'s gate whether `agent`'s due retry runs now. A gate that
/// can't be read or written lets it run: spacing is a courtesy to the
/// provider, never a reason to stop retrying.
pub fn gate(run_dir: &Path, login: &str, agent: &str, now_ms: u64) -> Gate {
    with_login(run_dir, login, |l| l.due(agent, now_ms)).unwrap_or(Gate::Go { probe: false })
}

/// Records the end of `agent`'s turn as `login`'s probe: a success
/// releases the agents waiting on it over [`RELEASE_SPAN`].
pub fn ended(run_dir: &Path, login: &str, agent: &str, ok: bool, now_ms: u64) {
    let _ = with_login(run_dir, login, |l| l.ended(agent, ok, now_ms));
}

/// Records that `agent`'s gated retry ended without the gate: it leaves
/// `login`'s waiting, released and probe places.
pub fn left(run_dir: &Path, login: &str, agent: &str) {
    let _ = with_login(run_dir, login, |l| l.left(agent));
}

/// Runs `f` on `login`'s record under its lock, and saves it.
fn with_login<R>(run_dir: &Path, login: &str, f: impl FnOnce(&mut Login) -> R) -> Option<R> {
    let dir = super::files::folder(run_dir, FOLDER, true).ok()??;
    let name = mdkg_session::state::file_name(login);
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(super::files::flags())
        .open(dir.join(format!("{name}.lock")))
        .ok()?;
    #[expect(
        clippy::disallowed_methods,
        reason = "serializes updates to the supervisor login retry state"
    )]
    lock.lock().ok()?;
    let path = dir.join(format!("{name}.json"));
    let mut login: Login = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let out = f(&mut login);
    let bytes = serde_json::to_vec(&login).ok()?;
    super::files::replace(&path, &bytes).ok()?;
    Some(out)
}

/// The note a narrowed retry's turn carries, after a context or memory
/// limit ended the last one.
pub fn narrow_note(cause: Cause) -> String {
    let what = match cause {
        Cause::Oom => "ran out of memory",
        _ => "ran past the model's context limit",
    };
    format!(
        "Your last turn {what} and was retried. Narrow this turn's scope: \
         read less, run smaller test selections and fewer jobs at once, and \
         record progress so a later turn can continue."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;

    fn at(plan: Plan) -> u64 {
        match plan {
            Plan::At { at_ms, .. } => (at_ms - NOW) / 1000,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn transient_causes_back_off_on_the_schedule_and_success_starts_over() {
        let b = Backoff::default();
        let mut r = Retry::default();
        let waits: Vec<u64> = [
            Cause::Network,
            Cause::Provider5xx,
            Cause::Timeout,
            Cause::Network,
            Cause::Network,
        ]
        .into_iter()
        .map(|c| at(r.failed(&b, c, NOW, None)))
        .collect();
        assert_eq!(waits, [60, 300, 900, 1800, 1800]);
        r.succeeded();
        assert_eq!(at(r.failed(&b, Cause::Network, NOW, None)), 60);
    }

    #[test]
    fn a_cap_waits_for_its_reset_else_backs_off() {
        let b = Backoff::default();
        let mut r = Retry::default();
        assert_eq!(
            at(r.failed(&b, Cause::Cap, NOW, Some(NOW + 7_200_000))),
            7200
        );
        // A reset already past, or none known: the schedule.
        assert_eq!(at(r.failed(&b, Cause::Cap, NOW, Some(NOW - 1))), 60);
        assert_eq!(at(r.failed(&b, Cause::Cap, NOW, None)), 300);
    }

    #[test]
    fn auth_stop_tool_and_unknown_never_retry() {
        let b = Backoff::default();
        for c in [Cause::Auth, Cause::Stopped, Cause::Tool, Cause::Unknown] {
            let mut r = Retry::default();
            assert_eq!(r.failed(&b, c, NOW, Some(NOW + 1000)), Plan::Never, "{c}");
            assert_eq!(r.until_due(NOW), None, "{c}: nothing pending");
        }
    }

    #[test]
    fn context_and_memory_retry_once_narrowed_then_need_a_person() {
        let b = Backoff::default();
        let mut r = Retry::default();
        assert_eq!(
            r.failed(&b, Cause::Context, NOW, None),
            Plan::At {
                at_ms: NOW + 60_000,
                narrow: true
            }
        );
        assert_eq!(r.failed(&b, Cause::Oom, NOW, None), Plan::NeedsPerson);
        assert_eq!(r.until_due(NOW), None);
        r.succeeded();
        assert!(matches!(
            r.failed(&b, Cause::Oom, NOW, None),
            Plan::At { narrow: true, .. }
        ));
        assert!(narrow_note(Cause::Oom).contains("memory"));
        assert!(narrow_note(Cause::Context).contains("context"));
    }

    #[test]
    fn one_agent_probes_a_login_and_its_success_releases_the_rest_over_a_minute() {
        let mut l = Login::default();
        assert_eq!(l.due("a", NOW), Gate::Go { probe: true });
        let wait = Gate::Wait {
            at_ms: NOW + 60_000,
        };
        assert_eq!(l.due("b", NOW), wait);
        assert_eq!(l.due("c", NOW), wait);
        assert_eq!(l.due("d", NOW), wait);
        // The probe failed: no release; the next due agent probes.
        l.ended("a", false, NOW);
        assert!(l.release.is_empty());
        assert_eq!(l.due("b", NOW + 1), Gate::Go { probe: true });
        assert_eq!(
            l.due("a", NOW + 1),
            Gate::Wait {
                at_ms: NOW + 60_001
            }
        );
        // Only the probe's end counts.
        l.ended("c", true, NOW + 2);
        assert_eq!(l.probe.as_deref(), Some("b"));
        // The probe succeeded: a, c and d start 20 s apart, the last 60 s
        // after the success, in the order they read the file.
        l.ended("b", true, NOW + 10);
        assert_eq!(
            l.due("c", NOW + 10),
            Gate::Wait {
                at_ms: NOW + 20_010
            }
        );
        assert_eq!(
            l.due("a", NOW + 11),
            Gate::Wait {
                at_ms: NOW + 40_010
            }
        );
        assert_eq!(l.due("c", NOW + 20_010), Gate::Go { probe: false });
        assert!(!l.release.contains_key("c"));
        assert_eq!(
            l.due("d", NOW + 30_000),
            Gate::Wait {
                at_ms: NOW + 60_010
            }
        );
        assert_eq!(l.gap_ms, 0, "everyone released");
        assert!(l.released.is_empty());
        // A probe gone silent past its time is replaced.
        let mut l = Login::default();
        l.due("a", NOW);
        assert!(matches!(l.due("b", NOW + 1), Gate::Wait { .. }));
        assert_eq!(l.due("b", NOW + ms(PROBE_STALE)), Gate::Go { probe: true });
        assert!(gated(Cause::Cap) && gated(Cause::Network) && !gated(Cause::Context));
    }

    #[test]
    fn released_agents_that_read_late_still_start_a_gap_apart() {
        let mut l = Login::default();
        assert_eq!(l.due("p", NOW), Gate::Go { probe: true });
        for w in ["a", "b", "c"] {
            assert!(matches!(l.due(w, NOW), Gate::Wait { .. }));
        }
        l.ended("p", true, NOW + 1_000);
        // All three read the file a minute later, at once: one starts, the
        // others take starts 20 s and 40 s after it.
        let late = NOW + 61_000;
        let gates: Vec<Gate> = ["a", "b", "c"].iter().map(|w| l.due(w, late)).collect();
        assert_eq!(
            gates,
            [
                Gate::Go { probe: false },
                Gate::Wait {
                    at_ms: late + 20_000
                },
                Gate::Wait {
                    at_ms: late + 40_000
                }
            ]
        );
        // A new failure after the release probes afresh.
        assert_eq!(l.due("d", late + 1), Gate::Go { probe: true });
    }

    #[test]
    fn an_agent_that_leaves_without_reading_never_opens_the_next_outage() {
        // Outage 1: a probes, b and c wait; b's newer mail runs its turn
        // after the provider is back, so b leaves without reading.
        let mut l = Login::default();
        assert_eq!(l.due("a", NOW), Gate::Go { probe: true });
        assert!(matches!(l.due("b", NOW), Gate::Wait { .. }));
        assert!(matches!(l.due("c", NOW), Gate::Wait { .. }));
        l.left("b");
        l.ended("a", true, NOW + 1_000);
        assert_eq!(l.gap_ms, 60_000, "c alone is released");
        assert_eq!(l.due("c", NOW + 61_000), Gate::Go { probe: false });
        assert_eq!(l.gap_ms, 0, "the release is over");
        // Outage 2: c waits for a's probe, however long, until it succeeds.
        let t = NOW + 3_600_000;
        assert_eq!(l.due("a", t), Gate::Go { probe: true });
        assert!(matches!(l.due("c", t), Gate::Wait { .. }));
        assert!(matches!(l.due("c", t + 60_000), Gate::Wait { .. }));
        assert!(matches!(l.due("c", t + 120_000), Gate::Wait { .. }));
        // An agent waiting when a probe succeeded but gone since (its
        // supervisor stopped) doesn't hold the release open: once a span
        // past its start, the next outage's waiters wait for a probe.
        let mut l = Login::default();
        l.due("p", NOW);
        l.due("gone", NOW);
        l.ended("p", true, NOW + 1_000);
        let later = NOW + 1_000 + 60_000 + 60_001;
        assert_eq!(l.due("p", later), Gate::Go { probe: true });
        assert!(l.released.is_empty() && l.gap_ms == 0);
        assert!(matches!(l.due("new", later), Gate::Wait { .. }));
        assert!(matches!(l.due("new", later + 60_000), Gate::Wait { .. }));
        // A start time taken and never used goes a span later.
        let mut l = Login::default();
        l.release.insert("x".into(), NOW);
        assert_eq!(l.due("x", NOW + 60_000), Gate::Go { probe: false });
        l.release.insert("x".into(), NOW);
        assert_eq!(l.due("x", NOW + 60_001), Gate::Go { probe: true });
        // A probe that leaves frees the probe for the next agent.
        let mut l = Login::default();
        l.due("a", NOW);
        l.left("a");
        assert_eq!(l.due("b", NOW + 1), Gate::Go { probe: true });
    }

    #[test]
    fn a_pending_retry_is_kept_for_a_restart_and_cleared_when_none_waits() {
        let scratch = std::env::temp_dir().join(format!("mdkg-retry-{}", uuid::Uuid::now_v7()));
        let run = scratch.join(".git/mdkg/run");
        std::fs::create_dir_all(&run).unwrap();
        let run = run.canonicalize().unwrap();
        let b = Backoff::default();
        assert_eq!(load(&run, "a"), Retry::default(), "none kept");
        let mut r = Retry::default();
        r.failed(&b, Cause::Cap, NOW, Some(NOW + 7_200_000));
        store(&run, "a", &r);
        let kept = load(&run, "a");
        assert_eq!(kept, r);
        assert_eq!(kept.cause(), Some(Cause::Cap));
        assert_eq!(kept.until_due(NOW), Some(Duration::from_secs(7200)));
        assert_eq!(load(&run, "b"), Retry::default(), "per agent");
        r.succeeded();
        store(&run, "a", &r);
        assert_eq!(load(&run, "a"), Retry::default());
        assert!(!run.join("retry-pending/a.json").exists());
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn a_gate_that_cant_be_kept_lets_the_retry_run() {
        // A run dir outside a Git common dir's mdkg/run has no gate.
        let dir = std::env::temp_dir().join("not-a-run-dir");
        assert_eq!(gate(&dir, "claude", "a", NOW), Gate::Go { probe: false });
    }

    #[test]
    fn a_retry_is_due_once_at_its_time() {
        let b = Backoff::default();
        let mut r = Retry::default();
        assert_eq!(r.until_due(NOW), None);
        assert!(!r.is_due(NOW) && !r.is_pending());
        assert_eq!(r.take(), None);
        r.failed(&b, Cause::Network, NOW, None);
        assert!(r.is_pending());
        assert_eq!(r.until_due(NOW), Some(Duration::from_secs(60)));
        assert!(!r.is_due(NOW + 59_999));
        assert!(r.is_due(NOW + 60_000));
        assert_eq!(r.take(), Some(None));
        assert_eq!(r.take(), None, "taken");
        assert_eq!(r.until_due(NOW), None);
        // Newer mail first: the pending retry goes, the count stays.
        r.failed(&b, Cause::Network, NOW, None);
        assert_eq!(r.take(), Some(None));
        assert_eq!(at(r.failed(&b, Cause::Network, NOW, None)), 900);
        // A narrowed retry's take names the cause its note gives.
        let mut r = Retry::default();
        r.failed(&b, Cause::Oom, NOW, None);
        assert_eq!(r.take(), Some(Some(Cause::Oom)));
    }
}
