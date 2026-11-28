//! The launcher's graph sync in `agents up` (G13, answer (b)). The
//! launcher owns the schedule: the startup pull, the cadence and which
//! sync is due, on its [`Timer`]; the kernel runs each due sync once
//! ([`graph_sync::run_once`]).

use std::path::Path;

use mdkg_api::graph_sync::{self, Destination, Due, GraphRef, Timer, Who};

use crate::output;

/// The launcher's graph sync (G13, answer (b): in `agents up`): a pull at
/// start and every `pullInterval`, a push `pushDelay` after the last local
/// graph change, coalesced. Background syncs go only to an approved,
/// unchanged destination (the engine refuses anything else), never run
/// inside a turn, and never retry around a hook. Each distinct outcome or
/// failure is printed once.
pub struct Syncer {
    timer: Timer,
    last: Option<String>,
    /// How long it sleeps between looks ([`look`]).
    every: std::time::Duration,
}

/// The longest the launcher's graph sync sleeps between looks at the
/// graph ref's tip and settings. A local change is seen at the next look,
/// so its push goes out up to this much after `pushDelay` (120 s by
/// default); a pull, up to this much after `pullInterval` (900 s).
pub const SYNC_LOOK: std::time::Duration = std::time::Duration::from_secs(30);

/// The graph sync's timer, in the supervisor's counts.
static SYNC_WAKE: mdkg_run::supervise::registry::TimedWake =
    mdkg_run::supervise::registry::TimedWake::new(
        "graph_sync_look",
        "graph sync looks at the graph ref's tip and settings for a push or pull due",
    );

/// [`SYNC_LOOK`], or `$MDKG_SYNC_LOOK_MS` (at least 100 ms): a
/// per-machine setting, and a test's shorter look.
fn sync_look() -> std::time::Duration {
    std::env::var("MDKG_SYNC_LOOK_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(SYNC_LOOK, |ms| {
            std::time::Duration::from_millis(ms.max(100))
        })
}

/// The sync's interval between looks: [`sync_look`], or a shorter
/// `pushDelay` or `pullInterval`, so neither is late by more than itself;
/// never under a second unless [`sync_look`] is.
fn look(graph: &GraphRef) -> std::time::Duration {
    look_within(sync_look(), graph.push_delay, graph.pull_interval)
}

fn look_within(
    cap: std::time::Duration,
    push_delay: std::time::Duration,
    pull_interval: std::time::Duration,
) -> std::time::Duration {
    let mut every = cap.min(push_delay);
    if !pull_interval.is_zero() {
        every = every.min(pull_interval);
    }
    every.max(cap.min(std::time::Duration::from_secs(1)))
}

/// The agent definition check strict validation runs, as this launcher
/// parses definitions.
fn definition_check(name: &str, value: &serde_json::Value) -> Result<(), String> {
    mdkg_run::orchestration::agent::parse(name, value.clone())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

impl Syncer {
    /// The first pull, run before `agents up` admits any turn (Terra
    /// #18237), so turns start on what the remote holds. The caller has
    /// checked that this runs outside any agent turn (DECISION 19 (T1)).
    pub fn start(top: &Path, graph: &GraphRef, json: bool) -> Self {
        let now = std::time::Instant::now();
        let mut s = Self {
            timer: Timer::new(
                graph.push_delay,
                graph.pull_interval,
                now,
                graph_sync::local_tip(top, graph),
            ),
            last: None,
            every: look(graph),
        };
        SYNC_WAKE.every(s.every);
        // With no remote yet, the first pull waits for one.
        if graph.remote.is_some() {
            s.tick(top, graph, now, json);
        }
        s.notices();
        s
    }

    /// Looks every [`look`] until `drained` disconnects (every turn
    /// finished, Terra #18237), which ends the sleep at once. Each look
    /// reads the graph settings again, so a changed `pushDelay`,
    /// `pullInterval` or remote applies without a restart. When `up`
    /// stops, a push still waiting for its delay is dropped (2026-11-04):
    /// the next `agents up` or a person's `graph sync` sends it.
    pub fn run(mut self, top: &Path, drained: &std::sync::mpsc::Receiver<()>, json: bool) {
        // The sender is dropped once every turn has drained, which ends the loop.
        while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = drained.recv_timeout(self.every)
        {
            SYNC_WAKE.woke();
            self.notices();
            let graph = match graph_sync::settings(top) {
                Ok(Some(g)) if g.remote.is_some() => g,
                // Local only (so far): nothing to sync, and nothing to say.
                Ok(Some(g)) => {
                    self.relook(&g);
                    continue;
                }
                Ok(None) => continue,
                Err(e) => {
                    self.say(format!("graph sync: {}: {}", e.code, e.message), json);
                    continue;
                }
            };
            let now = std::time::Instant::now();
            self.timer
                .set_cadence(graph.push_delay, graph.pull_interval, now);
            self.relook(&graph);
            self.tick(top, &graph, now, json);
            // What the sync noticed, before `drained` can end the loop
            // (Terra #19704).
            self.notices();
        }
        self.notices();
    }

    /// The interval between looks, for `graph`'s settings now.
    fn relook(&mut self, graph: &GraphRef) {
        let every = look(graph);
        if every != self.every {
            self.every = every;
            SYNC_WAKE.every(every);
        }
    }

    /// One sync, when the timer says one is due for the destination
    /// approved now.
    fn tick(&mut self, top: &Path, graph: &GraphRef, now: std::time::Instant, json: bool) {
        let current = graph_sync::local_tip(top, graph);
        let approved = graph.remote.as_ref().and_then(|r| r.pinned.as_ref());
        if let Some(due) = self.timer.due(now, current.as_deref(), approved) {
            self.sync(top, graph, due, approved, json);
        }
    }

    fn say(&mut self, text: String, json: bool) {
        if self.last.as_deref() != Some(&text) && !json {
            eprintln!("agents up: {}", mdkg_session::digest::terminal_safe(&text));
        }
        self.last = Some(text);
    }

    /// One sync: a due pull only pulls; only a due push pushes.
    fn sync(
        &mut self,
        top: &Path,
        graph: &GraphRef,
        due: Due,
        approved: Option<&Destination>,
        json: bool,
    ) {
        let push = due == Due::Push;
        let ran = crate::coord::graph_git::with_effects(|fx| {
            graph_sync::run_once(
                top,
                graph,
                Who::Launcher,
                push,
                false,
                &definition_check,
                fx,
            )
        });
        match ran {
            Ok(out) => {
                // Recorded for the destination approved when it started; a
                // pin changed since is pulled from again.
                self.timer.succeeded(std::time::Instant::now(), approved);
                if out.after != out.before {
                    self.timer.moved(Some(&out.after));
                }
                if out.ahead {
                    self.timer.ahead(std::time::Instant::now());
                }
                let what = match (out.pushed, out.after != out.before) {
                    (true, _) => format!("graph pushed to {}", out.remote),
                    (false, true) => format!("graph pulled from {}", out.remote),
                    _ => String::new(),
                };
                if what.is_empty() {
                    self.last = None;
                } else {
                    self.say(what, json);
                }
                for c in &out.conflicts {
                    self.say(
                        format!(
                            "graph sync took the remote's version of {}; `{} graph conflicts` lists it",
                            output::shown_path(&c.path),
                            mdkg_format::program::BIN
                        ),
                        json,
                    );
                }
            }
            Err(e) => {
                // A failure or refusal records nothing; it only backs off
                // (DECISION 19 (T2)).
                self.timer.failed(due, std::time::Instant::now());
                self.say(format!("graph sync: {}: {}", e.code, e.message), json)
            }
        }
    }

    /// What was noticed since the last tick (a replay of pending writes,
    /// Terra #18984), with its hint: `up` prints no command envelope, so
    /// the syncer prints them, on every tick (Terra #19208 m4).
    fn notices(&self) {
        for d in output::take_notices() {
            let hint = d
                .hint
                .as_deref()
                .map(|h| format!(" ({})", mdkg_session::digest::terminal_safe(h)))
                .unwrap_or_default();
            eprintln!(
                "agents up: {}: {}{hint}",
                d.code.as_str(),
                mdkg_session::digest::terminal_safe(&d.message)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SYNC_LOOK, look_within};
    use std::time::Duration;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn the_sync_looks_every_30_s_unless_its_delays_are_shorter() {
        // The defaults: a 120 s push delay and a 900 s pull interval.
        assert_eq!(look_within(SYNC_LOOK, secs(120), secs(900)), secs(30));
        // A zero pull interval pulls only at start: the push delay decides.
        assert_eq!(look_within(SYNC_LOOK, secs(120), secs(0)), secs(30));
        assert_eq!(look_within(SYNC_LOOK, secs(5), secs(900)), secs(5));
        assert_eq!(look_within(SYNC_LOOK, secs(120), secs(10)), secs(10));
        // Never under a second, unless the setting's cap is.
        assert_eq!(
            look_within(SYNC_LOOK, Duration::from_millis(1), secs(900)),
            secs(1)
        );
        let short = Duration::from_millis(200);
        assert_eq!(look_within(short, secs(120), secs(900)), short);
    }
}
