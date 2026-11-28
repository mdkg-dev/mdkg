//! `mdkg-api`'s round-trip tables (its `op/replies.rs`) for the
//! operations `mdkg-run` owns: every reply the CLI decodes to print its
//! text, and every request it builds itself, survives a JSON round trip,
//! checked by the same code on instances from each type's own schema.

// Its request-by-hand check is the API table's alone.
#[allow(dead_code)]
#[path = "../../mdkg-api/src/op/replies/round_trip.rs"]
#[macro_use]
mod round_trip;

use round_trip::{reply, request};

#[test]
fn every_reply_the_cli_decodes_round_trips() {
    use crate::agents::*;
    let mut wrong = Vec::new();
    each! { reply, wrong:
        events::EventsData,
        prepare::PrepareData,
        status::StatusData,
        stop::StopData,
        turns::TurnsData,
        use_key::UseKeyData,
    }
    assert!(
        wrong.is_empty(),
        "replies that don't round-trip:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn every_request_the_cli_builds_round_trips() {
    let mut wrong = Vec::new();
    each! { request, wrong:
        crate::install::command::InstallRequest,
    }
    assert!(
        wrong.is_empty(),
        "requests that don't round-trip:\n{}",
        wrong.join("\n")
    );
}
