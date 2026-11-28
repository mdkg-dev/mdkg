//! One parity probe: a primitive's answer for one repository and one
//! argument set, beside the answer of the git command it replaces.
//!
//! A probe passes on one of three outcomes:
//!
//! - the same answer as git;
//! - the same refusal class (an error where git exits with a fatal code;
//!   absence where git answers "none");
//! - a declared fallback to git: the probe said the primitive runs git (or
//!   leaves it to its caller) for this repository and these arguments, and
//!   the thread's child counter ([`mdkg_git::children::spawned_here`]) shows
//!   it did, or it answered "git must".
//!
//! A probe that said the primitive answers in process fails when it runs
//! git, so dropping a fallback and adding a silent one both fail.
//!
//! A probe that fails on main today is a known gap ([`super::gaps::GAPS`]):
//! it must keep failing until its owning fix lands, and the fix removes its
//! row. A gap row that passes, or that no probe reaches, fails the harness.

use std::collections::BTreeSet;
use std::fmt;
use std::io;

use super::corpus::Repo;
use super::gaps::{Differs, live};

/// What one side answered.
#[derive(Clone, PartialEq, Eq)]
pub enum Outcome {
    /// An answer, rendered the same way for both sides.
    Value(String),
    /// "None": the ref, object, key or path isn't there.
    Absent,
    /// A refusal: git's fatal exit, the primitive's error.
    Refused(String),
}

impl Outcome {
    /// The class two outcomes are compared by: a refusal's text is git's or
    /// the primitive's own, so only the class counts.
    fn same_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Refused(_), Self::Refused(_)) => true,
            _ => self == other,
        }
    }

    pub fn from_result<T>(r: io::Result<T>, render: impl FnOnce(T) -> Outcome) -> Self {
        match r {
            Ok(v) => render(v),
            Err(e) => Self::Refused(e.to_string()),
        }
    }

    pub fn opt(v: Option<String>) -> Self {
        v.map_or(Self::Absent, Self::Value)
    }
}

/// `bytes` as text, losslessly: valid UTF-8 as it is with each backslash
/// doubled, every other byte as `\xNN`. Two byte strings render alike only
/// when they're equal, so a byte a lossy decoding would replace (`e9`
/// against U+FFFD's `ef bf bd`) still differs. Every comparison renders
/// bytes through this (the `lossy` self-test).
pub fn lossless(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.utf8_chunks() {
        out.push_str(&chunk.valid().replace('\\', "\\\\"));
        for b in chunk.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

impl fmt::Debug for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MAX: usize = 160;
        match self {
            Self::Value(v) if v.len() > MAX => {
                let cut = (0..=MAX)
                    .rev()
                    .find(|i| v.is_char_boundary(*i))
                    .unwrap_or(0);
                write!(f, "Value({:?}...)", &v[..cut])
            }
            Self::Value(v) => write!(f, "Value({v:?})"),
            Self::Absent => write!(f, "Absent"),
            Self::Refused(why) => {
                let why = why.lines().next().unwrap_or_default();
                let cut = (0..=why.len().min(80))
                    .rev()
                    .find(|i| why.is_char_boundary(*i))
                    .unwrap_or(0);
                write!(f, "Refused({:?})", &why[..cut])
            }
        }
    }
}

/// Where the primitive is declared to answer, for one probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// In process: no git child.
    InProcess,
    /// git: it runs git itself, or answers "git must" for its caller.
    Fallback,
    /// Either path, for a repository that isn't ordinary
    /// ([`Repo::ordinary`]: bare, or one git refuses), where a primitive may
    /// refuse it in process or leave it to git. An ordinary repository's
    /// probe may not declare it.
    Either,
}

/// What the primitive did.
#[derive(Debug)]
pub struct Observed {
    /// `None`: it answered "git must" (the caller runs git).
    pub outcome: Option<Outcome>,
    /// Whether it started a child process.
    pub ran_git: bool,
    /// The fixture runner intercepted a launch attempt.
    pub blocked_git: bool,
}

/// Runs `f` and notes whether it started a child on this thread.
pub fn observe(f: impl FnOnce() -> Option<Outcome>) -> Observed {
    let attempts = || mdkg_git::children::starts(mdkg_git::children::Kind::Git).attempts;
    let before = attempts();
    let blocked_before = mdkg_git::children::fixture_blocked_git();
    let outcome = f();
    Observed {
        outcome,
        ran_git: attempts() > before,
        blocked_git: mdkg_git::children::fixture_blocked_git() > blocked_before,
    }
}

/// [`observe`] for a primitive that always answers itself.
pub fn observe_answer(f: impl FnOnce() -> Outcome) -> Observed {
    observe(|| Some(f()))
}

/// One test's probes and verdicts.
#[derive(Default)]
pub struct Report {
    fixtures: Option<super::fixtures::Cases>,
    failures: Vec<String>,
    gaps_hit: BTreeSet<(&'static str, String, String)>,
    probes: usize,
    primitives: BTreeSet<&'static str>,
    repos: BTreeSet<String>,
    excluded: usize,
    fallbacks_hit: BTreeSet<(&'static str, &'static str, &'static str)>,
    /// Gap rows a failing probe reached but didn't excuse it.
    gaps_unexcused: BTreeSet<(&'static str, String, String)>,
}

/// The class of an answer, as a gap row names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Value,
    Absent,
    Refused,
    /// "git must", with no fallback declared for the case.
    Deferred,
}

/// One way a probe failed.
#[derive(Debug)]
enum Why {
    /// The answers differ; `None` on mdkg-git's side is an undeclared
    /// "git must".
    Answer(Outcome, Option<Outcome>),
    /// The declared path wasn't the one taken.
    Path(String),
}

impl Why {
    fn show(&self) -> String {
        match self {
            Why::Answer(Outcome::Value(a), Some(Outcome::Value(b))) => first_difference(a, b),
            Why::Answer(git, Some(ours)) => format!("git {git:?}, mdkg-git {ours:?}"),
            Why::Answer(git, None) => {
                format!("git {git:?}, mdkg-git left it to git with no fallback declared")
            }
            Why::Path(why) => why.clone(),
        }
    }
}

fn class(o: Option<&Outcome>) -> Class {
    match o {
        Some(Outcome::Value(_)) => Class::Value,
        Some(Outcome::Absent) => Class::Absent,
        Some(Outcome::Refused(_)) => Class::Refused,
        None => Class::Deferred,
    }
}

/// The lines one answer has and the other lacks.
fn differing_lines<'a>(a: &'a str, b: &'a str) -> Vec<&'a str> {
    let mut left: Vec<&str> = a.lines().collect();
    let mut out = Vec::new();
    for line in b.lines() {
        match left.iter().position(|l| *l == line) {
            Some(at) => {
                left.remove(at);
            }
            None => out.push(line),
        }
    }
    out.extend(left);
    out
}

/// A write state's ref log lines ([`super::writes`]): log path to its
/// entries.
fn logs(state: &str) -> std::collections::BTreeMap<&str, Vec<&str>> {
    state
        .split_once("\nlogs:\n")
        .map(|(_, logs)| logs)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once(": "))
        .map(|(path, entries)| (path, entries.split(" | ").collect()))
        .collect()
}

/// Whether `short` is `long` with entries left out, order kept.
fn missing_entries(long: &[&str], short: &[&str]) -> bool {
    let mut rest = long.iter();
    short.iter().all(|e| rest.any(|l| l == e))
}

/// Whether `differs` excuses `why`.
fn excuses(differs: &Differs, why: &Why) -> bool {
    match (differs, why) {
        (Differs::Classes(g, o), Why::Answer(git, ours)) => {
            class(Some(git)) == *g && class(ours.as_ref()) == *o
        }
        (Differs::Exact(g, o), Why::Answer(Outcome::Value(git), Some(Outcome::Value(ours)))) => {
            git == g && ours == o
        }
        (
            Differs::RefusalFor(g, reason),
            Why::Answer(Outcome::Value(git), Some(Outcome::Refused(ours))),
        ) => git == g && ours == reason,
        (
            Differs::Lines(prefixes),
            Why::Answer(Outcome::Value(git), Some(Outcome::Value(ours))),
        ) => {
            let lines = differing_lines(git, ours);
            !lines.is_empty()
                && lines
                    .iter()
                    .all(|l| prefixes.iter().any(|p| l.starts_with(p)))
        }
        (
            Differs::LogEntriesMissing(names),
            Why::Answer(Outcome::Value(git), Some(Outcome::Value(ours))),
        ) => {
            let (git, git_head) = git
                .rsplit_once(super::writes::HEAD_FILES_SECTION)
                .unwrap_or((git, ""));
            let (ours, ours_head) = ours
                .rsplit_once(super::writes::HEAD_FILES_SECTION)
                .unwrap_or((ours, ""));
            if git_head != ours_head {
                return false;
            }
            let (g, o) = (logs(git), logs(ours));
            let named = |l: &&str| names.iter().any(|n| l.starts_with(&format!("{n}: ")));
            differing_lines(git, ours).iter().all(named)
                && names.iter().all(|n| {
                    missing_entries(
                        g.get(n).map(Vec::as_slice).unwrap_or_default(),
                        o.get(n).map(Vec::as_slice).unwrap_or_default(),
                    )
                })
        }
        (Differs::Verdict(g, o), Why::Answer(Outcome::Value(git), Some(Outcome::Value(ours)))) => {
            let first = |v: &str| v.lines().next().unwrap_or_default().to_owned();
            first(git).starts_with(g) && first(ours).starts_with(o)
        }
        (Differs::Path, Why::Path(_)) => true,
        _ => false,
    }
}

/// Whether a gap row naming the probe excuses an answer `ours` beside
/// git's (`None`: an undeclared "git must"), or, with `answer` `None`, a
/// wrong path: the gap rows' own self-checks.
pub fn excused(
    primitive: &str,
    repo: &str,
    label: &str,
    answer: Option<(Outcome, Option<Outcome>)>,
) -> bool {
    excused_by(live(), primitive, repo, label, answer)
}

/// [`excused`] by the given rows: a self-check passes every row, its
/// platform gate aside, to hold a gated row active.
pub fn excused_by<'a>(
    rows: impl Iterator<Item = &'a super::gaps::Gap>,
    primitive: &str,
    repo: &str,
    label: &str,
    answer: Option<(Outcome, Option<Outcome>)>,
) -> bool {
    let why = match answer {
        Some((git, ours)) => Why::Answer(git, ours),
        None => Why::Path("planted".to_owned()),
    };
    rows.filter(|g| {
        g.primitive == primitive
            && (g.repo == repo || g.repo == "*")
            && (g.label == label || g.label == "*")
    })
    .any(|g| g.differs.iter().any(|d| excuses(d, &why)))
}

/// The narrowest row entry that would excuse `why`, for a failure line.
fn suggest(why: &Why) -> String {
    match why {
        Why::Answer(Outcome::Value(git), Some(Outcome::Value(ours))) => {
            let mut lines: Vec<&str> = differing_lines(git, ours);
            lines.truncate(6);
            format!("Lines({lines:?})")
        }
        Why::Answer(git, ours) => format!(
            "Classes({:?}, {:?})",
            class(Some(git)),
            class(ours.as_ref())
        ),
        Why::Path(_) => "Path".to_owned(),
    }
}

impl Report {
    pub fn fixture(test: &str) -> Self {
        Self {
            fixtures: Some(super::fixtures::Cases::load(test)),
            ..Self::default()
        }
    }

    pub fn recorded(
        &mut self,
        primitive: &'static str,
        repo: &Repo,
        label: &str,
        mut ours: Observed,
    ) {
        let case = self
            .fixtures
            .as_mut()
            .expect("fixture report")
            .take(primitive, repo.name, label);
        let super::fixtures::Case::Answer(expect, want) = case else {
            panic!(
                "{primitive} | {} | {label}: expected a recorded answer",
                repo.name
            );
        };
        if let Some(Outcome::Value(value)) = &mut ours.outcome {
            *value = super::fixtures::normalized(value);
        }
        self.check(primitive, repo, label, expect, ours, want);
    }

    /// A probe no gap row may excuse: `ours` must be `want`. For an
    /// invariant a gap's verdict must not carry with it (a refusal leaves
    /// the copy as it was).
    pub fn check_unexcused(
        &mut self,
        primitive: &'static str,
        repo: &Repo,
        label: &str,
        ours: &str,
        want: &str,
    ) {
        if let Some(fixtures) = &mut self.fixtures {
            let case = fixtures.take(primitive, repo.name, label);
            let super::fixtures::Case::Invariant(recorded) = case else {
                panic!(
                    "{primitive} | {} | {label}: expected a recorded invariant",
                    repo.name
                );
            };
            assert_eq!(
                super::fixtures::normalized(want),
                recorded,
                "{primitive} | {} | {label}: different invariant",
                repo.name
            );
        }
        self.probes += 1;
        self.primitives.insert(primitive);
        self.repos.insert(repo.name.to_owned());
        if ours != want {
            self.failures.push(format!(
                "{primitive} | {} | {label} | {} (no gap row excuses this probe)",
                repo.name,
                first_difference(want, ours)
            ));
        }
    }

    /// How many probes failed so far, for a self-check.
    pub fn failed(&self) -> usize {
        self.failures.len()
    }

    /// Records one probe's verdict.
    pub fn check(
        &mut self,
        primitive: &'static str,
        repo: &Repo,
        label: &str,
        expect: Expect,
        ours: Observed,
        git: Outcome,
    ) {
        self.probes += 1;
        self.primitives.insert(primitive);
        if ours.blocked_git {
            self.failures.push(format!(
                "{primitive} | {} | {label} | Git launch blocked without a recorded reply",
                repo.name
            ));
            return;
        }
        // A case its module's list leaves to git ([`super::fallbacks`]).
        let fallback_row = super::fallbacks::find(primitive, repo.name, label);
        let expect = match fallback_row {
            Some(f) => {
                self.fallbacks_hit.insert((f.primitive, f.repo, f.label));
                match expect {
                    Expect::InProcess => Expect::Fallback,
                    other => other,
                }
            }
            None => expect,
        };
        self.repos.insert(repo.name.to_owned());
        // A repository git and mdkg-git both open declares its path.
        if expect == Expect::Either && repo.ordinary() {
            self.failures.push(format!(
                "{primitive} | {} | {label} | either path declared for an ordinary \
                 repository: declare in process or a git fallback",
                repo.name
            ));
        }
        let mut why = Vec::new();
        match (&ours.outcome, expect) {
            // The caller runs git, as declared: git's answer by construction.
            (None, Expect::Fallback | Expect::Either) => {}
            (Some(o), _) if o.same_as(&git) => {}
            (o, _) => why.push(Why::Answer(git.clone(), o.clone())),
        }
        let deferred = ours.outcome.is_none() || ours.ran_git;
        match expect {
            Expect::InProcess if ours.ran_git => {
                why.push(Why::Path("declared in-process, but it ran git".to_owned()));
            }
            Expect::Fallback if !deferred => why.push(Why::Path(match fallback_row {
                Some(f) => format!(
                    "declared a git fallback ({}), but it answered in process: remove its \
                     fallbacks.rs row",
                    f.why
                ),
                None => "declared a git fallback, but it answered in process".to_owned(),
            })),
            _ => {}
        }
        // Every row naming the probe: each way it fails must be one some
        // row excuses (a probe can show two findings).
        let rows: Vec<&super::gaps::Gap> = live()
            .filter(|g| {
                g.primitive == primitive
                    && (g.repo == repo.name || g.repo == "*")
                    && (g.label == label || g.label == "*")
            })
            .collect();
        let key = |g: &super::gaps::Gap| (primitive, g.repo.to_owned(), g.label.to_owned());
        let shown = || why.iter().map(Why::show).collect::<Vec<_>>().join("; ");
        let suggested = || why.iter().map(suggest).collect::<Vec<_>>().join(", ");
        if why.is_empty() {
            // An exact row's probe passing means its fix landed; a row
            // naming every probe or every repository holds while any probe
            // it names fails.
            for gap in rows.iter().filter(|g| g.label != "*" && g.repo != "*") {
                self.failures.push(format!(
                    "{primitive} | {} | {label} | gap {} (owner {}) now passes: remove its row from \
                     gaps.rs",
                    repo.name,
                    gap.finding.text,
                    gap.finding.owner()
                ));
            }
            return;
        }
        if rows.is_empty() {
            self.failures.push(format!(
                "{primitive} | {} | {label} | {} [{}]",
                repo.name,
                shown(),
                suggested()
            ));
            return;
        }
        let excusing = |w: &Why| {
            rows.iter()
                .find(|g| g.differs.iter().any(|d| excuses(d, w)))
                .copied()
        };
        if why.iter().all(|w| excusing(w).is_some()) {
            for w in &why {
                if let Some(gap) = excusing(w) {
                    self.gaps_hit.insert(key(gap));
                    eprintln!(
                        "known gap {} (owner {}) | {primitive} | {} | {label} | {}",
                        gap.finding.text,
                        gap.finding.owner(),
                        repo.name,
                        w.show()
                    );
                }
            }
        } else {
            for gap in &rows {
                self.gaps_unexcused.insert(key(gap));
            }
            let excused: Vec<String> = rows
                .iter()
                .map(|g| format!("{} excuses only {:?}", g.finding.text, g.differs))
                .collect();
            self.failures.push(format!(
                "{primitive} | {} | {label} | {} (gap {}) [{}]",
                repo.name,
                shown(),
                excused.join("; "),
                suggested()
            ));
        }
    }

    /// Notes a probe this repository can't take, with the reason printed.
    pub fn exclude(&mut self, primitive: &'static str, repo: &Repo, label: &str, why: &str) {
        let case = self
            .fixtures
            .as_mut()
            .expect("fixture report")
            .take(primitive, repo.name, label);
        assert!(
            matches!(case, super::fixtures::Case::Excluded(reason) if reason == why),
            "{primitive} | {} | {label}: different exclusion",
            repo.name
        );
        self.excluded += 1;
        eprintln!("excluded: {primitive} | {} | {label} | {why}", repo.name);
    }

    /// Fails the test on any unexpected verdict, on a gap row of these
    /// primitives no probe reached, and on a claimed primitive no probe ran.
    pub fn finish(mut self, claimed: &[&'static str]) {
        let unused = self.fixtures.take().expect("fixture report");
        for (primitive, repo, label) in unused.remaining() {
            self.failures.push(format!(
                "{primitive} | {repo} | {label} | unused fixture case"
            ));
        }
        for p in claimed {
            if !self.primitives.contains(p) {
                self.failures
                    .push(format!("{p}: claimed by this test, but no probe ran it"));
            }
        }
        // A row for a probe another variant's test runs (`global: ...`).
        let elsewhere = |label: &str| {
            super::scrub::Home::ALL.iter().any(|h| {
                Some(*h) != super::scrub::Home::current()
                    && label.starts_with(&format!("{}: ", h.name()))
            })
        };
        for gap in live().filter(|g| claimed.contains(&g.primitive) && !elsewhere(g.label)) {
            let key = (gap.primitive, gap.repo.to_owned(), gap.label.to_owned());
            if !self.gaps_hit.contains(&key) {
                // A gap row that passed or excused too little already
                // failed above; one no failing probe reached is stale.
                let failed = self.gaps_unexcused.contains(&key)
                    || self.failures.iter().any(|f| {
                        f.starts_with(&format!(
                            "{} | {} | {} |",
                            gap.primitive, gap.repo, gap.label
                        ))
                    });
                if !failed {
                    self.failures.push(format!(
                        "gap row {} ({} | {} | {}) matches no failing probe: its fix landed, \
                         or the row is stale; remove it",
                        gap.finding.text, gap.primitive, gap.repo, gap.label
                    ));
                }
            }
        }
        for f in super::fallbacks::FALLBACKS
            .iter()
            .filter(|f| claimed.contains(&f.primitive) && !elsewhere(f.label))
        {
            if !self.fallbacks_hit.contains(&(f.primitive, f.repo, f.label)) {
                self.failures.push(format!(
                    "fallback row ({} | {} | {}) matches no probe: remove it",
                    f.primitive, f.repo, f.label
                ));
            }
        }
        eprintln!(
            "{} probes of {} primitives over {} repositories, {} known gaps, {} excluded",
            self.probes,
            self.primitives.len(),
            self.repos.len(),
            self.gaps_hit.len(),
            self.excluded
        );
        assert!(
            self.failures.is_empty(),
            "{} parity failures (primitive | repo | probe | why):\n{}",
            self.failures.len(),
            self.failures.join("\n")
        );
    }
}

/// Two answers' first differing line, for a long answer.
fn first_difference(git: &str, ours: &str) -> String {
    if git.len() <= 160 && ours.len() <= 160 {
        return format!("git {git:?}, mdkg-git {ours:?}");
    }
    let (a, b): (Vec<&str>, Vec<&str>) = (git.lines().collect(), ours.lines().collect());
    let at = (0..a.len().max(b.len()))
        .find(|i| a.get(*i) != b.get(*i))
        .unwrap_or(0);
    format!(
        "line {at}: git {:?}, mdkg-git {:?}",
        a.get(at).copied().unwrap_or("<end>"),
        b.get(at).copied().unwrap_or("<end>")
    )
}
