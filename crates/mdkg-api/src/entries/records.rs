//! What the entry ops answer: the records `entry list`, `show`, `gate`
//! and the ledger writes return, as every interface prints them.

use mdkg_coord_sqlite::entries::{self, Entry, landing};
use mdkg_graph::GraphError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// An op's or a list's output. It also decodes from the JSON the
/// operation's registry handler answers, so an interface that runs the
/// handler can print it as text.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateData {
    pub node: String,
    /// Per op line (`entry update`), or the one op: what it changed, or
    /// why it was refused (a code, never the line's content). For a
    /// request of one op object, a refusal's message and hint are also in
    /// the envelope's diagnostics.
    pub results: Vec<OpResult>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OpResult {
    pub line: usize,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub changed: Vec<ChangedOut>,
    /// For an `add` that repeats an open finding: that finding. For an
    /// op that repeats a person's ruling (their own, or recorded for them
    /// with `for`: same node, kind, title and person), the decision or
    /// issue it already opened, and nothing changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub existing: Option<String>,
    /// For a `review.complete` that closed its round clean: each fixed
    /// finding on the node it didn't verify, with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified: Vec<UnverifiedOut>,
    /// The refusal in full (its message and hint): a one-op command's
    /// refusal, or for an `entry update` of one op object a diagnostic
    /// in the envelope; never printed per line.
    #[serde(skip)]
    #[schemars(skip)]
    pub refusal: Option<GraphError>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChangedOut {
    pub entry: String,
    pub op: String,
    pub from: Option<String>,
    pub to: String,
}

/// A fixed finding a clean round didn't verify.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnverifiedOut {
    /// The finding: `<node>#F1`.
    pub entry: String,
    /// Why, as a code: `entry.not_covered` when no fix commit it declared
    /// is in the round's range, else the code `entry verify` refuses with.
    pub code: String,
    /// Why, in words.
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListData {
    pub node: String,
    pub entries: Vec<EntryRecord>,
    /// The latest recorded completion reason, present only in unfiltered lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub done_reason: Option<String>,
    pub input_required: Vec<String>,
    pub decisions_in_force: Vec<String>,
}

/// What `entry list` prints: one node's list (one node named), or a list
/// per node (several named, none, or `--all`).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ListOutput {
    One(ListData),
    Many(ListManyData),
}

/// Each node's list, read from the store at once. With `--all`, every
/// node the ledger has entries for, by node id; with nodes named, in the
/// order named. A node with no entry that matches the filters is listed
/// only when it was named.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListManyData {
    pub nodes: Vec<ListData>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ShowData {
    pub entry: EntryRecord,
    /// Its transitions, oldest first.
    pub history: Vec<EntryEvent>,
}

mod view;
pub use view::*;

/// `review rounds`: a node's review rounds as the round cap counts them
/// (`review.rounds`), the same answer `entry.round_cap` gives.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct RoundsData {
    pub node: String,
    /// Its code rounds: not abandoned, withdrawn, on a graph range, or a
    /// verify round. An expired or unanswered round counts.
    pub rounds: usize,
    /// Its verify rounds, which the cap doesn't count.
    pub verify: usize,
    /// Persons' overrides of the cap on it, each lifting it by one.
    pub overrides: usize,
    /// The graph's cap (`coordination.reviews.round_cap`, default 2).
    pub cap: usize,
    /// The code rounds it takes: `cap` plus `overrides`.
    pub allowed: usize,
    /// Whether another code round opens now (`rounds` < `allowed`).
    pub opens: bool,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateData {
    pub node: String,
    /// The commit the gate was judged at.
    pub at: String,
    /// The head `--at` named, when the gate was judged instead at the
    /// merge that brought it into HEAD's history (`at`), as `done --at`
    /// judges it; absent when `at` is the head itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub ok: bool,
    /// `S`: the node's highest ledger event seq when it was read.
    pub upto: u64,
    pub failures: Vec<Value>,
    pub warnings: Vec<Value>,
    /// The task's landings, each `{merge, first, side}`: the merge that
    /// brought one of its closed rounds' heads into `at`, its first parent
    /// and the parent that brought the head in. A `not_covered` failure from
    /// the landing check names its uncovered commits in its data
    /// (`uncovered`: `{commit, why, paths}`, with `note` when `paths` is
    /// empty, `why` one of `residue`, `resolution`, `main_unattributed`,
    /// `linear_landing` and `fast_forward`). A reviewed head a fast-forward
    /// landed has no landing here: its walk's main base bounds it instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landings: Vec<Value>,
    /// The fixed findings an attestation settled for `fixes_unverified`, then
    /// the unmet requirements it settled for `requirements_open`, each
    /// `{entry, by, sha, commits: [{commit, by: "main", tip}]}`: attested and
    /// landed in a main tip, neither verified nor met.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attested: Vec<Value>,
    /// The gated node's final round by ancestry, identified by its ledger
    /// id in `rounds` (for example `V2`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_round: Option<String>,
    /// The rounds used to choose the final head, walk a reviewed range,
    /// locate a landing or cover its commits. Each round appears once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rounds: Vec<GateRound>,
    /// The landed wave receipts used to locate a landing inside a
    /// wrapper merge or cover a commit. Each receipt appears once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<GateReceipt>,
    /// Preflight evidence only, bound to this node, at, upto and final_round.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    // Only the scalar kernel request opts in. Neither CLI command can
    // request it, so their generated output schemas stay unchanged.
    #[schemars(skip)]
    pub pending_wave: Option<PendingWave>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PendingWave {
    pub lane: String,
    pub base: String,
    /// The findings round at the final head. Same-head reviews can make
    /// this differ from the ordinary gate's final_round.
    pub round: String,
    pub fixes: Vec<PendingFix>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PendingFix {
    pub entry: String,
    pub blocking: bool,
    pub commits: Vec<String>,
}

impl GateData {
    /// Builds [`GateData`] from a core [`entries::gate::Gate`], shared by
    /// scalar `entry.gate` and batched `entry.gate_many`.
    pub fn of(node: String, at: String, head: Option<String>, gate: entries::gate::Gate) -> Self {
        Self {
            node,
            at,
            head,
            ok: gate.ok(),
            pending_wave: None,
            upto: gate.upto,
            failures: gate
                .failures
                .iter()
                .map(entries::gate::GateFailure::to_json)
                .collect(),
            warnings: gate
                .warnings
                .iter()
                .map(entries::gate::GateFailure::to_json)
                .collect(),
            landings: gate.landings,
            attested: gate.attested,
            final_round: gate.final_round,
            rounds: gate.rounds.into_iter().map(Into::into).collect(),
            receipts: gate
                .receipts
                .into_iter()
                .map(|r| GateReceipt {
                    wave: r.wave,
                    seq: r.seq,
                    base: r.base,
                    head: r.head,
                    verdict: GateReceiptVerdict::Landed,
                })
                .collect(),
        }
    }
}

/// `entry gate-many`'s answer: one read-only snapshot across multiple tasks,
/// with the store-wide `entry_events` watermark (`upto`) and each task's
/// [`GateData`] in request order.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateManyData {
    /// The resolved base commit evaluated (explicit `--at` or checkout HEAD).
    pub at: String,
    /// Store-wide `MAX(seq)` from `entry_events` in the read snapshot (`0`
    /// when no coordinator store or entry events exist yet).
    pub upto: u64,
    pub gates: Vec<GateData>,
}

/// `entry landing-order`'s answer: one read-only snapshot of landing checks
/// across multiple tasks, with the store-wide `entry_events` watermark
/// (`upto`) and each task's [`LandingData`] in request order.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LandingOrderData {
    /// The resolved commit evaluated (explicit `--at` or checkout HEAD).
    pub at: String,
    /// Store-wide `MAX(seq)` from `entry_events` in the read snapshot (`0`
    /// when no coordinator store or entry events exist yet).
    pub upto: u64,
    pub landings: Vec<LandingData>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateRound {
    pub node: String,
    pub round: String,
    /// The review request's mail seq, or null if the request is missing.
    pub seq: Option<u64>,
    /// The start of the range actually reviewed (the `after` head of a
    /// verify round).
    pub base: String,
    pub head: String,
    /// The combined verdict of the reviewers, or null if unavailable.
    pub verdict: Option<GateRoundVerdict>,
}

impl From<entries::gate::ReviewEvidence> for GateRound {
    fn from(r: entries::gate::ReviewEvidence) -> Self {
        Self {
            node: r.node.id,
            round: r.round,
            seq: r.seq,
            base: r.base,
            head: r.head,
            verdict: r.verdict.map(|v| match v {
                entries::Verdict::Clean => GateRoundVerdict::Clean,
                entries::Verdict::Findings => GateRoundVerdict::Findings,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateRoundVerdict {
    Clean,
    Findings,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GateReceipt {
    pub wave: String,
    /// The wave receipt's log seq.
    pub seq: u64,
    pub base: String,
    pub head: String,
    pub verdict: GateReceiptVerdict,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateReceiptVerdict {
    Landed,
}

/// `entry landing`'s answer: the task's landing check at `at`, the one the
/// close gate's condition 2 runs.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LandingData {
    pub node: String,
    /// The commit the check was judged at.
    pub at: String,
    /// Whether a closed review round's head is in `at`'s history; with
    /// none there is nothing to judge, and the lists are empty.
    pub reviewed: bool,
    /// No commit is uncovered.
    pub ok: bool,
    /// The merges that brought the task's closed round heads into `at`.
    pub landings: Vec<LandingRecord>,
    /// What no cover holds, each with the reason and its paths.
    pub uncovered: Vec<UncoveredRecord>,
}

/// One landing: the merge that brought a closed round's head into `at`,
/// its first parent and the parent that brought the head in.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LandingRecord {
    pub merge: String,
    pub first: String,
    pub side: String,
}

/// One uncovered commit.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UncoveredRecord {
    pub commit: String,
    /// `residue`, `resolution`, `main_unattributed`, `linear_landing` (a
    /// fast-forward that no review walk anchored on main bounds) or
    /// `fast_forward` (a commit after a reviewed head that a fast-forward
    /// landed).
    pub why: String,
    pub paths: Vec<String>,
    /// Why `paths` is empty, when it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl LandingData {
    pub fn of(node: String, at: String, found: Option<&landing::LandingResidue>) -> Self {
        Self {
            node,
            at,
            reviewed: found.is_some(),
            ok: found.is_none_or(|f| f.uncovered.is_empty()),
            landings: found
                .into_iter()
                .flat_map(|f| &f.landings)
                .map(|l| LandingRecord {
                    merge: l.merge.clone(),
                    first: l.first.clone(),
                    side: l.side.clone(),
                })
                .collect(),
            uncovered: found
                .into_iter()
                .flat_map(|f| &f.uncovered)
                .map(|u| UncoveredRecord {
                    commit: u.commit.clone(),
                    why: u.why.as_str().to_string(),
                    paths: u.paths.clone(),
                    note: u.note.as_ref().map(landing::Note::text),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdkg_coord_sqlite::entries::Kind;
    use mdkg_coord_sqlite::ledger::NodeLink;
    use serde_json::json;

    /// A stored value that doesn't read back as its type byte for byte,
    /// and a key the record doesn't name, print as stored.
    #[test]
    fn an_entry_record_keeps_values_its_types_dont_fit() {
        let data = json!({
            "node": "task-0192f3a4-0000-7000-8000-00000000c104",
            "opened": {"by": "rev", "at": 5, "message": null, "turn": null},
            "anchor": "src/lib.rs:3",
            "fix": {"sha": "abc", "commits": [], "by": "wrk", "at": 6, "extra": 1},
            "verified": {"sha": "abc", "by": "rev", "at": 7, "review": null},
            "anchored": null,
            "legacy": {"kept": true},
            "state": "shadowed",
        });
        let e = Entry {
            node: NodeLink::of("task-0192f3a4-0000-7000-8000-00000000c104").expect("node"),
            id: "F1".into(),
            kind: Kind::Finding,
            state: "fixed".into(),
            severity: Some("major".into()),
            slot: None,
            blocking: false,
            title: "Off by one".into(),
            text: None,
            data: data.as_object().expect("data").clone(),
            opened_ms: 5,
            updated_ms: 6,
        };
        let record = EntryRecord::from(&e);
        assert!(record.opened.is_some() && record.anchored == Some(None));
        assert!(record.anchor.is_none() && record.fix.is_none() && record.verified.is_none());
        assert_eq!(
            record.other.keys().collect::<Vec<_>>(),
            ["anchor", "fix", "verified", "legacy"]
        );
        let printed = serde_json::to_string(&record).expect("json");
        assert_eq!(printed.matches("\"state\"").count(), 1, "{printed}");
        let mut expected = e.to_json();
        expected["state"] = json!("fixed");
        assert_eq!(serde_json::to_value(&record).expect("json"), expected);
        // The CLI decodes the record from that JSON: the unanchored round's
        // null, the string anchor and the values that fit no type come back
        // as they were, byte for byte.
        let decoded: EntryRecord = serde_json::from_str(&printed).expect("decode");
        assert!(decoded.anchored == Some(None) && decoded.anchor.is_none());
        assert_eq!(serde_json::to_string(&decoded).expect("json"), printed);
    }

    /// An op's result as its registry handler answers it (the JSON every
    /// interface gets) decodes back for the CLI's text, whether the fields it
    /// skips when empty are there or not (the CLI's entry writes print what
    /// the handler answers).
    #[test]
    fn an_op_result_decodes_from_the_handler_s_json() {
        let full = UpdateData {
            node: "task-0192f3a4-0000-7000-8000-00000000c104".into(),
            results: vec![OpResult {
                line: 1,
                ok: false,
                code: Some("entry.bad_op".into()),
                changed: vec![ChangedOut {
                    entry: "F1".into(),
                    op: "fix".into(),
                    from: Some("open".into()),
                    to: "fixed".into(),
                }],
                existing: Some("F2".into()),
                unverified: vec![UnverifiedOut {
                    entry: "task#F3".into(),
                    code: "entry.not_covered".into(),
                    reason: "no fix in range".into(),
                }],
                refusal: None,
            }],
        };
        let back: UpdateData =
            serde_json::from_value(serde_json::to_value(&full).expect("encode")).expect("decode");
        let r = &back.results[0];
        assert_eq!(r.code.as_deref(), Some("entry.bad_op"));
        assert_eq!(r.existing.as_deref(), Some("F2"));
        assert_eq!(r.changed[0].to, "fixed");
        assert_eq!(r.unverified[0].code, "entry.not_covered");
        let bare: UpdateData = serde_json::from_value(json!({
            "node": "task-0192f3a4-0000-7000-8000-00000000c104",
            "results": [{"line": 1, "ok": true, "changed": []}]
        }))
        .expect("a result without its skipped fields decodes");
        assert!(bare.results[0].unverified.is_empty() && bare.results[0].code.is_none());
    }
}
