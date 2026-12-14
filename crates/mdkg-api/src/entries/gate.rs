//! The completion gate's parts every interface shares: the requirement
//! ids it checks, and how a failing gate is refused and hinted.

use mdkg_coord_sqlite::entries;
use mdkg_coord_sqlite::ledger::NodeLink;
use mdkg_format::Code;
use mdkg_format::program::BIN;
use mdkg_graph::GraphError;

/// The `R<n>` ids in a node body's requirements, as P4's parser reads them,
/// so the gate and `req list` agree: retired items left out, and each id
/// once.
pub fn requirement_ids(body: &str) -> Vec<String> {
    requirement_keys(body).into_iter().map(|r| r.id).collect()
}

/// Pin each id to the terms in the very body the gate is judging.
/// Duplicate active ids stay in the gate with an empty digest, which
/// cannot match authored terms or be bound to a new verdict.
pub fn requirement_keys(body: &str) -> Vec<entries::RequirementKey> {
    let mut out: Vec<entries::RequirementKey> = Vec::new();
    for r in mdkg_graph::requirements::parse(body).requirements {
        if r.retired {
            continue;
        }
        if let Some(key) = out.iter_mut().find(|key| key.id == r.id) {
            key.digest.clear();
        } else {
            out.push(entries::RequirementKey {
                digest: r.digest(),
                id: r.id,
            });
        }
    }
    out
}

/// The close gate's severity threshold for rejected findings and fix checks.
/// `coordination.close.blocking_severity` in the committed config, one of
/// [`entries::close::BLOCKING_SEVERITIES`], default
/// [`entries::close::DEFAULT_BLOCKING_SEVERITY`]. Read from trusted graph
/// state when the gate runs, never from a message; `doctor` and `validate`
/// report a value it refuses.
pub fn blocking_severity(config: &serde_json::Value) -> Result<&'static str, GraphError> {
    match config.pointer("/coordination/close/blocking_severity") {
        None => Ok(entries::close::DEFAULT_BLOCKING_SEVERITY),
        Some(v) => v
            .as_str()
            .and_then(entries::close::blocking_severity_named)
            .ok_or_else(|| {
                GraphError::failure(
                    Code::ConfigInvalid,
                    "coordination.close.blocking_severity must be \"major\", \"minor\" or \"info\"",
                )
                .at(mdkg_graph::config::CONFIG_PATH, None)
            }),
    }
}

/// The failures no residual may accept: every one but a content failure
/// on paths outside the walk's own commits. A residual's reason text
/// never makes one acceptable.
pub fn refused(failures: &[entries::gate::GateFailure]) -> Vec<entries::gate::GateFailure> {
    failures.iter().filter(|f| !f.residual).cloned().collect()
}

/// `done` refused for a failing gate: `entry.gate_failed`, exit 5, naming
/// each failing condition and the entries it names (ids only, never their
/// text); `entry gate --json` gives the same failures as data.
pub fn gate_failed(
    node: &NodeLink,
    gate: &entries::gate::Gate,
    committed: Option<&str>,
) -> GraphError {
    let list: Vec<String> = gate
        .failures
        .iter()
        .map(|f| {
            if f.items.is_empty() {
                format!("condition {} {}", f.condition, f.reason)
            } else {
                format!(
                    "condition {} {} ({})",
                    f.condition,
                    f.reason,
                    f.items.join(", ")
                )
            }
        })
        .collect();
    let after = committed.map_or_else(String::new, |c| {
        format!(
            "; {} is committed but unsettled, which counts as not done",
            &c[..c.len().min(12)]
        )
    });
    let hint = gate
        .failures
        .first()
        .map_or_else(String::new, |f| format!("{}; ", f.hint));
    GraphError::conflict(
        Code::EntryGateFailed,
        format!("{}'s gate fails: {}{after}", node.id, list.join("; ")),
    )
    .with_hint(format!(
        "{hint}`{} entry gate {}` lists each failure; run `done` again once they're settled",
        BIN, node.id
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requirement_ids_come_from_the_section_outside_fences() {
        let body = "# Overview\n- R9: not here\n\n# Requirements\n\n- R1: The store shall keep it.\n- R2 (changes edd-x#R1): When x, y shall z.\n  - R5: nested, not an item\n- R3 (retired): gone\n```\n- R4: an example\n```\n## Requirements\n- R7: second section\n# Notes\n- R8: after\n";
        assert_eq!(requirement_ids(body), vec!["R1", "R2", "R7"]);
        // A duplicate id counts once, and a retired item never.
        let body = "# Requirements\n- R1: The store shall keep it.\n- R1: The store shall copy it.\n- R2 (retired): gone\n";
        assert_eq!(requirement_ids(body), vec!["R1"]);
    }

    /// When extraction is uncertain, the gate counts what the parser
    /// extracted and nothing more; the lint warns about the rest (warnings,
    /// never refusals).
    #[test]
    fn requirement_ids_on_uncertain_bodies_are_what_the_parser_extracted() {
        // An unclosed fence hides every item after it.
        let body = "# Requirements\n- R1: The store shall keep it.\n```\n- R2: The store shall copy it.\n- R3: The store shall sort it.\n";
        assert!(mdkg_graph::requirements::parse(body).uncertain());
        assert_eq!(requirement_ids(body), vec!["R1"]);
        // A malformed item is a bad line, not a requirement.
        let body =
            "# Requirements\n- R1: The store shall keep it.\n- R4 The store shall copy it.\n";
        assert!(mdkg_graph::requirements::parse(body).uncertain());
        assert_eq!(requirement_ids(body), vec!["R1"]);
    }
}
