//! Typed projection of ledger entries and events.
use super::*;

/// One entry as `list` and `show` print it: the names and values of its
/// fields, typed. Each context key is present only when the entry holds
/// it. A stored value that doesn't read back as its type here byte for
/// byte stays in `other` as stored, so the output never loses or changes
/// one. Such a value prints under its own key and doesn't fit that key's
/// schema; no current writer stores one, and the sample-ledger test in
/// tests/entry.rs fails on a new one.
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
    /// who may fix it, that every fix commit is in its head `sha`: never a
    /// verify, nor a requirement met.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Attested")]
    pub attested: Option<Attested>,
    /// A finding its fixer recorded by attesting its fix: one a review
    /// reported that no one recorded, opened by the attester, never by a
    /// reviewer.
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
    /// A verify round's mark (`--verify`): it judges only the commits after
    /// `after`, the head of `round`, the node's newest closed round when it
    /// opened, and the round cap doesn't count it.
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
    /// A requirement's fix commits, as the attestation names them; a
    /// finding's are its `fix_commits`.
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
        let mut other: Map<String, Value> = e
            .public_data()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        // The columns' names: `node` is in every entry's data, and no writer
        // stores the others, which would print twice beside the columns.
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
