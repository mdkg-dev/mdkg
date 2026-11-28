//! A supervisor's spawn-rate guard: a hard limit on how fast each agent's
//! loop may start child processes of any kind (the mail CLI, git, the
//! harness, `ps` and `kill`).
//!
//! A supervisor loop that spawns a child on every pass without making
//! progress can start hundreds of processes a second and take the machine
//! down with it. The guard counts the children each agent's thread starts,
//! and the children its mdkg CLI children start in turn (their git), which
//! they add to the thread's tally ([`mdkg_git::children::spawned_here`],
//! [`mdkg_git::children::tally`]), and samples that count whenever
//! the loop asks whether to stop ([`crate::supervise::stop_requested`]),
//! which every supervisor loop and idle wait does. When a thread has
//! started more than [`Limits::per_second`] children a second, or more
//! than [`Limits::per_minute`] in a minute, the supervisor stops: every
//! agent ends at its next loop boundary, and `agents up` fails with
//! [`CODE_SPAWN_GUARD`] and a log line naming the guard, instead of
//! looping on.
//!
//! The rate is measured over at least the window's length, so a burst (a
//! turn's start spawns about a hundred children in a few seconds) is
//! averaged over its own duration, while a loop that spins keeps the
//! count high in every window. The supervisor's own startup runs on
//! another thread and isn't counted.
//!
//! `MDKG_SPAWN_LIMIT=<per_second>/<per_minute>` sets the limits; `0` turns
//! the guard off.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use mdkg_session::error::RunError;

/// The code a supervisor the guard stopped fails with.
pub const CODE_SPAWN_GUARD: &str = "run.spawn_guard";

/// The environment variable that sets the limits.
pub const ENV: &str = "MDKG_SPAWN_LIMIT";

/// How many children one agent's thread may start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub per_second: u64,
    pub per_minute: u64,
}

impl Default for Limits {
    /// Counting a CLI child's own children (about five per call), a
    /// turn's start spawns about 200 processes in 3 to 5 seconds, and a
    /// receiver's one-second cycle bursts to about 110 a second (220 at
    /// worst); a loop storm spawns about 450 a second, without end
    /// (DECISION, 2026-11-11).
    fn default() -> Self {
        Self {
            per_second: 300,
            per_minute: 3000,
        }
    }
}

impl Limits {
    /// `<per_second>/<per_minute>`, both whole numbers above zero; `0`
    /// alone turns the guard off (`None`).
    pub fn parse(text: &str) -> Result<Option<Self>, String> {
        let text = text.trim();
        if text == "0" {
            return Ok(None);
        }
        let bad =
            || format!("{ENV} is `<per_second>/<per_minute>` (for example `300/3000`) or `0`");
        let (second, minute) = text.split_once('/').ok_or_else(bad)?;
        let number = |s: &str| s.trim().parse::<u64>().ok().filter(|n| *n > 0);
        match (number(second), number(minute)) {
            (Some(per_second), Some(per_minute)) => Ok(Some(Self {
                per_second,
                per_minute,
            })),
            _ => Err(bad()),
        }
    }

    /// The limits `MDKG_SPAWN_LIMIT` sets, or the defaults; `None` when it
    /// turns the guard off. Read once per process.
    pub fn configured() -> Result<Option<Self>, RunError> {
        static READ: OnceLock<Result<Option<Limits>, String>> = OnceLock::new();
        READ.get_or_init(|| match std::env::var(ENV) {
            Ok(text) => Limits::parse(&text),
            Err(_) => Ok(Some(Limits::default())),
        })
        .clone()
        .map_err(|message| RunError::usage(CODE_SPAWN_GUARD, message))
    }
}

/// Which limit a thread went over, and by how much.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Breach {
    /// `second` or `minute`.
    pub window: &'static str,
    pub spawned: u64,
    pub over: Duration,
    pub limit: u64,
}

/// One thread's samples of its spawn count, oldest first, at most one per
/// [`Window::STEP`] (a check sooner than that is measured but not kept)
/// and none older than a minute plus one.
#[derive(Debug, Default)]
pub struct Window {
    samples: VecDeque<(Instant, u64)>,
}

impl Window {
    const STEP: Duration = Duration::from_millis(50);
    const SECOND: Duration = Duration::from_secs(1);
    const MINUTE: Duration = Duration::from_secs(60);

    /// Records `count` at `now`, and says whether the thread has gone
    /// over either limit.
    pub fn check(&mut self, limits: Limits, now: Instant, count: u64) -> Option<Breach> {
        // A check within a step of the last sample records nothing: the
        // samples are baselines, and overwriting one would erase the burst
        // since it (a first sample of 0, then 150 ten milliseconds later).
        if self
            .samples
            .back()
            .is_none_or(|(at, _)| now.saturating_duration_since(*at) >= Self::STEP)
        {
            self.samples.push_back((now, count));
        }
        // Keep the newest sample a minute old or older, as the minute's
        // baseline, and nothing before it.
        while self.samples.len() > 2
            && now.saturating_duration_since(self.samples[1].0) >= Self::MINUTE
        {
            self.samples.pop_front();
        }
        self.over(now, count, Self::SECOND, limits.per_second, "second")
            .or_else(|| self.over(now, count, Self::MINUTE, limits.per_minute, "minute"))
    }

    /// Over `limit` per `window`: the children started since the newest
    /// sample at least `window` old, averaged over the time since it; or,
    /// with no sample that old yet, more than `limit` since the oldest.
    fn over(
        &self,
        now: Instant,
        count: u64,
        window: Duration,
        limit: u64,
        name: &'static str,
    ) -> Option<Breach> {
        let (at, base) = self
            .samples
            .iter()
            .rev()
            .find(|(at, _)| now.saturating_duration_since(*at) >= window)
            .or_else(|| self.samples.front())
            .copied()?;
        let spawned = count.saturating_sub(base);
        let over = now.saturating_duration_since(at);
        // spawned / over > limit / window, without division.
        let span = over.max(window).as_millis();
        let breached = u128::from(spawned) * window.as_millis() > u128::from(limit) * span;
        breached.then_some(Breach {
            window: name,
            spawned,
            over,
            limit,
        })
    }
}

thread_local! {
    static WINDOW: RefCell<Window> = RefCell::new(Window::default());
}

/// Whether this thread has started children faster than the limits allow:
/// the error the supervisor stops with, logged once. `None` when it
/// hasn't, or the guard is off.
pub(crate) fn tripped(agent: Option<&str>) -> Option<RunError> {
    let limits = match Limits::configured() {
        Ok(Some(limits)) => limits,
        // Off, or set wrong: `agents up` refuses a wrong setting before
        // any agent starts.
        _ => return None,
    };
    let count = mdkg_git::children::spawned_here();
    let breach = WINDOW.with(|w| w.borrow_mut().check(limits, Instant::now(), count))?;
    let who = agent.map_or_else(String::new, |a| {
        format!(" for {}", mdkg_session::digest::terminal_safe(a))
    });
    let message = format!(
        "spawn guard: the supervisor{who} started {} child processes in {:.1}s, over the limit of {} a {}; stopping, and it must not be restarted automatically",
        breach.spawned,
        breach.over.as_secs_f64(),
        breach.limit,
        breach.window,
    );
    eprintln!("mdkg: {message}");
    Some(
        RunError::failure(CODE_SPAWN_GUARD, message).with_hint(format!(
            "don't restart this supervisor automatically: it would loop again. A person finds \
             what the loop retried in the log above and fixes that first. \
             {ENV}=<per_second>/<per_minute> sets the limits (by default 300/3000); 0 turns \
             the guard off"
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits::default()
    }

    #[test]
    fn limits_parse_and_zero_turns_the_guard_off() {
        assert_eq!(
            Limits::parse("5/60"),
            Ok(Some(Limits {
                per_second: 5,
                per_minute: 60
            }))
        );
        assert_eq!(Limits::parse(" 0 "), Ok(None));
        for bad in ["", "5", "5/", "/60", "0/60", "5/0", "a/b", "-1/60"] {
            assert!(Limits::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_loop_that_spawns_without_end_trips_within_a_second() {
        let mut w = Window::default();
        let start = Instant::now();
        // A loop pass every 100 ms, each starting 45 children: 450 a second.
        let tripped = (0..50u64).find_map(|i| {
            let now = start + Duration::from_millis(100 * i);
            w.check(limits(), now, 45 * i).map(|b| (i, b))
        });
        let (pass, breach) = tripped.expect("the guard trips");
        assert!(pass <= 11, "tripped at pass {pass}");
        assert_eq!(breach.window, "second");
    }

    #[test]
    fn a_turns_burst_and_a_steady_supervisor_dont_trip() {
        let mut w = Window::default();
        let start = Instant::now();
        // Idle samples, then a turn: 200 processes over 3 s, seen at its
        // end, and a receiver's 110 in a second.
        assert!(w.check(limits(), start, 0).is_none());
        let end = start + Duration::from_secs(3);
        assert!(w.check(limits(), end, 200).is_none());
        let end = end + Duration::from_secs(1);
        assert!(w.check(limits(), end, 310).is_none());
        // Then a turn every 10 s for ten minutes, each 200 processes.
        for k in 1..=60u64 {
            let at = end + Duration::from_secs(10 * k);
            assert!(w.check(limits(), at, 310 + 200 * k).is_none(), "turn {k}");
        }
    }

    #[test]
    fn a_slower_loop_trips_on_the_minute() {
        let mut w = Window::default();
        let start = Instant::now();
        // 60 children a second, below the second's limit, for a minute
        // and more: 3600 a minute.
        let tripped = (0..=70u64).find_map(|s| {
            w.check(limits(), start + Duration::from_secs(s), 60 * s)
                .map(|b| (s, b))
        });
        let (second, breach) = tripped.expect("the minute trips");
        assert_eq!(breach.window, "minute");
        assert!((50..=61).contains(&second), "tripped at {second}s");
    }

    #[test]
    fn a_first_burst_before_any_old_sample_counts_whole() {
        let mut w = Window::default();
        let start = Instant::now();
        assert!(w.check(limits(), start, 0).is_none());
        // 350 children within 200 ms of the loop's first pass.
        let b = w
            .check(limits(), start + Duration::from_millis(200), 350)
            .expect("over the second's limit");
        assert_eq!((b.window, b.spawned), ("second", 350));
    }

    #[test]
    fn a_burst_within_one_step_of_the_first_sample_still_counts() {
        let mut w = Window::default();
        let start = Instant::now();
        assert!(w.check(limits(), start, 0).is_none());
        // 350 children 10 ms after the first check: the first sample stays
        // the baseline, so the burst counts.
        let b = w
            .check(limits(), start + Duration::from_millis(10), 350)
            .expect("over the second's limit");
        assert_eq!((b.window, b.spawned), ("second", 350));
        // And a later check still measures from that baseline.
        let b = w
            .check(limits(), start + Duration::from_millis(500), 360)
            .expect("still over");
        assert_eq!(b.spawned, 360);
    }
}
