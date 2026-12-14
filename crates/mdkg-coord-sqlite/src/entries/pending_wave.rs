//! Optional evidence for wave preflight. No close, settlement or ordinary
//! gate path consumes it. All ledger reads use the caller's gate snapshot.

use std::collections::BTreeSet;

use rusqlite::Connection;
use serde_json::Value;

use crate::entries::{
    Class, Entry, EntryError, Env, Kind, Verdict, close,
    fixes::fix_record,
    gate::{Gate, round_verdict},
    landing,
    rules::full_oid,
};

#[path = "pending_wave/provenance.rs"]
mod provenance;

/// The original scalar request, before historical target selection.
#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub lane: &'a str,
    pub base: &'a str,
    pub at: Option<&'a str>,
}

/// An explicit round binding is needed when reviews share a head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proof {
    pub round: String,
    pub fixes: Vec<PendingFix>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFix {
    pub entry: String,
    pub blocking: bool,
    pub commits: Vec<String>,
}

/// A failed proof is advisory. The interface supplies the canonical task
/// and requested commit in the diagnostic and the corresponding command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Input,
    Attest(String),
    MissingCommit { entry: String, commit: String },
    Supersede { entry: String, commit: String },
    Review(String),
}

impl From<EntryError> for Refusal {
    fn from(_: EntryError) -> Self {
        Self::Review("cannot read ledger or commit evidence".into())
    }
}

impl Request<'_> {
    pub(super) fn prove(
        self,
        tx: &Connection,
        env: &dyn Env,
        entries: &[Entry],
        gate: &Gate,
        at: &str,
        redirected: bool,
    ) -> Result<Proof, Refusal> {
        if redirected
            || self.at != Some(at)
            || !full_oid(at)
            || !full_oid(self.base)
            || !env.commit(self.base).is_ok_and(|sha| sha == self.base)
            || env.contains(at, self.base)?
        {
            return Err(Refusal::Input);
        }
        if !matches!(env.definitions(self.lane)?, Some((Class::Worker, _))) {
            return Err(Refusal::Input);
        }
        // Keep the ordinary gate's ancestry choice and tie-break intact.
        // At that head use the newest eligible findings verdict. A failed
        // proof never retries against an older round.
        let no_round =
            || Refusal::Review("no closed final code or verify round with findings".into());
        let (_, reviewed) = entries
            .iter()
            .find(|r| r.kind == Kind::Review && Some(&r.id) == gate.final_round.as_ref())
            .and_then(Entry::reviewed_range)
            .ok_or_else(no_round)?;
        let round = entries
            .iter()
            .filter(|r| {
                r.kind == Kind::Review
                    && r.state == "closed"
                    && !r.is_withdrawn()
                    && !r.is_abandoned()
                    && r.data.get("graph") == Some(&Value::Bool(false))
                    && round_verdict(r) == Some(Verdict::Findings)
                    && r.reviewed_range().is_some_and(|(_, head)| head == reviewed)
            })
            .filter_map(|r| Some((r.id.strip_prefix('V')?.parse::<u64>().ok()?, r)))
            .max_by_key(|(number, _)| *number)
            .map(|(_, r)| r)
            .ok_or_else(no_round)?;
        let tips = env
            .main_tips()?
            .filter(|t| !t.is_empty())
            .ok_or_else(|| Refusal::Review("no readable main tip".into()))?;
        let blocking = env.blocking_severity()?;
        let history = provenance::History::read(tx, entries, round)?;
        let mut fixes = Vec::new();
        let mut pending = BTreeSet::new();
        for e in entries
            .iter()
            .filter(|e| e.kind == Kind::Finding && e.state == "fixed")
        {
            let Some(verdict) = history.verdict(e)? else {
                continue;
            };
            let (active, fixers) = fix_record(tx, e)?;
            let mut commits = Vec::new();
            for sha in &active {
                // Reattesting cannot add an absent commit to the candidate.
                // Check the whole active set, including already landed parts.
                if !env.contains(sha, at)? {
                    return Err(Refusal::MissingCommit {
                        entry: e.id.clone(),
                        commit: sha.clone(),
                    });
                }
                let mut landed = false;
                for tip in &tips {
                    landed |= env.contains(sha, tip)?;
                }
                if !landed {
                    commits.push(sha.clone());
                }
            }
            if commits.is_empty() {
                continue;
            }
            let proven = history.explicit(e, self.lane, verdict)?;
            for sha in &commits {
                if !full_oid(sha)
                    || !proven.contains(sha)
                    || *sha == reviewed
                    || !env.contains(&reviewed, sha)?
                    || env.contains(sha, self.base)?
                {
                    // A plain fix after a reopen retains earlier declarations.
                    // Only an existing fixer can supersede them on a reopen.
                    if full_oid(sha)
                        && fixers.iter().any(|actor| actor == self.lane)
                        && env.contains(sha, &reviewed)?
                    {
                        return Err(Refusal::Supersede {
                            entry: e.id.clone(),
                            commit: sha.clone(),
                        });
                    }
                    return Err(Refusal::Review(format!(
                        "{} has no eligible lane fix at {sha} after {}",
                        e.id, round.id
                    )));
                }
            }
            self.attested(env, e, &active)?;
            pending.extend(commits.iter().cloned());
            fixes.push(PendingFix {
                entry: e.id.clone(),
                blocking: close::blocks(e.severity.as_deref(), blocking),
                commits,
            });
        }

        if let Some(sha) =
            landing::pending_gap(env, tx, entries, &reviewed, at, self.base, &pending)?
        {
            return Err(Refusal::Review(format!(
                "{sha} lacks eligible fix or review coverage"
            )));
        }
        if pending.is_empty() {
            return Err(Refusal::Review(format!(
                "no pending lane fixes of {}",
                round.id
            )));
        }
        check_uncovered(gate, &pending)?;
        Ok(Proof {
            round: round.id.clone(),
            fixes,
        })
    }

    fn attested(self, env: &dyn Env, e: &Entry, active: &[String]) -> Result<(), Refusal> {
        let stale = || Refusal::Attest(e.id.clone());
        let attested = e.data.get("attested").ok_or_else(stale)?;
        let sha = attested["sha"]
            .as_str()
            .filter(|s| full_oid(s))
            .ok_or_else(stale)?;
        if attested["by"] != self.lane {
            return Err(stale());
        }
        for fix in active {
            if !env.contains(fix, sha).map_err(|_| stale())? {
                return Err(stale());
            }
        }
        Ok(())
    }
}

/// A named failure outside the independent walk (for example, residue
/// before the reviewed head) cannot be attributed to a pending fix.
fn check_uncovered(gate: &Gate, pending: &BTreeSet<String>) -> Result<(), Refusal> {
    for failure in gate.failures.iter().filter(|f| f.reason == "not_covered") {
        if failure.condition != 2
            || !failure.items.is_empty()
            || failure.data.get("entry") != Some(&Value::Null)
        {
            return Err(Refusal::Review(format!(
                "uncovered finding {}",
                failure.items.join(", ")
            )));
        }
        let rows = failure.data["uncovered"]
            .as_array()
            .filter(|r| !r.is_empty())
            .ok_or_else(|| Refusal::Review("missing coverage rows".into()))?;
        let mut linear = None;
        for row in rows {
            let sha = row["commit"].as_str().unwrap_or_default();
            let unanchored = row["why"] == "linear_landing"
                && row["note"] == landing::Note::Unanchored.text()
                && row["paths"].as_array().is_some_and(Vec::is_empty);
            if linear.replace(unanchored).is_some_and(|v| v != unanchored)
                || !full_oid(sha)
                || !(unanchored
                    || (row["why"] == "fast_forward"
                        && row["paths"].as_array().is_some_and(|paths| {
                            !paths.is_empty()
                                && paths
                                    .iter()
                                    .all(|p| p.as_str().is_some_and(|s| !s.is_empty()))
                        })
                        && pending.contains(sha)))
            {
                return Err(Refusal::Review(format!("uncovered commit {sha}")));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "pending_wave/tests.rs"]
mod tests;
