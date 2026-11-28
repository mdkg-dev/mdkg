//! The kernel's checkout-changes export (task 1a04 R5;
//! docs/design/checkout-changes.md §1 and §7): a checkout's changes, and
//! the lease audit over them, read in process only. No process starts, a
//! layout the in-process reads don't answer is a typed refusal and never
//! handed to git, and a budget refusal is never a partial answer. Every
//! host's stop audit (the CLI's, Omni's) calls [`audit`]; nothing reads the
//! process's environment here: [`changes`] places its checkout with no
//! trust pins and in-process discovery only, and [`audit`] with the room's
//! own inputs, checking the checkout afresh (never a check another room
//! left), so one room's placement never answers for another's.

use std::path::{Path, PathBuf};

use mdkg_git::Conversion;
use mdkg_git::walk::Class;

use super::inputs::Inputs;
use super::{CheckoutChanges, Layout, Limit, Refusal};
use crate::hook::builtins::AuditRefusal;
use crate::hook::live::Budget;

/// The changes of the checkout at `checkout` under `budget`, as `git status
/// --porcelain=v1 --untracked-files=all --ignored=matching` sorts them:
/// staged, unstaged and flagged, untracked, ignored (an ignored folder as
/// one entry, never read) and nested repositories (one entry each). A
/// changed file whose status depends on git's conversion refuses
/// ([`Layout::Conversion`]): this read claims git's exact answer. It takes
/// no room inputs, so it reads none: no trust pins, no caller home for
/// config includes, no main-ref override, and discovery in process only,
/// for the whole read, a moved checkout's recheck included (1a04 review V2
/// F21).
pub fn changes(checkout: &Path, budget: &Budget) -> Result<CheckoutChanges, Refusal> {
    let trust = mdkg_git::WorktreeTrust::default();
    scoped(&trust, false, None, None, || {
        let checked = placed(checkout, &trust)?;
        mdkg_git::walk::changes(
            &checked,
            Conversion::Exact,
            mdkg_git::walk::CHECKOUT_CLASSES,
            budget,
        )
    })
}

/// `read` with exactly these request inputs, and none of the process's:
/// the trust pins, the discovery answer, the caller's home (for config
/// includes) and the main-ref override (`None`: the configured main).
fn scoped<T>(
    trust: &mdkg_git::WorktreeTrust,
    discovery_overridden: bool,
    home: Option<&Path>,
    main_ref: Option<&str>,
    read: impl FnOnce() -> T,
) -> T {
    mdkg_git::with_worktree_trust(trust, || {
        mdkg_git::with_discovery_overridden(discovery_overridden, || {
            mdkg_git::discover::with_include_home(home, || mdkg_git::with_main_ref(main_ref, read))
        })
    })
}

/// The machine profile's keys for the stop audit's checkout budget, each a
/// whole number above 0, in [`Budget`]'s field order. An absent or null key
/// keeps the kernel's default ([`Budget::DEFAULT`]).
pub const BUDGET_KEYS: [&str; 8] = [
    "checkout_entries",
    "checkout_depth",
    "checkout_names",
    "checkout_name_bytes",
    "checkout_index_entries",
    "checkout_hashed_bytes",
    "checkout_rule_bytes",
    "checkout_patterns",
];

/// The checkout budget the values of [`BUDGET_KEYS`] set, in order, each
/// read by `number`; a value that isn't a whole number above 0 is an error
/// naming its key.
pub(crate) fn budget_from_profile<T>(
    values: [Option<T>; 8],
    number: impl Fn(T) -> Option<u64>,
) -> Result<Budget, String> {
    let d = Budget::DEFAULT;
    let defaults = [
        d.entries,
        d.depth as u64,
        d.names,
        d.bytes,
        d.index_entries,
        d.hashed_bytes,
        d.rule_bytes,
        d.patterns,
    ];
    let mut read = [0u64; 8];
    for (i, value) in values.into_iter().enumerate() {
        read[i] = match value {
            None => defaults[i],
            Some(value) => number(value).filter(|n| *n > 0).ok_or_else(|| {
                format!("profile {}: must be a whole number above 0", BUDGET_KEYS[i])
            })?,
        };
    }
    let [
        entries,
        depth,
        names,
        bytes,
        index_entries,
        hashed_bytes,
        rule_bytes,
        patterns,
    ] = read;
    Ok(Budget {
        entries,
        depth: usize::try_from(depth)
            .map_err(|_| format!("profile {}: is too large", BUDGET_KEYS[1]))?,
        names,
        bytes,
        index_entries,
        hashed_bytes,
        rule_bytes,
        patterns,
    })
}

/// Why [`audit`] gave no answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditError {
    /// The checkout read refused: a layout, its budget, a moved top.
    Refused(Refusal),
    /// The repository or its leases couldn't be read.
    Lease(String),
    /// The repository's leases are held by an external lease authority,
    /// which only a process it starts can ask (R9).
    Delegated,
    /// A changed path's name isn't UTF-8, so no lease scope names it.
    NotUtf8,
}

impl AuditError {
    /// The stop audit's typed refusal for this error, its text supplied by
    /// code (never a path or a raw error): one kind per layout or limit, so
    /// a session is told once per kind (dec-01a211d9-e132).
    pub fn refusal(&self) -> AuditRefusal {
        let (kind, text) = match self {
            AuditError::Lease(_) => ("leases_unavailable", "the leases could not be checked"),
            AuditError::Delegated => (
                "leases_delegated",
                "the repository's leases are held by an external lease authority, which the audit doesn't start",
            ),
            AuditError::NotUtf8 => (
                "name_not_utf8",
                "a changed path's name isn't UTF-8, so no lease can name it",
            ),
            AuditError::Refused(refused) => match refused {
                Refusal::Unanswered { layout, .. } => match layout {
                    Layout::Reftable => ("reftable", "the repository keeps its refs in reftable"),
                    Layout::SparseIndex => ("sparse_index", "the checkout has a sparse index"),
                    Layout::Submodule => ("submodule", "the checkout contains a submodule"),
                    Layout::IntentToAdd => (
                        "intent_to_add",
                        "the checkout's index holds an intent-to-add entry",
                    ),
                    Layout::SymlinksOff => (
                        "symlinks_off",
                        "the repository switches symbolic links off (core.symlinks=false)",
                    ),
                    Layout::Head => ("head", "HEAD names no commit and no unborn branch"),
                    Layout::Conversion => (
                        "conversion",
                        "a changed file's status depends on git's conversion",
                    ),
                    Layout::ExcludesFile => (
                        "excludes_file",
                        "the repository's config sets core.excludesFile",
                    ),
                    Layout::IgnoreFile => (
                        "ignore_file",
                        "an ignore file is a FIFO, a socket or a device",
                    ),
                    Layout::Discovery => ("discovery", "only git's discovery places this checkout"),
                    Layout::NestedLink => (
                        "nested_link",
                        "a nested repository's marker is a link, which the audit doesn't follow",
                    ),
                },
                Refusal::Incomplete { limit, .. } => match limit {
                    Limit::Entries => (
                        "budget_entries",
                        "the checkout holds more entries than the audit reads",
                    ),
                    Limit::Depth => (
                        "budget_depth",
                        "the checkout's folders nest deeper than the audit reads",
                    ),
                    Limit::Names | Limit::Bytes => (
                        "budget_names",
                        "the checkout has more changed paths than the audit lists",
                    ),
                    Limit::IndexEntries => (
                        "budget_index",
                        "the checkout's index is larger than the audit reads",
                    ),
                    Limit::HashedBytes => (
                        "budget_hashed",
                        "the checkout's changed files are larger than the audit hashes",
                    ),
                    Limit::RuleBytes | Limit::Patterns => (
                        "budget_rules",
                        "the checkout's ignore rules are larger than the audit reads",
                    ),
                },
                Refusal::Moved { .. } => (
                    "moved",
                    "the checkout was moved or re-created while it was read",
                ),
                Refusal::Descriptors => ("descriptors", "the process is out of file descriptors"),
                Refusal::Special { .. } | Refusal::Unreadable { .. } => (
                    "unreadable",
                    "a file or folder in the checkout could not be read",
                ),
            },
        };
        AuditRefusal { kind, text }
    }
}

/// The turn-end audit (the stop hook's `lease.audit`): the scopes of the
/// checkout's changed paths that `inputs`' actor holds no lease on, sorted
/// and each once. `root` is the graph's folder, opened with `inputs`; the
/// changes read are its worktree's staged, unstaged and untracked paths and
/// nested repositories, under `budget`. A file whose status depends on
/// git's conversion counts as changed (dec-01a211d9-e2fe), and ignored
/// paths don't count. The coordinator store is opened once for every
/// path; `now` is the host's clock.
///
/// Every step reads `inputs`, never the process: its trust pins, its
/// discovery answer, its home (for config includes) and its main ref (the
/// lease half's observation; 1a04 review V2 F19). The placement and
/// the walk start no process: a discovery override, or a placement that
/// would need git, is
/// [`Layout::Discovery`]; leases a lease authority holds are
/// [`AuditError::Delegated`]; a name that isn't UTF-8 is
/// [`AuditError::NotUtf8`], never merged into another by a lossy
/// conversion.
pub fn audit(
    root: &Path,
    inputs: &Inputs,
    now: fn() -> u64,
    budget: &Budget,
) -> Result<Vec<String>, AuditError> {
    scoped(
        &inputs.trust,
        inputs.git_discovery_overridden,
        inputs.env.home.as_deref(),
        inputs.env.main_ref.as_deref(),
        || audit_in(root, inputs, now, budget),
    )
}

fn audit_in(
    root: &Path,
    inputs: &Inputs,
    now: fn() -> u64,
    budget: &Budget,
) -> Result<Vec<String>, AuditError> {
    let discovery = || {
        AuditError::Refused(Refusal::Unanswered {
            layout: Layout::Discovery,
            at: PathBuf::new(),
        })
    };
    // An override is git's to answer, before any check is looked up
    // (review 1 F4).
    if inputs.git_discovery_overridden {
        return Err(discovery());
    }
    // A cold open that would ask git is the typed refusal (review 1 F2).
    let opened = mdkg_git::children::without_spawn(|| -> Result<_, AuditError> {
        let repo = inputs
            .repo(root)
            .map_err(|e| AuditError::Lease(e.diagnostic.message))?;
        let checkout = placed(&repo.top, &inputs.trust).map_err(AuditError::Refused)?;
        // Asking an authority starts it (review 1 F3).
        let delegated = super::authority::find(&repo, &inputs.env)
            .map_err(|e| AuditError::Lease(e.diagnostic.message))?
            .is_some();
        Ok((repo, checkout, delegated))
    });
    let (repo, checkout, delegated) = opened.map_err(|_| discovery())??;
    if delegated {
        return Err(AuditError::Delegated);
    }
    // One budget for the whole audit: the folder reads the lease half
    // makes draw on what this read leaves (codex-5 V4 #1).
    let (found, left) = mdkg_git::walk::changes_left(
        &checkout,
        Conversion::Changed,
        &[Class::Untracked, Class::Nested],
        &mdkg_git::walk::everywhere,
        budget,
    )
    .map_err(AuditError::Refused)?;
    let mut paths = found
        .tracked
        .staged
        .iter()
        .chain(&found.tracked.unstaged)
        .chain(&found.untracked)
        .chain(&found.nested)
        .map(|p| p.to_str().map(str::to_owned).ok_or(AuditError::NotUtf8))
        .collect::<Result<Vec<String>, AuditError>>()?;
    paths.sort();
    paths.dedup();
    // The lease half is `holds`' own check; a folder lease's folder is read
    // in process under what's left of the same budget (V2 and V3 F18).
    let mut unleased = super::holds::unheld(&repo, inputs, &paths, now, &left)?;
    unleased.sort();
    unleased.dedup();
    Ok(unleased)
}

/// The worktree at `dir`, checked afresh with exactly `trust` (never a
/// check another call left), with no process started: a checkout only
/// git's discovery places is [`Layout::Discovery`]. It runs in its
/// caller's [`scoped`] inputs.
fn placed(dir: &Path, trust: &mdkg_git::WorktreeTrust) -> Result<mdkg_git::Checkout, Refusal> {
    match mdkg_git::children::without_spawn(|| mdkg_git::check_worktree_with_trust(dir, trust)) {
        Ok(Ok(checkout)) => Ok(checkout),
        _ => Err(Refusal::Unanswered {
            layout: Layout::Discovery,
            at: PathBuf::new(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{AuditError, audit};
    use crate::leases::inputs::Inputs;

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(root: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// A committed graph with three untracked files.
    fn fixture() -> Fixture {
        let root = std::env::temp_dir().join(format!("mdkg-audit-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join(".mdkg")).expect("graph folder");
        let fx = Fixture(std::fs::canonicalize(root).expect("fixture path"));
        std::fs::write(fx.0.join(".mdkg/config.json"), "{}").expect("graph config");
        git(&fx.0, &["init", "-q", "-b", "main"]);
        git(&fx.0, &["add", "-A"]);
        git(
            &fx.0,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                "fixture",
            ],
        );
        for name in ["a", "b", "c"] {
            std::fs::write(fx.0.join(name), "x\n").expect("untracked file");
        }
        fx
    }

    fn inputs() -> Inputs {
        Inputs {
            actor: Some("lane-a".into()),
            actor_named: true,
            clock: mdkg_ops::Clock {
                now_ms: 0,
                lease_ttl_ms: crate::store::DEFAULT_TTL_MS,
            },
            env: Default::default(),
            git_config_files: Some(Vec::new()),
            own_merge_driver: None,
            ref_context: None,
            admission: Default::default(),
            local_store_failure: None,
            trust: Default::default(),
            git_discovery_overridden: false,
        }
    }

    /// The coordinator store is opened once for every changed path (review
    /// 1 F17), and a discovery override refuses before anything is read
    /// (review 1 F4).
    #[test]
    fn the_audit_opens_the_store_once_and_refuses_an_override() {
        let fx = fixture();
        let before = crate::leases::holds::STORE_OPENS.with(std::cell::Cell::get);
        let unleased = audit(&fx.0, &inputs(), || 1, &mdkg_git::Budget::DEFAULT).unwrap();
        assert_eq!(unleased, ["a", "b", "c"]);
        let opened = crate::leases::holds::STORE_OPENS.with(std::cell::Cell::get) - before;
        assert_eq!(opened, 1, "one store open for three paths");
        let overridden = Inputs {
            git_discovery_overridden: true,
            ..inputs()
        };
        let refused = audit(&fx.0, &overridden, || 1, &mdkg_git::Budget::DEFAULT).unwrap_err();
        assert_eq!(refused.refusal().kind, "discovery");
        assert!(matches!(refused, AuditError::Refused(_)));
    }

    /// The audit reads its own main ref, never one the enclosing process
    /// or request set (review V2 F19): a host's override naming no branch
    /// leaves its answer unchanged.
    #[test]
    fn the_audit_reads_its_own_main_ref() {
        let fx = fixture();
        let answer = mdkg_git::with_main_ref(Some("refs/heads/not-here"), || {
            audit(&fx.0, &inputs(), || 1, &mdkg_git::Budget::DEFAULT)
        });
        assert_eq!(answer.unwrap(), ["a", "b", "c"]);
    }

    /// The machine profile's checkout keys set the budget; an absent or
    /// null key keeps the default, and anything but a whole number above 0
    /// is an error naming its key (review V2 F11).
    #[test]
    fn the_checkout_budget_comes_from_the_machine_profile() {
        let fx = fixture();
        let profile = fx.0.join("machine.json");
        let read = |text: &str| {
            std::fs::write(&profile, text).unwrap();
            crate::host::checkout_budget(|name| {
                (name == "MDKG_MACHINE_PROFILE").then(|| profile.clone().into_os_string())
            })
        };
        assert_eq!(read("{}").unwrap(), mdkg_git::Budget::DEFAULT);
        let set = read(r#"{"checkout_names": 3, "checkout_depth": 9, "checkout_patterns": null}"#)
            .unwrap();
        assert_eq!(
            set,
            mdkg_git::Budget {
                names: 3,
                depth: 9,
                ..mdkg_git::Budget::DEFAULT
            }
        );
        for bad in [r#"{"checkout_names": 0}"#, r#"{"checkout_names": "3"}"#] {
            assert!(read(bad).unwrap_err().contains("checkout_names"), "{bad}");
        }
    }

    fn now() -> u64 {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("a clock after the epoch");
        u64::try_from(since.as_millis()).expect("milliseconds that fit")
    }

    /// [`fixture`] with an empty `src/a.rs` committed and `lane-a`'s lease
    /// of the folder `src` claimed.
    fn leased_src() -> Fixture {
        let fx = fixture();
        std::fs::create_dir_all(fx.0.join("src")).expect("src");
        std::fs::write(fx.0.join("src/a.rs"), "").expect("src/a.rs");
        git(&fx.0, &["add", "src/a.rs"]);
        git(
            &fx.0,
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "-q",
                "-m",
                "src",
            ],
        );
        let kernel = crate::Kernel::new(crate::Options::default());
        let graph = kernel
            .open_with(
                &fx.0,
                crate::OpenOptions::default(),
                &crate::CallInputs::default(),
            )
            .expect("open");
        let caller = crate::Caller {
            actor: Some("lane-a".into()),
            ..crate::Caller::this_process()
        };
        let call = graph
            .call_via_with(
                caller,
                None,
                crate::Transport::Library,
                None,
                crate::CallInputs::default(),
            )
            .expect("call");
        let claimed: crate::Report<crate::leases::model::ClaimData> = call.run_as(
            "lease.claim",
            crate::leases::claim::ClaimRequest {
                target: "src".into(),
                ..Default::default()
            },
        );
        assert_eq!(claimed.failure, None, "{:?}", claimed.diagnostics);
        for name in ["b.rs", "c.rs", "d.rs"] {
            std::fs::write(fx.0.join("src").join(name), "new\n").expect("a change");
        }
        fx
    }

    fn folder_reads() -> u64 {
        crate::leases::repo::FOLDER_READS.with(std::cell::Cell::get)
    }

    /// A folder whose listing errs (two index names differing only in
    /// case) is read once for every path it covers, its remainder kept
    /// (review V5 F26).
    #[test]
    fn a_folder_listing_error_is_read_once_an_audit() {
        let fx = leased_src();
        git(
            &fx.0,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "100644,e69de29bb2d1d6434b8b29ae775ad8c2e48c5391,src/A.rs",
            ],
        );
        let (listed, _) =
            crate::leases::repo::folder_listing(&fx.0, "src", &mdkg_git::Budget::DEFAULT)
                .expect("a listing");
        assert!(
            listed
                .as_ref()
                .is_err_and(|e| e.contains("differ only in case")),
            "{listed:?}"
        );
        let before = folder_reads();
        let answer = audit(&fx.0, &inputs(), now, &mdkg_git::Budget::DEFAULT);
        assert_eq!(folder_reads() - before, 1, "one listing for four paths");
        // The listing's error keeps the lease, as before.
        assert_eq!(answer.unwrap(), ["a", "b", "c"]);
    }

    /// After a folder read refuses, the audit refuses with it and reads no
    /// folder again (review V5 F26).
    #[test]
    fn a_folder_refusal_ends_the_audits_folder_reads() {
        let fx = leased_src();
        let checkout = mdkg_git::checked_worktree(&fx.0).expect("a checkout");
        let with = |entries| mdkg_git::Budget {
            entries,
            ..mdkg_git::Budget::DEFAULT
        };
        let needed = (1..10_000)
            .find(|n| {
                mdkg_git::walk::changes(
                    &checkout,
                    mdkg_git::Conversion::Changed,
                    &[
                        mdkg_git::walk::Class::Untracked,
                        mdkg_git::walk::Class::Nested,
                    ],
                    &with(*n),
                )
                .is_ok()
            })
            .expect("the checkout read fits a budget");
        let before = folder_reads();
        let refused = audit(&fx.0, &inputs(), now, &with(needed)).unwrap_err();
        assert!(
            matches!(
                refused,
                AuditError::Refused(mdkg_git::Refusal::Incomplete {
                    limit: mdkg_git::Limit::Entries,
                    ..
                })
            ),
            "{refused:?}"
        );
        assert_eq!(folder_reads() - before, 1, "one listing for three paths");
    }
}
