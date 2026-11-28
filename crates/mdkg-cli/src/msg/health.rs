//! `msg health`: each agent's unacked mail, counted by kind, with the
//! oldest unacked message's age. No body, sender, subject or message id.
//! `msg stats` is the same read with each agent's unanswered questions and
//! decisions added, for gauges.
//! It changes nothing: the store is opened read-only, so there is no ack,
//! no shown mark, no purge and no lease. A stale lease request's notices
//! are sent at turn admission, never here.
//!
//! Who sees which agents: a person outside an agent's turn, and an actor
//! that holds a live `role:orchestrator` lease, see every agent; any other
//! actor sees the agents whose committed `reports_to` names it (no
//! `reports_to` means `orchestrator`). The agents and their `reports_to`
//! come from the committed definitions, never a user or local layer.

use clap::Args;

pub use mdkg_api::mail::health::*;

#[derive(Debug, Args)]
pub struct HealthArgs {
    /// Only these agents (repeat the flag or separate them with commas);
    /// each must be one you may see.
    #[arg(long, value_delimiter = ',')]
    pub(super) agent: Vec<String>,
    /// Print JSON.
    #[arg(long)]
    pub(super) json: bool,
}

/// One line per agent: `lane-a: 3 unacked, oldest 5m (note 1, question 2)`.
pub(super) fn print(d: &HealthData) {
    for a in &d.agents {
        print_health(a);
    }
}

/// [`print`], each agent followed by its unanswered questions and
/// decisions: `  unanswered: decision 0, question 2 (oldest 40s)`.
pub(super) fn print_stats(d: &StatsData) {
    let shown = crate::output::shown;
    for a in &d.agents {
        print_health(&a.health);
        let kinds: Vec<String> = a
            .unanswered
            .iter()
            .map(|k| match k.oldest_age_ms {
                Some(age) => format!(
                    "{} {} (oldest {}s)",
                    shown(&k.kind),
                    k.unanswered,
                    age / 1000
                ),
                None => format!("{} {}", shown(&k.kind), k.unanswered),
            })
            .collect();
        println!("  unanswered: {}", kinds.join(", "));
    }
}

fn print_health(a: &AgentHealth) {
    let shown = crate::output::shown;
    if a.unacked == 0 {
        println!("{}: no unacked mail", shown(&a.agent));
        return;
    }
    let kinds: Vec<String> = a
        .kinds
        .iter()
        .map(|k| format!("{} {}", shown(&k.kind), k.unacked))
        .collect();
    println!(
        "{}: {} unacked, oldest {}s ({})",
        shown(&a.agent),
        a.unacked,
        a.oldest_age_ms.unwrap_or(0) / 1000,
        kinds.join(", ")
    );
}
