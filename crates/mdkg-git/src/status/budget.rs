//! One call's deterministic budget, and the typed refusal a read gives
//! instead of an answer (docs/design/checkout-changes.md §6). Every unit is
//! charged as it's read: a limit L admits L units, and unit L + 1 refuses
//! with [`Refusal::Incomplete`]. There is no clock: a host measures time.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

/// The most one call may read or keep. Hosts pass their per-machine
/// values; [`Budget::DEFAULT`] is the kernel's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// Directory entries a walk reads (`.` and `..` aside), each counted as
    /// it's read.
    pub entries: u64,
    /// Folders below the top, at most (one open descriptor each).
    pub depth: usize,
    /// Names the call answers with (staged, unstaged and flagged paths).
    pub names: u64,
    /// Bytes of those names.
    pub bytes: u64,
    /// Index entries and HEAD's tree entries read.
    pub index_entries: u64,
    /// Bytes of tracked files read to hash them.
    pub hashed_bytes: u64,
    /// Bytes of ignore rules read (`.gitignore` files, `info/exclude` and an
    /// excludes file), all together.
    pub rule_bytes: u64,
    /// Ignore patterns kept, all together.
    pub patterns: u64,
}

impl Budget {
    /// The kernel's defaults (the design note's table).
    pub const DEFAULT: Budget = Budget {
        entries: 100_000,
        depth: 64,
        names: 10_000,
        bytes: 1 << 20,
        index_entries: 500_000,
        hashed_bytes: 64 << 20,
        rule_bytes: 1 << 20,
        patterns: 20_000,
    };

    /// No limit: for the unbudgeted reads that share the index reader.
    pub(crate) const UNLIMITED: Budget = Budget {
        entries: u64::MAX,
        depth: usize::MAX,
        names: u64::MAX,
        bytes: u64::MAX,
        index_entries: u64::MAX,
        hashed_bytes: u64::MAX,
        rule_bytes: u64::MAX,
        patterns: u64::MAX,
    };
}

/// Which [`Budget`] limit a read reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    Entries,
    Depth,
    Names,
    Bytes,
    IndexEntries,
    HashedBytes,
    RuleBytes,
    Patterns,
}

/// A layout the in-process reads don't answer: a typed refusal, never
/// handed to git by these reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Refs kept in reftable.
    Reftable,
    /// A sparse index.
    SparseIndex,
    /// An index holding a submodule (a gitlink).
    Submodule,
    /// An intent-to-add entry, where the reader doesn't take one.
    IntentToAdd,
    /// `core.symlinks=false`.
    SymlinksOff,
    /// A HEAD that is neither a commit nor an unborn branch.
    Head,
    /// A changed file whose status depends on git's conversion
    /// (attributes, or a carriage return), asked for git's exact answer.
    Conversion,
    /// `core.excludesFile` set where the reader refuses one: its rules
    /// could hide a file.
    ExcludesFile,
    /// An ignore file that is a FIFO, a socket or a device.
    IgnoreFile,
    /// A checkout the in-process discovery doesn't place (a discovery
    /// override, or a layout only git reads).
    Discovery,
    /// A nested repository's marker that is a link (`.git`, its `objects/`,
    /// `refs/` or `commondir`, or the folder a `.git` file names): git
    /// follows it, and these reads never do.
    NestedLink,
}

/// Why a read gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A [`Budget`] limit was reached at `at` (relative to the top).
    Incomplete { limit: Limit, at: PathBuf },
    /// A layout these reads don't answer, met at `at`.
    Unanswered { layout: Layout, at: PathBuf },
    /// The checkout's top is no longer the folder that was checked (a
    /// worktree removed and re-added at the same path, say).
    Moved { top: PathBuf },
    /// The process is out of file descriptors: transient.
    Descriptors,
    /// A FIFO, socket or device in a whole-tree walk, which lists only
    /// regular files and links.
    Special { at: PathBuf },
    /// Something that had to be read couldn't be.
    Unreadable {
        at: PathBuf,
        kind: io::ErrorKind,
        why: String,
    },
}

impl Refusal {
    /// `e`, met reading `at`: out of descriptors is its own refusal.
    pub(crate) fn io(at: &Path, e: &io::Error) -> Refusal {
        let out = [rustix::io::Errno::MFILE, rustix::io::Errno::NFILE];
        if out
            .iter()
            .any(|n| e.raw_os_error() == Some(n.raw_os_error()))
        {
            return Refusal::Descriptors;
        }
        Refusal::Unreadable {
            at: at.to_path_buf(),
            kind: e.kind(),
            why: e.to_string(),
        }
    }

    pub(crate) fn errno(at: &Path, e: rustix::io::Errno) -> Refusal {
        Refusal::io(at, &e.into())
    }

    pub(crate) fn unanswered(layout: Layout, at: &Path) -> Refusal {
        Refusal::Unanswered {
            layout,
            at: at.to_path_buf(),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown = |p: &Path| {
            if p.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                p.display().to_string()
            }
        };
        match self {
            Refusal::Incomplete { limit, at } => write!(
                f,
                "{}: the read stopped at its {} budget, so it gives no answer",
                shown(at),
                match limit {
                    Limit::Entries => "directory entries",
                    Limit::Depth => "folder depth",
                    Limit::Names => "names",
                    Limit::Bytes => "name bytes",
                    Limit::IndexEntries => "index entries",
                    Limit::HashedBytes => "hashed bytes",
                    Limit::RuleBytes => "ignore rule bytes",
                    Limit::Patterns => "ignore patterns",
                }
            ),
            Refusal::Unanswered { layout, at } => write!(
                f,
                "{}: {}, which the in-process read doesn't answer",
                shown(at),
                match layout {
                    Layout::Reftable => "refs kept in reftable",
                    Layout::SparseIndex => "a sparse index",
                    Layout::Submodule => "an index holding a submodule",
                    Layout::IntentToAdd => "an intent-to-add index entry",
                    Layout::SymlinksOff => "symbolic links switched off (core.symlinks=false)",
                    Layout::Head => "a HEAD that names no commit and no unborn branch",
                    Layout::Conversion =>
                        "a changed file git may convert (attributes or a carriage return)",
                    Layout::ExcludesFile =>
                        "core.excludesFile set in the repository's config, or a config include that could set it, whose rules could hide a file",
                    Layout::IgnoreFile => "an ignore file that is a FIFO, a socket or a device",
                    Layout::Discovery => "a checkout only git's discovery places",
                    Layout::NestedLink =>
                        "a nested repository's marker that is a link, which git follows",
                }
            ),
            Refusal::Moved { top } => write!(
                f,
                "{}: the folder isn't the checkout that was checked (moved or re-created)",
                top.display()
            ),
            Refusal::Descriptors => write!(f, "out of file descriptors; try again"),
            Refusal::Special { at } => write!(
                f,
                "{}: a FIFO, socket or device, which a tree read doesn't list",
                shown(at)
            ),
            Refusal::Unreadable { at, why, .. } => {
                write!(f, "{}: can't be read: {why}", shown(at))
            }
        }
    }
}

impl std::error::Error for Refusal {}

impl From<Refusal> for io::Error {
    fn from(r: Refusal) -> io::Error {
        match &r {
            Refusal::Unreadable { kind, .. } => io::Error::new(*kind, r.to_string()),
            _ => io::Error::other(r.to_string()),
        }
    }
}

/// What one call has charged against its [`Budget`].
#[derive(Debug)]
pub(crate) struct Spent {
    pub(crate) budget: Budget,
    entries: u64,
    names: u64,
    bytes: u64,
    index_entries: u64,
    hashed_bytes: u64,
    rule_bytes: u64,
    patterns: u64,
}

impl Spent {
    pub(crate) fn new(budget: Budget) -> Spent {
        Spent {
            budget,
            entries: 0,
            names: 0,
            bytes: 0,
            index_entries: 0,
            hashed_bytes: 0,
            rule_bytes: 0,
            patterns: 0,
        }
    }

    /// One directory entry read, in the folder at `at`.
    pub(crate) fn entry(&mut self, at: &Path) -> Result<(), Refusal> {
        let limit = self.budget.entries;
        charge(&mut self.entries, 1, limit, Limit::Entries, at)
    }

    /// How many more ignore-rule bytes may be read.
    pub(crate) fn rule_bytes_left(&self) -> u64 {
        self.budget.rule_bytes.saturating_sub(self.rule_bytes)
    }

    /// Whether `bytes` more of ignore rules fit, charging nothing: the
    /// refusal [`Self::rules`] would give, before they're read whole.
    pub(crate) fn rules_fit(&self, bytes: u64, at: &Path) -> Result<(), Refusal> {
        if bytes > self.rule_bytes_left() {
            return Err(Refusal::Incomplete {
                limit: Limit::RuleBytes,
                at: at.to_path_buf(),
            });
        }
        Ok(())
    }

    /// Whether `patterns` more ignore patterns fit, charging nothing: what
    /// [`Self::rules`] would refuse, before they're parsed.
    pub(crate) fn patterns_fit(&self, patterns: u64, at: &Path) -> Result<(), Refusal> {
        if patterns > self.budget.patterns.saturating_sub(self.patterns) {
            return Err(Refusal::Incomplete {
                limit: Limit::Patterns,
                at: at.to_path_buf(),
            });
        }
        Ok(())
    }

    /// `bytes` of ignore rules read from `at`, holding `patterns` patterns.
    pub(crate) fn rules(&mut self, bytes: u64, patterns: u64, at: &Path) -> Result<(), Refusal> {
        let limit = self.budget.rule_bytes;
        charge(&mut self.rule_bytes, bytes, limit, Limit::RuleBytes, at)?;
        let limit = self.budget.patterns;
        charge(&mut self.patterns, patterns, limit, Limit::Patterns, at)
    }

    /// One name the call answers with.
    pub(crate) fn name(&mut self, rel: &Path) -> Result<(), Refusal> {
        let len = rel.as_os_str().len() as u64;
        charge(&mut self.names, 1, self.budget.names, Limit::Names, rel)?;
        charge(&mut self.bytes, len, self.budget.bytes, Limit::Bytes, rel)
    }

    /// `n` more index or tree entries read.
    pub(crate) fn index_entries(&mut self, n: u64, at: &Path) -> Result<(), Refusal> {
        let limit = self.budget.index_entries;
        charge(&mut self.index_entries, n, limit, Limit::IndexEntries, at)
    }

    /// How many more index or tree entries may be read.
    pub(crate) fn index_entries_left(&self) -> u64 {
        self.budget.index_entries.saturating_sub(self.index_entries)
    }

    /// `n` bytes of `at` about to be read to hash it.
    pub(crate) fn hashed(&mut self, n: u64, at: &Path) -> Result<(), Refusal> {
        let limit = self.budget.hashed_bytes;
        charge(&mut self.hashed_bytes, n, limit, Limit::HashedBytes, at)
    }

    /// What is left of the budget: each count less what was charged, the
    /// depth (a bound, not a count) as it was.
    pub(crate) fn left(&self) -> Budget {
        let b = &self.budget;
        Budget {
            entries: b.entries.saturating_sub(self.entries),
            depth: b.depth,
            names: b.names.saturating_sub(self.names),
            bytes: b.bytes.saturating_sub(self.bytes),
            index_entries: b.index_entries.saturating_sub(self.index_entries),
            hashed_bytes: b.hashed_bytes.saturating_sub(self.hashed_bytes),
            rule_bytes: b.rule_bytes.saturating_sub(self.rule_bytes),
            patterns: b.patterns.saturating_sub(self.patterns),
        }
    }

    /// The most folders below the top a walk opens.
    pub(crate) fn max_depth(&self) -> usize {
        self.budget.depth
    }

    /// A folder `depth` levels below the top, about to be opened.
    pub(crate) fn depth(&self, depth: usize, at: &Path) -> Result<(), Refusal> {
        if depth > self.budget.depth {
            return Err(Refusal::Incomplete {
                limit: Limit::Depth,
                at: at.to_path_buf(),
            });
        }
        Ok(())
    }
}

fn charge(spent: &mut u64, n: u64, limit: u64, which: Limit, at: &Path) -> Result<(), Refusal> {
    match spent.checked_add(n) {
        Some(total) if total <= limit => {
            *spent = total;
            Ok(())
        }
        _ => Err(Refusal::Incomplete {
            limit: which,
            at: at.to_path_buf(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A limit L admits L units; unit L + 1 refuses, naming its limit.
    #[test]
    fn a_limit_admits_exactly_its_units() {
        let budget = Budget {
            entries: 2,
            names: 2,
            bytes: 100,
            index_entries: 3,
            hashed_bytes: 10,
            depth: 1,
            rule_bytes: 5,
            patterns: 2,
        };
        let mut spent = Spent::new(budget);
        let at = Path::new("a");
        assert!(spent.name(at).is_ok() && spent.name(at).is_ok());
        assert!(matches!(
            spent.name(at),
            Err(Refusal::Incomplete {
                limit: Limit::Names,
                ..
            })
        ));
        assert!(spent.index_entries(3, at).is_ok());
        assert!(matches!(
            spent.index_entries(1, at),
            Err(Refusal::Incomplete {
                limit: Limit::IndexEntries,
                ..
            })
        ));
        assert!(spent.hashed(10, at).is_ok());
        assert!(matches!(
            spent.hashed(1, at),
            Err(Refusal::Incomplete {
                limit: Limit::HashedBytes,
                ..
            })
        ));
        assert!(spent.depth(1, at).is_ok());
        assert!(matches!(
            spent.depth(2, at),
            Err(Refusal::Incomplete {
                limit: Limit::Depth,
                ..
            })
        ));
        assert!(spent.entry(at).is_ok() && spent.entry(at).is_ok());
        assert!(matches!(
            spent.entry(at),
            Err(Refusal::Incomplete {
                limit: Limit::Entries,
                ..
            })
        ));
        assert!(spent.rules(5, 2, at).is_ok());
        assert_eq!(spent.rule_bytes_left(), 0);
        assert!(matches!(
            spent.rules(1, 0, at),
            Err(Refusal::Incomplete {
                limit: Limit::RuleBytes,
                ..
            })
        ));
        let mut patterns = Spent::new(budget);
        assert!(matches!(
            patterns.rules(0, 3, at),
            Err(Refusal::Incomplete {
                limit: Limit::Patterns,
                ..
            })
        ));
        let mut bytes = Spent::new(Budget { bytes: 3, ..budget });
        assert!(bytes.name(Path::new("abc")).is_ok());
        assert!(matches!(
            bytes.name(Path::new("d")),
            Err(Refusal::Incomplete {
                limit: Limit::Bytes,
                ..
            })
        ));
    }

    /// Out of descriptors is its own, transient refusal.
    #[test]
    fn out_of_descriptors_is_its_own_refusal() {
        let e = io::Error::from_raw_os_error(rustix::io::Errno::MFILE.raw_os_error());
        assert_eq!(Refusal::io(Path::new("x"), &e), Refusal::Descriptors);
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        assert!(matches!(
            Refusal::io(Path::new("x"), &e),
            Refusal::Unreadable {
                kind: io::ErrorKind::PermissionDenied,
                ..
            }
        ));
    }
}
