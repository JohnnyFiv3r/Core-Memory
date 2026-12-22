//! Matching: a caller's question of stored statements, and what a model
//! answered.
//!
//! Three steps, each a transaction of its own, with nothing held while a
//! model answers. A read says what is known and what there is to ask. The
//! permit decides again, under the workspace's lock, which statements may be
//! shown, and commits the call's receipt before any text leaves it. The
//! last step records how the call ended and stores the answers.
//!
//! The question is never stored. A row has a hash of it, made with the
//! workspace's secret key, so that the same question is found again and
//! nobody who reads the table can try a guess against it. Nor are words that
//! answer one: the row has where in the statement they stand.

use std::collections::{BTreeMap, BTreeSet};

use core_memory_contract::{BeadId, CallId, IdKey, MatchReply};
use core_memory_core::StoreError;
use core_memory_core::store::{
    Answered, Asks, MatchAsked, MatchFinish, MatchPermit, MatchPermitRequest, MatchPlan, MatchWork,
    Purpose, ScopeState, Sending, ShownContent, Withheld,
};
use postgres::Row;
use uuid::Uuid;

use crate::embed::named;
use crate::error::{backend, corrupt};
use crate::judge::{Loaded, begin_workspace_write, load_beads, workspace_key};
use crate::store::{
    PostgresStore, over_budget, read_transaction, to_i64, to_u64, write_transaction,
};

/// The kinds of statement that have something to show to one who asks so. A
/// tool call is shown as what a model wrote about it, which has no words of
/// a source's to give.
fn kinds(asks: Asks) -> &'static [&'static str] {
    match asks {
        Asks::YesOrNo => &["chunk", "tool"],
        Asks::Words => &["chunk"],
    }
}

impl PostgresStore {
    pub(crate) fn read_match_plan(
        &mut self,
        asked: &MatchAsked<'_>,
        statements: &[BeadId],
    ) -> Result<MatchPlan, StoreError> {
        let mut plan = MatchPlan::default();
        if statements.is_empty() {
            return Ok(plan);
        }
        let ids: Vec<Uuid> = statements.iter().map(|s| s.0).collect();
        let scopes = named(asked.scopes);
        let mut tx = read_transaction(self.client()?)?;
        // The lengths are of what a model is shown: a chunk's text, or what
        // a model wrote about a tool call.
        let rows = tx
            .query(
                "SELECT b.bead_id, b.workspace_id, s.state,
                        EXISTS (SELECT 1 FROM core_memory.scope_destinations AS d
                                 WHERE d.scope = b.scope AND d.destination = $3
                                   AND d.state = 'granted'),
                        CASE WHEN b.kind = 'chunk' THEN pg_catalog.octet_length(t.text)
                             ELSE pg_catalog.octet_length(o.action)
                                + pg_catalog.octet_length(o.outcome) END::int8
                   FROM core_memory.beads AS b
                   JOIN core_memory.scopes AS s ON s.scope = b.scope
                   LEFT JOIN core_memory.chunk_text AS t ON t.chunk_id = b.chunk_id
                   LEFT JOIN LATERAL (
                       SELECT x.action, x.outcome
                         FROM core_memory.tool_outcomes AS x
                        WHERE x.event_id = b.event_id
                        ORDER BY x.seq DESC LIMIT 1) AS o ON b.kind = 'tool'
                  WHERE b.bead_id = ANY ($1) AND b.state = 'live' AND b.kind = ANY ($4)
                    AND ($2::text[] IS NULL OR b.scope = ANY ($2))
                  ORDER BY b.bead_id",
                &[&ids, &scopes, &asked.destination, &kinds(asked.asks)],
            )
            .map_err(backend)?;

        // The question's hash is made with the key of each workspace, so
        // what one workspace was asked says nothing in another.
        let workspaces: BTreeSet<&str> = rows.iter().map(|row| row.get(1)).collect();
        let mut keys: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        for workspace in workspaces {
            let key = workspace_key(&mut tx, workspace)?;
            keys.insert(workspace, question_key(&key, asked.question));
        }
        let hashes: Vec<&[u8]> = rows
            .iter()
            .map(|row| {
                keys.get(row.get::<_, &str>(1))
                    .map(Vec::as_slice)
                    .unwrap_or_default()
            })
            .collect();
        let stored: Vec<Uuid> = rows.iter().map(|row| row.get(0)).collect();
        let answered = tx
            .query(
                "SELECT m.bead_id, m.answer, m.byte_start, m.byte_end
                   FROM ROWS FROM (pg_catalog.unnest($1::uuid[]), pg_catalog.unnest($2::bytea[]))
                        AS q (bead_id, question_key)
                   JOIN core_memory.match_reads AS m
                     ON m.bead_id = q.bead_id AND m.question_key = q.question_key
                    AND m.binding_rev = $3",
                &[
                    &stored,
                    &hashes,
                    &asked.reader.binding_rev.as_bytes().as_slice(),
                ],
            )
            .map_err(backend)?;
        tx.commit().map_err(backend)?;

        let mut known: BTreeMap<Uuid, Answered> = BTreeMap::new();
        for row in &answered {
            known.insert(row.get(0), stored_answer(row, asked.asks)?);
        }
        let mut seen: BTreeSet<Uuid> = BTreeSet::new();
        let mut ask: BTreeMap<&str, Vec<(BeadId, u64)>> = BTreeMap::new();
        for row in &rows {
            let id: Uuid = row.get(0);
            let statement = BeadId(id);
            seen.insert(id);
            // What was answered stays an answer, as a type or a verdict
            // does, whatever became of the consent since: nothing is sent.
            if let Some(answer) = known.get(&id) {
                plan.known.push((statement, *answer));
                continue;
            }
            let withheld = match row.get::<_, Option<i64>>(4) {
                None => Some(Withheld::NothingToShow),
                Some(_) if row.get::<_, &str>(2) != ScopeState::Active.as_str() => {
                    Some(Withheld::ScopeNotActive)
                }
                Some(_) if !row.get::<_, bool>(3) => Some(Withheld::NoConsent),
                Some(bytes) => {
                    let bytes = to_u64(bytes, "bytes of a statement")?;
                    ask.entry(row.get(1)).or_default().push((statement, bytes));
                    None
                }
            };
            plan.withheld.extend(withheld.map(|why| (statement, why)));
        }
        plan.withheld.extend(
            statements
                .iter()
                .filter(|s| !seen.contains(&s.0))
                .map(|s| (*s, Withheld::NothingToShow)),
        );
        plan.ask = ask
            .into_iter()
            .map(|(workspace, statements)| MatchWork {
                workspace: workspace.to_string(),
                statements,
            })
            .collect();
        Ok(plan)
    }

    pub(crate) fn write_permit_match(
        &mut self,
        request: &MatchPermitRequest<'_>,
    ) -> Result<MatchPermit, StoreError> {
        let MatchAsked {
            asks,
            question: _,
            scopes,
            destination,
            reader,
        } = request.asked;
        let mut tx = write_transaction(self.client()?)?;
        // One number, for the receipt. From here to the commit nothing in
        // the workspace changes: no scope's state, no consent, no text.
        let receipt_seq = begin_workspace_write(&mut tx, request.workspace, Some(1))?
            .ok_or_else(|| corrupt("a workspace gave no change number"))?;
        let ids: Vec<Uuid> = request.statements.iter().map(|s| s.0).collect();
        let mut loaded = load_beads(&mut tx, request.workspace, destination, &ids)?;
        let (mut shown, mut withheld) = (Vec::new(), Vec::new());
        for statement in request.statements {
            match loaded.remove(&statement.0) {
                Some(Loaded {
                    withheld: None,
                    shown: Some(bead),
                    ..
                }) if scopes.allows(&bead.scope)
                    && (asks == Asks::YesOrNo || matches!(bead.content, ShownContent::Text(_))) =>
                {
                    shown.push(bead)
                }
                // One of a scope the caller may not recall from is as one
                // that is not stored.
                Some(Loaded {
                    withheld: Some(why),
                    shown: Some(bead),
                    ..
                }) if scopes.allows(&bead.scope) => withheld.push((*statement, why)),
                _ => withheld.push((*statement, Withheld::NothingToShow)),
            }
        }
        if shown.is_empty() {
            return Ok(MatchPermit::NothingToAsk(withheld));
        }
        let Sending {
            bytes,
            reserved_tokens: reserved,
        } = (request.sending)(&shown);
        let (workspace, spender) = (request.workspace, &reader.binding_id);
        if over_budget(
            &mut tx,
            workspace,
            spender,
            request.budget,
            request.at,
            reserved,
        )? {
            return Ok(MatchPermit::OverBudget);
        }
        // The receipt names every statement shown, and the chunks whose
        // text is sent. A tool call is shown as what a model wrote about
        // it, so none of its chunks is.
        let beads: Vec<Uuid> = shown.iter().map(|bead| bead.bead_id.0).collect();
        let chunks: Vec<Uuid> = shown
            .iter()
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
                     gen_random_uuid(), $1, $2, $3, NULL, $4, $5, $6, $7, 1, NULL,
                     $8, $9, $10, $11, $12, $13, $14
                 ) RETURNING call_id",
                &[
                    &request.workspace,
                    &receipt_seq,
                    &Purpose::Match.as_str(),
                    &destination,
                    &reader.binding_id,
                    &reader.binding_rev.as_bytes().as_slice(),
                    &reader.model,
                    &chunks,
                    &beads,
                    &to_i64(bytes, "bytes sent")?,
                    &to_i64(reserved, "reserved tokens")?,
                    &request.at.0,
                    &request.until.0,
                    &request.request_id_header,
                ],
            )
            .map_err(backend)?;
        let call_id = CallId(receipt.get::<_, Uuid>(0));
        // The receipt is durable before any text leaves this function.
        tx.commit().map_err(backend)?;
        Ok(MatchPermit::Granted {
            call_id,
            shown,
            withheld,
        })
    }

    pub(crate) fn write_finish_match(
        &mut self,
        f: &MatchFinish<'_>,
    ) -> Result<Vec<(BeadId, Answered)>, StoreError> {
        let take = match i32::try_from(f.answers.len()) {
            Ok(0) => None,
            Ok(n) => Some(n),
            Err(_) => return Err(corrupt("a call answered for too many statements")),
        };
        let mut tx = write_transaction(self.client()?)?;
        let first = begin_workspace_write(&mut tx, f.workspace, take)?;
        // A provider's own count of tokens is a number from outside.
        let tokens = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
        let recorded = tx
            .execute(
                "INSERT INTO core_memory.outbound_results
                     (call_id, result, input_tokens, output_tokens, finished_at)
                 VALUES ($1, $2, $3, $4, $5)
                 ON CONFLICT (call_id) DO NOTHING",
                &[
                    &f.call_id.0,
                    &f.result.as_str(),
                    &f.usage.map(|u| tokens(u.input_tokens)),
                    &f.usage.map(|u| tokens(u.output_tokens)),
                    &f.at.0,
                ],
            )
            .map_err(backend)?;
        let mut stored = Vec::new();
        if let Some(first) = first {
            let key = workspace_key(&mut tx, f.workspace)?;
            let key = question_key(&key, f.asked.question);
            let beads: Vec<Uuid> = f.answers.iter().map(|(bead, _)| bead.0).collect();
            let (mut said, mut starts, mut ends) = (Vec::new(), Vec::new(), Vec::new());
            for (_, answer) in f.answers {
                let (word, start, end) = match *answer {
                    Answered::Said(reply) => (reply.as_str(), None, None),
                    Answered::Words { start, end } => (
                        WORDS,
                        Some(to_i64(start, "where words start")?),
                        Some(to_i64(end, "where words end")?),
                    ),
                    Answered::NoWords => (NO_WORDS, None, None),
                };
                said.push(word);
                starts.push(start);
                ends.push(end);
            }
            // With no row recorded, the end of this call was before: an
            // earlier try committed, and its answer was lost on the way
            // back.
            if recorded > 0 {
                // Only of statements the call's receipt names, while they
                // are live and their scope is active: erasing one while the
                // model read it leaves nothing behind. One that another
                // caller's call answered meanwhile keeps that answer.
                tx.execute(
                    "INSERT INTO core_memory.match_reads (
                         workspace_id, seq, bead_id, scope, call_id, question_key,
                         binding_id, binding_rev, answer, byte_start, byte_end, read_at
                     )
                     SELECT b.workspace_id, $2 + a.n - 1, b.bead_id, b.scope, o.call_id, $4,
                            o.binding_id, o.binding_rev, a.said, a.byte_start, a.byte_end, $5
                       FROM ROWS FROM (pg_catalog.unnest($6::uuid[]), pg_catalog.unnest($7::text[]),
                                       pg_catalog.unnest($8::int8[]), pg_catalog.unnest($9::int8[]))
                            WITH ORDINALITY AS a (bead_id, said, byte_start, byte_end, n)
                       JOIN core_memory.outbound_calls AS o
                         ON o.call_id = $3 AND o.purpose = 'match' AND a.bead_id = ANY (o.bead_ids)
                       JOIN core_memory.beads AS b
                         ON b.bead_id = a.bead_id AND b.workspace_id = $1 AND b.state = 'live'
                       JOIN core_memory.scopes AS s ON s.scope = b.scope AND s.state = 'active'
                     ON CONFLICT (bead_id, question_key, binding_rev) DO NOTHING",
                    &[
                        &f.workspace,
                        &first,
                        &f.call_id.0,
                        &key,
                        &f.at.0,
                        &beads,
                        &said,
                        &starts,
                        &ends,
                    ],
                )
                .map_err(backend)?;
            }
            let rows = tx
                .query(
                    "SELECT m.bead_id, m.answer, m.byte_start, m.byte_end
                       FROM core_memory.match_reads AS m
                      WHERE m.bead_id = ANY ($1) AND m.question_key = $2 AND m.binding_rev = $3",
                    &[
                        &beads,
                        &key,
                        &f.asked.reader.binding_rev.as_bytes().as_slice(),
                    ],
                )
                .map_err(backend)?;
            for row in &rows {
                stored.push((BeadId(row.get(0)), stored_answer(row, f.asked.asks)?));
            }
        }
        tx.commit().map_err(backend)?;
        Ok(stored)
    }
}

/// What a workspace keeps of a question.
fn question_key(key: &IdKey, question: &str) -> Vec<u8> {
    key.question_key(question).as_bytes().to_vec()
}

/// What a row says where the statement gives an answer, and where it does
/// not.
const WORDS: &str = "words";
const NO_WORDS: &str = "none";

/// The answer a row holds, of a question that asks for this: the statement,
/// the word, and where the words start and end.
fn stored_answer(row: &Row, asks: Asks) -> Result<Answered, StoreError> {
    let word: &str = row.get(1);
    let at = |column: usize, what: &str| match row.get::<_, Option<i64>>(column) {
        Some(at) => to_u64(at, what),
        None => Err(corrupt(format!("no {what}"))),
    };
    match (asks, word) {
        (Asks::Words, NO_WORDS) => Ok(Answered::NoWords),
        (Asks::Words, WORDS) => Ok(Answered::Words {
            start: at(2, "place where words start")?,
            end: at(3, "place where words end")?,
        }),
        (Asks::YesOrNo, word) => MatchReply::from_name(word)
            .map(Answered::Said)
            .ok_or_else(|| corrupt(format!("unknown answer `{word}`"))),
        (Asks::Words, word) => Err(corrupt(format!("unknown answer `{word}`"))),
    }
}
