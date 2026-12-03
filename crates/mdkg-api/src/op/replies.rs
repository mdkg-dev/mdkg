//! Every reply the CLI prints from decoded data, and every request it
//! builds itself, survives a JSON round trip (P2CLI-MAIN R2a): the CLI
//! runs each operation through `Call::run`, gets the reply as JSON, and
//! decodes it back into the operation's data type to print its text; a
//! request the CLI builds is encoded to the body `Call::run` decodes.
//!
//! The instances come from each type's own schema (the one `mdkg schema`
//! publishes for a reply; the request schema for a request), so a field
//! added later is covered without touching this table: for each type, an
//! instance with every property and one with only the required ones
//! (each list in the first holds one item of each shape), with each
//! `oneOf`/`anyOf` alternative and enum value taken in turn until every
//! one has been. Each reply must decode and encode back to the same JSON;
//! each request must encode back to the instance it decoded from.

#[macro_use]
pub(super) mod round_trip;

use round_trip::{body_round_trips, reply, reply_as, request};
use serde_json::json;

#[test]
fn every_reply_the_cli_decodes_round_trips() {
    use crate::*;
    let mut wrong = Vec::new();
    each! { reply, wrong:
        agents::list::ListData,
        backup::RestoreData,
        backup::SnapshotData,
        backup::SnapshotsData,
        chain::AnchorData,
        chain::ExportData,
        chain::VerifyData,
        changes::ChangedPathsData,
        code_main::ContainsData,
        code_main::ObserveData,
        code_main::ReceiptData,
        code_main::WaveData,
        derived::IndexData,
        entries::ops::StandingData,
        entries::records::GateData,
        entries::records::LandingData,
        entries::records::ListOutput,
        entries::records::ShowData,
        events::wait::WaitData,
        graph_write::CheckoutSyncData,
        graph_write::CommitData,
        guard::GuardData,
        init::InitData,
        leases::changeset::AbandonData,
        leases::changeset::SyncData,
        leases::model::ClaimData,
        leases::model::LeaseStatsData,
        leases::model::ReleaseOutput,
        leases::model::RenewData,
        leases::request::LeaseRequestData,
        mail::AckData,
        mail::ChannelListData,
        mail::DecisionsData,
        mail::DigestData,
        mail::InboxData,
        mail::ListData,
        mail::PendingData,
        mail::SendData,
        mail::ThreadData,
        mail::health::HealthData,
        mail::health::StatsData,
        mail::reads::AnsweredData,
        pack::PackData,
        queue::ClaimData,
        queue::ListData,
        queue::MovedData,
        queue::ShowData,
        queue::SummaryData,
        record::copy::EditData,
        record::copy::SaveData,
        records::ListData,
        records::ShowData,
        requirements::ListOutput,
        scratch::PathData,
        search::SearchData,
        session::BootData,
        session::ListData,
        session::MovedData,
        session::ShowData,
        session::TouchData,
        source::AddData,
        source::DiffData,
        source::FetchData,
        source::OutdatedData,
        source::StatusData,
        source::UpdateData,
        validate::ValidateData,
        walks::CriticalPathData,
        walks::EdgesData,
        walks::ReadyData,
        mdkg_session::install::InstallReport,
    }
    // Their JSON is the flattened data's; the fields beside it are the
    // text printer's alone.
    reply_as::<leases::model::HoldsData, leases::holds::HoldsOutput>("HoldsOutput", &mut wrong);
    reply_as::<leases::model::StatusData, leases::status::StatusOutput>("StatusOutput", &mut wrong);
    assert!(
        wrong.is_empty(),
        "replies that don't round-trip:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn every_request_the_cli_builds_round_trips() {
    use crate::*;
    let mut wrong = Vec::new();
    each! { request, wrong:
        init::InitRequest,
        mail::acking::AckRequest,
        mail::reads::AnsweredRequest,
        mail::reads::ChannelListRequest,
        mail::reads::DecisionsRequest,
        mail::reads::DigestRequest,
        mail::reads::HealthRequest,
        mail::reads::InboxRequest,
        mail::reads::ListRequest,
        mail::reads::PendingRequest,
        mail::reads::ThreadRequest,
        mail::reads::WaitRequest,
        mail::sending::SendRequest,
    }
    // `node edit` and `node save` publish no request schema: their
    // instances by hand, each field given and each left out.
    for body in [
        json!({"id": "x"}),
        json!({"id": "x", "dir": "d", "discard": true}),
    ] {
        body_round_trips::<record::copy::EditRequest>("EditRequest", body, &mut wrong);
    }
    for body in [
        json!({"id": "x"}),
        json!({"id": "x", "dir": "d", "content": "c", "preimage": "p", "request_id": "r"}),
    ] {
        body_round_trips::<record::copy::SaveRequest>("SaveRequest", body, &mut wrong);
    }
    assert!(
        wrong.is_empty(),
        "requests that don't round-trip:\n{}",
        wrong.join("\n")
    );
}
