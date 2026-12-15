//! The answers of `core-memory call`: what became of one model call, as
//! one line.
//!
//! A line holds IDs, counts, times and words from fixed sets, with the
//! reference and the actor an operator gave. It holds nothing of what was
//! sent and nothing a model or a provider wrote.

use core_memory_store_postgres::{CallOutcome, Resolution};
use serde_json::{Value, json};

/// What a caller should take from the command's exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// The finding given is the one on record.
    Recorded,
    /// The call is being made. The same command may do it once the call's
    /// lease has run out.
    Later,
    /// The workspace has no call with that ID.
    NotFound,
    /// Nothing was recorded, and asking again as things are will not
    /// change that. The line says why.
    Not,
}

/// How an attempt to record a finding stands, for the exit status.
pub fn standing(resolution: Resolution) -> Standing {
    match resolution {
        Resolution::Resolved | Resolution::Unchanged => Standing::Recorded,
        Resolution::InFlight => Standing::Later,
        Resolution::UnknownCall => Standing::NotFound,
        Resolution::Conflicts
        | Resolution::NotThisCall
        | Resolution::NoRequestId
        | Resolution::OutcomeKnown => Standing::Not,
    }
}

/// One call: its receipt, how it ended as the engine recorded it
/// (`result`), what an operator found (`resolution`), and the outcome that
/// follows from the two (`effective`).
///
/// `open` says that what became of the call is not known: it is being
/// made, nobody has accounted for it, or its result and the finding
/// disagree. `resolvable` says whether a finding could ever be recorded
/// for it: only a call that carried its ID can be matched to a record kept
/// outside the engine. `work` counts what the engine still has queued for
/// what the call was reading. A token count the provider never gave is
/// null, never zero.
pub fn describe(call: &CallOutcome) -> Value {
    json!({
        "workspace": call.workspace,
        "seq": call.seq,
        "call_id": call.call_id,
        "purpose": call.purpose.as_str(),
        "attempt": call.attempt,
        "repairs": call.repairs,
        "destination": call.destination,
        "binding": call.binding_id,
        "binding_rev": call.binding_rev,
        "model": call.model,
        "reserved_tokens": call.reserved_tokens,
        "permitted_at": call.permitted_at,
        "held_until": call.held_until,
        "request_id_header": call.request_id_header,
        "resolvable": call.request_id_header.is_some(),
        "result": call.result.map(|result| result.as_str()),
        "input_tokens": call.input_tokens,
        "output_tokens": call.output_tokens,
        "finished_at": call.finished_at,
        "resolution": call.resolution.as_ref().map(|found| json!({
            "finding": found.finding.as_str(),
            "evidence": found.evidence.as_str(),
            "reference": found.reference,
            "actor": found.actor,
            "resolved_at": found.resolved_at,
        })),
        "effective": call.effective.as_str(),
        "open": call.effective.open(),
        "work": {
            "ready": call.work.ready,
            "held": call.work.held,
            "lapsed": call.work.lapsed,
            "failed": call.work.failed,
        },
    })
}

#[cfg(test)]
mod tests {
    use core_memory_contract::{CallId, Sha256Digest, Timestamp};
    use core_memory_core::store::{CallResult, Purpose};
    use core_memory_store_postgres::{CallResolution, Effective, Evidence, Finding, WorkOwed};

    use super::*;

    fn at(text: &str) -> Timestamp {
        Timestamp::parse(text).unwrap()
    }

    fn unanswered() -> CallOutcome {
        CallOutcome {
            workspace: "w1".into(),
            seq: 41,
            call_id: CallId("01234567-89ab-4def-8123-456789abcdef".parse().unwrap()),
            purpose: Purpose::PairRead,
            attempt: 1,
            repairs: None,
            destination: "judge.test:8080".into(),
            binding_id: "careful".into(),
            binding_rev: Sha256Digest([7; 32]),
            model: "a-model".into(),
            reserved_tokens: 7_345,
            permitted_at: at("2026-12-15T10:00:00Z"),
            held_until: Some(at("2026-12-15T10:10:00Z")),
            request_id_header: Some("x-client-request-id".into()),
            result: None,
            input_tokens: None,
            output_tokens: None,
            finished_at: None,
            resolution: None,
            effective: Effective::Unresolved,
            work: WorkOwed::default(),
        }
    }

    #[test]
    fn an_unanswered_call_is_open_and_keeps_its_reservation() {
        let call = unanswered();
        let line = describe(&call);
        assert_eq!(line["effective"], "unresolved");
        assert_eq!(line["open"], true);
        assert_eq!(line["resolvable"], true);
        assert_eq!(line["reserved_tokens"], 7_345);
        // What the provider never said is not a number.
        assert!(line["result"].is_null());
        assert!(line["input_tokens"].is_null());
        assert!(line["output_tokens"].is_null());
        assert!(line["resolution"].is_null());
    }

    #[test]
    fn a_finding_is_shown_beside_the_result_it_never_replaces() {
        let mut call = unanswered();
        call.result = Some(CallResult::InDoubt);
        call.finished_at = Some(at("2026-12-15T10:02:00Z"));
        call.resolution = Some(CallResolution {
            finding: Finding::NotProcessed,
            evidence: Evidence::ProviderRecord,
            reference: "case-0042".into(),
            actor: "operator".into(),
            resolved_at: at("2026-12-15T11:00:00Z"),
        });
        call.effective = Effective::Found(Finding::NotProcessed);
        let line = describe(&call);
        assert_eq!(line["result"], "in_doubt");
        assert_eq!(line["effective"], "not_processed");
        assert_eq!(line["open"], false);
        assert_eq!(line["resolution"]["evidence"], "provider_record");
        assert_eq!(line["resolution"]["reference"], "case-0042");
        assert_eq!(line["reserved_tokens"], 7_345);
    }

    #[test]
    fn a_call_that_carried_no_id_can_never_be_resolved() {
        let mut call = unanswered();
        call.request_id_header = None;
        call.held_until = None;
        let line = describe(&call);
        assert_eq!(line["resolvable"], false);
        assert_eq!(line["open"], true);
    }

    #[test]
    fn only_a_recorded_finding_exits_clean() {
        assert_eq!(standing(Resolution::Resolved), Standing::Recorded);
        assert_eq!(standing(Resolution::Unchanged), Standing::Recorded);
        assert_eq!(standing(Resolution::InFlight), Standing::Later);
        assert_eq!(standing(Resolution::UnknownCall), Standing::NotFound);
        for refused in [
            Resolution::Conflicts,
            Resolution::NotThisCall,
            Resolution::NoRequestId,
            Resolution::OutcomeKnown,
        ] {
            assert_eq!(standing(refused), Standing::Not);
        }
    }
}
