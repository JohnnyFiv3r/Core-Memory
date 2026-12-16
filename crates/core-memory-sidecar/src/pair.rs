//! The answer of `core-memory read pair`: where one request to have the
//! judge read a pair an operator named stands, as one line.
//!
//! The line holds IDs, counts, times and keys of fixed sets. It holds no
//! text of either bead and nothing the judge wrote: a verdict is one of a
//! fixed set and an arrow is a key of the directory. Verdicts and edges
//! are given as the records `core-memory export` writes for them, under
//! the same keys, so a host that reads the export reads these the same
//! way and meets nothing here that the export will not give it again.

use core_memory_contract::Record;
use core_memory_core::store::{
    NominatedCall, NominatedCheck, NominatedState, Nomination, NominationRecord,
};
use core_memory_core::{PairRound, is_request_id};
use serde_json::{Value, json};

/// What a caller should take from the command's exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// What the judge said of the pair is stored.
    Judged,
    /// Nothing was sent, and the same command may do it later with nothing
    /// changed: a judge was reading in the workspace, another worker holds
    /// this request, or the day's budget is spent.
    Later,
    /// The workspace, or a bead, is not one the store knows.
    NotFound,
    /// The pair is not judged, and asking again as things are will not
    /// change that. The line says why.
    Not,
}

/// The problems that pass with time alone.
const LATER: [&str; 3] = ["judge_busy", "over_budget", "lease_lost"];
/// The problems of naming something the store does not hold.
const NOT_FOUND: [&str; 2] = ["unknown_workspace", "unknown_bead"];

/// How the request stands, for the exit status.
pub fn standing(round: &PairRound) -> Standing {
    let state = round.record.as_ref().map(|record| record.state);
    if state == Some(NominatedState::Judged) {
        return Standing::Judged;
    }
    match round.refused.map(|refused| refused.problem) {
        Some(problem) if NOT_FOUND.contains(&problem) => Standing::NotFound,
        Some(problem) if LATER.contains(&problem) => Standing::Later,
        Some(_) => Standing::Not,
        None if state == Some(NominatedState::Reading) => Standing::Later,
        None => Standing::Not,
    }
}

/// The one line the command prints.
///
/// `state` is where the request's read stands: `refused` when nothing is
/// stored under the request, and otherwise `not_read`, `reading`,
/// `in_doubt`, `judged`, `not_stored` or `failed`. `problem` is why
/// nothing was sent for the read this time, if nothing was. `sent` names
/// the calls this run made itself: none, when a request is asked again.
pub fn describe(nomination: &Nomination<'_>, round: &PairRound) -> Value {
    let record = round.record.as_ref();
    let mut line = json!({
        "workspace": nomination.workspace,
        // A name is repeated only once it is known to be one.
        "request": is_request_id(nomination.request).then_some(nomination.request),
        "bead": nomination.bead,
        "other": nomination.other,
        "state": record.map_or("refused", |record| record.state.as_str()),
        "final": record.is_some_and(|record| record.state.is_final()),
        "problem": round.refused.map(|refused| refused.problem),
        "problem_bead": round.refused.and_then(|refused| refused.bead),
        "sent": round.calls,
    });
    if let (Some(record), Some(fields)) = (record, line.as_object_mut()) {
        fields.extend(stored(record));
    }
    line
}

/// What is stored for the request.
fn stored(record: &NominationRecord) -> serde_json::Map<String, Value> {
    let records = |records: Vec<Record>| -> Value { json!(records) };
    let said = json!({
        "bead_live": record.bead_live,
        "other_live": record.other_live,
        "nominated_at": record.nominated_at,
        "calls": record.calls.iter().map(call).collect::<Vec<_>>(),
        "verdicts": records(record.verdicts.iter().cloned().map(Record::verdict).collect()),
        "check": check(&record.check),
        "effects": {
            "edges": records(record.edges.iter().cloned().map(Record::edge).collect()),
            "name_links": record.name_links,
        },
    });
    match said {
        Value::Object(fields) => fields,
        _ => serde_json::Map::new(),
    }
}

/// One model call, from its receipt and its result.
fn call(call: &NominatedCall) -> Value {
    json!({
        "call_id": call.call_id,
        "purpose": call.purpose.as_str(),
        "attempt": call.attempt,
        "result": call.result.map(|result| result.as_str()),
        "input_tokens": call.input_tokens,
        "output_tokens": call.output_tokens,
        "reserved_tokens": call.reserved_tokens,
        "permitted_at": call.permitted_at,
        "finished_at": call.finished_at,
    })
}

/// Where the check of what the read held stands.
fn check(check: &NominatedCheck) -> Value {
    match check {
        NominatedCheck::NotNeeded => json!({"state": "not_needed"}),
        NominatedCheck::Pending {
            source,
            set_aside,
            problem,
            shared,
        } => json!({
            "state": "pending",
            "source": source,
            "set_aside": set_aside,
            "problem": problem,
            "shared": shared,
        }),
        NominatedCheck::Made { call_id } => json!({"state": "made", "call_id": call_id}),
        NominatedCheck::Dropped => json!({"state": "dropped"}),
        NominatedCheck::Erased => json!({"state": "erased"}),
    }
}

#[cfg(test)]
mod tests {
    use core_memory_contract::{BeadId, CallId, Timestamp};
    use core_memory_core::PairRefusal;
    use core_memory_core::store::{CallResult, Purpose};

    use super::*;

    fn bead(n: u8) -> BeadId {
        format!("00000000-0000-0000-0000-00000000000{n}")
            .parse()
            .unwrap()
    }

    fn call_id(n: u8) -> CallId {
        format!("00000000-0000-0000-0000-00000000000{n}")
            .parse()
            .unwrap()
    }

    fn nomination(request: &str) -> Nomination<'_> {
        Nomination {
            workspace: "w1",
            request,
            bead: bead(2),
            other: bead(1),
        }
    }

    fn record(state: NominatedState, check: NominatedCheck) -> NominationRecord {
        let at = Timestamp::parse("2026-12-14T12:00:00Z").unwrap();
        NominationRecord {
            bead: bead(2),
            other: bead(1),
            bead_live: true,
            other_live: true,
            nominated_at: at,
            state,
            calls: vec![NominatedCall {
                call_id: call_id(7),
                purpose: Purpose::PairRead,
                attempt: 1,
                result: Some(CallResult::Accepted),
                input_tokens: Some(500),
                output_tokens: Some(40),
                reserved_tokens: 900,
                permitted_at: at,
                finished_at: Some(at),
            }],
            verdicts: Vec::new(),
            edges: Vec::new(),
            name_links: 0,
            check,
        }
    }

    fn refused(problem: &'static str) -> PairRound {
        PairRound {
            refused: Some(PairRefusal {
                problem,
                bead: None,
            }),
            ..PairRound::default()
        }
    }

    #[test]
    fn a_line_says_where_the_request_stands_and_what_was_used() {
        let round = PairRound {
            calls: vec![call_id(7)],
            record: Some(record(
                NominatedState::Judged,
                NominatedCheck::Pending {
                    source: bead(2),
                    set_aside: false,
                    problem: Some("no_consent".to_string()),
                    shared: false,
                },
            )),
            ..PairRound::default()
        };
        let line = describe(&nomination("review-1"), &round);
        assert_eq!(line["state"], "judged");
        assert_eq!(line["final"], true);
        assert_eq!(line["problem"], Value::Null);
        assert_eq!(line["request"], "review-1");
        assert_eq!(
            line["sent"],
            json!(["00000000-0000-0000-0000-000000000007"])
        );
        assert_eq!(
            line["calls"],
            json!([{
                "call_id": "00000000-0000-0000-0000-000000000007",
                "purpose": "pair_read",
                "attempt": 1,
                "result": "accepted",
                "input_tokens": 500,
                "output_tokens": 40,
                "reserved_tokens": 900,
                "permitted_at": "2026-12-14T12:00:00Z",
                "finished_at": "2026-12-14T12:00:00Z",
            }])
        );
        assert_eq!(
            line["check"],
            json!({
                "state": "pending",
                "source": "00000000-0000-0000-0000-000000000002",
                "set_aside": false,
                "problem": "no_consent",
                "shared": false,
            })
        );
        assert_eq!(line["effects"], json!({"edges": [], "name_links": 0}));
        assert_eq!(standing(&round), Standing::Judged);
    }

    #[test]
    fn a_refusal_holds_a_code_and_never_a_name_that_is_not_one() {
        let round = refused("bad_request_id");
        let line = describe(&nomination("what was said, word for word"), &round);
        assert_eq!(line["state"], "refused");
        assert_eq!(line["final"], false);
        assert_eq!(line["problem"], "bad_request_id");
        assert_eq!(line["request"], Value::Null);
        assert_eq!(line["sent"], json!([]));
        assert!(line.get("calls").is_none() && line.get("verdicts").is_none());
        assert!(!line.to_string().contains("word for word"));
        assert_eq!(standing(&round), Standing::Not);
    }

    #[test]
    fn the_exit_status_tells_later_from_never() {
        for problem in ["judge_busy", "over_budget", "lease_lost"] {
            assert_eq!(standing(&refused(problem)), Standing::Later, "{problem}");
        }
        for problem in ["unknown_workspace", "unknown_bead"] {
            assert_eq!(standing(&refused(problem)), Standing::NotFound, "{problem}");
        }
        for problem in [
            "no_consent",
            "scope_not_active",
            "request_reused",
            "bead_erased",
            "same_bead",
            "no_judge",
            "nothing_to_show",
        ] {
            assert_eq!(standing(&refused(problem)), Standing::Not, "{problem}");
        }
        // Another worker holds the request: it may be asked again.
        let reading = PairRound {
            record: Some(record(NominatedState::Reading, NominatedCheck::NotNeeded)),
            ..PairRound::default()
        };
        assert_eq!(standing(&reading), Standing::Later);
        // A read that is over and stored nothing is not made again.
        for state in [
            NominatedState::InDoubt,
            NominatedState::NotStored,
            NominatedState::Failed,
        ] {
            let over = PairRound {
                record: Some(record(state, NominatedCheck::NotNeeded)),
                ..PairRound::default()
            };
            assert_eq!(standing(&over), Standing::Not, "{state:?}");
        }
        // A request refused this time that was judged before is judged.
        let mut judged = refused("request_reused");
        judged.record = Some(record(NominatedState::Judged, NominatedCheck::NotNeeded));
        assert_eq!(standing(&judged), Standing::Judged);
    }
}
