//! The judge's store calls: what is claimed for a read, what a read may be
//! shown, and how what it said is stored.
//!
//! A judge reads for a workspace as a whole: it is shown beads of every
//! scope of the workspace that allows it. So these calls start with
//! `core_memory.begin_workspace_write`, which holds the schema and makes
//! the transaction the workspace's one writer, and decide scope by scope,
//! under that lock, what may be read and what may be stored.

use std::collections::{BTreeMap, BTreeSet};

use core_memory_contract::{
    Arrow, BeadId, BeadRecord, CallId, ChunkFacets, Direction, EdgeRecord, EdgeType, EventDetails,
    EventKey, IdKey, JudgeRef, MadeBead, NameLinkRecord, PairColumns, ReaderRef, TimeBasis,
    Timestamp, ToolStatus, Verdict, VerdictNote, VerdictRecord,
};
use core_memory_core::StoreError;
use core_memory_core::store::{
    CallResult, ChainWrite, Change, DisputeWrite, HeldArrows, JudgeBatch, JudgeClaim, JudgePermit,
    JudgePermitRequest, JudgeWork, JudgmentFinish, JudgmentFinished, JudgmentWrite, LeasedBead,
    NominatedCall, NominatedCheck, NominatedState, NominationClaim, NominationClaimed,
    NominationRecord, NominationRefusal, Purpose, ScopeState, Sending, Shown, ShownBead,
    ShownContent, WindowOf, Withheld,
};
use postgres::GenericClient;
use postgres::types::{Json, ToSql};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::error::{backend, corrupt};
use crate::migrate::SCHEMA_VERSION;
use crate::store::{
    PostgresStore, QueuedReads, begin_write, digest, hold_schema, read_transaction,
    set_aside_spent, to_i32, to_i64, to_u32, to_u64, update_work, write_transaction,
};

/// Work that may be handed out now: ready, or leased to a worker whose
/// lease ran out.
const DUE: &str = "(w.state = 'ready' OR (w.state = 'leased' AND w.leased_until < $1))
    AND w.not_before <= $1";
/// A bead whose judge can be shown what it needs. A tool call's bead is
/// queued once a model has written about the call. A chunk's bead waits
/// for the chunk to be read, so the judge is shown its type, but not for
/// ever, and not at all when nothing reads.
const READY: &str = "(w.kind = 'second_read' OR b.kind = 'tool' OR NOT $2 OR w.enqueued_at <= $3
    OR EXISTS (SELECT 1 FROM core_memory.chunk_reads AS r WHERE r.chunk_id = w.item_id))";
/// A judge is reading in the workspace: it holds work whose lease has not
/// run out. The read of a pair an operator named is a judge reading.
const BUSY: &str = "EXISTS (
    SELECT 1 FROM core_memory.work AS busy
     WHERE busy.workspace_id = w.workspace_id
       AND busy.kind IN ('judge', 'second_read', 'pair_read')
       AND busy.state = 'leased' AND busy.leased_until >= $1)";
/// The calls of one nomination's read: the call that has the ID its
/// nomination holds, and the one repair of its reply. `o` is a receipt and
/// `{call}` the nomination's ID.
fn read_of(call: &str) -> String {
    format!("(o.call_id = {call} OR (o.repairs = {call} AND o.purpose = 'pair_read'))")
}

/// Whether a judge is reading in the workspace now. Asked under the
/// workspace's lock, so the answer holds until the transaction ends.
fn judge_reading<C: GenericClient>(
    tx: &mut C,
    workspace: &str,
    now: Timestamp,
) -> Result<bool, StoreError> {
    Ok(tx
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM core_memory.work AS busy
                  WHERE busy.workspace_id = $2
                    AND busy.kind IN ('judge', 'second_read', 'pair_read')
                    AND busy.state = 'leased' AND busy.leased_until >= $1)",
            &[&now.0, &workspace],
        )
        .map_err(backend)?
        .get(0))
}

/// Hands work of one kind to a worker until `until`, and says how often
/// each item has been handed out.
fn lease<C: GenericClient>(
    tx: &mut C,
    kind: Purpose,
    ids: &[Uuid],
    until: Timestamp,
) -> Result<BTreeMap<Uuid, u32>, StoreError> {
    let rows = tx
        .query(
            "UPDATE core_memory.work
                SET state = 'leased', leased_until = $1, attempts = attempts + 1
              WHERE kind = $2 AND item_id = ANY ($3)
          RETURNING item_id, attempts",
            &[&until.0, &kind.as_str(), &ids],
        )
        .map_err(backend)?;
    rows.iter()
        .map(|row| Ok((row.get(0), to_u32(row.get(1), "attempts")?)))
        .collect()
}

/// A workspace's ID key.
fn workspace_key<C: GenericClient>(tx: &mut C, workspace: &str) -> Result<IdKey, StoreError> {
    let id_key: Vec<u8> = tx
        .query_one(
            "SELECT id_key FROM core_memory.workspaces WHERE workspace_id = $1",
            &[&workspace],
        )
        .map_err(backend)?
        .get(0);
    IdKey::from_slice(&id_key).ok_or_else(|| corrupt("a workspace ID key is not 32 bytes"))
}

/// Hands out the check of a held arrow that is due in a workspace: the one
/// whose turn it is, or with `only`, that statement's if its turn has
/// come. The caller holds the workspace, and no judge is reading in it.
///
/// An arrow that is held comes first: until it is settled, what is
/// current in its chain is not. Arrows that share a bead are read in the
/// order they were held, so a chain is written from its oldest statement
/// on. One whose earlier neighbour was set aside as failed does not wait
/// for it. A statement may wait with an arrow that ends beads and with
/// contradictions: one check settles them all, and it waits while any of
/// them does.
///
/// A held arrow that can no longer be written is removed here, and the
/// check of a statement that holds none any longer with it. The caller
/// commits, whatever this returns, so that they stay removed.
fn lease_check(
    tx: &mut postgres::Transaction<'_>,
    workspace: &str,
    only: Option<Uuid>,
    now: Timestamp,
    until: Timestamp,
) -> Result<Option<(LeasedBead, HeldArrows)>, StoreError> {
    loop {
        let Some(row) = tx
            .query_opt(
                &format!(
                    "SELECT w.item_id
                       FROM core_memory.work AS w
                      WHERE w.workspace_id = $2 AND w.kind = 'second_read' AND {DUE}
                        AND ($3::uuid IS NULL OR w.item_id = $3)
                        AND NOT EXISTS (
                            SELECT 1
                              FROM core_memory.pending_chains AS p
                              JOIN core_memory.pending_chains AS e
                                ON e.workspace_id = p.workspace_id
                               AND e.ordinal < p.ordinal
                               AND e.source_bead <> p.source_bead
                              JOIN core_memory.work AS ew
                                ON ew.kind = 'second_read' AND ew.item_id = e.source_bead
                             WHERE p.source_bead = w.item_id AND ew.state <> 'failed'
                               AND (e.source_bead = ANY (p.head_beads)
                                    OR p.source_bead = ANY (e.head_beads)
                                    OR e.head_beads && p.head_beads))
                      ORDER BY (SELECT min(p.ordinal) FROM core_memory.pending_chains AS p
                                 WHERE p.source_bead = w.item_id) NULLS FIRST,
                               w.not_before, w.enqueued_at, w.item_id
                      LIMIT 1
                        FOR UPDATE OF w SKIP LOCKED"
                ),
                &[&now.0, &workspace, &only],
            )
            .map_err(backend)?
        else {
            return Ok(None);
        };
        let source: Uuid = row.get(0);
        let rows = tx
            .query(
                "SELECT p.arrow, p.head_beads,
                        (SELECT bool_and(b.state = 'live') FROM core_memory.beads AS b
                          WHERE b.bead_id = p.source_bead OR b.bead_id = ANY (p.head_beads)),
                        EXISTS (
                            SELECT 1 FROM core_memory.edges AS x
                             WHERE x.arrow IN ('repl', 'withdraws')
                               AND (x.to_bead = p.source_bead
                                    OR x.to_bead = ANY (p.head_beads))),
                        (SELECT e.arrow FROM core_memory.edges AS e
                          WHERE e.from_bead = p.source_bead
                            AND e.arrow IN ('repl', 'withdraws')
                          ORDER BY e.seq LIMIT 1),
                        (SELECT count(*) FROM core_memory.edges AS e
                          WHERE e.from_bead = p.source_bead
                            AND e.arrow IN ('repl', 'withdraws'))
                   FROM core_memory.pending_chains AS p
                  WHERE p.source_bead = $1
                  ORDER BY p.ordinal",
                &[&source],
            )
            .map_err(backend)?;
        let mut waiting = HeldArrows::default();
        for held in &rows {
            let arrow = arrow_named(held.get(0))?;
            let heads: Vec<Uuid> = held.get(1);
            let live = held.get::<_, Option<bool>>(2).unwrap_or(false);
            // A contradiction ends nothing, so nothing that became of
            // its beads since keeps it from being written. An arrow
            // that ends beads can no longer be written once a bead it
            // is about was replaced or withdrawn meanwhile, or its
            // source ended beads with an arrow it cannot join. No check
            // is made for it then, and its first verdict keeps its
            // note.
            let writable = live
                && (arrow.disputes() || {
                    let ended: bool = held.get(3);
                    let carried = held
                        .get::<_, Option<&str>>(4)
                        .map(arrow_named)
                        .transpose()?;
                    let ends = usize::try_from(held.get::<_, i64>(5)).unwrap_or(usize::MAX);
                    let room = carried.is_none_or(|carried| {
                        carried == arrow && ends.saturating_add(heads.len()) <= 2
                    });
                    !ended && room
                });
            if !writable {
                tx.execute(
                    "DELETE FROM core_memory.pending_chains
                      WHERE source_bead = $1 AND arrow = $2",
                    &[&source, &arrow.as_str()],
                )
                .map_err(backend)?;
                continue;
            }
            let heads: Vec<BeadId> = heads.into_iter().map(BeadId).collect();
            if arrow.disputes() {
                waiting.disputes = heads;
            } else {
                waiting.chain = Some((arrow, heads));
            }
        }
        if waiting.chain.is_none() && waiting.disputes.is_empty() {
            // No arrow is held any longer, so no check is owed.
            tx.execute(
                "DELETE FROM core_memory.work WHERE kind = 'second_read' AND item_id = $1",
                &[&source],
            )
            .map_err(backend)?;
            continue;
        }
        let attempts = lease(tx, Purpose::SecondRead, &[source], until)?;
        return Ok(Some((
            LeasedBead {
                bead_id: BeadId(source),
                attempts: attempts.get(&source).copied().unwrap_or(1),
            },
            waiting,
        )));
    }
}

/// Starts a transaction's writes for a workspace as a whole. The store
/// refuses an engine built for another schema version and makes the
/// transaction the only writer of the workspace until it ends. With
/// `take`, the workspace gives up that many numbers from its change
/// counter, and the first is returned.
fn begin_workspace_write<C: GenericClient>(
    tx: &mut C,
    workspace: &str,
    take: Option<i32>,
) -> Result<Option<i64>, StoreError> {
    let row = tx
        .query_one(
            "SELECT core_memory.begin_workspace_write($1, $2, $3)",
            &[&workspace, &(SCHEMA_VERSION as i32), &take],
        )
        .map_err(backend)?;
    Ok(row.get(0))
}

/// `at` moved by `millis`, or `at` itself where the calendar ends.
fn moved(at: OffsetDateTime, millis: u64, later: bool) -> OffsetDateTime {
    let by = Duration::milliseconds(i64::try_from(millis).unwrap_or(i64::MAX));
    let moved = if later {
        at.checked_add(by)
    } else {
        at.checked_sub(by)
    };
    moved.unwrap_or(at)
}

/// How many results a query may give, from a count the caller chose.
fn at_most(count: u32) -> i64 {
    i64::from(count)
}

/// A bead as stored, and whether it may be shown now.
struct Loaded {
    /// What keeps it from being shown, if anything does.
    withheld: Option<Withheld>,
    /// Whether it is waiting to be judged itself.
    pending: bool,
    /// The bead as a judge is shown it. `None` if there is nothing to show.
    shown: Option<ShownBead>,
}

/// Reads beads of source content of one workspace by ID, with everything a
/// judge is shown of them and what decides whether it may be.
fn load_beads<C: GenericClient>(
    tx: &mut C,
    workspace: &str,
    destination: &str,
    ids: &[Uuid],
) -> Result<BTreeMap<Uuid, Loaded>, StoreError> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = tx
        .query(
            "SELECT b.bead_id, b.scope, b.seq, b.time_at, b.time_basis, b.kind, b.state,
                    s.state,
                    EXISTS (SELECT 1 FROM core_memory.scope_destinations AS d
                             WHERE d.scope = b.scope AND d.destination = $3
                               AND d.state = 'granted'),
                    e.source_ns, e.external_id, e.revision, e.info, e.chunk_count,
                    c.ordinal, t.text, t.facets,
                    (SELECT r.type_key FROM core_memory.chunk_reads AS r
                      WHERE r.chunk_id = b.chunk_id ORDER BY r.seq DESC LIMIT 1),
                    o.status, o.action, o.outcome,
                    NOT EXISTS (SELECT 1 FROM core_memory.edges AS x
                                 WHERE x.to_bead = b.bead_id
                                   AND x.arrow IN ('repl', 'withdraws'))
                    AND NOT EXISTS (SELECT 1 FROM core_memory.revisions AS rv
                                     WHERE rv.revises = b.event_id),
                    (SELECT x.arrow FROM core_memory.edges AS x
                      WHERE x.from_bead = b.bead_id AND x.arrow IN ('repl', 'withdraws')
                      ORDER BY x.seq LIMIT 1),
                    (SELECT g.from_bead
                       FROM core_memory.edges AS g
                       JOIN core_memory.beads AS gb ON gb.bead_id = g.from_bead
                      WHERE g.to_bead = b.bead_id AND g.arrow = 'consists'
                        AND gb.state = 'live'
                      ORDER BY g.seq LIMIT 1),
                    EXISTS (SELECT 1 FROM core_memory.work AS w
                             WHERE w.kind = 'judge' AND w.item_id = b.bead_id)
               FROM core_memory.beads AS b
               JOIN core_memory.scopes AS s ON s.scope = b.scope
               JOIN core_memory.events AS e ON e.event_id = b.event_id
               LEFT JOIN core_memory.chunks AS c ON c.chunk_id = b.chunk_id
               LEFT JOIN core_memory.chunk_text AS t ON t.chunk_id = b.chunk_id
               LEFT JOIN LATERAL (
                   SELECT x.status, x.action, x.outcome
                     FROM core_memory.tool_outcomes AS x
                    WHERE x.event_id = b.event_id
                    ORDER BY x.seq DESC LIMIT 1) AS o ON b.kind = 'tool'
              WHERE b.workspace_id = $1 AND b.bead_id = ANY ($2)
                AND b.kind IN ('chunk', 'tool')",
            &[&workspace, &ids, &destination],
        )
        .map_err(backend)?;
    let mut loaded = BTreeMap::new();
    for row in &rows {
        let id: Uuid = row.get(0);
        let scope: String = row.get(1);
        let live = row.get::<_, &str>(6) == "live";
        let active = row.get::<_, &str>(7) == ScopeState::Active.as_str();
        let consents: bool = row.get(8);
        let text: Option<String> = row.get(15);
        let outcome: (Option<&str>, Option<String>, Option<String>) =
            (row.get(18), row.get(19), row.get(20));
        let details: Option<Json<EventDetails>> = row.try_get(12).map_err(|e| {
            corrupt(format!(
                "the metadata of bead {id}'s event does not read back: {e}"
            ))
        })?;
        // What there is to show: a chunk's text, or what a model wrote
        // about a tool call. An erased bead has neither.
        let content = match (live, row.get::<_, &str>(5), text, outcome, &details) {
            (true, "chunk", Some(text), _, _) => Some(ShownContent::Text(text)),
            (true, "tool", _, (Some(status), Some(action), Some(outcome)), Some(Json(details))) => {
                let tool = details.tool_call.as_ref().map(|call| call.tool.clone());
                let status = ToolStatus::from_name(status)
                    .ok_or_else(|| corrupt(format!("unknown tool status `{status}`")))?;
                tool.map(|tool| ShownContent::ToolCall {
                    tool,
                    action,
                    outcome,
                    status,
                })
            }
            _ => None,
        };
        let shown = match (content, details) {
            (Some(content), Some(Json(details))) => {
                let basis: &str = row.get(4);
                let facets: Option<Json<ChunkFacets>> = row.try_get(16).map_err(|e| {
                    corrupt(format!("the facets of bead {id} do not read back: {e}"))
                })?;
                let chain = row
                    .get::<_, Option<&str>>(22)
                    .map(|name| {
                        Arrow::from_name(name)
                            .ok_or_else(|| corrupt(format!("unknown arrow `{name}`")))
                    })
                    .transpose()?;
                let chunks: i32 = row.get(13);
                let part = match row.get::<_, Option<i32>>(14) {
                    Some(ordinal) if chunks > 1 => Some((
                        to_u32(ordinal, "chunk ordinal")? + 1,
                        to_u32(chunks, "chunk count")?,
                    )),
                    _ => None,
                };
                let missing = || corrupt(format!("bead {id} is live and its event has no key"));
                Some(ShownBead {
                    bead_id: BeadId(id),
                    scope: scope.clone(),
                    seq: to_u64(row.get(2), "change number")?,
                    time_at: Timestamp(row.get::<_, OffsetDateTime>(3)),
                    time_basis: TimeBasis::from_name(basis)
                        .ok_or_else(|| corrupt(format!("unknown time basis `{basis}`")))?,
                    content,
                    type_key: row.get(17),
                    is_head: row.get(21),
                    chain,
                    group: row.get::<_, Option<Uuid>>(23).map(BeadId),
                    part,
                    key: EventKey {
                        scope,
                        source_ns: row.get::<_, Option<String>>(9).ok_or_else(missing)?,
                        external_id: row.get::<_, Option<String>>(10).ok_or_else(missing)?,
                        revision: row.get(11),
                    },
                    details,
                    facets: facets.map(|Json(facets)| facets),
                })
            }
            _ => None,
        };
        let withheld = if shown.is_none() {
            Some(Withheld::NothingToShow)
        } else if !active {
            Some(Withheld::ScopeNotActive)
        } else if !consents {
            Some(Withheld::NoConsent)
        } else {
            None
        };
        loaded.insert(
            id,
            Loaded {
                withheld,
                pending: row.get(24),
                shown,
            },
        );
    }
    Ok(loaded)
}

/// A condition on a candidate bead `b` of the window: some new bead in
/// `$new` has not been read with it by the judge whose binding revision
/// is `$rev`. A bead this judge has already read with every new bead is
/// not shown again: that would read pairs twice. It happens when beads
/// stored before there was a judge are queued after later ones were read
/// beside them.
fn unread_with(new: &str, rev: &str) -> String {
    format!(
        "EXISTS (
             SELECT 1 FROM unnest({new}::uuid[]) AS n (id)
              WHERE NOT EXISTS (
                  SELECT 1 FROM core_memory.verdicts AS v
                    JOIN core_memory.judge_reads AS r ON r.call_id = v.call_id
                   WHERE r.read_no = 1 AND r.binding_rev = {rev}
                     AND ((v.earlier_bead = n.id AND v.later_bead = b.bead_id)
                          OR (v.later_bead = n.id AND v.earlier_bead = b.bead_id))))"
    )
}

/// A condition on a bead `b`: it is a chunk's, and the latest read of the
/// chunk gave it one of the types in the text array `{types}`. A chunk no
/// reader has read, one whose latest read abstained, and a tool call are
/// none of these: only a type a reader gave passes a bead over.
fn passed_over(types: &str) -> String {
    format!(
        "(b.kind = 'chunk' AND coalesce(
             (SELECT r.type_key FROM core_memory.chunk_reads AS r
               WHERE r.chunk_id = b.chunk_id ORDER BY r.seq DESC LIMIT 1)
             = ANY ({types}::text[]), false))"
    )
}

/// The same of a bead that was loaded: [`passed_over`] and this agree,
/// since both go by the latest read of the chunk.
fn typed_as(bead: &ShownBead, types: &[String]) -> bool {
    matches!(bead.content, ShownContent::Text(_))
        && bead
            .type_key
            .as_ref()
            .is_some_and(|key| types.contains(key))
}

/// Whether a judge has read as new a bead that follows `bead` in time, and
/// that a window of `bead` would show after it: one that may be shown and
/// is not waiting to be judged again.
///
/// A bead is queued as it arrives and is shown beside others only once its
/// own turn has come. So a later bead that was read as new while `bead`
/// waited was not shown it. One that was passed over itself is no such
/// read: what it relates to among the beads before it was not asked. Nor
/// is the read of a pair an operator named, which shows its two beads.
///
/// What follows is looked for as a window is: by time, no further than a
/// window's limit in time, and among no more beads than a window is found
/// among.
fn followed<C: GenericClient>(
    tx: &mut C,
    request: &JudgePermitRequest<'_>,
    bead: &ShownBead,
) -> Result<bool, StoreError> {
    let WindowOf::Near {
        within_ms,
        max_beads,
        ..
    } = request.window
    else {
        return Ok(false);
    };
    let until = within_ms.map(|within_ms| moved(bead.time_at.0, within_ms, true));
    let found = tx
        .query_one(
            "SELECT EXISTS (
                 SELECT 1
                   FROM (SELECT b.*
                           FROM core_memory.beads AS b
                          WHERE b.workspace_id = $1 AND (b.time_at, b.seq) > ($2, $3)
                          ORDER BY b.time_at, b.seq
                          LIMIT $4) AS b
                   JOIN core_memory.scopes AS s ON s.scope = b.scope
                  WHERE b.state = 'live' AND b.kind IN ('chunk', 'tool')
                    AND b.time_at <= coalesce($5::timestamptz, 'infinity')
                    AND s.state = 'active'
                    AND EXISTS (
                        SELECT 1 FROM core_memory.scope_destinations AS d
                         WHERE d.scope = b.scope AND d.destination = $6
                           AND d.state = 'granted')
                    AND NOT EXISTS (
                        SELECT 1 FROM core_memory.work AS w
                         WHERE w.kind = 'judge' AND w.item_id = b.bead_id)
                    AND (b.kind = 'chunk' OR EXISTS (
                        SELECT 1 FROM core_memory.tool_outcomes AS o
                         WHERE o.event_id = b.event_id))
                    AND EXISTS (
                        SELECT 1 FROM core_memory.judge_reads AS r
                          JOIN core_memory.outbound_calls AS o ON o.call_id = r.call_id
                         WHERE r.new_beads @> ARRAY[b.bead_id] AND r.read_no = 1
                           AND o.purpose <> 'pair_read'))",
            &[
                &request.workspace,
                &bead.time_at.0,
                &i64::try_from(bead.seq).unwrap_or(i64::MAX),
                &at_most(max_beads.saturating_mul(SCAN_PER_SHOWN)),
                &until,
                &request.destination,
            ],
        )
        .map_err(backend)?;
    Ok(found.get(0))
}

/// The beads of a held arrow's first read that lie between the arrow's
/// source and the beads it would end, in the order of their times. Chosen
/// by time alone, among the beads that read showed: its window and the
/// beads that were new with the source.
fn between<C: GenericClient>(
    tx: &mut C,
    workspace: &str,
    sources: &[Uuid],
) -> Result<Vec<Uuid>, StoreError> {
    let rows = tx
        .query(
            "SELECT b.bead_id, b.time_at, b.seq,
                    b.bead_id = p.source_bead OR b.bead_id = ANY (p.head_beads)
               FROM core_memory.pending_chains AS p
               JOIN core_memory.judge_reads AS r ON r.call_id = p.call_id
               JOIN core_memory.beads AS b
                 ON b.bead_id = ANY (r.window_beads || r.new_beads || p.head_beads)
              WHERE p.workspace_id = $1 AND p.source_bead = ANY ($2)
                AND b.workspace_id = $1
              ORDER BY b.time_at, b.seq",
            &[&workspace, &sources],
        )
        .map_err(backend)?;
    let placed: Vec<(Uuid, (OffsetDateTime, i64), bool)> = rows
        .iter()
        .map(|row| (row.get(0), (row.get(1), row.get(2)), row.get(3)))
        .collect();
    // The stretch the arrow spans: from the earliest to the latest of its
    // own beads.
    let ends = placed
        .iter()
        .filter(|(_, _, own)| *own)
        .map(|(_, at, _)| *at);
    let (Some(from), Some(to)) = (ends.clone().min(), ends.max()) else {
        return Ok(Vec::new());
    };
    Ok(placed
        .into_iter()
        .filter(|(_, at, own)| !own && *at > from && *at < to)
        .map(|(id, _, _)| id)
        .collect())
}

/// The beads of the workspace that follow a check's source in time,
/// nearest first, up to `most` of them: what was said after the statement
/// whose arrows are checked. Only beads that may be shown, as by time.
///
/// They are shown for an arrow a read of the judge's own held, and for no
/// other. A pair an operator named is its two beads in every call made for
/// it: code adds nothing to a pair it did not pick, in the check any more
/// than in the read. A statement that waits only with arrows of named
/// pairs is shown nothing that followed, whoever makes its check and
/// however long after. This is decided here, where the call is permitted,
/// and not by the caller that asks.
fn after<C: GenericClient>(
    tx: &mut C,
    request: &JudgePermitRequest<'_>,
    sources: &[Uuid],
    most: u32,
) -> Result<Vec<Uuid>, StoreError> {
    if most == 0 {
        return Ok(Vec::new());
    }
    let own: bool = tx
        .query_one(
            "SELECT EXISTS (
                 SELECT 1
                   FROM core_memory.pending_chains AS p
                   JOIN core_memory.outbound_calls AS o ON o.call_id = p.call_id
                  WHERE p.workspace_id = $1 AND p.source_bead = ANY ($2)
                    AND o.purpose <> 'pair_read')",
            &[&request.workspace, &sources],
        )
        .map_err(backend)?
        .get(0);
    if !own {
        return Ok(Vec::new());
    }
    // The bounds come from the sources themselves, so the read is led by
    // the index on a workspace's beads in the order of their times.
    let rows = tx
        .query(
            "SELECT b.bead_id
               FROM core_memory.beads AS b
               JOIN core_memory.scopes AS s ON s.scope = b.scope
              WHERE b.workspace_id = $1 AND b.state = 'live' AND b.kind IN ('chunk', 'tool')
                AND (b.time_at, b.seq) > (
                    SELECT n.time_at, n.seq FROM core_memory.beads AS n
                     WHERE n.bead_id = ANY ($2)
                     ORDER BY n.time_at DESC, n.seq DESC
                     LIMIT 1)
                AND s.state = 'active'
                AND EXISTS (
                    SELECT 1 FROM core_memory.scope_destinations AS d
                     WHERE d.scope = b.scope AND d.destination = $3 AND d.state = 'granted')
                AND (b.kind = 'chunk' OR EXISTS (
                    SELECT 1 FROM core_memory.tool_outcomes AS o
                     WHERE o.event_id = b.event_id))
              ORDER BY b.time_at, b.seq
              LIMIT $4",
            &[
                &request.workspace,
                &sources,
                &request.destination,
                &i64::from(most),
            ],
        )
        .map_err(backend)?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// How many beads of the events a new bead's source names are shown with
/// it, at most.
const NAMED_PER_BEAD: usize = 4;

/// How many beads are read, nearest in time first, for each bead a window
/// may show. A window with no limit in time is found among these.
const SCAN_PER_SHOWN: u32 = 50;

/// How many beads of workspace `$1` stand after time `$2` and number `$3`,
/// counted no further than `$4`.
///
/// The order is what bounds the read. It has PostgreSQL start at that place
/// in `beads_window_idx` and stop at `$4`; without it the table may be
/// walked from its beginning, past every older bead.
pub(crate) const STANDING_AFTER: &str = "SELECT pg_catalog.count(*)
       FROM (SELECT 1
               FROM core_memory.beads AS b
              WHERE b.workspace_id = $1 AND (b.time_at, b.seq) > ($2, $3)
              ORDER BY b.time_at, b.seq
              LIMIT $4) AS b";

/// The beads near the new ones that a judge may be shown, most wanted
/// first: the beads of open disputes, then the beads of the events the new
/// beads' sources name, then `beside`, the beads this read was asked for
/// and passes over, then by distance in time.
///
/// With them, how many of them the window reaches for: it goes on past
/// `max_beads` while it has taken fewer than this, so that it opens where
/// the last read's window opened. Nought where it has no start to keep.
fn near<C: GenericClient>(
    tx: &mut C,
    request: &JudgePermitRequest<'_>,
    new: &[ShownBead],
    asked: &[Uuid],
    beside: &[Uuid],
) -> Result<(Vec<Uuid>, usize), StoreError> {
    let WindowOf::Near {
        within_ms,
        max_beads,
        spare_beads,
        conflict_beads,
        ..
    } = request.window
    else {
        return Ok((Vec::new(), 0));
    };
    let (Some(first), Some(last)) = (new.first(), new.last()) else {
        return Ok((Vec::new(), 0));
    };
    let (from, to) = (first.time_at.0, last.time_at.0);
    let new_ids: Vec<Uuid> = new.iter().map(|bead| bead.bead_id.0).collect();
    let rev = request.reader.binding_rev.as_bytes().as_slice();
    let mut wanted: Vec<Uuid> = Vec::new();
    let want = |wanted: &mut Vec<Uuid>, id: Uuid| {
        if !asked.contains(&id) && !wanted.contains(&id) {
            wanted.push(id);
        }
    };

    // Open disputes, most recent first: two beads that contradict each
    // other while both are live and current. A bead whose source has sent
    // a later version of its event is no longer current, and its dispute
    // is no longer open.
    if conflict_beads > 0 {
        let rows = tx
            .query(
                "SELECT e.from_bead, e.to_bead
                   FROM core_memory.edges AS e
                   JOIN core_memory.beads AS a ON a.bead_id = e.from_bead
                   JOIN core_memory.beads AS b ON b.bead_id = e.to_bead
                  WHERE e.workspace_id = $1 AND e.arrow = '!contradicts'
                    AND a.state = 'live' AND b.state = 'live'
                    AND NOT EXISTS (
                        SELECT 1 FROM core_memory.edges AS x
                         WHERE x.to_bead IN (e.from_bead, e.to_bead)
                           AND x.arrow IN ('repl', 'withdraws'))
                    AND NOT EXISTS (
                        SELECT 1 FROM core_memory.revisions AS rv
                         WHERE rv.revises IN (a.event_id, b.event_id))
                  ORDER BY e.seq DESC
                  LIMIT $2",
                &[&request.workspace, &at_most(conflict_beads)],
            )
            .map_err(backend)?;
        let mut candidates: Vec<Uuid> = Vec::new();
        for row in &rows {
            for column in [0, 1] {
                let id: Uuid = row.get(column);
                if !candidates.contains(&id) {
                    candidates.push(id);
                }
            }
        }
        let unread: BTreeSet<Uuid> = tx
            .query(
                &format!(
                    "SELECT b.bead_id FROM unnest($1::uuid[]) AS b (bead_id) WHERE {}",
                    unread_with("$2", "$3")
                ),
                &[&candidates, &new_ids, &rev],
            )
            .map_err(backend)?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for id in candidates {
            if wanted.len() < conflict_beads as usize && unread.contains(&id) {
                want(&mut wanted, id);
            }
        }
    }

    // What each new bead's source names: the event it replies to, belongs
    // under or is a revision of, in its own scope. The source says the two
    // are related, so they are shown however far apart in time they are,
    // up to NAMED_PER_BEAD for each new bead. Each event named is given a
    // bead before any is given a second, so a long earlier version does
    // not take the places of the message its source says it answers. What
    // is left over goes first to what it replies to and belongs under: a
    // version its source replaced is shown as no longer current, and a
    // judge ends nothing there. Of one event the latest revision comes
    // first, in the order of its chunks. Only beads that may be shown and
    // are not waiting to be judged themselves, as by time.
    for bead in new {
        let structure = &bead.details.structure;
        let mut named: Vec<Vec<Uuid>> = Vec::new();
        for reference in [
            &structure.reply_to,
            &structure.parent,
            &structure.revision_of,
        ]
        .into_iter()
        .flatten()
        {
            let source_ns = reference
                .source_ns
                .as_deref()
                .unwrap_or(&bead.key.source_ns);
            let rows = tx
                .query(
                    &format!(
                        "SELECT b.bead_id
                           FROM core_memory.events AS e
                           JOIN core_memory.beads AS b ON b.event_id = e.event_id
                           JOIN core_memory.scopes AS s ON s.scope = b.scope
                          WHERE e.scope = $1 AND e.source_ns = $2 AND e.external_id = $3
                            AND ($4::text IS NULL OR e.revision = $4)
                            AND e.state = 'live' AND b.workspace_id = $5
                            AND b.state = 'live' AND b.kind IN ('chunk', 'tool')
                            AND b.bead_id <> ALL ($6)
                            AND s.state = 'active'
                            AND EXISTS (
                                SELECT 1 FROM core_memory.scope_destinations AS d
                                 WHERE d.scope = b.scope AND d.destination = $7
                                   AND d.state = 'granted')
                            AND NOT EXISTS (
                                SELECT 1 FROM core_memory.work AS w
                                 WHERE w.kind = 'judge' AND w.item_id = b.bead_id)
                            AND (b.kind = 'chunk' OR EXISTS (
                                SELECT 1 FROM core_memory.tool_outcomes AS o
                                 WHERE o.event_id = b.event_id))
                            AND {unread}
                          ORDER BY e.seq DESC, b.seq
                          LIMIT $10",
                        unread = unread_with("$8", "$9")
                    ),
                    &[
                        &bead.key.scope,
                        &source_ns,
                        &reference.external_id,
                        &reference.revision,
                        &request.workspace,
                        &asked,
                        &request.destination,
                        &new_ids,
                        &rev,
                        &i64::try_from(NAMED_PER_BEAD).unwrap_or(i64::MAX),
                    ],
                )
                .map_err(backend)?;
            named.push(
                rows.iter()
                    .map(|row| row.get::<_, Uuid>(0))
                    .filter(|id| !asked.contains(id) && !wanted.contains(id))
                    .collect(),
            );
        }
        // A bead from each event named in turn, then a second from each,
        // until the new bead has its number.
        let mut taken = 0;
        'turns: for turn in 0..NAMED_PER_BEAD {
            for of_one in &named {
                let Some(id) = of_one.get(turn) else {
                    continue;
                };
                if !wanted.contains(id) {
                    wanted.push(*id);
                    taken += 1;
                    if taken == NAMED_PER_BEAD {
                        break 'turns;
                    }
                }
            }
        }
    }

    // The beads this read passes over. They were claimed with the new
    // ones as near them in time, and no read of their own will show them
    // beside these: this one does.
    for id in beside {
        if !wanted.contains(id) {
            wanted.push(*id);
        }
    }

    // The beads between the new ones, then those before and after them,
    // nearest first. Chosen by time alone, among beads that may be shown
    // and are not waiting to be judged themselves.
    //
    // A stretch with no limit in time could be read to the end of the
    // workspace, where the beads nearest in time may not be shown: those of
    // a paused scope, or tool calls no model has read. So no more than
    // `scan` beads are read, nearest first, and the window is taken from
    // those. Where they may be shown, the first `max_beads` are enough and
    // the read stops there.
    let scan = at_most(max_beads.saturating_mul(SCAN_PER_SHOWN));
    let stretch = |tx: &mut C,
                   range: &str,
                   nearest: &str,
                   order: &str,
                   low: Option<OffsetDateTime>,
                   high: Option<OffsetDateTime>,
                   most: u32|
     -> Result<Vec<(Uuid, OffsetDateTime, i64)>, StoreError> {
        let rows = tx
            .query(
                &format!(
                    "SELECT b.bead_id, b.time_at, b.seq
                       FROM (SELECT b.*
                               FROM core_memory.beads AS b
                              WHERE b.workspace_id = $1 AND {range}
                              ORDER BY {nearest}
                              LIMIT $9) AS b
                       JOIN core_memory.scopes AS s ON s.scope = b.scope
                      WHERE b.state = 'live' AND b.kind IN ('chunk', 'tool')
                        AND b.bead_id <> ALL ($4)
                        AND s.state = 'active'
                        AND EXISTS (
                            SELECT 1 FROM core_memory.scope_destinations AS d
                             WHERE d.scope = b.scope AND d.destination = $5
                               AND d.state = 'granted')
                        AND NOT EXISTS (
                            SELECT 1 FROM core_memory.work AS w
                             WHERE w.kind = 'judge' AND w.item_id = b.bead_id)
                        AND (b.kind = 'chunk' OR EXISTS (
                            SELECT 1 FROM core_memory.tool_outcomes AS o
                             WHERE o.event_id = b.event_id))
                        AND {unread}
                      ORDER BY {order}
                      LIMIT $6",
                    unread = unread_with("$7", "$8")
                ),
                &[
                    &request.workspace,
                    &low,
                    &high,
                    &asked,
                    &request.destination,
                    &at_most(most),
                    &new_ids,
                    &rev,
                    &scan,
                ],
            )
            .map_err(backend)?;
        Ok(rows
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect())
    };
    // A side with no limit is open: `NULL` stands for the end of time on
    // that side, and the index still leads the read from the other.
    const LOW: &str = "coalesce($2::timestamptz, '-infinity')";
    const HIGH: &str = "coalesce($3::timestamptz, 'infinity')";
    // The most beads a window that keeps its start may hold.
    let room = max_beads.saturating_add(spare_beads);
    let mut between = stretch(
        tx,
        &format!("b.time_at >= {LOW} AND b.time_at <= {HIGH}"),
        "b.time_at DESC, b.seq DESC",
        "b.seq DESC",
        Some(from),
        Some(to),
        room,
    )?;
    let after = stretch(
        tx,
        &format!("b.time_at > {LOW} AND b.time_at <= {HIGH}"),
        "b.time_at, b.seq",
        "b.time_at, b.seq",
        Some(to),
        within_ms.map(|within_ms| moved(to, within_ms, true)),
        max_beads,
    )?;
    // Where no bead stands after the first new one, the new beads are the
    // latest there are to show, and the read runs on from the one before
    // it. Beads of one time stand in the order they arrived, as where a
    // source says only the day. A bead of a later time counts however far
    // off it is: `window_ms` leaves it out of the window and a source may
    // still name it, and either way these new beads arrived late.
    //
    // Only a bead that may be shown counts, and no more than `scan` are
    // read to find one. Where more than that stand after the first new
    // bead, such as a queue of beads still to be judged, one beyond them
    // would go unseen, so nothing says these are the latest.
    let first_seq = i64::try_from(first.seq).unwrap_or(i64::MAX);
    let standing_after: i64 = tx
        .query_one(
            STANDING_AFTER,
            &[&request.workspace, &from, &first_seq, &(scan + 1)],
        )
        .map_err(backend)?
        .get(0);
    // Latest first, so that all of those are among what is read.
    let runs_on = standing_after <= scan
        && stretch(
            tx,
            &format!("b.time_at >= {LOW} AND b.time_at <= {HIGH}"),
            "b.time_at DESC, b.seq DESC",
            "b.time_at DESC, b.seq DESC",
            Some(from),
            None,
            1,
        )?
        .iter()
        .all(|(_, at, seq)| (*at, *seq) < (from, first_seq));
    if !runs_on {
        between.truncate(max_beads as usize);
    }
    let before = stretch(
        tx,
        &format!("b.time_at >= {LOW} AND b.time_at < {HIGH}"),
        "b.time_at DESC, b.seq DESC",
        "b.time_at DESC, b.seq DESC",
        within_ms.map(|within_ms| moved(from, within_ms, false)),
        Some(from),
        if runs_on { room } else { max_beads },
    )?;
    let by_time = wanted.len();
    for (id, _, _) in between {
        want(&mut wanted, id);
    }
    let (mut before, mut after) = (before.into_iter().peekable(), after.into_iter().peekable());
    loop {
        let next = match (before.peek(), after.peek()) {
            (Some((_, earlier, _)), Some((_, later, _))) if from - *earlier <= *later - to => {
                before.next()
            }
            (Some(_), None) => before.next(),
            (_, Some(_)) => after.next(),
            (None, None) => break,
        };
        if let Some((id, _, _)) = next {
            want(&mut wanted, id);
        }
    }
    let reach = if runs_on && spare_beads > 0 {
        kept(tx, request, &wanted, by_time, room as usize)?
    } else {
        0
    };
    Ok((wanted, reach))
}

/// How many judge reads of a workspace are looked through, latest first,
/// for the one a window runs on from. A few checks may stand between one
/// read and the next. Where more do, or the judge's binding has changed
/// and it has no read of its own yet, none is found and the window starts
/// again: what is read to find a window stays bounded.
const READS_BACK: i64 = 8;

/// How many of `wanted` a window that keeps its start reaches for, where
/// those before `by_time` are shown whatever their time, those from it on
/// are the beads before the new ones, nearest first, and `room` is the
/// most beads the window may hold.
///
/// It reaches for the bead that this judge's read before this one opened
/// with, passing over those shown whatever their time. Where there is no
/// room for that bead, or it may no longer be shown, the window cannot
/// open as that one did, and starts again: nought, and the nearest
/// `max_beads` are shown.
fn kept<C: GenericClient>(
    tx: &mut C,
    request: &JudgePermitRequest<'_>,
    wanted: &[Uuid],
    by_time: usize,
    room: usize,
) -> Result<usize, StoreError> {
    if wanted.len() <= by_time {
        return Ok(0);
    }
    let rev = request.reader.binding_rev.as_bytes().as_slice();
    let last = tx
        .query_opt(
            "SELECT r.window_beads
               FROM (SELECT read_no, binding_rev, window_beads, seq
                       FROM core_memory.judge_reads
                      WHERE workspace_id = $1
                      ORDER BY seq DESC
                      LIMIT $3) AS r
              WHERE r.read_no = 1 AND r.binding_rev = $2
              ORDER BY r.seq DESC
              LIMIT 1",
            &[&request.workspace, &rev, &READS_BACK],
        )
        .map_err(backend)?;
    let Some(last) = last else {
        return Ok(0);
    };
    // A read's beads are recorded in the order they were shown, by time.
    let (regardless, by_distance) = wanted.split_at(by_time);
    let opening = last
        .get::<_, Vec<Uuid>>(0)
        .into_iter()
        .find(|id| !regardless.contains(id));
    Ok(by_distance
        .iter()
        .take(room.saturating_sub(by_time))
        .position(|id| Some(*id) == opening)
        .map_or(0, |place| by_time + place + 1))
}

/// What became of an arrow that ends currency which a read gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChainFate {
    Written,
    Held,
    NotCurrent,
    Taken,
}

impl ChainFate {
    fn note(self) -> Option<VerdictNote> {
        match self {
            ChainFate::Written => None,
            ChainFate::Held => Some(VerdictNote::AwaitsSecondRead),
            ChainFate::NotCurrent => Some(VerdictNote::NotCurrent),
            ChainFate::Taken => Some(VerdictNote::ChainTaken),
        }
    }
}

/// The arrow a stored key names.
fn arrow_named(name: &str) -> Result<Arrow, StoreError> {
    Arrow::from_name(name).ok_or_else(|| corrupt(format!("unknown arrow `{name}`")))
}

/// Queues a check for every statement that waits with a held arrow and has
/// none, in one workspace or in all of them. Erasing a bead removes the
/// held arrows that were about it, and the check of their statement with
/// them. Where that statement still waits with an arrow about other beads,
/// the check is owed again. It waits as long as any check does, counted
/// from when the newest of its arrows was held. Returns how many were
/// queued.
pub(crate) fn owe_missing_checks<C: GenericClient>(
    tx: &mut C,
    workspace: Option<&str>,
    now: Timestamp,
    check_after_ms: u64,
) -> Result<u64, StoreError> {
    tx.execute(
        "INSERT INTO core_memory.work
             (kind, item_id, event_id, workspace_id, scope, state, not_before, enqueued_at)
         SELECT 'second_read', b.bead_id, b.event_id, b.workspace_id, b.scope, 'ready',
                greatest($1::timestamptz,
                         max(p.proposed_at) + $2::bigint * interval '1 millisecond'),
                $1::timestamptz
           FROM core_memory.pending_chains AS p
           JOIN core_memory.beads AS b ON b.bead_id = p.source_bead
          WHERE ($3::text IS NULL OR p.workspace_id = $3)
            AND NOT EXISTS (
                SELECT 1 FROM core_memory.work AS w
                 WHERE w.kind = 'second_read' AND w.item_id = p.source_bead)
          GROUP BY b.bead_id, b.event_id, b.workspace_id, b.scope
         ON CONFLICT (kind, item_id) DO NOTHING",
        &[
            &now.0,
            &to_i64(check_after_ms, "check_after_ms")?,
            &workspace,
        ],
    )
    .map_err(backend)
}

/// Queues the check of a statement for an arrow held `at` now. One check
/// settles every arrow the statement waits with, so one that is queued
/// already is put off until this arrow has waited too. A wait of its own,
/// after a failed call, is kept if it is the longer.
///
/// A check of the statement that is under way was made for the arrows
/// held before this one: its worker's lease ran out, and it may still
/// answer. Its work goes back to the queue, so that what it says settles
/// nothing it was not asked about, and a check made afresh reads every
/// arrow the statement holds now.
fn owe_check<C: GenericClient>(
    tx: &mut C,
    source: Uuid,
    at: Timestamp,
    not_before: Timestamp,
) -> Result<(), StoreError> {
    // A problem whose wait is over is forgotten: what the check waits for
    // now is the new arrow, which a maintenance pass may cut short.
    tx.execute(
        "INSERT INTO core_memory.work AS w
             (kind, item_id, event_id, workspace_id, scope, state, not_before, enqueued_at)
         SELECT 'second_read', b.bead_id, b.event_id, b.workspace_id, b.scope, 'ready', $3, $2
           FROM core_memory.beads AS b WHERE b.bead_id = $1
         ON CONFLICT (kind, item_id) DO UPDATE
            SET state = CASE WHEN w.state = 'leased' THEN 'ready' ELSE w.state END,
                leased_until = CASE WHEN w.state = 'leased' THEN NULL ELSE w.leased_until END,
                not_before = greatest(w.not_before, excluded.not_before),
                problem = CASE WHEN w.state = 'failed' OR w.not_before > $2
                               THEN w.problem END",
        &[&source, &at.0, &not_before.0],
    )
    .map_err(backend)?;
    Ok(())
}

/// Numbers from the workspace's change counter, handed out in order.
struct Numbers {
    next: i64,
    left: usize,
}

impl Numbers {
    fn take(&mut self) -> Result<i64, StoreError> {
        if self.left == 0 {
            return Err(corrupt(
                "a judgment needed more change numbers than it took",
            ));
        }
        self.left -= 1;
        self.next += 1;
        Ok(self.next - 1)
    }
}

impl PostgresStore {
    pub(crate) fn write_claim_judgment(
        &mut self,
        claim: &JudgeClaim,
    ) -> Result<Option<JudgeBatch>, StoreError> {
        // Work that was handed out as often as it may be is set aside in a
        // transaction of its own. That takes row locks, and a transaction
        // that holds row locks must not then wait for a workspace: an
        // erasure holds the workspace and waits for the rows.
        let mut tx = write_transaction(self.client()?)?;
        hold_schema(&mut tx)?;
        for kind in [Purpose::Judge, Purpose::SecondRead] {
            set_aside_spent(&mut tx, kind, claim.max_attempts, claim.now)?;
        }
        // Every held arrow is owed its check.
        owe_missing_checks(&mut tx, None, claim.now, claim.check_after_ms)?;
        tx.commit().map_err(backend)?;

        let mut tx = write_transaction(self.client()?)?;
        hold_schema(&mut tx)?;
        let waits = claim.wait_for_reads_ms.is_some();
        let waited_since = moved(claim.now.0, claim.wait_for_reads_ms.unwrap_or(0), false);
        // A workspace with work that is due and no judge reading in it,
        // found without a lock. What is found is read again under the
        // workspace's lock before anything is done with it.
        let Some(found) = tx
            .query_opt(
                &format!(
                    "SELECT w.workspace_id
                       FROM core_memory.work AS w
                       JOIN core_memory.beads AS b ON b.bead_id = w.item_id
                      WHERE w.kind IN ('judge', 'second_read') AND {DUE} AND {READY}
                        AND NOT {BUSY}
                      ORDER BY w.not_before, w.enqueued_at, w.item_id
                      LIMIT 1"
                ),
                &[&claim.now.0, &waits, &waited_since],
            )
            .map_err(backend)?
        else {
            return Ok(None);
        };
        let workspace: String = found.get(0);
        begin_workspace_write(&mut tx, &workspace, None)?;
        // One judge reads in a workspace at a time, so that no pair is
        // read by two judges at once.
        if judge_reading(&mut tx, &workspace, claim.now)? {
            return Ok(None);
        }
        let id_key = workspace_key(&mut tx, &workspace)?;

        // An arrow that is held comes first.
        if let Some((source, held)) =
            lease_check(&mut tx, &workspace, None, claim.now, claim.lease_until)?
        {
            tx.commit().map_err(backend)?;
            return Ok(Some(JudgeBatch {
                workspace,
                id_key,
                work: JudgeWork::SecondRead { source, held },
            }));
        }

        // New beads: the one that has waited longest, the earliest in time
        // among those that have waited as long, and those near it in time,
        // so that each lies in the window of the others.
        let Some(head) = tx
            .query_opt(
                &format!(
                    "SELECT w.item_id, w.alone, b.time_at
                       FROM core_memory.work AS w
                       JOIN core_memory.beads AS b ON b.bead_id = w.item_id
                      WHERE w.workspace_id = $4 AND w.kind = 'judge' AND {DUE} AND {READY}
                      ORDER BY w.not_before, w.enqueued_at, b.time_at, b.seq
                      LIMIT 1
                        FOR UPDATE OF w SKIP LOCKED"
                ),
                &[&claim.now.0, &waits, &waited_since, &workspace],
            )
            .map_err(backend)?
        else {
            // Committed, so that a second read that was no longer owed
            // stays removed.
            tx.commit().map_err(backend)?;
            return Ok(None);
        };
        let head_id: Uuid = head.get(0);
        let at: OffsetDateTime = head.get(2);
        let mut ids = vec![head_id];
        // A bead that was part of a read that failed is read alone from
        // then on.
        if !head.get::<_, bool>(1) && claim.max_new > 1 {
            let rest = tx
                .query(
                    &format!(
                        "SELECT w.item_id
                           FROM core_memory.work AS w
                           JOIN core_memory.beads AS b ON b.bead_id = w.item_id
                          WHERE w.workspace_id = $4 AND w.kind = 'judge' AND {DUE} AND {READY}
                            AND NOT w.alone AND w.item_id <> $5
                            AND b.time_at >= $6 AND b.time_at <= $7
                          ORDER BY greatest(b.time_at - $8, $8 - b.time_at), b.seq
                          LIMIT $9
                            FOR UPDATE OF w SKIP LOCKED"
                    ),
                    &[
                        &claim.now.0,
                        &waits,
                        &waited_since,
                        &workspace,
                        &head_id,
                        &moved(at, claim.within_ms, false),
                        &moved(at, claim.within_ms, true),
                        &at,
                        &at_most(claim.max_new - 1),
                    ],
                )
                .map_err(backend)?;
            ids.extend(rest.iter().map(|row| row.get::<_, Uuid>(0)));
        }
        let attempts = lease(&mut tx, Purpose::Judge, &ids, claim.lease_until)?;
        tx.commit().map_err(backend)?;
        Ok(Some(JudgeBatch {
            workspace,
            id_key,
            work: JudgeWork::Window(
                ids.iter()
                    .map(|id| LeasedBead {
                        bead_id: BeadId(*id),
                        attempts: attempts.get(id).copied().unwrap_or(1),
                    })
                    .collect(),
            ),
        }))
    }

    pub(crate) fn write_permit_judgment(
        &mut self,
        request: &JudgePermitRequest<'_>,
    ) -> Result<JudgePermit, StoreError> {
        let judges = matches!(
            request.purpose,
            Purpose::Judge | Purpose::SecondRead | Purpose::PairRead
        );
        // A pair is read for a nomination, and nothing else is.
        if !judges || (request.purpose == Purpose::PairRead) != request.nominated.is_some() {
            return Err(corrupt("a judge's permit was asked for another purpose"));
        }
        let mut tx = write_transaction(self.client()?)?;
        // One number, for the receipt. From here to the commit nothing in
        // the workspace changes: no scope's state, no consent, no text.
        let receipt_seq = begin_workspace_write(&mut tx, request.workspace, Some(1))?
            .ok_or_else(|| corrupt("a workspace gave no change number"))?;
        // A nomination's read is permitted only to the worker that holds
        // its work now. One whose lease ran out, and whose request another
        // worker took, sends nothing.
        if let Some(nominated) = request.nominated {
            let held: bool = tx
                .query_one(
                    "SELECT EXISTS (
                         SELECT 1 FROM core_memory.work
                          WHERE kind = 'pair_read' AND item_id = $1 AND workspace_id = $2
                            AND state = 'leased' AND leased_until = $3)",
                    &[&nominated.call_id.0, &request.workspace, &nominated.lease.0],
                )
                .map_err(backend)?
                .get(0);
            if !held {
                return Ok(JudgePermit::NothingToJudge(Vec::new()));
            }
        }

        let mut asked: Vec<Uuid> = Vec::with_capacity(request.new.len());
        for bead in request.new {
            if !asked.contains(&bead.0) {
                asked.push(bead.0);
            }
        }
        let mut loaded = load_beads(&mut tx, request.workspace, request.destination, &asked)?;
        // A read of the beads near the new ones passes over the new beads
        // of the types it is told to. Nothing else does: a repair shows
        // the beads of its first call again, a check the statement its
        // arrows run from, and a pair is the two beads an operator named.
        //
        // Passing a bead over leaves one thing unasked: how it relates to
        // what came before it. What comes after it is read beside it, as
        // beside any stored bead. So a bead that a later one was read
        // before is not passed over: its own read is the only one that
        // shows the two together.
        let passes_over =
            request.purpose == Purpose::Judge && matches!(request.window, WindowOf::Near { .. });
        let (mut new, mut withheld) = (Vec::new(), Vec::new());
        let mut beside: Vec<Uuid> = Vec::new();
        for id in &asked {
            match loaded.remove(id) {
                Some(Loaded {
                    withheld: None,
                    shown: Some(bead),
                    ..
                }) if passes_over
                    && typed_as(&bead, request.pass_over)
                    && !followed(&mut tx, request, &bead)? =>
                {
                    withheld.push((BeadId(*id), Withheld::PassedOver));
                    beside.push(*id);
                }
                Some(Loaded {
                    withheld: None,
                    shown: Some(bead),
                    ..
                }) => new.push(bead),
                Some(Loaded {
                    withheld: Some(reason),
                    ..
                }) => withheld.push((BeadId(*id), reason)),
                // Not a bead of source content of this workspace.
                _ => withheld.push((BeadId(*id), Withheld::NothingToShow)),
            }
        }
        if new.is_empty() {
            return Ok(JudgePermit::NothingToJudge(withheld));
        }
        new.sort_by_key(|bead| (bead.time_at, bead.seq));

        // The beads beside them, most wanted first. Each is decided on its
        // own: a bead is shown only while its scope is active and has
        // granted the destination.
        // `must` of them, the first, are shown or nothing is.
        let named = |these: &[BeadId]| {
            let mut wanted: Vec<Uuid> = Vec::with_capacity(these.len());
            for bead in these {
                if !asked.contains(&bead.0) && !wanted.contains(&bead.0) {
                    wanted.push(bead.0);
                }
            }
            wanted
        };
        let (wanted, limits, must) = match request.window {
            WindowOf::These(these) => {
                let wanted = named(these);
                let all = wanted.len();
                (wanted, None, all)
            }
            WindowOf::Held { about, later } => {
                let mut wanted = named(about);
                let heads = wanted.len();
                // What the first read showed between the arrow's beads.
                // That read was within the limits of a read.
                for bead in between(&mut tx, request.workspace, &asked)? {
                    if !asked.contains(&bead) && !wanted.contains(&bead) {
                        wanted.push(bead);
                    }
                }
                // And what was said after the source, up to now.
                for bead in after(&mut tx, request, &asked, later)? {
                    if !asked.contains(&bead) && !wanted.contains(&bead) {
                        wanted.push(bead);
                    }
                }
                (wanted, None, heads)
            }
            WindowOf::Near {
                max_beads,
                max_bytes,
                ..
            } => {
                let (wanted, reach) = near(&mut tx, request, &new, &asked, &beside)?;
                (wanted, Some((max_beads as usize, reach, max_bytes)), 0)
            }
        };
        let mut found = load_beads(&mut tx, request.workspace, request.destination, &wanted)?;
        let (mut window, mut bytes) = (Vec::new(), 0u64);
        let mut missing = Vec::new();
        for (place, id) in wanted.iter().enumerate() {
            let bead = match found.remove(id) {
                Some(Loaded {
                    withheld: None,
                    pending,
                    shown: Some(bead),
                }) => (pending, bead),
                // A bead that only stood beside the others is left out.
                _ if place >= must => continue,
                Some(Loaded {
                    withheld: Some(reason),
                    ..
                }) => {
                    missing.push((BeadId(*id), reason));
                    continue;
                }
                _ => {
                    missing.push((BeadId(*id), Withheld::NothingToShow));
                    continue;
                }
            };
            let (pending, bead) = bead;
            if let Some((max_beads, reach, max_bytes)) = limits {
                // A bead that waits to be judged meets these when its own
                // turn comes. One this read passes over has no turn to
                // come, and is shown now.
                if pending && !beside.contains(id) {
                    continue;
                }
                // A window that keeps its start goes on past `max_beads`
                // to the bead it reaches for. Nothing takes it past
                // `max_bytes`.
                if (window.len() >= max_beads && place >= reach)
                    || bytes.saturating_add(bead.content.bytes()) > max_bytes
                {
                    break;
                }
            }
            bytes += bead.content.bytes();
            window.push(bead);
        }
        // A window that did not get to the bead it reached for, as where the
        // bytes ran out first, has no start to keep: it holds the nearest.
        if let Some((max_beads, reach, _)) = limits {
            let opening = reach.checked_sub(1).and_then(|place| wanted.get(place));
            if opening.is_some_and(|id| window.iter().all(|bead| bead.bead_id.0 != *id)) {
                window.truncate(max_beads);
            }
        }
        // The beads of a repair, and the beads a held arrow would end, are
        // shown together or not at all: the read is about all of them.
        if !missing.is_empty() {
            return Ok(JudgePermit::NothingToJudge(missing));
        }
        // One new bead and nothing beside it is no pair. Nothing is sent
        // and no receipt is written.
        if limits.is_some() && window.is_empty() && new.len() == 1 {
            return Ok(JudgePermit::NothingToCompare(withheld));
        }
        window.sort_by_key(|bead| (bead.time_at, bead.seq));
        let shown = Shown { window, new };

        let Some(Sending {
            bytes,
            reserved_tokens: reserved,
        }) = (request.sending)(&shown)
        else {
            return Ok(JudgePermit::Unsendable);
        };
        if let Some(budget) = request.budget {
            let spent = tx
                .query_one(
                    "SELECT count(*), coalesce(sum(reserved_tokens), 0)::bigint
                       FROM core_memory.outbound_calls
                      WHERE workspace_id = $1 AND binding_id = $2
                        AND permitted_at >= date_trunc('day', $3::timestamptz, 'UTC')",
                    &[
                        &request.workspace,
                        &request.reader.binding_id,
                        &request.at.0,
                    ],
                )
                .map_err(backend)?;
            let calls = to_u64(spent.get(0), "calls today")?;
            let tokens = to_u64(spent.get(1), "tokens today")?;
            if calls >= budget.max_requests_per_day
                || tokens.saturating_add(reserved) > budget.max_tokens_per_day
            {
                return Ok(JudgePermit::OverBudget);
            }
        }
        // The receipt names every bead shown, and the chunks whose text is
        // sent. A tool call is shown as what a model wrote about it, so
        // none of its chunks is.
        // The first call of a nomination's read takes the ID the
        // nomination holds. A receipt has one ID, so the request is read
        // once, whoever asks.
        let reserved_id = request
            .nominated
            .filter(|_| request.attempt == 1)
            .map(|nominated| nominated.call_id.0);
        let beads: Vec<Uuid> = shown.listed().map(|bead| bead.bead_id.0).collect();
        let chunks: Vec<Uuid> = shown
            .listed()
            .filter(|bead| matches!(bead.content, ShownContent::Text(_)))
            .map(|bead| bead.bead_id.0)
            .collect();
        let receipt = tx
            .query_one(
                "INSERT INTO core_memory.outbound_calls (
                     call_id, workspace_id, seq, purpose, scope, destination,
                     binding_id, binding_rev, model, attempt, repairs,
                     chunk_ids, bead_ids, bytes_sent, reserved_tokens, permitted_at,
                     held_until, request_id_header
                 ) VALUES (
                     coalesce($15::uuid, gen_random_uuid()), $1, $2, $3, NULL, $4, $5, $6, $7,
                     $8, $9, $10, $11, $12, $13, $14, $16, $17
                 ) RETURNING call_id",
                &[
                    &request.workspace,
                    &receipt_seq,
                    &request.purpose.as_str(),
                    &request.destination,
                    &request.reader.binding_id,
                    &request.reader.binding_rev.as_bytes().as_slice(),
                    &request.reader.model,
                    &i32::from(request.attempt),
                    &request.repairs.map(|call| call.0),
                    &chunks,
                    &beads,
                    &to_i64(bytes, "bytes sent")?,
                    &to_i64(reserved, "reserved tokens")?,
                    &request.at.0,
                    &reserved_id,
                    &request.lease.0,
                    &request.request_id_header,
                ],
            )
            .map_err(backend)?;
        let call_id = CallId(receipt.get::<_, Uuid>(0));
        // The receipt is durable before any text leaves this function.
        tx.commit().map_err(backend)?;
        Ok(JudgePermit::Granted {
            call_id,
            shown,
            withheld,
        })
    }

    pub(crate) fn write_finish_judgment(
        &mut self,
        f: &JudgmentFinish<'_>,
    ) -> Result<JudgmentFinished, StoreError> {
        let mut tx = write_transaction(self.client()?)?;
        begin_workspace_write(&mut tx, f.workspace, None)?;
        // A provider's own count of tokens is a number from outside.
        let tokens = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
        let recorded = tx
            .execute(
                "INSERT INTO core_memory.outbound_results
                     (call_id, result, input_tokens, output_tokens, finished_at)
                 SELECT o.call_id, $2, $3, $4, $5
                   FROM core_memory.outbound_calls AS o
                  WHERE o.call_id = $1 AND o.workspace_id = $6
                    AND o.purpose IN ('judge', 'second_read', 'pair_read')
                 ON CONFLICT (call_id) DO NOTHING",
                &[
                    &f.call_id.0,
                    &f.result.as_str(),
                    &f.usage.map(|u| tokens(u.input_tokens)),
                    &f.usage.map(|u| tokens(u.output_tokens)),
                    &f.at.0,
                    &f.workspace,
                ],
            )
            .map_err(backend)?;
        if recorded == 0 {
            // The end of this call is recorded: an earlier try committed,
            // and its answer was lost on the way back. What that try
            // stored and settled stands. Or the call has no receipt of a
            // judge's in this workspace, and then nothing is stored for it.
            let stored = stored_by(&mut tx, f.call_id)?;
            tx.commit().map_err(backend)?;
            return Ok(stored);
        }
        let finished = match f.judgment {
            Some(judgment) => store_judgment(&mut tx, f, judgment)?,
            None => JudgmentFinished::default(),
        };
        update_work(&mut tx, f.work, Some(f.lease))?;
        tx.commit().map_err(backend)?;
        Ok(finished)
    }

    /// Queues for the judge the beads of a scope that no judge has read
    /// as new: those stored before a judge was configured. With `again`,
    /// also those that only other judges than this one have read. A tool
    /// call's bead is queued only once a model has written about the call.
    /// A bead read beside one other that an operator named has not had its
    /// own read, and is queued.
    ///
    /// A chunk's bead whose latest read gave it one of the types in
    /// `pass_over` is left as it is: the judge would pass it over again.
    /// It is queued once its type, or the list, no longer says so.
    pub fn queue_judgments(
        &mut self,
        scope: &str,
        again: Option<&ReaderRef>,
        pass_over: &[String],
        at: Timestamp,
    ) -> Result<QueuedReads, StoreError> {
        let queued = self.write_queue_judgments(scope, again, pass_over, at);
        self.settled(queued)
    }

    fn write_queue_judgments(
        &mut self,
        scope: &str,
        again: Option<&ReaderRef>,
        pass_over: &[String],
        at: Timestamp,
    ) -> Result<QueuedReads, StoreError> {
        let mut tx = write_transaction(self.client()?)?;
        // The workspace is held, so no bead of the scope is erased between
        // being found live and being queued.
        match begin_write(&mut tx, scope, None)? {
            None => return Ok(QueuedReads::ScopeNotActive(None)),
            Some(writing) if writing.state != ScopeState::Active => {
                return Ok(QueuedReads::ScopeNotActive(Some(writing.state)));
            }
            Some(_) => {}
        }
        let this_judge = again.map(|judge| judge.binding_rev.as_bytes().as_slice());
        let rows = tx
            .query(
                &format!(
                    "INSERT INTO core_memory.work
                         (kind, item_id, event_id, workspace_id, scope, state, not_before,
                          enqueued_at)
                     SELECT 'judge', b.bead_id, b.event_id, b.workspace_id, b.scope, 'ready',
                            $2, $2
                       FROM core_memory.beads AS b
                      WHERE b.scope = $1 AND b.state = 'live' AND b.kind IN ('chunk', 'tool')
                        AND (b.kind = 'chunk' OR EXISTS (
                            SELECT 1 FROM core_memory.tool_outcomes AS o
                             WHERE o.event_id = b.event_id))
                        AND NOT {passed_over}
                        AND NOT EXISTS (
                            SELECT 1 FROM core_memory.judge_reads AS r
                              JOIN core_memory.outbound_calls AS o ON o.call_id = r.call_id
                             WHERE r.new_beads @> ARRAY[b.bead_id] AND r.read_no = 1
                               AND o.purpose <> 'pair_read'
                               AND ($3::bytea IS NULL OR r.binding_rev = $3))
                     ON CONFLICT (kind, item_id) DO NOTHING
                     RETURNING (SELECT x.kind FROM core_memory.beads AS x
                                 WHERE x.bead_id = item_id)",
                    passed_over = passed_over("$4")
                ),
                &[&scope, &at.0, &this_judge, &pass_over],
            )
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        let tool_calls = rows
            .iter()
            .filter(|row| row.get::<_, &str>(0) == "tool")
            .count() as u64;
        Ok(QueuedReads::Queued {
            chunks: rows.len() as u64 - tool_calls,
            tool_calls,
            embeddings: 0,
        })
    }
}

/// The one scope a bead's content belongs to: its own for a bead of source
/// content. A group bead belongs to one scope when the members it was made
/// with all do. Those were written with it, by the same call, and never
/// change, so what an export of one scope gives stays given. A member added
/// later from another scope is left out of that export with its edge.
/// `bead` is an SQL expression.
fn home_scope(bead: &str) -> String {
    format!(
        "(SELECT CASE h.kind
                 WHEN 'group' THEN (
                     SELECT CASE WHEN count(DISTINCT mb.scope) = 1 THEN min(mb.scope) END
                       FROM core_memory.edges AS hm
                       JOIN core_memory.beads AS mb ON mb.bead_id = hm.to_bead
                      WHERE hm.from_bead = h.bead_id AND hm.arrow = 'consists'
                        AND hm.call_id = h.call_id)
                 ELSE h.scope
                 END
            FROM core_memory.beads AS h
           WHERE h.bead_id = {bead})"
    )
}

/// The condition that keeps an export of one scope to what lies wholly
/// inside it. A judge reads across the scopes of a workspace, so what it
/// says can join beads of two scopes, and an export of one scope does not
/// say that the other exists. `$scope` is the parameter that holds the
/// scope, or NULL for all of them.
fn inside(scope: &str, beads: &[&str]) -> String {
    let all: Vec<String> = beads
        .iter()
        .map(|bead| format!("{} = {scope}", home_scope(bead)))
        .collect();
    format!("({scope}::text IS NULL OR ({}))", all.join(" AND "))
}

/// The same condition for a row that carries the scopes of its beads
/// itself. `scopes` are its columns that hold them.
fn within(scope: &str, scopes: &[&str]) -> String {
    let all: Vec<String> = scopes
        .iter()
        .map(|column| format!("{column} = {scope}"))
        .collect();
    format!("({scope}::text IS NULL OR ({}))", all.join(" AND "))
}

/// The change numbers of what a judge wrote, as branches of the query that
/// finds the next page of an export. `$1` is the workspace, `$2` the
/// number to start after and `$3` the scope.
pub(crate) fn exported_seqs() -> String {
    format!(
        "UNION ALL
         SELECT b.seq FROM core_memory.beads AS b
          WHERE b.workspace_id = $1 AND b.seq > $2 AND b.kind = 'group'
            AND b.state = 'live' AND {beads}
         UNION ALL
         SELECT x.seq FROM core_memory.edges AS x
          WHERE x.workspace_id = $1 AND x.seq > $2 AND {edges}
         UNION ALL
         SELECT v.seq FROM core_memory.verdicts AS v
          WHERE v.workspace_id = $1 AND v.seq > $2 AND {verdicts}
         UNION ALL
         SELECT n.seq FROM core_memory.name_links AS n
          WHERE n.workspace_id = $1 AND n.seq > $2 AND {names}",
        beads = inside("$3", &["b.bead_id"]),
        edges = inside("$3", &["x.from_bead", "x.to_bead"]),
        verdicts = within("$3", &["v.earlier_scope", "v.later_scope"]),
        names = within("$3", &["n.a_scope", "n.b_scope"]),
    )
}

/// The columns of an edge `x`, in the order [`edge_record`] reads them.
const EDGE_COLUMNS: &str =
    "x.seq, x.edge_type, x.from_bead, x.to_bead, x.call_id, x.created_at, x.arrow";

/// An edge as an export gives it.
fn edge_record(row: &postgres::Row, workspace: &str) -> Result<EdgeRecord, StoreError> {
    let edge_type: &str = row.get(1);
    Ok(EdgeRecord {
        workspace: workspace.to_string(),
        seq: to_u64(row.get(0), "change number")?,
        edge_type: EdgeType::from_name(edge_type)
            .ok_or_else(|| corrupt(format!("unknown relationship `{edge_type}`")))?,
        arrow: arrow_named(row.get(6))?,
        from_bead: BeadId(row.get::<_, Uuid>(2)),
        to_bead: BeadId(row.get::<_, Uuid>(3)),
        call_id: CallId(row.get::<_, Uuid>(4)),
        created_at: Timestamp(row.get::<_, OffsetDateTime>(5)),
    })
}

/// The columns of a verdict `v` and the read `r` that gave it, in the
/// order [`verdict_record`] reads them.
const VERDICT_COLUMNS: &str = "v.seq, v.earlier_bead, v.later_bead, v.verdict, v.direction,
    v.arrow, v.note, v.columns, v.columns_rev, v.call_id, r.read_no, r.rubric_rev,
    r.binding_id, r.binding_rev, r.model, r.judged_at, v.earlier_scope, v.later_scope";

/// A verdict as an export gives it.
fn verdict_record(row: &postgres::Row, workspace: &str) -> Result<VerdictRecord, StoreError> {
    let named = |name: &str, what: &str| corrupt(format!("unknown {what} `{name}`"));
    let seq = to_u64(row.get(0), "change number")?;
    let (verdict, direction): (&str, &str) = (row.get(3), row.get(4));
    let Json(columns): Json<PairColumns> = row.try_get(7).map_err(|e| {
        corrupt(format!(
            "the columns of verdict {seq} do not read back: {e}"
        ))
    })?;
    Ok(VerdictRecord {
        workspace: workspace.to_string(),
        seq,
        earlier_bead: BeadId(row.get::<_, Uuid>(1)),
        later_bead: BeadId(row.get::<_, Uuid>(2)),
        earlier_scope: row.get(16),
        later_scope: row.get(17),
        verdict: Verdict::from_name(verdict).ok_or_else(|| named(verdict, "verdict"))?,
        arrow: row.get::<_, Option<&str>>(5).map(arrow_named).transpose()?,
        direction: Direction::from_name(direction).ok_or_else(|| named(direction, "direction"))?,
        note: row
            .get::<_, Option<&str>>(6)
            .map(|note| VerdictNote::from_name(note).ok_or_else(|| named(note, "note")))
            .transpose()?,
        read_no: u8::try_from(row.get::<_, i32>(10))
            .map_err(|_| corrupt(format!("verdict {seq} has no read number")))?,
        columns,
        columns_rev: to_u32(row.get(8), "columns revision")?,
        judge: JudgeRef {
            binding_id: row.get(12),
            binding_rev: digest(row.get(13), "binding revision")?,
            model: row.get(14),
            rubric_rev: to_u32(row.get(11), "rubric revision")?,
        },
        call_id: CallId(row.get::<_, Uuid>(9)),
        judged_at: Timestamp(row.get::<_, OffsetDateTime>(15)),
    })
}

/// Adds what a judge wrote, with change numbers after `after` and up to
/// `last`, to the changes of an export.
pub(crate) fn export_judgments(
    tx: &mut postgres::Transaction<'_>,
    workspace: &str,
    (after, last): (i64, i64),
    scope: Option<&str>,
    changes: &mut BTreeMap<u64, Change>,
) -> Result<(), StoreError> {
    let at = |row: &postgres::Row, column: usize| Timestamp(row.get::<_, OffsetDateTime>(column));

    // ---- the beads a judge made ----
    let rows = tx
        .query(
            &format!(
                "SELECT b.bead_id, b.seq, b.call_id, b.created_at
                   FROM core_memory.beads AS b
                  WHERE b.workspace_id = $1 AND b.seq > $2 AND b.seq <= $3
                    AND b.kind = 'group' AND b.state = 'live' AND {inside}
                  ORDER BY b.seq",
                inside = inside("$4", &["b.bead_id"])
            ),
            &[&workspace, &after, &last, &scope],
        )
        .map_err(backend)?;
    for row in &rows {
        let bead_id = BeadId(row.get::<_, Uuid>(0));
        let call: Option<Uuid> = row.get(2);
        let record = BeadRecord {
            bead_id,
            workspace: workspace.to_string(),
            seq: to_u64(row.get(1), "change number")?,
            made: MadeBead::Group,
            call_id: CallId(
                call.ok_or_else(|| corrupt(format!("bead {bead_id} names no judge's call")))?,
            ),
            created_at: at(row, 3),
        };
        changes.insert(record.seq, Change::Bead(Box::new(record)));
    }

    // ---- relationships ----
    let rows = tx
        .query(
            &format!(
                "SELECT {EDGE_COLUMNS}
                   FROM core_memory.edges AS x
                  WHERE x.workspace_id = $1 AND x.seq > $2 AND x.seq <= $3 AND {inside}
                  ORDER BY x.seq",
                inside = inside("$4", &["x.from_bead", "x.to_bead"])
            ),
            &[&workspace, &after, &last, &scope],
        )
        .map_err(backend)?;
    for row in &rows {
        let record = edge_record(row, workspace)?;
        changes.insert(record.seq, Change::Edge(Box::new(record)));
    }

    // ---- verdicts, each with the read that gave it ----
    let rows = tx
        .query(
            &format!(
                "SELECT {VERDICT_COLUMNS}
                   FROM core_memory.verdicts AS v
                   JOIN core_memory.judge_reads AS r ON r.call_id = v.call_id
                  WHERE v.workspace_id = $1 AND v.seq > $2 AND v.seq <= $3 AND {inside}
                  ORDER BY v.seq",
                inside = within("$4", &["v.earlier_scope", "v.later_scope"])
            ),
            &[&workspace, &after, &last, &scope],
        )
        .map_err(backend)?;
    for row in &rows {
        let record = verdict_record(row, workspace)?;
        changes.insert(record.seq, Change::Verdict(Box::new(record)));
    }

    // ---- name links ----
    let rows = tx
        .query(
            &format!(
                "SELECT n.seq, n.a_bead, n.a_start, n.a_end, n.b_bead, n.b_start, n.b_end,
                        n.call_id, n.linked_at, n.a_scope, n.b_scope
                   FROM core_memory.name_links AS n
                  WHERE n.workspace_id = $1 AND n.seq > $2 AND n.seq <= $3 AND {inside}
                  ORDER BY n.seq",
                inside = within("$4", &["n.a_scope", "n.b_scope"])
            ),
            &[&workspace, &after, &last, &scope],
        )
        .map_err(backend)?;
    for row in &rows {
        let record = NameLinkRecord {
            workspace: workspace.to_string(),
            seq: to_u64(row.get(0), "change number")?,
            a_bead: BeadId(row.get::<_, Uuid>(1)),
            a_scope: row.get(9),
            a_start: to_u64(row.get(2), "name offset")?,
            a_end: to_u64(row.get(3), "name offset")?,
            b_bead: BeadId(row.get::<_, Uuid>(4)),
            b_scope: row.get(10),
            b_start: to_u64(row.get(5), "name offset")?,
            b_end: to_u64(row.get(6), "name offset")?,
            call_id: CallId(row.get::<_, Uuid>(7)),
            linked_at: at(row, 8),
        };
        changes.insert(record.seq, Change::NameLink(Box::new(record)));
    }
    Ok(())
}

/// What a call that already ended stored, for a caller that asks again.
fn stored_by<C: GenericClient>(tx: &mut C, call: CallId) -> Result<JudgmentFinished, StoreError> {
    let row = tx
        .query_one(
            "SELECT (SELECT coalesce(cardinality(r.new_beads), 0)
                       FROM core_memory.judge_reads AS r WHERE r.call_id = $1),
                    (SELECT count(*) FROM core_memory.verdicts WHERE call_id = $1),
                    (SELECT count(*) FROM core_memory.edges
                      WHERE call_id = $1 AND arrow NOT IN ('repl', 'withdraws', 'consists')),
                    (SELECT count(DISTINCT from_bead) FROM core_memory.edges
                      WHERE call_id = $1 AND arrow IN ('repl', 'withdraws')),
                    (SELECT count(*) FROM core_memory.pending_chains WHERE call_id = $1),
                    (SELECT count(DISTINCT from_bead) FROM core_memory.edges
                      WHERE call_id = $1 AND arrow = 'consists'),
                    (SELECT count(*) FROM core_memory.name_links WHERE call_id = $1)",
            &[&call.0],
        )
        .map_err(backend)?;
    let count = |column: usize| -> u32 {
        let n: Option<i64> = row
            .try_get::<_, Option<i64>>(column)
            .ok()
            .flatten()
            .or_else(|| {
                row.try_get::<_, Option<i32>>(column)
                    .ok()
                    .flatten()
                    .map(i64::from)
            });
        u32::try_from(n.unwrap_or(0)).unwrap_or(u32::MAX)
    };
    Ok(JudgmentFinished {
        judged: count(0),
        verdicts: count(1),
        edges: count(2),
        chains: count(3),
        held: count(4),
        chains_dropped: 0,
        groups: count(5),
        names: count(6),
        dropped: 0,
    })
}

/// Stores what a valid reply says, for the beads that may still have
/// something stored about them.
fn store_judgment(
    tx: &mut postgres::Transaction<'_>,
    f: &JudgmentFinish<'_>,
    j: &JudgmentWrite,
) -> Result<JudgmentFinished, StoreError> {
    let mut finished = JudgmentFinished {
        dropped: j.verdicts.len() as u32,
        ..JudgmentFinished::default()
    };
    // Only beads the call's receipt names: a judge says nothing about a
    // bead it was not shown.
    let receipt = tx
        .query_one(
            "SELECT purpose, bead_ids, coalesce(repairs, call_id)
               FROM core_memory.outbound_calls WHERE call_id = $1",
            &[&f.call_id.0],
        )
        .map_err(backend)?;
    let second_read = receipt.get::<_, &str>(0) == Purpose::SecondRead.as_str();
    // The read of a pair an operator named: its work is one item, under
    // the ID its first call took.
    let nominated: Option<Uuid> =
        (receipt.get::<_, &str>(0) == Purpose::PairRead.as_str()).then(|| receipt.get(2));
    let kind = if second_read {
        Purpose::SecondRead
    } else {
        Purpose::Judge
    };
    let named: Vec<Uuid> = receipt.get::<_, Option<Vec<Uuid>>>(1).unwrap_or_default();
    // Of those, the ones that are live in a scope that is active. A bead
    // erased while the judge read, or whose scope stopped, gets nothing.
    let valid: BTreeSet<Uuid> = tx
        .query(
            "SELECT b.bead_id
               FROM core_memory.beads AS b
               JOIN core_memory.scopes AS s ON s.scope = b.scope
              WHERE b.workspace_id = $1 AND b.bead_id = ANY ($2)
                AND b.state = 'live' AND s.state = 'active'",
            &[&f.workspace, &named],
        )
        .map_err(backend)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    // A second read settles its held arrow only if what it says of every
    // bead the arrow would end may be stored. A head that is live in a
    // scope that is not active may not be written about now, and the
    // arrow would be lost: the second read is owed again instead, and is
    // put back below as a new bead in a stopped scope is. A head that was
    // erased took the held arrow with it.
    let waits = match f.settles {
        Some(source) => tx
            .query_one(
                "SELECT EXISTS (
                     SELECT 1
                       FROM core_memory.pending_chains AS p
                       JOIN core_memory.beads AS b ON b.bead_id = ANY (p.head_beads)
                       JOIN core_memory.scopes AS s ON s.scope = b.scope
                      WHERE p.source_bead = $1 AND b.state = 'live' AND s.state <> 'active')",
                &[&source.0],
            )
            .map_err(backend)?
            .get::<_, bool>(0)
            .then_some(source.0),
        None => None,
    };
    // Of the new beads, the ones still owed a judgment by this call: their
    // work is still held under its lease, and is done now. A bead whose
    // work is gone was erased, or judged by another worker. A bead whose
    // work is held under another lease was handed to another worker after
    // this one's lease ran out: that worker judges it, and this one's
    // reply stores nothing for it.
    let new: Vec<Uuid> = j
        .new_beads
        .iter()
        .map(|bead| bead.0)
        .filter(|id| valid.contains(id) && waits != Some(*id))
        .collect();
    let owed: BTreeSet<Uuid> = match nominated {
        // A nomination's read ends here, whatever may be stored: it is
        // read once. Something is stored only while both of its beads may
        // be written about, since all it says is about the two.
        Some(item) => {
            let held = tx
                .execute(
                    "DELETE FROM core_memory.work
                      WHERE kind = 'pair_read' AND item_id = $1
                        AND state = 'leased' AND leased_until = $2",
                    &[&item, &f.lease.0],
                )
                .map_err(backend)?
                == 1;
            if held && named.iter().all(|bead| valid.contains(bead)) {
                new.iter().copied().collect()
            } else {
                BTreeSet::new()
            }
        }
        None => tx
            .query(
                "DELETE FROM core_memory.work
                  WHERE kind = $1 AND item_id = ANY ($2)
                    AND state = 'leased' AND leased_until = $3
                 RETURNING item_id",
                &[&kind.as_str(), &new, &f.lease.0],
            )
            .map_err(backend)?
            .iter()
            .map(|row| row.get(0))
            .collect(),
    };
    // A new bead that may not be written about now, because its scope
    // stopped being active while the judge read, is put back, and so is
    // the source of a held arrow whose head's scope stopped. Its work
    // would otherwise keep the lease, and with it every other judge out of
    // the workspace, until the lease ran out. Its attempt is given back:
    // nothing about it was wrong.
    // A nomination's work is in no queue: it ended above.
    if nominated.is_none() {
        let all_new: Vec<Uuid> = j.new_beads.iter().map(|bead| bead.0).collect();
        tx.execute(
            "UPDATE core_memory.work
                SET state = 'ready', leased_until = NULL, attempts = greatest(attempts - 1, 0),
                    not_before = $3, problem = 'scope_not_active'
              WHERE kind = $1 AND item_id = ANY ($2)
                AND state = 'leased' AND leased_until = $4",
            &[&kind.as_str(), &all_new, &f.at.0, &f.lease.0],
        )
        .map_err(backend)?;
    }
    if owed.is_empty() {
        return Ok(finished);
    }
    // A valid second read settles the arrow it was held for, whatever it
    // says: the arrow is written below if this read gives it again.
    if let Some(source) = f.settles.filter(|source| owed.contains(&source.0)) {
        tx.execute(
            "DELETE FROM core_memory.pending_chains WHERE source_bead = $1",
            &[&source.0],
        )
        .map_err(backend)?;
    }
    let is_valid = |bead: &BeadId| valid.contains(&bead.0);
    let is_owed = |bead: &BeadId| owed.contains(&bead.0);

    let verdicts: Vec<_> = j
        .verdicts
        .iter()
        .filter(|v| is_owed(&v.read_for) && is_valid(&v.earlier) && is_valid(&v.later))
        .collect();
    let edges: Vec<_> = j
        .edges
        .iter()
        .filter(|e| is_owed(&e.read_for) && is_valid(&e.from) && is_valid(&e.to))
        .collect();
    let (chains, unwritten): (Vec<&ChainWrite>, Vec<&ChainWrite>) =
        j.chains.iter().partition(|c| {
            c.read_for.iter().all(is_owed) && is_valid(&c.source) && c.heads.iter().all(is_valid)
        });
    let names: Vec<_> = j
        .names
        .iter()
        .filter(|n| is_owed(&n.read_for) && is_valid(&n.a_bead) && is_valid(&n.b_bead))
        .collect();
    // The contradictions that wait for their check, where both statements
    // may still be written about.
    let disputes: Vec<&DisputeWrite> = j
        .disputes
        .iter()
        .filter(|d| is_owed(&d.read_for) && is_valid(&d.source) && is_valid(&d.other))
        .collect();
    // A group keeps the members that may still be written about. A new
    // bead that is no longer owed a judgment is not one of them.
    let groups: Vec<(Option<BeadId>, BeadId, Vec<Uuid>)> = j
        .groups
        .iter()
        .filter_map(|group| {
            let members: Vec<Uuid> = group
                .members
                .iter()
                .filter(|member| {
                    is_valid(member) && (!j.new_beads.contains(member) || is_owed(member))
                })
                .map(|member| member.0)
                .collect();
            let joined = members.iter().any(|member| owed.contains(member));
            (joined && members.len() >= 2).then_some((group.existing, group.bead_id, members))
        })
        .collect();

    // Numbers for every row this may write: the read, each verdict, each
    // relationship, each arrow that ends currency or the held arrow in its
    // place, each group bead with its edges, and each name link.
    let chain_rows: usize = chains.iter().map(|c| c.heads.len().max(1)).sum();
    let group_rows: usize = groups.iter().map(|(_, _, members)| 1 + members.len()).sum();
    let count =
        1 + verdicts.len() + edges.len() + chain_rows + disputes.len() + group_rows + names.len();
    let take = i32::try_from(count).map_err(|_| corrupt("a judgment is too large to store"))?;
    let first = begin_workspace_write(tx, f.workspace, Some(take))?
        .ok_or_else(|| corrupt("a workspace gave no change number"))?;
    let mut numbers = Numbers {
        next: first,
        left: count,
    };

    // ---- the read ----
    let judged: Vec<Uuid> = j
        .new_beads
        .iter()
        .map(|bead| bead.0)
        .filter(|id| owed.contains(id))
        .collect();
    let window: Vec<Uuid> = j.window_beads.iter().map(|bead| bead.0).collect();
    tx.execute(
        "INSERT INTO core_memory.judge_reads (
             call_id, workspace_id, seq, read_no, new_beads, window_beads, rubric_rev,
             binding_id, binding_rev, model, judged_at
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
        &[
            &f.call_id.0,
            &f.workspace,
            &numbers.take()?,
            &i32::from(j.read_no),
            &judged,
            &window,
            &to_i32(j.rubric_rev, "rubric revision")?,
            &f.reader.binding_id,
            &f.reader.binding_rev.as_bytes().as_slice(),
            &f.reader.model,
            &f.at.0,
        ],
    )
    .map_err(backend)?;
    finished.judged = judged.len() as u32;
    // The verdicts are numbered first and written once it is known what
    // became of their arrows: a reader of the changes gets what the judge
    // said of each pair, and then what that amounted to.
    let verdict_seqs: Vec<i64> = verdicts
        .iter()
        .map(|_| numbers.take())
        .collect::<Result<_, _>>()?;

    // ---- arrows that end currency ----
    // What is current, and which sources already end beads, as the
    // workspace stands now. Both change as this read's own arrows are
    // written.
    let mut involved: Vec<Uuid> = Vec::new();
    for chain in &chains {
        involved.push(chain.source.0);
        involved.extend(chain.heads.iter().map(|head| head.0));
    }
    let mut ended: BTreeSet<Uuid> = tx
        .query(
            "SELECT to_bead FROM core_memory.edges
              WHERE arrow IN ('repl', 'withdraws') AND to_bead = ANY ($1)",
            &[&involved],
        )
        .map_err(backend)?
        .iter()
        .map(|row| row.get(0))
        .collect();
    // For each source that already ends beads: the arrow, and how many.
    let mut carried: BTreeMap<Uuid, (Arrow, usize)> = BTreeMap::new();
    for row in &tx
        .query(
            "SELECT from_bead, min(arrow), count(*) FROM core_memory.edges
              WHERE arrow IN ('repl', 'withdraws') AND from_bead = ANY ($1)
              GROUP BY from_bead",
            &[&involved],
        )
        .map_err(backend)?
    {
        let ends = usize::try_from(row.get::<_, i64>(2)).unwrap_or(usize::MAX);
        carried.insert(row.get(0), (arrow_named(row.get(1))?, ends));
    }
    // The arrows that wait for a second read and share a bead with this
    // read's: their sources, and every bead they are about.
    let mut held: BTreeSet<Uuid> = BTreeSet::new();
    let mut touched: BTreeSet<Uuid> = BTreeSet::new();
    for row in &tx
        .query(
            "SELECT source_bead, head_beads FROM core_memory.pending_chains
              WHERE workspace_id = $2 AND arrow IN ('repl', 'withdraws')
                AND (source_bead = ANY ($1) OR head_beads && $1)",
            &[&involved, &f.workspace],
        )
        .map_err(backend)?
    {
        let source: Uuid = row.get(0);
        let heads: Vec<Uuid> = row.get(1);
        held.insert(source);
        touched.insert(source);
        touched.extend(heads);
    }
    // What became of the arrow of each pair of a later statement and a
    // bead it would end.
    let mut fates: BTreeMap<(Uuid, Uuid), ChainFate> = BTreeMap::new();
    for chain in &unwritten {
        // One of its beads may no longer have anything stored about it.
        for head in &chain.heads {
            fates.insert((chain.source.0, head.0), ChainFate::NotCurrent);
        }
    }
    for chain in &chains {
        let source = chain.source.0;
        let heads: Vec<Uuid> = chain.heads.iter().map(|head| head.0).collect();
        // A chain grows at its head: the later statement and each bead it
        // ends must be current.
        let current = !ended.contains(&source) && heads.iter().all(|head| !ended.contains(head));
        let room = match carried.get(&source) {
            None => true,
            Some((carries, ends)) => *carries == chain.arrow && ends + heads.len() <= 2,
        };
        // An arrow that shares a bead with one that waits for its second
        // read waits too, and is read again after it. Written now, it
        // could make the other unwritable: a replacement of a statement
        // whose own replacement is held would end that statement first.
        // A second read settles the oldest held arrow of those it shares a
        // bead with: the later ones wait for it, and not it for them.
        let touches = !second_read
            && std::iter::once(&source)
                .chain(heads.iter())
                .any(|bead| touched.contains(bead));
        let fate = if !current {
            ChainFate::NotCurrent
        } else if !room || held.contains(&source) {
            ChainFate::Taken
        } else if chain.hold || touches {
            tx.execute(
                "INSERT INTO core_memory.pending_chains
                     (source_bead, workspace_id, arrow, head_beads, ordinal, call_id,
                      proposed_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[
                    &source,
                    &f.workspace,
                    &chain.arrow.as_str(),
                    &heads,
                    &numbers.take()?,
                    &f.call_id.0,
                    &f.at.0,
                ],
            )
            .map_err(backend)?;
            // The check is owed, and waits for what may be said meanwhile.
            owe_check(tx, source, f.at, f.check_not_before)?;
            held.insert(source);
            touched.insert(source);
            touched.extend(heads.iter().copied());
            ChainFate::Held
        } else {
            for head in &heads {
                tx.execute(
                    "INSERT INTO core_memory.edges
                         (workspace_id, seq, edge_type, arrow, from_bead, to_bead, call_id,
                          created_at)
                     VALUES ($1, $2, 'leadsto', $3, $4, $5, $6, $7)",
                    &[
                        &f.workspace,
                        &numbers.take()?,
                        &chain.arrow.as_str(),
                        &source,
                        head,
                        &f.call_id.0,
                        &f.at.0,
                    ],
                )
                .map_err(backend)?;
                ended.insert(*head);
            }
            let ends = carried.get(&source).map_or(0, |(_, ends)| *ends);
            carried.insert(source, (chain.arrow, ends + heads.len()));
            ChainFate::Written
        };
        match fate {
            ChainFate::Written => finished.chains += 1,
            ChainFate::Held => finished.held += 1,
            ChainFate::NotCurrent | ChainFate::Taken => finished.chains_dropped += 1,
        }
        for head in heads {
            fates.insert((source, head), fate);
        }
    }

    // ---- contradictions that wait ----
    // One row holds every bead a statement is said to contradict. A row is
    // never changed, so one that gains a bead is written again. The check
    // is the one that settles an arrow of the same statement that ends
    // beads.
    for dispute in &disputes {
        let source = dispute.source.0;
        let waiting = tx
            .query_opt(
                "DELETE FROM core_memory.pending_chains AS p
                  WHERE p.source_bead = $1 AND p.arrow = '!contradicts'
              RETURNING p.head_beads, p.call_id,
                        (SELECT o.purpose = 'pair_read' FROM core_memory.outbound_calls AS o
                          WHERE o.call_id = p.call_id)",
                &[&source],
            )
            .map_err(backend)?;
        let mut others: Vec<Uuid> = waiting.as_ref().map(|row| row.get(0)).unwrap_or_default();
        if !others.contains(&dispute.other.0) {
            others.push(dispute.other.0);
        }
        // The row is its latest read's. A pair an operator named does not
        // take over one a read of the judge's own held: what a check is
        // shown beyond the beads of its arrows goes by whose read held
        // them, and a named pair brings nothing with it.
        let held_by = match &waiting {
            Some(row) if nominated.is_some() && !row.get::<_, Option<bool>>(2).unwrap_or(false) => {
                row.get::<_, Uuid>(1)
            }
            _ => f.call_id.0,
        };
        tx.execute(
            "INSERT INTO core_memory.pending_chains
                 (source_bead, workspace_id, arrow, head_beads, ordinal, call_id, proposed_at)
             VALUES ($1, $2, '!contradicts', $3, $4, $5, $6)",
            &[
                &source,
                &f.workspace,
                &others,
                &numbers.take()?,
                &held_by,
                &f.at.0,
            ],
        )
        .map_err(backend)?;
        owe_check(tx, source, f.at, f.check_not_before)?;
        finished.held += 1;
    }

    // ---- verdicts ----
    // A row for every pair, a no included. A verdict whose arrow ends
    // currency and was not written says why.
    let (mut earlier, mut later) = (Vec::new(), Vec::new());
    let (mut said, mut directions) = (Vec::new(), Vec::new());
    let (mut given, mut notes): (Vec<Option<&str>>, Vec<Option<&str>>) = (Vec::new(), Vec::new());
    let mut columns = Vec::new();
    for verdict in &verdicts {
        let note = match (verdict.arrow, verdict.note) {
            (Some(arrow), None) if arrow.ends_currency() => {
                let (from, to) = match verdict.direction {
                    Direction::EarlierToLater => (verdict.earlier, verdict.later),
                    _ => (verdict.later, verdict.earlier),
                };
                fates
                    .get(&(from.0, to.0))
                    .copied()
                    // A second read that does not give the held arrow
                    // again says so itself. Anything else without a
                    // fate was not written.
                    .unwrap_or(ChainFate::NotCurrent)
                    .note()
            }
            (_, note) => note,
        };
        earlier.push(verdict.earlier.0);
        later.push(verdict.later.0);
        said.push(verdict.verdict.as_str());
        directions.push(verdict.direction.as_str());
        given.push(verdict.arrow.map(Arrow::as_str));
        notes.push(note.map(VerdictNote::as_str));
        columns.push(Json(&verdict.columns));
    }
    tx.execute(
        "INSERT INTO core_memory.verdicts (
             workspace_id, seq, earlier_bead, later_bead, verdict, direction, arrow, note,
             call_id, columns, columns_rev
         )
         SELECT $1, v.seq, v.earlier, v.later, v.verdict, v.direction, v.arrow, v.note, $2,
                v.columns, $3
           FROM UNNEST($4::int8[], $5::uuid[], $6::uuid[], $7::text[], $8::text[], $9::text[],
                       $10::text[], $11::jsonb[])
                AS v (seq, earlier, later, verdict, direction, arrow, note, columns)",
        &[
            &f.workspace,
            &f.call_id.0,
            &to_i32(core_memory_contract::COLUMNS_REV, "columns revision")?,
            &verdict_seqs,
            &earlier,
            &later,
            &said,
            &directions,
            &given,
            &notes,
            &columns,
        ],
    )
    .map_err(backend)?;
    finished.verdicts = verdicts.len() as u32;
    finished.dropped = (j.verdicts.len() - verdicts.len()) as u32;

    // ---- relationships between beads of source content ----
    for edge in &edges {
        // The same relationship between the same two beads is one edge,
        // whoever judged it again.
        finished.edges += tx
            .execute(
                "INSERT INTO core_memory.edges
                     (workspace_id, seq, edge_type, arrow, from_bead, to_bead, call_id,
                      created_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                 ON CONFLICT (arrow, from_bead, to_bead) DO NOTHING",
                &[
                    &f.workspace,
                    &numbers.take()?,
                    &edge.arrow.edge_type().as_str(),
                    &edge.arrow.as_str(),
                    &edge.from.0,
                    &edge.to.0,
                    &f.call_id.0,
                    &f.at.0,
                ],
            )
            .map_err(backend)? as u32;
    }

    // ---- groups ----
    for (existing, bead_id, members) in &groups {
        // The groups its members belong to now.
        let rows = tx
            .query(
                "SELECT g.to_bead, g.from_bead
                   FROM core_memory.edges AS g
                   JOIN core_memory.beads AS gb ON gb.bead_id = g.from_bead
                  WHERE g.arrow = 'consists' AND g.to_bead = ANY ($1)
                    AND gb.state = 'live'",
                &[members],
            )
            .map_err(backend)?;
        let member_of: BTreeMap<Uuid, Uuid> =
            rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        let joined: BTreeSet<Uuid> = member_of.values().copied().collect();
        let group = match (joined.len(), existing) {
            // Members of two groups were tied together meanwhile. Nothing
            // makes two groups one.
            (2.., _) => continue,
            (1, _) => match joined.first() {
                Some(group) => *group,
                None => continue,
            },
            // The group the judge was shown is gone: its last live member
            // was erased.
            (0, Some(_)) => continue,
            (0, None) => {
                tx.execute(
                    "INSERT INTO core_memory.beads (
                         bead_id, workspace_id, scope, kind, state, event_id, chunk_id,
                         created_by, call_id, time_at, time_basis, created_at, seq
                     ) VALUES ($1, $2, NULL, 'group', 'live', NULL, NULL, 'judge', $3, $4,
                               'captured', $4, $5)",
                    &[
                        &bead_id.0,
                        &f.workspace,
                        &f.call_id.0,
                        &f.at.0,
                        &numbers.take()?,
                    ],
                )
                .map_err(backend)?;
                bead_id.0
            }
        };
        let mut added = false;
        for member in members.iter().filter(|m| !member_of.contains_key(*m)) {
            tx.execute(
                "INSERT INTO core_memory.edges
                     (workspace_id, seq, edge_type, arrow, from_bead, to_bead, call_id,
                      created_at)
                 VALUES ($1, $2, 'contains', 'consists', $3, $4, $5, $6)",
                &[
                    &f.workspace,
                    &numbers.take()?,
                    &group,
                    member,
                    &f.call_id.0,
                    &f.at.0,
                ],
            )
            .map_err(backend)?;
            added = true;
        }
        finished.groups += u32::from(added);
    }

    // ---- name links ----
    for name in &names {
        // The same two names linked again are one link, whoever linked
        // them again.
        finished.names += tx
            .execute(
                "INSERT INTO core_memory.name_links (
                 workspace_id, seq, a_bead, a_start, a_end, b_bead, b_start, b_end, call_id,
                 linked_at
             ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (a_bead, a_start, a_end, b_bead, b_start, b_end) DO NOTHING",
                &[
                    &f.workspace,
                    &numbers.take()?,
                    &name.a_bead.0,
                    &to_i64(name.a_start, "name offset")?,
                    &to_i64(name.a_end, "name offset")?,
                    &name.b_bead.0,
                    &to_i64(name.b_start, "name offset")?,
                    &to_i64(name.b_end, "name offset")?,
                    &f.call_id.0,
                    &f.at.0,
                ],
            )
            .map_err(backend)? as u32;
    }
    // The arrows of beads that may no longer be written about.
    finished.chains_dropped += unwritten.len() as u32;
    Ok(finished)
}

/// The receipts that `condition` holds of, each with how its call ended,
/// in the order they were permitted. `o` is a receipt.
fn nominated_calls<C: GenericClient>(
    tx: &mut C,
    condition: &str,
    params: &[&(dyn ToSql + Sync)],
) -> Result<Vec<NominatedCall>, StoreError> {
    let rows = tx
        .query(
            &format!(
                "SELECT o.call_id, o.purpose, o.attempt, s.result, s.input_tokens,
                        s.output_tokens, o.reserved_tokens, o.permitted_at, s.finished_at
                   FROM core_memory.outbound_calls AS o
                   LEFT JOIN core_memory.outbound_results AS s ON s.call_id = o.call_id
                  WHERE {condition}
                  ORDER BY o.seq"
            ),
            params,
        )
        .map_err(backend)?;
    rows.iter()
        .map(|row| {
            let purpose = match row.get::<_, &str>(1) {
                "pair_read" => Purpose::PairRead,
                "second_read" => Purpose::SecondRead,
                other => return Err(corrupt(format!("a judge's call has purpose `{other}`"))),
            };
            let result = row
                .get::<_, Option<&str>>(3)
                .map(|name| {
                    CallResult::from_name(name)
                        .ok_or_else(|| corrupt(format!("unknown call result `{name}`")))
                })
                .transpose()?;
            let tokens = |column: usize, what: &str| {
                row.get::<_, Option<i64>>(column)
                    .map(|count| to_u64(count, what))
                    .transpose()
            };
            Ok(NominatedCall {
                call_id: CallId(row.get::<_, Uuid>(0)),
                purpose,
                attempt: u8::try_from(row.get::<_, i32>(2))
                    .map_err(|_| corrupt("a call has no attempt number"))?,
                result,
                input_tokens: tokens(4, "input tokens")?,
                output_tokens: tokens(5, "output tokens")?,
                reserved_tokens: to_u64(row.get(6), "reserved tokens")?,
                permitted_at: Timestamp(row.get::<_, OffsetDateTime>(7)),
                finished_at: row.get::<_, Option<OffsetDateTime>>(8).map(Timestamp),
            })
        })
        .collect()
}

/// What one call said of two beads, as an export gives verdicts.
fn verdicts_of_pair<C: GenericClient>(
    tx: &mut C,
    workspace: &str,
    pair: &[Uuid],
    call: Uuid,
) -> Result<Vec<VerdictRecord>, StoreError> {
    tx.query(
        &format!(
            "SELECT {VERDICT_COLUMNS}
               FROM core_memory.verdicts AS v
               JOIN core_memory.judge_reads AS r ON r.call_id = v.call_id
              WHERE v.earlier_bead = ANY ($1) AND v.later_bead = ANY ($1) AND v.call_id = $2
              ORDER BY v.seq"
        ),
        &[&pair, &call],
    )
    .map_err(backend)?
    .iter()
    .map(|row| verdict_record(row, workspace))
    .collect()
}

/// The call of a nomination's read whose reply was stored, and the change
/// number of that read. `call` is the ID the nomination holds.
fn stored_read<C: GenericClient>(
    tx: &mut C,
    call: Uuid,
) -> Result<Option<(Uuid, i64)>, StoreError> {
    Ok(tx
        .query_opt(
            &format!(
                "SELECT r.call_id, r.seq
                   FROM core_memory.outbound_calls AS o
                   JOIN core_memory.judge_reads AS r ON r.call_id = o.call_id
                  WHERE {}",
                read_of("$1")
            ),
            &[&call],
        )
        .map_err(backend)?
        .map(|row| (row.get(0), row.get(1))))
}

/// The arrow a read held for its check, from what it said of a pair: the
/// statement the arrow runs from, and the bead it is about. That is the
/// statement that would end the other, or the later of two at odds.
fn held_arrow(verdicts: &[VerdictRecord]) -> Option<(Uuid, Uuid)> {
    verdicts
        .iter()
        .find(|verdict| verdict.note == Some(VerdictNote::AwaitsSecondRead))
        .map(|verdict| match (verdict.arrow, verdict.direction) {
            (Some(arrow), Direction::EarlierToLater) if arrow.ends_currency() => {
                (verdict.earlier_bead.0, verdict.later_bead.0)
            }
            _ => (verdict.later_bead.0, verdict.earlier_bead.0),
        })
}

/// Whether the statement `source` waits with an arrow that is not the one
/// the read `read` held between it and `head` alone: one about another
/// bead, or one another read held. Its one check then shows more than
/// those two beads, or is another read's to ask for.
fn shares_its_check<C: GenericClient>(
    tx: &mut C,
    source: Uuid,
    head: Uuid,
    read: Uuid,
) -> Result<bool, StoreError> {
    Ok(tx
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM core_memory.pending_chains AS p
                  WHERE p.source_bead = $1
                    AND (p.head_beads <> ARRAY[$2::uuid] OR p.call_id <> $3))",
            &[&source, &head, &read],
        )
        .map_err(backend)?
        .get(0))
}

/// The first check of the statement `source` that showed `head`, among
/// those stored after change number `after`.
///
/// It is what settled an arrow a read held between the two at `after`. An
/// arrow that waits between them now, when there is such a check, was
/// held by a later read of the same two, and is that read's.
fn check_since<C: GenericClient>(
    tx: &mut C,
    workspace: &str,
    (source, head): (Uuid, Uuid),
    after: i64,
) -> Result<Option<Uuid>, StoreError> {
    Ok(tx
        .query_opt(
            "SELECT r.call_id
               FROM core_memory.judge_reads AS r
              WHERE r.new_beads @> ARRAY[$1::uuid]
                AND r.window_beads @> ARRAY[$2::uuid]
                AND r.read_no = 2 AND r.workspace_id = $3 AND r.seq > $4
              ORDER BY r.seq
              LIMIT 1",
            &[&source, &head, &workspace, &after],
        )
        .map_err(backend)?
        .map(|row| row.get(0)))
}

impl PostgresStore {
    /// Takes the work of one nomination's read, for a pair that has not
    /// been read under its request.
    pub(crate) fn write_claim_nomination(
        &mut self,
        claim: &NominationClaim<'_>,
    ) -> Result<NominationClaimed, StoreError> {
        let asked = &claim.nomination;
        let refused = |why| Ok(NominationClaimed::Refused(why));
        let mut tx = write_transaction(self.client()?)?;
        hold_schema(&mut tx)?;
        // A workspace that does not exist cannot be held.
        let known: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM core_memory.workspaces WHERE workspace_id = $1)",
                &[&asked.workspace],
            )
            .map_err(backend)?
            .get(0);
        if !known {
            return refused(NominationRefusal::UnknownWorkspace);
        }
        begin_workspace_write(&mut tx, asked.workspace, None)?;

        // The request, if its name was used before. A name is one pair,
        // for good.
        let stored = tx
            .query_opt(
                "SELECT new_bead, other_bead, call_id FROM core_memory.nominations
                  WHERE workspace_id = $1 AND request_id = $2",
                &[&asked.workspace, &asked.request],
            )
            .map_err(backend)?;
        let reserved: Option<Uuid> = match &stored {
            Some(row) => {
                let named: (Uuid, Uuid) = (row.get(0), row.get(1));
                if named != (asked.bead.0, asked.other.0) {
                    return refused(NominationRefusal::RequestReused);
                }
                Some(row.get(2))
            }
            None => None,
        };
        if let Some(call) = reserved {
            let row = tx
                .query_one(
                    "SELECT EXISTS (
                                SELECT 1 FROM core_memory.outbound_calls WHERE call_id = $1),
                            (SELECT w.leased_until >= $2 FROM core_memory.work AS w
                              WHERE w.kind = 'pair_read' AND w.item_id = $1
                                AND w.state = 'leased')",
                    &[&call, &claim.now.0],
                )
                .map_err(backend)?;
            let (sent, held): (bool, Option<bool>) = (row.get(0), row.get(1));
            match (sent, held) {
                // A worker is reading it now.
                (_, Some(true)) => return Ok(NominationClaimed::InProgress),
                // A call was permitted for it, so it is not read again,
                // whatever became of that call. Work that is still here
                // was held by a worker that never said how its call
                // ended. Its lease ran out, and the request ends with it:
                // what that worker says from now on stores nothing.
                (true, held) => {
                    if held.is_some() {
                        tx.execute(
                            "DELETE FROM core_memory.work
                              WHERE kind = 'pair_read' AND item_id = $1",
                            &[&call],
                        )
                        .map_err(backend)?;
                        tx.commit().map_err(backend)?;
                    }
                    return Ok(NominationClaimed::Read);
                }
                // Nothing was sent for it yet. It is decided afresh.
                (false, _) => {}
            }
        }

        // The two beads: live source content of this workspace. A bead of
        // another workspace is refused as one that does not exist is.
        let mut unfit = None;
        for bead in [asked.bead, asked.other] {
            let found = tx
                .query_opt(
                    "SELECT kind, state FROM core_memory.beads
                      WHERE bead_id = $1 AND workspace_id = $2",
                    &[&bead.0, &asked.workspace],
                )
                .map_err(backend)?;
            unfit = match &found {
                None => Some(NominationRefusal::UnknownBead(bead)),
                Some(row) if !matches!(row.get::<_, &str>(0), "chunk" | "tool") => {
                    Some(NominationRefusal::NotSourceContent(bead))
                }
                Some(row) if row.get::<_, &str>(1) != "live" => {
                    Some(NominationRefusal::Erased(bead))
                }
                Some(_) => None,
            };
            if unfit.is_some() {
                break;
            }
        }
        if let Some(why) = unfit {
            // A request that was written down, whose read a worker took
            // and never made, and a bead of which was erased since. It is
            // never read now, so its work ends here: no later claim would
            // take it, and an erasure removes only the work of the bead a
            // read was for.
            if let Some(call) = reserved {
                let ended = tx
                    .execute(
                        "DELETE FROM core_memory.work WHERE kind = 'pair_read' AND item_id = $1",
                        &[&call],
                    )
                    .map_err(backend)?;
                if ended > 0 {
                    tx.commit().map_err(backend)?;
                }
            }
            return refused(why);
        }
        // One judge reads in a workspace at a time.
        if judge_reading(&mut tx, asked.workspace, claim.now)? {
            return Ok(NominationClaimed::Busy);
        }
        let call: Uuid = match reserved {
            Some(call) => call,
            None => {
                let seq = begin_workspace_write(&mut tx, asked.workspace, Some(1))?
                    .ok_or_else(|| corrupt("a workspace gave no change number"))?;
                tx.query_one(
                    "INSERT INTO core_memory.nominations
                         (workspace_id, seq, request_id, new_bead, other_bead, call_id,
                          nominated_at)
                     VALUES ($1, $2, $3, $4, $5, gen_random_uuid(), $6)
                     RETURNING call_id",
                    &[
                        &asked.workspace,
                        &seq,
                        &asked.request,
                        &asked.bead.0,
                        &asked.other.0,
                        &claim.now.0,
                    ],
                )
                .map_err(backend)?
                .get(0)
            }
        };
        // Its work, held from now under this claim's lease. It is never
        // ready: no worker that drains the queue is handed it.
        tx.execute(
            "INSERT INTO core_memory.work AS w
                 (kind, item_id, event_id, workspace_id, scope, state, attempts, not_before,
                  leased_until, enqueued_at)
             SELECT 'pair_read', $1, b.event_id, b.workspace_id, b.scope, 'leased', 1, $3, $4, $3
               FROM core_memory.beads AS b WHERE b.bead_id = $2
             ON CONFLICT (kind, item_id) DO UPDATE
                SET state = 'leased', leased_until = EXCLUDED.leased_until,
                    attempts = w.attempts + 1",
            &[&call, &asked.bead.0, &claim.now.0, &claim.lease_until.0],
        )
        .map_err(backend)?;
        let id_key = workspace_key(&mut tx, asked.workspace)?;
        tx.commit().map_err(backend)?;
        Ok(NominationClaimed::Leased {
            call_id: CallId(call),
            id_key,
        })
    }

    /// Takes the check of an arrow a nomination's read held between its
    /// two beads, if it is owed and its turn has come.
    pub(crate) fn write_claim_nominated_check(
        &mut self,
        claim: &NominationClaim<'_>,
    ) -> Result<Option<JudgeBatch>, StoreError> {
        let asked = &claim.nomination;
        let mut tx = write_transaction(self.client()?)?;
        hold_schema(&mut tx)?;
        let known: bool = tx
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM core_memory.workspaces WHERE workspace_id = $1)",
                &[&asked.workspace],
            )
            .map_err(backend)?
            .get(0);
        if !known {
            return Ok(None);
        }
        begin_workspace_write(&mut tx, asked.workspace, None)?;
        // The arrow the request's own read held between the two, if it
        // waits for its check still.
        let Some(row) = tx
            .query_opt(
                "SELECT call_id FROM core_memory.nominations
                  WHERE workspace_id = $1 AND request_id = $2
                    AND new_bead = $3 AND other_bead = $4",
                &[
                    &asked.workspace,
                    &asked.request,
                    &asked.bead.0,
                    &asked.other.0,
                ],
            )
            .map_err(backend)?
        else {
            return Ok(None);
        };
        let Some((read, read_seq)) = stored_read(&mut tx, row.get(0))? else {
            return Ok(None);
        };
        let pair = [asked.bead.0, asked.other.0];
        let said = verdicts_of_pair(&mut tx, asked.workspace, &pair, read)?;
        let Some((source, head)) = held_arrow(&said) else {
            return Ok(None);
        };
        // A check made since settled it. An arrow that waits between the
        // two now was held by a later request for them, and its check is
        // that request's to ask for: this one makes no call again.
        if check_since(&mut tx, asked.workspace, (source, head), read_seq)?.is_some() {
            return Ok(None);
        }
        let waits: bool = tx
            .query_one(
                "SELECT EXISTS (
                     SELECT 1 FROM core_memory.pending_chains
                      WHERE source_bead = $1 AND $2 = ANY (head_beads))",
                &[&source, &head],
            )
            .map_err(backend)?
            .get(0);
        if !waits {
            return Ok(None);
        }
        // A statement has one check for all its arrows, and it shows the
        // beads of every one of them. Where the statement waits with an
        // arrow of another read as well, that check would show more than
        // the two beads this request named: it is the queue's to make, in
        // its turn, and this request makes no call for it.
        if shares_its_check(&mut tx, source, head, read)? {
            return Ok(None);
        }
        if judge_reading(&mut tx, asked.workspace, claim.now)? {
            return Ok(None);
        }
        // Every held arrow is owed its check.
        tx.execute(
            "INSERT INTO core_memory.work
                 (kind, item_id, event_id, workspace_id, scope, state, not_before, enqueued_at)
             SELECT 'second_read', b.bead_id, b.event_id, b.workspace_id, b.scope, 'ready',
                    $2, $2
               FROM core_memory.beads AS b WHERE b.bead_id = $1
             ON CONFLICT (kind, item_id) DO NOTHING",
            &[&source, &claim.now.0],
        )
        .map_err(backend)?;
        // One that was handed out as often as it may be is set aside, as
        // a worker draining the queue would set it aside. The workspace
        // is held, so no erasure waits for this row.
        tx.execute(
            "UPDATE core_memory.work
                SET state = 'failed', leased_until = NULL, problem = 'attempts_spent'
              WHERE kind = 'second_read' AND item_id = $1 AND attempts >= $2
                AND (state = 'ready' OR (state = 'leased' AND leased_until < $3))
                AND not_before <= $3",
            &[
                &source,
                &i32::try_from(claim.max_attempts).unwrap_or(i32::MAX),
                &claim.now.0,
            ],
        )
        .map_err(backend)?;
        let leased = lease_check(
            &mut tx,
            asked.workspace,
            Some(source),
            claim.now,
            claim.lease_until,
        )?;
        let id_key = workspace_key(&mut tx, asked.workspace)?;
        // Committed whatever was leased, so that an arrow that could no
        // longer be written stays removed.
        tx.commit().map_err(backend)?;
        Ok(leased.map(|(source, held)| JudgeBatch {
            workspace: asked.workspace.to_string(),
            id_key,
            work: JudgeWork::SecondRead { source, held },
        }))
    }

    /// Everything stored for one nomination: its calls, what they said of
    /// the pair, what that wrote, and where its check stands.
    pub(crate) fn read_nomination(
        &mut self,
        workspace: &str,
        request: &str,
        now: Timestamp,
    ) -> Result<Option<NominationRecord>, StoreError> {
        let mut tx = read_transaction(self.client()?)?;
        let Some(found) = tx
            .query_opt(
                "SELECT n.new_bead, n.other_bead, n.call_id, n.nominated_at,
                        nb.state = 'live', ob.state = 'live',
                        EXISTS (
                            SELECT 1 FROM core_memory.work AS w
                             WHERE w.kind = 'pair_read' AND w.item_id = n.call_id
                               AND w.state = 'leased' AND w.leased_until >= $3)
                   FROM core_memory.nominations AS n
                   JOIN core_memory.beads AS nb ON nb.bead_id = n.new_bead
                   JOIN core_memory.beads AS ob ON ob.bead_id = n.other_bead
                  WHERE n.workspace_id = $1 AND n.request_id = $2",
                &[&workspace, &request, &now.0],
            )
            .map_err(backend)?
        else {
            tx.commit().map_err(backend)?;
            return Ok(None);
        };
        let (bead, other, call): (Uuid, Uuid, Uuid) = (found.get(0), found.get(1), found.get(2));
        let pair = vec![bead, other];
        let (bead_live, other_live): (bool, bool) = (found.get(4), found.get(5));
        let leased: bool = found.get(6);

        // ---- the read: its call, and the repair of its reply ----
        let mut calls = nominated_calls(&mut tx, &read_of("$1"), &[&call])?;
        // The call whose reply was stored, and the number of its read.
        let stored = stored_read(&mut tx, call)?;
        let state = match calls.last() {
            None if leased => NominatedState::Reading,
            None => NominatedState::NotRead,
            Some(last) => match last.result {
                None if leased => NominatedState::Reading,
                // Permitted, and how it ended was never recorded: its
                // text may have been sent.
                None | Some(CallResult::InDoubt) => NominatedState::InDoubt,
                Some(CallResult::Accepted) if stored.is_some() => NominatedState::Judged,
                Some(CallResult::Accepted) => NominatedState::NotStored,
                // The one repair of a rejected reply is still to come.
                Some(CallResult::Rejected) if last.attempt == 1 && leased => {
                    NominatedState::Reading
                }
                Some(_) => NominatedState::Failed,
            },
        };
        let mut verdicts = match stored {
            Some((read, _)) => verdicts_of_pair(&mut tx, workspace, &pair, read)?,
            None => Vec::new(),
        };

        // ---- the check of what it held ----
        let held = held_arrow(&verdicts);
        let mut settled_by: Option<Uuid> = None;
        let check = match (stored, held) {
            (Some((read, read_seq)), Some((source, head))) => {
                // The check that settled it is looked for first. The pair
                // may have been named again since, and an arrow that
                // waits now is then the later request's, not this one's.
                settled_by = check_since(&mut tx, workspace, (source, head), read_seq)?;
                let waits = match settled_by {
                    Some(_) => None,
                    None => tx
                        .query_opt(
                            "SELECT w.state, w.problem
                               FROM core_memory.pending_chains AS p
                               LEFT JOIN core_memory.work AS w
                                 ON w.kind = 'second_read' AND w.item_id = p.source_bead
                              WHERE p.source_bead = $1 AND $2 = ANY (p.head_beads)
                              LIMIT 1",
                            &[&source, &head],
                        )
                        .map_err(backend)?,
                };
                match (settled_by, waits) {
                    (Some(check), _) => NominatedCheck::Made {
                        call_id: CallId(check),
                    },
                    (None, Some(row)) => NominatedCheck::Pending {
                        source: BeadId(source),
                        set_aside: row.get::<_, Option<&str>>(0) == Some("failed"),
                        problem: row.get(1),
                        shared: shares_its_check(&mut tx, source, head, read)?,
                    },
                    (None, None) => NominatedCheck::Dropped,
                }
            }
            // What the read said went with an erased bead, and with it
            // whether an arrow waited.
            (Some(_), None) if !(bead_live && other_live) => NominatedCheck::Erased,
            _ => NominatedCheck::NotNeeded,
        };
        if let Some(check) = settled_by {
            // The call that settled it, and the one whose reply it
            // repaired.
            calls.extend(nominated_calls(
                &mut tx,
                "o.call_id = $1 OR o.call_id = (
                     SELECT c.repairs FROM core_memory.outbound_calls AS c
                      WHERE c.call_id = $1)",
                &[&check],
            )?);
            verdicts.extend(verdicts_of_pair(&mut tx, workspace, &pair, check)?);
        }

        // ---- what those calls wrote ----
        // Everything the read wrote, and what the check wrote between
        // the two.
        let (mut edges, mut name_links) = (Vec::new(), 0u32);
        if let Some((read, _)) = stored {
            edges = tx
                .query(
                    &format!(
                        "SELECT {EDGE_COLUMNS}
                           FROM core_memory.edges AS x
                          WHERE (x.from_bead = ANY ($1) OR x.to_bead = ANY ($1))
                            AND (x.call_id = $2
                                 OR (x.call_id = $3 AND x.from_bead = ANY ($1)
                                     AND x.to_bead = ANY ($1)))
                          ORDER BY x.seq"
                    ),
                    &[&pair, &read, &settled_by],
                )
                .map_err(backend)?
                .iter()
                .map(|row| edge_record(row, workspace))
                .collect::<Result<_, _>>()?;
            name_links = to_u32(
                tx.query_one(
                    "SELECT count(*)::integer FROM core_memory.name_links
                      WHERE b_bead = ANY ($1) AND call_id = $2",
                    &[&pair, &read],
                )
                .map_err(backend)?
                .get(0),
                "name links",
            )?;
        }
        tx.commit().map_err(backend)?;
        Ok(Some(NominationRecord {
            bead: BeadId(bead),
            other: BeadId(other),
            bead_live,
            other_live,
            nominated_at: Timestamp(found.get::<_, OffsetDateTime>(3)),
            state,
            calls,
            verdicts,
            edges,
            name_links,
            check,
        }))
    }
}
