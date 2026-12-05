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

/// One entry as `list` and `show` print it (A27, "Fields"): the names and
/// values [`Entry::to_json`] gives, typed. Each context key is present
/// only when the entry holds it. A stored value that doesn't read back
/// as its type here byte for byte stays in `other` as stored, so the
/// output never loses or changes one. Such a value prints under its own
/// key and doesn't fit that key's schema; no current writer stores one,
/// and the sample-ledger test in tests/entry.rs fails on a new one.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct EntryRecord {
    /// The node's id.
    pub node: String,
    /// `Q1`, `D2`, `F3`, `I4`, `V5`, `R6`: kind letter and number.
    pub id: String,
    /// `question`, `decision`, `finding`, `issue`, `review` or `req`.
    pub kind: String,
    pub state: String,
    pub severity: Option<String>,
    pub slot: Option<String>,
    pub blocking: bool,
    pub title: String,
    pub text: Option<String>,
    /// Who opened it, when, and the message and turn it came in.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Stamp")]
    pub opened: Option<Stamp>,
    /// A finding's place.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "EntryAnchor")]
    pub anchor: Option<EntryAnchor>,
    /// The requirement ids it is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub requirement: Option<Vec<String>>,
    /// The actor a question was asked of.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub asked_of: Option<String>,
    /// The entries it was opened from (`<node>#<id>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub refs: Option<Vec<String>>,
    /// A review round's range.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "EntryRange")]
    pub range: Option<EntryRange>,
    /// A review round's reviewers.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub reviewers: Option<Vec<String>>,
    /// The reviewers that completed a round, in order.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Completion>")]
    pub completed: Option<Vec<Completion>>,
    /// The review request's message id that opened a round.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub request: Option<String>,
    /// The ref a round anchored on, or null for one that didn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchored: Option<Option<String>>,
    /// A question's answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Answer")]
    pub answer: Option<Answer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub answered_by: Option<Vec<String>>,
    /// A finding's latest fix.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Fix")]
    pub fix: Option<Fix>,
    /// Every fix commit declared, across reopens.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub fix_commits: Option<Vec<String>>,
    /// Every actor that recorded a fix.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub fixers: Option<Vec<String>>,
    /// Fix commits a later fix superseded.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub superseded_commits: Option<Vec<String>>,
    /// A verified finding's or a met requirement's verification.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Verified")]
    pub verified: Option<Verified>,
    /// A finding's, or an unmet requirement's, latest attestation by one
    /// who may fix it, that every fix commit is in its head `sha` (K6,
    /// K6c): never a verify, nor a requirement met.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Attested")]
    pub attested: Option<Attested>,
    /// A finding its fixer recorded by attesting its fix (ATTESTUNREC):
    /// one a review reported that no one recorded, opened by the attester,
    /// never by a reviewer.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Recorded")]
    pub recorded: Option<Recorded>,
    /// A requirement verdict relayed by an outside-turn coordinator.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ReviewReceipt")]
    pub review_receipt: Option<ReviewReceipt>,
    /// A duplicate finding's original (`<node>#<id>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub duplicate_of: Option<String>,
    /// The decision that superseded this one (`<node>#<id>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub superseded_by: Option<String>,
    /// A proposed decision's ids that it supersedes once accepted.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub supersedes: Option<Vec<String>>,
    /// A decision's evidence, in the order given.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Evidence>")]
    pub evidence: Option<Vec<Evidence>>,
    /// A moved entry's copy (`<node>#<id>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub moved_to: Option<String>,
    /// A residual's waiver of a verified finding.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Waives")]
    pub waives: Option<Waives>,
    /// A requirement's graph folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub graph_folder: Option<String>,
    /// Each person's ruling the node's coordinator recorded on their
    /// behalf (`--for`, `--ruling`), oldest first: the op, the person,
    /// their words and the recorder. A later ruling never replaces one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<Delegated>")]
    pub delegated: Option<Vec<Delegated>>,
    /// A verify round's mark (`--verify`, VELOCITY1119): it judges only
    /// the commits after `after`, the head of `round`, the node's newest
    /// closed round when it opened, and the round cap doesn't count it.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "VerifyMark")]
    pub verify: Option<VerifyMark>,
    /// A person's decision's typed override (`override: round_cap`): it
    /// lifts that policy once on the node.
    #[serde(rename = "override", skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub override_of: Option<String>,
    /// Reserved in the ledger's records; no op writes it yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notified: Option<Value>,
    /// Any other key the entry holds, as stored.
    #[serde(flatten)]
    pub other: Map<String, Value>,
    /// When it was opened (Unix ms); 0 for a body requirement no verdict
    /// has recorded yet.
    pub opened_ms: u64,
    /// When it last changed (Unix ms); 0 as for `opened_ms`.
    pub updated_ms: u64,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Stamp {
    pub by: String,
    pub at: u64,
    pub message: Option<String>,
    pub turn: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EntryAnchor {
    pub path: String,
    pub line: Option<u64>,
}

/// One item of a decision's evidence.
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    /// A commit, by its full SHA.
    Commit { sha: String },
    /// A repository place.
    Anchor { path: String, line: Option<u64> },
    /// An http(s) URL.
    Url { url: String },
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EntryRange {
    pub base: String,
    pub sha: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Completion {
    pub reviewer: String,
    pub by: String,
    /// `clean` or `findings`.
    pub verdict: String,
    pub at: u64,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Answer {
    pub by: String,
    pub at: u64,
    pub message: Option<String>,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Fix {
    pub sha: String,
    pub commits: Vec<String>,
    pub by: String,
    pub at: u64,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReviewReceipt {
    pub round: String,
    pub reviewer: String,
    pub recorded_by: String,
    pub message: String,
    pub sha: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Verified {
    pub sha: String,
    pub by: String,
    pub at: u64,
    /// A finding's: the round it was verified in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    pub review: Option<String>,
    /// A finding's: the fix commits the verify covered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub fix_commits: Option<Vec<String>>,
    /// A finding's: the paths they changed, or those its fix declared
    /// for each, when the verifier confirmed a scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub fix_paths: Option<Vec<String>>,
    /// A finding's, when its verifier confirmed a scope
    /// (`confirm_fix_paths`): the paths it adds past `fix_paths`, whose
    /// later edit re-flags the finding as theirs does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub watch_paths: Option<Vec<String>>,
}

/// A finding's or a requirement's attestation ([`EntryRecord::attested`]).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Attested {
    /// The head the attester says holds every fix commit.
    pub sha: String,
    /// A requirement's fix commits, as the attestation names them (K6c);
    /// a finding's are its `fix_commits`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Vec<String>")]
    pub commits: Option<Vec<String>>,
    pub by: String,
    pub at: u64,
    pub message: Option<String>,
    pub turn: Option<String>,
}

/// How a finding was recorded other than by a reviewer's `add`
/// ([`EntryRecord::recorded`]).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Recorded {
    /// `attest`: by its fixer's attestation.
    pub via: String,
    /// The closed review round whose head its fix commits came after.
    pub round: String,
    /// The person's or coordinator's `confirm` that a review reported it:
    /// until then its attestation settles nothing and covers nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Stamp")]
    pub confirmed: Option<Stamp>,
}

/// A person's ruling recorded for them ([`EntryRecord::delegated`]).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Delegated {
    /// The op it recorded: `decide`, `residual`, or `req <state>`.
    pub op: String,
    /// The person whose ruling it is, `human:<name>`.
    #[serde(rename = "for")]
    pub person: String,
    /// The person's words.
    pub ruling: String,
    /// The coordinator that recorded it.
    pub recorded_by: String,
    pub at: u64,
    /// Whether the ruling opened the entry, which then counts as the
    /// person's own (a round cap override); otherwise it moved it.
    pub opened: bool,
}

impl Delegated {
    /// `for human:<name> (recorded by <actor>)`, as `list` and `show`
    /// print it.
    pub fn line(&self) -> String {
        format!("for {} (recorded by {})", self.person, self.recorded_by)
    }
}

/// A verify round's mark ([`EntryRecord::verify`]).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VerifyMark {
    /// The head of the newest closed round when it opened: it judges only
    /// the commits after it.
    pub after: String,
    /// That round (`V<n>`).
    pub round: String,
}

impl VerifyMark {
    /// `verify after <sha12> (<round>)`, as `list` prints it.
    pub fn line(&self) -> String {
        format!(
            "verify after {} ({})",
            &self.after[..self.after.len().min(12)],
            self.round
        )
    }
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Waives {
    pub entry: String,
    pub verified: String,
    pub head: String,
    pub base: String,
}

/// One transition in an entry's history ([`entries::Event::to_json`]).
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EntryEvent {
    /// The ledger event's seq: the change marker.
    pub seq: u64,
    pub op: String,
    pub from: Option<String>,
    pub to: String,
    pub by: String,
    pub at_ms: u64,
    pub sha: Option<String>,
    pub message: Option<String>,
    pub turn: Option<String>,
    pub note: Option<String>,
}

impl From<&Entry> for EntryRecord {
    fn from(e: &Entry) -> Self {
        let mut other = e.data.clone();
        // The columns' names: `node` is in every entry's data, and no
        // writer stores the others, which would print twice beside the
        // columns (Terra's review of bfc039d0, nit).
        for column in COLUMNS {
            other.shift_remove(*column);
        }
        let columns = Columns {
            node: e.node.id.clone(),
            id: e.id.clone(),
            kind: e.kind.as_str().to_string(),
            state: e.state.clone(),
            severity: e.severity.clone(),
            slot: e.slot.clone(),
            blocking: e.blocking,
            title: e.title.clone(),
            text: e.text.clone(),
            opened_ms: e.opened_ms,
            updated_ms: e.updated_ms,
        };
        EntryRecord::of(columns, other)
    }
}

/// An [`EntryRecord`] as its JSON reads, which is how it was built: its
/// columns, then each context key typed only where it reads back as the
/// stored value, the rest kept in `other` as stored ([`EntryRecord::of`]).
/// So a record decodes and encodes back to the same bytes, an unanchored
/// round's `"anchored": null` and a stored value that fits no type
/// (a string `anchor`) included.
impl<'de> Deserialize<'de> for EntryRecord {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let mut other = Map::<String, Value>::deserialize(d)?;
        let mut columns = Map::new();
        for column in COLUMNS {
            if let Some(v) = other.shift_remove(*column) {
                columns.insert((*column).to_string(), v);
            }
        }
        let columns = Columns::deserialize(Value::Object(columns)).map_err(D::Error::custom)?;
        Ok(EntryRecord::of(columns, other))
    }
}

/// An entry's columns, as [`EntryRecord`] prints them.
#[derive(Deserialize)]
struct Columns {
    node: String,
    id: String,
    kind: String,
    state: String,
    severity: Option<String>,
    slot: Option<String>,
    blocking: bool,
    title: String,
    text: Option<String>,
    opened_ms: u64,
    updated_ms: u64,
}

impl EntryRecord {
    /// The record of an entry's `columns` and the rest of its stored
    /// keys: each context key typed when it reads back exactly as stored
    /// ([`take`]), the others left in `other`.
    fn of(c: Columns, mut other: Map<String, Value>) -> Self {
        let rest = &mut other;
        EntryRecord {
            node: c.node,
            id: c.id,
            kind: c.kind,
            state: c.state,
            severity: c.severity,
            slot: c.slot,
            blocking: c.blocking,
            title: c.title,
            text: c.text,
            opened: take(rest, "opened"),
            anchor: take(rest, "anchor"),
            requirement: take(rest, "requirement"),
            asked_of: take(rest, "asked_of"),
            refs: take(rest, "refs"),
            range: take(rest, "range"),
            reviewers: take(rest, "reviewers"),
            completed: take(rest, "completed"),
            request: take(rest, "request"),
            anchored: take(rest, "anchored"),
            answer: take(rest, "answer"),
            answered_by: take(rest, "answered_by"),
            fix: take(rest, "fix"),
            fix_commits: take(rest, "fix_commits"),
            fixers: take(rest, "fixers"),
            superseded_commits: take(rest, "superseded_commits"),
            verified: take(rest, "verified"),
            attested: take(rest, "attested"),
            recorded: take(rest, "recorded"),
            review_receipt: take(rest, "review_receipt"),
            duplicate_of: take(rest, "duplicate_of"),
            superseded_by: take(rest, "superseded_by"),
            supersedes: take(rest, "supersedes"),
            evidence: take(rest, "evidence"),
            moved_to: take(rest, "moved_to"),
            waives: take(rest, "waives"),
            graph_folder: take(rest, "graph_folder"),
            delegated: take(rest, "delegated"),
            verify: take(rest, "verify"),
            override_of: take(rest, "override"),
            notified: take(rest, "notified"),
            other,
            opened_ms: c.opened_ms,
            updated_ms: c.updated_ms,
        }
    }
}

/// The keys [`EntryRecord`] prints from the entry's columns.
const COLUMNS: &[&str] = &[
    "node",
    "id",
    "kind",
    "state",
    "severity",
    "slot",
    "blocking",
    "title",
    "text",
    "opened_ms",
    "updated_ms",
];

/// `key`'s value as `T`, taken out of `rest`, when it reads back as
/// exactly the stored value; otherwise it stays in `rest`.
fn take<T: Serialize + DeserializeOwned>(rest: &mut Map<String, Value>, key: &str) -> Option<T> {
    let stored = rest.get(key)?;
    let typed = T::deserialize(stored).ok()?;
    if serde_json::to_value(&typed).ok().as_ref() != Some(stored) {
        return None;
    }
    rest.shift_remove(key);
    Some(typed)
}

impl From<&entries::Event> for EntryEvent {
    fn from(e: &entries::Event) -> Self {
        EntryEvent {
            seq: e.seq,
            op: e.op.clone(),
            from: e.from.clone(),
            to: e.to.clone(),
            by: e.by.clone(),
            at_ms: e.at_ms,
            sha: e.sha.clone(),
            message: e.message.clone(),
            turn: e.turn.clone(),
            note: e.note.clone(),
        }
    }
}

/// `review rounds`: a node's review rounds as the round cap counts them
/// (`review.rounds`, P2CAP), the same answer `entry.round_cap` gives.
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
    /// The task's landings (GATELAND R1), each `{merge, first, side}`:
    /// the merge that brought one of its closed rounds' heads into `at`,
    /// its first parent and the parent that brought the head in. A
    /// `not_covered` failure from the landing check names its uncovered
    /// commits in its data (`uncovered`: `{commit, why, paths}`, with
    /// `note` when `paths` is empty, `why` one of `residue`, `resolution`,
    /// `main_unattributed`, `linear_landing` and `fast_forward`). A reviewed
    /// head a fast-forward landed has no landing here: its walk's main base
    /// bounds it instead (GATELINEAR D1).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub landings: Vec<Value>,
    /// The fixed findings an attestation settled for `fixes_unverified`
    /// (K6), then the unmet requirements it settled for
    /// `requirements_open` (K6c), each `{entry, by, sha, commits:
    /// [{commit, by: "main", tip}]}`: attested and landed in a main tip,
    /// neither verified nor met.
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

/// `entry landing`'s answer (GATELAND R1): the task's landing check at
/// `at`, the one the close gate's condition 2 runs.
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
    /// `residue` (R2), `resolution` (R3), `main_unattributed` (R4),
    /// `linear_landing` (R1: a fast-forward no walk anchored on main
    /// bounds) or `fast_forward` (D1: a commit after a reviewed head a
    /// fast-forward landed).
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
            "node": "task-01a1878e-3e6f-710b-9d01-68d002aed3e3",
            "opened": {"by": "rev", "at": 5, "message": null, "turn": null},
            "anchor": "src/lib.rs:3",
            "fix": {"sha": "abc", "commits": [], "by": "wrk", "at": 6, "extra": 1},
            "verified": {"sha": "abc", "by": "rev", "at": 7, "review": null},
            "anchored": null,
            "legacy": {"kept": true},
            "state": "shadowed",
        });
        let e = Entry {
            node: NodeLink::of("task-01a1878e-3e6f-710b-9d01-68d002aed3e3").expect("node"),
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
        // The CLI decodes the record from that JSON (TYPEDDERIVES review 1
        // F1, F2): the unanchored round's null, the string anchor and the
        // values that fit no type come back as they were, byte for byte.
        let decoded: EntryRecord = serde_json::from_str(&printed).expect("decode");
        assert!(decoded.anchored == Some(None) && decoded.anchor.is_none());
        assert_eq!(serde_json::to_string(&decoded).expect("json"), printed);
    }

    /// An op's result as its registry handler answers it (the JSON every
    /// interface gets) decodes back for the CLI's text, whether the
    /// fields it skips when empty are there or not (P2ENTRIES review 1
    /// F1: the CLI's entry writes print what the handler answers).
    #[test]
    fn an_op_result_decodes_from_the_handler_s_json() {
        let full = UpdateData {
            node: "task-01a1878e-3e6f-710b-9d01-68d002aed3e3".into(),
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
            "node": "task-01a1878e-3e6f-710b-9d01-68d002aed3e3",
            "results": [{"line": 1, "ok": true, "changed": []}]
        }))
        .expect("a result without its skipped fields decodes");
        assert!(bare.results[0].unverified.is_empty() && bare.results[0].code.is_none());
    }
}
