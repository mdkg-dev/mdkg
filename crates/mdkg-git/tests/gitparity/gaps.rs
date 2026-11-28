//! The known parity gaps on main: each probe here fails today, is listed
//! with the review finding that found it, and must keep failing until its
//! owning fix lands. The fix deletes its rows: the harness fails once an
//! exact row's probe passes, and on a row no failing probe reaches.
//!
//! `repo` or `label` `*` names every repository or every probe of the
//! primitive; such a row holds while any probe it names fails. Each
//! finding names its owner ([`Owner`]): the task whose fix deletes its
//! rows. Its text is `<task> <finding id>` from the task's ledger (`mdkg entry list
//! <task>`), `GITPARITY new: ...` for a gap no review had found, or
//! `DECISION: ...` for a divergence mdkg-git documents on purpose and root
//! ruled the documented answer wins: those rows are permanent. The
//! reference is mdkg-git's hardened git, the git each primitive replaced
//! (root, 2026-11-21).

pub use super::probe::Class;

pub struct Gap {
    pub primitive: &'static str,
    pub repo: &'static str,
    /// The probe's label, as the failure line prints it.
    pub label: &'static str,
    pub finding: &'static Finding,
    /// What the row excuses: a probe it names passes as a known gap only
    /// when every way it fails is one of these. Anything else it names
    /// fails as usual (a wildcard row excuses its finding, not the probe).
    pub differs: &'static [Differs],
    /// Where the gap shows: a row whose platform can't show it is left
    /// out, so it is neither matched nor found stale there.
    pub only: Only,
}

/// The platforms a gap row holds on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Only {
    Everywhere,
    /// Where the file system takes a file name that isn't UTF-8, so git
    /// can write a ref named so (Linux's ext4 and overlayfs; never APFS,
    /// which refuses the name, and git with it).
    NonUtf8Names,
}

impl Only {
    pub fn holds(self) -> bool {
        match self {
            Only::Everywhere => true,
            Only::NonUtf8Names => non_utf8_names(),
        }
    }
}

/// Whether the corpus's file system takes a name that isn't UTF-8: a
/// file named `caf\xe9` written and removed beside the corpus, once.
pub fn non_utf8_names() -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    static TAKES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TAKES.get_or_init(|| {
        let root = super::corpus::root();
        let _ = std::fs::create_dir_all(&root);
        let probe = root.join(std::ffi::OsStr::from_bytes(b"names-caf\xe9"));
        let takes = std::fs::write(&probe, b"").is_ok();
        let _ = std::fs::remove_file(&probe);
        takes
    })
}

/// The rows that hold on this platform.
pub fn live() -> impl Iterator<Item = &'static Gap> {
    GAPS.iter().filter(|g| g.only.holds())
}

/// A gap's finding and who closes it.
pub struct Finding {
    pub text: &'static str,
    pub owner: Owner,
}

/// Who closes a gap: the task whose fix deletes its rows (`item`: its
/// numbered item, 0 for a review finding the text names), a question
/// waiting on a maintainer, or, for a DECISION row, the ruling its text names.
#[derive(Debug)]
pub enum Owner {
    Task(&'static str, u32),
    Question(&'static str),
    Ruling,
}

impl Finding {
    /// Who closes it, as a failure line prints it.
    pub fn owner(&self) -> String {
        match self.owner {
            Owner::Task(task, 0) => task.to_owned(),
            Owner::Task(task, item) => format!("{task} item {item}"),
            Owner::Question(q) => q.to_owned(),
            Owner::Ruling => "root's ruling".to_owned(),
        }
    }
}

/// One way a gapped probe may differ from git.
#[derive(Debug)]
pub enum Differs {
    /// git's answer is of the first class, mdkg-git's of the second.
    Classes(Class, Class),
    /// The complete Git and mdkg-git values for a known mismatch.
    Exact(&'static str, &'static str),
    /// The complete Git value and the candidate's refusal message.
    RefusalFor(&'static str, &'static str),
    /// Both answer, and every line one answer has and the other lacks
    /// starts with one of these.
    Lines(&'static [&'static str]),
    /// Both answer a write's state ([`super::writes`]), alike but for
    /// these ref logs, where mdkg-git's log holds git's entries with some
    /// missing (or there is none): an entry it lacks, never one it adds or
    /// changes.
    LogEntriesMissing(&'static [&'static str]),
    /// Both answer, and the answers' first lines (a write's verdict, a
    /// read's tip) start with these: git's, then mdkg-git's. What follows
    /// from that verdict is excused with it.
    Verdict(&'static str, &'static str),
    /// The declared path (in process or a git fallback) isn't the one
    /// taken.
    Path,
}

use Class::{Absent, Refused, Value};
use Differs::{Classes, Exact, Lines, LogEntriesMissing, Path, RefusalFor, Verdict};

const fn gap(
    primitive: &'static str,
    repo: &'static str,
    label: &'static str,
    finding: &'static Finding,
    differs: &'static [Differs],
) -> Gap {
    Gap {
        primitive,
        repo,
        label,
        finding,
        differs,
        only: Only::Everywhere,
    }
}

/// The tasks that own gap rows.
const GITSPAWNS: &str = "task-01a1fce8-e237-700e-8fd0-6f9d99d3243e";
const GITGAPS: &str = "task-01a1ff09-acae-70ba-a222-34d34d91b9f3";

/// GITSPAWNS: plumbing::update_ref.
const SPAWNS_F2: &Finding = &Finding {
    text: "GITSPAWNS F2: update_ref ignores global and system core.logAllRefUpdates",
    owner: Owner::Task(GITSPAWNS, 0),
};
/// GITSPAWNS-SESSION and GITSPAWNS-DOCTOR are done with these gaps
/// still open: GITGAPS owns them, each beside the item of its class.
const SESSION_F1: &Finding = &Finding {
    text: "GITSPAWNS-SESSION F1 (open after that task closed; GITGAPS item 2's class): \
     symbolic_ref stops at a chained HEAD's first hop",
    owner: Owner::Task(GITGAPS, 2),
};
const SESSION_F3: &Finding = &Finding {
    text: "GITSPAWNS-SESSION F3 (open after that task closed; GITGAPS item 7's class): \
     own-config reads refuse a config over 1 MiB",
    owner: Owner::Task(GITGAPS, 7),
};
const DOCTOR_F5: &Finding = &Finding {
    text: "GITSPAWNS-DOCTOR F5 (open after that task closed; GITGAPS item 6's class): a \
     worktree whose HEAD holds garbage passes the in-process check",
    owner: Owner::Task(GITGAPS, 6),
};
/// Found by this harness.
const NEW_MISSING_ID: &Finding = &Finding {
    text: "GITPARITY new: rev_verify answers absent for a full id the \
     repository lacks, where rev-parse --verify prints it",
    owner: Owner::Task(GITGAPS, 4),
};
const NEW_DANGLING_SYMREF: &Finding = &Finding {
    text: "GITPARITY new: ref_exists says a symbolic ref to a missing ref \
     exists, where for-each-ref lists none",
    owner: Owner::Task(GITGAPS, 3),
};
const NEW_NONUTF8_HEAD: &Finding = &Finding {
    text: "GITPARITY new: a HEAD naming a non-UTF-8 unborn branch is an \
     error in process, where git reads it as absent",
    owner: Owner::Task(GITGAPS, 5),
};
const NEW_GARBAGE_HEAD_COMMON: &Finding = &Finding {
    text: "GITPARITY new (related to GITSPAWNS-DOCTOR F5): reads \
     through the common folder, and SourceRepo::open, answer for a repository whose HEAD holds \
     garbage, which git refuses to open",
    owner: Owner::Task(GITGAPS, 6),
};
const NEW_BRANCHES_CHAIN: &Finding = &Finding {
    text: "GITPARITY new (related to GITSPAWNS-SESSION F1): \
     checked_out_branches names a chained HEAD's first hop, where worktree list names the last",
    owner: Owner::Task(GITGAPS, 2),
};
const NEW_BRANCHES_NONUTF8: &Finding = &Finding {
    text: "GITPARITY new: checked_out_branches renders a non-UTF-8 branch \
     lossily instead of refusing it",
    owner: Owner::Task(GITGAPS, 2),
};
const NEW_SCOPED_EXCLUDES: &Finding = &Finding {
    text: "GITPARITY new (related to GITSPAWNS-DOCTOR F4): checkout_paths \
     ignores a global or system core.excludesFile",
    owner: Owner::Question(
        "Maintainer question #30: checkout_paths and a global or system core.excludesFile (GITGAPS task-01a1ff09-acae-70ba-a222-34d34d91b9f3 leaves it to that question)",
    ),
};
const NEW_SHALLOW: &Finding = &Finding {
    text: "GITPARITY new: in_history_of reads a shallow clone's boundary \
     commits as parentless, where mdkg's hardened git (the reference, root's ruling 2026-11-21) \
     ignores the shallow file and reads the parents it holds",
    owner: Owner::Task(GITGAPS, 8),
};
const NEW_BIG_STORAGE: &Finding = &Finding {
    text: "GITPARITY new (related to GITSPAWNS-SESSION F3): require_files_ref_storage refuses \
     a config over 1 MiB, which git reads",
    owner: Owner::Task(GITGAPS, 7),
};
const NEW_BIG_CONFIG_PATHS: &Finding = &Finding {
    text: "GITPARITY new (since main ed4bd9c22; related to GITGAPS item 7): checkout_paths \
     refuses a repository config over 1 MiB, which git reads",
    owner: Owner::Task(GITGAPS, 7),
};
const NEW_IN_COMMON_CONFIG: &Finding = &Finding {
    text: "GITPARITY new (since main ed4bd9c22; related to GITGAPS item 7): \
     discover::worktree_in_common refuses a checkout whose config its in-process reader doesn't \
     read (over 1 MiB, a value that isn't UTF-8), where rev-parse --show-toplevel answers; its doc \
     says such a layout is refused (it never starts git)",
    owner: Owner::Task(GITGAPS, 7),
};
const DECIDED_TRACKING_INCLUDE_IF: &Finding = &Finding {
    text: "DECISION (root, 2026-11-23, GITGAPS D2, permanent). The maintainer approved refusing \
     includeIf because intent replay only resolves unconditional Git config includes.",
    owner: Owner::Ruling,
};
const TRACKING_INCLUDE_IF: &[Differs] = &[
    RefusalFor(
        "false",
        "conditional Git config includes aren't supported for intent replay",
    ),
    RefusalFor(
        "true",
        "conditional Git config includes aren't supported for intent replay",
    ),
];
const NEW_PIN_REFLOG: &Finding = &Finding {
    text: "GITPARITY new: SourceRepo::pin refuses in a repository whose \
     config sets core.logAllRefUpdates=always, where update-ref writes the pin and its log",
    owner: Owner::Task(GITGAPS, 9),
};
const NEW_PATH_ORDER: &Finding = &Finding {
    text: "GITPARITY new: path_history lists commits of one date in \
     another order than rev-list",
    owner: Owner::Task(GITGAPS, 12),
};
const DECIDED_TORN: &Finding = &Finding {
    text: "DECISION (root, 2026-11-21: the documented fail-closed refusal \
     wins; permanent): a torn ref file is an error, never absence; git skips the ref with a \
     warning",
    owner: Owner::Ruling,
};
const TORN_READ_ERROR: &str = "git couldn't read refs/heads/broken: The reference at \"refs/heads/broken\" could not be decoded";
const TORN_LIST_ERROR: &str =
    "git couldn't read refs/heads/: The reference at \"refs/heads/broken\" could not be decoded";
const TORN_SHOW_REF: &[Differs] = &[RefusalFor(r#"exit 1: """#, TORN_READ_ERROR)];
const TORN_REF_NAMES: &[Differs] = &[RefusalFor(
    r#"exit 0: "refs/heads/main\n""#,
    TORN_LIST_ERROR,
)];
const TORN_REF_IDS: &[Differs] = &[RefusalFor(
    r#"exit 0: "refs/heads/main\0aa6032248135598ed39d3737c427ccb0f382a1d4\n""#,
    TORN_LIST_ERROR,
)];
const DECIDED_REFTABLE: &Finding = &Finding {
    text: "DECISION (root, 2026-11-21: the documented fail-closed refusal \
     wins; permanent): SourceRepo::open refuses a repository keeping its refs in reftable by \
     contract (source.rs reftable()); git reads it",
    owner: Owner::Ruling,
};
const DECIDED_BARE: &Finding = &Finding {
    text: "DECISION (root, 2026-11-21: the documented fail-closed refusal \
     wins; permanent): worktree primitives refuse a bare repository (the worktree check); git \
     answers for it",
    owner: Owner::Ruling,
};

pub const GAPS: &[Gap] = &[
    // update_ref (and commit_at, which moves the branch through it).
    // Exact rows first: a probe takes the first row that names it.
    gap(
        "plumbing::update_ref",
        "bare",
        "global: update main",
        SPAWNS_F2,
        BARE_MAIN,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "xdg: update main",
        SPAWNS_F2,
        BARE_MAIN,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "system: update main",
        SPAWNS_F2,
        BARE_MAIN,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "global: create refs/mdkg/x",
        SPAWNS_F2,
        BARE_X,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "xdg: create refs/mdkg/x",
        SPAWNS_F2,
        BARE_X,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "system: create refs/mdkg/x",
        SPAWNS_F2,
        BARE_X,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "global: create refs/heads/fresh",
        SPAWNS_F2,
        BARE_FRESH,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "xdg: create refs/heads/fresh",
        SPAWNS_F2,
        BARE_FRESH,
    ),
    gap(
        "plumbing::update_ref",
        "bare",
        "system: create refs/heads/fresh",
        SPAWNS_F2,
        BARE_FRESH,
    ),
    gap(
        "source::SourceRepo::pin",
        "reflog-always",
        "<head>",
        NEW_PIN_REFLOG,
        &[Verdict("done", "refused")],
    ),
    gap(
        "source::SourceRepo::pin",
        "reflog-worktree",
        "<head>",
        NEW_PIN_REFLOG,
        &[Verdict("done", "refused")],
    ),
    // Symbolic refs and HEAD.
    gap(
        "source::SourceRepo::head_commit",
        "chained-head",
        "HEAD",
        SESSION_F1,
        &[Classes(Value, Absent)],
    ),
    gap(
        "source::SourceRepo::versions",
        "chained-head",
        "a.md max 10",
        SESSION_F1,
        &[Exact(
            "aa6032248135598ed39d3737c427ccb0f382a1d4\n798be01ec7a2a3c9271bcec77dc96bdb0ecfe49f",
            "",
        )],
    ),
    gap(
        "source::SourceRepo::versions",
        "chained-head",
        "a.md max 1",
        SESSION_F1,
        &[Exact("aa6032248135598ed39d3737c427ccb0f382a1d4", "")],
    ),
    gap(
        "plumbing::checked_out_branches",
        "chained-head",
        "branches",
        NEW_BRANCHES_CHAIN,
        &[Lines(&["refs/heads/a"])],
    ),
    gap(
        "plumbing::checked_out_branches",
        "nonutf8-head",
        "branches",
        NEW_BRANCHES_NONUTF8,
        &[Classes(Refused, Value)],
    ),
    gap(
        "refs::ref_exists",
        "unborn",
        "refs/heads/dangle",
        NEW_DANGLING_SYMREF,
        &[Verdict("false", "true")],
    ),
    // branch_tracked_in_process (REFWATCH).
    gap(
        "tracking::branch_tracked_in_process",
        "big-config",
        "*",
        SESSION_F3,
        &[
            RefusalFor(
                "false",
                "Git config exceeds the tracking check's size limit",
            ),
            RefusalFor("true", "Git config exceeds the tracking check's size limit"),
        ],
    ),
    gap(
        "tracking::branch_tracked_in_process",
        "plain",
        "tracking before conditional include: side",
        DECIDED_TRACKING_INCLUDE_IF,
        TRACKING_INCLUDE_IF,
    ),
    gap(
        "tracking::branch_tracked_in_process",
        "plain",
        "a conditional include in common config: side",
        DECIDED_TRACKING_INCLUDE_IF,
        TRACKING_INCLUDE_IF,
    ),
    gap(
        "tracking::branch_tracked_in_process",
        "*",
        "main through a conditional include: main",
        DECIDED_TRACKING_INCLUDE_IF,
        TRACKING_INCLUDE_IF,
    ),
    gap(
        "tracking::branch_tracked_in_process",
        "*",
        "main through a conditional include: side",
        DECIDED_TRACKING_INCLUDE_IF,
        TRACKING_INCLUDE_IF,
    ),
    gap(
        "tracking::branch_tracked_in_process",
        "*",
        "main through a conditional include: nope",
        DECIDED_TRACKING_INCLUDE_IF,
        TRACKING_INCLUDE_IF,
    ),
    gap(
        "tracking::branch_tracked_in_process",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "tracking::branch_tracked_in_process",
        "bare",
        "*",
        DECIDED_BARE,
        &[Classes(Value, Refused)],
    ),
    // A HEAD naming a non-UTF-8 branch.
    //
    // Where a ref may be named so, git commits through it (a root commit
    // on that unborn branch); commit_at refuses. APFS refuses the name,
    // so git refuses too and the sides agree there.
    Gap {
        only: Only::NonUtf8Names,
        ..gap(
            "commit::commit_at",
            "nonutf8-head",
            "*",
            NEW_NONUTF8_HEAD,
            &[Verdict("made", "refused")],
        )
    },
    gap(
        "refs::rev_verify",
        "nonutf8-head",
        "*",
        NEW_NONUTF8_HEAD,
        ABSENT_REFUSED,
    ),
    gap(
        "plumbing::commit_head",
        "nonutf8-head",
        "*",
        NEW_NONUTF8_HEAD,
        ABSENT_REFUSED,
    ),
    gap(
        "lib::ObjectReader::info",
        "nonutf8-head",
        "*",
        NEW_NONUTF8_HEAD,
        ABSENT_REFUSED,
    ),
    gap(
        "lib::ObjectReader::contents",
        "nonutf8-head",
        "*",
        NEW_NONUTF8_HEAD,
        ABSENT_REFUSED,
    ),
    gap(
        "lib::ObjectReader::tree",
        "nonutf8-head",
        "*",
        NEW_NONUTF8_HEAD,
        ABSENT_REFUSED,
    ),
    gap(
        "source::SourceRepo::head_commit",
        "nonutf8-head",
        "HEAD",
        NEW_NONUTF8_HEAD,
        ABSENT_REFUSED,
    ),
    gap(
        "source::SourceRepo::resolve_commit",
        "nonutf8-head",
        "*",
        NEW_NONUTF8_HEAD,
        ABSENT_REFUSED,
    ),
    gap(
        "hand_edits::checkout_paths",
        "nonutf8-head",
        "*",
        NEW_NONUTF8_HEAD,
        &[Classes(Value, Refused), Path],
    ),
    // git can't resolve HEAD, so the range is git's; mdkg-git refuses it.
    gap(
        "history::range_messages",
        "nonutf8-head",
        "refs/heads/main..HEAD",
        NEW_NONUTF8_HEAD,
        &[Path],
    ),
    gap(
        "source::SourceRepo::range_messages",
        "nonutf8-head",
        "refs/heads/side..HEAD",
        NEW_NONUTF8_HEAD,
        &[Path],
    ),
    // A HEAD holding garbage: through the worktree check ...
    gap(
        "refs::rev_verify",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "refs::commit_of",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "lib::has_ref",
        "invalid-head",
        "*",
        DOCTOR_F5,
        &[Verdict("false", "true")],
    ),
    gap(
        "refs::symbolic_ref",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "refs::ref_exists",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "refs::tree_entry_kind",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap("refs::subtree", "invalid-head", "*", DOCTOR_F5, GIT_REFUSES),
    gap(
        "plumbing::commit_head",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "discover::worktree_in_common",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "lib::ObjectReader::info",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "lib::ObjectReader::contents",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "lib::ObjectReader::tree",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "history::blobs_under",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap(
        "lib::common_dir",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    gap("lib::toplevel", "invalid-head", "*", DOCTOR_F5, GIT_REFUSES),
    gap(
        "lib::worktrees",
        "invalid-head",
        "*",
        DOCTOR_F5,
        GIT_REFUSES,
    ),
    // A full id the repository lacks (after the rows for a repository
    // git refuses, which take its probes first).
    gap(
        "refs::rev_verify",
        "*",
        "<missing>",
        NEW_MISSING_ID,
        &[Classes(Value, Absent)],
    ),
    // ... and through the common folder or SourceRepo::open.
    gap(
        "plumbing::answer",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "history::read",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        &[Lines(&["exit "])],
    ),
    gap(
        "history::commit_of_full",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "history::commits_with_prefix",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "history::in_history_of",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "history::ref_commit",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        &[Verdict("Absent", "Commit(")],
    ),
    gap(
        "history::ref_advance",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        &[Verdict("tip None", "tip Some(")],
    ),
    gap(
        "history::clean_remerge",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "lib::require_files_ref_storage",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "source::SourceRepo::object_format",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "source::SourceRepo::resolve_commit",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "source::SourceRepo::commit_of_full",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "source::SourceRepo::commits_with_prefix",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        GIT_REFUSES,
    ),
    gap(
        "source::SourceRepo::literal_ref",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        &[Verdict("Absent", "Commit(")],
    ),
    gap(
        "source::SourceRepo::ref_commit",
        "invalid-head",
        "*",
        NEW_GARBAGE_HEAD_COMMON,
        &[Classes(Absent, Value), Classes(Absent, Refused)],
    ),
    // checkout_paths' excludes and links.
    gap(
        "hand_edits::checkout_paths",
        "scoped-excludes",
        "global: notes",
        NEW_SCOPED_EXCLUDES,
        SCOPED,
    ),
    gap(
        "hand_edits::checkout_paths",
        "scoped-excludes",
        "xdg: notes",
        NEW_SCOPED_EXCLUDES,
        SCOPED,
    ),
    gap(
        "hand_edits::checkout_paths",
        "scoped-excludes",
        "system: notes",
        NEW_SCOPED_EXCLUDES,
        SCOPED,
    ),
    // A config over 1 MiB.
    gap(
        "hand_edits::checkout_paths",
        "big-config",
        "*",
        NEW_BIG_CONFIG_PATHS,
        &[Classes(Value, Refused), Path],
    ),
    gap("lib::own_config_value", "big-config", "*", SESSION_F3, BIG),
    gap("lib::own_config_values", "big-config", "*", SESSION_F3, BIG),
    gap("lib::own_config_keys", "big-config", "*", SESSION_F3, BIG),
    gap("config::own_entries", "big-config", "*", SESSION_F3, BIG),
    gap(
        "discover::worktree_in_common",
        "big-config",
        "its common",
        NEW_IN_COMMON_CONFIG,
        &[Classes(Value, Refused)],
    ),
    gap(
        "discover::worktree_in_common",
        "nonutf8-config",
        "its common",
        NEW_IN_COMMON_CONFIG,
        &[Classes(Value, Refused)],
    ),
    gap(
        "lib::require_files_ref_storage",
        "big-config",
        "*",
        NEW_BIG_STORAGE,
        BIG,
    ),
    // A shallow clone, which the hardened git reads through.
    gap(
        "history::in_history_of",
        "shallow",
        "*",
        NEW_SHALLOW,
        &[Lines(&["["])],
    ),
    gap(
        "source::SourceRepo::in_history_of",
        "shallow",
        "*",
        NEW_SHALLOW,
        &[Lines(&["["])],
    ),
    gap(
        "source::SourceRepo::resolve_commit",
        "shallow",
        "HEAD~1",
        NEW_SHALLOW,
        &[Classes(Value, Absent)],
    ),
    // One date's commits, ordered.
    gap(
        "hand_edits::path_history",
        "merges",
        "refs/heads/main..refs/heads/criss d.md,c.md max 10",
        NEW_PATH_ORDER,
        &[Exact(
            "40a82213a93c129847c7c14d7ab18fb30ca8ed69\n884c1b773319b7e5015bd72dd69e55d532eaa446",
            "884c1b773319b7e5015bd72dd69e55d532eaa446\n40a82213a93c129847c7c14d7ab18fb30ca8ed69",
        )],
    ),
    // Documented fail-closed refusals: permanent (root, 2026-11-21).
    gap(
        "refs::rev_verify",
        "torn-ref",
        "refs/heads/broken",
        DECIDED_TORN,
        &[Classes(Absent, Refused)],
    ),
    gap(
        "refs::ref_exists",
        "torn-ref",
        "refs/heads/broken",
        DECIDED_TORN,
        &[Classes(Value, Refused)],
    ),
    gap(
        "history::commit_of_full",
        "torn-ref",
        "refs/heads/broken",
        DECIDED_TORN,
        &[Classes(Absent, Refused)],
    ),
    gap(
        "history::ref_commit",
        "torn-ref",
        "refs/heads/broken",
        DECIDED_TORN,
        &[Classes(Value, Refused)],
    ),
    gap(
        "plumbing::answer",
        "torn-ref",
        "show-ref --verify --quiet refs/heads/broken",
        DECIDED_TORN,
        TORN_SHOW_REF,
    ),
    gap(
        "plumbing::answer",
        "torn-ref",
        "for-each-ref --format=%(refname) refs/heads/ refs/tags/",
        DECIDED_TORN,
        TORN_REF_NAMES,
    ),
    gap(
        "plumbing::answer",
        "torn-ref",
        "for-each-ref --format=%(refname) refs/heads/",
        DECIDED_TORN,
        TORN_REF_NAMES,
    ),
    gap(
        "plumbing::answer",
        "torn-ref",
        "for-each-ref --format=%(refname)%00%(objectname) refs/heads/",
        DECIDED_TORN,
        TORN_REF_IDS,
    ),
    gap(
        "history::read",
        "torn-ref",
        "show-ref --verify --quiet refs/heads/broken",
        DECIDED_TORN,
        TORN_SHOW_REF,
    ),
    gap(
        "history::read",
        "torn-ref",
        "for-each-ref --format=%(refname) refs/heads/ refs/tags/",
        DECIDED_TORN,
        TORN_REF_NAMES,
    ),
    gap(
        "history::read",
        "torn-ref",
        "for-each-ref --format=%(refname) refs/heads/",
        DECIDED_TORN,
        TORN_REF_NAMES,
    ),
    gap(
        "lib::common_dir",
        "bare",
        "*",
        DECIDED_BARE,
        &[Classes(Value, Refused)],
    ),
    gap(
        "lib::worktrees",
        "bare",
        "*",
        DECIDED_BARE,
        &[Classes(Value, Refused)],
    ),
    gap(
        "lib::code_main_ref",
        "bare",
        "*",
        DECIDED_BARE,
        &[Classes(Value, Refused)],
    ),
    gap(
        "source::SourceRepo::object_format",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::head_commit",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::resolve_commit",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::commit_message",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::range_messages",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::read",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::read_regular_file",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::versions",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::ref_commit",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::commits_with_prefix",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::literal_ref",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::commit_of_full",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::own_commits",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::code_main_ref",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::in_history_of",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::has_commit",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::drop_ref",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
    gap(
        "source::SourceRepo::pin",
        "reftable",
        "*",
        DECIDED_REFTABLE,
        REFTABLE,
    ),
];

/// A bare repository's branch update: the branch's and HEAD's log entries.
const BARE_MAIN: &[Differs] = &[LogEntriesMissing(&["HEAD", "refs/heads/main"])];
const BARE_X: &[Differs] = &[LogEntriesMissing(&["refs/mdkg/x"])];
const BARE_FRESH: &[Differs] = &[LogEntriesMissing(&["refs/heads/fresh"])];
#[cfg(test)]
const HEAD_LOG: &[Differs] = &[LogEntriesMissing(&["HEAD"])];
const ABSENT_REFUSED: &[Differs] = &[Classes(Absent, Refused)];
/// git won't open the repository; mdkg-git answers it.
const GIT_REFUSES: &[Differs] = &[Classes(Refused, Value), Classes(Refused, Absent)];
const SCOPED: &[Differs] = &[Lines(&["notes/c.gex"])];
/// Each read is the open's refusal; a probe declared a git fallback
/// (a name it leaves to git) is refused in process too.
const REFTABLE: &[Differs] = &[Classes(Value, Refused), Classes(Absent, Refused), Path];
const BIG: &[Differs] = &[Classes(Value, Refused), Classes(Absent, Refused)];

/// Fails on a row naming a primitive no parity test claims (or one the
/// registry doesn't list as a parity primitive), a repository that isn't
/// a corpus specification, or nothing it excuses: such a row could never
/// be found stale by the probes.
pub fn check_rows(claims: &[&[&str]], specs: &[&str]) {
    let bad = row_problems(GAPS, claims, specs);
    assert!(bad.is_empty(), "bad gap rows:\n{}", bad.join("\n"));
}

/// What's wrong with `rows`, one line each.
fn row_problems(rows: &[Gap], claims: &[&[&str]], specs: &[&str]) -> Vec<String> {
    let claimed = |p: &str| claims.iter().any(|c| c.contains(&p));
    let parity = |p: &str| {
        super::registry::REGISTRY
            .iter()
            .any(|(name, kind)| *name == p && *kind == super::registry::Kind::Parity)
    };
    let mut bad = Vec::new();
    for g in rows {
        if !claimed(g.primitive) || !parity(g.primitive) {
            bad.push(format!(
                "{} | {}: no parity test claims the primitive",
                g.primitive, g.label
            ));
        }
        if g.repo != "*" && !specs.contains(&g.repo) {
            bad.push(format!(
                "{} | {}: no corpus specification {}",
                g.primitive, g.label, g.repo
            ));
        }
        let owned = match g.finding.owner {
            Owner::Task(task, _) => task.starts_with("task-") && task.len() == 41,
            Owner::Question(q) => q.starts_with("Maintainer question #"),
            Owner::Ruling => g.finding.text.starts_with("DECISION (root, "),
        };
        if !owned
            || (g.finding.text.starts_with("DECISION") && !matches!(g.finding.owner, Owner::Ruling))
        {
            bad.push(format!(
                "{} | {} | {}: names no owner task (a DECISION row names its ruling)",
                g.primitive, g.repo, g.label
            ));
        }
        if g.differs.is_empty() {
            bad.push(format!(
                "{} | {} | {}: excuses nothing",
                g.primitive, g.repo, g.label
            ));
        }
        if g.repo == "*" && g.label == "*" {
            bad.push(format!(
                "{}: a row may not name every probe of a primitive",
                g.primitive
            ));
        }
    }
    bad
}

/// The row check's own check: planted rows with no owner task, an owner
/// that isn't a task id, and a DECISION naming a task instead of its
/// ruling each fail it.
pub fn planted_rows_fail(claims: &[&[&str]], specs: &[&str]) {
    const NO_TASK: &Finding = &Finding {
        text: "GITPARITY new: planted",
        owner: Owner::Ruling,
    };
    const NOT_AN_ID: &Finding = &Finding {
        text: "GITPARITY new: planted",
        owner: Owner::Task("GITGAPS", 1),
    };
    const DECISION_AS_TASK: &Finding = &Finding {
        text: "DECISION (root, planted)",
        owner: Owner::Task(GITGAPS, 0),
    };
    for finding in [NO_TASK, NOT_AN_ID, DECISION_AS_TASK] {
        let row = gap("refs::rev_verify", "plain", "HEAD", finding, HEAD_LOG);
        let bad = row_problems(std::slice::from_ref(&row), claims, specs);
        assert!(
            bad.iter().any(|b| b.contains("names no owner task")),
            "{}: {bad:?}",
            finding.text
        );
    }
}

/// A stopped commit may leave no loose objects. Missing HEAD log entries
/// and changes to the raw HEAD file are both unexcused.
pub fn named_commit_strays_and_head_changes_are_unexcused() {
    use super::probe::{Outcome, excused};
    use super::writes::{
        BEFORE_MISSING_BLOB, EARLIER_BLOB, OBJECTS_AT_HAND_OFF, OBJECTS_AT_REFUSAL,
    };

    let named = "commit::commit_at";
    let id = "1".repeat(40);
    for (case, suffix, prefix) in [
        (
            "a.md and a sub/b.md with a CR",
            OBJECTS_AT_HAND_OFF,
            EARLIER_BLOB,
        ),
        ("a.md and sub/b.md", OBJECTS_AT_REFUSAL, BEFORE_MISSING_BLOB),
    ] {
        let label = format!("{case}: {suffix}");
        let git = Outcome::Value(String::new());
        let ours = Outcome::Value(format!("{prefix}a.md {id}"));
        assert!(!excused(named, "plain", &label, Some((git, Some(ours)))));
    }

    let git = || Outcome::Value("made\nlogs:\nHEAD: commit\nHEAD files:\n  HEAD: ref\n".to_owned());
    let missing_log_excused = |head: &str| {
        excused(
            named,
            "plain",
            "a changed a.md",
            Some((
                git(),
                Some(Outcome::Value(format!(
                    "made\nlogs:\n\nHEAD files:\n  HEAD: {head}"
                ))),
            )),
        )
    };
    for head in ["ref\n", "ref\r\n", "ref", &id] {
        assert!(!missing_log_excused(head));
    }
}

/// Test the platform gate at the same ref path the non-UTF-8 fixture
/// describes. The alternate answers were recorded with Git's files
/// backend on Linux, where this literal byte name is accepted.
pub fn non_utf8_gate_matches_fixture(corpus: &super::corpus::Corpus) {
    use super::fixtures::{Case, Cases};
    use super::probe::Outcome;
    use std::os::unix::ffi::OsStrExt as _;
    let repo = corpus
        .repos
        .iter()
        .find(|r| r.name == "plain")
        .expect("plain repository");
    let copy = repo.copy("gate");
    let head = super::inputs::Facts::of(repo)
        .head
        .expect("plain's HEAD commit");
    let branch = copy
        .repo
        .common
        .join(std::ffi::OsStr::from_bytes(b"refs/heads/caf\xe9"));
    let wrote = std::fs::write(&branch, format!("{head}\n")).is_ok();
    assert_eq!(wrote, Only::NonUtf8Names.holds());
    if wrote {
        assert!(branch.is_file());
    }

    let mut native = Cases::for_names("commit_named", true);
    let mut restricted = Cases::for_names("commit_named", false);
    let mut labels = Vec::new();
    for line in include_str!("fixtures/non-utf8.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [label, code, id] = fields[..] else {
            panic!("invalid raw-name fixture row: {line}");
        };
        labels.push(label);
        let answer = |cases: &mut Cases| {
            let Case::Answer(_, Outcome::Value(state)) =
                cases.take("commit::commit_at", "nonutf8-head", label)
            else {
                panic!("{label}: missing named-commit fixture");
            };
            state
        };
        assert!(answer(&mut restricted).starts_with("refused\n"), "{label}");
        let state = answer(&mut native);
        assert_eq!(
            state
                .rsplit_once(super::writes::HEAD_FILES_SECTION)
                .map(|(_, head)| head),
            Some("  HEAD: ref: refs/heads/caf\\xe9\n"),
            "{label}: recorded HEAD must retain the literal ref name"
        );
        if code == "0" {
            assert!(state.starts_with("made\n"), "{label}");
            assert!(
                state.contains(&format!("refs/heads/caf\\xe9 {id} ")),
                "{label}: missing recorded ref"
            );
        } else {
            assert_ne!(code.parse::<i32>().expect("recorded Git exit code"), 0);
            assert_eq!(id, "-");
            assert!(state.starts_with("refused\n"), "{label}");
        }
    }
    assert_eq!(
        labels,
        super::writes::NAMED
            .iter()
            .map(|case| case.label)
            .collect::<Vec<_>>()
    );
}

#[test]
fn read_gap_waivers_reject_unrelated_answers() {
    use super::probe::{Outcome, excused};
    let answer = |git: &str, ours: &str| {
        Some((
            Outcome::Value(git.to_owned()),
            Some(Outcome::Value(ours.to_owned())),
        ))
    };
    let latest = "aa6032248135598ed39d3737c427ccb0f382a1d4";
    let versions = |result| {
        excused(
            "source::SourceRepo::versions",
            "chained-head",
            "a.md max 1",
            answer(latest, result),
        )
    };
    assert!(versions(""));
    assert!(!versions("invented commit"));

    let refs = |op, label, reason: &str| {
        excused(
            op,
            "torn-ref",
            label,
            Some((
                Outcome::Value(r#"exit 1: """#.to_owned()),
                Some(Outcome::Refused(reason.to_owned())),
            )),
        )
    };
    let show = "show-ref --verify --quiet refs/heads/broken";
    for op in ["plumbing::answer", "history::read"] {
        assert!(refs(op, show, TORN_READ_ERROR));
        assert!(!refs(op, show, "unrelated refusal"));
        assert!(!refs(
            op,
            "show-ref --verify --quiet refs/heads/main",
            TORN_READ_ERROR
        ));
    }

    let git = "40a82213a93c129847c7c14d7ab18fb30ca8ed69\n884c1b773319b7e5015bd72dd69e55d532eaa446";
    let ours = "884c1b773319b7e5015bd72dd69e55d532eaa446\n40a82213a93c129847c7c14d7ab18fb30ca8ed69";
    let order = |want, actual| {
        excused(
            "hand_edits::path_history",
            "merges",
            "refs/heads/main..refs/heads/criss d.md,c.md max 10",
            answer(want, actual),
        )
    };
    assert!(order(git, ours));
    assert!(!order("another\nreorder", "reorder\nanother"));
}

/// F17: with the NonUtf8Names row held active (as on Linux), the gap
/// excuses commit_at's refusal verdict on nonutf8-head, and a refusal
/// that left index.lock (or anything else) behind still fails: its probe
/// is one no row excuses.
pub fn refusal_state_is_unexcused(corpus: &super::corpus::Corpus) {
    use super::probe::{Outcome, Report, excused_by};
    use super::writes::{REFUSAL_LEFT, refusal_left};
    let repo = corpus
        .repos
        .iter()
        .find(|r| r.name == "nonutf8-head")
        .expect("the nonutf8-head repository");
    let named = "commit::commit_at";
    let case = "a changed a.md";
    let verdict = Some((
        Outcome::Value("made\nHEAD:\ntree x".to_owned()),
        Some(Outcome::Value("refused\nHEAD:\n".to_owned())),
    ));
    assert!(
        excused_by(GAPS.iter(), named, "nonutf8-head", case, verdict),
        "the gated row, held active, excuses the refusal's verdict"
    );
    let before = "HEAD:\nindex:\nstatus:\nrefs:\nlocks:\nlogs:\n";
    let leaked = "HEAD:\nindex:\nstatus:\nrefs:\nlocks:\nindex.lock\nlogs:\n";
    let label = format!("{case}: {REFUSAL_LEFT}");
    assert!(
        !excused_by(
            GAPS.iter(),
            named,
            "nonutf8-head",
            &label,
            Some((
                Outcome::Value(before.to_owned()),
                Some(Outcome::Value(leaked.to_owned()))
            )),
        ),
        "no row, gated or not, names the refusal's state"
    );
    let mut report = Report::default();
    refusal_left(&mut report, repo, case, before, before);
    assert_eq!(report.failed(), 0, "an unchanged copy passes");
    refusal_left(&mut report, repo, case, before, leaked);
    assert_eq!(report.failed(), 1, "a leftover index.lock fails");
    // A HEAD sent to another unborn branch, read from a real copy: every
    // field `cat-file commit HEAD` gives is alike, the HEAD file isn't.
    let copy = repo.copy("refusal");
    let kept = |r: &super::corpus::Repo| {
        super::writes::kept(r, "refused")
            .split_once('\n')
            .map(|(_, rest)| rest.to_owned())
            .unwrap_or_default()
    };
    let before = kept(&copy.repo);
    std::fs::write(copy.repo.git_dir.join("HEAD"), b"ref: refs/heads/other\n").expect("HEAD");
    let after = kept(&copy.repo);
    refusal_left(&mut report, repo, case, &before, &after);
    assert_eq!(
        report.failed(),
        2,
        "a HEAD sent to another unborn branch fails"
    );
}
