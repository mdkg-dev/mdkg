//! The close gate's severity threshold for rejected findings and fix
//! checks (P2PARAMS). Any open, reopened or disputed finding blocks a
//! close, whatever its severity. The graph's committed
//! `coordination.close.blocking_severity` ([`Env::blocking_severity`])
//! defaults to `major` and can also include `minor`, or `minor` and
//! `info`. Findings with `blocker`, `major`, unset severity, or a word
//! outside the four (which ranks as `major`, RC3) always meet the
//! threshold.
//!
//! [`Env::blocking_severity`]: super::Env::blocking_severity

/// The severity from which findings block when the graph's config sets
/// none: `blocker` and `major` ones block, and so does one with no
/// severity, read as [`super::DEFAULT_SEVERITY`].
pub const DEFAULT_BLOCKING_SEVERITY: &str = "major";

/// How serious a finding's severity is: `blocker` 4, `major` (or none) 3,
/// `minor` 2, `info` 1. Any other word a finding may carry
/// ([`super::rules::check_severity`]), or one an older ledger stored, fails
/// closed as `major`, 3: a finding recorded `high` blocks.
pub(super) fn rank(severity: Option<&str>) -> u8 {
    match severity {
        Some("blocker") => 4,
        Some("minor") => 2,
        Some("info") => 1,
        Some(_) | None => 3,
    }
}

/// Whether `severity` meets the graph's `blocking` threshold (one of
/// [`BLOCKING_SEVERITIES`]). No word ranks below `info`: an unknown one
/// meets every threshold, as `major` does.
pub(super) fn blocks(severity: Option<&str>, blocking: &str) -> bool {
    rank(severity) >= rank(Some(blocking))
}

/// The values the setting may take: the default and the two that add
/// severities. `blocker` isn't one: it would let a major finding past.
pub const BLOCKING_SEVERITIES: [&str; 3] = ["major", "minor", "info"];

/// The setting `value` names, as one of [`BLOCKING_SEVERITIES`]; none for
/// anything else, which the config's reader refuses.
pub fn blocking_severity_named(value: &str) -> Option<&'static str> {
    BLOCKING_SEVERITIES.into_iter().find(|s| *s == value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blocker, major, unset severity and any other word (ranked as
    /// major, RC3 R5) meet the default threshold; minor and info don't.
    #[test]
    fn the_default_blocks_blocker_major_unset_and_unknown_words() {
        for (severity, blocked) in [
            (Some("blocker"), true),
            (Some("major"), true),
            (None, true),
            (Some("minor"), false),
            (Some("info"), false),
            (Some("nit"), true),
            (Some("high"), true),
        ] {
            assert_eq!(
                blocks(severity, DEFAULT_BLOCKING_SEVERITY),
                blocked,
                "{severity:?}"
            );
        }
    }

    /// A configured severity only adds to what blocks: every value the
    /// setting takes still blocks a blocker, a major, an unset severity
    /// (review 1 F2) and a word outside the ranked four (RC3 R5).
    /// `blocker`, which would drop major, isn't a value.
    #[test]
    fn a_configured_severity_only_adds_to_what_blocks() {
        assert!(blocks(Some("minor"), "minor"));
        assert!(!blocks(Some("info"), "minor"));
        assert!(blocks(Some("info"), "info"));
        for value in BLOCKING_SEVERITIES {
            let blocking = blocking_severity_named(value).expect(value);
            for always in [
                Some("blocker"),
                Some("major"),
                None,
                Some("nit"),
                Some("high"),
            ] {
                assert!(blocks(always, blocking), "{value}: {always:?}");
            }
        }
        assert_eq!(blocking_severity_named("minor"), Some("minor"));
        for bad in ["blocker", "", "Major", "nit", "critical"] {
            assert_eq!(blocking_severity_named(bad), None, "{bad}");
        }
    }

    /// RC3 R5, R6 and N4: the four words keep their ranks, no severity (and
    /// an empty one an older ledger might hold) is major's 3, and every
    /// other word, in any case, ranks as major, so it blocks at the
    /// default and at every value the setting takes; a minor blocks only
    /// from `minor` down, an info only at `info`.
    #[test]
    fn an_unknown_severity_word_ranks_and_blocks_as_major() {
        for (severity, want) in [
            (Some("blocker"), 4),
            (Some("major"), 3),
            (None, 3),
            (Some(""), 3),
            (Some("minor"), 2),
            (Some("info"), 1),
        ] {
            assert_eq!(rank(severity), want, "{severity:?}");
        }
        for word in [
            "high", "critical", "nit", "low", "Major", "BLOCKER", "sev-1",
        ] {
            assert_eq!(rank(Some(word)), rank(Some("major")), "{word}");
            for value in BLOCKING_SEVERITIES {
                assert!(blocks(Some(word), value), "{word} at {value}");
            }
        }
        for (severity, at_major, at_minor, at_info) in
            [("minor", false, true, true), ("info", false, false, true)]
        {
            assert_eq!(blocks(Some(severity), "major"), at_major, "{severity}");
            assert_eq!(blocks(Some(severity), "minor"), at_minor, "{severity}");
            assert_eq!(blocks(Some(severity), "info"), at_info, "{severity}");
        }
    }
}
