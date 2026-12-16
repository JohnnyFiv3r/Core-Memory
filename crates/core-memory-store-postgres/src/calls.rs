//! What became of a model call that never said how it ended.
//!
//! A call's receipt is committed before anything is sent. A worker that
//! dies after that leaves the receipt and no result, and a transport can
//! say it does not know what happened. The engine cannot find out by
//! itself and never sends such a call again. An operator who can look the
//! call up, by the ID it carried, in a record kept by the provider or by a
//! gateway, says what the record shows through `core_memory.resolve_call`.
//! That is a statement about one call and changes nothing else.

use core_memory_contract::{CallId, Sha256Digest, Timestamp};
use core_memory_core::error::StoreError;
use core_memory_core::store::{CallResult, Purpose};
use postgres::Row;
use uuid::Uuid;

use crate::error::{backend, corrupt};
use crate::store::{PostgresStore, read_transaction, to_i64, to_u64};

/// What a record kept outside the engine shows of a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finding {
    /// The model did not process the request: it never arrived, or it was
    /// turned away before the model ran.
    NotProcessed,
    /// The model processed the request, and the engine kept no reply.
    Processed,
}

impl Finding {
    pub fn as_str(self) -> &'static str {
        match self {
            Finding::NotProcessed => "not_processed",
            Finding::Processed => "processed",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Finding::NotProcessed, Finding::Processed]
            .into_iter()
            .find(|finding| finding.as_str() == name)
    }
}

/// Whose record a finding was read from. Either is found by the ID the
/// call carried. Nothing else counts: a time, an expired lease or an
/// operator's own belief identifies no call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// Of whoever ran the model at the destination.
    ProviderRecord,
    /// Of a gateway or proxy the request went through.
    GatewayRecord,
}

impl Evidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Evidence::ProviderRecord => "provider_record",
            Evidence::GatewayRecord => "gateway_record",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [Evidence::ProviderRecord, Evidence::GatewayRecord]
            .into_iter()
            .find(|evidence| evidence.as_str() == name)
    }
}

/// A finding about one call. The call is said by more than its ID: the
/// purpose, binding revision, destination and attempt of the permit the
/// evidence is about. All four must be the receipt's, so that evidence
/// about a repair, a check or a call through another binding is never
/// taken for this one.
#[derive(Debug, Clone, Copy)]
pub struct CallEvidence<'a> {
    pub workspace: &'a str,
    pub call_id: CallId,
    pub purpose: Purpose,
    pub binding_rev: Sha256Digest,
    pub destination: &'a str,
    pub attempt: u8,
    pub finding: Finding,
    pub evidence: Evidence,
    /// Where the record is kept: its own ID, a ticket's, or a digest of a
    /// saved copy. One token of letters, digits and `. _ : -`.
    pub reference: &'a str,
    pub actor: &'a str,
}

/// How an attempt to record a finding ended. Only `Resolved` wrote a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Resolved,
    /// The same finding, evidence and reference are recorded already.
    Unchanged,
    /// Something else is recorded for the call. It stands.
    Conflicts,
    /// No call of that workspace has the ID.
    UnknownCall,
    /// The receipt's purpose, binding revision, destination or attempt is
    /// not what was said.
    NotThisCall,
    /// The call has not said how it ended and it carried no ID, so no
    /// record can be known to be of it and no finding is taken, now or
    /// later. This is not to say the call is over: its own result may
    /// still arrive, and the answer is then `OutcomeKnown`.
    NoRequestId,
    /// The call carried its ID and is being made.
    InFlight,
    /// The call has a result that says what happened. Nothing is owed for
    /// it, whether or not it carried an ID.
    OutcomeKnown,
}

impl Resolution {
    pub fn as_str(self) -> &'static str {
        match self {
            Resolution::Resolved => "resolved",
            Resolution::Unchanged => "unchanged",
            Resolution::Conflicts => "conflicts",
            Resolution::UnknownCall => "unknown_call",
            Resolution::NotThisCall => "not_this_call",
            Resolution::NoRequestId => "no_request_id",
            Resolution::InFlight => "in_flight",
            Resolution::OutcomeKnown => "outcome_known",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        [
            Resolution::Resolved,
            Resolution::Unchanged,
            Resolution::Conflicts,
            Resolution::UnknownCall,
            Resolution::NotThisCall,
            Resolution::NoRequestId,
            Resolution::InFlight,
            Resolution::OutcomeKnown,
        ]
        .into_iter()
        .find(|resolution| resolution.as_str() == name)
    }

    /// Whether the finding given is now the one on record: it was written,
    /// or it was there already.
    pub fn stands(self) -> bool {
        matches!(self, Resolution::Resolved | Resolution::Unchanged)
    }
}

/// The outcome that follows from a call's own result and what was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effective {
    /// The call's own result, where it has one that says what happened.
    Ended(CallResult),
    /// What was found, for a call with no result or one in doubt.
    Found(Finding),
    /// No result yet, and the lease its work was held under is running.
    InFlight,
    /// No result, or one in doubt, and nothing found.
    Unresolved,
    /// A result that arrived after the finding says otherwise. Both stay,
    /// and the call counts as open.
    Contradicted,
}

impl Effective {
    pub fn as_str(self) -> &'static str {
        match self {
            Effective::Ended(result) => result.as_str(),
            Effective::Found(finding) => finding.as_str(),
            Effective::InFlight => "in_flight",
            Effective::Unresolved => "unresolved",
            Effective::Contradicted => "contradicted",
        }
    }

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "in_flight" => Some(Effective::InFlight),
            "unresolved" => Some(Effective::Unresolved),
            "contradicted" => Some(Effective::Contradicted),
            // `in_doubt` says nothing happened for certain, so it is never
            // an outcome.
            "in_doubt" => None,
            other => Finding::from_name(other)
                .map(Effective::Found)
                .or_else(|| CallResult::from_name(other).map(Effective::Ended)),
        }
    }

    /// Whether what became of the call is still not known.
    pub fn open(self) -> bool {
        matches!(
            self,
            Effective::InFlight | Effective::Unresolved | Effective::Contradicted
        )
    }
}

/// What an operator recorded of a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallResolution {
    pub finding: Finding,
    pub evidence: Evidence,
    pub reference: String,
    pub actor: String,
    pub resolved_at: Timestamp,
}

/// Work the engine still has queued, of a call's own kind, for what the
/// call was reading. It is what is owed now, whichever call it was last
/// tried with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkOwed {
    pub ready: u64,
    /// Under a lease that is running.
    pub held: u64,
    /// Under a lease that ran out.
    pub lapsed: u64,
    /// Set aside after its last attempt.
    pub failed: u64,
}

/// One call as `core_memory.call_outcomes` shows it: its receipt, its own
/// result, what was found, and the outcome that follows. IDs, counts,
/// times and words from fixed sets, and nothing of what was sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallOutcome {
    pub workspace: String,
    pub seq: u64,
    pub call_id: CallId,
    pub purpose: Purpose,
    pub attempt: u8,
    pub repairs: Option<CallId>,
    pub destination: String,
    pub binding_id: String,
    pub binding_rev: Sha256Digest,
    pub model: String,
    /// What the call reserved of the day's budget. A resolution never
    /// changes it.
    pub reserved_tokens: u64,
    pub permitted_at: Timestamp,
    /// When the lease ran out that the call's work was held under. `None`
    /// on a receipt written before schema version 9.
    pub held_until: Option<Timestamp>,
    /// The header the call carried its ID under. `None` means it carried
    /// none, and no record can be known to be of it.
    pub request_id_header: Option<String>,
    /// How the call ended, as the engine recorded it.
    pub result: Option<CallResult>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub finished_at: Option<Timestamp>,
    pub resolution: Option<CallResolution>,
    pub effective: Effective,
    pub work: WorkOwed,
}

impl PostgresStore {
    /// Records what an operator found out about one call whose outcome is
    /// open. Makes no model call, and changes nothing but the one row it
    /// may write: no budget, work, verdict, edge or permit.
    pub fn resolve_call(&mut self, said: &CallEvidence<'_>) -> Result<Resolution, StoreError> {
        let row = self.govern(
            "SELECT core_memory.resolve_call($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            &[
                &said.workspace,
                &said.call_id.0,
                &said.purpose.as_str(),
                &said.binding_rev.as_bytes().as_slice(),
                &said.destination,
                &i32::from(said.attempt),
                &said.finding.as_str(),
                &said.evidence.as_str(),
                &said.reference,
                &said.actor,
            ],
        )?;
        let name: &str = row.get(0);
        Resolution::from_name(name)
            .ok_or_else(|| corrupt(format!("unknown resolution result `{name}`")))
    }

    /// One call of a workspace with its effective outcome, or `None` if
    /// the workspace has no call with that ID.
    pub fn call_outcome(
        &mut self,
        workspace: &str,
        call_id: CallId,
    ) -> Result<Option<CallOutcome>, StoreError> {
        let read = self.read_call_outcome(workspace, call_id);
        self.settled(read)
    }

    fn read_call_outcome(
        &mut self,
        workspace: &str,
        call_id: CallId,
    ) -> Result<Option<CallOutcome>, StoreError> {
        let mut tx = read_transaction(self.client()?)?;
        let row = tx
            .query_opt(
                &format!("{OUTCOME} WHERE c.workspace_id = $1 AND c.call_id = $2"),
                &[&workspace, &call_id.0],
            )
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        row.as_ref().map(outcome).transpose()
    }

    /// The calls of a workspace whose outcome is open, in the order they
    /// were permitted: the ones being made, the ones nobody has accounted
    /// for, and the ones whose result and finding disagree. At most
    /// `limit` of them, after the receipt numbered `after`.
    pub fn open_calls(
        &mut self,
        workspace: &str,
        after: u64,
        limit: u32,
    ) -> Result<Vec<CallOutcome>, StoreError> {
        let read = self.read_open_calls(workspace, after, limit);
        self.settled(read)
    }

    fn read_open_calls(
        &mut self,
        workspace: &str,
        after: u64,
        limit: u32,
    ) -> Result<Vec<CallOutcome>, StoreError> {
        let after = to_i64(after, "seq")?;
        let mut tx = read_transaction(self.client()?)?;
        let rows = tx
            .query(
                &format!(
                    "{OUTCOME} WHERE c.workspace_id = $1 AND c.seq > $2
                        AND c.effective IN ('in_flight', 'unresolved', 'contradicted')
                      ORDER BY c.seq
                      LIMIT $3"
                ),
                &[&workspace, &after, &i64::from(limit)],
            )
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        rows.iter().map(outcome).collect()
    }
}

/// One row of the view, in the order [`outcome`] reads it.
const OUTCOME: &str = "SELECT c.workspace_id, c.seq, c.call_id, c.purpose, c.attempt, c.repairs,
        c.destination, c.binding_id, c.binding_rev, c.model, c.reserved_tokens,
        c.permitted_at, c.held_until, c.request_id_header, c.result, c.input_tokens,
        c.output_tokens, c.finished_at, c.finding, c.evidence, c.reference, c.resolved_by,
        c.resolved_at, c.effective, c.work_ready, c.work_held, c.work_lapsed, c.work_failed
   FROM core_memory.call_outcomes AS c";

fn outcome(row: &Row) -> Result<CallOutcome, StoreError> {
    let named = |what: &str, name: &str| corrupt(format!("unknown call {what} `{name}`"));
    let purpose: &str = row.get(3);
    let binding_rev: &[u8] = row.get(8);
    let result: Option<&str> = row.get(14);
    let finding: Option<&str> = row.get(18);
    let effective: &str = row.get(23);
    let count = |column: usize, what: &str| -> Result<Option<u64>, StoreError> {
        row.get::<_, Option<i64>>(column)
            .map(|n| to_u64(n, what))
            .transpose()
    };
    let resolution = match finding {
        None => None,
        Some(finding) => {
            let evidence: &str = row.get(19);
            Some(CallResolution {
                finding: Finding::from_name(finding).ok_or_else(|| named("finding", finding))?,
                evidence: Evidence::from_name(evidence)
                    .ok_or_else(|| named("evidence", evidence))?,
                reference: row.get(20),
                actor: row.get(21),
                resolved_at: Timestamp(row.get(22)),
            })
        }
    };
    Ok(CallOutcome {
        workspace: row.get(0),
        seq: to_u64(row.get(1), "seq")?,
        call_id: CallId(row.get::<_, Uuid>(2)),
        purpose: Purpose::from_name(purpose).ok_or_else(|| named("purpose", purpose))?,
        attempt: u8::try_from(row.get::<_, i32>(4))
            .map_err(|_| corrupt("a call's attempt is out of range"))?,
        repairs: row.get::<_, Option<Uuid>>(5).map(CallId),
        destination: row.get(6),
        binding_id: row.get(7),
        binding_rev: Sha256Digest(
            binding_rev
                .try_into()
                .map_err(|_| corrupt("a binding revision is not 32 bytes"))?,
        ),
        model: row.get(9),
        reserved_tokens: to_u64(row.get(10), "reserved tokens")?,
        permitted_at: Timestamp(row.get(11)),
        held_until: row.get::<_, Option<_>>(12).map(Timestamp),
        request_id_header: row.get(13),
        result: result
            .map(|name| CallResult::from_name(name).ok_or_else(|| named("result", name)))
            .transpose()?,
        input_tokens: count(15, "input tokens")?,
        output_tokens: count(16, "output tokens")?,
        finished_at: row.get::<_, Option<_>>(17).map(Timestamp),
        resolution,
        effective: Effective::from_name(effective).ok_or_else(|| named("outcome", effective))?,
        work: WorkOwed {
            ready: to_u64(row.get(24), "work count")?,
            held: to_u64(row.get(25), "work count")?,
            lapsed: to_u64(row.get(26), "work count")?,
            failed: to_u64(row.get(27), "work count")?,
        },
    })
}
