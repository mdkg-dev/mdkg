//! GITPARITY checks mdkg-git's reads, writes, refusals and fallback decisions
//! against recorded Git data ([`fixtures`]) on scratch repositories
//! ([`corpus`]). [`gaps`] names existing discrepancies with their owners.
//! [`registry`] requires a parity claim for every applicable public function.
//!
//! Each test runs in a scrubbed child of this binary ([`scrub`]): the real
//! user config is never read. A failing test prints every unexpected
//! verdict as `primitive | repo | probe | why`, the fields of a gap row.

mod config;
mod config_writes;
mod corpus;
mod fallbacks;
mod fixtures;
mod gaps;
mod hist;
mod inputs;
mod lossy;
mod objects;
mod probe;
mod record;
mod refs;
mod registry;
mod scrub;
mod shapes;
mod sources;
mod transport;
mod worktree;
mod writes;

use scrub::Home;

/// Runs `cases` over the corpus in a child scrubbed as `home`, and checks
/// the `claims` primitives were all probed.
fn parity(
    test: &str,
    home: Home,
    claims: &[&'static str],
    cases: impl FnOnce(&corpus::Corpus, &mut probe::Report),
) {
    scrub::run(test, home, || {
        transport::install();
        let corpus = corpus::get();
        let mut report = probe::Report::fixture(test);
        cases(corpus, &mut report);
        report.finish(claims);
        assert_eq!(
            mdkg_git::children::starts(mdkg_git::children::Kind::Git).started,
            0
        );
    });
}

const VERIFICATION_CLAIMS: &[&str] = &[
    "history::strict::VerificationHistory::range",
    "history::strict::VerificationHistory::contains",
    "history::strict::VerificationHistory::paths",
    "history::strict::VerificationHistory::clean_remerge",
];

/// The first-parent rows and changed paths recorded for these repositories
/// can be read by object ID even when their ref or history layout differs.
#[test]
fn verification_objects() {
    scrub::run("verification_objects", Home::Plain, || {
        let corpus = corpus::get();
        for (name, paths) in [
            ("plain", &["a.md", "sub/deep/run.sh"][..]),
            ("sha256", &["a.md", "sub/deep/run.sh"][..]),
            ("reftable", &["a.md", "sub/deep/run.sh"][..]),
            ("shallow", &["a.md", "sub/deep/run.sh"][..]),
            ("grafts", &["b.md"][..]),
        ] {
            let repo = corpus.repos.iter().find(|r| r.name == name).expect(name);
            let facts = inputs::Facts::of(repo);
            let head = facts.head.expect("recorded head");
            let parent = facts.parent.expect("recorded parent");
            mdkg_git::children::without_spawn(|| {
                let history =
                    mdkg_git::history::VerificationHistory::open(&repo.common).expect(name);
                let range = history.range(&parent, &head);
                if name == "shallow" {
                    // This captured depth-one clone marks HEAD itself shallow.
                    assert!(range.is_err());
                } else {
                    assert_eq!(
                        range.expect(name),
                        [(head.clone(), vec![parent.clone()])],
                        "{name}"
                    );
                }
                assert!(history.contains(&parent, &head).expect(name), "{name}");
                assert!(!history.contains(&head, &parent).expect(name), "{name}");
                assert_eq!(
                    history
                        .paths(Some(&parent), &head)
                        .expect(name)
                        .into_iter()
                        .collect::<Vec<_>>(),
                    paths,
                    "{name}"
                );
                assert!(!history.clean_remerge(&head, &[]).expect(name), "{name}");
                assert!(
                    history.range(&parent, &repo.missing_oid()).is_err(),
                    "{name}"
                );
            })
            .expect("verification must stay in process");
        }
    });
}

/// Every test's claims, for the registry's list check.
const CLAIMS: &[&[&str]] = &[
    VERIFICATION_CLAIMS,
    refs::REV_VERIFY_CLAIMS,
    refs::CLAIMS,
    refs::TREE_CLAIMS,
    objects::CLAIMS,
    shapes::ANSWER_CLAIMS,
    shapes::READ_CLAIMS,
    hist::CLAIMS,
    hist::TREE_CLAIMS,
    config::CLAIMS,
    config_writes::CLAIMS,
    worktree::CLAIMS,
    worktree::STATUS_CLAIMS,
    writes::UPDATE_CLAIMS,
    writes::COMMIT_CLAIMS,
    writes::REBUILD_CLAIMS,
    writes::NAMED_CLAIMS,
    hist::RANGE_CLAIMS,
    hist::MERGE_CLAIMS,
    sources::CLAIMS,
    sources::NAME_CLAIMS,
    sources::WRITE_CLAIMS,
];

#[test]
fn rev_verify() {
    parity(
        "rev_verify",
        Home::Plain,
        refs::REV_VERIFY_CLAIMS,
        refs::run_rev_verify,
    );
}

#[test]
fn refs() {
    parity("refs", Home::Plain, refs::CLAIMS, refs::run);
}

#[test]
fn trees() {
    parity("trees", Home::Plain, refs::TREE_CLAIMS, refs::run_trees);
}

#[test]
fn objects() {
    parity("objects", Home::Plain, objects::CLAIMS, objects::run);
}

/// Both shape lists in one test, so each row's staleness is judged over
/// every probe of the primitive.
#[test]
fn answer() {
    parity("answer", Home::Plain, shapes::ANSWER_CLAIMS, |c, r| {
        shapes::run_answer(c, r, false);
        shapes::run_answer(c, r, true);
    });
}

#[test]
fn history_read() {
    parity(
        "history_read",
        Home::Plain,
        shapes::READ_CLAIMS,
        shapes::run_read,
    );
}

#[test]
fn history() {
    parity("history", Home::Plain, hist::CLAIMS, hist::run);
}

#[test]
fn history_trees() {
    parity(
        "history_trees",
        Home::Plain,
        hist::TREE_CLAIMS,
        hist::run_trees,
    );
}

#[test]
fn config() {
    parity("config", Home::Plain, config::CLAIMS, config::run);
}

#[test]
fn config_writes() {
    parity(
        "config_writes",
        Home::Plain,
        config_writes::CLAIMS,
        config_writes::run,
    );
}

#[test]
fn worktree() {
    parity("worktree", Home::Plain, worktree::CLAIMS, worktree::run);
}

#[test]
fn status() {
    parity("status", Home::Plain, worktree::STATUS_CLAIMS, |c, r| {
        worktree::run_status(c, r, Home::Plain);
    });
}

/// `core.excludesFile` from the global config.
#[test]
fn status_global() {
    parity(
        "status_global",
        Home::Global,
        worktree::STATUS_CLAIMS,
        |c, r| {
            worktree::run_status(c, r, Home::Global);
        },
    );
}

/// `core.excludesFile` from the system config.
#[test]
fn status_system() {
    parity(
        "status_system",
        Home::System,
        worktree::STATUS_CLAIMS,
        |c, r| {
            worktree::run_status(c, r, Home::System);
        },
    );
}

#[test]
fn update_ref() {
    parity("update_ref", Home::Plain, writes::UPDATE_CLAIMS, |c, r| {
        writes::run_update(c, r, Home::Plain);
    });
}

/// `core.logAllRefUpdates` from the global config.
#[test]
fn update_ref_global() {
    parity(
        "update_ref_global",
        Home::Global,
        writes::UPDATE_CLAIMS,
        |c, r| {
            writes::run_update(c, r, Home::Global);
        },
    );
}

/// `core.logAllRefUpdates` from the system config.
#[test]
fn update_ref_system() {
    parity(
        "update_ref_system",
        Home::System,
        writes::UPDATE_CLAIMS,
        |c, r| {
            writes::run_update(c, r, Home::System);
        },
    );
}

#[test]
fn commit_tree() {
    parity(
        "commit_tree",
        Home::Plain,
        writes::COMMIT_CLAIMS,
        writes::run_commit,
    );
}

#[test]
fn commit_rebuild() {
    parity(
        "commit_rebuild",
        Home::Plain,
        writes::REBUILD_CLAIMS,
        |c, r| {
            writes::run_rebuild(c, r, Home::Plain);
        },
    );
}

/// With an ambient GIT_AUTHOR_DATE and GIT_COMMITTER_DATE: the rebuild
/// writes in process at its own second all the same.
#[test]
fn commit_rebuild_dated() {
    parity(
        "commit_rebuild_dated",
        Home::Dated,
        writes::REBUILD_CLAIMS,
        |c, r| {
            writes::run_rebuild(c, r, Home::Dated);
        },
    );
}

#[test]
fn commit_named() {
    parity(
        "commit_named",
        Home::Plain,
        writes::NAMED_CLAIMS,
        writes::run_named,
    );
}

#[test]
fn commit_named_preflight_is_write_free() {
    parity(
        "commit_named_preflight_is_write_free",
        Home::Plain,
        &[],
        writes::run_named_preflight,
    );
}

#[test]
fn history_ranges() {
    parity(
        "history_ranges",
        Home::Plain,
        hist::RANGE_CLAIMS,
        hist::run_ranges,
    );
}

#[test]
fn history_merges() {
    parity(
        "history_merges",
        Home::Plain,
        hist::MERGE_CLAIMS,
        hist::run_merges,
    );
}

#[test]
fn source_reads() {
    parity("source_reads", Home::Plain, sources::CLAIMS, sources::run);
}

#[test]
fn source_names() {
    parity(
        "source_names",
        Home::Plain,
        sources::NAME_CLAIMS,
        sources::run_names,
    );
}

#[test]
fn source_writes() {
    parity(
        "source_writes",
        Home::Plain,
        sources::WRITE_CLAIMS,
        sources::run_writes,
    );
}

/// `core.logAllRefUpdates` from `$XDG_CONFIG_HOME/git/config`.
#[test]
fn update_ref_xdg() {
    parity(
        "update_ref_xdg",
        Home::Xdg,
        writes::UPDATE_CLAIMS,
        |c, r| {
            writes::run_update(c, r, Home::Xdg);
        },
    );
}

/// `core.logAllRefUpdates` from the command scope (`GIT_CONFIG_COUNT`).
/// Parity is against the hardened reference git, which clears
/// `GIT_CONFIG_COUNT`, so neither side takes the command scope.
#[test]
fn update_ref_command() {
    parity(
        "update_ref_command",
        Home::Command,
        writes::UPDATE_CLAIMS,
        |c, r| {
            writes::run_update(c, r, Home::Command);
        },
    );
}

/// `core.excludesFile` from `$XDG_CONFIG_HOME/git/config`.
#[test]
fn status_xdg() {
    parity("status_xdg", Home::Xdg, worktree::STATUS_CLAIMS, |c, r| {
        worktree::run_status(c, r, Home::Xdg);
    });
}

/// `core.excludesFile` from the command scope (`GIT_CONFIG_COUNT`).
/// Parity is against the hardened reference git, which clears
/// `GIT_CONFIG_COUNT`, so neither side takes the command scope.
#[test]
fn status_command() {
    parity(
        "status_command",
        Home::Command,
        worktree::STATUS_CLAIMS,
        |c, r| {
            worktree::run_status(c, r, Home::Command);
        },
    );
}

/// F4: an inherited child marker never reaches a probe or the real
/// config: it is refused before the scrub is bypassed.
#[test]
fn inherited_marker_is_refused() {
    scrub::inherited_marker_is_refused("inherited_marker_is_refused");
}

/// Every gap row names a claimed primitive, a corpus specification (or
/// `*`), what it excuses and its owner task (a DECISION row its ruling);
/// every fallback row a claimed primitive and a specification. Planted
/// rows without an owner fail the check.
#[test]
fn gap_rows_name_real_probes() {
    gaps::check_rows(CLAIMS, &corpus::spec_names());
    fallbacks::check_rows(CLAIMS, &corpus::spec_names());
    gaps::planted_rows_fail(CLAIMS, &corpus::spec_names());
}

/// No comparison decodes bytes lossily; only listed message sites may.
#[test]
fn no_lossy_comparisons() {
    lossy::check();
}

/// The recorded platform row uses the filesystem semantics of a ref name.
#[test]
fn non_utf8_gate() {
    parity("non_utf8_gate", Home::Plain, &[], |corpus, _| {
        gaps::non_utf8_gate_matches_fixture(corpus);
    });
}

/// F17: a refusal that left a write behind fails, even beside a gap row
/// on its verdict held active.
#[test]
fn refusal_state_is_unexcused() {
    scrub::run("refusal_state_is_unexcused", Home::Plain, || {
        transport::install();
        gaps::refusal_state_is_unexcused(corpus::get());
    });
}

#[test]
fn named_commit_strays_and_head_changes_are_unexcused() {
    gaps::named_commit_strays_and_head_changes_are_unexcused();
}

#[test]
fn blocked_streaming_launch_fails_the_probe_even_for_expected_refusals() {
    scrub::run(
        "blocked_streaming_launch_fails_the_probe_even_for_expected_refusals",
        Home::Plain,
        || {
            let corpus = corpus::get();
            let repo = corpus
                .repos
                .iter()
                .find(|repo| repo.traits.reftable)
                .expect("reftable");
            let mut report = probe::Report::default();
            report.check(
                "lib::ObjectReader::info",
                repo,
                "refusal expected",
                probe::Expect::Fallback,
                probe::Observed {
                    outcome: Some(probe::Outcome::Refused("launch blocked".to_owned())),
                    ran_git: true,
                    blocked_git: true,
                },
                probe::Outcome::Refused("invalid object name".to_owned()),
            );
            assert_eq!(report.failed(), 1);
        },
    );
}

/// R2: every public function of mdkg-git is in the registry, each
/// primitive with a parity test that claims it.
#[test]
fn registry_lists_every_public_function() {
    registry::check(CLAIMS);
}

/// R2's own check: a planted public function, and a dropped claim, fail.
#[test]
fn registry_refuses_an_unlisted_primitive() {
    registry::planted_fails(CLAIMS);
}
