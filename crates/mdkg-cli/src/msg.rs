//! `msg` and `channel`: channels and messaging, shaped like an A2A v1.0 subset,
//! with mailbox, membership and untrusted-body rules:
//!
//! - The actor reads its own mailbox plus every role it holds: a role
//!   mailbox `role:<name>` is held as a lease on that scope (`claim
//!   role:<name>`).
//! - `human:*` is never an actor, except that a human acks their own
//!   deliveries (`msg ack --as human:<name>`), reads their own mailbox
//!   (`msg inbox|wait`), reads threads and leaves a channel; never with
//!   `$MDKG_ACTOR` naming anyone but that human. `--as` isn't
//!   authenticated, so a human's ack records the worktree's folder name
//!   (the git top level of `--root`) as `ackedVia` and is never an
//!   approval. Anyone may read a human's mailbox. A `purge_on_ack` body
//!   waits for a human up to `coordination.messages.human_hold_days`
//!   (default 7) after sending.
//! - `mdkg:*` is reserved for launcher-generated records; ordinary CLI and
//!   MCP actors cannot use it, including as an imported sender.
//!   The sender identifies a launcher receipt, never its destination: ordinary
//!   mail addressed to `mdkg:*` keeps its original sender and is not a receipt.
//! - Nobody gets their own post: a send skips the sender, the writer and
//!   every role the sender holds.
//! - Channels are open to join; only members add or remove others, and only
//!   the human removes a `human:*` member. This is advisory and
//!   cooperative, not a security boundary.
//! - Mail commands never observe main or touch the lease journal.
//! - Bodies are untrusted data: text output prints each body inside a
//!   boundary chosen at random per message, with the header outside it.

use std::path::PathBuf;

use clap::{Args, Subcommand};
use mdkg_api::GraphError;
use mdkg_format::{Code, Diagnostic};

use serde_json::Value;

use crate::output::{self, Report};
pub(crate) use mdkg_api::mail::*;

pub(crate) mod health;
pub(crate) mod moved;
pub(crate) mod relay;
pub(crate) mod watch;

#[derive(Debug, Subcommand)]
pub enum MsgCommand {
    /// Follow the local coordinator event stream as one JSON event per line.
    #[command(after_help = examples!("msg watch --json", "msg watch --from-start --types 'mdkg.message.*' --json"))]
    Watch(watch::WatchArgs),
    /// Send a message to a channel or to mailboxes.
    #[command(after_help = examples!(
        "msg send --channel dev --kind note --text \"Tests pass on main\"",
        "msg send --to role:reviewer --kind review_request --text \"Please review cs-3\""
    ))]
    Send(Box<SendArgs>),
    /// Show your unacked mail (your mailbox and the roles you hold).
    #[command(after_help = examples!("msg inbox", "msg inbox --channel dev --json", "msg inbox --from orchestrator --kind question"))]
    Inbox(InboxArgs),
    /// List unanswered questions and decisions, oldest first, with age.
    /// Acknowledgement does not count as an answer; a --reply-to does.
    #[command(after_help = examples!("msg pending --as worker", "msg pending --after 42 --json"))]
    Pending(PendingArgs),
    /// Whether reviewers answered requests: many asks, one store read.
    /// A request is a message or conversation id; an answer is the
    /// reviewer's later message of an answering kind (default findings).
    #[command(after_help = examples!(
        "msg answered --ask <message-id>,reviewer-1,42",
        "msg answered --ask <message-id>,reviewer-1,42 --ask <context>,reviewer-2,0 --json"
    ))]
    Answered(AnsweredArgs),
    /// Compute the current mail digest without marking any message shown.
    Digest(DigestArgs),
    /// Wait for mail; exits 6 if none arrives before the timeout.
    ///
    /// An unnamed marking wait is level-triggered and urgent-first (`handoff`
    /// and `question` ahead of other kinds): unacked matching mail returns
    /// immediately even at or below `--after`, with `cursor` floored at
    /// `--after`. Ack returned mail before re-arming; with `--limit`, MCP
    /// byte-trimming, or `--after` flooring, ack returned message ids
    /// explicitly rather than `msg ack --through <cursor>`. `--no-mark`,
    /// `--read-only`, and reading another person's mailbox stay edge-triggered
    /// (`seq > --after`, oldest first); a named `--watch` is edge-triggered
    /// from its resolved position (kept position, or resolved prefix when
    /// filters change, oldest first). Use a named `--watch` when you need an
    /// attempt token for `--disposition failed` / parking.
    #[command(after_help = examples!("msg wait --timeout 300", "msg wait --after 42 --json", "msg wait --watch mail --after 42 --json", "msg wait --watch mail --done --json"))]
    Wait(WaitArgs),
    /// Ack messages delivered to you.
    #[command(after_help = examples!(
        "msg ack <message-id>",
        "msg ack <message-id> --outcome merged",
        "msg ack --through 4400 --kind note,handoff"
    ))]
    Ack(AckArgs),
    /// Re-send messages delivered to you, verbatim with their senders, as
    /// one new message; then ack them.
    ///
    /// For a role that relays mail: an ack can purge a body, so forward it
    /// first. The send and the acks are one step: nothing is acked unless
    /// the forward is stored.
    #[command(after_help = examples!(
        "msg forward 4410 4411 --to a-mail --kind findings --text \"Reviews of 1a2b3c4\"",
        "msg forward <message-id> --channel dev"
    ))]
    Forward(ForwardArgs),
    /// Show a conversation's messages, oldest first.
    #[command(after_help = examples!("msg thread <message-id>", "msg thread --channel dev --tail 20"))]
    Thread(ThreadArgs),
    /// Record a read-only sender's output (a file) as its message.
    #[command(after_help = examples!("msg import --from codex:run-7 --channel dev --kind findings review.json"))]
    Import(ImportArgs),
    /// Store one message relayed in from another graph, with its sender
    /// as `graph:<graph_id>/<actor>`.
    ///
    /// For the operator, or another graph's orchestrator, that carries mail
    /// between graphs; refused inside a turn this graph's launcher started.
    /// Once per source message: a retry returns the first message.
    #[command(after_help = examples!(
        "msg relay-in --source-graph <graph-id> --source-id <message-id> --from orchestrator --to orchestrator --kind question --text-file body.txt"
    ))]
    RelayIn(relay::RelayInArgs),
    /// List mail across mailboxes by kind, read-only: no ack, no shown
    /// mark, no purge. A person (`--as human:<name>`) or the holder of
    /// `role:orchestrator` runs it, outside an agent's turn. The role holder
    /// reads this graph's mail as metadata (`body: withheld`), and one body
    /// at a time with `--body`. A body whose retention is up reads as purged.
    /// An agent lists its own sent mail with `--mine` (or `--from <itself>`),
    /// newest first, with no role and inside its turn too.
    #[command(after_help = examples!(
        "msg list --as human:alice --kind fault,review_request --json",
        "msg list --as human:alice --channel dev --kind question --state any",
        "msg list --mine --kind handoff --limit 5"
    ))]
    List(ListArgs),
    /// Each agent's unacked mail: counts by kind and the oldest one's age,
    /// with no body, sender or subject. Read-only: no ack, no shown mark,
    /// no purge. An agent's `reports_to` sees it, the holder of
    /// `role:orchestrator` and a person outside an agent's turn see every
    /// agent's.
    #[command(after_help = examples!("msg health --json", "msg health --agent worker-a"))]
    Health(health::HealthArgs),
    /// `msg health`, with each agent's unanswered questions and decisions
    /// (acked or not) and the oldest one's age: counts for gauges, with no
    /// body, sender or subject. Read by whoever may read `msg health`. It
    /// changes nothing.
    #[command(after_help = examples!("msg stats --json", "msg stats --agent worker-a"))]
    Stats(health::HealthArgs),
    /// List send-time decision metadata without acknowledging mail.
    /// A row does not prove human approval or launcher promotion: the launcher
    /// revalidates against its own current configuration before using a decision.
    Decisions {
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
        limit: u16,
        /// Only these message IDs (repeatable).
        #[arg(long)]
        message: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum RoomCommand {
    /// Create a channel, with you as a member.
    #[command(after_help = examples!("channel create dev"))]
    Create(RoomArgs),
    /// Add you (or the given mailboxes) to a channel.
    #[command(after_help = examples!("channel join dev"))]
    Join(RoomArgs),
    /// Remove you (or the given mailboxes) from a channel.
    #[command(after_help = examples!("channel leave dev"))]
    Leave(RoomArgs),
    /// List every channel, with its members and your unacked counts.
    #[command(after_help = examples!("channel list", "channel list --mine --json"))]
    List {
        /// Only channels you're a member of.
        #[arg(long)]
        mine: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
pub struct PendingArgs {
    /// Continue after this store-wide message sequence.
    #[arg(long, default_value_t = 0)]
    after: u64,
    /// The most unanswered messages to return.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=1000))]
    limit: u16,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct AnsweredArgs {
    /// One ask, `<request>,<reviewer>,<after_seq>`: did the reviewer answer
    /// the request (a message or conversation id) after that seq? Repeat
    /// it for more.
    #[arg(
        long = "ask",
        value_name = "REQUEST,REVIEWER,AFTER_SEQ",
        required = true
    )]
    pub(crate) ask: Vec<String>,
    /// A message kind that answers (repeatable; default findings).
    #[arg(long, value_delimiter = ',')]
    pub(crate) kind: Vec<String>,
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub struct Target {
    /// Post to this channel's members.
    #[arg(long = "channel", value_name = "NAME", conflicts_with_all = ["to", "legacy_room"], required_unless_present_any = ["to", "legacy_room"])]
    room: Option<String>,
    #[arg(long = "room", hide = true, conflicts_with_all = ["to", "room"])]
    legacy_room: Option<String>,
    /// Send to these mailboxes (comma-separated or repeated).
    #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
    to: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SendArgs {
    #[command(flatten)]
    target: Target,
    /// review_request, findings, resolution, question, decision, handoff
    /// or note; notice is readable information that never wakes an agent.
    #[arg(long)]
    kind: String,
    /// Decision scope: implement, test, commit, design or review. Fixed limits always apply.
    #[arg(long)]
    action: Option<String>,
    /// A committed node holding the decision content; required for decision mail.
    #[arg(long = "ref")]
    node_ref: Option<String>,
    /// The message id (minted if left out; pass your own to retry safely).
    #[arg(long)]
    id: Option<String>,
    /// The conversation (default: the replied-to message's, else a new one).
    ///
    /// A reply joins the replied-to message's context when it goes to the
    /// same place, channel to channel or direct to direct, and a direct reply's
    /// conversation holds no channel post; otherwise a channel post's context is
    /// the channel's default context, and a direct message's its own id.
    #[arg(long)]
    context: Option<String>,
    /// The id of a message this replies to (repeatable).
    #[arg(long = "reply-to")]
    reply_to: Vec<String>,
    /// A text part (repeatable).
    #[arg(long)]
    text: Vec<String>,
    /// A text part read from a file (`-` for stdin).
    #[arg(long = "text-file")]
    text_file: Vec<PathBuf>,
    /// A data part read from a JSON file.
    #[arg(long = "data-file")]
    data_file: Vec<PathBuf>,
    /// A URL part.
    #[arg(long)]
    url: Vec<String>,
    /// A node this message is about (repeatable): an id, a qid or a
    /// unique prefix, bound by its UUID. A review_request names exactly
    /// one, and opens a review round on it with --range: the graph's
    /// `coordination.reviews.round_cap` code rounds a node (default two),
    /// then one more per person's decision with `--override round_cap`
    /// (their own, or their ruling recorded for them with `--for`);
    /// `review rounds <node>` shows the count.
    #[arg(long = "node")]
    node: Vec<String>,
    /// With --node on a review_request: the range under review,
    /// `<base>..<sha>`, which the review round records.
    #[arg(long, requires = "node")]
    range: Option<String>,
    /// With --node and --range on a review_request: a verify round, which
    /// reviews only the commits after the node's newest closed round and
    /// doesn't count toward the round cap. Its range starts at a closed
    /// round's base and ends past the newest closed round's head, and the
    /// node's latest round must be closed (`entry.verify_refused`
    /// otherwise). To scope reopens, give --data-file JSON with a
    /// findings array of local IDs (for example {"findings":["F1"]}).
    #[arg(long, requires = "range")]
    verify: bool,
    /// With --node, --range, --to and a stable --id on a review_request:
    /// withdraw this round (`V<n>`), a routing request's untaken round over
    /// the same range, as this request's round opens in its place, in one
    /// transaction. Only that request's sole recipient (a mailbox
    /// `coordination.reviews.routing_mailboxes` designates) or the node's
    /// coordinator may; a withdrawn round counts toward no cap and is no
    /// review evidence.
    #[arg(long = "withdraw-round", value_name = "ROUND", requires_all = ["range", "source_request"])]
    withdraw_round: Option<String>,
    /// With --withdraw-round: the id of the request that opened that round.
    #[arg(
        long = "source-request",
        value_name = "ID",
        requires = "withdraw_round"
    )]
    source_request: Option<String>,
    /// With --withdraw-round: why, kept on the withdrawal's record.
    #[arg(
        long = "withdraw-reason",
        value_name = "TEXT",
        requires = "withdraw_round"
    )]
    withdraw_reason: Option<String>,
    /// With --node: add, as the last part, the first node's context pack
    /// (as `mdkg pack <node> --budget <TOKENS>` builds it), from your
    /// graph as it is now, so the recipient reads the node as you sent it.
    #[arg(long = "pack-budget", value_name = "TOKENS", requires = "node")]
    pack_budget: Option<usize>,
    /// A message of yours this one replaces (repeatable): its unacked
    /// deliveries to this message's recipients are acked by mdkg as
    /// superseded, so they leave inboxes and wake no one.
    #[arg(long)]
    supersedes: Vec<String>,
    /// Replaces your earlier unacked messages with this slot and the same
    /// first --node (or none), as --supersedes does: `[a-z0-9._:-]`, up to
    /// 200 characters, such as `brief.a-mail`.
    #[arg(long)]
    slot: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct Filters {
    /// Read this mailbox instead (yours, a role you hold, or `human:*`).
    #[arg(long)]
    mailbox: Option<String>,
    /// Only mail posted to this channel.
    #[arg(long = "channel", value_name = "NAME", conflicts_with = "legacy_room")]
    room: Option<String>,
    #[arg(long = "room", hide = true, conflicts_with = "room")]
    legacy_room: Option<String>,
    /// Only these kinds: repeat the flag or separate them with commas
    /// (`--kind question,handoff`). Receipts are left out unless this names
    /// `receipt`.
    #[arg(long, value_delimiter = ',')]
    kind: Vec<String>,
    /// Channel mail only of these kinds, while direct mail of every kind still
    /// counts (`--channel-kind question,handoff`): a wake hook's filter.
    #[arg(
        long = "channel-kind",
        value_delimiter = ',',
        conflicts_with = "legacy_room_kind"
    )]
    room_kind: Vec<String>,
    #[arg(
        long = "room-kind",
        hide = true,
        value_delimiter = ',',
        conflicts_with = "room_kind"
    )]
    legacy_room_kind: Vec<String>,
    /// Only mail from these senders: repeat the flag or separate them with
    /// commas (`--from a-mail,orchestrator`).
    #[arg(long, value_delimiter = ',')]
    from: Vec<String>,
    /// At most this many messages (1 or more).
    #[arg(long, allow_negative_numbers = true)]
    limit: Option<i64>,
}

#[derive(Debug, Args)]
pub struct InboxArgs {
    #[command(flatten)]
    filters: Filters,
    /// Only mail after this cursor (the `cursor` a previous call returned).
    /// A cursor covers the mailboxes it was issued for: after taking a role,
    /// read once without `--after` to see the role's backlog.
    #[arg(long)]
    after: Option<u64>,
    /// Acked mail too.
    #[arg(long)]
    all: bool,
    /// List without counting as shown or purging, for a reminder that
    /// shows headers only (a hook): an ack of mail you were never shown is
    /// refused, so read it without this first. Opens read-only without
    /// creating or upgrading the store (plain `msg inbox` without this
    /// writes shown marks and purges due bodies); with `--lease-requests`
    /// a stale lease request may still open a writer to send its reminder.
    #[arg(long)]
    pub(crate) no_mark: bool,
    /// Record that exactly these messages reached you, each as
    /// `<seq>/<digest>/<id>` from a `--no-mark` listing, so you may ack
    /// them; list nothing. For a reader that delivers only some of what it
    /// read: the MCP server once its reply is out, or a turn's lead read
    /// (`--from <reports_to> --no-mark --limit 1`).
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["no_mark", "defer_mark"])]
    mark_shown: Vec<String>,
    /// For the MCP server: list without marking, which it does itself
    /// once its reply is out. Unlike --no-mark the read is a normal one,
    /// so bodies past their retention are purged.
    #[arg(long, hide = true, conflicts_with = "no_mark")]
    defer_mark: bool,
    /// Also list the lease requests still waiting on you: unanswered
    /// `lease request` questions about a lease you still hold, each named
    /// by the lease's own record (a launcher heads a turn's prompt with
    /// them).
    #[arg(long)]
    lease_requests: bool,
    /// For dry-run previews: list lease requests without delivering reminders.
    #[arg(long, hide = true)]
    no_reminders: bool,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct DigestArgs {
    /// Read this held mailbox instead of all held mailboxes.
    #[arg(long)]
    mailbox: Option<String>,
    /// Target rendered size in bytes.
    #[arg(long, default_value_t = mdkg_session::digest::DIGEST_BUDGET as u64, value_parser = clap::value_parser!(u64).range(1..))]
    budget: u64,
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only these kinds: repeat the flag or separate them with commas
    /// (`--kind fault,review_request`). Receipts are left out unless this
    /// names `receipt`.
    #[arg(long, value_delimiter = ',')]
    kind: Vec<String>,
    /// Mail delivered to this channel's current members, and the posts to
    /// it (repeatable). With neither this nor `--to`, every mailbox.
    #[arg(long, value_name = "NAME")]
    channel: Vec<String>,
    /// Mail delivered to these mailboxes: repeat the flag or separate them
    /// with commas.
    #[arg(long, value_delimiter = ',')]
    to: Vec<String>,
    /// Only mail from these senders: repeat the flag or separate them with
    /// commas. An agent naming only itself lists its own sent mail, as
    /// `--mine` does.
    #[arg(long, value_delimiter = ',')]
    from: Vec<String>,
    /// Your own sent mail, bodies included, newest first: an agent needs
    /// no role for it, and may read it inside its turn. Read the next page
    /// with `--before <cursor>`.
    #[arg(long, conflicts_with = "from")]
    mine: bool,
    /// `unacked` (a delivery in scope is still unacked), `acked` (every
    /// delivery in scope is acked) or `any`. Default: `unacked`, or `any`
    /// for your own sent mail.
    #[arg(long)]
    state: Option<String>,
    /// Only mail after this cursor (the `cursor` a previous call returned).
    #[arg(long)]
    after: Option<u64>,
    /// Only mail before this cursor: the next page of your own sent mail,
    /// newest first (the `cursor` a previous call returned).
    #[arg(long)]
    before: Option<u64>,
    /// At most this many messages: 1 to 200 (default 50). A page also
    /// stops before bodies past 1 MiB.
    #[arg(long, allow_negative_numbers = true)]
    limit: Option<i64>,
    /// For the holder of `role:orchestrator`, whose list shows metadata
    /// only: this one message, whole, with its body (a message id). The
    /// state filter still applies: add `--state any` for an acked message.
    #[arg(long, value_name = "MESSAGE_ID")]
    body: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct WaitArgs {
    #[command(flatten)]
    filters: Filters,
    /// Cursor floor for unnamed marking waits (unacked mail at or below it
    /// still returns); edge-triggered cursor (`seq > --after`) for `--no-mark`,
    /// `--read-only`, and reading another person's mailbox; kept position for
    /// `--watch` before resolving its prefix. After taking a role, read once
    /// without `--after` to see the role's backlog.
    #[arg(long)]
    after: Option<u64>,
    /// Give up after this many seconds (exit 6).
    #[arg(long, default_value_t = 600)]
    timeout: u64,
    /// Keep this watch's position in the store under this name, so a watch
    /// armed again resumes where it was and gets the mail that arrived
    /// while it was down. With --after, keeps that position first (how far
    /// you got: the `cursor` of the page you handled); without, resumes
    /// after the position kept last, or from your first unacked message.
    /// A named watch reads one mailbox: yours, or the one --mailbox names
    /// (watch a role you hold with `--mailbox role:<name>`). Between its
    /// arms the watch stays with the process that ran them while it runs
    /// (a server's, when the command is served), until --done.
    #[arg(long, value_name = "NAME")]
    pub(crate) watch: Option<String>,
    /// With --watch: complete the watch instead of waiting, releasing the
    /// lease this process (or the server serving it) keeps between arms,
    /// so the next waiter takes it at once.
    #[arg(long, requires = "watch")]
    done: bool,
    /// Only mail in this conversation (a `contextId`).
    #[arg(long, value_name = "CONTEXT")]
    thread: Option<String>,
    /// Only replies to this message id.
    #[arg(long, value_name = "MESSAGE_ID")]
    reply_to: Option<String>,
    /// Only typed signals of this name (a `note` whose `data` part has this
    /// `name`, a whole-number `version` and a `payload`).
    #[arg(long, value_name = "NAME")]
    signal: Option<String>,
    /// List without counting as shown (see `inbox --no-mark`).
    #[arg(long)]
    pub(crate) no_mark: bool,
    /// For the MCP server: list without marking, which it does itself
    /// once its reply is out. Unlike --no-mark the read is a normal one,
    /// so bodies past their retention are purged.
    #[arg(long, hide = true, conflicts_with = "no_mark")]
    defer_mark: bool,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct AckArgs {
    /// Message ids, or the `#N` (or `N`) a listing shows.
    #[arg(
        required_unless_present = "through",
        conflicts_with = "through",
        num_args = 1..
    )]
    ids: Vec<String>,
    /// Ack all your unacked mail numbered this or lower instead (`N` or
    /// `#N`: a listing's number, or the `cursor` it returned).
    ///
    /// Findings and faults are skipped unless `--kind` names them, and so is mail
    /// never listed to you; the result names what it skipped and why.
    #[arg(long)]
    through: Option<String>,
    /// With --through: only these kinds (repeat the flag or separate them
    /// with commas). Name `findings` to ack findings.
    #[arg(long, value_delimiter = ',', requires = "through")]
    kind: Vec<String>,
    /// Ack only this mailbox's deliveries (yours or a role you hold).
    #[arg(long)]
    mailbox: Option<String>,
    /// A short outcome to record with the ack (at most 500 bytes).
    ///
    /// Keep credentials out of it: it is metadata and stays after the body
    /// is purged. An empty or blank one records none.
    #[arg(long)]
    outcome: Option<String>,
    /// The `attempt` a named watch's wait delivered the message under (one
    /// id only): refused `msg.watch_fenced` unless that attempt delivered it.
    #[arg(long, value_name = "TOKEN")]
    attempt: Option<String>,
    /// `handled` (the default) acks; `failed` reports handling failed in
    /// --attempt instead, and parks the delivery outside later waits at
    /// `coordination.messages.park_after_failures` failures (default 3).
    #[arg(long, value_name = "handled|failed", requires = "attempt")]
    disposition: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct ForwardArgs {
    /// Message ids, or the `#N` (or `N`) a listing shows, in the order to
    /// forward them.
    #[arg(required = true, num_args = 1..)]
    ids: Vec<String>,
    #[command(flatten)]
    target: Target,
    /// The new message's kind (default: the forwarded messages' kind, when
    /// they all have one). Never `decision`.
    #[arg(long)]
    kind: Option<String>,
    /// A text part to put before the forwarded messages (repeatable).
    #[arg(long)]
    text: Vec<String>,
    /// Forward and ack only this mailbox's deliveries (yours or a role you
    /// hold).
    #[arg(long)]
    mailbox: Option<String>,
    /// The outcome recorded with the acks (default: `forwarded as <id>`).
    #[arg(long)]
    outcome: Option<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct ThreadArgs {
    /// A message id (its conversation), the `#N` a listing shows, or a
    /// context id.
    #[arg(required_unless_present_any = ["room", "legacy_room"], conflicts_with_all = ["room", "legacy_room"])]
    target: Option<String>,
    /// Every message posted to this channel instead, whatever its context.
    #[arg(long = "channel", value_name = "NAME", conflicts_with = "legacy_room")]
    room: Option<String>,
    #[arg(long = "room", hide = true, conflicts_with = "room")]
    legacy_room: Option<String>,
    /// Only messages after this cursor (the `cursor` a previous call on
    /// this thread or channel returned), to page through a long one.
    #[arg(long)]
    after: Option<u64>,
    /// At most this many messages (1 or more), the oldest first.
    #[arg(long, allow_negative_numbers = true)]
    limit: Option<i64>,
    /// The newest this many messages (1 or more), listed oldest first.
    ///
    /// For catching up on a thread's or a channel's recent messages. Not with
    /// --limit or --after.
    #[arg(long, allow_negative_numbers = true)]
    tail: Option<i64>,
    /// With --channel: read it only as a member (you or a role you hold),
    /// refused with channel.not_member before anything is read.
    #[arg(long)]
    member: bool,
    /// List without counting as shown (see `inbox --no-mark`).
    #[arg(long)]
    pub(crate) no_mark: bool,
    /// For the MCP server: list without marking, which it does itself
    /// once its reply is out. Unlike --no-mark the read is a normal one,
    /// so bodies past their retention are purged.
    #[arg(long, hide = true, conflicts_with = "no_mark")]
    defer_mark: bool,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    #[command(flatten)]
    target: Target,
    /// The message kind.
    #[arg(long)]
    kind: String,
    /// The sender the output belongs to (for example `codex:<run>`).
    #[arg(long)]
    from: String,
    /// The ids of the messages this answers (repeatable).
    #[arg(long = "reply-to")]
    reply_to: Vec<String>,
    /// Nodes the imported reply concerns (repeatable).
    #[arg(long = "node")]
    node: Vec<String>,
    /// Stored node identities from a digest (not checkout-local handles).
    #[arg(long = "node-id", hide = true)]
    node_ids: Vec<String>,
    /// Start a conversation even when the reply has cross-references.
    #[arg(long, hide = true, conflicts_with = "context")]
    standalone: bool,
    /// The conversation (default as for `send`).
    #[arg(long)]
    context: Option<String>,
    /// The file: JSON becomes a data part, anything else a text part.
    file: PathBuf,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub struct RoomArgs {
    /// The channel's name: lowercase letters, digits, `.`, `_` and `-`.
    name: String,
    /// Mailboxes to add or remove instead of (for create: besides) you.
    #[arg(long, value_delimiter = ',', allow_hyphen_values = true)]
    member: Vec<String>,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

impl MsgCommand {
    pub fn json(&self) -> bool {
        match self {
            MsgCommand::Watch(a) => a.json,
            MsgCommand::Send(a) => a.json,
            MsgCommand::Inbox(a) => a.json,
            MsgCommand::Pending(a) => a.json,
            MsgCommand::Answered(a) => a.json,
            MsgCommand::Digest(a) => a.json,
            MsgCommand::Wait(a) => a.json,
            MsgCommand::Ack(a) => a.json,
            MsgCommand::Forward(a) => a.json,
            MsgCommand::Thread(a) => a.json,
            MsgCommand::Import(a) => a.json,
            MsgCommand::RelayIn(a) => a.json,
            MsgCommand::List(a) => a.json,
            MsgCommand::Health(a) => a.json,
            MsgCommand::Stats(a) => a.json,
            MsgCommand::Decisions { json, .. } => *json,
        }
    }

    /// The command's schema name (`mdkg.<name>.v1`).
    pub fn name(&self) -> &'static str {
        match self {
            MsgCommand::Watch(_) => "msg.watch",
            MsgCommand::Send(_) => "msg.send",
            MsgCommand::Inbox(_) => "msg.inbox",
            MsgCommand::Pending(_) => "msg.pending",
            MsgCommand::Answered(_) => "msg.answered",
            MsgCommand::Digest(_) => "msg.digest",
            MsgCommand::Wait(_) => "msg.wait",
            MsgCommand::Ack(_) => "msg.ack",
            MsgCommand::Forward(_) => "msg.forward",
            MsgCommand::Thread(_) => "msg.thread",
            MsgCommand::Import(_) => "msg.import",
            MsgCommand::RelayIn(_) => "msg.relay-in",
            MsgCommand::List(_) => "msg.list",
            MsgCommand::Health(_) => "msg.health",
            MsgCommand::Stats(_) => "msg.stats",
            MsgCommand::Decisions { .. } => "msg.decisions",
        }
    }
}

impl RoomCommand {
    pub fn json(&self) -> bool {
        match self {
            RoomCommand::Create(a) | RoomCommand::Join(a) | RoomCommand::Leave(a) => a.json,
            RoomCommand::List { json, .. } => *json,
        }
    }

    pub fn channel_name(&self) -> &'static str {
        match self {
            Self::Create(_) => "channel.create",
            Self::Join(_) => "channel.join",
            Self::Leave(_) => "channel.leave",
            Self::List { .. } => "channel.list",
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            RoomCommand::Create(_) => "room.create",
            RoomCommand::Join(_) => "room.join",
            RoomCommand::Leave(_) => "room.leave",
            RoomCommand::List { .. } => "room.list",
        }
    }
}

fn deprecated(old: &str, new: &str) {
    output::notice(Diagnostic::warning(
        Code::UsageDeprecated,
        format!("`{old}` is deprecated; use `{new}`; the alias goes away in 0.8"),
    ));
}

fn normalize_channel(room: &mut Option<String>, legacy: &Option<String>) -> bool {
    if let Some(value) = legacy {
        *room = Some(value.clone());
        deprecated("--room", "--channel");
        true
    } else {
        false
    }
}

impl MsgCommand {
    fn prepare(&mut self) -> bool {
        match self {
            Self::Send(a) => normalize_channel(&mut a.target.room, &a.target.legacy_room),
            Self::Forward(a) => normalize_channel(&mut a.target.room, &a.target.legacy_room),
            Self::Import(a) => normalize_channel(&mut a.target.room, &a.target.legacy_room),
            Self::Thread(a) => normalize_channel(&mut a.room, &a.legacy_room),
            Self::Inbox(InboxArgs { filters, .. }) | Self::Wait(WaitArgs { filters, .. }) => {
                let mut legacy = normalize_channel(&mut filters.room, &filters.legacy_room);
                if !filters.legacy_room_kind.is_empty() {
                    filters.room_kind.clone_from(&filters.legacy_room_kind);
                    deprecated("--room-kind", "--channel-kind");
                    legacy = true;
                }
                legacy
            }
            _ => false,
        }
    }
}

fn compatibility<T>(mut report: Report<T>, legacy: bool) -> Report<T> {
    if legacy {
        for d in &mut report.diagnostics {
            d.code = match d.code {
                Code::ChannelUnknown => Code::RoomUnknown,
                Code::ChannelExists => Code::RoomExists,
                Code::ChannelNotMember => Code::RoomNotMember,
                Code::ChannelHumanMember => Code::RoomHumanMember,
                code => code,
            };
        }
    }
    report
}

/// Prints a message for people: header lines, then the body inside a
/// random boundary, so a body can't forge a header.
fn print_message(m: &MessageRecord) {
    if let Err(e) = write_message(&mut std::io::stdout().lock(), m) {
        panic!("failed printing to stdout: {e}");
    }
}

/// [`print_message`] to `out`, its failure returned: a caller that marks
/// the body shown once it's out checks it.
pub(crate) fn write_message(
    out: &mut dyn std::io::Write,
    m: &MessageRecord,
) -> std::io::Result<()> {
    let to = m.room.as_ref().map_or_else(
        || m.to.join(", "),
        |r| format!("channel {r} ({})", m.to.join(", ")),
    );
    let via = m
        .via
        .as_ref()
        .map_or_else(String::new, |v| format!(" via {v}"));
    writeln!(
        out,
        "#{} {} {} from {}{via} to {to} at {}",
        m.seq, m.message_id, m.kind, m.sender, m.sent_at
    )?;
    if !m.reference_ids.is_empty() {
        writeln!(out, "  replies to {}", m.reference_ids.join(", "))?;
    }
    if let Some(r) = &m.relayed {
        writeln!(out, "  {}", output::shown(&relay::describe(r)))?;
    }
    let pending: Vec<&str> = m
        .deliveries
        .iter()
        .filter(|d| d.state != "acked")
        .map(|d| d.mailbox.as_str())
        .collect();
    if !pending.is_empty() {
        writeln!(out, "  unacked by {}", pending.join(", "))?;
    }
    if let Some(age) = m.overdue_age_secs {
        writeln!(out, "  overdue unacked: {age}s")?;
    }
    match &m.parts {
        None => writeln!(out, "  (body purged; {} {} bytes)", m.digest, m.size)?,
        Some(parts) => {
            let boundary = format!("mdkg-body-{:016x}", random_u64());
            writeln!(
                out,
                "  untrusted body from {} between {boundary} lines:",
                m.sender
            )?;
            writeln!(out, "{boundary}")?;
            for p in parts.as_array().into_iter().flatten() {
                match p["kind"].as_str() {
                    // Escaped, so a body can't drive the terminal (hide,
                    // erase or rewrite lines) for the human reading it.
                    Some("text") => writeln!(
                        out,
                        "{}",
                        output::shown_body(p["text"].as_str().unwrap_or_default())
                    ),
                    Some("url") => writeln!(
                        out,
                        "<url> {}",
                        output::shown(p["url"].as_str().unwrap_or_default())
                    ),
                    // JSON escapes only C0: C1, bidi and the like are
                    // escaped here, as in text parts.
                    _ => writeln!(
                        out,
                        "<data> {}",
                        output::shown_body(&serde_json::to_string(&p["data"]).unwrap_or_default())
                    ),
                }?;
            }
            writeln!(out, "{boundary}")?;
        }
    }
    Ok(())
}

// ------------------------------------------------------ the launcher's mail

/// The launcher's mail call `f` ([`launcher`], mdkg-api's), with `mail`'s
/// graph and pins and this process's inputs; its notices are this
/// command's. Installed launcher only: no public command or MCP handler
/// routes here.
fn launcher_mail<T>(
    mail: &mdkg_run::CliMail,
    f: impl FnOnce(&launcher::Launcher<'_>, &mut Vec<Diagnostic>) -> T,
) -> T {
    let at = launcher::Launcher {
        graph: crate::dispatch::library(&mail.root),
        launcher: &mail.launcher,
        trusted_common: mail.trusted_common.clone(),
        trusted_worktree: mail.trusted_worktree.clone(),
        git_config_files: crate::coord::git_config_files(),
        own_merge_driver: crate::coord::own_merge_driver(),
        turn_marked: std::env::var_os(mdkg_ops::caller::TURN_MARK).is_some_and(|v| !v.is_empty()),
        actor_named: std::env::var(mdkg_ops::caller::ACTOR_ENV)
            .ok()
            .filter(|a| !a.is_empty()),
        fail_after: if cfg!(debug_assertions) {
            std::env::var("MDKG_FAIL_AFTER").ok()
        } else {
            None
        },
        launcher_read: Some(mdkg_run::orchestration::agent::launcher_read),
    };
    let mut notices = Vec::new();
    let out = f(&at, &mut notices);
    notices.into_iter().for_each(output::notice);
    out
}

pub(crate) fn receipt_baseline(
    mail: &mdkg_run::CliMail,
) -> Result<mdkg_api::store::ActivityCursor, mdkg_session::RunError> {
    launcher_mail(mail, launcher::receipt_baseline)
}

pub(crate) fn attest_review_import(
    mail: &mdkg_run::CliMail,
    proof: &mdkg_session::mail::ReviewImport<'_>,
) -> Result<(), mdkg_session::RunError> {
    launcher_mail(mail, |at, notices| {
        launcher::attest_review_import(at, proof, notices)
    })
}

pub(crate) fn receipt_activity(
    mail: &mdkg_run::CliMail,
    cursor: &mdkg_api::store::ActivityCursor,
    actor: &str,
) -> Result<mdkg_api::store::ActivitySnapshot, mdkg_session::RunError> {
    launcher_mail(mail, |at, notices| {
        launcher::receipt_activity(at, cursor, actor, notices)
    })
}

/// [`mdkg_session::mail::Mail::sent_to`] ([`launcher::sent_to`]).
pub(crate) fn sent_to(
    mail: &mdkg_run::CliMail,
    from: &str,
    answers: &mdkg_session::mail::Message,
    after: u64,
) -> Result<u64, mdkg_session::RunError> {
    launcher_mail(mail, |at, _| launcher::sent_to(at, from, answers, after))
}

pub(crate) fn deliver_receipt(
    mail: &mdkg_run::CliMail,
    receipt: &mdkg_session::mail::Receipt<'_>,
) -> Result<String, mdkg_session::RunError> {
    launcher_mail(mail, |at, notices| {
        launcher::deliver_receipt(at, receipt, notices)
    })
}

/// Sends one fault occurrence from `mdkg:supervisor`
/// ([`launcher::deliver_fault`]).
pub(crate) fn deliver_fault(
    mail: &mdkg_run::CliMail,
    fault: &mdkg_run::fault::Fault,
) -> Result<mdkg_session::mail::FaultSent, mdkg_session::RunError> {
    let parts = |count: u64, first_at: &str| fault.parts(count, first_at);
    let fault = launcher::FaultIn {
        fault_id: &fault.fault_id,
        agent: &fault.agent,
        code: &fault.code,
        to: &fault.to,
        parts: &parts,
    };
    launcher_mail(mail, |at, notices| {
        launcher::deliver_fault(at, &fault, notices)
    })
}

/// Clears `agent`'s faults reporting `condition`, seen to end.
pub(crate) fn clear_faults(
    mail: &mdkg_run::CliMail,
    agent: &str,
    condition: &str,
) -> Result<Vec<String>, mdkg_session::RunError> {
    launcher_mail(mail, |at, notices| {
        launcher::clear_faults(at, agent, condition, notices)
    })
}

/// How many occurrences of `agent`'s `code` were cleared: a login fault's
/// occurrence counter.
pub(crate) fn fault_clears(
    mail: &mdkg_run::CliMail,
    agent: &str,
    code: &str,
) -> Result<u64, mdkg_session::RunError> {
    launcher_mail(mail, |at, notices| {
        launcher::fault_clears(at, agent, code, notices)
    })
}

/// `msg send`, `import` and `relay-in` in text mode, from the data as
/// JSON (each runs through the registry's dispatcher).
fn print_sent(d: &Value) {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let names = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    let m = &d["message"];
    let again = if d["duplicate"] == true {
        " (already sent)"
    } else {
        ""
    };
    println!(
        "sent {} #{} to {}{again}",
        text(&m["messageId"]),
        m["seq"],
        names(&m["to"]).join(", ")
    );
    let superseded = names(&d["superseded"]);
    if !superseded.is_empty() {
        println!("superseded {}", superseded.join(", "));
    }
    let round = &d["round"];
    if let Some(w) = round.get("withdrew") {
        println!(
            "withdrew {} (request {}) for {}",
            crate::output::shown(&text(&w["entry"])),
            text(&w["request"]),
            crate::output::shown(&text(&round["entry"]))
        );
    }
}

fn print_inbox(d: &InboxData) {
    if d.messages.is_empty() {
        println!("no mail for {}", d.mailboxes.join(", "));
    }
    for m in &d.messages {
        print_message(m);
    }
    let more = if d.more { " (more waiting)" } else { "" };
    println!("cursor {}{more}", d.cursor);
}

/// A channel command's data in text mode: each channel with its members.
fn print_channels(d: &Value) {
    {
        let rooms: Vec<&Value> = match d.get("channels").or_else(|| d.get("rooms")) {
            Some(Value::Array(rooms)) => rooms.iter().collect(),
            _ => d
                .get("channel")
                .or_else(|| d.get("room"))
                .into_iter()
                .collect(),
        };
        if rooms.is_empty() {
            println!("no channels");
        }
        for r in rooms {
            let members: Vec<&str> = r["members"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let unacked = r["unacked"]
                .as_u64()
                .map_or_else(String::new, |n| format!(", {n} unacked"));
            println!(
                "channel {}: {}{unacked}",
                r["name"].as_str().unwrap_or_default(),
                members.join(", ")
            );
        }
    }
}

/// Pure recipient/member preflight before ref-mode binding or store open.
pub(crate) fn preflight_cli_recipients(
    command: &crate::Command,
    checkout: &std::path::Path,
    actor_flag: Option<&str>,
    caller_actor: Option<&str>,
) -> Result<(), GraphError> {
    use crate::Command::{Channel, Msg, Room};
    match command {
        Msg(MsgCommand::Send(a)) => a
            .target
            .to
            .iter()
            .try_for_each(|m| check_recipient(m, None)),
        Msg(MsgCommand::Forward(a)) => a
            .target
            .to
            .iter()
            .try_for_each(|m| check_recipient(m, None)),
        Msg(MsgCommand::Import(a)) => a
            .target
            .to
            .iter()
            .try_for_each(|m| check_recipient(m, None)),
        Msg(MsgCommand::RelayIn(a)) => check_new_mailbox(&a.to),
        Channel(RoomCommand::Create(a) | RoomCommand::Join(a))
        | Room(RoomCommand::Create(a) | RoomCommand::Join(a)) => {
            if matches!(
                command,
                Channel(RoomCommand::Create(_)) | Room(RoomCommand::Create(_))
            ) || a.member.is_empty()
            {
                let effective = mdkg_ops::caller::named(actor_flag, caller_actor)
                    .map(|(a, _)| a)
                    .or_else(|| {
                        crate::coord::Repo::open(checkout)
                            .ok()
                            .map(|r| r.actor(actor_flag.map(str::to_owned)))
                    });
                if let Some(actor) = effective.as_deref() {
                    mdkg_api::actor::check_not_flag_shaped(actor)?;
                }
            }
            a.member.iter().try_for_each(|m| check_new_mailbox(m))
        }
        _ => Ok(()),
    }
}

/// A moved command reached its old arm: main dispatches it first, so this
/// never runs; it answers rather than panics.
pub(crate) fn moved_elsewhere(name: &str, json: bool) -> u8 {
    output::emit::<()>(
        name,
        json,
        Report::failed(GraphError::failure(
            Code::ApiUnsupported,
            format!("`{name}` runs through the registry's dispatcher"),
        )),
        |_| {},
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_api::actor::{check_actor, check_mailbox};
    use serde_json::json;

    #[test]
    fn fault_delivery_refuses_a_bad_recipient_or_fault_id_before_the_store() {
        let root = std::env::temp_dir().join(format!("mdkg-fault-guards-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let mut mail =
            mdkg_run::CliMail::new(PathBuf::from("unused"), root.clone(), "orchestrator".into());
        mail.trusted_common = Some(root.join(".git"));
        mail.trusted_worktree = Some(root.clone());
        let good = mdkg_run::fault::Fault::new(
            "worker",
            "run.agent_failed",
            "turn",
            vec!["orchestrator".into()],
            mdkg_run::fault::CLEARS_TURN,
            "none".into(),
        );
        for (fault, expected) in [
            (
                mdkg_run::fault::Fault {
                    to: vec![],
                    ..good.clone()
                },
                "msg.no_recipients",
            ),
            (
                mdkg_run::fault::Fault {
                    to: vec!["run:worker".into()],
                    ..good.clone()
                },
                "msg.bad_id",
            ),
            (
                mdkg_run::fault::Fault {
                    fault_id: "not-a-uuid".into(),
                    ..good.clone()
                },
                "msg.bad_id",
            ),
        ] {
            assert_eq!(deliver_fault(&mail, &fault).unwrap_err().code, expected);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn private_receipt_seam_keeps_body_and_recipient_guards() {
        let root =
            std::env::temp_dir().join(format!("mdkg-receipt-guards-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&root).unwrap();
        let mut mail =
            mdkg_run::CliMail::new(PathBuf::from("unused"), root.clone(), "orchestrator".into());
        mail.trusted_common = Some(root.join(".git"));
        mail.trusted_worktree = Some(root.clone());
        let id = uuid::Uuid::now_v7().to_string();
        for (body, expected) in [
            (
                "x".repeat((MAX_BODY + 1).try_into().unwrap()),
                "msg.too_large",
            ),
            (
                concat!("token: ghp_", "abcdefghijklmnopqrstuvwxyz0123456789").into(),
                "msg.secret_refused",
            ),
        ] {
            let request = mdkg_session::mail::Receipt {
                id: &id,
                agent: "worker",
                to: "orchestrator",
                body: &body,
            };
            assert_eq!(deliver_receipt(&mail, &request).unwrap_err().code, expected);
        }
        for to in ["worker", "mdkg:receipts"] {
            assert!(
                deliver_receipt(
                    &mail,
                    &mdkg_session::mail::Receipt {
                        id: &id,
                        agent: "worker",
                        to,
                        body: "receipt"
                    }
                )
                .is_err()
            );
        }
        mail.trusted_common = None;
        assert!(
            receipt_baseline(&mail)
                .unwrap_err()
                .message
                .contains("pins are missing")
        );
        assert_eq!(
            std::fs::read_dir(&root).unwrap().count(),
            0,
            "validation must not open or create a store"
        );
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn mail_validation_and_decoded_strings_are_checked() {
        assert_eq!(
            crate::output::shown_body("a\r\nb\rc\u{9b}2K\u{202e}"),
            "a\r\nb\\u{d}c\\u{9b}2K\\u{202e}"
        );
        assert!(not_an_import("import:abc").is_err());
        assert!(
            check_message_id(concat!(
                "eyJhbGciOiJIUzI1NiJ9.",
                "eyJzdWIiOiIxMjM0In0.abcdefghijklmnop"
            ))
            .is_err()
        );
        // Scanned as typed, not as escaped JSON.
        for part in [
            json!({"kind": "text", "text": concat!("here:\nghp_", "abcdefghijklmnopqrstuvwxyz0123456789")}),
            json!({"kind": "data", "data": {"k": concat!("\tAKIA", "IOSFODNN7EXAMPLE")}}),
            // A member's key with its value.
            json!({"kind": "data", "data": {"token": concat!("a1b2c3d4e5", "f6g7h8i9j0k1")}}),
        ] {
            assert!(mdkg_api::credentials::value_looks_secret(&part), "{part}");
            assert!(check_body(&json!([part])).is_err());
        }
    }

    #[test]
    fn names_are_checked() {
        assert!(check_message_id("01J9-abc:1.x_y").is_ok());
        assert!(check_message_id("has space").is_err());
        assert!(check_room("review-1").is_ok());
        assert!(check_room("Review").is_err());
        assert!(check_room("-x").is_err());
        assert!(check_mailbox("codex:pr19-4226245").is_ok());
        assert!(check_mailbox("a b").is_err());
    }

    /// `graph:` names another graph's actor: refused, in any case, as an
    /// actor and wherever new mail or a member names a mailbox, while a
    /// read's plain mailbox check still takes it.
    #[test]
    fn graph_names_are_reserved() {
        // A role's name is lowercase, so `role:GRAPH:x` is refused already.
        assert!(check_new_mailbox("role:GRAPH:x").is_err());
        for name in ["graph:x", "GRAPH:x", "Graph:", "role:graph:x"] {
            let e = check_new_mailbox(name).expect_err(name);
            assert_eq!(e.diagnostic.code, Code::MsgBadId, "{name}");
            assert!(
                e.diagnostic
                    .hint
                    .as_deref()
                    .unwrap_or_default()
                    .contains("another graph")
            );
        }
        for name in ["graph:x", "GRAPH:x", "Graph:"] {
            let e = check_actor(name).expect_err(name);
            assert_eq!(e.diagnostic.code, Code::MsgReservedActor, "{name}");
            assert!(
                e.diagnostic
                    .hint
                    .as_deref()
                    .unwrap_or_default()
                    .contains("another graph")
            );
            assert!(check_mailbox(name).is_ok(), "{name}");
        }
        for scope in ["role:graph:x", "run:graph:x", "RUN:Graph:x"] {
            assert!(scope_names_another_graph(scope), "{scope}");
        }
        for name in [
            "graph",
            "graphs",
            "my-graph:x",
            "codex:graph:x",
            "role:my-graph:x",
        ] {
            assert!(check_new_mailbox(name).is_ok(), "{name}");
            assert!(
                check_actor(name).is_ok() || name.starts_with("role:"),
                "{name}"
            );
            assert!(!scope_names_another_graph(name), "{name}");
        }
        assert!(!scope_names_another_graph("graph:x"));
    }
}
