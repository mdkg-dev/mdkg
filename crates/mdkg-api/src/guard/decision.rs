//! `--base`'s approvals: the kinds of baseline growth the candidate's own
//! `DECISION:` lines approve (GUARDDECISION).
//!
//! **Which commits count.** The trusted main ref is the code base's,
//! `mdkg.mainRef`, else `main` (`mdkg_git::code_main_ref`'s rule, read
//! in process). Main's commits passed guard on main, so:
//! - approvals come from every non-merge commit neither the base nor main
//!   reaches (`git log --no-merges ^<base> ^main HEAD`), on whichever
//!   parent line: merging main after the approving commit keeps the
//!   approval, main's own lines never reach a candidate, and in a wave's
//!   integration head the merged candidates' own lines count;
//! - growth a main commit the branch builds on already has (one it was cut
//!   from or merged, that the base doesn't reach) isn't the branch's:
//!   `--base` reports only what grows against the base and against every
//!   such commit (`Base` in `baseline.rs`). A merged side branch that
//!   isn't on main gets no credit: its growth needs a line in its own
//!   commits.
//!
//! When the main ref names no commit, approvals come from HEAD's
//! first-parent line since the base, less merges, and nothing is credited;
//! the report's `base` says so (`main` is null).
//!
//! `--base` is for a branch guarded from where it was cut or from the main
//! it last merged. Over a longer range, one that crosses other tasks'
//! landings, an approval anywhere in the range applies across it.
//!
//! **Which kinds a line approves.** A line starting `DECISION:` with a
//! reason after it is an approval. Its kinds, in brackets right after the
//! prefix, are the kinds it approves, and only those:
//! `DECISION: [split] the this_boot row moves per function`, or
//! `DECISION: [owner, expiry] ...`. The kinds ([`Kind`]):
//! - `owner`: a dated entry names another owner task;
//! - `expiry`: a dated entry's expiry moves later, or it becomes permanent;
//! - `split`: sites move between rows, per function, under the same owner
//!   and expiry, so the multiset of sites is unchanged (a row split, root's
//!   default B);
//! - `count`: anything else that allows more: a new entry, a raised count,
//!   ceiling or limit, a new rank, edge, exception or reconcile mark, an
//!   oversized file's growth, and a guard.toml that disables other checks,
//!   narrows its packages or widens its tests or spawner globs.
//! - `script-files`: a tracked script path added to its baseline, the check
//!   disabled, or the baseline removed.
//!
//! A bracket naming anything else approves nothing. A line with no bracket
//! approves the original four kinds, unless it begins with the explicit
//! `script-files` kind followed by a reason.

use std::fmt;

/// A kind of baseline growth a `DECISION:` line can approve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Owner,
    Split,
    Count,
    Expiry,
    ScriptFiles,
}

impl Kind {
    const ALL: [Self; 5] = [
        Self::Owner,
        Self::Split,
        Self::Count,
        Self::Expiry,
        Self::ScriptFiles,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Split => "split",
            Self::Count => "count",
            Self::Expiry => "expiry",
            Self::ScriptFiles => "script-files",
        }
    }

    fn bit(self) -> u8 {
        1 << self as u8
    }

    /// The end of a violation's message: the line that would approve it.
    pub(super) fn missing(self) -> String {
        format!("without a DECISION: [{self}] line in its own commits since --base")
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The kinds the candidate's `DECISION:` lines approve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Approvals(u8);

impl Approvals {
    /// What the lines of `messages` (commit messages) approve together.
    pub(super) fn of<'a>(messages: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut approved = Self::default();
        for message in messages {
            for line in message.split(|&byte| byte == b'\n') {
                approved.0 |= line_kinds(line).0;
            }
        }
        approved
    }

    pub(super) fn approves(self, kind: Kind) -> bool {
        self.0 & kind.bit() != 0
    }

    /// The kinds approved, by name.
    pub(super) fn names(self) -> Vec<String> {
        Kind::ALL
            .into_iter()
            .filter(|kind| self.approves(*kind))
            .map(|kind| kind.name().to_owned())
            .collect()
    }
}

/// What one line approves: nothing unless it starts with `DECISION:` and
/// gives a reason.
fn line_kinds(line: &[u8]) -> Approvals {
    let Some(rest) = line.strip_prefix(b"DECISION:") else {
        return Approvals::default();
    };
    let rest = rest.trim_ascii();
    let Some(tagged) = rest.strip_prefix(b"[") else {
        let kind = Kind::ScriptFiles;
        if let Some(reason) = rest.strip_prefix(kind.name().as_bytes())
            && (reason.is_empty() || reason[0].is_ascii_whitespace())
        {
            return Approvals(if reason.trim_ascii().is_empty() {
                0
            } else {
                kind.bit()
            });
        }
        let legacy = Kind::Owner.bit() | Kind::Split.bit() | Kind::Count.bit() | Kind::Expiry.bit();
        return Approvals(if rest.is_empty() { 0 } else { legacy });
    };
    let Some(end) = tagged.iter().position(|&byte| byte == b']') else {
        return Approvals::default();
    };
    if tagged[end + 1..].trim_ascii().is_empty() {
        return Approvals::default();
    }
    let mut bits = 0;
    for name in tagged[..end].split(|&byte| byte == b',') {
        let name = name.trim_ascii();
        match Kind::ALL
            .iter()
            .find(|kind| name.eq_ignore_ascii_case(kind.name().as_bytes()))
        {
            Some(kind) => bits |= kind.bit(),
            None => return Approvals::default(),
        }
    }
    Approvals(bits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(message: &str) -> Vec<Kind> {
        let approved = Approvals::of([message.as_bytes()]);
        Kind::ALL
            .into_iter()
            .filter(|kind| approved.approves(*kind))
            .collect()
    }

    #[test]
    fn a_bracket_names_the_kinds_a_line_approves() {
        use Kind::*;
        assert_eq!(kinds("x\n\nDECISION: [split] a per-function move"), [Split]);
        assert_eq!(
            kinds("DECISION: [ owner,EXPIRY ] re-owned to RUNWAKE"),
            [Owner, Expiry]
        );
        assert_eq!(
            kinds("DECISION: [owner] a\nDECISION: [count] b\n"),
            [Owner, Count]
        );
        // Before GUARDDECISION: no bracket approves every kind.
        assert_eq!(
            kinds("DECISION: the rows split per function"),
            [Owner, Split, Count, Expiry]
        );
        for refused in [
            "DECISION:",
            "DECISION:   ",
            "DECISION: [split]",
            "DECISION: [split] ",
            "DECISION: [splt] a typo approves nothing",
            "DECISION: [split, all] so does an unknown kind",
            "DECISION: [] no kind",
            "DECISION: [split unclosed",
            " DECISION: [split] not at the line's start",
            "decision: [split] lower case",
            "Approved split",
        ] {
            assert_eq!(kinds(refused), [], "{refused:?}");
        }
    }
}
