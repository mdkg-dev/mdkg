//! `msg health` and `msg stats`: each agent's unacked mail by kind, and
//! for stats its unanswered questions and decisions, from the store read
//! read-only. Who may see which agents is decided before ([`Access`]).

use std::path::Path;

use mdkg_coord_sqlite::mail_list;
use mdkg_format::Code;
use mdkg_graph::GraphError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{mail_error, usage};
use crate::actor::check_mailbox;
use crate::credentials::looks_secret;
use mdkg_format::time::rfc3339;

/// The committed agents, each with its `reports_to`, in name order: the
/// selected graph's definitions, never a user or local layer. A name that
/// isn't a valid mailbox can hold no mail and is left out; one shaped like
/// a credential is left out too, so no value is ever echoed.
pub fn committed_agents(root: &Path) -> Result<Vec<(String, String)>, GraphError> {
    let (_, records) = crate::agents::definition::committed_records(root).map_err(|mut err| {
        // The code, kind and path stay; the message, which could quote
        // a configured value, doesn't.
        let code = err.diagnostic.code;
        let mut d = mdkg_format::Diagnostic::error(
            code,
            format!(
                "the committed agent definitions can't be read ({})",
                code.as_str()
            ),
        );
        d.path = err.diagnostic.path.take();
        d.hint = Some(format!(
            "`{} agents list` and `{} doctor` say why",
            mdkg_format::program::BIN,
            mdkg_format::program::BIN
        ));
        GraphError::new(err.kind, d)
    })?;
    // In name order: the records' map is.
    Ok(records
        .into_iter()
        .filter(|(name, _)| check_mailbox(name).is_ok() && !looks_secret(name))
        .map(|(name, record)| {
            let reports_to = Some(record.reports_to)
                .filter(|r| check_mailbox(r).is_ok() && !looks_secret(r))
                .unwrap_or_else(|| "orchestrator".into());
            (name, reports_to)
        })
        .collect())
}

/// Every agent the reader may see, with its unacked mail.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct HealthData {
    /// The actor this read was scoped for.
    pub reader: String,
    /// Why it sees these agents: `person` (a person outside an agent's
    /// turn), `coordinator` (it holds a live `role:orchestrator` lease) or
    /// `reports_to` (the agents whose `reports_to` names it).
    pub access: String,
    /// One entry per agent, in name order.
    pub agents: Vec<AgentHealth>,
}

/// One agent's mailbox. Mail to a role the agent holds is the role's, not
/// counted here.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AgentHealth {
    pub agent: String,
    /// Who it reports to, as its committed definition says (`orchestrator`
    /// when it names no one).
    pub reports_to: String,
    /// Its unacked messages, receipts left out.
    pub unacked: u64,
    /// How long the oldest of them has waited, in milliseconds; null with
    /// none.
    pub oldest_age_ms: Option<u64>,
    /// When the oldest of them was sent (RFC 3339, UTC); null with none.
    pub oldest_sent_at: Option<String>,
    /// The same, by kind, in kind order; empty with none.
    pub kinds: Vec<KindHealth>,
}

/// `msg stats`: [`HealthData`] with each agent's unanswered questions and
/// decisions.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct StatsData {
    /// The actor this read was scoped for.
    pub reader: String,
    /// Why it sees these agents, as in `msg health`.
    pub access: String,
    /// One entry per agent, in name order.
    pub agents: Vec<AgentStats>,
}

/// One agent's mailbox: its unacked mail, as `msg health` gives it, and
/// its unanswered questions and decisions.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct AgentStats {
    #[serde(flatten)]
    pub health: AgentHealth,
    /// `decision`, then `question`, each always present. A question or
    /// decision delivered here stays unanswered, acked or not, until one of
    /// its recipients sends a reply that references it (the rule `msg
    /// pending` uses).
    pub unanswered: Vec<KindUnanswered>,
}

/// One kind of an agent's unanswered mail.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct KindUnanswered {
    pub kind: String,
    pub unanswered: u64,
    /// How long the oldest has waited, in milliseconds; null with none.
    pub oldest_age_ms: Option<u64>,
    /// When the oldest was sent (RFC 3339, UTC); null with none.
    pub oldest_sent_at: Option<String>,
}

/// One kind of an agent's unacked mail.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct KindHealth {
    pub kind: String,
    pub unacked: u64,
    pub oldest_age_ms: u64,
    pub oldest_sent_at: String,
}

/// Why the reader sees the agents it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Person,
    Coordinator,
    ReportsTo,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::Person => "person",
            Access::Coordinator => "coordinator",
            Access::ReportsTo => "reports_to",
        }
    }
}

pub fn refused(message: &str) -> GraphError {
    usage(Code::ApiActorNotAllowed, message).with_hint(
        "an agent's mail health is read by its reports_to, by the holder of \
         role:orchestrator, or by a person (`--as human:<name>`) outside an agent's turn",
    )
}

/// What both reads find: the reader, why it may read, and each agent it
/// may see with its `reports_to` and its counts, as of `now`.
#[derive(Debug)]
pub struct Read {
    reader: String,
    access: Access,
    agents: Vec<(String, String, mail_list::MailboxStats)>,
    now: u64,
}

/// What both reads find for `reader`, allowed by `access`, from the store
/// at `path`: the committed `agents` it may see, only those `names` names
/// when it names any, with their counts.
pub fn read(
    path: &Path,
    reader: String,
    access: Access,
    mut agents: Vec<(String, String)>,
    names: &[String],
    unanswered: bool,
    clock: &dyn Fn() -> u64,
) -> Result<Read, GraphError> {
    if access == Access::ReportsTo {
        agents.retain(|(_, reports_to)| *reports_to == reader);
        if agents.is_empty() {
            return Err(refused(
                "no agent reports to this actor, and it doesn't hold role:orchestrator",
            ));
        }
    }
    if !names.is_empty() {
        if names
            .iter()
            .any(|name| !agents.iter().any(|(agent, _)| agent == name))
        {
            return Err(refused(
                "an agent named with --agent isn't one this actor may see",
            ));
        }
        agents.retain(|(agent, _)| names.contains(agent));
    }
    let mailboxes: Vec<String> = agents.iter().map(|(name, _)| name.clone()).collect();
    let stats = if unanswered {
        mail_list::read_stats(path, &mailboxes).map_err(mail_error)?
    } else {
        mail_list::read_backlog(path, &mailboxes)
            .map_err(mail_error)?
            .into_iter()
            .map(|(mailbox, backlog)| mail_list::MailboxStats {
                mailbox,
                backlog,
                unanswered: Vec::new(),
            })
            .collect()
    };
    let agents = agents
        .into_iter()
        .zip(stats)
        .map(|((agent, reports_to), stats)| (agent, reports_to, stats))
        .collect();
    Ok(Read {
        reader,
        access,
        agents,
        now: clock(),
    })
}

pub fn health_of(
    agent: String,
    reports_to: String,
    kinds: Vec<mail_list::KindBacklog>,
    now: u64,
) -> AgentHealth {
    let unacked = kinds.iter().map(|k| k.unacked).sum();
    let oldest = kinds.iter().map(|k| k.oldest_sent_ms).min();
    AgentHealth {
        agent,
        reports_to,
        unacked,
        oldest_age_ms: oldest.map(|sent| now.saturating_sub(sent)),
        oldest_sent_at: oldest.map(rfc3339),
        kinds: kinds
            .into_iter()
            .map(|k| KindHealth {
                oldest_age_ms: now.saturating_sub(k.oldest_sent_ms),
                oldest_sent_at: rfc3339(k.oldest_sent_ms),
                kind: k.kind,
                unacked: k.unacked,
            })
            .collect(),
    }
}

pub fn health(read: Read) -> HealthData {
    let now = read.now;
    HealthData {
        reader: read.reader,
        access: read.access.as_str().to_owned(),
        agents: read
            .agents
            .into_iter()
            .map(|(agent, reports_to, stats)| health_of(agent, reports_to, stats.backlog, now))
            .collect(),
    }
}

/// `msg stats`: [`health`] with each agent's unanswered questions and
/// decisions.
pub fn stats(read: Read) -> StatsData {
    let now = read.now;
    let agents = read
        .agents
        .into_iter()
        .map(|(agent, reports_to, stats)| {
            let unanswered = ["decision", "question"]
                .into_iter()
                .map(|kind| {
                    let row = stats.unanswered.iter().find(|k| k.kind == kind);
                    let oldest = row.map(|k| k.oldest_sent_ms);
                    KindUnanswered {
                        kind: kind.to_owned(),
                        unanswered: row.map_or(0, |k| k.unanswered),
                        oldest_age_ms: oldest.map(|sent| now.saturating_sub(sent)),
                        oldest_sent_at: oldest.map(rfc3339),
                    }
                })
                .collect();
            AgentStats {
                health: health_of(agent, reports_to, stats.backlog, now),
                unanswered,
            }
        })
        .collect();
    StatsData {
        reader: read.reader,
        access: read.access.as_str().to_owned(),
        agents,
    }
}
