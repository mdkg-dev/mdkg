//! Mail and leases through the mdkg CLI's JSON contract (`msg inbox`, `msg
//! wait`, `msg import`, `msg ack`, `claim`, `release`).
//!
//! The launcher reads and acks as the agent (`--as <agent>`), since it is
//! the agent's runtime, and imports as itself, so the reply's `via` names
//! the launcher.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::Value;

use mdkg_api::mail::launcher::{Look, LookError, LookQuery, Seen};
use mdkg_api::mail::{Inbox as CoordInbox, InboxQuery};
use mdkg_api::wake;
use mdkg_session::error::{CODE_MAIL_FAILED, ErrorKind, RunError};
use mdkg_session::mail::{
    CleanRelease, DigestImport, FaultSent, Header, Headers, HeldNode, Import, Inbox, Mail, Message,
    Note, Receipt, Renewal, ReviewImport, TaskTags, no_receipts,
};

/// Private installed-launcher receipt adapters. No CLI flag selects these.
#[derive(Debug, Clone, Copy)]
pub struct ReceiptCallbacks {
    pub review_import: fn(&CliMail, &ReviewImport<'_>) -> Result<(), RunError>,
    pub baseline: fn(&CliMail) -> Result<mdkg_api::store::ActivityCursor, RunError>,
    pub activity: fn(
        &CliMail,
        &mdkg_api::store::ActivityCursor,
        &str,
    ) -> Result<mdkg_api::store::ActivitySnapshot, RunError>,
    pub deliver: fn(&CliMail, &Receipt<'_>) -> Result<String, RunError>,
    /// Sends one fault occurrence.
    pub fault: fn(&CliMail, &crate::fault::Fault) -> Result<FaultSent, RunError>,
    /// Clears an agent's faults reporting a condition seen to end (their
    /// `clears`); returns the occurrences cleared.
    pub clear: fn(&CliMail, &str, &str) -> Result<Vec<String>, RunError>,
    /// How many occurrences of an agent's code were cleared.
    pub clears: fn(&CliMail, &str, &str) -> Result<u64, RunError>,
    /// The highest number of a message `from` sent that answers a message
    /// after `after`, or `after` when none ([`Mail::sent_to`]).
    pub sent: fn(&CliMail, &str, &Message, u64) -> Result<u64, RunError>,
}

/// The launcher's calls that name its own types or the store's: the
/// store's activity, a turn's git span and evidence, and a fault. The rest
/// of a turn's coordinator calls are [`Mail`]'s.
pub trait LauncherMail: Mail {
    fn receipt_baseline(&mut self) -> Result<mdkg_api::store::ActivityCursor, RunError> {
        Err(no_receipts())
    }
    fn receipt_activity(
        &mut self,
        _cursor: &mdkg_api::store::ActivityCursor,
        _agent: &str,
    ) -> Result<mdkg_api::store::ActivitySnapshot, RunError> {
        Err(no_receipts())
    }
    /// The graph nodes `agent` holds live leases on: one in-process read of
    /// the coordinator, no spawn.
    fn held_nodes(&mut self, agent: &str) -> Result<Vec<HeldNode>, RunError> {
        let cursor = self.receipt_baseline()?;
        let held = self.receipt_activity(&cursor, agent)?;
        let mut nodes: Vec<_> = held
            .leases
            .into_iter()
            .filter(|l| l.owner == agent)
            .filter_map(|lease| {
                Some(HeldNode {
                    key: lease.node?,
                    scope: lease.scope.to_string(),
                })
            })
            .collect();
        nodes.sort_by(|a, b| (&a.key, &a.scope).cmp(&(&b.key, &b.scope)));
        nodes.dedup();
        Ok(nodes)
    }
    /// Installed launchers use a snapshot for previews, before any receipt exists.
    fn starting_nodes(&mut self, agent: &str, _dry_run: bool) -> Result<Vec<HeldNode>, RunError> {
        self.held_nodes(agent)
    }
    fn receipt_tasks(
        &mut self,
        _pin: &mdkg_session::state::Pinned,
        _span: &crate::turn::receipt::GitSpan,
        _root: &str,
    ) -> Result<crate::turn::receipt::tasks::Evidence, RunError> {
        Err(no_receipts())
    }
    /// Sends one fault occurrence from `mdkg:supervisor`.
    fn fault_send(&mut self, _fault: &crate::fault::Fault) -> Result<FaultSent, RunError> {
        Err(no_receipts())
    }
}

/// Gives a launcher's own mdkg call the launcher's trace, never one it
/// inherited: a continuous supervisor reads only its `--traceparent`, so
/// a `$TRACEPARENT` from the shell that started it would otherwise stamp
/// days of receipts, acks and turn leases. A one-shot launcher's trace
/// (its flag, else its valid variable) goes as the flag.
fn pass_trace(command: &mut Command) {
    command.env_remove("TRACEPARENT");
    if let Some(traceparent) = mdkg_api::host::record_traceparent() {
        command.arg(format!("--traceparent={traceparent}"));
    }
}

/// [`Mail`] through the mdkg CLI.
#[derive(Debug, Clone)]
pub struct CliMail {
    /// The mdkg binary: `$MDKG_RUN_MDKG`, else the given default
    /// (usually the running executable).
    pub program: PathBuf,
    pub root: PathBuf,
    /// The launcher's own actor, used for imports.
    pub launcher: String,
    /// Who holds the turn lease (`<launcher>@run-<uuid>`). A supervisor
    /// uses its own ID and the watch ID so only its re-exec keeps the holder.
    pub holder: String,
    /// The git common dir the launcher trusts, passed to every mdkg it
    /// runs ($MDKG_TRUSTED_COMMON_DIR).
    pub trusted_common: Option<PathBuf>,
    /// The worktree `root` is in, which every mdkg it runs must find
    /// there ($MDKG_TRUSTED_WORKTREE).
    pub trusted_worktree: Option<PathBuf>,
    pub receipts: Option<ReceiptCallbacks>,
    /// Preserve selection of an overridden transport even if it names this binary.
    pub receipt_transport_overridden: bool,
    /// A supervisor's committed wake filter, used only for wake reads and
    /// waits. Ordinary inbox reads still include deferred mail.
    pub wake_kinds: Option<Vec<String>>,
    /// Whether idle waits look at the store in this process. False when
    /// `MDKG_RUN_MDKG` makes another mdkg the mail transport: an
    /// in-process look would bypass it, so every look is a CLI child.
    pub in_process_looks: bool,
    /// The host's doorbell safety interval for mail waits.
    pub wake_safety_poll: Option<Duration>,
}

/// The most pages of 100 [`CliMail::sender_of`] reads of a conversation
/// before it gives up, and the note wakes as any direct mail does.
const SENDER_PAGES: usize = 5;

/// The most bytes one of those pages may print (bodies included).
const SENDER_PAGE_MAX: u64 = 8 << 20;

/// How long a lookup's pages may take altogether.
const SENDER_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// `wait` ran out of time (exit 6).
const EXIT_WAIT_TIMEOUT: i32 = 6;

// One shared cap for holds, the local heartbeat and its verification, not
// five seconds per subprocess. Initial lookup does not yet know the expiry.
pub(crate) const RECEIVER_RENEWAL_BUDGET: Duration = Duration::from_secs(5);

/// How long the launcher's `release --clean` after a turn may take.
const RELEASE_CLEAN_BUDGET: Duration = Duration::from_secs(30);

/// How long past its own `--timeout` a `msg wait` child may run: all a
/// one-shot read (`--timeout 0`) between in-process waits gets.
const WAIT_SLACK: Duration = Duration::from_secs(10);

/// A receiver's non-waiting header read (`msg inbox`): its wall-clock bound.
const HEADER_READ_BUDGET: Duration = Duration::from_secs(10);

/// A bounded CLI call's wall-clock limit, and the name its timeout is
/// reported under: which call ran out of which bound.
#[derive(Debug, Clone, Copy)]
struct Bound {
    until: Instant,
    budget: Duration,
    name: &'static str,
}

impl Bound {
    fn new(name: &'static str, budget: Duration) -> Self {
        Self {
            until: Instant::now() + budget,
            budget,
            name,
        }
    }

    /// The message for `args` stopped at this bound: the command (its
    /// subcommand, its flags that take no value, and `--timeout`'s; never
    /// a value that could carry mail) and the bound.
    fn stopped(&self, program: &Path, args: &[&str], e: &std::io::Error) -> String {
        let split = args.iter().position(|a| *a == "--").unwrap_or(args.len());
        let args = &args[..split];
        let words = if args.first() == Some(&"msg") { 2 } else { 1 };
        let mut call: Vec<&str> = args.iter().take(words).copied().collect();
        let mut rest = args.iter().skip(words).copied().peekable();
        while let Some(a) = rest.next() {
            match a {
                "--timeout" => call.extend(["--timeout", rest.next().unwrap_or("?")]),
                "--after" | "--limit" => {
                    rest.next();
                }
                "--no-mark" => (),
                a if a.starts_with("--") && !a.contains('=') => call.push(a),
                _ => (),
            }
        }
        let program = program.file_name().map_or_else(
            || program.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        format!(
            "`{program} {}` timed out ({e}) under the {}'s {} s bound",
            call.join(" "),
            self.name,
            fmt_secs(self.budget)
        )
    }
}

fn fmt_secs(d: Duration) -> String {
    if d.subsec_millis() == 0 {
        d.as_secs().to_string()
    } else {
        format!("{:.1}", d.as_secs_f64())
    }
}

/// The same cap for a start's check of the lease it just claimed, before
/// anything runs on it: under load a few seconds weren't enough, and the
/// fresh lease has two hours left, so a longer wait can't let it lapse.
/// [`renewal_deadline`] still keeps half the lease in hand.
pub(crate) const RECEIVER_START_BUDGET: Duration = Duration::from_secs(60);

fn renewal_deadline(
    cap: Instant,
    lease_deadline_ms: u64,
    wall_now_ms: u64,
    mono_now: Instant,
) -> Option<Instant> {
    let remaining = lease_deadline_ms.checked_sub(wall_now_ms)?;
    if remaining == 0 {
        return None;
    }
    // Retain half the old lease as slack for admission/cleanup. This is a
    // wait budget, never a substitute for the dispatcher's epoch check.
    Some(cap.min(mono_now.checked_add(Duration::from_millis(remaining / 2))?))
}

impl CliMail {
    pub fn new(default_program: PathBuf, root: PathBuf, launcher: String) -> Self {
        let overridden = std::env::var_os("MDKG_RUN_MDKG").filter(|v| !v.is_empty());
        let receipt_transport_overridden = overridden.is_some();
        let program = overridden.map_or(default_program, PathBuf::from);
        let holder = format!("{launcher}@run-{}", uuid::Uuid::now_v7().simple());
        Self {
            program,
            root,
            launcher,
            holder,
            trusted_common: None,
            trusted_worktree: None,
            receipts: None,
            receipt_transport_overridden,
            wake_kinds: None,
            in_process_looks: !receipt_transport_overridden,
            wake_safety_poll: None,
        }
    }

    fn receipt_callbacks(&self) -> Result<ReceiptCallbacks, RunError> {
        if self.receipt_transport_overridden {
            return Err(RunError::failure(
                CODE_MAIL_FAILED,
                "receipt delivery refused: MDKG_RUN_MDKG overrides the mail transport",
            ));
        }
        self.receipts.ok_or_else(no_receipts)
    }

    fn wake_filter(&self) -> Option<String> {
        match &self.wake_kinds {
            Some(kinds) if !kinds.is_empty() => Some(format!("--kind={}", kinds.join(","))),
            // With no eligible kind, new mail may invalidate a wait but can
            // never pass the turn/receiver predicate. Keep the wait blocking
            // on the existing event transport rather than polling an empty list.
            Some(_) => None,
            None => Some(format!(
                "--channel-kind={}",
                mdkg_api::hook::mail::ROOM_WAKE_KINDS.join(",")
            )),
        }
    }

    fn header_call(
        &self,
        agent: &str,
        event: &str,
        after: Option<u64>,
        limit: usize,
        timeout: u64,
        wake: &dyn Fn() -> bool,
    ) -> Result<Option<Headers>, RunError> {
        // A reminder names at most five messages. Keep pages small even
        // when headless batch policy is larger: no-mark JSON still carries
        // bodies, which this typed decoder ignores. Allow pretty-printed
        // expansion of valid nested 64 KiB bodies without unbounded reads.
        let limit = limit.min(5);
        #[derive(Deserialize)]
        struct Diagnostic {
            code: String,
        }
        #[derive(Deserialize)]
        struct Envelope {
            ok: bool,
            data: Option<Headers>,
            #[serde(default)]
            diagnostics: Vec<Diagnostic>,
        }
        let mut command = Command::new(&self.program);
        mdkg_git::children::tally(&mut command);
        if let Some(c) = &self.trusted_common {
            command.env(mdkg_git::TRUSTED_COMMON_DIR_ENV, c);
        }
        if let Some(w) = &self.trusted_worktree {
            command.env(mdkg_git::TRUSTED_WORKTREE_ENV, w);
        }
        if mdkg_api::store::store_upgrades_allowed() {
            command.arg("--allow-store-upgrade");
        }
        pass_trace(&mut command);
        command
            .arg("--root")
            .arg(&self.root)
            .arg(format!("--as={agent}"))
            .args(["msg", event, "--no-mark"])
            .arg("--limit")
            .arg(limit.to_string())
            .arg("--json");
        if let Some(filter) = self.wake_filter() {
            command.arg(filter);
        }
        if let Some(after) = after {
            command.arg("--after").arg(after.to_string());
        }
        if event == "wait" {
            command.arg("--timeout").arg(timeout.to_string());
        }
        let out = if event == "wait" {
            match idle_output_waking(&mut command, timeout, 64 << 20, wake) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => return Ok(None),
                result => result,
            }
        } else {
            mdkg_session::bounded::capped_output(&mut command, 64 << 20, HEADER_READ_BUDGET)
        }
        .map_err(|e| {
            RunError::failure(
                CODE_MAIL_FAILED,
                if e.kind() == std::io::ErrorKind::TimedOut {
                    let bound = if event == "wait" {
                        Duration::from_secs(timeout) + WAIT_SLACK
                    } else {
                        HEADER_READ_BUDGET
                    };
                    format!(
                        "receiver header read (`msg {event}`) timed out ({e}) under its {} s bound",
                        fmt_secs(bound)
                    )
                } else {
                    "receiver header read failed".to_owned()
                },
            )
        })?;
        let envelope: Envelope = serde_json::from_slice(&out.stdout).map_err(|_| {
            RunError::failure(
                CODE_MAIL_FAILED,
                "receiver header read returned an invalid envelope",
            )
        })?;
        if envelope.ok && out.status.success() {
            return envelope.data.map(Some).ok_or_else(|| {
                RunError::failure(CODE_MAIL_FAILED, "receiver header page is missing")
            });
        }
        if event == "wait" && envelope.diagnostics.iter().any(|d| d.code == WAIT_TIMEOUT) {
            return Ok(None);
        }
        Err(RunError::failure(
            CODE_MAIL_FAILED,
            "receiver header read was refused",
        ))
    }

    /// One page of `msg thread <id> --no-mark` after `after`, its envelope's
    /// `data`: at most [`SENDER_PAGE_MAX`] bytes, within `limit`.
    fn thread_page(
        &self,
        agent: &str,
        id: &str,
        after: u64,
        limit: std::time::Duration,
    ) -> Result<Value, RunError> {
        let failed = || RunError::failure(CODE_MAIL_FAILED, "receiver sender lookup failed");
        let mut command = Command::new(&self.program);
        mdkg_git::children::tally(&mut command);
        if let Some(c) = &self.trusted_common {
            command.env(mdkg_git::TRUSTED_COMMON_DIR_ENV, c);
        }
        if let Some(w) = &self.trusted_worktree {
            command.env(mdkg_git::TRUSTED_WORKTREE_ENV, w);
        }
        if mdkg_api::store::store_upgrades_allowed() {
            command.arg("--allow-store-upgrade");
        }
        pass_trace(&mut command);
        command
            .arg("--root")
            .arg(&self.root)
            .arg(format!("--as={agent}"))
            .args(["msg", "thread", "--no-mark", "--limit", "100", "--after"])
            .arg(after.to_string())
            .arg("--json")
            .arg("--")
            .arg(id);
        let out = mdkg_session::bounded::capped_output(&mut command, SENDER_PAGE_MAX, limit).map_err(|e| {
            if e.kind() == std::io::ErrorKind::TimedOut {
                RunError::failure(
                    CODE_MAIL_FAILED,
                    format!(
                        "receiver sender lookup (`msg thread`) timed out: stopped unanswered at \
                         the end of its {} s bound",
                        SENDER_BUDGET.as_secs()
                    ),
                )
            } else {
                failed()
            }
        })?;
        let envelope: Value = serde_json::from_slice(&out.stdout).map_err(|_| failed())?;
        if envelope["ok"] != true || !out.status.success() {
            return Err(failed());
        }
        Ok(envelope["data"].clone())
    }

    /// When this holder's lease on a turn ends, or `None` when it holds
    /// none: `holds` answers a turn from the local store alone.
    fn turn_deadline(&self, scope: &str) -> Result<Option<u64>, RunError> {
        self.turn_deadline_until(scope, None).map_err(|r| r.error)
    }

    fn turn_deadline_until(
        &self,
        scope: &str,
        bound: Option<Bound>,
    ) -> Result<Option<u64>, Renewal> {
        let (_, data) = self.call_bounded(&self.holder, &["holds", "--", scope], bound)?;
        Ok(if data["holds"] == true {
            data["lease"]["deadline_ms"].as_u64()
        } else {
            None
        })
    }

    /// Runs one command and returns its envelope's `data`, or the first
    /// error diagnostic as a [`RunError`].
    fn call(&self, actor: &str, args: &[&str]) -> Result<(i32, Value), RunError> {
        self.call_until(actor, args, None)
    }

    fn call_until(
        &self,
        actor: &str,
        args: &[&str],
        bound: Option<Bound>,
    ) -> Result<(i32, Value), RunError> {
        self.call_bounded(actor, args, bound).map_err(|r| r.error)
    }

    /// [`CliMail::call_until`], saying whether a bounded call timed out.
    /// A `msg wait` with no bound of its own is bounded at its `--timeout`
    /// plus [`WAIT_SLACK`]: a one-shot read (`--timeout 0`) gets that
    /// slack alone.
    fn call_bounded(
        &self,
        actor: &str,
        args: &[&str],
        bound: Option<Bound>,
    ) -> Result<(i32, Value), Renewal> {
        let failed = |error| Renewal {
            error,
            timed_out: false,
        };
        // `--json` goes before any `--`, after which everything is a value.
        let split = args.iter().position(|a| *a == "--").unwrap_or(args.len());
        let mut cmd = Command::new(&self.program);
        mdkg_git::children::tally(&mut cmd);
        if let Some(c) = &self.trusted_common {
            cmd.env(mdkg_git::TRUSTED_COMMON_DIR_ENV, c);
        }
        if let Some(w) = &self.trusted_worktree {
            cmd.env(mdkg_git::TRUSTED_WORKTREE_ENV, w);
        }
        // A launcher allowed to upgrade the store passes that on: its own
        // mail calls run the same build.
        if mdkg_api::store::store_upgrades_allowed() {
            cmd.arg("--allow-store-upgrade");
        }
        pass_trace(&mut cmd);
        cmd.arg("--root")
            .arg(&self.root)
            .arg(format!("--as={actor}"))
            .args(&args[..split])
            .arg("--json")
            .args(&args[split..]);
        let waited = (bound.is_none() && args.starts_with(&["msg", "wait"])).then(|| {
            let timeout: u64 = args
                .windows(2)
                .find(|pair| pair[0] == "--timeout")
                .and_then(|pair| pair[1].parse().ok())
                .unwrap_or(600);
            let budget = Duration::from_secs(timeout) + WAIT_SLACK;
            (
                timeout,
                Bound::new(
                    if timeout == 0 {
                        "one-shot mail read"
                    } else {
                        "mail wait"
                    },
                    budget,
                ),
            )
        });
        let out = match (bound, waited) {
            (Some(bound), _) => bounded_output(&mut cmd, bound.until),
            (None, Some((timeout, _))) => idle_output(&mut cmd, timeout, 64 << 20),
            (None, None) => {
                mdkg_git::children::note_spawn();
                let out = cmd.output();
                mdkg_git::children::count_program(cmd.get_program(), out.is_ok());
                out
            }
        }
        .map_err(|e| Renewal {
            timed_out: e.kind() == std::io::ErrorKind::TimedOut,
            error: RunError::failure(
                if e.kind() == std::io::ErrorKind::Interrupted {
                    WAIT_TIMEOUT
                } else {
                    CODE_MAIL_FAILED
                },
                match bound.or(waited.map(|(_, b)| b)) {
                    Some(b) if e.kind() == std::io::ErrorKind::TimedOut => {
                        b.stopped(&self.program, args, &e)
                    }
                    _ => format!("can't run {}: {e}", self.program.display()),
                },
            ),
        })?;
        let code = out.status.code().unwrap_or(-1);
        let envelope: Value = serde_json::from_slice(&out.stdout).map_err(|_| {
            failed(
                RunError::failure(
                    CODE_MAIL_FAILED,
                    format!(
                        "`{}` didn't print the JSON contract (exit {code})",
                        args.first().copied().unwrap_or_default()
                    ),
                )
                .with_hint("the messaging commands (M1) may not be in this mdkg build"),
            )
        })?;
        if envelope.get("ok").and_then(Value::as_bool) == Some(true) {
            return Ok((code, envelope.get("data").cloned().unwrap_or(Value::Null)));
        }
        let diag = envelope
            .get("diagnostics")
            .and_then(Value::as_array)
            .and_then(|d| {
                d.iter()
                    .find(|x| x.get("severity").and_then(Value::as_str) == Some("error"))
                    .or_else(|| d.first())
            });
        let text = |k: &str| diag.and_then(|d| d.get(k)).and_then(Value::as_str);
        let mut e = RunError::new(
            ErrorKind::from_exit(code),
            text("code").unwrap_or(CODE_MAIL_FAILED),
            text("message").unwrap_or("the mail command failed"),
        );
        e.hint = text("hint").map(String::from);
        if code == EXIT_WAIT_TIMEOUT {
            e.code = WAIT_TIMEOUT.to_string();
        }
        Err(failed(e))
    }

    /// The coordinator store this client's mail is in: under the trusted
    /// common folder, or the one git names for `root` (asked once per
    /// root).
    fn store_file(&self) -> PathBuf {
        static COMMON: std::sync::Mutex<std::collections::BTreeMap<PathBuf, PathBuf>> =
            std::sync::Mutex::new(std::collections::BTreeMap::new());
        let common = self.trusted_common.clone().unwrap_or_else(|| {
            let mut known = COMMON.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = known.get(&self.root) {
                return c.clone();
            }
            // Without git's answer, the usual place: the wait then still
            // looks every safety interval.
            let c = mdkg_git::common_dir(&self.root).unwrap_or_else(|_| self.root.join(".git"));
            known.insert(self.root.clone(), c.clone());
            c
        });
        common.join("mdkg").join("coord.sqlite")
    }

    /// The wake selection a look makes, as [`Self::wake_filter`] gives the
    /// CLI's: a nonempty committed filter's kinds, nothing for an empty
    /// one, else the waking channel kinds.
    fn wake_query(&self, after: Option<u64>, limit: Option<usize>) -> InboxQuery {
        let (kinds, room_kinds) = match &self.wake_kinds {
            Some(kinds) => (kinds.clone(), Vec::new()),
            None => (
                Vec::new(),
                mdkg_api::hook::mail::ROOM_WAKE_KINDS
                    .iter()
                    .map(|k| (*k).to_string())
                    .collect(),
            ),
        };
        InboxQuery {
            kinds,
            room_kinds,
            after,
            limit,
            now_ms: mdkg_format::time::now_ms(),
            ..InboxQuery::default()
        }
    }

    /// Waits up to `timeout_secs` for `agent`'s waking mail after `after`,
    /// in this process: it looks at the start, after each ring of the
    /// store's doorbell ([`wake::wait_for_mailbox`]), and each safety poll, and
    /// starts no process while the store is one this build reads. A look
    /// that finds mail ends the wait with `found(Some(inbox))`; a store
    /// replaced or restored under it ends the wait with `found(None)`, so
    /// the caller reads again from its own cursor (failing toward waking).
    ///
    /// Looks run `cli` instead, a one-shot CLI read at most once a
    /// [`MIN_CLI_GAP`], when the mail transport is overridden
    /// (`MDKG_RUN_MDKG`), and for a look this build can't make: a store
    /// to upgrade, a hot journal to recover, or a newer build's store that
    /// was already newer when this supervisor started. A store a newer
    /// build moved since then stops the supervisor at once, to re-exec as
    /// its reload watch does. `None` at the deadline, or when the
    /// supervisor stops or `wake` says so.
    ///
    /// With no `wake`, under a supervisor whose every stop rings the
    /// doorbell ([`crate::supervise::Control::rings`]), the wait asks for a
    /// stop only when woken, so an idle wait wakes for nothing; else it
    /// asks every 200 ms.
    #[allow(clippy::too_many_arguments)]
    fn wait_in_process<T>(
        &self,
        agent: &str,
        after: Option<u64>,
        limit: Option<usize>,
        timeout_secs: u64,
        wake: Option<&dyn Fn() -> bool>,
        found: impl Fn(Option<CoordInbox>) -> T,
        mut cli: impl FnMut() -> Result<Option<T>, RunError>,
    ) -> Result<Option<T>, RunError> {
        let deadline = Instant::now() + Duration::from_secs(timeout_secs);
        let rung = wake.is_none() && crate::supervise::rung_store().is_some();
        let stop = || crate::supervise::stop_requested() || wake.is_some_and(|w| w());
        let stop: &dyn Fn() -> bool = &stop;
        let store = self.store_file();
        let mut look = self.in_process_looks.then(|| Look::new(&store));
        // When the last CLI look started: CLI looks keep their gap.
        let mut cli_at: Option<Instant> = None;
        // Waits out the gap since the last CLI look; whether it stopped.
        let gap = |cli_at: Option<Instant>| {
            cli_at.is_some_and(|at| pause_until((at + MIN_CLI_GAP).min(deadline), stop))
        };
        let mut note = note_once;
        // The look reads `agent`'s own mailbox and its roles' (a delivery
        // to a role rings each holder's): armed for its own, other
        // mailboxes' mail doesn't wake it.
        let mut look_once = || {
            let in_process = match look.as_mut() {
                None => None,
                Some(look) => {
                    let query = self.wake_query(after, limit);
                    let selection = LookQuery {
                        actor: agent,
                        mailbox: None,
                        senders: &[],
                        query: &query,
                    };
                    Some(look.look(&selection, mdkg_format::time::now_ms()))
                }
            };
            match route(agent, in_process) {
                Route::Mail(inbox) => return Ok(Some(Some(found(Some(inbox))))),
                Route::Nothing => return Ok(None),
                Route::Reset => return Ok(Some(Some(found(None)))),
                Route::Failed(e) => return Err(e),
                Route::Newer(seen) => match newer_look(
                    agent,
                    &seen,
                    deadline,
                    stop,
                    self.wake_safety_poll.unwrap_or(NEWER_GAP_DEFAULT),
                ) {
                    NewerLook::Now => {}
                    NewerLook::NotYet => return Ok(None),
                    NewerLook::Stop => return Ok(Some(None)),
                },
                Route::Cli => {
                    if gap(cli_at) {
                        return Ok(Some(None));
                    }
                }
            }
            cli_at = Some(Instant::now());
            Ok(cli()?.map(Some))
        };
        // The first look runs once the doorbell is armed; a test may hold
        // the wait just before it, and just after it when it found nothing.
        let mut hold = first_look_hold();
        let check = move || {
            let hold = hold.take();
            if let Some(dir) = &hold {
                hold_at(dir, "armed");
            }
            let looked = look_once();
            if let (Some(dir), Ok(None)) = (&hold, &looked) {
                hold_at(dir, "looked");
            }
            looked
        };
        let waited = if rung {
            wake::wait_for_mailbox_rung(
                &store,
                Some(agent),
                deadline,
                self.wake_safety_poll,
                stop,
                &mut note,
                check,
            )
        } else {
            wake::wait_for_mailbox(
                &store,
                Some(agent),
                deadline,
                self.wake_safety_poll,
                Some(stop),
                &mut note,
                check,
            )
        }?;
        Ok(match waited {
            wake::Waited::Found(found) => found,
            // The doorbell's store was replaced: wake, and read again.
            wake::Waited::Stale => Some(found(None)),
            wake::Waited::Deadline | wake::Waited::Stopped => None,
        })
    }

    fn inbox_from(data: Value) -> Result<Inbox, RunError> {
        serde_json::from_value(data).map_err(|e| {
            RunError::failure(CODE_MAIL_FAILED, format!("unexpected inbox output: {e}"))
        })
    }
}

/// The test hook that pins a mail wait's re-arm window: in a debug build
/// with `MDKG_TEST_HOLD_FIRST_LOOK=<dir>`, every in-process mail wait
/// stops twice around its first look, once its doorbell is armed: before
/// the look, and after it when it found nothing (before the wait blocks).
/// At each it writes `<dir>/armed` or `<dir>/looked` and waits until the
/// test removes the file (a minute at most). Release builds never hold.
pub const HOLD_FIRST_LOOK_ENV: &str = "MDKG_TEST_HOLD_FIRST_LOOK";

fn first_look_hold() -> Option<PathBuf> {
    if !cfg!(debug_assertions) {
        return None;
    }
    std::env::var_os(HOLD_FIRST_LOOK_ENV)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
}

/// Writes `<dir>/<point>`, then waits until it's gone.
fn hold_at(dir: &Path, point: &str) {
    let marker = dir.join(point);
    if std::fs::write(&marker, b"").is_err() {
        return;
    }
    let until = Instant::now() + Duration::from_secs(60);
    while marker.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What a supervisor's wait does with one look (the design's version and
/// fault tables).
#[derive(Debug)]
enum Route {
    /// Mail: the wait ends with it.
    Mail(CoordInbox),
    /// No new mail, or an absent store (its creation rings): keep waiting.
    Nothing,
    /// The store was replaced, removed or restored: wake, and the turn
    /// reads from its own cursor.
    Reset,
    /// A store or mail fault: `run.mail_failed`, the mail-error backoff.
    Failed(RunError),
    /// A newer build's store (what the look said): stop if it moved since
    /// this supervisor started (the reload watch re-execs it), else a CLI
    /// look at the safety poll's cadence ([`newer_look`]).
    Newer(String),
    /// A CLI look, at most one per [`MIN_CLI_GAP`]: the transport is
    /// overridden (no in-process look was made), or the store needs an
    /// upgrade or crash recovery, which only a writer makes.
    Cli,
}

fn route(agent: &str, look: Option<Result<Seen, LookError>>) -> Route {
    match look {
        Some(Ok(Seen::Mail(inbox))) => Route::Mail(inbox),
        Some(Ok(Seen::Nothing | Seen::Unchanged)) => Route::Nothing,
        Some(Ok(Seen::Reset)) => Route::Reset,
        Some(Err(e @ (LookError::Store(_) | LookError::Mail(_)))) => {
            Route::Failed(look_failed(agent, &e))
        }
        Some(Err(e @ LookError::Newer(_))) => Route::Newer(e.to_string()),
        None | Some(Err(LookError::Upgrade { .. } | LookError::Recovery(_))) => Route::Cli,
    }
}

/// A look's store or mail fault as the supervisor reports it:
/// `run.mail_failed`, naming the code the CLI gives the same fault (a store
/// fault is the CLI's `coord.store_failed`), so an operator can tell a busy
/// or damaged store from a mail read error.
fn look_failed(agent: &str, e: &LookError) -> RunError {
    let code = match e {
        LookError::Mail(_) => "a mail read error",
        _ => mdkg_format::diag::Code::CoordStoreFailed.as_str(),
    };
    RunError::failure(
        CODE_MAIL_FAILED,
        format!("{agent}'s mail look failed ({code}): {e}"),
    )
}

/// What a wait does after a look found a newer build's store.
#[derive(Debug, PartialEq, Eq)]
enum NewerLook {
    /// A CLI look, now.
    Now,
    /// None before the deadline: keep waiting.
    NotYet,
    /// Stop: asked to, or the store moved since this supervisor started.
    Stop,
}

/// When each agent's last CLI look at a newer build's store started, in
/// this process: the cadence holds across its waits.
static NEWER_LOOKS: std::sync::Mutex<std::collections::BTreeMap<String, Instant>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// How often an older supervisor makes a CLI look with no safety interval.
const NEWER_GAP_DEFAULT: Duration = Duration::from_secs(30);

/// A look found the store at a newer build's versions (`seen`, the look's
/// words). `agent`'s CLI looks run at most once per `gap`, across
/// waits, instead of on every ring, and so does the reload check, which
/// reads git: a store that moved since this supervisor started stops it,
/// and the reload watch's store reason re-execs it, with no report here (the
/// supervisor says why it stopped). Otherwise the first look is reported
/// once per process ([`report_newer`]).
fn newer_look(
    agent: &str,
    seen: &str,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
    gap: Duration,
) -> NewerLook {
    newer_look_with(
        agent,
        seen,
        deadline,
        stop,
        gap,
        &crate::supervise::restart_due_now,
    )
}

/// [`newer_look`], with the reload check `restart_due`.
fn newer_look_with(
    agent: &str,
    seen: &str,
    deadline: Instant,
    stop: &dyn Fn() -> bool,
    gap: Duration,
    restart_due: &dyn Fn() -> bool,
) -> NewerLook {
    let last = NEWER_LOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(agent)
        .copied();
    if let Some(at) = last {
        let due = at + gap;
        if pause_until(due.min(deadline), stop) {
            return NewerLook::Stop;
        }
        if Instant::now() < due {
            return NewerLook::NotYet;
        }
    }
    NEWER_LOOKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(agent.to_string(), Instant::now());
    if restart_due() {
        return NewerLook::Stop;
    }
    report_newer(seen, gap);
    NewerLook::Now
}

/// What a supervisor older than the store reports: what the look found,
/// this build's versions, and what it does about it.
fn newer_report(seen: &str, gap: Duration) -> String {
    format!(
        "{seen} (a newer mdkg wrote it); this mdkg {} reads store {}, so its mail looks are CLI \
         reads once every {} s until it restarts on a build that reads the store",
        env!("CARGO_PKG_VERSION"),
        mdkg_api::store::build_label(),
        gap.as_secs()
    )
}

/// Reports a newer build's store: a warning on stderr (the supervisor's
/// log), once per process, and the same text in its supervisor record for
/// `agents status`, which keeps the first note it records. A record write
/// that fails is tried again at the next look that goes ahead (one per
/// safety poll), and its failure is said once.
fn report_newer(seen: &str, gap: Duration) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SAID: AtomicBool = AtomicBool::new(false);
    static WRITE_FAILED: AtomicBool = AtomicBool::new(false);
    let report = newer_report(seen, gap);
    if !SAID.swap(true, Ordering::Relaxed) {
        eprintln!("warning: mail wait: {report}");
    }
    if let Err(e) = crate::supervise::note_store_newer(&report)
        && !WRITE_FAILED.swap(true, Ordering::Relaxed)
    {
        eprintln!(
            "warning: mail wait: can't record it in the supervisor record (tried again at the next look): {}",
            e.message
        );
    }
}

/// The least time between two CLI looks of one wait: a busy store rings
/// on every commit, and each CLI look is a process with git children of its
/// own. In-process looks have no gap: one costs a `PRAGMA data_version`.
pub const MIN_CLI_GAP: Duration = Duration::from_secs(2);

/// Sleeps until `until` unless `stop` says to stop first, asking it every
/// 200 ms; whether it stopped.
fn pause_until(until: Instant, stop: &dyn Fn() -> bool) -> bool {
    loop {
        if stop() {
            return true;
        }
        let now = Instant::now();
        if now >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200).min(until - now));
    }
}

/// A doorbell note (polling instead of the socket, a missed ring), logged
/// once per supervisor process.
fn note_once(note: &wake::Note) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static POLLING: AtomicBool = AtomicBool::new(false);
    static MISSED: AtomicBool = AtomicBool::new(false);
    let said = match note {
        wake::Note::Polling(_) => &POLLING,
        wake::Note::Missed => &MISSED,
    };
    if !said.swap(true, Ordering::Relaxed) {
        eprintln!("warning: mail wait: {}", note.message());
    }
}

/// A wake's inbox from a look: the headers a wake needs. Bodies, nodes and
/// replaced messages are left out: a wake is a signal, and the turn reads
/// its inbox through the CLI, which marks what it shows.
fn wake_inbox(inbox: CoordInbox) -> Inbox {
    Inbox {
        lease_requests: Vec::new(),
        messages: inbox
            .messages
            .into_iter()
            .map(|m| Message {
                message_id: m.message_id,
                seq: m.seq,
                digest: m.digest,
                context_id: Some(m.context_id),
                kind: m.kind,
                sender: m.sender,
                via: m.via,
                room: m.room,
                sent_at: None,
                nodes: Vec::new(),
                supersedes: Vec::new(),
                parts: Vec::new(),
            })
            .collect(),
        cursor: Some(inbox.cursor),
        more: inbox.more,
    }
}

/// A receiver's header page from a look.
fn wake_headers(inbox: CoordInbox) -> Headers {
    Headers {
        messages: inbox
            .messages
            .into_iter()
            .map(|m| Header {
                seq: m.seq,
                kind: m.kind,
                sender: m.sender,
                room: m.room,
                reference_ids: m.reference_ids,
            })
            .collect(),
        cursor: Some(inbox.cursor),
        more: inbox.more,
    }
}

const WAIT_TIMEOUT: &str = "msg.wait_timeout";

/// The most headers a receiver's wake page lists, as `header_call` caps
/// its CLI page.
const HEADER_PAGE: usize = 5;

impl Mail for CliMail {
    fn turn_ended(&mut self) {
        wake::ring(&self.store_file());
    }

    fn tasks_have_tag(&mut self, tasks: &[String], held: &[HeldNode], tag: &str) -> TaskTags {
        self.receipt_callbacks().map_or_else(
            |_| TaskTags {
                matched: false,
                unreadable: tasks.to_vec(),
            },
            |_| crate::turn::receipt::tasks::graph::tasks_have_tag(self, tasks, held, tag),
        )
    }

    fn attest_review_import(&mut self, proof: &ReviewImport<'_>) -> Result<(), RunError> {
        (self.receipt_callbacks()?.review_import)(self, proof)
    }
    fn digest_inbox_after(
        &mut self,
        agent: &str,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Inbox, RunError> {
        let limit = limit.to_string();
        let after = after.map(|n| n.to_string());
        let mut args = vec!["msg", "inbox", "--no-mark", "--limit", &limit];
        match &after {
            Some(a) => args.extend(["--after", a]),
            // A first page names the lease requests waiting on the agent.
            None => args.push("--lease-requests"),
        }
        let (_, data) = self.call(agent, &args)?;
        Self::inbox_from(data)
    }
    fn preview_inbox_after(
        &mut self,
        agent: &str,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Inbox, RunError> {
        let limit = limit.to_string();
        let after = after.map(|n| n.to_string());
        let mut args = vec![
            "msg",
            "inbox",
            "--no-mark",
            "--no-reminders",
            "--limit",
            &limit,
        ];
        match &after {
            Some(a) => args.extend(["--after", a]),
            None => args.push("--lease-requests"),
        }
        let (_, data) = self.call(agent, &args)?;
        Self::inbox_from(data)
    }
    fn mark_digest_shown(&mut self, agent: &str, messages: &[Message]) -> Result<(), RunError> {
        for chunk in messages.chunks(100) {
            let flags: Vec<String> = chunk
                .iter()
                .map(|m| format!("--mark-shown={}/{}/{}", m.seq, m.digest, m.message_id))
                .collect();
            let mut args = vec!["msg", "inbox"];
            args.extend(flags.iter().map(String::as_str));
            self.call(agent, &args)?;
        }
        Ok(())
    }
    fn wait_digest(
        &mut self,
        agent: &str,
        after: Option<u64>,
        timeout_secs: u64,
    ) -> Result<Option<Inbox>, RunError> {
        let after_n = after;
        let after = after.map(|n| n.to_string());
        let kinds = self.wake_filter();
        let mut args = vec!["msg", "wait", "--no-mark", "--timeout", "0"];
        if let Some(kinds) = &kinds {
            args.push(kinds);
        }
        if let Some(a) = &after {
            args.extend(["--after", a]);
        }
        self.wait_in_process(
            agent,
            after_n,
            None,
            timeout_secs,
            None,
            |inbox| inbox.map(wake_inbox).unwrap_or_default(),
            || match self.call(agent, &args) {
                Ok((_, data)) => Self::inbox_from(data).map(Some),
                Err(e) if e.code == WAIT_TIMEOUT => Ok(None),
                Err(e) => Err(e),
            },
        )
    }
    fn import_digest(&mut self, i: &DigestImport<'_>) -> Result<String, RunError> {
        let mut args = vec![
            "msg".to_string(),
            "import".into(),
            format!("--kind={}", i.kind),
            format!("--from={}", i.from),
            format!("--to={}", i.to),
        ];
        args.extend(i.nodes.iter().map(|n| format!("--node-id={n}")));
        if let Some(answer) = i.answer {
            args.push(format!("--reply-to={answer}"));
        } else {
            args.push("--standalone".into());
        }
        args.extend(
            i.references
                .iter()
                .filter(|r| Some(r.as_str()) != i.answer)
                .map(|r| format!("--reply-to={r}")),
        );
        args.push("--".into());
        args.push(i.file.display().to_string());
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let launcher = self.launcher.clone();
        let (_, data) = self.call(&launcher, &refs)?;
        data.pointer("/message/messageId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| {
                RunError::failure(CODE_MAIL_FAILED, "msg import didn't return a messageId")
            })
    }
    fn decision_audit(&mut self, agent: &str, ids: &[String]) -> Result<Vec<Value>, RunError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let flags: Vec<String> = ids.iter().map(|id| format!("--message={id}")).collect();
        let mut args = vec!["msg", "decisions"];
        args.extend(flags.iter().map(String::as_str));
        let (_, data) = self.call(agent, &args)?;
        data.get("decisions")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| RunError::failure(CODE_MAIL_FAILED, "unexpected decision audit output"))
    }
    fn receipt_send(&mut self, receipt: &Receipt<'_>) -> Result<String, RunError> {
        (self.receipt_callbacks()?.deliver)(self, receipt)
    }
    fn sent_to(&mut self, from: &str, answers: &Message, after: u64) -> Result<u64, RunError> {
        (self.receipt_callbacks()?.sent)(self, from, answers, after)
    }
    fn fault_clear(&mut self, agent: &str, condition: &str) -> Result<Vec<String>, RunError> {
        (self.receipt_callbacks()?.clear)(self, agent, condition)
    }
    fn fault_clears(&mut self, agent: &str, code: &str) -> Result<u64, RunError> {
        (self.receipt_callbacks()?.clears)(self, agent, code)
    }
    fn headers(
        &mut self,
        agent: &str,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Headers, RunError> {
        self.header_call(agent, "inbox", after, limit, 0, &|| false)?
            .ok_or_else(|| RunError::failure(CODE_MAIL_FAILED, "missing header page"))
    }
    fn wait_headers(
        &mut self,
        agent: &str,
        after: Option<u64>,
        timeout_secs: u64,
    ) -> Result<Option<Headers>, RunError> {
        self.wait_in_process(
            agent,
            after,
            Some(HEADER_PAGE),
            timeout_secs,
            None,
            |inbox| inbox.map(wake_headers).unwrap_or_default(),
            || self.header_call(agent, "wait", after, 200, 0, &|| false),
        )
    }
    fn wait_headers_waking(
        &mut self,
        agent: &str,
        after: Option<u64>,
        timeout_secs: u64,
        wake: &dyn Fn() -> bool,
    ) -> Result<Option<Headers>, RunError> {
        self.wait_in_process(
            agent,
            after,
            Some(HEADER_PAGE),
            timeout_secs,
            Some(wake),
            |inbox| inbox.map(wake_headers).unwrap_or_default(),
            || self.header_call(agent, "wait", after, 200, 0, wake),
        )
    }
    fn inbox(&mut self, agent: &str, limit: usize) -> Result<Inbox, RunError> {
        let limit = limit.to_string();
        let args = ["msg", "inbox", "--lease-requests", "--limit", &limit];
        let (_, data) = self.call(agent, &args)?;
        Self::inbox_from(data)
    }
    fn receipts(&mut self, agent: &str, limit: usize) -> Result<Inbox, RunError> {
        let limit = limit.to_string();
        let args = ["msg", "inbox", "--kind", "receipt", "--limit", &limit];
        let (_, data) = self.call(agent, &args)?;
        Self::inbox_from(data)
    }

    fn inbox_after(
        &mut self,
        agent: &str,
        after: Option<u64>,
        limit: usize,
    ) -> Result<Inbox, RunError> {
        let limit = limit.to_string();
        let after = after.map(|a| a.to_string());
        let mut args = vec!["msg", "inbox", "--limit", &limit];
        if let Some(a) = &after {
            args.extend(["--after", a]);
        }
        let (_, data) = self.call(agent, &args)?;
        Self::inbox_from(data)
    }

    fn wait(
        &mut self,
        agent: &str,
        after: Option<u64>,
        timeout_secs: u64,
    ) -> Result<Option<Inbox>, RunError> {
        let after_s = after.map(|a| a.to_string());
        // A nonempty configured filter applies to direct and channel mail.
        // Without it, keep the default channel selection. An empty filter
        // permits event invalidation but never passes the turn predicate.
        let kinds = self.wake_filter();
        // CLI looks (`--timeout 0`), when a look can't be made in this
        // process: the same command and filters as a long wait. Neither
        // kind of look marks mail shown: a wake is a signal, and the turn's
        // own inbox read marks what the agent is shown.
        let mut args = vec!["msg", "wait", "--no-mark", "--timeout", "0"];
        if let Some(kinds) = &kinds {
            args.push(kinds);
        }
        if let Some(a) = &after_s {
            args.extend(["--after", a]);
        }
        self.wait_in_process(
            agent,
            after,
            None,
            timeout_secs,
            None,
            |inbox| inbox.map(wake_inbox).unwrap_or_default(),
            || match self.call(agent, &args) {
                Ok((_, data)) => Self::inbox_from(data).map(Some),
                Err(e) if e.code == WAIT_TIMEOUT => Ok(None),
                Err(e) => Err(e),
            },
        )
    }

    fn import(&mut self, i: &Import<'_>) -> Result<String, RunError> {
        // Ids and names come from other agents: `--flag=value` keeps one that
        // starts with `-` from parsing as a flag, and `--to` splits on
        // commas, so a comma in a name would add recipients.
        if i.room.is_none() && i.to.contains(',') {
            return Err(RunError::failure(
                CODE_MAIL_FAILED,
                "the sender's name contains a comma, so the reply can't be addressed to it alone",
            ));
        }
        let mut args = vec![
            "msg".to_string(),
            "import".into(),
            format!("--kind={}", i.kind),
            format!("--from={}", i.from),
            format!("--reply-to={}", i.reply_to),
            match i.room {
                Some(r) => format!("--room={r}"),
                None => format!("--to={}", i.to),
            },
        ];
        if let Some(c) = i.context {
            args.push(format!("--context={c}"));
        }
        args.push("--".into());
        args.push(i.file.display().to_string());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let launcher = self.launcher.clone();
        let (_, data) = self.call(&launcher, &args)?;
        data.pointer("/message/messageId")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| {
                RunError::failure(CODE_MAIL_FAILED, "msg import didn't return a messageId")
            })
    }

    fn ack(&mut self, agent: &str, ids: &[String], outcome: &str) -> Result<(), RunError> {
        let outcome = format!("--outcome={outcome}");
        let mut args = vec!["msg", "ack", &outcome, "--"];
        args.extend(ids.iter().map(String::as_str));
        self.call(agent, &args).map(|_| ())
    }

    fn claim(&mut self, scope: &str) -> Result<(), RunError> {
        let holder = self.holder.clone();
        self.call(&holder, &["claim", scope]).map(|_| ())
    }

    fn renew(&mut self, scope: &str) -> Result<(), RunError> {
        // The holder is this process's alone, so `renew` extends the turn
        // and nothing else.
        let holder = self.holder.clone();
        // Not needed for `renew` itself, which works without main's ref
        // beside an authority; only to read a failure (verification of
        // ec063a4).
        let before = self.turn_deadline(scope).ok().flatten();
        match self.call(&holder, &["renew"]) {
            Ok((_, data)) => {
                let renewed = data["renewed"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|r| r["scope"] == scope));
                if renewed {
                    return Ok(());
                }
            }
            // A turn is renewed here and never handed to a lease
            // authority, but `renew` fails when the authority does, with
            // whatever exit it gave: the turn's own deadline says whether
            // it moved (verification of 4f92eb3 and ec063a4). One held by
            // someone else has none here, and claiming it is refused.
            Err(e) => match (before, self.turn_deadline(scope)) {
                (Some(b), Ok(Some(a))) if a > b => return Ok(()),
                (_, Ok(None)) => {}
                _ => return Err(e),
            },
        }
        self.claim(scope)
    }

    fn release_clean(&mut self, agent: &str, top: &Path) -> Result<CleanRelease, RunError> {
        // In the agent's worktree, which the turn checked: the worktree
        // pin moves there, the common dir's stays, so it can't leave the
        // repository.
        let mut there = self.clone();
        there.root = top.to_path_buf();
        there.trusted_worktree = Some(top.to_path_buf());
        there
            .call_until(
                agent,
                &["release", "--clean"],
                Some(Bound::new("clean lease release", RELEASE_CLEAN_BUDGET)),
            )
            .map(|(_, data)| CleanRelease::of(&data))
    }

    fn release_committed(&mut self, agent: &str, top: &Path) -> Result<CleanRelease, RunError> {
        let mut there = self.clone();
        there.root = top.to_path_buf();
        there.trusted_worktree = Some(top.to_path_buf());
        there
            .call_until(
                agent,
                &["release", "--committed"],
                Some(Bound::new("committed lease release", RELEASE_CLEAN_BUDGET)),
            )
            .map(|(_, data)| CleanRelease::of(&data))
    }

    fn renew_held(&mut self, scope: &str) -> Result<u64, RunError> {
        self.renew_held_checked(scope, RECEIVER_RENEWAL_BUDGET)
            .map_err(|r| r.error)
    }

    fn renew_held_checked(&mut self, scope: &str, budget: Duration) -> Result<u64, Renewal> {
        let lost = || Renewal {
            error: RunError::failure(
                CODE_MAIL_FAILED,
                "receiver turn lease expired or changed holder",
            ),
            timed_out: false,
        };
        let cap = Instant::now() + budget;
        let bound = |until| Bound {
            until,
            budget,
            name: "turn lease check",
        };
        let before = self
            .turn_deadline_until(scope, Some(bound(cap)))?
            .ok_or_else(lost)?;
        let holder = self.holder.clone();
        // Never let renewal or its verification wait past the current lease.
        // This path never calls claim, even if the holder disappeared.
        let until = renewal_deadline(cap, before, mdkg_format::time::now_ms(), Instant::now())
            .ok_or_else(lost)?;
        let renewed = self.call_bounded(
            &holder,
            &["renew", "--local-turn", scope],
            Some(bound(until)),
        );
        let after = self
            .turn_deadline_until(scope, Some(bound(until)))?
            .ok_or_else(lost)?;
        if after <= mdkg_format::time::now_ms() {
            return Err(lost());
        }
        // Answered, but past the budget: as slow as a call stopped unanswered.
        if Instant::now() >= until {
            return Err(Renewal {
                timed_out: true,
                ..lost()
            });
        }
        match renewed {
            Ok((_, data))
                if data["renewed"]
                    .as_array()
                    .is_some_and(|l| l.iter().any(|r| r["scope"] == scope)) =>
            {
                Ok(after)
            }
            // A command can fail after its local heartbeat persisted.
            Err(_) if after > before => Ok(after),
            Err(e) => Err(e),
            _ => Err(lost()),
        }
    }

    fn release(&mut self, scope: &str) -> Result<(), RunError> {
        let holder = self.holder.clone();
        self.call(&holder, &["release", scope]).map(|_| ())
    }

    fn holder(&self) -> String {
        self.holder.clone()
    }

    fn writer(&self) -> Option<String> {
        Some(self.launcher.clone())
    }

    fn release_as(&mut self, scope: &str, holder: &str) -> Result<(), RunError> {
        self.call(holder, &["release", scope]).map(|_| ())
    }

    fn note(&mut self, n: &Note<'_>) -> Result<String, RunError> {
        if n.to.contains(',') {
            return Err(RunError::failure(
                CODE_MAIL_FAILED,
                "the sender's name contains a comma, so a note can't be addressed to it alone",
            ));
        }
        let mut args = vec![
            "msg".to_string(),
            "send".into(),
            "--kind=note".into(),
            format!("--to={}", n.to),
            format!("--text={}", n.text),
        ];
        if let Some(r) = n.reply_to {
            args.push(format!("--reply-to={r}"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let launcher = self.launcher.clone();
        let (_, data) = self.call(&launcher, &args)?;
        data.pointer("/message/messageId")
            .and_then(Value::as_str)
            .map(String::from)
            .ok_or_else(|| {
                RunError::failure(CODE_MAIL_FAILED, "msg send didn't return a messageId")
            })
    }

    fn sender_of(&mut self, agent: &str, id: &str) -> Result<Option<String>, RunError> {
        // The message's conversation, a page at a time, never counted as
        // shown; bodies come with it and are never read. Each page is
        // capped in size, and all of them in time, as a header read is.
        let until = Instant::now() + SENDER_BUDGET;
        let mut after = 0u64;
        for _ in 0..SENDER_PAGES {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let data = self.thread_page(agent, id, after, left)?;
            if let Some(m) = data["messages"]
                .as_array()
                .and_then(|ms| ms.iter().find(|m| m["messageId"] == id))
            {
                return Ok(m["sender"].as_str().map(String::from));
            }
            match data["cursor"].as_u64() {
                Some(next) if data["more"] == true && next > after => after = next,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    fn holds(&mut self, actor: &str, scope: &str, node: Option<&str>) -> Result<bool, RunError> {
        // After `--`: a path the agent named can't parse as a flag.
        let node = node.map(|n| format!("--node={n}"));
        let mut args = vec!["holds"];
        args.extend(node.as_deref());
        args.extend(["--", scope]);
        let (_, data) = self.call(actor, &args)?;
        data.get("holds").and_then(Value::as_bool).ok_or_else(|| {
            RunError::failure(
                CODE_MAIL_FAILED,
                "holds didn't say whether the lease is held",
            )
        })
    }
}

impl LauncherMail for CliMail {
    fn starting_nodes(&mut self, agent: &str, dry_run: bool) -> Result<Vec<HeldNode>, RunError> {
        if !dry_run {
            return self.held_nodes(agent);
        }
        self.receipt_callbacks()?;
        if self.trusted_common.is_none() || self.trusted_worktree.is_none() {
            return Err(no_receipts());
        }
        mdkg_api::mail::launcher::preview_held_nodes(
            &self.store_file(),
            agent,
            mdkg_format::time::now_ms(),
        )
    }

    fn receipt_baseline(&mut self) -> Result<mdkg_api::store::ActivityCursor, RunError> {
        (self.receipt_callbacks()?.baseline)(self)
    }
    fn receipt_activity(
        &mut self,
        cursor: &mdkg_api::store::ActivityCursor,
        agent: &str,
    ) -> Result<mdkg_api::store::ActivitySnapshot, RunError> {
        (self.receipt_callbacks()?.activity)(self, cursor, agent)
    }
    fn receipt_tasks(
        &mut self,
        pin: &mdkg_session::state::Pinned,
        span: &crate::turn::receipt::GitSpan,
        root: &str,
    ) -> Result<crate::turn::receipt::tasks::Evidence, RunError> {
        self.receipt_callbacks()?;
        crate::turn::receipt::tasks::graph::collect(pin, span, root)
    }
    fn fault_send(&mut self, fault: &crate::fault::Fault) -> Result<FaultSent, RunError> {
        (self.receipt_callbacks()?.fault)(self, fault)
    }
}

/// Lease calls have a wall-clock bound independent of a configured authority.
/// Anonymous files avoid pipe backpressure or descendants holding a pipe open.
fn bounded_output(cmd: &mut Command, until: Instant) -> std::io::Result<std::process::Output> {
    command_output(cmd, until, 1 << 20, None)
}

/// Keep a single long-lived CLI wait. Stop/drain checks are local reads;
/// cancellation kills and reaps its process group without another child.
fn idle_output(cmd: &mut Command, timeout: u64, max: u64) -> std::io::Result<std::process::Output> {
    idle_output_waking(cmd, timeout, max, &|| false)
}

fn idle_output_waking(
    cmd: &mut Command,
    timeout: u64,
    max: u64,
    wake: &dyn Fn() -> bool,
) -> std::io::Result<std::process::Output> {
    command_output(
        cmd,
        Instant::now() + Duration::from_secs(timeout) + WAIT_SLACK,
        max,
        Some(&|| crate::supervise::stop_requested() || wake()),
    )
}

fn command_output(
    cmd: &mut Command,
    until: Instant,
    max: u64,
    interrupt: Option<&dyn Fn() -> bool>,
) -> std::io::Result<std::process::Output> {
    use std::{
        fs,
        io::{Read, Seek},
        os::unix::{fs::OpenOptionsExt, process::CommandExt},
        process::Stdio,
    };
    let file = || -> std::io::Result<fs::File> {
        let path = std::env::temp_dir().join(format!("mdkg-lease-call-{}", uuid::Uuid::now_v7()));
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        fs::remove_file(path)?;
        Ok(f)
    };
    if Instant::now() >= until {
        return Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "not started: no time left",
        ));
    }
    let mut stdout = file()?;
    let mut stderr = file()?;
    if interrupt.is_some_and(|wake| wake()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "CLI wait invalidated",
        ));
    }
    mdkg_git::children::note_spawn();
    let child = cmd
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .process_group(0)
        .spawn();
    mdkg_git::children::count_program(cmd.get_program(), child.is_ok());
    let mut child = child?;
    let status = loop {
        let poll = child.try_wait();
        if let Ok(Some(status)) = poll {
            break Ok(status);
        }
        let cancelled = interrupt.is_some_and(|wake| wake());
        if cancelled
            || poll.is_err()
            || Instant::now() >= until
            || stdout.metadata().map_or(true, |m| m.len() > max)
            || stderr.metadata().map_or(true, |m| m.len() > max)
        {
            if let Some(pid) = rustix::process::Pid::from_raw(child.id() as i32) {
                let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            break Err(if cancelled {
                std::io::Error::new(std::io::ErrorKind::Interrupted, "CLI call cancelled")
            } else if Instant::now() >= until || poll.is_err() {
                std::io::Error::new(std::io::ErrorKind::TimedOut, "stopped unanswered")
            } else {
                // Stopped like a timeout: nothing it said is known.
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "stopped for exceeding its output limit",
                )
            });
        }
        std::thread::sleep(Duration::from_millis(if interrupt.is_some() {
            100
        } else {
            5
        }));
    }?;
    let read = |file: &mut fs::File| -> std::io::Result<Vec<u8>> {
        file.rewind()?;
        let mut bytes = Vec::new();
        file.take(max + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max {
            return Err(std::io::Error::other("turn lease output exceeds limit"));
        }
        Ok(bytes)
    };
    Ok(std::process::Output {
        status,
        stdout: read(&mut stdout)?,
        stderr: read(&mut stderr)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each row of the design's version and fault tables, as a wait routes
    /// it.
    #[test]
    fn each_look_routes_as_the_tables_say() {
        use mdkg_api::store::StoreError;
        let inbox = CoordInbox {
            messages: Vec::new(),
            event_cursor: String::new(),
            cursor: 1,
            more: false,
        };
        assert!(matches!(
            route("lane", Some(Ok(Seen::Mail(inbox)))),
            Route::Mail(_)
        ));
        // Absent is no mail (`Nothing`), as is an unchanged store.
        assert!(matches!(
            route("lane", Some(Ok(Seen::Nothing))),
            Route::Nothing
        ));
        assert!(matches!(
            route("lane", Some(Ok(Seen::Unchanged))),
            Route::Nothing
        ));
        assert!(matches!(route("lane", Some(Ok(Seen::Reset))), Route::Reset));
        // MDKG_RUN_MDKG: no in-process look, every look a CLI child.
        assert!(matches!(route("lane", None), Route::Cli));
        let upgrade = LookError::Upgrade {
            from: "1".into(),
            to: "2".into(),
        };
        assert!(matches!(route("lane", Some(Err(upgrade))), Route::Cli));
        let hot = LookError::Recovery(StoreError::Io(std::io::Error::other("hot journal")));
        assert!(matches!(route("lane", Some(Err(hot))), Route::Cli));
        // A newer build's store, at the open or inside the peek's
        // transaction (`Schema`, mapped to `Newer` by the look).
        let newer: LookError = StoreError::Schema("newer".into()).into();
        match route("lane", Some(Err(newer))) {
            Route::Newer(seen) => assert!(seen.contains("newer"), "{seen}"),
            other => panic!("{other:?}"),
        }
        let busy = LookError::Store(StoreError::Io(std::io::Error::other("database is locked")));
        match route("lane", Some(Err(busy))) {
            Route::Failed(e) => {
                assert_eq!(e.code, CODE_MAIL_FAILED);
                assert!(e.message.contains("(coord.store_failed)"), "{}", e.message);
            }
            other => panic!("{other:?}"),
        }
        let bad = LookError::Store(StoreError::BadMeta("damaged".into()));
        assert!(matches!(route("lane", Some(Err(bad))), Route::Failed(_)));
    }

    /// A look's store fault names the CLI's code for it; a mail fault says
    /// it is one. Both are `run.mail_failed`, no new public code.
    #[test]
    fn a_look_fault_names_the_stores_code() {
        let store = LookError::Store(mdkg_api::store::StoreError::Io(std::io::Error::other(
            "database is locked",
        )));
        let e = look_failed("lane", &store);
        assert_eq!(e.code, CODE_MAIL_FAILED);
        assert!(
            e.message.contains("(coord.store_failed)") && e.message.contains("database is locked"),
            "{}",
            e.message
        );
        let mail = LookError::Mail(mdkg_api::mail::MailError::UnknownRoom("x".into()));
        let e = look_failed("lane", &mail);
        assert_eq!(e.code, CODE_MAIL_FAILED);
        assert!(e.message.contains("(a mail read error)"), "{}", e.message);
    }

    /// An idle supervisor wait of `kind` for `idle`, then a stop or a drain
    /// that must end it within a second. With CLI looks (`in_process`
    /// false), it reads once at the start; in this process, it starts no
    /// process at all.
    fn idle_cli_case(kind: &str, drain: bool, idle: Duration, in_process: bool) {
        use crate::supervise::{Control, registry::Registered, stop, with_agent, with_control};
        use std::os::unix::fs::PermissionsExt;
        // A short root, so the store's doorbell socket fits `sun_path` and
        // the wait is armed, as with a repository's own store.
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = PathBuf::from("/tmp").join(format!("mi-{}", &id[20..]));
        std::fs::create_dir_all(dir.join(".git/mdkg/run")).unwrap();
        let run_dir = dir.join(".git/mdkg/run");
        let script = dir.join("wait");
        // exec keeps a single child PID throughout the wait. No polling
        // subprocesses, no credentials and no user harness configuration.
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'wait\\n' >> '{}'\nwhile [ \"$#\" -gt 0 ]; do if [ \"$1\" = --timeout ]; then shift; timeout=$1; break; fi; shift; done\nif [ \"$timeout\" = 0 ]; then echo '{{\"schema\":\"mdkg.msg.wait.v1\",\"ok\":false,\"diagnostics\":[{{\"code\":\"msg.wait_timeout\",\"severity\":\"error\",\"message\":\"no mail\"}}]}}'; exit 6; fi\nexec /bin/sleep \"$timeout\"\n",
                dir.join("calls").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let control = Control::default();
        let registered = std::sync::Arc::new(
            Registered::register(&run_dir, &["idle".into()], None, None)
                .unwrap()
                .unwrap(),
        );
        control.set_supervisor(registered.clone());
        let mut mail = CliMail::new(script, dir.clone(), "launcher".into());
        mail.in_process_looks = in_process;
        let started = Instant::now();
        std::thread::scope(|scope| {
            // Unblock the worker even if readiness or a count assertion fails.
            struct StopOnDrop(Control);
            impl Drop for StopOnDrop {
                fn drop(&mut self) {
                    self.0.request_stop();
                }
            }
            let _stop = StopOnDrop(control.clone());
            let worker = scope.spawn(|| {
                with_control(Some(&control), || {
                    with_agent("idle", || {
                        while !crate::supervise::stop_requested() {
                            let timeout = crate::supervise::wait_secs(600);
                            match kind {
                                "digest" => assert!(
                                    mail.wait_digest("idle", None, timeout).unwrap().is_none()
                                ),
                                "headers" => assert!(
                                    mail.wait_headers("idle", None, timeout).unwrap().is_none()
                                ),
                                _ => assert!(mail.wait("idle", None, timeout).unwrap().is_none()),
                            }
                        }
                    })
                })
            });
            while !in_process && !dir.join("calls").exists() {
                assert!(
                    started.elapsed() < Duration::from_secs(15),
                    "child not ready"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            std::thread::sleep(idle);
            if in_process {
                assert!(!dir.join("calls").exists(), "no CLI look in process");
            } else {
                assert_eq!(
                    std::fs::read_to_string(dir.join("calls")).unwrap(),
                    "wait\n"
                );
            }
            // The CLI call that wrote `calls` has returned; under load its
            // process can take a moment to be gone. None may stay.
            let quiet = Instant::now();
            loop {
                let children = std::process::Command::new("pgrep")
                    .args(["-P", &std::process::id().to_string()])
                    .output()
                    .unwrap();
                if children.stdout.is_empty() {
                    break;
                }
                assert!(
                    quiet.elapsed() < Duration::from_secs(3),
                    "no child while idle: {}",
                    String::from_utf8_lossy(&children.stdout)
                );
                std::thread::sleep(Duration::from_millis(20));
            }
            let stopped = Instant::now();
            if drain {
                stop::write(
                    &run_dir,
                    "idle",
                    &stop::Request::drain("fixture", "now".into(), &registered.id()),
                )
                .unwrap();
            } else {
                control.request_stop();
            }
            worker.join().unwrap();
            assert!(
                stopped.elapsed() < Duration::from_secs(1),
                "idle cancellation took {:?}",
                stopped.elapsed()
            );
        });
        drop(registered);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A supervisor older than the store: it reports it once, in its
    /// supervisor record too, and its CLI looks follow the safety poll
    /// across waits instead of every ring. Ten rings a second for 6 s, over
    /// three waits, make one CLI look; a short cadence looks again.
    #[test]
    fn a_newer_store_is_reported_once_and_looked_at_on_the_safety_poll() {
        use crate::supervise::{Control, registry, with_agent, with_control};
        use mdkg_api::Upgrade;
        use mdkg_api::store::Store;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = PathBuf::from("/tmp").join(format!("mn-{}", &id[20..]));
        std::fs::create_dir_all(dir.join("mdkg/run")).unwrap();
        let path = dir.join("mdkg").join("coord.sqlite");
        drop(Store::open_with(&path, 7_200_000, Upgrade::Allow).unwrap());
        // What a newer build leaves: a schema this one doesn't read.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute("UPDATE meta SET value = '999' WHERE key = 'schema'", [])
            .unwrap();
        let script = dir.join("fake-mdkg");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'look\\n' >> '{}'\necho '{{\"schema\":\"mdkg.msg.wait.v1\",\"ok\":false,\"diagnostics\":[{{\"code\":\"msg.wait_timeout\",\"severity\":\"error\",\"message\":\"no mail\"}}]}}'\nexit 6\n",
                dir.join("calls").display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let looks = || {
            std::fs::read_to_string(dir.join("calls"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        let run_dir = dir.join("mdkg/run");
        let control = Control::default();
        let registered = std::sync::Arc::new(
            registry::Registered::register(&run_dir, &["newer-lane".into()], None, None)
                .unwrap()
                .unwrap(),
        );
        control.set_supervisor(registered.clone());
        let mut mail = CliMail::new(script.clone(), dir.clone(), "launcher".into());
        mail.trusted_common = Some(dir.clone());
        mail.in_process_looks = true;
        let ringing = AtomicBool::new(true);
        // Stops the ringer even when an assert below fails: the scope
        // joins it before the failure is reported.
        struct Silence<'a>(&'a AtomicBool);
        impl Drop for Silence<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Relaxed);
            }
        }
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while ringing.load(Ordering::Relaxed) {
                    wake::ring(&path);
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
            let _silence = Silence(&ringing);
            with_control(Some(&control), || {
                with_agent("newer-lane", || {
                    for _ in 0..3 {
                        assert!(mail.wait_digest("newer-lane", None, 2).unwrap().is_none());
                    }
                    assert_eq!(looks(), 1, "one CLI look in 6 s of rings");
                    // Reported once, in the record agents status lists.
                    let (found, _) = registry::list(&run_dir).unwrap();
                    let lines = registry::store_newer(&found);
                    assert_eq!(lines.len(), 1, "{lines:?}");
                    assert!(
                        lines[0].contains("unsupported schema 999")
                            && lines[0].contains(&mdkg_api::store::build_label())
                            && lines[0].contains(env!("CARGO_PKG_VERSION")),
                        "{}",
                        lines[0]
                    );
                    // At a short cadence, it looks again within one wait.
                    mail.wake_safety_poll = Some(Duration::from_millis(500));
                    assert!(mail.wait_digest("newer-lane", None, 2).unwrap().is_none());
                    let again = looks();
                    assert!((3..=6).contains(&again), "{again} looks");
                });
            });
        });
        drop(registered);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A supervisor whose store moved since it started stops at its first
    /// newer-store look and reports nothing (it says why it stopped); one
    /// that keeps running reports once, at its first look that goes ahead.
    #[test]
    fn a_newer_store_look_that_stops_reports_nothing() {
        use crate::supervise::{Control, registry, with_control};
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = PathBuf::from("/tmp").join(format!("mr-{}", &id[20..]));
        let run_dir = dir.join("mdkg/run");
        std::fs::create_dir_all(&run_dir).unwrap();
        let control = Control::default();
        control.set_supervisor(std::sync::Arc::new(
            registry::Registered::register(&run_dir, &["moved-lane".into()], None, None)
                .unwrap()
                .unwrap(),
        ));
        let seen = "coordinator store has unsupported schema 999";
        let deadline = Instant::now() + Duration::from_secs(5);
        let reported = || registry::store_newer(&registry::list(&run_dir).unwrap().0);
        with_control(Some(&control), || {
            let look = newer_look_with(
                "moved-lane",
                seen,
                deadline,
                &|| false,
                NEWER_GAP_DEFAULT,
                &|| true,
            );
            assert_eq!(look, NewerLook::Stop);
            assert!(reported().is_empty(), "{:?}", reported());
            let look = newer_look_with(
                "moved-lane",
                seen,
                deadline,
                &|| false,
                Duration::ZERO,
                &|| false,
            );
            assert_eq!(look, NewerLook::Now);
            let lines = reported();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].contains("unsupported schema 999"), "{}", lines[0]);
        });
        std::fs::remove_dir_all(dir).ok();
    }

    /// An idle wait with CLI looks (`MDKG_RUN_MDKG`) reads once (a
    /// `--timeout 0` wait) and holds no child until its safety read, 30 s
    /// after it began.
    #[test]
    fn idle_cli_wait_reads_once_and_holds_no_child_until_its_safety_read() {
        idle_cli_case("mail", false, Duration::from_secs(25), false);
    }

    /// An idle wait that looks in this process starts no process at all.
    #[test]
    fn idle_in_process_wait_starts_no_process() {
        for kind in ["mail", "digest", "headers"] {
            idle_cli_case(kind, false, Duration::from_millis(1500), true);
        }
    }

    #[test]
    fn stop_and_drain_interrupt_all_cli_waits_within_one_second() {
        for in_process in [false, true] {
            for kind in ["mail", "digest", "headers"] {
                for drain in [false, true] {
                    idle_cli_case(kind, drain, Duration::from_millis(100), in_process);
                }
            }
        }
    }

    /// A launcher's mdkg call never inherits a `$TRACEPARENT`: with no
    /// trace of the launcher's own (none is set in this test process), the
    /// call gets neither the variable nor the flag.
    #[test]
    fn a_launcher_call_drops_an_inherited_traceparent() {
        let mut command = Command::new("mdkg");
        command.env(
            "TRACEPARENT",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        );
        pass_trace(&mut command);
        let envs: Vec<_> = command.get_envs().collect();
        assert_eq!(envs, [(std::ffi::OsStr::new("TRACEPARENT"), None)]);
        assert_eq!(mdkg_api::host::record_traceparent(), None);
        assert_eq!(command.get_args().count(), 0);
    }

    /// With no safety poll, a write a sandboxed agent made without ringing
    /// is seen when its turn ends, since the supervisor's transport rings
    /// every waiter of the store then.
    #[test]
    fn a_turns_end_rings_every_waiter_of_the_store() {
        use mdkg_api::wake::{Waiter, Woke};
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = PathBuf::from("/tmp").join(format!("te-{}", &id[20..]));
        std::fs::create_dir_all(dir.join("mdkg")).unwrap();
        let path = dir.join("mdkg").join("coord.sqlite");
        drop(
            mdkg_api::store::Store::open_with(&path, 7_200_000, mdkg_api::Upgrade::Allow).unwrap(),
        );
        let mut mail = CliMail::new(dir.join("no-mdkg"), dir.clone(), "launcher".into());
        mail.trusted_common = Some(dir.clone());
        // Another agent's mail waiter, and a watcher.
        let mut other = Waiter::arm_for(&path, Some("orchestrator"));
        let mut watcher = Waiter::arm(&path);
        assert!(!other.polls() && !watcher.polls());
        let quiet = || Instant::now() + Duration::from_millis(200);
        assert_eq!(other.wait(quiet(), None), Woke::Deadline);
        mail.turn_ended();
        let soon = || Instant::now() + Duration::from_secs(5);
        assert_eq!(other.wait(soon(), None), Woke::Rung);
        assert_eq!(watcher.wait(soon(), None), Woke::Rung);
        drop((other, watcher));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Against a real store: an idle wait starts no process while other
    /// mailboxes' mail commits ten times a second, and a send to the agent
    /// ends its wait within p50 30 ms and p99 250 ms (the 100 ms target is
    /// reported, not asserted, so a loaded host doesn't flake it).
    #[test]
    fn an_in_process_wait_starts_nothing_on_a_busy_store_and_wakes_on_a_send() {
        use mdkg_api::Upgrade;
        use mdkg_api::mail::{Outgoing, Retention, To};
        use mdkg_api::store::Store;
        let id = uuid::Uuid::now_v7().simple().to_string();
        let dir = PathBuf::from("/tmp").join(format!("ml-{}", &id[20..]));
        std::fs::create_dir_all(dir.join("mdkg")).unwrap();
        let path = dir.join("mdkg").join("coord.sqlite");
        let note = |n: usize, to: &str| Outgoing {
            message_id: format!("m{n}"),
            context_id: None,
            kind: "note".into(),
            sender: "sender".into(),
            via: None,
            sender_mailboxes: vec!["sender".into()],
            to: To::Mailboxes(vec![to.into()]),
            reference_ids: Vec::new(),
            parts: serde_json::json!([{"kind": "text", "text": "hi"}]),
            retention: Retention::PurgeOnAck,
            human_hold_days: 7,
            now_ms: mdkg_format::time::now_ms(),
        };
        let mut store = Store::open_with(&path, 7_200_000, Upgrade::Allow).unwrap();
        // No mdkg there: a CLI look would fail the wait.
        let mut mail = CliMail::new(dir.join("no-mdkg"), dir.clone(), "launcher".into());
        mail.trusted_common = Some(dir.clone());
        mail.in_process_looks = true;
        let (woke, wakes) = std::sync::mpsc::channel();
        let (go, after) = std::sync::mpsc::channel::<Option<u64>>();
        std::thread::scope(|scope| {
            let waiter = scope.spawn(move || {
                // Busy: 3 s of other mailboxes' mail, none for the agent.
                assert_eq!(mail.wait("lane", None, 3).unwrap(), None);
                woke.send((Instant::now(), None)).unwrap();
                while let Ok(cursor) = after.recv() {
                    let found = mail.wait("lane", cursor, 10).unwrap();
                    woke.send((Instant::now(), found.and_then(|i| i.cursor)))
                        .unwrap();
                }
            });
            let busy = Instant::now();
            let mut n = 0;
            while busy.elapsed() < Duration::from_millis(2_900) {
                n += 1;
                store.send(&note(n, "other")).unwrap();
                std::thread::sleep(Duration::from_millis(100));
            }
            // The busy wait ended at its deadline, having started nothing.
            wakes.recv_timeout(Duration::from_secs(10)).unwrap();
            let mut cursor = None;
            let mut took = Vec::new();
            for _ in 0..100 {
                go.send(cursor).unwrap();
                // Let the wait arm and block.
                std::thread::sleep(Duration::from_millis(30));
                n += 1;
                // From before the send: its commit and ring count too.
                let sent = Instant::now();
                store.send(&note(n, "lane")).unwrap();
                let (at, seen) = wakes.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(seen.is_some(), "the wake names the mail");
                cursor = seen;
                took.push(at.saturating_duration_since(sent));
            }
            drop(go);
            waiter.join().unwrap();
            took.sort();
            let (p50, p99) = (took[49], took[98]);
            eprintln!("wake latency over 100 sends: p50 {p50:?}, p99 {p99:?}");
            assert!(p50 <= Duration::from_millis(30), "p50 {p50:?}");
            assert!(p99 <= Duration::from_millis(250), "p99 {p99:?}");
        });
        drop(store);
        std::fs::remove_dir_all(dir).ok();
    }

    /// A stand-in mdkg: `holds` answers the next of `deadlines` (a
    /// number, or `none`), `renew` fails as a lease authority's outage
    /// does, `claim` succeeds; each call is logged.
    fn fake_mdkg(name: &str, deadlines: &[&str]) -> (PathBuf, CliMail) {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mdkg-mail-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("deadlines"), deadlines.join("\n") + "\n").expect("w");
        let script = dir.join("mdkg");
        std::fs::write(
            &script,
            r#"#!/bin/sh
d=$(dirname "$0")
for a; do case $a in holds|renew|claim) cmd=$a; break;; esac; done
echo "$cmd" >> "$d/calls"
case $cmd in
holds)
  if [ -f "$d/holds_delay" ]; then /bin/sleep "$(cat "$d/holds_delay")"; fi
  n=$(cat "$d/n" 2>/dev/null || echo 0); echo $((n + 1)) > "$d/n"
  dl=$(sed -n "$((n + 1))p" "$d/deadlines")
  if [ "$dl" = none ]; then echo '{"ok":true,"data":{"holds":false,"lease":null}}'
  elif [ "$dl" = fail ]; then
    echo '{"ok":false,"diagnostics":[{"severity":"error","code":"coord.main_missing","message":"no main"}]}'
    exit 1
  else echo "{\"ok\":true,\"data\":{\"holds\":true,\"lease\":{\"deadline_ms\":$dl}}}"; fi;;
renew)
  if [ -f "$d/renew_delay" ]; then /bin/sleep "$(cat "$d/renew_delay")"; fi
  if [ -f "$d/renew_block" ]; then
    /bin/sleep 10
    printf completed > "$d/renew_completed"
  fi
  if [ -f "$d/renew_ok" ]; then
    echo '{"ok":true,"data":{"renewed":[{"scope":"run:x"}]}}'; exit 0
  fi
  echo '{"ok":false,"diagnostics":[{"severity":"error","code":"coord.authority_failed","message":"down"}]}'
  exit "$(cat "$d/renew_exit" 2>/dev/null || echo 4)";;
claim) echo '{"ok":true,"data":{}}';;
esac
"#,
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        // Let macOS assess the freshly written executable before tests of
        // the receiver's shared command deadline. No fixture deadline is
        // consumed by this no-op, and production's deadline stays unchanged.
        Command::new(&script)
            .arg("warmup")
            .output()
            .expect("warm fixture");
        std::fs::remove_file(dir.join("calls")).expect("clear warmup call");
        let mail = CliMail::new(script, dir.clone(), "launcher".into());
        (dir, mail)
    }

    /// A lease authority's outage fails `renew`
    /// after the turn was renewed here; that counts, and a turn that
    /// didn't move, or lapsed, is handled as such.
    #[test]
    fn a_turn_renewed_here_counts_though_the_authority_failed() {
        let calls = |dir: &Path| std::fs::read_to_string(dir.join("calls")).unwrap_or_default();
        let (dir, mut mail) = fake_mdkg("moved", &["100", "200"]);
        mail.renew("run:x").expect("renewed here");
        assert_eq!(calls(&dir), "holds\nrenew\nholds\n");
        let _ = std::fs::remove_dir_all(dir);
        let (dir, mut mail) = fake_mdkg("stuck", &["100", "100"]);
        let e = mail.renew("run:x").expect_err("not renewed");
        assert_eq!(e.code, "coord.authority_failed");
        assert_eq!(calls(&dir), "holds\nrenew\nholds\n");
        let _ = std::fs::remove_dir_all(dir);
        let (dir, mut mail) = fake_mdkg("lapsed", &["none", "none"]);
        mail.renew("run:x").expect("taken again");
        assert_eq!(calls(&dir), "holds\nrenew\nholds\nclaim\n");
        let _ = std::fs::remove_dir_all(dir);
        // An authority's failure with a Conflict exit is read the same way
        // (verification of ec063a4).
        let (dir, mut mail) = fake_mdkg("conflict", &["100", "200"]);
        std::fs::write(dir.join("renew_exit"), "5").expect("w");
        mail.renew("run:x").expect("renewed here");
        let _ = std::fs::remove_dir_all(dir);
        // `holds` failing (main's ref gone) doesn't stop a renewal that
        // works.
        let (dir, mut mail) = fake_mdkg("nomain", &["fail"]);
        std::fs::write(dir.join("renew_ok"), "").expect("w");
        mail.renew("run:x").expect("renewed");
        assert_eq!(calls(&dir), "holds\nrenew\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn receiver_renewal_never_reclaims_expired_or_replaced_lease() {
        for deadlines in [
            vec!["none"],
            vec!["1"],
            vec!["9999999999999", "none"],
            vec!["9999999999999", "1"],
        ] {
            let (dir, mut mail) = fake_mdkg("receiver-lost", &deadlines);
            std::fs::write(dir.join("renew_ok"), "").unwrap();
            assert!(mail.renew_held("run:x").is_err());
            let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
            assert!(!calls.contains("claim"), "{calls}");
            std::fs::remove_dir_all(dir).unwrap();
        }
        let (dir, mut mail) = fake_mdkg("receiver-owned", &["9999999999999", "9999999999999"]);
        std::fs::write(dir.join("renew_ok"), "").unwrap();
        mail.renew_held("run:x").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("calls")).unwrap(),
            "holds\nrenew\nholds\n"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn receiver_renewal_deadline_shares_five_seconds_and_retains_half_the_lease() {
        let start = Instant::now();
        let cap = start + RECEIVER_RENEWAL_BUDGET;
        assert_eq!(RECEIVER_RENEWAL_BUDGET, Duration::from_secs(5));
        assert_eq!(renewal_deadline(cap, 21_000, 1_000, start), Some(cap));
        assert_eq!(
            renewal_deadline(cap, 5_000, 1_000, start),
            Some(start + Duration::from_secs(2))
        );
        // Three seconds used by initial lookup are not granted again.
        assert_eq!(
            renewal_deadline(cap, 21_000, 4_000, start + Duration::from_secs(3)),
            Some(cap)
        );
        // Nor does a stopped supervisor get a fresh relative countdown.
        assert_eq!(
            renewal_deadline(cap, 21_000, 7_000, start + Duration::from_secs(6)),
            Some(cap)
        );
        assert_eq!(renewal_deadline(cap, 1_000, 1_000, start), None);
        assert_eq!(renewal_deadline(cap, 999, 1_000, start), None);
    }

    #[test]
    fn receiver_renewal_tolerates_a_local_call_slower_than_one_second() {
        let (dir, mut mail) = fake_mdkg("receiver-slow", &["9999999999999", "9999999999999"]);
        std::fs::write(dir.join("renew_delay"), "1.2").unwrap();
        std::fs::write(dir.join("renew_ok"), "").unwrap();
        let result = mail.renew_held("run:x");
        std::fs::remove_dir_all(dir).unwrap();
        result.expect("a slow local check still fits the bounded renewal budget");
    }

    #[test]
    fn receiver_renewal_is_bounded_when_local_command_blocks() {
        let (dir, mut mail) = fake_mdkg("receiver-blocked", &["9999999999999", "9999999999999"]);
        std::fs::write(dir.join("renew_block"), "").unwrap();
        std::fs::write(dir.join("renew_ok"), "").unwrap();
        assert!(mail.renew_held("run:x").is_err());
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert!(
            calls.contains("renew"),
            "the blocking call was reached: {calls}"
        );
        assert!(!calls.contains("claim"));
        assert!(
            !dir.join("renew_completed").exists(),
            "the bounded check must stop the blocked command, not merely reject its late reply"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A start retries only a lease call that ran out of time
    /// unanswered, so the timeout is told apart from every other failure.
    #[test]
    fn a_renewal_stopped_unanswered_says_it_timed_out() {
        let (dir, mut mail) = fake_mdkg("timed-out", &["9999999999999", "9999999999999"]);
        std::fs::write(dir.join("renew_block"), "").unwrap();
        std::fs::write(dir.join("renew_ok"), "").unwrap();
        let e = mail
            .renew_held_checked("run:x", RECEIVER_RENEWAL_BUDGET)
            .expect_err("blocked");
        assert!(e.timed_out, "{e:?}");
        // The error itself is unchanged: `renew_held` reports the same.
        assert_eq!(e.error.code, CODE_MAIL_FAILED);
        assert!(e.error.message.contains("timed out"), "{e:?}");
        // It names the call and the bound it ran out of.
        assert!(
            e.error
                .message
                .contains("under the turn lease check's 5 s bound"),
            "{e:?}"
        );
        assert!(e.error.message.contains("`mdkg "), "{e:?}");
        std::fs::remove_dir_all(dir).unwrap();
        // An answer that the lease is gone isn't a timeout.
        let (dir, mut mail) = fake_mdkg("answered-lost", &["none"]);
        let e = mail
            .renew_held_checked("run:x", RECEIVER_RENEWAL_BUDGET)
            .expect_err("lost");
        assert!(!e.timed_out, "{e:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Production's checks once failed on a slow `holds`, before the
    /// renewal. Past its budget it's a timeout like a blocked renewal; a
    /// start's larger budget waits it out.
    #[test]
    fn a_slow_holds_times_out_past_its_budget_and_a_start_budget_waits_it_out() {
        let (dir, mut mail) = fake_mdkg("slow-holds", &["9999999999999", "9999999999999"]);
        std::fs::write(dir.join("renew_ok"), "").unwrap();
        std::fs::write(dir.join("holds_delay"), "2").unwrap();
        let e = mail
            .renew_held_checked("run:x", Duration::from_millis(500))
            .expect_err("holds outlasts the budget");
        assert!(e.timed_out, "{e:?}");
        let calls = std::fs::read_to_string(dir.join("calls")).unwrap();
        assert_eq!(calls, "holds\n", "stopped at the first holds");
        std::fs::write(dir.join("n"), "0").unwrap();
        mail.renew_held_checked("run:x", RECEIVER_START_BUDGET)
            .expect("the start's budget waits out two slow holds");
        assert_eq!(RECEIVER_START_BUDGET, Duration::from_secs(60));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A call stopped at its bound says which call and which bound,
    /// and never repeats a value that could carry mail.
    #[test]
    fn a_stopped_call_names_the_call_and_its_bound() {
        let program = Path::new("/opt/bin/mdkg-beta");
        let stopped = std::io::Error::new(std::io::ErrorKind::TimedOut, "stopped unanswered");
        let read = Bound::new("one-shot mail read", WAIT_SLACK);
        assert_eq!(
            read.stopped(
                program,
                &[
                    "msg",
                    "wait",
                    "--no-mark",
                    "--timeout",
                    "0",
                    "--kind=question",
                    "--after",
                    "12",
                ],
                &stopped,
            ),
            "`mdkg-beta msg wait --timeout 0` timed out (stopped unanswered) under the \
             one-shot mail read's 10 s bound"
        );
        let clean = Bound::new("clean lease release", RELEASE_CLEAN_BUDGET);
        assert_eq!(
            clean.stopped(program, &["release", "--clean"], &stopped),
            "`mdkg-beta release --clean` timed out (stopped unanswered) under the clean lease \
             release's 30 s bound"
        );
        let check = Bound::new("turn lease check", Duration::from_millis(500));
        assert_eq!(
            check.stopped(program, &["holds", "--", "run:x"], &stopped),
            "`mdkg-beta holds` timed out (stopped unanswered) under the turn lease check's \
             0.5 s bound"
        );
        assert!(
            !check
                .stopped(program, &["msg", "send", "--text=secret body"], &stopped)
                .contains("secret")
        );
    }

    /// The restart-storm reproduction at the mail client: while the store is busy
    /// the one-shot read between in-process waits hangs, and is stopped at
    /// its 10 s bound, named; once it's free the next wait answers, with
    /// nothing left over from the stopped one.
    #[test]
    fn a_wait_whose_read_hangs_names_its_bound_and_the_next_wait_answers() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mdkg-mail-busy-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let script = dir.join("mdkg");
        std::fs::write(
            &script,
            r#"#!/bin/sh
d=$(dirname "$0")
if [ -f "$d/busy" ]; then exec /bin/sleep 30; fi
echo '{"ok":false,"diagnostics":[{"severity":"error","code":"msg.wait_timeout","message":"no mail"}]}'
exit 6
"#,
        )
        .expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        Command::new(&script).output().expect("warm fixture");
        std::fs::write(dir.join("busy"), "").expect("busy");
        let mut mail = CliMail::new(script, dir.clone(), "launcher".into());
        mail.trusted_common = Some(dir.clone());
        // The CLI read path: an overridden transport, or a store this
        // build can't read in process.
        mail.in_process_looks = false;
        let started = Instant::now();
        let e = mail.wait("alice", None, 1).expect_err("the read hangs");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "stopped at its bound"
        );
        assert_eq!(e.code, CODE_MAIL_FAILED);
        assert!(
            e.message
                .contains("`mdkg msg wait --timeout 0` timed out (stopped unanswered)")
                && e.message.contains("one-shot mail read's 10 s bound"),
            "{e:?}"
        );
        std::fs::remove_file(dir.join("busy")).expect("free");
        assert_eq!(mail.wait("alice", None, 1).expect("answers"), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A receiver's header read that hangs is stopped at its bound and
    /// says which call and which bound, like the supervisor's own reads.
    #[test]
    fn a_receiver_header_read_that_hangs_names_its_call_and_bound() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("mdkg-mail-hdr-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let script = dir.join("mdkg");
        std::fs::write(&script, "#!/bin/sh\nexec /bin/sleep 30\n").expect("script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let mut mail = CliMail::new(script, dir.clone(), "launcher".into());
        mail.trusted_common = Some(dir.clone());
        // The CLI read path: an overridden transport, or a store this
        // build can't read in process.
        mail.in_process_looks = false;
        let started = Instant::now();
        let e = mail
            .wait_headers_waking("alice", None, 1, &|| false)
            .expect_err("the read hangs");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "stopped at its bound"
        );
        assert_eq!(e.code, CODE_MAIL_FAILED);
        assert!(
            e.message.contains(
                "receiver header read (`msg wait`) timed out (stopped unanswered) under its 10 s bound"
            ),
            "{e:?}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_inbox_parses_the_draft_contract_and_ignores_extra_fields() {
        let data = serde_json::json!({
            "mailboxes": ["go-lane-b"],
            "messages": [{
                "messageId": "m1", "seq": 412, "contextId": "room:review",
                "kind": "findings", "sender": "codex:pr19", "via": "orchestrator",
                "room": "review", "to": ["go-lane-b"], "referenceIds": [],
                "parts": [{"kind": "text", "text": "hi"}],
                "body": "present", "digest": "sha256:x", "size": 2,
                "retention": "purge_on_ack", "sentAt": "2026-10-22T14:03:11Z",
                "sentAtMs": 1, "deliveries": []
            }],
            "cursor": 412, "more": false
        });
        let inbox = CliMail::inbox_from(data).expect("parses");
        assert_eq!(inbox.cursor, Some(412));
        assert_eq!(inbox.messages[0].sender, "codex:pr19");
        assert_eq!(inbox.messages[0].parts.len(), 1);
    }

    #[test]
    fn a_purged_message_has_no_parts() {
        let data = serde_json::json!({"messages": [{
            "messageId": "m1", "seq": 1, "kind": "note", "sender": "a", "body": "purged"
        }]});
        let inbox = CliMail::inbox_from(data).expect("parses");
        assert!(inbox.messages[0].parts.is_empty());
    }
}
