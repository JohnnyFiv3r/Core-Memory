//! Select against PostgreSQL: a caller's own query reads the statements of
//! its scopes, what became of each and how they relate, and can reach
//! nothing else.

#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

mod common;

use common::{CONFIG, World, tool_call};

use core_memory_contract::{BeadId, SELECT_MAX_ROWS, SelectAnswer, SelectRequest, SourceEvent};
use core_memory_core::model::{FnTransport, ModelRequest, ModelResponse, TransportError, Usage};
use core_memory_core::store::Store;
use core_memory_core::{
    JudgeRound, ScopeGrants, SearchQuery, SelectError, SelectQuery, SelectRefusal,
};
use core_memory_store_postgres::testing::TestRole;
use core_memory_store_postgres::{ConnectConfig, PostgresStore};
use serde_json::{Value, json};

const DESTINATION: &str = "judge.test:8080";

/// A world with a judge that may read the scopes `acme` and `other`, both
/// of workspace `w1`.
fn world() -> World {
    let w = World::with_config(&format!(
        r#"{CONFIG}
[judge]
binding = "careful"
debounce_ms = 0
max_attempts = 3
retry_backoff_ms = 1000
second_read = false

[[binding]]
id = "careful"
provider = "stand-in"
endpoint = "http://Judge.Test:8080/v1"
model = "stand-in-1"
max_output_tokens = 2000
"#
    ));
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.enroll_scope('other', 'w1');
             SELECT core_memory.grant_destination('acme', '{DESTINATION}');
             SELECT core_memory.grant_destination('other', '{DESTINATION}');"
        ))
        .unwrap();
    w
}

/// A message said `minutes` after noon.
fn said_in(scope: &str, id: &str, minutes: u32, text: &str) -> SourceEvent {
    serde_json::from_value(json!({
        "scope": scope,
        "source_ns": "slack/T01",
        "external_id": id,
        "profile_id": "core.chat_transcript",
        "occurred_at": {
            "at": format!("2026-10-26T{:02}:{:02}:00Z", 12 + minutes / 60, minutes % 60),
            "precision": "second"
        },
        "actor": {"id": "U1", "kind": "human", "role": "user"},
        "structure": {"session": "S1", "thread": "general"},
        "media_type": "text/plain",
        "content": {"text": text},
        "parser_contract_version": "slack-export/1"
    }))
    .unwrap()
}

fn said(id: &str, minutes: u32, text: &str) -> SourceEvent {
    said_in("acme", id, minutes, text)
}

fn revising(id: &str, minutes: u32, text: &str, of: &str) -> SourceEvent {
    let mut event = said(id, minutes, text);
    event.structure.revision_of = Some(core_memory_contract::ObjectRef {
        source_ns: None,
        external_id: of.into(),
        revision: None,
    });
    event
}

fn bead(w: &mut World, event: &SourceEvent) -> BeadId {
    let (_, chunks) = w.accept(event);
    assert_eq!(chunks.len(), 1);
    BeadId(chunks[0].0)
}

/// A judge that says what `relates` says: for each new memory, the pairs
/// it relates, as `(text of the new memory, text of the other, arrow)`.
fn judge(w: &mut World, relates: &'static [(&'static str, &'static str, &'static str)]) {
    let transport = FnTransport(move |request: &ModelRequest| {
        let user: Value = serde_json::from_str(&request.user).unwrap();
        let memories = user["memories"].as_array().unwrap();
        let handle = |part: &str| {
            memories
                .iter()
                .find(|m| m["text"].as_str().is_some_and(|t| t.contains(part)))
                .map(|m| m["id"].clone())
        };
        let entries: Vec<Value> = memories
            .iter()
            .filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with('N')))
            .map(|memory| {
                let text = memory["text"].as_str().unwrap_or_default();
                let related: Vec<Value> = relates
                    .iter()
                    .filter(|(of, ..)| text.contains(of))
                    .filter_map(|(_, other, arrow)| {
                        Some(json!({"to": handle(other)?, "arrow": arrow}))
                    })
                    .collect();
                json!({"id": memory["id"], "related": related, "unsure": []})
            })
            .collect();
        Ok::<_, TransportError>(ModelResponse {
            text: json!({"new": entries, "names": []}).to_string(),
            usage: Usage::default(),
        })
    });
    while let JudgeRound::Handled(_) = w.engine.judge_once(&mut w.store, &transport).unwrap() {}
}

fn request(sql: &str) -> SelectRequest {
    SelectRequest {
        sql: sql.into(),
        scopes: None,
        search: None,
        max_chars: Some(1_000_000),
    }
}

fn select_as(
    w: &mut World,
    request: &SelectRequest,
    may: &ScopeGrants,
) -> Result<SelectAnswer, SelectError> {
    let query = SelectQuery::from_request(request, may)?;
    Ok(w.engine.select(&mut w.store, None, None, &query)?.answer)
}

fn select(w: &mut World, sql: &str) -> SelectAnswer {
    select_as(w, &request(sql), &ScopeGrants::All).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn rows(w: &mut World, sql: &str) -> Value {
    json!(select(w, sql).rows)
}

fn refused(w: &mut World, sql: &str) -> SelectRefusal {
    match select_as(w, &request(sql), &ScopeGrants::All) {
        Err(SelectError::Refused(refusal)) => refusal,
        other => panic!("{sql} was not refused: {other:?}"),
    }
}

#[test]
fn a_statement_says_who_said_it_when_and_where() {
    let mut w = world();
    let id = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let (call, _) = w.accept(&tool_call(
        "call-1",
        "search",
        json!({"q": "quarterly revenue"}),
        "Found three reports on quarterly revenue.",
        None,
    ));

    let answer = select(&mut w, "SELECT * FROM statements WHERE kind = 'chunk'");
    assert_eq!(
        answer.columns,
        [
            "statement_id",
            "said_at",
            "time_basis",
            "said_by",
            "role",
            "source",
            "scope",
            "session",
            "thread",
            "kind",
            "type",
            "status",
            "ended_by",
            "ended_with",
            "disputed",
            "text",
            "known_at",
            "ended_known_at"
        ]
    );
    assert_eq!(answer.rows.len(), 1);
    let row = &answer.rows[0];
    assert!(row[16].is_string());
    assert_eq!(
        json!(row[..16]),
        json!([
            id,
            "2026-10-26T12:00:00+00:00",
            "source",
            "U1",
            "user",
            "slack/T01",
            "acme",
            "S1",
            "general",
            "chunk",
            null,
            "current",
            null,
            null,
            false,
            "The launch is on Thursday."
        ])
    );
    assert_eq!(answer.left_out, None);

    // A tool call is one statement, with its text whole.
    let tool = rows(
        &mut w,
        "SELECT statement_id, text FROM statements WHERE kind = 'tool'",
    );
    assert_eq!(tool[0][0], json!(call));
    let text = tool[0][1].as_str().unwrap();
    assert!(text.contains("quarterly revenue") && text.contains("Found three reports"));
}

/// Every state a recall gives a statement, given as a word, and the times
/// and the statement that go with it.
#[test]
fn a_statement_says_what_became_of_it() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let friday = bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    let venue = bead(&mut w, &said("3", 6, "We booked the harbour hall."));
    let off = bead(
        &mut w,
        &said("4", 7, "Forget the hall, that was a mistake."),
    );
    bead(&mut w, &said("5", 9, "The demo is at 3pm."));
    bead(&mut w, &said("6", 12, "I heard the demo is at 4pm."));
    judge(
        &mut w,
        &[
            ("Friday now", "Thursday", "repl"),
            ("Forget the hall", "harbour hall", "withdraws"),
            ("4pm", "3pm", "!contradicts"),
        ],
    );
    let monday = bead(
        &mut w,
        &revising("7", 14, "We moved it again: Monday.", "2"),
    );

    assert_eq!(
        rows(
            &mut w,
            "SELECT left(text, 14), status, ended_by, ended_with, disputed,
                    ended_known_at IS NOT NULL
               FROM statements ORDER BY said_at"
        ),
        json!([
            ["The launch is ", "superseded", friday, "repl", false, true],
            ["We moved it: F", "revised", monday, null, false, true],
            ["We booked the ", "withdrawn", off, "withdraws", false, true],
            ["Forget the hal", "current", null, null, false, false],
            ["The demo is at", "current", null, null, true, false],
            ["I heard the de", "current", null, null, true, false],
            ["We moved it ag", "current", null, null, false, false],
        ])
    );

    // It says what the views of the engine say.
    let differing = w.db.connect().query(
        "SELECT bead_id, current FROM core_memory.bead_state WHERE kind IN ('chunk', 'tool')",
        &[],
    );
    for row in differing.unwrap() {
        let (id, current): (uuid::Uuid, bool) = (row.get(0), row.get(1));
        let status = rows(
            &mut w,
            &format!("SELECT status FROM statements WHERE statement_id = '{id}'"),
        );
        // The view knows nothing of a source's own revisions.
        if id != friday.0 {
            assert_eq!(status[0][0] == "current", current, "{id}: {status}");
        }
    }

    // How one came about, from either end.
    assert_eq!(
        rows(
            &mut w,
            &format!(
                "SELECT l.says, o.text, l.outward FROM links l
                   JOIN statements o ON o.statement_id = l.other_id
                  WHERE l.statement_id = '{}'",
                thursday.0
            )
        ),
        json!([["is replaced by", "We moved it: Friday now.", false]])
    );
    assert_eq!(
        rows(
            &mut w,
            &format!(
                "SELECT says, other_id, kind FROM links WHERE statement_id = '{}'",
                off.0
            )
        )[0][1],
        json!(venue)
    );
}

#[test]
fn statements_that_are_one_memory_are_linked_to_each_other_and_not_to_a_group() {
    let mut w = world();
    let one = bead(&mut w, &said("1", 0, "Rollout part one: staging."));
    let two = bead(&mut w, &said("2", 5, "Rollout part two: production."));
    judge(&mut w, &[("part two", "part one", "same-memory")]);

    let linked = rows(
        &mut w,
        "SELECT statement_id, other_id, says, kind FROM links ORDER BY outward",
    );
    let ends = |row: &Value| (row[0].clone(), row[1].clone());
    let mut found = [ends(&linked[0]), ends(&linked[1])];
    found.sort_by_key(|(from, _)| from != &json!(one));
    assert_eq!(found, [(json!(one), json!(two)), (json!(two), json!(one))]);
    assert_eq!(linked.as_array().unwrap().len(), 2);
    assert_eq!(linked[0][2], linked[1][2]);
    assert_eq!(linked[0][3], "contains");
    assert_eq!(
        rows(&mut w, "SELECT count(*) FROM statements"),
        json!([[2]])
    );
}

/// A caller is shown nothing of a scope it may not read: no statement, no
/// link, and of what ended a statement of its own only that it is ended.
#[test]
fn a_scope_the_caller_may_not_read_is_in_no_table() {
    let mut w = world();
    let mine = bead(&mut w, &said("1", 0, "The budget is ten thousand."));
    let theirs = bead(&mut w, &said_in("other", "2", 5, "Revised figure: twelve."));
    judge(&mut w, &[("Revised figure", "budget", "repl")]);
    let everything = "SELECT statement_id, status, ended_by, ended_with, ended_known_at IS NULL
                        FROM statements ORDER BY said_at";
    let links = "SELECT count(*) FROM links";
    assert_eq!(
        rows(&mut w, everything),
        json!([
            [mine, "superseded", theirs, "repl", false],
            [theirs, "current", null, null, true]
        ])
    );
    assert_eq!(rows(&mut w, links), json!([[2]]));

    let acme = ScopeGrants::Only(["acme".to_string()].into());
    let shown = select_as(&mut w, &request(everything), &acme).unwrap();
    assert_eq!(
        json!(shown.rows),
        json!([[mine, "ended", null, null, true]])
    );
    let shown = select_as(&mut w, &request(links), &acme).unwrap();
    assert_eq!(json!(shown.rows), json!([[0]]));
    let sought = "SELECT m.statement_id FROM memory_search('budget twelve') AS m";
    let shown = select_as(&mut w, &request(sought), &acme).unwrap();
    assert_eq!(json!(shown.rows), json!([[mine]]));

    // A caller that may read both and names one is held to the one.
    let mut named = request(everything);
    named.scopes = Some(vec!["other".into()]);
    let shown = select_as(&mut w, &named, &ScopeGrants::All).unwrap();
    assert_eq!(
        json!(shown.rows),
        json!([[theirs, "current", null, null, true]])
    );
}

#[test]
fn nothing_is_selected_of_an_erased_message() {
    let mut w = world();
    let (gone, _) = w.accept(&said("1", 0, "The vault code is 4417."));
    let kept = bead(&mut w, &said("2", 5, "The vault opens at nine."));
    judge(&mut w, &[("opens at nine", "vault code", "note")]);
    assert_eq!(rows(&mut w, "SELECT count(*) FROM links"), json!([[2]]));
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&gone.0],
        )
        .unwrap();
    assert_eq!(
        rows(&mut w, "SELECT statement_id FROM statements"),
        json!([[kept]])
    );
    assert_eq!(rows(&mut w, "SELECT * FROM links"), json!([]));
    assert_eq!(
        rows(&mut w, "SELECT pos FROM memory_search('4417')"),
        json!([])
    );
}

/// The searches of a query are made before its rows are read, so a message
/// may be erased in between.
#[test]
fn what_is_erased_after_a_search_is_not_among_its_rows() {
    let mut w = world();
    let (gone, _) = w.accept(&said("1", 0, "The vault code is 4417."));
    let kept = bead(&mut w, &said("2", 5, "The vault opens at nine."));
    let query = SelectQuery::from_request(
        &request("SELECT statement_id FROM memory_search('vault')"),
        &ScopeGrants::All,
    )
    .unwrap();
    let search = SearchQuery::from_request(
        &serde_json::from_value(json!({"query": "vault"})).unwrap(),
        &ScopeGrants::All,
    )
    .unwrap();
    let found = [w.engine.search(&mut w.store, None, search).unwrap()];
    assert_eq!(w.store.select(&query, &found, &[]).unwrap().rows.len(), 2);
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&gone.0],
        )
        .unwrap();
    assert_eq!(
        json!(w.store.select(&query, &found, &[]).unwrap().rows),
        json!([[kept]])
    );
}

/// A name reads as whatever column it is where it stands.
#[test]
fn a_value_is_read_by_what_stands_beside_it_in_its_own_query() {
    let mut w = world();
    let id = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    assert_eq!(
        rows(
            &mut w,
            &format!(
                "SELECT 'id' AS by FROM (SELECT statement_id AS x FROM statements) AS a
                  WHERE x = '{id}'
                 UNION ALL
                 SELECT 'scope' FROM (SELECT scope AS x FROM statements) AS a WHERE x = '{id}'"
            )
        ),
        json!([["id"]])
    );
    assert_eq!(
        rows(
            &mut w,
            "SELECT (SELECT count(*) FROM links WHERE kind = 'near') AS n, count(*)
               FROM statements GROUP BY (SELECT count(*) FROM links WHERE kind = 'near')"
        ),
        json!([[0, 1]])
    );
}

/// Each of these gives what PostgreSQL gives for it as its caller wrote it,
/// under the name PostgreSQL gives a column that was given none.
#[test]
fn an_expression_has_the_value_and_the_name_postgresql_gives_it() {
    let mut w = world();
    let mut plain = w.db.connect();
    for expr in [
        "substring('abcdef' FROM 2 FOR 3)",
        "substring('abcdef' FROM 2)",
        "substring('abcdef', 2, 3)",
        "substring('abcdef' FROM 'c.*')",
        "substr('abcdef', 2, 3)",
        "position('c' IN 'abcdef')",
        "strpos('abcdef', 'c')",
        "trim('  a ')",
        "trim(BOTH FROM ' a ')",
        "trim(LEADING 'x' FROM 'xa')",
        "trim(TRAILING 'x' FROM 'ax')",
        "btrim(' a ')",
        "EXTRACT(year FROM TIMESTAMPTZ '2026-12-01')",
        "date_part('year', TIMESTAMPTZ '2026-12-01')",
        "date_trunc('day', TIMESTAMPTZ '2026-12-01')",
        "TIMESTAMPTZ '2026-12-01' AT TIME ZONE 'America/Chicago'",
        "ceil(1.5)",
        "floor(1.5)",
        "round(1.5)",
        "abs(-1)",
        "-1",
        "1 + 1",
        "'a'",
        "'a' || 'b'",
        "NULL",
        "TRUE",
        "NOT TRUE",
        "1 = 1",
        "1 IS NULL",
        "1 IN (1, 2)",
        "1 BETWEEN 0 AND 2",
        "'a' LIKE 'b'",
        "'5'::int",
        "CAST('5' AS bigint)",
        "'5'::text",
        "DATE '2026-12-01'",
        "TIMESTAMP '2026-12-01'",
        "INTERVAL '1 day'",
        "CASE WHEN TRUE THEN 1 END",
        "coalesce('a', 'b')",
        "nullif('a', 'b')",
        "greatest(1, 2)",
        "least(1, 2)",
        "now()",
        "current_date",
        "current_timestamp",
        "(SELECT 1)",
        "(SELECT max(1))",
        "EXISTS (SELECT 1)",
        "count(*)",
        "count(1) FILTER (WHERE TRUE)",
        "string_agg('a', ',')",
        "row_number() OVER ()",
        "(1)",
        "('a')::text",
        "lower('A')",
        "left('abc', 2)",
        "split_part('a:b', ':', 1)",
    ] {
        let sql = format!("SELECT {expr}");
        let asked = plain.prepare(&sql).unwrap();
        let answer = select(&mut w, &sql);
        assert_eq!(answer.columns, [asked.columns()[0].name()], "{sql}");
        if !expr.contains("now") && !expr.contains("current") {
            let as_json = format!("SELECT json_build_array(q.x)::text FROM ({sql}) AS q (x)");
            plain.batch_execute("SET TimeZone = 'UTC'").unwrap();
            let given: String = plain.query_one(&as_json, &[]).unwrap().get(0);
            assert_eq!(
                json!(answer.rows[0]),
                serde_json::from_str::<Value>(&given).unwrap(),
                "{sql}"
            );
        }
        // And the name can be read from around it.
        if answer.columns != ["?column?"] {
            let around = format!("SELECT t.\"{}\" FROM ({sql}) AS t", answer.columns[0]);
            assert_eq!(select(&mut w, &around).columns, answer.columns, "{around}");
        }
    }
}

#[test]
fn a_search_is_a_table_and_says_what_it_came_to() {
    let mut w = world();
    for n in 0..5 {
        bead(
            &mut w,
            &said(&n.to_string(), n, &format!("Rain on day {n}.")),
        );
    }
    let answer = select(
        &mut w,
        "SELECT m.pos, s.text, m.by, m.distance FROM memory_search('rain', 2) AS m
           JOIN statements AS s USING (statement_id)
          UNION ALL
         SELECT count(*)::int, NULL, NULL, NULL FROM memory_search('snow')
          ORDER BY pos",
    );
    assert_eq!(answer.columns, ["pos", "text", "by", "distance"]);
    assert_eq!(
        answer.rows[0],
        [json!(0), Value::Null, Value::Null, Value::Null]
    );
    assert_eq!(answer.rows[1][0], json!(1));
    assert_eq!(answer.rows[1][2], json!("words"));
    assert_eq!(answer.rows.len(), 3);
    let came_to = serde_json::to_value(&answer.searches).unwrap();
    assert_eq!(came_to[0]["found"], "matched");
    assert_eq!(
        (&came_to[0]["hits"], &came_to[0]["matched"]),
        (&json!(2), &json!(5))
    );
    assert_eq!(came_to[1]["found"], "no_match");
}

/// Queries of the kinds agents write, each with what it gives.
#[test]
fn the_sql_agents_write_runs() {
    let mut w = world();
    for (n, text) in [
        "The launch is on Thursday.",
        "We moved it: Friday now.",
        "Friday it is, then.",
        "The hall is booked.",
    ]
    .iter()
    .enumerate()
    {
        bead(&mut w, &said(&n.to_string(), n as u32 * 40, text));
    }
    judge(
        &mut w,
        &[
            ("Friday now", "Thursday", "repl"),
            ("Friday it is", "Friday now", "confirms"),
        ],
    );
    for (sql, gives) in [
        ("SELECT count(*) FROM statements", json!([[4]])),
        (
            "SELECT status, count(*) AS n FROM statements GROUP BY status ORDER BY n DESC, 1",
            json!([["current", 3], ["superseded", 1]]),
        ),
        (
            "SELECT date_trunc('hour', said_at)::time, 1 FROM statements LIMIT 0",
            json!([]),
        ),
        (
            "SELECT extract(hour FROM said_at) AS hour, count(*) FROM statements GROUP BY 1
              HAVING count(*) > 1 ORDER BY 1",
            json!([[12, 2]]),
        ),
        (
            "SELECT text FROM statements WHERE said_at >= '2026-10-26 13:00' AND said_at <
                    DATE '2026-10-27' AND text ILIKE '%friday%'",
            json!([["Friday it is, then."]]),
        ),
        (
            "SELECT split_part(source, '/', 1) AS s, count(*) FROM statements
              GROUP BY split_part(source, '/', 1)",
            json!([["slack", 4]]),
        ),
        (
            "WITH ranked AS (SELECT text, row_number() OVER (ORDER BY said_at DESC) AS n
                               FROM statements)
             SELECT r.text FROM ranked r WHERE r.n = 1",
            json!([["The hall is booked."]]),
        ),
        (
            "WITH RECURSIVE later AS (
                SELECT statement_id, 0 AS step FROM statements WHERE text LIKE '%Thursday%'
                UNION
                SELECT l.other_id, later.step + 1 FROM later JOIN links l
                    ON l.statement_id = later.statement_id
                 WHERE later.step < 5)
             SELECT count(DISTINCT statement_id) FROM later",
            json!([[3]]),
        ),
        (
            "SELECT s.text, (SELECT o.text FROM statements o WHERE o.statement_id = s.ended_by)
               FROM statements s WHERE s.ended_by IS NOT NULL",
            json!([["The launch is on Thursday.", "We moved it: Friday now."]]),
        ),
        (
            "SELECT CASE WHEN disputed THEN 'open' ELSE 'settled' END AS state,
                    string_agg(left(text, 3), ',' ORDER BY said_at),
                    round(avg(length(text)), 1)
               FROM statements GROUP BY 1",
            json!([["settled", "The,We ,Fri,The", 22.0]]),
        ),
        (
            "SELECT text FROM statements s WHERE NOT EXISTS (SELECT 1 FROM links l WHERE
                    l.statement_id = s.statement_id) AND text ~* 'hall|barn'",
            json!([["The hall is booked."]]),
        ),
        (
            "(SELECT text FROM statements ORDER BY said_at LIMIT 1) UNION ALL
             (SELECT text FROM statements ORDER BY said_at DESC LIMIT 1 OFFSET 1)",
            json!([["The launch is on Thursday."], ["Friday it is, then."]]),
        ),
        ("SELECT a.x FROM (SELECT 1 AS x, 2 AS x_2) a", json!([[1]])),
        (
            "SELECT now() - said_at > INTERVAL '1 day' FROM statements LIMIT 0",
            json!([]),
        ),
    ] {
        if sql.contains("::time,") {
            // Not one of the types a value is read as.
            assert_eq!(refused(&mut w, sql).code(), "not_admitted");
            continue;
        }
        assert_eq!(rows(&mut w, sql), gives, "{sql}");
    }
    // The last statement stored is known, and what was known at a time.
    assert_eq!(
        rows(
            &mut w,
            "SELECT count(*) FROM statements WHERE known_at <= now()
                AND (ended_known_at IS NULL OR ended_known_at > now())"
        ),
        json!([[3]])
    );
}

/// What a query gives comes in its own order, and names of the caller's
/// come back as it wrote them.
#[test]
fn columns_and_errors_have_the_names_the_caller_wrote() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let answer = select(
        &mut w,
        "SELECT count(*), count(*) AS \"How Many\", max(t.said_at) IS NULL, t.Role AS Who, 'x' AS x
           FROM statements AS T GROUP BY t.role",
    );
    assert_eq!(
        answer.columns,
        ["count", "How Many", "?column?", "who", "x"]
    );
    for (sql, code, says) in [
        (
            "SELECT s.sttus FROM statements s",
            "sql_refused",
            &[
                "column s.sttus does not exist",
                "s.status",
                "links has statement_id",
            ][..],
        ),
        (
            "SELECT total FROM (SELECT 1 AS totals) t",
            "sql_refused",
            &["column \"total\" does not exist", "\"t.totals\""],
        ),
        (
            "SELECT z.text FROM statements s",
            "sql_refused",
            &["missing FROM-clause entry for table \"z\""],
        ),
        (
            "SELECT text, count(*) FROM statements",
            "sql_refused",
            &["must appear in the GROUP BY clause"],
        ),
        (
            "SELECT 1 FROM statements WHERE statement_id = 'abc'",
            "sql_refused",
            &["invalid input syntax for type uuid: \"abc\""],
        ),
        (
            "SELECT 1 FROM statements WHERE statement_id LIKE 'abc%'",
            "sql_refused",
            &["operator does not exist", "statement_id::text"],
        ),
        (
            "SELECT 1 / (length(text) - length(text)) FROM statements",
            "sql_refused",
            &["division by zero"],
        ),
        ("SELECT 1e400", "sql_refused", &["CAST it to text"]),
        // Stored text is no pattern.
        (
            "SELECT substring('abc' FROM text) FROM statements",
            "sql_refused",
            &["operator does not exist: text + integer"],
        ),
    ] {
        let refusal = refused(&mut w, sql);
        assert_eq!(refusal.code(), code, "{sql}");
        for part in says {
            assert!(refusal.to_string().contains(part), "{sql}: {refusal}");
        }
        assert!(!refusal.to_string().contains('\u{1f}'), "{refusal:?}");
    }
    // The store answers the next one: a refusal ends nothing but itself.
    assert_eq!(
        rows(&mut w, "SELECT count(*) FROM statements"),
        json!([[1]])
    );
}

/// `s.f` is `f(s)` to PostgreSQL. No function off the list runs that way.
#[test]
fn no_function_is_called_by_naming_a_column() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let names: Vec<String> =
        w.db.connect()
            .query(
                "SELECT DISTINCT p.proname::text FROM pg_catalog.pg_proc AS p
              WHERE p.pronargs - p.pronargdefaults <= 1 AND p.pronargs >= 1
                AND p.proargtypes[0]::regtype::text IN
                    ('record', '\"any\"', 'anyelement', 'anynonarray', 'anycompatible')",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
    assert!(names.iter().any(|name| name == "row_to_json"));
    // Those of the list that take a row: what they give is of the row.
    let listed = [
        "count",
        "array_agg",
        "min",
        "max",
        "rank",
        "dense_rank",
        "lag",
        "lead",
        "first_value",
        "last_value",
    ];
    for name in names {
        if listed.contains(&name.as_str()) {
            continue;
        }
        let refusal = refused(&mut w, &format!("SELECT s.{name} FROM statements AS s"));
        assert!(
            refusal
                .to_string()
                .contains(&format!("column s.{name} does not exist")),
            "{name}: {refusal}"
        );
    }
}

/// No message holds stored text the caller did not write itself, whichever
/// way a value was brought to a type it does not fit.
#[test]
fn a_refusal_holds_no_stored_text() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "zebra \"crossing\" 99999999999"));
    // The engine sees where a column of a query's own comes from, and has
    // the database read no such text. It does not see through a UNION with
    // values of the caller's, and there the database's words are what a
    // caller could be shown.
    let direct = |text: &str, to: &str| {
        format!("SELECT x::{to} FROM (SELECT {text} AS x FROM statements) t")
    };
    let joined = |first: &str, text: &str, to: &str| {
        format!(
            "SELECT x::{to} FROM (SELECT '{first}' AS x UNION ALL SELECT {text} FROM statements) t"
        )
    };
    let id = "00000000-0000-4000-8000-000000000000";
    for (sql, code) in [
        (direct("text", "int"), "not_admitted"),
        (direct("right(text, 11)", "int"), "not_admitted"),
        (direct("text", "timestamptz"), "not_admitted"),
        (joined("1", "text", "int"), "sql_refused"),
        (joined("2026-01-01", "text", "timestamptz"), "sql_refused"),
        (joined("1", "right(text, 11)", "int"), "sql_refused"),
        (joined(id, "text", "uuid"), "sql_refused"),
        (joined("true", "text", "bool"), "sql_refused"),
        (
            "SELECT 'a' ~ ('(' || text) FROM statements".into(),
            "sql_refused",
        ),
    ] {
        let refusal = refused(&mut w, &sql);
        assert_eq!(refusal.code(), code, "{sql}: {refusal}");
        let said = refusal.to_string();
        assert!(
            !said.contains("zebra") && !said.contains("99999") && !said.contains("crossing"),
            "{sql}: {said}"
        );
    }
}

/// A number is one whatever else in the query goes by its name.
#[test]
fn a_count_is_cast_under_a_name_that_stored_text_has_elsewhere() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "zebra"));
    bead(&mut w, &said("2", 1, "crossing"));
    let answer = select(
        &mut w,
        "WITH raw AS (SELECT text AS value FROM statements), \
              totals AS (SELECT count(*) AS value FROM raw) \
         SELECT DISTINCT ON (value::int) value::int, (SELECT max(length(value)) FROM raw) \
           FROM totals ORDER BY value::int",
    );
    assert_eq!(answer.rows, [[json!(2), json!(8)]]);
}

#[test]
fn an_answer_ends_at_its_row_cap_and_its_length_and_says_so() {
    let mut w = world();
    for n in 0..11 {
        bead(
            &mut w,
            &said(
                &n.to_string(),
                n,
                &format!("Day {n}: {}", "rain ".repeat(20)),
            ),
        );
    }
    // 11 x 11 x 11 rows, of which 1,000 are given.
    let many = "SELECT 1 FROM statements a, statements b, statements c";
    let answer = select(&mut w, many);
    assert_eq!(answer.rows.len(), SELECT_MAX_ROWS as usize);
    let left = answer.left_out.unwrap();
    assert_eq!((left.rows, left.more, left.next_chars), (0, true, None));

    // Exactly as many as an answer holds is all of them.
    let answer = select(&mut w, &format!("{many} LIMIT 1000"));
    assert_eq!((answer.rows.len(), answer.left_out), (1_000, None));

    // Rows past the length are counted, and their text is not sent here.
    let mut short = request("SELECT text FROM statements ORDER BY said_at");
    short.max_chars = Some(1_000);
    let answer = select_as(&mut w, &short, &ScopeGrants::All).unwrap();
    assert_eq!(answer.rows.len(), 9);
    assert!(answer.rows[8][0].as_str().unwrap().starts_with("Day 8"));
    let left = answer.left_out.unwrap();
    assert_eq!((left.rows, left.more), (2, false));
    assert!(left.next_chars.unwrap() > 100);

    let wide = vec!["1"; 101].join(", ");
    let refusal = refused(&mut w, &format!("SELECT {wide}"));
    assert!(refusal.to_string().contains("between 1 and 100 columns"));
}

/// A query that runs too long is stopped, and its caller is told what to do
/// about it.
#[test]
fn a_query_is_stopped_after_the_time_one_search_may_take() {
    let mut w = world();
    for n in 0..12 {
        bead(
            &mut w,
            &said(&n.to_string(), n, &format!("Rain on day {n}.")),
        );
    }
    let mut config = ConnectConfig::new(w.db.url.clone());
    config.search_timeout = std::time::Duration::from_millis(200);
    let mut store = PostgresStore::new(&config).unwrap();
    let endless = "SELECT count(*) FROM statements a, statements b, statements c, statements d,
                          statements e, statements f, statements g, statements h
                    WHERE a.text || b.text || c.text || d.text || e.text || f.text || g.text
                          || h.text ILIKE '%snow%'";
    let query = SelectQuery::from_request(&request(endless), &ScopeGrants::All).unwrap();
    let started = std::time::Instant::now();
    match w.engine.select(&mut store, None, None, &query) {
        Err(SelectError::Refused(refusal)) => {
            assert_eq!(refusal.code(), "too_slow");
            assert!(refusal.to_string().contains("Start from memory_search"));
        }
        other => panic!("{other:?}"),
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let query = SelectQuery::from_request(&request("SELECT 1"), &ScopeGrants::All).unwrap();
    assert_eq!(
        json!(
            w.engine
                .select(&mut store, None, None, &query)
                .unwrap()
                .answer
                .rows
        ),
        json!([[1]])
    );
}

/// The engine's own login is enough: an install needs no other for this,
/// and nothing granted by hand.
#[test]
fn the_engine_role_selects() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    judge(&mut w, &[("Friday now", "Thursday", "repl")]);
    let mut role = TestRole::new(&w.db, "select_engine");
    role.grant("GRANT core_memory_engine TO {role}");
    w.store = PostgresStore::new(&ConnectConfig::new(role.url.clone())).unwrap();
    assert_eq!(
        rows(
            &mut w,
            "SELECT s.text, s.status, l.says FROM memory_search('launch') m
               JOIN statements s USING (statement_id) JOIN links l USING (statement_id)"
        ),
        json!([["The launch is on Thursday.", "superseded", "is replaced by"]])
    );
    // Closed before its role is dropped.
    w.store = w.db.store();
}

/// The matches a store is given are those of the query's own searches.
#[test]
fn a_query_without_its_searches_matches_is_not_run() {
    let mut w = world();
    let query = SelectQuery::from_request(
        &request("SELECT * FROM memory_search('rain')"),
        &ScopeGrants::All,
    )
    .unwrap();
    assert!(matches!(
        w.store.select(&query, &[], &[]),
        Err(SelectError::Store(_))
    ));
}
