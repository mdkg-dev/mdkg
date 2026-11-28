//! Wave receipts: the kernel's record that a wave landed on main, the
//! close gate's evidence for the commits a wave made itself
//! (WAVERCPTREQ, from WAVECOVER's review 1 F1).
//!
//! - A receipt names a wave, the main commit it started from (`base`), the
//!   head main took from it (`head`), and any commits it vouches for that
//!   aren't on the wave's own line (`commits`: a wave's fix made on a lane
//!   branch).
//! - It holds commit `c` when `head` holds `c`, `base` doesn't, and `c` is
//!   on `head`'s first-parent line (the wave branch's own commits: its
//!   merges, regeneration and fixes; never a commit a candidate's merge
//!   brought in) or among its `commits` ([`Receipt::holds`]). The gate
//!   takes a receipt only while a main tip holds its `head`, judged when it
//!   reads it: a receipt for a wave that never landed covers nothing.
//! - Only a coordinator records one: a person outside a turn, or an agent
//!   other agents report to (`reports_to`), neither a worker nor a
//!   reviewer, outside a turn. The close gate's landing check reads every
//!   landed receipt ([`all_receipts`]): a landing merge, or a first-parent
//!   commit after a landing, that one holds is the wave's (GATELAND R3,
//!   R4), whatever its message says.
//! - Every write appends one `wave.receipt` record in the same
//!   transaction. A wave has one range: recording it again with the same
//!   range adds the commits not yet listed (or changes nothing), and with
//!   another range is refused.
//! - The table is created by the first receipt (`CREATE TABLE IF NOT
//!   EXISTS`), with no store schema change: a store with none reads as no
//!   receipts, so a gate there covers no commit by a wave.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Map, Value, json};

use crate::entries::{Class, EntryError, Env};
use crate::store::Store;

/// The record kind of every receipt write.
pub const RECORDED: &str = "wave.receipt";

/// The op name a refusal names.
const OP: &str = "main.wave";

/// The most commits one receipt lists.
pub const MAX_COMMITS: usize = 1000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS wave_receipts (
    wave TEXT PRIMARY KEY,
    base TEXT NOT NULL,
    head TEXT NOT NULL,
    commits TEXT NOT NULL,
    actor TEXT NOT NULL,
    seq INTEGER NOT NULL
);
";

/// One wave's receipt, as the store holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub wave: String,
    /// The main commit the wave started from, full.
    pub base: String,
    /// The head main took from the wave, full.
    pub head: String,
    /// The commits off the wave's own line it vouches for, full.
    pub commits: Vec<String>,
    /// Who recorded it last, and that record's log seq.
    pub actor: String,
    pub seq: u64,
    /// When that record was made: its log record's `ts` (RFC 3339, UTC).
    pub recorded_at: String,
}

impl Receipt {
    /// Whether this receipt holds commit `c` (full): `head` holds it,
    /// `base` doesn't, and it's on `head`'s first-parent line or among the
    /// receipt's `commits`. Ancestry and the line are read through `env`.
    pub fn holds(&self, c: &str, env: &dyn Env) -> Result<bool, EntryError> {
        if !env.contains(c, &self.head)? || env.contains(c, &self.base)? {
            return Ok(false);
        }
        Ok(self.commits.iter().any(|x| x.eq_ignore_ascii_case(c))
            || env.on_first_parent_line(c, &self.head)?)
    }
}

/// A receipt to record ([`Store::record_wave_receipt`]).
#[derive(Debug, Clone)]
pub struct WaveWrite<'a> {
    pub wave: &'a str,
    pub base: &'a str,
    pub head: &'a str,
    pub commits: &'a [String],
    pub actor: &'a str,
    /// The actor's class before its definitions are read, as a ledger
    /// change carries it.
    pub class: Class,
}

/// What a write did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaveRecorded {
    /// The receipt as it stands now.
    pub receipt: Receipt,
    /// Whether this write changed it (a new receipt, or commits added).
    pub changed: bool,
}

/// Whether `name` is a wave name: one word of ASCII letters, digits, `.`,
/// `_` and `-`, as the wave runners name their branches, at most 100
/// bytes.
pub fn is_wave_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn has_table(conn: &Connection) -> Result<bool, EntryError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'wave_receipts'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(crate::store::StoreError::from)?
        .is_some())
}

/// The receipt recorded under exactly `wave`, if any; none in a store
/// that has recorded no receipt. One key lookup, its record's time read
/// by the log's key in the same statement.
pub fn receipt(conn: &Connection, wave: &str) -> Result<Option<Receipt>, EntryError> {
    if !has_table(conn)? {
        return Ok(None);
    }
    type Row = (String, String, String, String, String, i64, Option<String>);
    let row: Option<Row> = conn
        .query_row(
            "SELECT w.wave, w.base, w.head, w.commits, w.actor, w.seq,
                    json_extract(l.record, '$.ts')
             FROM wave_receipts w LEFT JOIN log l ON l.seq = w.seq
             WHERE w.wave = ?1",
            [wave],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(crate::store::StoreError::from)?;
    let Some((wave, base, head, commits, actor, seq, recorded_at)) = row else {
        return Ok(None);
    };
    let commits: Vec<String> = serde_json::from_str(&commits)?;
    Ok(Some(Receipt {
        wave,
        base,
        head,
        commits,
        actor,
        seq: u64::try_from(seq).unwrap_or_default(),
        recorded_at: recorded_at.unwrap_or_default(),
    }))
}

/// Every recorded receipt, by wave name: what the close gate's landing
/// check reads ([`crate::entries`], GATELAND R3 and R4), once per gate.
/// None in a store that has recorded no receipt.
pub fn all_receipts(conn: &Connection) -> Result<Vec<Receipt>, EntryError> {
    if !has_table(conn)? {
        return Ok(Vec::new());
    }
    let mut stmt = conn
        .prepare("SELECT wave FROM wave_receipts ORDER BY wave")
        .map_err(crate::store::StoreError::from)?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(crate::store::StoreError::from)?
        .collect::<Result<_, _>>()
        .map_err(crate::store::StoreError::from)?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        if let Some(r) = receipt(conn, &name)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// The graph class may record a wave outside a turn.
pub fn recording_class(class: Class, has_subordinates: bool) -> bool {
    match class {
        Class::Person => true,
        Class::Worker | Class::Reviewer => false,
        Class::Coordinator | Class::Other => has_subordinates,
    }
}

fn bad(why: impl Into<String>) -> EntryError {
    EntryError::BadOp(why.into())
}

/// A receipt preview. Its sequence is known only if it already exists
/// unchanged. A later write rechecks admission and the current receipt.
#[derive(Debug)]
pub enum WavePlan {
    Unchanged(Receipt),
    Write {
        base: String,
        head: String,
        commits: Vec<String>,
    },
}

struct Range {
    base: String,
    head: String,
    listed: BTreeSet<String>,
}

impl Range {
    fn check(w: &WaveWrite<'_>, env: &dyn Env) -> Result<Self, EntryError> {
        if !is_wave_name(w.wave) {
            return Err(bad(
                "wave: one word of letters, digits, `.`, `_` and `-`, at most 100 bytes",
            ));
        }
        if w.commits.len() > MAX_COMMITS {
            return Err(bad(format!("commits: at most {MAX_COMMITS}")));
        }
        let base = env.commit(w.base)?.to_ascii_lowercase();
        let head = env.commit(w.head)?.to_ascii_lowercase();
        if base == head || !env.contains(&base, &head)? {
            return Err(bad(
                "base: the wave's head must hold its base and be another commit",
            ));
        }
        let mut listed = BTreeSet::new();
        for c in w.commits {
            let c = env.commit(c)?.to_ascii_lowercase();
            if !env.contains(&c, &head)? || env.contains(&c, &base)? {
                return Err(bad(format!(
                    "commits: {c} isn't in the wave's range {base}..{head}"
                )));
            }
            listed.insert(c);
        }
        Ok(Self { base, head, listed })
    }

    fn plan(
        self,
        conn: Option<&Connection>,
        w: &WaveWrite<'_>,
        env: &dyn Env,
    ) -> Result<WavePlan, EntryError> {
        let Self { base, head, listed } = self;
        let (class, subordinates) = env.definitions(w.actor)?.unwrap_or((w.class, Vec::new()));
        if !recording_class(class, !subordinates.is_empty()) || env.in_turn(w.actor)? {
            return Err(EntryError::NotAllowed {
                class,
                op: OP.into(),
            });
        }
        let before = match conn {
            Some(conn) => receipt(conn, w.wave)?,
            None => None,
        };
        let mut commits: BTreeSet<String> = BTreeSet::new();
        if let Some(r) = before {
            if r.base != base || r.head != head {
                return Err(bad(format!(
                    "wave: {} already has a receipt for {}..{}; a wave has one range",
                    w.wave, r.base, r.head
                )));
            }
            commits.extend(r.commits.iter().cloned());
            if listed.is_subset(&commits) {
                return Ok(WavePlan::Unchanged(r));
            }
        }
        commits.extend(listed);
        if commits.len() > MAX_COMMITS {
            return Err(bad(format!("commits: at most {MAX_COMMITS}")));
        }
        Ok(WavePlan::Write {
            base,
            head,
            commits: commits.into_iter().collect(),
        })
    }
}

/// Validate and preview a wave against an optional read-only store. A
/// repository without a store has no previous receipt.
pub fn plan_wave_receipt(
    store: Option<&Store>,
    w: &WaveWrite<'_>,
    env: &dyn Env,
) -> Result<WavePlan, EntryError> {
    Range::check(w, env)?.plan(store.map(|store| &store.conn), w, env)
}

impl Store {
    /// Records wave `w.wave`'s receipt, once a coordinator ([`recording_class`])
    /// asks: `base` and `head` name commits, `head` holds `base` and isn't
    /// it, and each of `commits` is in `base..head`. Recording a wave
    /// again with the same range adds the commits not yet listed; another
    /// range is refused. Writes the row and its `wave.receipt` record in
    /// one transaction.
    pub fn record_wave_receipt(
        &mut self,
        w: &WaveWrite<'_>,
        env: &dyn Env,
    ) -> Result<WaveRecorded, EntryError> {
        let range = Range::check(w, env)?;
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::wake::attribute(&tx);
        let (base, head, commits) = match range.plan(Some(&tx), w, env)? {
            WavePlan::Unchanged(receipt) => {
                return Ok(WaveRecorded {
                    receipt,
                    changed: false,
                });
            }
            WavePlan::Write {
                base,
                head,
                commits,
            } => (base, head, commits),
        };
        tx.execute_batch(SCHEMA)
            .map_err(crate::store::StoreError::from)?;
        let body = json!({
            "wave": w.wave,
            "base": base,
            "head": head,
            "commits": commits,
        });
        let Value::Object(body) = body else {
            unreachable!("a JSON object literal")
        };
        let (seq, _) = crate::log::append(
            &tx,
            w.actor,
            RECORDED,
            vec![format!("wave:{}", w.wave)],
            body as Map<String, Value>,
        )?;
        let sql_seq = i64::try_from(seq).map_err(|_| bad("seq out of range"))?;
        tx.execute(
            "INSERT INTO wave_receipts (wave, base, head, commits, actor, seq)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (wave) DO UPDATE SET commits = excluded.commits,
                 actor = excluded.actor, seq = excluded.seq",
            params![
                w.wave,
                base,
                head,
                serde_json::to_string(&commits)?,
                w.actor,
                sql_seq
            ],
        )
        .map_err(crate::store::StoreError::from)?;
        // The receipt as stored, its record's time included.
        let receipt = receipt(&tx, w.wave)?.ok_or_else(|| bad("the receipt just written"))?;
        tx.commit().map_err(crate::store::StoreError::from)?;
        Ok(WaveRecorded {
            receipt,
            changed: true,
        })
    }

    /// The receipt recorded under exactly `wave` ([`receipt`]): a read,
    /// so a read-only store answers it, and none when the store has
    /// recorded no receipt.
    pub fn wave_receipt(&self, wave: &str) -> Result<Option<Receipt>, EntryError> {
        receipt(&self.conn, wave)
    }
}
