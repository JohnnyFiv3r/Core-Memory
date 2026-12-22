//! Select: running a caller's query over the stored statements.
//!
//! What runs is the query `core_memory_core::admit` wrote for the one a
//! caller sent. It holds no name of a table of the store: this module
//! defines the relations it reads, over the scopes the caller may recall
//! from, and nothing else can be reached from it. It runs in the
//! transaction every read has, which can write nothing, under the time one
//! search may take.
//!
//! The engine's own login runs it, so an install needs no second one. What
//! holds a caller to its scopes is what is written here and in `admit`,
//! and not a grant.

use std::error::Error;

use core_memory_contract::{
    BeadId, MatchReply, MatchedBy, SELECT_MAX_ROWS, SearchAnswer, SelectAnswer, SelectLeftOut,
};
use core_memory_core::admit::{
    ANSWER, ANSWER_ID, AdmittedSelect, LINKS_RELATION, STATEMENTS_RELATION, Written,
    answer_relation, search_relation, unmarked,
};
use core_memory_core::store::{Answered, AnsweredStatement, Asks, MatchCandidates};
use core_memory_core::{SelectError, SelectQuery, SelectRefusal, StoreError};
use postgres::Transaction;
use postgres::error::{DbError, SqlState};
use postgres::types::{Format, IsNull, ToSql, Type, private::BytesMut, to_sql_checked};
use uuid::Uuid;

use crate::embed::named;
use crate::error::backend;
use crate::recall::{DISPUTING, ender_of, limit_statements};
use crate::store::{PostgresStore, read_transaction, to_i64};

/// A value a caller quoted, sent as the text it wrote and read by the
/// database as whatever stands beside it, as a quoted value is.
#[derive(Debug)]
struct Quoted<'a>(&'a str);

impl ToSql for Quoted<'_> {
    fn to_sql(&self, _: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        out.extend_from_slice(self.0.as_bytes());
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

/// `statements`: every live message, or part of one, and every live tool
/// call of the scopes in parameter `scopes`.
///
/// What ended a statement is worked out as a recall works it out: a judge's
/// arrow, which names the very statement, before a later version its source
/// sent. A judge reads across the scopes of a workspace, so what it ended a
/// statement with may be in a scope the caller may not read. Then the
/// statement is `ended`, and nothing more is said of it. A source's own
/// revision is always of one scope.
fn statements(scopes: usize) -> String {
    format!(
        "SELECT b.bead_id AS statement_id,
                b.time_at AS said_at,
                b.time_basis,
                ev.info #>> '{{actor,id}}' AS said_by,
                coalesce(ev.info #>> '{{actor,role}}', ev.info #>> '{{actor,kind}}') AS role,
                ev.source_ns AS source,
                b.scope,
                ev.info #>> '{{structure,session}}' AS session,
                ev.info #>> '{{structure,thread}}' AS thread,
                b.kind,
                (SELECT r.type_key FROM core_memory.chunk_reads AS r
                  WHERE r.chunk_id = b.chunk_id ORDER BY r.seq DESC LIMIT 1) AS type,
                CASE WHEN judged.arrow IS NOT NULL AND by.bead_id IS NULL THEN 'ended'
                     WHEN judged.arrow = 'repl' THEN 'superseded'
                     WHEN judged.arrow = 'withdraws' THEN 'withdrawn'
                     WHEN revised.revises IS NOT NULL THEN 'revised'
                     ELSE 'current' END AS status,
                CASE WHEN judged.arrow IS NULL THEN {ender}
                     ELSE by.bead_id END AS ended_by,
                CASE WHEN by.bead_id IS NOT NULL THEN judged.arrow END AS ended_with,
                judged.arrow IS NULL AND revised.revises IS NULL AND EXISTS (
                    SELECT 1 FROM core_memory.edges AS d
                      JOIN core_memory.beads AS o
                        ON o.bead_id = CASE WHEN d.from_bead = b.bead_id
                                            THEN d.to_bead ELSE d.from_bead END
                     WHERE (d.from_bead = b.bead_id OR d.to_bead = b.bead_id)
                       AND d.arrow IN {DISPUTING} AND o.state = 'live'
                       AND {other_ender} IS NULL) AS disputed,
                CASE WHEN b.kind = 'tool'
                     THEN (SELECT pg_catalog.string_agg(p.text, '' ORDER BY c.ordinal)
                             FROM core_memory.chunks AS c
                             JOIN core_memory.chunk_text AS p ON p.chunk_id = c.chunk_id
                            WHERE c.event_id = b.event_id)
                     ELSE t.text END AS text,
                b.created_at AS known_at,
                CASE WHEN judged.arrow IS NULL THEN revised.created_at
                     WHEN by.bead_id IS NOT NULL THEN judged.created_at END AS ended_known_at
           FROM core_memory.beads AS b
           JOIN core_memory.events AS ev ON ev.event_id = b.event_id
           LEFT JOIN core_memory.chunk_text AS t ON t.chunk_id = b.chunk_id
           LEFT JOIN core_memory.edges AS judged
             ON judged.to_bead = b.bead_id AND judged.arrow IN ('repl', 'withdraws')
           LEFT JOIN core_memory.beads AS by
             ON by.bead_id = judged.from_bead
            AND (${scopes}::text[] IS NULL OR by.scope = ANY (${scopes}))
           LEFT JOIN core_memory.revisions AS revised ON revised.revises = b.event_id
          WHERE b.state = 'live' AND b.kind IN ('chunk', 'tool')
            AND (${scopes}::text[] IS NULL OR b.scope = ANY (${scopes}))",
        ender = ender_of("b"),
        other_ender = ender_of("o"),
    )
}

/// `links`: what a judge said of two statements of those scopes, from each
/// end, as the view `core_memory.links` has it. That view is granted to
/// readers and not to the engine's login, and gives the group beads too.
/// Statements a judge joined into one memory have no arrow between them but
/// a group that holds no text, so here each is linked to each of the others.
fn links(scopes: usize) -> String {
    format!(
        "SELECT l.statement_id, l.says, l.other_id, l.kind, l.outward
           FROM (SELECT e.from_bead AS statement_id, a.forward AS says, e.to_bead AS other_id,
                        e.edge_type AS kind, true AS outward
                   FROM core_memory.edges AS e
                   JOIN core_memory.arrows AS a ON a.arrow = e.arrow
                 UNION ALL
                 SELECT e.to_bead, coalesce(a.inverse_name, a.forward), e.from_bead,
                        e.edge_type, false
                   FROM core_memory.edges AS e
                   JOIN core_memory.arrows AS a ON a.arrow = e.arrow
                 UNION ALL
                 SELECT m.to_bead, a.forward, n.to_bead, a.edge_type, m.to_bead < n.to_bead
                   FROM core_memory.edges AS m
                   JOIN core_memory.edges AS n
                     ON n.from_bead = m.from_bead AND n.arrow = 'consists'
                    AND n.to_bead <> m.to_bead
                   JOIN core_memory.arrows AS a ON a.arrow = 'same-memory'
                  WHERE m.arrow = 'consists') AS l
           JOIN core_memory.beads AS f
             ON f.bead_id = l.statement_id AND f.state = 'live' AND f.kind IN ('chunk', 'tool')
            AND (${scopes}::text[] IS NULL OR f.scope = ANY (${scopes}))
           JOIN core_memory.beads AS o
             ON o.bead_id = l.other_id AND o.state = 'live' AND o.kind IN ('chunk', 'tool')
            AND (${scopes}::text[] IS NULL OR o.scope = ANY (${scopes}))"
    )
}

/// The rows of a search, from four parameters of one length, the first of
/// them numbered `first`. The search was made before this read, so a match
/// that was erased meanwhile is left out here, as it is of `statements`.
fn search_rows(first: usize) -> String {
    format!(
        "SELECT f.pos::int4 AS pos, f.statement_id, f.rank, f.by, f.distance
           FROM ROWS FROM (pg_catalog.unnest(${}::uuid[]), pg_catalog.unnest(${}::float4[]),
                           pg_catalog.unnest(${}::text[]), pg_catalog.unnest(${}::float4[]))
                WITH ORDINALITY AS f (statement_id, rank, by, distance, pos)
           JOIN core_memory.beads AS b ON b.bead_id = f.statement_id AND b.state = 'live'",
        first,
        first + 1,
        first + 2,
        first + 3
    )
}

/// One search's matches, column by column.
struct Columns {
    beads: Vec<Uuid>,
    ranks: Vec<f32>,
    by: Vec<&'static str>,
    distances: Vec<Option<f32>>,
}

/// The word an answer has for the search that found a match.
fn by_name(by: MatchedBy) -> &'static str {
    match by {
        MatchedBy::Words => "words",
        MatchedBy::Meaning => "meaning",
        MatchedBy::Both => "both",
    }
}

/// What a model answered to one question, for the statements it is about.
enum Answers {
    YesOrNo {
        statements: Vec<Uuid>,
        said: Vec<Option<bool>>,
    },
    /// Those that give one, with where the words stand.
    Words {
        statements: Vec<Uuid>,
        starts: Vec<i64>,
        ends: Vec<i64>,
    },
}

impl Answers {
    fn of(asks: Asks, answers: &[AnsweredStatement]) -> Result<Self, StoreError> {
        let Asks::Words = asks else {
            return Ok(Self::YesOrNo {
                statements: answers.iter().map(|a| a.statement_id.0).collect(),
                said: answers
                    .iter()
                    .map(|a| match a.answer {
                        Ok(Answered::Said(MatchReply::Yes)) => Some(true),
                        Ok(Answered::Said(MatchReply::No)) => Some(false),
                        _ => None,
                    })
                    .collect(),
            });
        };
        let (mut statements, mut starts, mut ends) = (Vec::new(), Vec::new(), Vec::new());
        for answer in answers {
            if let Ok(Answered::Words { start, end }) = answer.answer {
                statements.push(answer.statement_id.0);
                starts.push(to_i64(start, "where words start")?);
                ends.push(to_i64(end, "where words end")?);
            }
        }
        Ok(Self::Words {
            statements,
            starts,
            ends,
        })
    }

    /// The rows of [`answer_relation`], from parameters of one length, the
    /// first of them numbered `first`, and those parameters.
    fn rows(&self, first: usize) -> (String, Vec<&(dyn ToSql + Sync)>) {
        match self {
            // A statement a model could not say of, or did not read, has
            // neither true nor false.
            Self::YesOrNo { statements, said } => (
                format!(
                    "SELECT m.id AS {ANSWER_ID}, m.said AS {ANSWER}
                       FROM ROWS FROM (pg_catalog.unnest(${}::uuid[]), pg_catalog.unnest(${}::bool[]))
                            AS m (id, said)",
                    first,
                    first + 1
                ),
                vec![statements, said],
            ),
            // The words are read from the statement here, in the snapshot
            // the query runs on: one that was erased since has none.
            Self::Words {
                statements,
                starts,
                ends,
            } => (
                format!(
                    "SELECT m.id AS {ANSWER_ID},
                            pg_catalog.convert_from(
                                pg_catalog.substr(pg_catalog.convert_to(t.text, 'UTF8'),
                                                  m.start_at::int4 + 1,
                                                  (m.end_at - m.start_at)::int4),
                                'UTF8') AS {ANSWER}
                       FROM ROWS FROM (pg_catalog.unnest(${}::uuid[]), pg_catalog.unnest(${}::int8[]),
                                       pg_catalog.unnest(${}::int8[]))
                            AS m (id, start_at, end_at)
                       JOIN core_memory.beads AS b ON b.bead_id = m.id AND b.state = 'live'
                       JOIN core_memory.chunk_text AS t ON t.chunk_id = b.chunk_id",
                    first,
                    first + 1,
                    first + 2
                ),
                vec![statements, starts, ends],
            ),
        }
    }
}

/// What a query reads, as the values that are sent with it.
struct Reads {
    scopes: Option<Vec<String>>,
    searched: Vec<Columns>,
    answered: Vec<Answers>,
}

impl Reads {
    fn of(
        query: &SelectQuery,
        found: &[SearchAnswer],
        answered: &[Vec<AnsweredStatement>],
    ) -> Result<Self, StoreError> {
        Ok(Self {
            scopes: named(&query.scopes),
            searched: found
                .iter()
                .map(|answer| Columns {
                    beads: answer.hits.iter().map(|hit| hit.bead_id.0).collect(),
                    ranks: answer.hits.iter().map(|hit| hit.rank).collect(),
                    by: answer.hits.iter().map(|hit| by_name(hit.by)).collect(),
                    distances: answer.hits.iter().map(|hit| hit.distance).collect(),
                })
                .collect(),
            answered: query
                .admitted
                .questions
                .iter()
                .zip(answered)
                .map(|(question, answers)| Answers::of(question.asks, answers))
                .collect::<Result<_, _>>()?,
        })
    }

    /// The `WITH` that defines every relation a query may name, with a
    /// space after it. `params` holds the query's own values, which come
    /// first as it numbers them, and is given those the relations read.
    fn relations<'p>(
        &'p self,
        admitted: &AdmittedSelect,
        params: &mut Vec<&'p (dyn ToSql + Sync)>,
    ) -> String {
        let mut relations: Vec<String> = Vec::new();
        let mut define = |name: &str, rows: String| {
            relations.push(format!("{name} AS NOT MATERIALIZED ({rows})"));
        };
        if admitted.statements || admitted.links {
            params.push(&self.scopes);
            let at = params.len();
            if admitted.statements {
                define(STATEMENTS_RELATION, statements(at));
            }
            if admitted.links {
                define(LINKS_RELATION, links(at));
            }
        }
        for (n, columns) in self.searched.iter().enumerate() {
            define(&search_relation(n), search_rows(params.len() + 1));
            params.extend([
                &columns.beads as &(dyn ToSql + Sync),
                &columns.ranks,
                &columns.by,
                &columns.distances,
            ]);
        }
        for (n, answers) in self.answered.iter().enumerate() {
            let (rows, given) = answers.rows(params.len() + 1);
            define(&answer_relation(n), rows);
            params.extend(given);
        }
        if relations.is_empty() {
            String::new()
        } else {
            format!("WITH {} ", relations.join(", "))
        }
    }
}

/// The values a caller quoted in a query, as they are sent with it.
fn quoted(written: &Written) -> Vec<Quoted<'_>> {
    written.literals.iter().map(|v| Quoted(v)).collect()
}

/// Sets what a caller's query runs under, and the time it may take.
fn under_limits(tx: &mut Transaction<'_>, search_ms: u128) -> Result<(), StoreError> {
    tx.batch_execute(
        // Times are given in UTC, and a day is a day of UTC. Rows are read
        // in the order the query gives them, which a plan split between
        // processes would not keep through what is put around it.
        "SELECT pg_catalog.set_config('TimeZone', 'UTC', true),
                pg_catalog.set_config('IntervalStyle', 'postgres', true),
                pg_catalog.set_config('max_parallel_workers_per_gather', '0', true)",
    )
    .map_err(backend)?;
    limit_statements(tx, search_ms)
}

impl PostgresStore {
    /// The statements a query's next question is for: the first `most` of
    /// them by ID, and how many there are.
    pub(crate) fn read_candidates(
        &mut self,
        query: &SelectQuery,
        found: &[SearchAnswer],
        answered: &[Vec<AnsweredStatement>],
        most: u32,
    ) -> Result<MatchCandidates, SelectError> {
        let limits = self.search_limits();
        let admitted = &query.admitted;
        let Some(asked) = admitted.questions.get(answered.len()) else {
            return Err(another_querys("answers"));
        };
        if found.len() != admitted.searches.len() {
            return Err(another_querys("searches"));
        }
        let Written { sql, literals } = &asked.of;
        let values = quoted(&asked.of);
        let reads = Reads::of(query, found, answered)?;
        let mut params: Vec<&(dyn ToSql + Sync)> =
            values.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
        let with = reads.relations(admitted, &mut params);

        let mut tx = read_transaction(self.client()?)?;
        under_limits(&mut tx, limits.search_ms)?;
        if answered.is_empty() {
            // The whole of the query is read before its first question is
            // asked, as if nothing had been answered: one that names no
            // such column, or that forgets a GROUP BY, sends no text.
            let none = vec![Vec::new(); admitted.questions.len()];
            let unanswered = Reads::of(query, found, &none)?;
            let whole = quoted(&admitted.query);
            let mut params = whole.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
            let with = unanswered.relations(admitted, &mut params);
            columns_of(&mut tx, &with, &admitted.query)?;
        }
        let given = tx
            .prepare(&format!("{with}SELECT * FROM ({sql}) AS q"))
            .map_err(|e| refused(e, literals))?;
        if given
            .columns()
            .iter()
            .any(|column| *column.type_() != Type::UUID)
        {
            let (code, called) = match asked.asks {
                Asks::YesOrNo => ("bad_match", "sem_match"),
                Asks::Words => ("bad_extract", "sem_extract"),
            };
            return Err(SelectRefusal::new(
                code,
                format!(
                    "the first value of {called} is a statement's ID, as in \
                     {called}(s.statement_id, 'question'): the model is shown the statement as \
                     it is stored"
                ),
            )
            .into());
        }
        let most = i64::from(most);
        params.push(&most);
        let rows = tx
            .query(
                &format!(
                    "{with}SELECT q.{ANSWER_ID}, pg_catalog.count(*) OVER ()
                       FROM ({sql}) AS q
                      WHERE q.{ANSWER_ID} IS NOT NULL
                      ORDER BY 1 LIMIT ${}::int8",
                    params.len()
                ),
                &params,
            )
            .map_err(|e| refused(e, literals))?;
        tx.commit().map_err(backend)?;
        Ok(MatchCandidates {
            statements: rows.iter().map(|row| BeadId(row.get(0))).collect(),
            total: rows
                .first()
                .map_or(0, |row| u64::try_from(row.get::<_, i64>(1)).unwrap_or(0)),
        })
    }

    pub(crate) fn read_select(
        &mut self,
        query: &SelectQuery,
        found: &[SearchAnswer],
        answered: &[Vec<AnsweredStatement>],
    ) -> Result<SelectAnswer, SelectError> {
        let limits = self.search_limits();
        let admitted = &query.admitted;
        if found.len() != admitted.searches.len() {
            return Err(another_querys("searches"));
        }
        if answered.len() != admitted.questions.len() {
            return Err(another_querys("answers"));
        }
        let Written {
            sql: asked_for,
            literals,
        } = &admitted.query;
        let values = quoted(&admitted.query);
        let reads = Reads::of(query, found, answered)?;
        let mut params: Vec<&(dyn ToSql + Sync)> =
            values.iter().map(|v| v as &(dyn ToSql + Sync)).collect();
        let with = reads.relations(admitted, &mut params);

        let mut tx = read_transaction(self.client()?)?;
        under_limits(&mut tx, limits.search_ms)?;

        let columns = columns_of(&mut tx, &with, &admitted.query)?;

        // Each row comes as one array of JSON, and the text of those past
        // the cap stays in the database: a query over long statements would
        // otherwise bring all of them here to have them left out.
        let listed: Vec<String> = (1..=columns.len()).map(|n| format!("c{n}")).collect();
        let listed = listed.join(", ");
        params.push(&SELECT_CAP_ROWS);
        let rows_at = params.len();
        let most = i64::from(query.max_chars);
        params.push(&most);
        let most_at = params.len();
        let sql = format!(
            "{with}SELECT CASE WHEN m.upto <= ${most_at}::int8 THEN m.line END, m.takes
               FROM (SELECT r.line, r.takes,
                            pg_catalog.sum(r.takes) OVER (ROWS UNBOUNDED PRECEDING) AS upto
                       FROM (SELECT a.line, pg_catalog.char_length(a.line)::int8 AS takes
                               FROM (SELECT pg_catalog.json_build_array({listed})::text AS line
                                       FROM ({asked_for}) AS q ({listed})
                                      LIMIT ${rows_at}::int8) AS a) AS r) AS m"
        );
        let rows = tx.query(&sql, &params).map_err(|e| refused(e, literals))?;
        tx.commit().map_err(backend)?;

        let most_rows = SELECT_MAX_ROWS as usize;
        let more = rows.len() > most_rows;
        let mut given: Vec<Vec<serde_json::Value>> = Vec::new();
        let mut left = 0u32;
        let mut next_chars = None;
        for row in rows.iter().take(most_rows) {
            // The first row past the cap ends the answer: those after it
            // are past it too.
            match row.get::<_, Option<&str>>(0) {
                Some(line) if left == 0 => {
                    given.push(serde_json::from_str(line).map_err(|_| {
                        // What the database wrote is an array of values, and
                        // the one kind of value it writes that is not read here
                        // is a number past what a float holds.
                        SelectRefusal::new(
                            "sql_refused",
                            "the answer holds a number too large to give: CAST it to text",
                        )
                    })?)
                }
                _ => {
                    if left == 0 {
                        let takes: i64 = row.get(1);
                        next_chars = u64::try_from(takes).ok();
                    }
                    left += 1;
                }
            }
        }
        let left_out = (left > 0 || more).then_some(SelectLeftOut {
            rows: left,
            more,
            next_chars,
        });
        Ok(SelectAnswer {
            columns,
            rows: given,
            left_out,
            searches: Vec::new(),
            matches: Vec::new(),
            extracts: Vec::new(),
        })
    }
}

/// What a query gives, by its names alone, without running it. One the
/// database cannot run is refused here.
fn columns_of(
    tx: &mut Transaction<'_>,
    with: &str,
    query: &Written,
) -> Result<Vec<String>, SelectError> {
    // It stands in a FROM, as it may start with a WITH of its own.
    let asked = tx
        .prepare(&format!("{with}SELECT * FROM ({}) AS q", query.sql))
        .map_err(|e| refused(e, &query.literals))?;
    let columns: Vec<String> = asked
        .columns()
        .iter()
        .map(|column| unmarked(column.name()))
        .collect();
    if columns.is_empty() || columns.len() > MOST_COLUMNS {
        return Err(SelectRefusal::new(
            "not_admitted",
            format!("a query gives between 1 and {MOST_COLUMNS} columns"),
        )
        .into());
    }
    Ok(columns)
}

/// A query was given what belongs to another: a mistake of the engine's.
fn another_querys(what: &str) -> SelectError {
    StoreError::Backend(format!("a query was given the {what} of another one")).into()
}

/// Most columns one query may give: PostgreSQL makes a row's array of no
/// more values.
const MOST_COLUMNS: usize = 100;

/// Rows a query is asked for: one more than an answer holds, which says
/// whether there are more.
const SELECT_CAP_ROWS: i64 = SELECT_MAX_ROWS as i64 + 1;

/// Why the database did not run a query: a fault of the query's, for its
/// caller to mend, or a failure of the store's.
///
/// The database's own words are passed on where the query is at fault: they
/// name a column or a value the caller wrote. They go to the caller, and
/// what is logged is the refusal's code.
///
/// A value the database could not read may be a stored one, which the query
/// gave it, and no message holds stored text: it is taken out unless the
/// caller wrote it, as one of `literals`.
fn refused(e: postgres::Error, literals: &[String]) -> SelectError {
    let Some(db) = e.as_db_error() else {
        return backend(e).into();
    };
    if *db.code() == SqlState::QUERY_CANCELED {
        return SelectRefusal::new(
            "too_slow",
            "the query ran longer than one search may take. Start from memory_search, or keep to \
             a span of said_at, before you read text or links",
        )
        .into();
    }
    let class = db.code().code().get(..2).unwrap_or_default();
    let at_fault = match class {
        // What is written does not hold together. A right the engine's
        // login lacks is of this class too, and is no fault of the query.
        "42" => *db.code() != SqlState::INSUFFICIENT_PRIVILEGE,
        // A value that cannot be read or worked out, a subquery of many
        // rows where one is wanted, a feature the database lacks, and a
        // query past its limits.
        "22" | "21" | "0A" | "54" => true,
        _ => false,
    };
    if !at_fault {
        return backend(e).into();
    }
    let said = match class {
        "22" => without_stored(db.message(), literals),
        _ => db.message().to_string(),
    };
    SelectRefusal::new("sql_refused", explained(db, said)).into()
}

/// A message about a value, without the value if the caller did not write
/// it. It stands in quotation marks, and may hold some itself.
fn without_stored(message: &str, literals: &[String]) -> String {
    let (Some(from), Some(to)) = (message.find('"'), message.rfind('"')) else {
        return message.to_string();
    };
    let value = message.get(from + 1..to).unwrap_or_default();
    if literals.iter().any(|literal| literal == value) {
        return message.to_string();
    }
    format!("{}a stored value{}", &message[..from], &message[to + 1..])
}

/// What the database said, with its hint and with ours where the mistake is
/// a common one.
fn explained(db: &DbError, mut said: String) -> String {
    let mut add = |more: &str| {
        said.push_str(". ");
        said.push_str(more.trim_end_matches('.'));
    };
    let code = db.code();
    if *code == SqlState::UNDEFINED_COLUMN {
        if let Some(hint) = db.hint() {
            add(hint);
        }
        add(
            "statements has statement_id, said_at, time_basis, said_by, role, source, scope, \
             session, thread, kind, type, status, ended_by, ended_with, disputed, text, known_at \
             and ended_known_at; links has statement_id, says, other_id, kind and outward; \
             memory_search has pos, statement_id, rank, by and distance",
        );
    } else if *code == SqlState::UNDEFINED_FUNCTION {
        add("To match part of an ID or a time, compare it as text, as in statement_id::text");
    } else if let Some(hint) = db.hint() {
        add(hint);
    }
    unmarked(&said)
}
