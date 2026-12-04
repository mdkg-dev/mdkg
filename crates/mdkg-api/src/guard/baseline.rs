//! A baseline's rules and ownership, shared by the live check and the ratchet.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::Path;

use mdkg_format::{Code, NodeId, node::is_calendar_date};
use mdkg_git::source::SourceRepo;
use mdkg_graph::GraphError;
use toml_edit::{Array, DocumentMut, InlineTable, TableLike, Value};

use super::decision::{Approvals, Kind};
use super::size::{self, Sizes};
use super::{
    CONFIG, Check, Config, Violation, bad_baseline, deny, expectations, interim, invalid_baseline,
    layers, ratchet, scan, scripts,
};

/// One entry a baseline grows by against the base's, and its kind.
pub(super) struct Grown {
    kind: Kind,
    /// What grew, in HEAD's terms alone, so the entry reads the same
    /// against any base.
    entry: String,
    /// The message's words between the entry and the base commit.
    what: String,
}

impl Grown {
    fn count(entry: String) -> Self {
        Self {
            kind: Kind::Count,
            entry,
            what: "grows the baseline from".to_owned(),
        }
    }
}

pub(super) enum Rules {
    Sites(Sites),
    Modules(BTreeSet<String>),
    CliModules(BTreeMap<String, usize>),
    Budgets(ratchet::Budgets),
    Layers(layers::Policy),
    Sizes(Sizes),
    Scripts(BTreeSet<String>),
    /// The lints `clippy-lints` counts and reports.
    Lints(Vec<String>),
    Deny(deny::Policy),
    Interims(interim::Rows),
    Expectations(expectations::Rows),
}

pub(super) struct Baseline {
    pub(super) rules: Rules,
    lifetimes: BTreeMap<Entry, Lifetime>,
    // Each row's complete TOML except its path, by path. A removed row
    // pays for one move.
    move_keys: BTreeMap<String, String>,
}

impl Baseline {
    pub(super) fn template_owners(&self, rule: &str, ids: &BTreeSet<String>) -> Vec<Violation> {
        self.lifetimes
            .iter()
            .filter_map(|(entry, lifetime)| match lifetime {
                Lifetime::Dated { owner, .. } if ids.contains(owner) => Some(Violation {
                    rule: rule.to_owned(),
                    path: None,
                    line: None,
                    entry: Some(entry.to_string()),
                    message: format!(
                        "{entry}: owner {owner} still contains bundled task template placeholders"
                    ),
                }),
                _ => None,
            })
            .collect()
    }

    pub(super) fn has_owners(&self) -> bool {
        self.lifetimes
            .values()
            .any(|lifetime| matches!(lifetime, Lifetime::Dated { .. }))
    }

    pub(super) fn parse(
        check: Check,
        rel: &str,
        text: &str,
        today: Option<&str>,
        spawn: Option<(&str, &str)>,
    ) -> Result<(Self, Vec<Violation>), GraphError> {
        let name = check.baseline();
        let mut ownership = Ownership {
            today,
            name,
            expired: Vec::new(),
            lifetimes: BTreeMap::new(),
        };
        if matches!(
            check,
            Check::CliOpModules | Check::NotMoved | Check::NegativeKill | Check::TestHygiene
        ) {
            let mut entries = BTreeMap::new();
            for (entry, lifetime) in ratchet::list_rows(text) {
                let counted = check == Check::CliOpModules && entry.contains('#');
                let lifetime = list_lifetime(entry, lifetime, counted)
                    .map_err(|m| invalid_baseline(rel, m))?;
                let count = match lifetime.get("count") {
                    Some(value) => value
                        .as_integer()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            invalid_baseline(rel, format!("{entry} needs a positive count"))
                        })?,
                    None if counted && !ownership.historical() => {
                        return Err(invalid_baseline(
                            rel,
                            format!("{entry} needs a measured count"),
                        ));
                    }
                    None => 1,
                };
                if entries.insert(entry.to_owned(), count).is_some() {
                    return Err(invalid_baseline(rel, format!("{entry} is listed twice")));
                }
                ownership
                    .check(Entry::Row(entry.to_owned()), &lifetime)
                    .map_err(|message| invalid_baseline(rel, message))?;
            }
            let baseline = Self {
                rules: if check == Check::CliOpModules {
                    Rules::CliModules(entries)
                } else {
                    Rules::Modules(entries.into_keys().collect())
                },
                lifetimes: ownership.lifetimes,
                move_keys: BTreeMap::new(),
            };
            return Ok((baseline, ownership.expired));
        }

        let doc: DocumentMut = text
            .parse()
            .map_err(|_| invalid_baseline(rel, "invalid TOML".to_owned()))?;
        let mut move_keys = BTreeMap::new();
        let rules = match check {
            Check::Layers => Rules::Layers(
                layers::Policy::parse(&doc, &mut ownership)
                    .map_err(|message| invalid_baseline(rel, message))?,
            ),
            Check::GitSpawnBudgets => {
                let budgets = ratchet::budgets(name, &doc).map_err(|w| bad_baseline(rel, w))?;
                ownership.rows(rel, &doc, "budget", "command")?;
                Rules::Budgets(budgets)
            }
            Check::ClippyLints => Rules::Lints(
                lint_names(&doc)
                    .map_err(|message| invalid_baseline(rel, format!("{name}: {message}")))?,
            ),
            Check::Interim => Rules::Interims(
                interim::Rows::parse(&doc, &mut ownership)
                    .map_err(|message| invalid_baseline(rel, message))?,
            ),
            Check::ClippyExpect => {
                let mut rows = expectations::Rows::parse(&doc, &mut ownership)
                    .map_err(|message| invalid_baseline(rel, message))?;
                if let Some((path, text)) = spawn {
                    let doc = text
                        .parse::<DocumentMut>()
                        .map_err(|_| invalid_baseline(path, "invalid TOML".to_owned()))?;
                    rows.read_spawn(&doc, &mut ownership)
                        .map_err(|message| invalid_baseline(path, message))?;
                }
                Rules::Expectations(rows)
            }
            Check::DenyExceptions => Rules::Deny(
                deny::parse(&doc, &mut ownership)
                    .map_err(|message| invalid_baseline(rel, message))?,
            ),
            Check::FileSize => {
                let sizes = Sizes::parse(&doc)
                    .map_err(|message| invalid_baseline(rel, format!("{name}: {message}")))?;
                ownership.rows(rel, &doc, "oversized", "file")?;
                move_keys = rows_but_path(&doc, "oversized", "file");
                Rules::Sizes(sizes)
            }
            Check::ScriptFiles => Rules::Scripts(
                scripts::parse(&doc, &mut ownership)
                    .map_err(|message| invalid_baseline(rel, message))?,
            ),
            _ => {
                let allowed = ratchet::allowlist(name, &doc).map_err(|w| bad_baseline(rel, w))?;
                ownership.rows(rel, &doc, "site", "file")?;
                let marks = ratchet::reconcile_marks(name, &doc, &allowed, ownership.historical())
                    .map_err(|w| bad_baseline(rel, w))?;
                if check != Check::TimerAllowlist
                    && let Some(mark) = marks.first()
                {
                    return Err(invalid_baseline(
                        rel,
                        format!(
                            "{} marks a reconcile pass; only timer-allowlist.toml does",
                            mark.file
                        ),
                    ));
                }
                move_keys = rows_but_path(&doc, "site", "file");
                Rules::Sites(Sites { allowed, marks })
            }
        };
        let baseline = Self {
            rules,
            lifetimes: ownership.lifetimes,
            move_keys,
        };
        Ok((baseline, ownership.expired))
    }

    fn new(rules: Rules) -> Self {
        Self {
            rules,
            lifetimes: BTreeMap::new(),
            move_keys: BTreeMap::new(),
        }
    }

    fn growth(&self, base: &Self) -> Vec<Grown> {
        let mut removed: BTreeMap<&str, usize> = BTreeMap::new();
        for (path, key) in &base.move_keys {
            if !self.move_keys.contains_key(path) {
                *removed.entry(key).or_insert(0) += 1;
            }
        }
        // A row the base doesn't list is a move when it pays for a removed
        // row with every other field the same.
        let mut moved = |path: &str| {
            self.move_keys
                .get(path)
                .and_then(|key| removed.get_mut(key.as_str()))
                .filter(|n| **n > 0)
                .map(|n| *n -= 1)
                .is_some()
        };
        let mut grown = match (&self.rules, &base.rules) {
            (Rules::Sites(sites), Rules::Sites(earlier)) => {
                sites.growth(earlier, &mut moved, [&self.lifetimes, &base.lifetimes])
            }
            (Rules::Scripts(paths), Rules::Scripts(earlier)) => paths
                .difference(earlier)
                .cloned()
                .map(|entry| Grown {
                    kind: Kind::ScriptFiles,
                    entry,
                    what: "grows the baseline from".to_owned(),
                })
                .collect(),
            (rules, earlier) => rules
                .growth(earlier, &mut moved)
                .into_iter()
                .map(Grown::count)
                .collect(),
        };
        for (entry, lifetime) in &self.lifetimes {
            let Some(Lifetime::Dated { owner, expires }) = base.lifetimes.get(entry) else {
                continue;
            };
            let mut changed = |kind, entry: String, what: String| {
                grown.push(Grown { kind, entry, what });
            };
            match lifetime {
                Lifetime::Permanent => changed(
                    Kind::Expiry,
                    format!("{entry}: became permanent"),
                    format!("(was {owner}, expires {expires}) since"),
                ),
                Lifetime::Dated {
                    owner: next,
                    expires: until,
                } => {
                    if next != owner {
                        changed(
                            Kind::Owner,
                            format!("{entry}: owner changed to {next}"),
                            format!("(was {owner}) since"),
                        );
                    }
                    if until > expires {
                        changed(
                            Kind::Expiry,
                            format!("{entry}: expires extended to {until}"),
                            format!("(was {expires}) since"),
                        );
                    }
                }
            }
        }
        grown
    }
}

/// `clippy-lints.toml`'s `lints`: the lint names to count, each once.
/// Only names: the counts are reported, so nothing here is an allowance.
fn lint_names(doc: &DocumentMut) -> Result<Vec<String>, String> {
    if let Some((key, _)) = doc.iter().find(|(k, _)| *k != "lints") {
        return Err(format!(
            "has `{key}`; it takes only `lints`, a list of lint names"
        ));
    }
    let wrong = || "needs `lints`, a list of lint names".to_owned();
    let mut out = Vec::new();
    for v in doc
        .get("lints")
        .and_then(|v| v.as_array())
        .ok_or_else(wrong)?
    {
        let lint = v
            .as_str()
            .filter(|l| !l.trim().is_empty())
            .ok_or_else(wrong)?;
        if out.iter().any(|l| l == lint) {
            return Err(format!("lists {lint} twice"));
        }
        out.push(lint.to_owned());
    }
    Ok(out)
}

/// A list row's lifetime, the rest of its line after the entry: an inline
/// TOML table of `owner` and `expires`, or of `permanent`, and nothing
/// else. An empty rest is an empty table, which [`Ownership::check`]
/// refuses (outside history from before G0B).
fn list_lifetime(entry: &str, rest: &str, counted: bool) -> Result<InlineTable, String> {
    let wrong = || {
        format!(
            "{entry}: write its lifetime after it on its line, as \
             {{ owner = \"<task id>\", expires = YYYY-MM-DD }} or {{ permanent = \"<reason>\" }}"
        )
    };
    if rest.is_empty() {
        return Ok(InlineTable::new());
    }
    let doc: DocumentMut = format!("lifetime = {rest}").parse().map_err(|_| wrong())?;
    let table = doc
        .get("lifetime")
        .and_then(|v| v.as_inline_table())
        .filter(|_| doc.len() == 1)
        .ok_or_else(wrong)?;
    if let Some((key, _)) = table.iter().find(|(k, _)| {
        !(matches!(*k, "owner" | "expires" | "permanent") || counted && *k == "count")
    }) {
        return Err(format!(
            "{entry}: its lifetime has `{key}`; it takes only owner and expires, or permanent"
        ));
    }
    Ok(table.clone())
}

/// Each `[[table]]` row's other fields, normalized, by its `key` (a path).
fn rows_but_path(doc: &DocumentMut, table: &str, key: &str) -> BTreeMap<String, String> {
    doc.get(table)
        .and_then(|v| v.as_array_of_tables())
        .into_iter()
        .flatten()
        .map(|row| {
            let path = row[key].as_str().expect("validated row path");
            let mut fields = row.clone();
            fields.remove(key);
            let fields = normalized(Value::InlineTable(fields.into_inline_table()));
            (path.to_owned(), fields.to_string())
        })
        .collect()
}

/// Whether `--base` has ratcheted `check` since G0B: every check but those
/// added after it.
fn ratcheted_from_g0b(check: Check) -> bool {
    !matches!(
        check,
        Check::FileSize
            | Check::ClippyLints
            | Check::NotMoved
            | Check::NegativeKill
            | Check::TestHygiene
    )
}

impl Rules {
    fn empty(check: Check) -> Self {
        match check {
            Check::CliOpModules => Self::CliModules(BTreeMap::new()),
            Check::NotMoved | Check::NegativeKill | Check::TestHygiene => {
                Self::Modules(BTreeSet::new())
            }
            Check::DenyExceptions => Self::Deny(deny::Policy::default()),
            Check::GitSpawnBudgets => Self::Budgets(BTreeMap::new()),
            Check::Layers => Self::Layers(layers::Policy::default()),
            Check::FileSize => Self::Sizes(Sizes::default()),
            Check::ScriptFiles => Self::Scripts(BTreeSet::new()),
            Check::ClippyLints => Self::Lints(Vec::new()),
            Check::Interim => Self::Interims(interim::Rows::default()),
            Check::ClippyExpect => Self::Expectations(expectations::Rows::default()),
            _ => Self::Sites(Sites::default()),
        }
    }

    /// The entries `self` grows by against `base`, all of kind `count`.
    /// Sites, which can also split, are [`Sites::growth`]'s.
    fn growth(&self, base: &Self, moved: &mut dyn FnMut(&str) -> bool) -> Vec<String> {
        match (self, base) {
            (Self::Sizes(sizes), Self::Sizes(earlier)) => sizes.growth(earlier, moved),
            // Report-only: listing another lint to count allows nothing.
            (Self::Lints(_), Self::Lints(_)) => Vec::new(),
            (Self::Modules(modules), Self::Modules(earlier)) => {
                modules.difference(earlier).cloned().collect()
            }
            (Self::CliModules(current), Self::CliModules(earlier)) => current
                .iter()
                .filter(|(key, count)| earlier.get(*key).is_none_or(|old| *count > old))
                .map(|(key, _)| key.clone())
                .collect(),
            (Self::Budgets(commands), Self::Budgets(earlier)) => commands
                .iter()
                .filter(|&(command, ceiling)| earlier.get(command).is_none_or(|old| ceiling > old))
                .map(|(command, ceiling)| format!("{command} = {ceiling}"))
                .collect(),
            (Self::Layers(policy), Self::Layers(earlier)) => policy.growth(earlier),
            (Self::Deny(policy), Self::Deny(earlier)) => policy.growth(earlier),
            (Self::Interims(rows), Self::Interims(earlier)) => rows.growth(earlier),
            (Self::Expectations(rows), Self::Expectations(earlier)) => rows.growth(earlier),
            (Self::Sites(_), Self::Sites(_)) => unreachable!("sites grow through Sites::growth"),
            _ => unreachable!("baselines for the same check have the same kind"),
        }
    }
}

/// Normalize field values so comments, string quoting and table key order
/// do not change a row's identity. Preserve array order and TOML types.
pub(super) fn normalized(value: Value) -> Value {
    match value {
        Value::InlineTable(table) => {
            let fields: BTreeMap<_, _> =
                table.into_iter().map(|(k, v)| (k, normalized(v))).collect();
            Value::InlineTable(fields.into_iter().collect::<InlineTable>())
        }
        Value::Array(array) => Value::Array(array.into_iter().map(normalized).collect::<Array>()),
        Value::String(v) => v.into_value().into(),
        Value::Integer(v) => v.into_value().into(),
        Value::Float(v) => v.into_value().into(),
        Value::Boolean(v) => v.into_value().into(),
        Value::Datetime(v) => v.into_value().into(),
    }
}

#[derive(Default)]
pub(super) struct Sites {
    pub(super) allowed: ratchet::Allowlist,
    pub(super) marks: Vec<ratchet::Reconcile>,
}

impl Sites {
    /// The sites `self` grows by against `base`. A row moved whole, every
    /// field but its file the same, isn't growth. A site a row gains is a
    /// `split` when a row of the base gave up a site of the same function
    /// under the same lifetime (`lifetimes`, HEAD's and the base's, by
    /// row), which pays for it: the multiset of sites is unchanged. So is
    /// a reconcile mark that moves to another row. Any other gain is
    /// `count`, and so is a new mark.
    fn growth(
        &self,
        base: &Self,
        moved: &mut dyn FnMut(&str) -> bool,
        lifetimes: [&BTreeMap<Entry, Lifetime>; 2],
    ) -> Vec<Grown> {
        let lifetime = |side: usize, file: &str| lifetimes[side].get(&Entry::Row(file.to_owned()));
        let whole: BTreeSet<&str> = self
            .allowed
            .keys()
            .filter(|file| !base.allowed.contains_key(*file) && moved(file))
            .map(String::as_str)
            .collect();
        // The sites base rows give up, by function and lifetime: each
        // row's file and how many.
        let mut freed: BTreeMap<(&str, Option<&Lifetime>), Freed<'_>> = BTreeMap::new();
        for (file, counts) in &base.allowed {
            let now = self.allowed.get(file);
            for (function, &was) in counts {
                let left = now.and_then(|row| row.get(function)).copied().unwrap_or(0);
                if was > left {
                    freed
                        .entry((function, lifetime(1, file)))
                        .or_default()
                        .push((file, was - left));
                }
            }
        }
        // A row moved whole takes the sites of the row it replaces.
        for file in &whole {
            for (function, &n) in &self.allowed[*file] {
                if let Some(rows) = freed.get_mut(&(function.as_str(), lifetime(0, file))) {
                    take(rows, n);
                }
            }
        }
        let mut grown = Vec::new();
        for (file, counts) in &self.allowed {
            if whole.contains(file.as_str()) {
                continue;
            }
            let before = base.allowed.get(file);
            for (function, &count) in counts {
                let was = before.and_then(|row| row.get(function));
                if was.is_some_and(|&old| count <= old) {
                    continue;
                }
                let entry = format!("{file}: {function} = {count}");
                let gained = count - was.copied().unwrap_or(0);
                let rows = freed.get_mut(&(function.as_str(), lifetime(0, file)));
                match rows
                    .filter(|rows| gained > 0 && rows.iter().map(|r| r.1).sum::<usize>() >= gained)
                {
                    Some(rows) => grown.push(Grown {
                        kind: Kind::Split,
                        entry,
                        what: format!(
                            "moves sites from {} (a row split) since",
                            take(rows, gained).join(", ")
                        ),
                    }),
                    None => grown.push(Grown::count(entry)),
                }
            }
            if let Some(mark) = self.marks.iter().find(|m| &m.file == file)
                && !base.marks.contains(mark)
            {
                let entry = format!("{file}: reconcile {} for {}", mark.function, mark.service);
                // A service has one mark: the base's, on another row of the
                // same lifetime, moved.
                let from = base.marks.iter().find(|m| {
                    m.function == mark.function
                        && m.service == mark.service
                        && !self.marks.contains(m)
                        && lifetime(1, &m.file) == lifetime(0, file)
                });
                grown.push(match from {
                    Some(from) => Grown {
                        kind: Kind::Split,
                        entry,
                        what: format!("moves its mark from {} (a row split) since", from.file),
                    },
                    None => Grown::count(entry),
                });
            }
        }
        grown
    }
}

/// The rows that gave up sites of one function and lifetime: each row's
/// file and how many.
type Freed<'a> = Vec<(&'a str, usize)>;

/// Takes `n` sites from `rows`, oldest first, and names the rows they
/// came from.
fn take<'a>(rows: &mut Freed<'a>, mut n: usize) -> Vec<&'a str> {
    let mut from = Vec::new();
    while n > 0 && !rows.is_empty() {
        let used = n.min(rows[0].1);
        from.push(rows[0].0);
        rows[0].1 -= used;
        n -= used;
        if rows[0].1 == 0 {
            rows.remove(0);
        }
    }
    from
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Lifetime {
    Permanent,
    Dated { owner: String, expires: String },
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Entry {
    Row(String),
    Edge(String, String),
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Row(name) => f.write_str(name),
            Self::Edge(from, to) => write!(f, "{from} -> {to}"),
        }
    }
}

pub(super) struct Ownership<'a> {
    today: Option<&'a str>,
    name: &'a str,
    expired: Vec<Violation>,
    lifetimes: BTreeMap<Entry, Lifetime>,
}

impl Ownership<'_> {
    pub(super) fn historical(&self) -> bool {
        self.today.is_none()
    }

    fn rows(
        &mut self,
        rel: &str,
        doc: &DocumentMut,
        kind: &str,
        key: &str,
    ) -> Result<(), GraphError> {
        if let Some(rows) = doc.get(kind).and_then(|v| v.as_array_of_tables()) {
            for row in rows {
                // The structural parser already checked the identifying key.
                let entry = row.get(key).and_then(|v| v.as_str()).unwrap_or_default();
                self.check(Entry::Row(entry.to_owned()), row)
                    .map_err(|message| invalid_baseline(rel, message))?;
            }
        }
        Ok(())
    }

    pub(super) fn check(&mut self, entry: Entry, row: &dyn TableLike) -> Result<(), String> {
        let owner = row.get("owner");
        let expires = row.get("expires");
        if let Some(permanent) = row.get("permanent") {
            if permanent
                .as_str()
                .is_none_or(|reason| reason.trim().is_empty())
            {
                return Err(format!("{entry}: permanent needs a nonempty reason"));
            }
            if owner.is_some() || expires.is_some() {
                return Err(format!(
                    "{entry}: use either owner and expires or permanent"
                ));
            }
            self.lifetimes.insert(entry, Lifetime::Permanent);
            return Ok(());
        }
        // Before G0B, a row could carry a descriptive owner without a deadline.
        // Dated rows already present in those same revisions still constrain HEAD.
        if self.historical() && expires.is_none() {
            return Ok(());
        }
        let owner = owner
            .and_then(|v| v.as_str())
            .filter(|id| NodeId::parse(id).is_ok_and(|id| id.node_type() == "task"))
            .ok_or_else(|| {
                format!("{entry}: needs a full owner task id and expires, or permanent")
            })?;
        let date = expires
            .and_then(|v| v.as_datetime())
            .filter(|d| d.time.is_none())
            .and_then(|d| d.date.map(|date| date.to_string()))
            .filter(|date| is_calendar_date(date))
            .ok_or_else(|| format!("{entry}: needs an expires date (YYYY-MM-DD)"))?;
        if self.today.is_some_and(|today| date.as_str() < today) {
            self.expired.push(Violation {
                rule: self.name.to_owned(),
                path: None,
                line: None,
                entry: Some(entry.to_string()),
                message: format!("{entry} expired on {date} (owner {owner})"),
            });
        }
        self.lifetimes.insert(
            entry,
            Lifetime::Dated {
                owner: owner.to_owned(),
                expires: date,
            },
        );
        Ok(())
    }

    pub(super) fn inherit(&mut self, entry: Entry, source: &Entry) {
        if let Some(lifetime) = self.lifetimes.get(source).cloned() {
            self.lifetimes.insert(entry, lifetime);
        }
    }
}

/// `--base`: the base commit, and the growth the branch's own commits
/// since it approve (see `decision.rs`).
pub(super) struct Base {
    repo: SourceRepo,
    /// The base commit first, then each main commit the branch builds on
    /// ([`mdkg_git::history::OwnCommits::credited`]), with its guard.toml.
    /// Growth one of those already has passed guard on main, so it isn't
    /// the branch's.
    sides: Vec<(String, Config)>,
    approvals: Approvals,
    confined: bool,
    /// What the report says of the base.
    data: super::BaseData,
}

/// How `current` loosens the base's guard and which approval each change needs.
fn loosened(base: &Config, current: &Config, missing_script_baseline: bool) -> Vec<(Kind, String)> {
    let mut how: Vec<_> = base
        .checks
        .iter()
        .filter(|c| !current.checks.contains(c))
        .map(|check| {
            let kind = if *check == Check::ScriptFiles {
                Kind::ScriptFiles
            } else {
                Kind::Count
            };
            (kind, format!("{CONFIG} disabled {}", check.name()))
        })
        .collect();
    if missing_script_baseline && base.checks.contains(&Check::ScriptFiles) {
        let rel = current.baseline(Check::ScriptFiles);
        how.push((Kind::ScriptFiles, format!("removed {rel}")));
    }
    let packages_narrowed = match (&base.packages, &current.packages) {
        (Some(before), Some(after)) => before.iter().any(|path| !after.contains(path)),
        (None, None) => false,
        _ => true,
    };
    if packages_narrowed {
        how.push((
            Kind::Count,
            format!("{CONFIG}'s packages narrow or change the scan layout"),
        ));
    }
    let roots_narrowed = match (&base.scan_roots, &current.scan_roots) {
        (Some(before), Some(after)) => before.iter().any(|root| !after.contains(root)),
        (None, None) => false,
        _ => true,
    };
    if roots_narrowed {
        how.push((
            Kind::Count,
            format!("{CONFIG}'s scan_roots narrow or change the scan layout"),
        ));
    }
    for (key, head, base) in [
        ("tests", &current.tests, &base.tests),
        ("spawner", &current.spawner, &base.spawner),
    ] {
        let mut remaining: Vec<_> = base.iter().collect();
        for glob in head {
            let Some(index) = remaining.iter().position(|old| *old == glob) else {
                how.push((Kind::Count, format!("{CONFIG}'s {key} grows")));
                break;
            };
            remaining.swap_remove(index);
        }
    }
    how
}

impl Base {
    pub(super) fn open(
        top: &Path,
        revision: &str,
        current: &Config,
        confined: bool,
    ) -> Result<Self, GraphError> {
        let bad_revision = |message: String| {
            GraphError::usage(
                Code::UsageInvalidArguments,
                format!("--base {revision}: {message}"),
            )
        };
        let io_error = |e: io::Error| {
            if confined {
                bad_revision(format!(".git: {}", e.kind()))
            } else {
                bad_revision(e.to_string())
            }
        };
        let repo = if confined {
            SourceRepo::confined(top).map_err(io_error)?
        } else {
            SourceRepo::at_checkout_root(top).map_err(io_error)?
        };
        let commit = repo
            .resolve_commit(revision)
            .map_err(io_error)?
            .ok_or_else(|| bad_revision("names no commit".to_owned()))?;
        let head = repo
            .head_commit()
            .map_err(io_error)?
            .ok_or_else(|| bad_revision("HEAD names no commit".to_owned()))?;
        let main_ref = repo.code_main_ref().map_err(io_error)?;
        let main = repo.ref_commit(&main_ref).map_err(io_error)?;
        let own = repo
            .own_commits(&commit, &head, main.as_deref())
            .map_err(io_error)?
            .ok_or_else(|| {
                bad_revision(
                    "the repository has grafts or replace refs, so its history can't be read \
                     in process"
                        .to_owned(),
                )
            })?;
        let approvals = Approvals::of(own.commits.iter().map(|(_, message)| message.as_slice()));
        let data = super::BaseData {
            commit: commit.clone(),
            main_ref,
            main,
            approving: own
                .commits
                .iter()
                .filter(|(_, message)| Approvals::of([message.as_slice()]) != Approvals::default())
                .map(|(id, _)| id.clone())
                .collect(),
            approved: approvals.names(),
            credited: own.credited.clone(),
        };
        let mut sides = Vec::new();
        for commit in std::iter::once(commit).chain(own.credited) {
            let text = read_optional(&repo, &commit, CONFIG, confined)?;
            let text = match text.as_deref() {
                Some(text) => text,
                // A repository adopting just script-files starts with no
                // allowances even when it has never run guard before.
                None if current.checks == [Check::ScriptFiles] => {
                    "baselines = \"guard\"\nchecks = []\n"
                }
                None => return Err(missing_baseline(&commit, CONFIG)),
            };
            let config =
                Config::parse(text).map_err(|e| super::private_error(confined, CONFIG, e))?;
            sides.push((commit, config));
        }
        let missing_script_baseline = current.checks.contains(&Check::ScriptFiles)
            && super::repository_file(top, Path::new(&current.baseline(Check::ScriptFiles)))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
        // A loosening is the branch's when no credited commit has it.
        let mut own_loosening = loosened(&sides[0].1, current, missing_script_baseline);
        for (_, merged) in &sides[1..] {
            let there = loosened(merged, current, missing_script_baseline);
            own_loosening.retain(|how| there.contains(how));
        }
        if let Some((kind, how)) = own_loosening
            .into_iter()
            .find(|(kind, _)| !approvals.approves(*kind))
        {
            return Err(super::invalid(format!(
                "{how} from --base {revision} {}",
                kind.missing()
            )));
        }
        Ok(Self {
            repo,
            sides,
            approvals,
            confined,
            data,
        })
    }

    /// What the report says of the base: its commit, the main ref, the
    /// commits whose lines approve and what, and the credited commits.
    pub(super) fn data(&self) -> &super::BaseData {
        &self.data
    }

    pub(super) fn source(&self) -> &SourceRepo {
        &self.repo
    }

    /// What `current` (HEAD's baseline of `check`) grows against the
    /// base's, less what a merged tip already has, unless the branch's
    /// lines approve its kind.
    pub(super) fn growth(
        &self,
        check: Check,
        current: &Baseline,
    ) -> Result<Vec<Violation>, GraphError> {
        let mut grown = self.growth_at(0, check, current)?;
        for side in 1..self.sides.len() {
            if grown.is_empty() {
                break;
            }
            let there: BTreeSet<String> = self
                .growth_at(side, check, current)?
                .into_iter()
                .map(|grown| grown.entry)
                .collect();
            grown.retain(|grown| there.contains(&grown.entry));
        }
        let commit = &self.sides[0].0;
        Ok(grown
            .into_iter()
            .filter(|grown| !self.approvals.approves(grown.kind))
            .map(|Grown { kind, entry, what }| Violation {
                rule: check.baseline().to_owned(),
                path: None,
                line: None,
                message: format!("{entry} {what} {commit} {}", kind.missing()),
                entry: Some(entry),
            })
            .collect())
    }

    /// What `current` grows against side `side`'s baseline of `check`. A
    /// check the side knows but doesn't enable compares against an empty
    /// baseline, so re-enabling it grows by every entry, except
    /// `not-moved` at a base from before T2 ([`Self::pre_t2_not_moved`]),
    /// which compares against its list. Only a check new to the side
    /// starts free, its first baseline its starting state: one added after
    /// G0B whose baseline file the side doesn't have.
    fn growth_at(
        &self,
        side: usize,
        check: Check,
        current: &Baseline,
    ) -> Result<Vec<Grown>, GraphError> {
        let config = &self.sides[side].1;
        let rel = config.baseline(check);
        let before = if config.checks.contains(&check) {
            self.baseline_at(side, check, &rel)?.0
        } else if let Some(listed) = self.pre_t2_not_moved(side, check, &rel)? {
            listed
        } else if ratcheted_from_g0b(check) || self.blob(side, &rel)?.is_some() {
            Baseline::new(Rules::empty(check))
        } else {
            return Ok(Vec::new());
        };
        Ok(current.growth(&before))
    }

    /// Side `side`'s not-moved list when `check` is `not-moved`, the side
    /// doesn't enable it, and no row of the list carries a lifetime: the
    /// shape before T2, when the op registry's test alone held the list
    /// to shrink. Such a base compares against its list. A disabled base
    /// whose rows carry lifetimes (one that turned the check off after T2)
    /// gets None, and compares against an empty list like any check
    /// re-enabled (root D1, T2 review 2 F4).
    fn pre_t2_not_moved(
        &self,
        side: usize,
        check: Check,
        rel: &str,
    ) -> Result<Option<Baseline>, GraphError> {
        if check != Check::NotMoved {
            return Ok(None);
        }
        let Some(text) = self.blob(side, rel)? else {
            return Ok(None);
        };
        let listed = Baseline::parse(check, rel, &text, None, None)
            .map_err(|e| super::private_error(self.confined, rel, e))?
            .0;
        Ok(listed.lifetimes.is_empty().then_some(listed))
    }

    /// The listed oversized files (`sizes`) that grow against the base
    /// commit and against every merged tip, unless the branch approves
    /// `count` growth. `files` are HEAD's sources.
    pub(super) fn sizes_grown(
        &self,
        name: &str,
        sizes: &Sizes,
        files: &size::Files<'_>,
    ) -> Result<Vec<Violation>, GraphError> {
        if self.approvals.approves(Kind::Count) {
            return Ok(Vec::new());
        }
        let mut grown = self.sizes_grown_at(0, name, sizes, files)?;
        for side in 1..self.sides.len() {
            if grown.is_empty() {
                break;
            }
            let there: BTreeSet<Option<String>> = self
                .sizes_grown_at(side, name, sizes, files)?
                .into_iter()
                .map(|grown| grown.entry)
                .collect();
            grown.retain(|grown| there.contains(&grown.entry));
        }
        Ok(grown)
    }

    /// The listed oversized files that grow against side `side`. A
    /// listed file the side doesn't have must be a rename of a file the
    /// side listed and HEAD doesn't ([`size::renamed`]), and is compared
    /// with it; otherwise it's a new file, held to the limit.
    fn sizes_grown_at(
        &self,
        side: usize,
        name: &str,
        sizes: &Sizes,
        files: &size::Files<'_>,
    ) -> Result<Vec<Violation>, GraphError> {
        let (commit, config) = &self.sides[side];
        let mut grown = Vec::new();
        let rel = config.baseline(Check::FileSize);
        let mut listed = BTreeMap::new();
        if config.checks.contains(&Check::FileSize)
            && let Rules::Sizes(earlier) = self.baseline_at(side, Check::FileSize, &rel)?.0.rules
        {
            listed = earlier.files;
        }
        let mut dropped: Vec<&String> = listed
            .keys()
            .filter(|file| !sizes.files.contains_key(*file))
            .collect();
        for (file, ceiling) in &sizes.files {
            let Some(code) = files.get(file) else {
                continue;
            };
            let at = |message: String| Violation {
                rule: name.to_owned(),
                path: Some(file.clone()),
                line: None,
                entry: Some(format!("{file} = {ceiling}")),
                message,
            };
            let new = size::code_lines(code);
            let (from, before) = match self.code_at(side, file)? {
                Some(before) => (file.clone(), before),
                None => {
                    let mut source = None;
                    for (i, old) in dropped.iter().enumerate() {
                        if let Some(before) = self.code_at(side, old)?
                            && size::renamed(&before, code)
                        {
                            source = Some((i, before));
                            break;
                        }
                    }
                    let Some((i, before)) = source else {
                        grown.push(at(format!(
                            "{file} isn't at {commit} and renames no file its {rel} listed: a new \
                             file is held to the limit {}, so split it",
                            sizes.limit
                        )));
                        continue;
                    };
                    (dropped.swap_remove(i).clone(), before)
                }
            };
            let old = size::code_lines(&before);
            if new > old {
                grown.push(at(format!(
                    "{file} grows from {old} to {new} lines of code since {commit} ({from} there) \
                     {}: an oversized file doesn't grow, so split it",
                    Kind::Count.missing()
                )));
            }
        }
        Ok(grown)
    }

    /// Side `side`'s source file at `rel`, masked and stripped of test
    /// items as the size check reads it, or None when it has none.
    fn code_at(&self, side: usize, rel: &str) -> Result<Option<Vec<u8>>, GraphError> {
        Ok(self
            .blob(side, rel)?
            .map(|text| scan::strip_tests(&scan::mask(&text)).0))
    }

    /// Side `side`'s file at `rel`, as text, or None when it has none.
    fn blob(&self, side: usize, rel: &str) -> Result<Option<String>, GraphError> {
        // An oversized source file, or a baseline, is far below this.
        const MAX_BYTES: u64 = 16 * 1024 * 1024;
        let commit = &self.sides[side].0;
        let bytes = self
            .repo
            .read_regular_file(commit, rel, MAX_BYTES)
            .map_err(|e| {
                let why = if self.confined {
                    e.kind().to_string()
                } else {
                    e.to_string()
                };
                GraphError::failure(
                    Code::IoReadFailed,
                    format!("{commit}:{rel} can't be read: {why}"),
                )
            })?;
        Ok(bytes.map(|b| String::from_utf8_lossy(&b).into_owned()))
    }

    fn baseline_at(
        &self,
        side: usize,
        check: Check,
        rel: &str,
    ) -> Result<(Baseline, Vec<Violation>), GraphError> {
        let (commit, config) = &self.sides[side];
        let text = read(&self.repo, commit, rel, self.confined)?;
        let spawn = if check == Check::ClippyExpect {
            let path = config.baseline(Check::SpawnAllowlist);
            let text = read(&self.repo, commit, &path, self.confined)?;
            Some((path, text))
        } else {
            None
        };
        Baseline::parse(
            check,
            rel,
            &text,
            None,
            spawn
                .as_ref()
                .map(|(path, text)| (path.as_str(), text.as_str())),
        )
        .map_err(|error| super::private_error(self.confined, rel, error))
    }
}

fn read(repo: &SourceRepo, commit: &str, rel: &str, confined: bool) -> Result<String, GraphError> {
    read_optional(repo, commit, rel, confined)?.ok_or_else(|| missing_baseline(commit, rel))
}

fn missing_baseline(commit: &str, rel: &str) -> GraphError {
    invalid_baseline(rel, format!("{commit}:{rel}: missing regular file"))
}

fn read_optional(
    repo: &SourceRepo,
    commit: &str,
    rel: &str,
    confined: bool,
) -> Result<Option<String>, GraphError> {
    // Baselines are small text files. Bound the size of historical objects.
    const MAX_BYTES: u64 = 1024 * 1024;
    let invalid = |message| invalid_baseline(rel, format!("{commit}:{rel}: {message}"));
    repo.read_regular_file(commit, rel, MAX_BYTES)
        .map_err(|e| {
            invalid(if confined {
                e.kind().to_string()
            } else {
                e.to_string()
            })
        })?
        .map(String::from_utf8)
        .transpose()
        .map_err(|e| invalid(e.to_string()))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::*;

    #[test]
    fn cli_api_counts_only_grow_when_the_same_api_gains_sites() {
        let policy = |count| {
            let row = format!(
                "crates/mdkg-cli/src/run.rs#launcher/watch::prepare() {{ count = {count}, permanent = \"fixture\" }}"
            );
            Baseline::parse(
                Check::CliOpModules,
                "guard/cli-op-modules.txt",
                &row,
                Some("2026-12-02"),
                None,
            )
            .unwrap()
            .0
        };
        assert!(policy(1).growth(&policy(2)).is_empty());
        assert_eq!(policy(2).growth(&policy(1)).len(), 1);
    }

    #[test]
    fn expiry_date_boundary_rejects_past_dates_and_accepts_today() {
        let text = concat!(
            "[[site]]\n",
            "file = \"crates/example/src/lib.rs\"\n",
            "functions = { run = 1 }\n",
            "reason = \"boundary test\"\n",
            "owner = \"task-01a1e576-4087-7187-aac0-ca880d61fc79\"\n",
            "expires = 2026-12-10\n",
        );
        let (_, on_day) = Baseline::parse(
            Check::SpawnAllowlist,
            "guard/spawn-allowlist.toml",
            text,
            Some("2026-12-10"),
            None,
        )
        .expect("parse on expiry date");
        assert!(on_day.is_empty(), "date == today must pass: {on_day:?}");

        let (_, day_after) = Baseline::parse(
            Check::SpawnAllowlist,
            "guard/spawn-allowlist.toml",
            text,
            Some("2026-12-11"),
            None,
        )
        .expect("parse after expiry date");
        assert_eq!(day_after.len(), 1, "date < today must fail: {day_after:?}");
        assert!(
            day_after[0].message.contains("expired on 2026-12-10"),
            "{day_after:?}"
        );
    }

    #[test]
    fn repository_baselines_have_zero_rows_expiring_on_2026_12_11() {
        let top = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .expect("workspace root");
        let config = Config::load(top).expect("guard.toml");
        let spawn_rel = config.baseline(Check::SpawnAllowlist);
        let spawn_text = fs::read_to_string(top.join(&spawn_rel)).expect("spawn-allowlist.toml");
        for &check in &config.checks {
            let rel = config.baseline(check);
            let text = fs::read_to_string(top.join(&rel)).expect("baseline");
            let spawn =
                (check == Check::ClippyExpect).then_some((spawn_rel.as_str(), spawn_text.as_str()));
            let (_, expired) =
                Baseline::parse(check, &rel, &text, Some("2026-12-11"), spawn).expect("parse");
            assert!(
                expired.is_empty(),
                "{rel} still has rows expiring before 2026-12-11: {expired:?}"
            );
        }
    }
}
