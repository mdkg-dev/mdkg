//! A reviewer session's lane, bound to the reviewer agent that opens it.
//!
//! A lane is a token the caller names, so one reviewer could hold two live
//! sessions on a task under two spellings of itself. When the actor
//! opening a `reviewer` session is a committed reviewer agent, its lane is
//! its own name: one it leaves out defaults to that name, and any other is
//! refused (`api.actor_not_allowed`). Any other actor (the agent service
//! opening a managed session for a reviewer, a person) names the lane as
//! before. This doesn't decide who the actor is: the call does.

use mdkg_coord_sqlite::session::REVIEWER;
use mdkg_format::Code;
use mdkg_graph::GraphError;
use mdkg_ops::GraphRef as _;
use mdkg_session::Role;

use crate::Call;

/// The lane `session.open` records for a session of `kind` that `actor`
/// opens with `lane`: unchanged unless `kind` is `reviewer` and `actor` is
/// a committed reviewer agent, whose lane is its own name.
pub(super) fn bound(
    call: &Call,
    actor: &str,
    kind: &str,
    lane: Option<&str>,
) -> Result<Option<String>, GraphError> {
    if kind.trim() != REVIEWER || mdkg_format::actor::is_person(actor) {
        return Ok(lane.map(str::to_string));
    }
    // A checkout that commits no graph yet has no agents; any other
    // failure to read the definitions refuses.
    let reviewer = match mdkg_session::orchestration::authority_or_absent(call.root())
        .map_err(mdkg_session::RunError::into_graph_error)?
    {
        None => false,
        Some(authority) => crate::agents::definition::records(&authority)?
            .get(actor)
            .is_some_and(|r| r.role == Some(Role::Reviewer)),
    };
    bind(actor, reviewer, lane)
}

/// [`bound`]'s rule, once it knows whether `actor` is a committed reviewer
/// agent.
fn bind(actor: &str, reviewer: bool, lane: Option<&str>) -> Result<Option<String>, GraphError> {
    match lane {
        _ if !reviewer => Ok(lane.map(str::to_string)),
        None => Ok(Some(actor.to_string())),
        Some(given) if given == actor => Ok(Some(given.to_string())),
        Some(_) => Err(GraphError::usage(
            Code::ApiActorNotAllowed,
            format!(
                "a reviewer agent's session runs in its own lane: `{actor}`, \
                 or leave the lane out"
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::bind;

    /// F6: a committed reviewer agent can't open a second live session on
    /// a task under another spelling of itself; its lane is its name.
    #[test]
    fn a_reviewer_agents_lane_is_its_own_name() {
        assert_eq!(
            bind("r-neon-1", true, None).expect("defaults"),
            Some("r-neon-1".into())
        );
        assert_eq!(
            bind("r-neon-1", true, Some("r-neon-1")).expect("its own"),
            Some("r-neon-1".into())
        );
        for other in ["neon", "r_neon_1", "r-astra-1"] {
            let refused = bind("r-neon-1", true, Some(other)).expect_err(other);
            assert_eq!(
                refused.diagnostic.code,
                mdkg_format::Code::ApiActorNotAllowed
            );
        }
        // Anyone else (the service opening a managed session) names it.
        assert_eq!(
            bind("orchestrator", false, Some("r-neon-1")).expect("service"),
            Some("r-neon-1".into())
        );
        assert_eq!(bind("orchestrator", false, None).expect("none"), None);
    }
}
