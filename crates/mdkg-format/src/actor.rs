//! Actor and mailbox names: the one grammar every kernel check of a
//! person (`human:<name>`), an actor or a mailbox calls. mdkg-api
//! re-exports it as `mdkg_api::actor`; the crates below it (the store,
//! presence, the launcher) call it here.
//!
//! A person is the exact lowercase `human:` and a name of 1 to 120 of
//! `a-z`, `0-9`, `.`, `_`, `-` and `:` ([`is_person`]), the rule the
//! ledger classes a person by and `msg send` holds a `human:` mailbox to.
//! Any other spelling of `human:` is no person, and is refused wherever a
//! name is checked ([`check_mailbox`], [`check_actor`]): a guard that must
//! fail closed tests [`has_person_prefix`], which takes every spelling.

use crate::diag::{Code, Diagnostic};
use crate::program::BIN;

/// The prefix of a person's name.
pub const PERSON_PREFIX: &str = "human:";

/// The prefix of a name from another graph: mail relayed in from one is
/// stored with its sender as `graph:<graph_id>/<actor>`. No local name may
/// start with it, in any case, so a local name can never be read as another
/// graph's.
pub const GRAPH_PREFIX: &str = "graph:";

/// The hint every `graph:` refusal gives.
pub const GRAPH_HINT: &str = "`graph:<graph_id>/<actor>` names an actor in another graph; \
     choose a name without the `graph:` prefix";

/// A refused actor or mailbox name: always a usage error (mdkg-graph's
/// `GraphError` converts it as one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActorError {
    /// Boxed, as `GraphError` holds it.
    pub diagnostic: Box<Diagnostic>,
}

impl ActorError {
    fn new(code: Code, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self {
            diagnostic: Box::new(Diagnostic::error(code, message).with_hint(hint)),
        }
    }
}

/// Whether `m` starts with `prefix`, in any case.
pub fn has_prefix(m: &str, prefix: &str) -> bool {
    m.get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

/// A name of 1 to `max` bytes, each character `allowed`.
pub fn is_name(s: &str, max: usize, allowed: impl Fn(char) -> bool) -> bool {
    !s.is_empty() && s.len() <= max && s.chars().all(allowed)
}

/// A role or person's name: lowercase, so it reads the same as the role's
/// lease, whose scope ignores case. 1 to 120 of `a-z`, `0-9`, `.`, `_`,
/// `-` and `:`.
pub fn is_lower_name(name: &str) -> bool {
    is_name(name, 120, |c| {
        c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-' | ':')
    })
}

/// Whether `actor` is a person: the exact lowercase `human:` and a name
/// [`is_lower_name`] takes. Any other spelling is no person.
pub fn is_person(actor: &str) -> bool {
    actor.strip_prefix(PERSON_PREFIX).is_some_and(is_lower_name)
}

/// Whether a name claims to be a person's: `human:` in any case, well
/// formed or not. A refusal or a turn guard tests this, so a spelling the
/// ledger doesn't admit never slips past it; standing as a person comes
/// only from [`is_person`].
pub fn has_person_prefix(m: &str) -> bool {
    has_prefix(m, PERSON_PREFIX)
}

/// Whether a mailbox keeps a person's protection: the lowercase `human:`
/// and anything after it. The store's holds, its channel-member
/// protection, supersession, expiry, purge and masking take this rule,
/// never [`is_person`]: a delivery an older build made to a legacy
/// `human:<name>` that isn't well formed (`human:Ana`, a bare `human:`)
/// keeps the protection it had. It protects mail and grants nothing; who
/// counts as a person is [`is_person`] alone.
pub fn is_protected_person_mailbox(m: &str) -> bool {
    m.starts_with(PERSON_PREFIX)
}

/// [`is_protected_person_mailbox`] as an SQL expression over `column`,
/// built from [`PERSON_PREFIX`], so the store's SQL and Rust take the one
/// rule.
pub fn protected_person_sql(column: &str) -> String {
    format!(
        "substr({column}, 1, {}) = '{PERSON_PREFIX}'",
        PERSON_PREFIX.len()
    )
}

/// Whether a name starts with `graph:`, in any case.
pub fn names_another_graph(name: &str) -> bool {
    has_prefix(name, GRAPH_PREFIX)
}

/// Refuses a recipient token that begins with `-`: it looks like a CLI flag
/// (such as `--body`, `-x`, or `-`) rather than a mailbox name.
pub fn check_not_flag_shaped(m: &str) -> Result<(), ActorError> {
    if m.starts_with('-') {
        return Err(ActorError::new(
            Code::RecipientFlagShaped,
            "a recipient cannot begin with `-`: it looks like a flag, not a mailbox",
            "pass a valid mailbox name to `--to` (never a flag-shaped token starting with `-`); nothing was sent",
        ));
    }
    Ok(())
}

/// A mailbox: an actor, `role:<name>` or `human:<name>` (lowercase), of
/// printable ASCII `A-Z a-z 0-9 . _ : @ -` (no spaces or commas). `run:*` is
/// a turn, not a mailbox.
pub fn check_mailbox(m: &str) -> Result<(), ActorError> {
    // Printable ASCII only, with no comma: a name can't hide characters
    // (blank-looking or right-to-left ones) or a second name in a label.
    if !is_name(m, 128, |c| {
        c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '@' | '-')
    }) {
        return Err(ActorError::new(
            Code::MsgBadId,
            "that isn't a valid mailbox name",
            "a mailbox is 1 to 128 of A-Z, a-z, 0-9, `.`, `_`, `:`, `@` and `-`",
        ));
    }
    if has_prefix(m, "run:") {
        return Err(ActorError::new(
            Code::MsgBadId,
            "run:* is a turn, not a mailbox",
            "send to the agent's own mailbox, or to a role it holds",
        ));
    }
    for prefix in ["role:", PERSON_PREFIX] {
        if has_prefix(m, prefix) && !(m.starts_with(prefix) && is_lower_name(&m[prefix.len()..])) {
            return Err(ActorError::new(
                Code::MsgBadId,
                "that isn't a valid mailbox name",
                format!("a {prefix}<name> mailbox is lowercase a-z, 0-9, `.`, `_`, `-` and `:`"),
            ));
        }
    }
    Ok(())
}

/// Refuses an actor named like a human, a role, a turn, mdkg or another
/// graph's actor (in any case): a role is read only by holding its lease,
/// only specific operations allow a human actor, and `graph:*` names an actor
/// elsewhere.
pub fn check_actor(actor: &str) -> Result<(), ActorError> {
    if has_person_prefix(actor) {
        return Err(ActorError::new(
            Code::MsgHumanActor,
            "this command can't run as a human:* mailbox. Outside agent turns a named \
             human can abandon a session with `session transition`. The hint covers messaging",
            "an agent acts as itself, and a human's answer goes in a `decision` it sends; \
             a human may only ack, read (`msg inbox|wait|thread`), leave a channel and send mail (`msg send`, outside agent turns)",
        ));
    }
    if has_prefix(actor, "mdkg:") {
        return Err(ActorError::new(
            Code::MsgReservedActor,
            "mdkg:* is reserved for launcher-generated records",
            "act as yourself; only the launcher writes receipt mail",
        ));
    }
    if names_another_graph(actor) {
        return Err(ActorError::new(
            Code::MsgReservedActor,
            "graph:* names an actor in another graph, never one here",
            GRAPH_HINT,
        ));
    }
    if has_prefix(actor, "role:") || has_prefix(actor, "run:") {
        return Err(ActorError::new(
            Code::MsgReservedActor,
            "an actor can't be named role:* or run:*",
            format!("act as yourself, and take a role with `{BIN} claim role:<name>`"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ledger's grammar, the exact lowercase `human:` and 1 to 120
    /// of `a-z 0-9 . _ - :`.
    #[test]
    fn a_person_is_the_lowercase_human_and_a_lower_name() {
        let longest = format!("human:{}", "a".repeat(120));
        for person in [
            "human:peer",
            "human:peer.example",
            "human:operator",
            "human:a:b",
            "human:a_b-c.1",
            longest.as_str(),
        ] {
            assert!(is_person(person), "{person}");
            assert!(has_person_prefix(person), "{person}");
            assert!(check_mailbox(person).is_ok(), "{person}");
        }
        let too_long = format!("human:{}", "a".repeat(121));
        for not in [
            "human:Ana",
            "HUMAN:peer",
            "Human:peer",
            "human:",
            "human:a,b",
            "human:two names",
            "human:peer@host",
            "human:peer\u{202e}",
            too_long.as_str(),
            "peer",
            "role:reviewer",
            "graph:g/human:peer",
        ] {
            assert!(!is_person(not), "{not:?} isn't a person");
        }
    }

    /// Every spelling of `human:` claims to be a person, so a guard that
    /// tests it fails closed; only [`is_person`]'s spelling is one, and
    /// [`check_mailbox`] refuses every other.
    #[test]
    fn any_spelling_of_human_claims_a_person() {
        for claim in ["human:Ana", "HUMAN:peer", "Human:", "human:"] {
            assert!(has_person_prefix(claim), "{claim}");
            assert!(!is_person(claim), "{claim}");
            let e = check_mailbox(claim).expect_err(claim);
            assert_eq!(e.diagnostic.code, Code::MsgBadId, "{claim}");
            let e = check_actor(claim).expect_err(claim);
            assert_eq!(e.diagnostic.code, Code::MsgHumanActor, "{claim}");
        }
        for other in ["humans:x", "peer", "huma"] {
            assert!(!has_person_prefix(other), "{other}");
        }
    }

    /// Protection is wider than standing: a legacy lowercase `human:`
    /// mailbox keeps it, and no other spelling gains it.
    #[test]
    fn protection_keeps_every_lowercase_human_mailbox() {
        for kept in ["human:peer", "human:Ana", "human:", "human:a b"] {
            assert!(is_protected_person_mailbox(kept), "{kept}");
        }
        for not in ["Human:y", "HUMAN:peer", "peer", "role:human:x"] {
            assert!(!is_protected_person_mailbox(not), "{not}");
        }
        assert_eq!(
            protected_person_sql("d.mailbox"),
            "substr(d.mailbox, 1, 6) = 'human:'"
        );
    }

    #[test]
    fn reserved_actors_are_refused_in_any_case() {
        assert_eq!(
            check_actor("human:peer").unwrap_err().diagnostic.code,
            Code::MsgHumanActor
        );
        for name in ["mdkg:x", "MDKG:x", "graph:x", "Graph:", "role:x", "RUN:x"] {
            let e = check_actor(name).expect_err(name);
            assert_eq!(e.diagnostic.code, Code::MsgReservedActor, "{name}");
        }
        for name in ["peer", "a-control", "codex:pr19", "my-graph:x"] {
            assert!(check_actor(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn mailboxes_are_printable_names_and_never_turns() {
        for ok in [
            "peer",
            "role:reviewer",
            "codex:pr19-4226245",
            "a@b",
            "graph:x",
        ] {
            assert!(check_mailbox(ok).is_ok(), "{ok}");
        }
        let too_long = "a".repeat(129);
        for bad in [
            "",
            "a b",
            "a,b",
            "run:x",
            "RUN:x",
            "role:Reviewer",
            too_long.as_str(),
        ] {
            assert!(check_mailbox(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn flag_shaped_recipients_are_refused_with_typed_code() {
        for flag in [
            "-",
            "-x",
            "--body",
            "--kind",
            "-bob",
            "--to",
            "--secret-token",
        ] {
            let err = check_not_flag_shaped(flag).expect_err(flag);
            assert_eq!(err.diagnostic.code, Code::RecipientFlagShaped, "{flag}");
            if flag.len() > 1 {
                assert!(!err.diagnostic.message.contains(flag), "{flag}");
            }
        }
        for ok in ["alice", "peer-root", "role:reviewer", "human:person", "a-b"] {
            assert!(check_not_flag_shaped(ok).is_ok(), "{ok}");
        }
    }
}
