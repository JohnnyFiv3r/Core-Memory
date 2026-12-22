//! Matching against PostgreSQL: a model answers a caller's question of
//! stored statements, by yes or no or with their own words, on the terms
//! every model call is made on, and what it answered is part of that
//! caller's rows and is nothing else.

#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{CONFIG, ID_HEADER, World, engine_with, tool_call};
use core_memory_contract::{
    BeadId, EventId, MatchAnswer, MatchReply, MatchRequest, MatchUnread, MatchUnreadCount,
    RecallRequest, SelectAnswer, SelectRequest, SourceEvent,
};
use core_memory_core::model::{
    FnTransport, ModelRequest, ModelResponse, ScriptedTransport, TransportError, Usage,
};
use core_memory_core::store::{
    Answered, Asks, MatchAsked, MatchFinish, MatchPermit, MatchPermitRequest, Store,
};
use core_memory_core::{
    Clock, MatchQuery, Matched, ModelTransport, RecallQuery, ScopeGrants, SelectError, SelectQuery,
    SelectRefusal, Selected,
};
use core_memory_store_postgres::testing::TestRole;
use core_memory_store_postgres::{ConnectConfig, PostgresStore};
use serde_json::{Value, json};

const DESTINATION: &str = "matcher.test:8080";
const BUDGET: &str = "max_requests_per_day = 100\nmax_tokens_per_day = 10_000_000";

fn config(matcher: &str, model: &str, budget: &str) -> String {
    format!(
        r#"{CONFIG}
[matcher]
binding = "asks"
{matcher}

[[binding]]
id = "asks"
provider = "stand-in"
endpoint = "http://Matcher.Test:8080/v1"
model = "{model}"
max_output_tokens = 500
request_id_header = "{ID_HEADER}"
[binding.budget]
{budget}
"#
    )
}

/// A world with a matcher that may read scope `acme`, and a scope `other`
/// of the same workspace that has allowed nothing.
fn world_with(matcher: &str, budget: &str) -> World {
    let w = World::with_config(&config(matcher, "stand-in-1", budget));
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.enroll_scope('other', 'w1');
             SELECT core_memory.grant_destination('acme', '{DESTINATION}');"
        ))
        .unwrap();
    w
}

fn world() -> World {
    world_with("", BUDGET)
}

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

fn admitted(w: &mut World, event: &SourceEvent) -> (EventId, BeadId) {
    let (event_id, chunks) = w.accept(event);
    assert_eq!(chunks.len(), 1);
    (event_id, BeadId(chunks[0].0))
}

fn say(w: &mut World, id: &str, minutes: u32, text: &str) -> BeadId {
    admitted(w, &said_in("acme", id, minutes, text)).1
}

/// Four statements about a supplier, of which one gives a reason and one
/// points at something it does not show.
fn supplier(w: &mut World) -> [BeadId; 4] {
    [
        say(w, "1", 0, "We dropped Acme because every order came late."),
        say(w, "2", 5, "Acme's invoice for March is paid."),
        say(w, "3", 10, "Drop them, for the reason above."),
        say(w, "4", 15, "The office plants need water."),
    ]
}

/// A model that answers each statement by the words in it: yes where it
/// holds one of `yes`, unsure where it holds one of `unsure`, and no
/// otherwise. It keeps every request it was sent.
struct Reads {
    yes: &'static [&'static str],
    unsure: &'static [&'static str],
    seen: Mutex<Vec<Value>>,
}

impl Reads {
    fn new(yes: &'static [&'static str], unsure: &'static [&'static str]) -> Self {
        Self {
            yes,
            unsure,
            seen: Mutex::new(Vec::new()),
        }
    }

    /// The texts shown in each call, sorted, for calls made at once end in
    /// any order.
    fn shown(&self) -> Vec<Vec<String>> {
        let mut calls: Vec<Vec<String>> = self
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|request| {
                let listed = request["statements"].as_array().unwrap();
                let mut texts: Vec<String> = listed
                    .iter()
                    .map(|s| s["text"].as_str().or(s["action"].as_str()).unwrap().into())
                    .collect();
                texts.sort();
                texts
            })
            .collect();
        calls.sort();
        calls
    }
}

impl std::fmt::Debug for Reads {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Reads")
    }
}

fn reply(answers: &[(&str, &str)]) -> Result<ModelResponse, TransportError> {
    let answers: Vec<Value> = answers
        .iter()
        .map(|(id, answer)| json!({"id": id, "answer": answer}))
        .collect();
    Ok(ModelResponse {
        text: json!({"answers": answers}).to_string(),
        usage: Usage {
            input_tokens: 100,
            output_tokens: 10,
            ..Usage::default()
        },
    })
}

impl ModelTransport for Reads {
    fn send(
        &self,
        _: &core_memory_core::model::BindingConfig,
        request: &ModelRequest,
        call: Option<core_memory_contract::CallId>,
    ) -> Result<ModelResponse, TransportError> {
        assert!(call.is_some(), "a call carries its receipt's ID");
        let user: Value = serde_json::from_str(&request.user).unwrap();
        let answers: Vec<(String, &str)> = user["statements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let words = s.to_string();
                let holds = |any: &[&str]| any.iter().any(|w| words.contains(w));
                let answer = if holds(self.unsure) {
                    "unsure"
                } else if holds(self.yes) {
                    "yes"
                } else {
                    "no"
                };
                (s["id"].as_str().unwrap().to_string(), answer)
            })
            .collect();
        self.seen.lock().unwrap().push(user);
        let answers: Vec<(&str, &str)> = answers.iter().map(|(i, a)| (i.as_str(), *a)).collect();
        reply(&answers)
    }
}

fn gives_a_reason() -> Reads {
    Reads::new(&["because"], &["reason above"])
}

fn asked(sql: &str) -> SelectRequest {
    SelectRequest {
        sql: sql.into(),
        scopes: None,
        search: None,
        max_chars: Some(1_000_000),
    }
}

fn try_select(
    w: &mut World,
    model: Option<&dyn ModelTransport>,
    sql: &str,
) -> Result<Selected, SelectError> {
    let query = SelectQuery::from_request(&asked(sql), &ScopeGrants::All)?;
    w.engine.select(&mut w.store, None, model, &query)
}

fn select(w: &mut World, model: &dyn ModelTransport, sql: &str) -> SelectAnswer {
    try_select(w, Some(model), sql)
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
        .answer
}

fn rows(w: &mut World, model: &dyn ModelTransport, sql: &str) -> Value {
    json!(select(w, model, sql).rows)
}

fn refused(w: &mut World, model: Option<&dyn ModelTransport>, sql: &str) -> SelectRefusal {
    match try_select(w, model, sql) {
        Err(SelectError::Refused(refusal)) => refusal,
        other => panic!("{sql} was not refused: {other:?}"),
    }
}

fn ask_as(
    w: &mut World,
    model: &dyn ModelTransport,
    question: &str,
    statements: &[BeadId],
    may: &ScopeGrants,
) -> Matched {
    let query = MatchQuery::from_request(
        &MatchRequest {
            question: question.into(),
            statements: statements.to_vec(),
            scopes: None,
        },
        may,
    )
    .unwrap();
    w.engine
        .match_statements(&mut w.store, Some(model), &query)
        .unwrap()
}

fn ask(
    w: &mut World,
    model: &dyn ModelTransport,
    question: &str,
    statements: &[BeadId],
) -> Matched {
    ask_as(w, model, question, statements, &ScopeGrants::All)
}

fn replies(answer: &MatchAnswer) -> Vec<Result<MatchReply, MatchUnread>> {
    answer
        .statements
        .iter()
        .map(|s| match (s.answer, s.unread) {
            (Some(answer), None) => Ok(answer),
            (None, Some(why)) => Err(why),
            other => panic!("one of the two is there: {other:?}"),
        })
        .collect()
}

const WHY: &str = "Does it say why a supplier was dropped?";

#[test]
fn a_question_keeps_the_statements_a_model_says_yes_of() {
    let mut w = world();
    let [late, ..] = supplier(&mut w);
    let model = gives_a_reason();
    let answer = select(
        &mut w,
        &model,
        &format!("SELECT statement_id FROM statements WHERE sem_match(statement_id, '{WHY}')"),
    );
    assert_eq!(json!(answer.rows), json!([[late]]));
    let [tally] = answer.matches.as_slice() else {
        panic!("one question, one tally: {:?}", answer.matches);
    };
    assert_eq!(
        json!(tally),
        json!({
            "statements": 4, "yes": 1, "no": 2, "unsure": 1, "reused": 0, "calls": 1,
            "input_tokens": 100, "output_tokens": 10
        })
    );
    // The question is asked as it was written, of each statement's text as
    // it is stored, with when it was said and by whom.
    let seen = model.seen.lock().unwrap().clone();
    assert_eq!(seen[0]["question"], WHY);
    let listed = seen[0]["statements"].as_array().unwrap();
    assert_eq!(listed.len(), 4);
    let first = listed
        .iter()
        .find(|s| s["text"] == "We dropped Acme because every order came late.")
        .unwrap();
    assert_eq!(first["role"], "user");
    assert_eq!(first["at"], "2026-10-26T12:00:00Z");

    // Unsure is neither yes nor no, so NOT keeps it out as well, and IS
    // NULL finds it.
    let query = |test: &str| {
        format!(
            "SELECT text FROM statements WHERE {}
              ORDER BY said_at",
            test.replace("ask", &format!("sem_match(statement_id, '{WHY}')"))
        )
    };
    assert_eq!(
        rows(&mut w, &model, &query("NOT ask")),
        json!([
            ["Acme's invoice for March is paid."],
            ["The office plants need water."]
        ])
    );
    assert_eq!(
        json!(select(&mut w, &model, &query("ask IS NULL")).rows),
        json!([["Drop them, for the reason above."]])
    );
    assert_eq!(
        rows(&mut w, &model, &query("ask IS NOT FALSE"))
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

/// The rest of a `WHERE` is applied first, whichever side of the question
/// it is written on, and each question is asked only of what the ones
/// before it left.
#[test]
fn a_question_is_asked_only_of_what_the_rest_of_the_where_leaves() {
    let mut w = world();
    supplier(&mut w);
    let model = gives_a_reason();
    let answer = select(
        &mut w,
        &model,
        &format!(
            "SELECT text FROM statements
              WHERE sem_match(statement_id, '{WHY}') AND text ILIKE '%acme%'"
        ),
    );
    assert_eq!(answer.rows.len(), 1);
    assert_eq!(
        model.shown(),
        [[
            "Acme's invoice for March is paid.",
            "We dropped Acme because every order came late."
        ]]
    );

    let model = Reads::new(&["Acme", "Drop"], &[]);
    let answer = select(
        &mut w,
        &model,
        "SELECT text FROM statements
          WHERE sem_match(statement_id, 'Is it about a supplier?')
            AND sem_match(statement_id, 'Does it name the supplier?')
            AND role = 'user'",
    );
    assert_eq!(answer.rows.len(), 3);
    let asked: Vec<u32> = answer.matches.iter().map(|m| m.statements).collect();
    assert_eq!(asked, [4, 3]);
}

/// What a question picks can be counted, grouped and joined, and a search
/// can say which statements it is asked of.
#[test]
fn what_a_question_picks_can_be_counted_and_joined() {
    let mut w = world();
    let [late, invoice, ..] = supplier(&mut w);
    let model = gives_a_reason();
    assert_eq!(
        rows(
            &mut w,
            &model,
            &format!(
                "WITH acme AS (SELECT statement_id FROM memory_search('acme')),
                      reasons AS (SELECT s.statement_id, s.said_at
                                    FROM statements AS s JOIN acme AS a USING (statement_id)
                                   WHERE sem_match(s.statement_id, '{WHY}'))
                 SELECT date_trunc('month', said_at), count(*) FROM reasons GROUP BY 1"
            )
        ),
        json!([["2026-10-01T00:00:00+00:00", 1]])
    );
    assert_eq!(model.shown()[0].len(), 2, "only what the search found");

    // A question of one of two joined statements, and of a row that names
    // the other beside it.
    assert_eq!(
        rows(
            &mut w,
            &model,
            &format!(
                "SELECT a.statement_id, b.statement_id
                   FROM statements AS a JOIN statements AS b ON b.said_at > a.said_at
                  WHERE b.text ILIKE '%invoice%' AND sem_match(a.statement_id, '{WHY}')"
            )
        ),
        json!([[late, invoice]])
    );
}

#[test]
fn the_same_question_asked_again_costs_nothing() {
    let mut w = world();
    let beads = supplier(&mut w);
    let model = gives_a_reason();
    let first = ask(&mut w, &model, WHY, &beads);
    assert_eq!(first.answer.tally.calls, 1);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 4);

    // Asked as a query asks it, with blanks around it, of one more.
    let more = say(&mut w, "5", 20, "Acme was dropped because of its prices.");
    let answer = select(
        &mut w,
        &model,
        &format!(
            "SELECT statement_id FROM statements
              WHERE sem_match(statement_id, '  {WHY} ') ORDER BY said_at"
        ),
    );
    assert_eq!(json!(answer.rows), json!([[beads[0]], [more]]));
    assert_eq!((answer.matches[0].reused, answer.matches[0].calls), (4, 1));
    let shown: Vec<usize> = model.shown().iter().map(Vec::len).collect();
    assert_eq!(shown, [1, 4], "only the new one the second time");

    let again = ask(&mut w, &model, WHY, &beads);
    assert_eq!(
        (again.answer.tally.reused, again.answer.tally.calls),
        (4, 0)
    );
    assert_eq!(replies(&again.answer), replies(&first.answer));

    // Another question, and another model, have not been asked.
    let other = ask(&mut w, &model, "Is it about plants?", &beads);
    assert_eq!(
        (other.answer.tally.reused, other.answer.tally.calls),
        (0, 1)
    );
    w.engine = engine_with(&config("", "stand-in-2", BUDGET), &w.clock);
    let renewed = ask(&mut w, &model, WHY, &beads);
    assert_eq!(
        (renewed.answer.tally.reused, renewed.answer.tally.calls),
        (0, 1)
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 13);
}

/// A question asked twice in one query is asked once.
#[test]
fn a_question_that_stands_twice_in_a_query_is_asked_once() {
    let mut w = world();
    let [late, ..] = supplier(&mut w);
    let model = gives_a_reason();
    let answer = select(
        &mut w,
        &model,
        &format!(
            "SELECT statement_id FROM statements WHERE sem_match(statement_id, '{WHY}')
             INTERSECT
             SELECT statement_id FROM statements
              WHERE sem_match(statement_id, '{WHY}') AND role = 'user'"
        ),
    );
    assert_eq!(json!(answer.rows), json!([[late]]));
    assert_eq!(model.shown().len(), 1);
    let calls: u32 = answer.matches.iter().map(|m| m.calls).sum();
    assert_eq!(calls, 1);
}

#[test]
fn a_question_is_refused_where_no_model_is_set_up_for_it() {
    let mut w = World::new();
    say(
        &mut w,
        "1",
        0,
        "We dropped Acme because every order came late.",
    );
    let refusal = refused(
        &mut w,
        None,
        &format!("SELECT text FROM statements WHERE sem_match(statement_id, '{WHY}')"),
    );
    assert_eq!(refusal.code(), "no_matcher");
    assert!(refusal.is_standing() && !refusal.is_passing() && !refusal.is_forbidden());
    // A query that asks none is answered as ever.
    let answer = try_select(&mut w, None, "SELECT count(*) FROM statements").unwrap();
    assert_eq!(json!(answer.answer.rows), json!([[1]]));
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        0
    );
}

/// A statement is shown only while its scope allows the model. One that is
/// not shown is counted, and is not a no.
#[test]
fn a_statement_is_shown_only_where_its_scope_allows_the_model() {
    let mut w = world();
    let ours = say(
        &mut w,
        "1",
        0,
        "We dropped Acme because every order came late.",
    );
    let theirs = admitted(
        &mut w,
        &said_in("other", "2", 5, "They dropped Bolt because it was dear."),
    )
    .1;
    let model = gives_a_reason();
    let sql = format!("SELECT statement_id FROM statements WHERE sem_match(statement_id, '{WHY}')");
    let answer = select(&mut w, &model, &sql);
    assert_eq!(json!(answer.rows), json!([[ours]]));
    assert_eq!(
        answer.matches[0].unread,
        [MatchUnreadCount {
            why: MatchUnread::NotAllowed,
            statements: 1
        }]
    );
    assert_eq!(
        model.shown(),
        [["We dropped Acme because every order came late."]]
    );

    // Where not one could be shown, no rows would look like a no.
    let refusal = refused(&mut w, Some(&model), &format!("{sql} AND scope = 'other'"));
    assert_eq!(refusal.code(), "match_not_allowed");
    assert!(refusal.is_standing());

    // What was answered stays an answer when the consent is taken back, as
    // a type does. Nothing further is sent.
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.revoke_destination('acme', '{DESTINATION}')"
        ))
        .unwrap();
    let after = ask(&mut w, &model, WHY, &[ours, theirs]);
    assert_eq!(
        replies(&after.answer),
        [Ok(MatchReply::Yes), Err(MatchUnread::NotAllowed)]
    );
    let after = ask(&mut w, &model, "Is it about plants?", &[ours]);
    assert_eq!(replies(&after.answer), [Err(MatchUnread::NotAllowed)]);
    assert_eq!(model.shown().len(), 1);
}

/// A caller learns nothing of a scope it may not recall from: not a
/// statement's answer, and not that it is stored.
#[test]
fn a_caller_asks_only_of_scopes_it_may_recall_from() {
    let mut w = world();
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.grant_destination('other', '{DESTINATION}')"
        ))
        .unwrap();
    let ours = say(
        &mut w,
        "1",
        0,
        "We dropped Acme because every order came late.",
    );
    let theirs = admitted(
        &mut w,
        &said_in("other", "2", 5, "They dropped Bolt because it was dear."),
    )
    .1;
    let unknown: BeadId =
        serde_json::from_value(json!("00000000-0000-4000-8000-000000000000")).unwrap();
    let model = gives_a_reason();
    let everyone = ask(&mut w, &model, WHY, &[theirs, ours]);
    assert_eq!(
        replies(&everyone.answer),
        [Ok(MatchReply::Yes), Ok(MatchReply::Yes)]
    );
    // Even an answer the engine has is not given.
    let may = ScopeGrants::Only(["acme".to_string()].into());
    let one = ask_as(&mut w, &model, WHY, &[theirs, unknown, ours, ours], &may);
    assert_eq!(
        one.answer
            .statements
            .iter()
            .map(|s| s.statement_id)
            .collect::<Vec<_>>(),
        [theirs, unknown, ours],
        "in the order they were named, one named twice once"
    );
    assert_eq!(
        replies(&one.answer),
        [
            Err(MatchUnread::NothingToRead),
            Err(MatchUnread::NothingToRead),
            Ok(MatchReply::Yes)
        ]
    );
    assert_eq!(model.shown().len(), 1);

    // The permit decides again: a caller's scopes bind it as well.
    let permit = {
        let matcher = w.engine.matcher().unwrap().clone();
        let asked = MatchAsked {
            asks: Asks::YesOrNo,
            question: "Is it about plants?",
            scopes: &may,
            destination: &matcher.destination,
            reader: &matcher.reader_ref,
        };
        w.store
            .permit_match(&MatchPermitRequest {
                asked,
                workspace: "w1",
                statements: &[theirs],
                sending: &|_| panic!("nothing is shown, so nothing is measured"),
                budget: None,
                at: w.clock.now(),
                until: w.clock.now(),
                request_id_header: None,
            })
            .unwrap()
    };
    assert!(matches!(permit, MatchPermit::NothingToAsk(withheld) if withheld.len() == 1));
}

#[test]
fn every_call_has_a_receipt_and_the_question_is_not_stored() {
    let mut w = world();
    let beads = supplier(&mut w);
    let model = gives_a_reason();
    ask(&mut w, &model, WHY, &beads);
    let row =
        w.db.connect()
            .query_one(
                "SELECT c.purpose, c.scope, c.destination, c.binding_id, c.request_id_header,
                    cardinality(c.bead_ids), cardinality(c.chunk_ids), c.bytes_sent,
                    c.held_until > c.permitted_at, r.result, r.input_tokens, r.output_tokens
               FROM core_memory.outbound_calls AS c
               JOIN core_memory.outbound_results AS r USING (call_id)",
                &[],
            )
            .unwrap();
    assert_eq!(row.get::<_, &str>(0), "match");
    assert_eq!(row.get::<_, Option<&str>>(1), None);
    assert_eq!(row.get::<_, &str>(2), DESTINATION);
    assert_eq!(row.get::<_, &str>(3), "asks");
    assert_eq!(row.get::<_, &str>(4), ID_HEADER);
    assert_eq!((row.get::<_, i32>(5), row.get::<_, i32>(6)), (4, 4));
    let bytes = w.count("SELECT sum(octet_length(text))::bigint FROM core_memory.chunk_text");
    assert_eq!(row.get::<_, i64>(7), bytes);
    assert!(row.get::<_, bool>(8));
    assert_eq!(row.get::<_, &str>(9), "accepted");
    assert_eq!(
        (row.get::<_, Option<i64>>(10), row.get::<_, Option<i64>>(11)),
        (Some(100), Some(10))
    );
    // Every row has a change number of its own, and none of any table
    // holds the question.
    assert_eq!(
        w.count(
            "SELECT count(DISTINCT seq) FROM (
                 SELECT seq FROM core_memory.match_reads
                 UNION ALL SELECT seq FROM core_memory.outbound_calls) AS t"
        ),
        5
    );
    let mut client = w.db.connect();
    let tables: Vec<String> = client
        .query(
            "SELECT c.relname::text FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind = 'r'",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect();
    assert!(tables.iter().any(|t| t == "match_reads"));
    for table in tables {
        let holds: i64 = client
            .query_one(
                &format!(
                    "SELECT count(*) FROM core_memory.{table} AS t
                      WHERE t::text LIKE '%supplier was dropped%'"
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(holds, 0, "{table}");
    }
}

/// The key of a question is the workspace's own, so what one workspace was
/// asked says nothing in another.
#[test]
fn a_question_has_another_key_in_another_workspace() {
    let mut w = world();
    w.store.create_workspace("w2").unwrap();
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.enroll_scope('elsewhere', 'w2');
             SELECT core_memory.grant_destination('elsewhere', '{DESTINATION}');"
        ))
        .unwrap();
    let here = say(
        &mut w,
        "1",
        0,
        "We dropped Acme because every order came late.",
    );
    let there = admitted(
        &mut w,
        &said_in(
            "elsewhere",
            "2",
            5,
            "They dropped Bolt because it was dear.",
        ),
    )
    .1;
    let model = gives_a_reason();
    let both = ask(&mut w, &model, WHY, &[here, there]);
    assert_eq!(
        replies(&both.answer),
        [Ok(MatchReply::Yes), Ok(MatchReply::Yes)]
    );
    // One call for each workspace: a receipt belongs to one.
    assert_eq!(both.answer.tally.calls, 2);
    assert_eq!(
        w.count("SELECT count(DISTINCT question_key) FROM core_memory.match_reads"),
        2
    );
    let again = ask(&mut w, &model, WHY, &[here, there]);
    assert_eq!(again.answer.tally.reused, 2);
}

/// A part of the statements would be an answer that looks whole, so more
/// than may be read are refused, with how many there are, and none is read.
#[test]
fn a_question_of_too_many_statements_is_refused_before_anything_is_sent() {
    let mut w = world_with("max_statements = 3", BUDGET);
    let beads = supplier(&mut w);
    let model = gives_a_reason();
    let sql = format!("SELECT text FROM statements WHERE sem_match(statement_id, '{WHY}')");
    let refusal = refused(&mut w, Some(&model), &sql);
    assert_eq!(refusal.code(), "too_many_statements");
    let said = refusal.to_string();
    assert!(said.contains("asked of 4 statements"), "{said}");
    assert!(said.contains("at most 3"), "{said}");
    let query = MatchQuery::from_request(
        &MatchRequest {
            question: WHY.into(),
            statements: beads.to_vec(),
            scopes: None,
        },
        &ScopeGrants::All,
    )
    .unwrap();
    assert!(matches!(
        w.engine.match_statements(&mut w.store, Some(&model), &query),
        Err(SelectError::Refused(refusal)) if refusal.code() == "too_many_statements"
    ));
    assert!(model.shown().is_empty());
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        0
    );
    // Narrowed, it is answered.
    let answer = select(&mut w, &model, &format!("{sql} AND text ILIKE '%acme%'"));
    assert_eq!(answer.rows.len(), 1);
    // A question no statement is left for costs nothing and finds nothing.
    let answer = select(&mut w, &model, &format!("{sql} AND text ILIKE '%nowhere%'"));
    assert_eq!((answer.rows.len(), answer.matches[0].statements), (0, 0));
}

#[test]
fn a_day_s_budget_bounds_what_may_be_asked() {
    let mut w = world_with(
        "batch_size = 2\nworkers = 1",
        "max_requests_per_day = 1\nmax_tokens_per_day = 10_000_000",
    );
    let beads = supplier(&mut w);
    let model = gives_a_reason();
    let first = ask(&mut w, &model, WHY, &beads);
    assert_eq!(first.answer.tally.calls, 1);
    assert_eq!(
        first.answer.tally.unread,
        [MatchUnreadCount {
            why: MatchUnread::OverBudget,
            statements: 2
        }]
    );
    assert_eq!(first.problems, ["over_budget"]);
    let refusal = refused(
        &mut w,
        Some(&model),
        "SELECT text FROM statements WHERE sem_match(statement_id, 'Is it about plants?')",
    );
    assert_eq!(refusal.code(), "match_over_budget");
    assert!(refusal.is_standing());
    // The next day's is a new one, and only what was not read is asked.
    w.clock.advance_millis(24 * 60 * 60 * 1000);
    let second = ask(&mut w, &model, WHY, &beads);
    assert_eq!(
        (second.answer.tally.reused, second.answer.tally.calls),
        (2, 1)
    );
    assert!(second.answer.tally.unread.is_empty());
}

fn erase(w: &World, event: EventId) {
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'owner')",
            &[&event.0],
        )
        .unwrap();
}

#[test]
fn what_was_answered_of_a_statement_goes_when_it_is_erased() {
    let mut w = world();
    let (event, gone) = admitted(
        &mut w,
        &said_in(
            "acme",
            "1",
            0,
            "We dropped Acme because every order came late.",
        ),
    );
    let kept = say(&mut w, "2", 5, "Acme's invoice for March is paid.");
    let model = gives_a_reason();
    ask(&mut w, &model, WHY, &[gone, kept]);
    ask(&mut w, &model, "Is it about plants?", &[gone, kept]);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 4);
    erase(&w, event);
    assert_eq!(
        w.count(&format!(
            "SELECT count(*) FROM core_memory.match_reads WHERE bead_id = '{gone}'"
        )),
        0
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 2);
    let after = ask(&mut w, &model, WHY, &[gone, kept]);
    assert_eq!(
        replies(&after.answer),
        [Err(MatchUnread::NothingToRead), Ok(MatchReply::No)]
    );

    // A whole scope erased in one statement takes its answers with it.
    w.store
        .erase_scope("acme", "user_request", "owner", None)
        .unwrap();
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 0);
}

/// A statement erased, or stopped, while the model reads it leaves no
/// answer behind. The caller is told what the model said of it: it was
/// stored when the question was asked, and its rows are read afterwards.
#[test]
fn nothing_is_stored_of_a_statement_that_went_while_it_was_read() {
    let mut w = world();
    let (event, gone) = admitted(
        &mut w,
        &said_in(
            "acme",
            "1",
            0,
            "We dropped Acme because every order came late.",
        ),
    );
    let kept = say(&mut w, "2", 5, "Bolt was dropped because it was dear.");
    let admin = Mutex::new(w.db.connect());
    let model = FnTransport(|request: &ModelRequest| {
        admin
            .lock()
            .unwrap()
            .execute(
                "SELECT core_memory.erase_event($1, 'user_request', 'owner')",
                &[&event.0],
            )
            .unwrap();
        let user: Value = serde_json::from_str(&request.user).unwrap();
        assert_eq!(user["statements"].as_array().unwrap().len(), 2);
        reply(&[("S1", "yes"), ("S2", "yes")])
    });
    let answer = select(
        &mut w,
        &model,
        &format!("SELECT statement_id FROM statements WHERE sem_match(statement_id, '{WHY}')"),
    );
    assert_eq!(json!(answer.rows), json!([[kept]]), "{gone} is not a row");
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.match_reads"),
        1,
        "an answer about {gone} was stored"
    );
}

/// How a call ended is recorded once, and an answer is stored only for a
/// statement its receipt names.
#[test]
fn an_answer_is_stored_once_and_only_for_what_the_receipt_names() {
    let mut w = world();
    let beads = supplier(&mut w);
    let matcher = w.engine.matcher().unwrap().clone();
    let asked = MatchAsked {
        asks: Asks::YesOrNo,
        question: WHY,
        scopes: &ScopeGrants::All,
        destination: &matcher.destination,
        reader: &matcher.reader_ref,
    };
    let at = w.clock.now();
    let permit = |store: &mut PostgresStore, statements: &[BeadId]| {
        let permit = store
            .permit_match(&MatchPermitRequest {
                asked,
                workspace: "w1",
                statements,
                sending: &|shown| core_memory_core::store::Sending {
                    bytes: shown.len() as u64,
                    reserved_tokens: 1,
                },
                budget: None,
                at,
                until: at,
                request_id_header: None,
            })
            .unwrap();
        match permit {
            MatchPermit::Granted { call_id, .. } => call_id,
            other => panic!("not granted: {other:?}"),
        }
    };
    let call_id = permit(&mut w.store, &beads[..2]);
    let all = |reply: MatchReply| -> Vec<(BeadId, Answered)> {
        beads
            .iter()
            .map(|bead| (*bead, Answered::Said(reply)))
            .collect()
    };
    let answers = all(MatchReply::Yes);
    let finish = MatchFinish {
        asked,
        workspace: "w1",
        call_id,
        result: core_memory_core::store::CallResult::Accepted,
        usage: None,
        answers: &answers,
        at,
    };
    let mut finished = |finish: &MatchFinish<'_>| {
        let mut stored = w.store.finish_match(finish).unwrap();
        stored.sort_by_key(|(bead, _)| *bead);
        stored
    };
    let mut both = answers[..2].to_vec();
    both.sort_by_key(|(bead, _)| *bead);
    assert_eq!(finished(&finish), both);
    // Told again, as after an answer that was lost on its way back.
    assert_eq!(finished(&finish), both);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 2);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_results"),
        1
    );
    // Two callers ask the same at once. The first answer stored is the one
    // that is kept.
    let second = permit(&mut w.store, &beads[..3]);
    let no = all(MatchReply::No)[..3].to_vec();
    let late = MatchFinish {
        call_id: second,
        answers: &no,
        ..finish
    };
    // It is told what is kept, and not what it said itself.
    let mut kept = vec![answers[0], answers[1], no[2]];
    kept.sort_by_key(|(bead, _)| *bead);
    let mut stored = w.store.finish_match(&late).unwrap();
    stored.sort_by_key(|(bead, _)| *bead);
    assert_eq!(stored, kept);
    let model = gives_a_reason();
    let kept = ask(&mut w, &model, WHY, &beads[..3]);
    assert_eq!(
        replies(&kept.answer),
        [Ok(MatchReply::Yes), Ok(MatchReply::Yes), Ok(MatchReply::No)]
    );
}

/// One statement a model will not read does not keep the others from being
/// read.
#[test]
fn a_statement_the_model_refuses_is_the_only_one_unread() {
    let mut w = world();
    let mut beads = Vec::new();
    for n in 0..16u32 {
        let text = if n == 11 {
            "A thing the model will not read.".to_string()
        } else {
            format!("Bolt was dropped because of reason {n}.")
        };
        beads.push(say(&mut w, &n.to_string(), n, &text));
    }
    let calls = AtomicUsize::new(0);
    let model = FnTransport(|request: &ModelRequest| {
        calls.fetch_add(1, Ordering::SeqCst);
        if request.user.contains("will not read") {
            return Err(TransportError::Refused {
                message: "refused".into(),
            });
        }
        let user: Value = serde_json::from_str(&request.user).unwrap();
        let ids: Vec<(&str, &str)> = user["statements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["id"].as_str().unwrap(), "yes"))
            .collect();
        reply(&ids)
    });
    let matched = ask(&mut w, &model, WHY, &beads);
    let tally = &matched.answer.tally;
    assert_eq!((tally.yes, tally.unread_in_all()), (15, 1));
    assert_eq!(
        matched.answer.statements[11].unread,
        Some(MatchUnread::ModelRefused)
    );
    // Sixteen, two eights, two fours, two twos and two single ones.
    assert_eq!(tally.calls, 9);
    assert_eq!(calls.load(Ordering::SeqCst), 9);

    // Where it will read none, it is not cut without end.
    let refuses = FnTransport(|_: &ModelRequest| {
        Err::<ModelResponse, _>(TransportError::Refused {
            message: "refused".into(),
        })
    });
    let matched = ask(&mut w, &refuses, "Is it about plants?", &beads);
    assert_eq!(matched.answer.tally.unread_in_all(), 16);
    assert!(
        matched.answer.tally.calls <= 25,
        "{:?}",
        matched.answer.tally
    );
}

/// Where no call gets through, the rest are not made: the caller waits.
#[test]
fn a_model_that_does_not_answer_is_not_asked_on_and_on() {
    let mut w = world_with("batch_size = 1\nworkers = 2", BUDGET);
    let beads = supplier(&mut w);
    let down = ScriptedTransport::new(vec![
        Err(TransportError::Transient {
            message: "busy".into(),
            retry_after_ms: None,
        }),
        Err(TransportError::Transient {
            message: "busy".into(),
            retry_after_ms: None,
        }),
    ]);
    let sql = format!("SELECT text FROM statements WHERE sem_match(statement_id, '{WHY}')");
    let refusal = refused(&mut w, Some(&down), &sql);
    assert_eq!(refusal.code(), "match_unavailable");
    assert!(refusal.is_passing());
    assert_eq!(down.requests().len(), 2);
    // How each call that was made ended is recorded all the same.
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_results"),
        2
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 0);
    // A fault of the setup says which, for whoever mends it: here nothing
    // was sent, and no key was turned down.
    let untrusted = FnTransport(|_: &ModelRequest| {
        Err(TransportError::Untrusted {
            message: "UnknownIssuer".into(),
        })
    });
    let refusal = refused(&mut w, Some(&untrusted), &sql);
    assert_eq!(refusal.code(), "match_misconfigured");
    assert!(refusal.is_standing());
    assert!(
        refusal.to_string().contains("(endpoint_untrusted)"),
        "{refusal}"
    );

    // With some read, the rest are counted, and the rows are those a model
    // said yes of.
    let half = ScriptedTransport::new(vec![
        reply(&[("S1", "yes")]),
        Err(TransportError::Permanent {
            message: "no such model".into(),
        }),
        reply(&[("S1", "yes")]),
        reply(&[("S2", "yes")]),
    ]);
    let selected = try_select(&mut w, Some(&half), &sql).unwrap();
    assert_eq!(selected.answer.rows.len(), 2);
    let tally = &selected.answer.matches[0];
    assert_eq!((tally.yes, tally.unread_in_all(), tally.calls), (2, 2, 4));
    let mut why: Vec<MatchUnread> = tally.unread.iter().map(|u| u.why).collect();
    why.sort();
    assert_eq!(
        why,
        [MatchUnread::ReplyInvalid, MatchUnread::ModelMisconfigured]
    );
    assert!(selected.problems.contains(&"reply_invalid"));

    // Asked again, only what was not read is.
    let model = gives_a_reason();
    let again = ask(&mut w, &model, WHY, &beads);
    assert_eq!(
        (again.answer.tally.reused, again.answer.tally.calls),
        (2, 2)
    );
    assert_eq!(again.answer.tally.unread_in_all(), 0);
}

/// A tool call is shown as what a model wrote about it, never as its stored
/// text. Until one has, there is nothing to show.
#[test]
fn a_tool_call_is_read_as_what_a_model_wrote_about_it() {
    let both = config("", "stand-in-1", BUDGET).replace(
        "[matcher]",
        "[tool_reader]\nbinding = \"asks\"\n\n[matcher]",
    );
    let mut w = World::with_config(&both);
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.grant_destination('acme', '{DESTINATION}')"
        ))
        .unwrap();
    let (event, _) = w.accept(&tool_call(
        "call-1",
        "search",
        json!({"q": "secret stored text"}),
        "Found three reports.",
        None,
    ));
    let model = Reads::new(&["quarterly"], &[]);
    let sql = "SELECT kind FROM statements
                WHERE sem_match(statement_id, 'Does it look for reports?')";
    let refusal = refused(&mut w, Some(&model), sql);
    assert_eq!(refusal.code(), "match_nothing_to_read");
    assert!(!refusal.is_standing() && !refusal.is_passing());
    let reader = ScriptedTransport::new(vec![Ok(ModelResponse {
        text: json!({
            "action": "Searched for quarterly reports",
            "outcome": "Three were found",
            "status": "succeeded"
        })
        .to_string(),
        usage: Usage::default(),
    })]);
    w.engine.read_tool_once(&mut w.store, &reader).unwrap();
    assert_eq!(rows(&mut w, &model, sql), json!([["tool"]]));
    let seen = model.seen.lock().unwrap().clone();
    let call = &seen[0]["statements"][0];
    assert_eq!(call["action"], "Searched for quarterly reports");
    assert_eq!(call["outcome"], "Three were found");
    assert!(!seen[0].to_string().contains("secret stored text"));
    // The receipt names the call, and no chunk: none of its text was sent.
    let row =
        w.db.connect()
            .query_one(
                "SELECT bead_ids, cardinality(chunk_ids) FROM core_memory.outbound_calls
              WHERE purpose = 'match'",
                &[],
            )
            .unwrap();
    assert_eq!(row.get::<_, Vec<uuid::Uuid>>(0), [event.0]);
    assert_eq!(row.get::<_, i32>(1), 0);
}

#[test]
fn a_question_is_asked_of_a_statement_s_id_and_of_nothing_else() {
    let mut w = world();
    supplier(&mut w);
    let model = gives_a_reason();
    for of in ["text", "said_at", "'yes'", "count(*)"] {
        let refusal = refused(
            &mut w,
            Some(&model),
            &format!("SELECT text FROM statements WHERE sem_match({of}, '{WHY}')"),
        );
        assert!(
            ["bad_match", "sql_refused"].contains(&refusal.code()),
            "{of}: {refusal:?}"
        );
    }
    // An ID that is not there is not asked about, and matches nothing.
    assert_eq!(
        rows(
            &mut w,
            &model,
            &format!(
                "SELECT count(*) FROM statements AS s LEFT JOIN links AS l
                     ON l.statement_id = s.statement_id
                  WHERE sem_match(l.other_id, '{WHY}')"
            )
        ),
        json!([[0]])
    );
    // An ID a query makes up is no statement, and is not one that was read.
    let refusal = refused(
        &mut w,
        Some(&model),
        &format!(
            "SELECT 1 FROM (SELECT '00000000-0000-4000-8000-000000000000'::uuid AS id) AS t
              WHERE sem_match(t.id, '{WHY}')"
        ),
    );
    assert_eq!(refusal.code(), "match_nothing_to_read");
    assert!(model.shown().is_empty());
}

/// What a model answered picks rows and is nothing else: no type, link or
/// standing is taken from it, and a recall is the same with it as without.
#[test]
fn an_answer_is_no_fact_about_a_statement() {
    let mut w = world();
    let beads = supplier(&mut w);
    let recalled = |w: &mut World| {
        let request: RecallRequest = serde_json::from_value(json!({"query": "acme"})).unwrap();
        let query = RecallQuery::from_request(&request, &ScopeGrants::All).unwrap();
        serde_json::to_value(w.engine.recall(&mut w.store, None, query).unwrap()).unwrap()
    };
    let everything = "SELECT * FROM statements ORDER BY statement_id";
    let model = gives_a_reason();
    let (recall, stated) = (recalled(&mut w), rows(&mut w, &model, everything));
    ask(&mut w, &model, WHY, &beads);
    assert_eq!(recalled(&mut w), recall);
    assert_eq!(rows(&mut w, &model, everything), stated);
    for table in ["chunk_reads", "edges", "verdicts", "work"] {
        assert_eq!(
            w.count(&format!("SELECT count(*) FROM core_memory.{table}")),
            0,
            "{table}"
        );
    }
}

/// The engine's role stores an answer and reads it. It cannot change or
/// delete one, and neither can an owner by hand.
#[test]
fn an_answer_is_stored_by_the_engine_s_role_and_never_changed() {
    let mut w = world();
    let beads = supplier(&mut w);
    let mut role = TestRole::new(&w.db, "match_engine");
    role.grant("GRANT core_memory_engine TO {role}");
    w.store = PostgresStore::new(&ConnectConfig::new(role.url.clone())).unwrap();
    let model = gives_a_reason();
    let first = ask(&mut w, &model, WHY, &beads);
    assert_eq!(first.answer.tally.yes, 1);
    assert_eq!(ask(&mut w, &model, WHY, &beads).answer.tally.reused, 4);
    for sql in [
        "UPDATE core_memory.match_reads SET answer = 'no'",
        "DELETE FROM core_memory.match_reads",
        "TRUNCATE core_memory.match_reads",
    ] {
        assert!(
            postgres::Client::connect(&role.url, postgres::NoTls)
                .unwrap()
                .batch_execute(sql)
                .is_err(),
            "{sql}"
        );
        assert!(w.db.connect().batch_execute(sql).is_err(), "{sql}");
    }
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 4);
    // Closed before its role is dropped.
    w.store = w.db.store();
}

/// Two callers ask the same at once and the model tells them different
/// things. Both get the answer that is stored, which is the one the next
/// page of either gets.
#[test]
fn callers_who_ask_at_once_get_one_answer() {
    let mut w = world();
    let beads = supplier(&mut w);
    let other = engine_with(&config("", "stand-in-1", BUDGET), &w.clock);
    let others = Mutex::new(w.db.store());
    let model = FnTransport(|_: &ModelRequest| {
        // While this call is under way, another caller asks and is told no.
        let no = FnTransport(|_: &ModelRequest| reply(&[("S1", "no")]));
        let query = MatchQuery::from_request(
            &MatchRequest {
                question: WHY.into(),
                statements: vec![beads[0]],
                scopes: None,
            },
            &ScopeGrants::All,
        )
        .unwrap();
        let theirs = other
            .match_statements(&mut *others.lock().unwrap(), Some(&no), &query)
            .unwrap();
        assert_eq!(replies(&theirs.answer), [Ok(MatchReply::No)]);
        reply(&[("S1", "yes")])
    });
    let mine = ask(&mut w, &model, WHY, &beads[..1]);
    assert_eq!(replies(&mine.answer), [Ok(MatchReply::No)]);
    assert_eq!((mine.answer.tally.calls, mine.answer.tally.no), (1, 1));
}

/// Several calls are made at once, and none holds a store connection.
#[test]
fn calls_are_made_at_once() {
    let mut w = world_with("batch_size = 1\nworkers = 4", BUDGET);
    let beads = supplier(&mut w);
    let together = Arc::new(std::sync::Barrier::new(4));
    let model = {
        let together = Arc::clone(&together);
        FnTransport(move |_: &ModelRequest| {
            // Passed only by four calls that are under way together.
            together.wait();
            reply(&[("S1", "no")])
        })
    };
    let matched = ask(&mut w, &model, WHY, &beads);
    assert_eq!(
        (matched.answer.tally.calls, matched.answer.tally.no),
        (4, 4)
    );
}

/// A model that answers each statement with what `finds` gives for its
/// text, and counts the calls it is sent.
struct Quotes {
    finds: fn(&str) -> Value,
    calls: AtomicUsize,
}

impl Quotes {
    fn new(finds: fn(&str) -> Value) -> Self {
        Self {
            finds,
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl std::fmt::Debug for Quotes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Quotes")
    }
}

impl ModelTransport for Quotes {
    fn send(
        &self,
        _: &core_memory_core::model::BindingConfig,
        request: &ModelRequest,
        call: Option<core_memory_contract::CallId>,
    ) -> Result<ModelResponse, TransportError> {
        assert!(call.is_some(), "a call carries its receipt's ID");
        self.calls.fetch_add(1, Ordering::SeqCst);
        let user: Value = serde_json::from_str(&request.user).unwrap();
        let answers: Vec<Value> = user["statements"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| {
                let words = (self.finds)(s["text"].as_str().unwrap());
                json!({"id": s["id"], "tells": !words.is_null(), "words": words})
            })
            .collect();
        Ok(ModelResponse {
            text: json!({"answers": answers}).to_string(),
            usage: Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Usage::default()
            },
        })
    }
}

const WHO: &str = "Which supplier is it about?";

/// Four statements, of which three name a supplier.
fn orders(w: &mut World) -> [BeadId; 4] {
    [
        say(w, "1", 0, "Größe geprüft – 12 Stühle bei Müller bestellt."),
        say(w, "2", 5, "Weber's invoice is paid."),
        say(w, "3", 10, "Two more tables from Müller, please."),
        say(w, "4", 15, "The office plants need water."),
    ]
}

/// The supplier a statement names.
fn names() -> Quotes {
    Quotes::new(|text| {
        ["Müller", "Weber"]
            .into_iter()
            .find(|name| text.contains(name))
            .map_or(Value::Null, |name| json!(name))
    })
}

/// Each row has the words of its own statement, wherever in it they stand,
/// and the answer says of how many there are none. Asked again, the same
/// words come back without a call, and nowhere are they stored but in the
/// statement.
#[test]
fn words_are_read_from_the_statement_that_holds_them() {
    let mut w = world();
    orders(&mut w);
    let model = names();
    let sql = format!(
        "SELECT sem_extract(statement_id, '{WHO}') AS supplier, length(text) FROM statements
          ORDER BY said_at"
    );
    let first = select(&mut w, &model, &sql);
    assert_eq!(first.columns, ["supplier", "length"]);
    let words = json!([["Müller", 46], ["Weber", 24], ["Müller", 36], [null, 29]]);
    assert_eq!(json!(first.rows), words);
    assert!(first.matches.is_empty());
    let [tally] = first.extracts.as_slice() else {
        panic!("one question: {:?}", first.extracts);
    };
    assert_eq!((tally.statements, tally.found, tally.none), (4, 3, 1));
    assert_eq!((tally.reused, tally.calls), (0, 1));
    assert_eq!((tally.input_tokens, tally.output_tokens), (100, 10));

    let again = select(&mut w, &model, &sql);
    assert_eq!(json!(again.rows), words);
    let tally = &again.extracts[0];
    assert_eq!((tally.found, tally.none, tally.reused), (3, 1, 4));
    assert_eq!((tally.calls, model.calls()), (0, 1));

    let stored: Vec<String> =
        w.db.connect()
            .query("SELECT t::text FROM core_memory.match_reads AS t", &[])
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
    assert_eq!(stored.len(), 4);
    for row in &stored {
        assert!(!row.contains("ller") && !row.contains("Weber"), "{row}");
    }
    let purpose = "SELECT count(*) FROM core_memory.outbound_calls WHERE purpose = 'match'";
    assert_eq!(w.count(purpose), 1);
}

/// What a query does with a column of its own, it does with the words of a
/// question.
#[test]
fn words_can_be_grouped_sorted_filtered_and_changed() {
    let mut w = world();
    orders(&mut w);
    let model = names();
    let who = format!("sem_extract(statement_id, '{WHO}')");
    for (sql, gives) in [
        (
            format!("SELECT {who} AS s, count(*) FROM statements GROUP BY 1 ORDER BY 2 DESC, 1"),
            json!([["Müller", 2], ["Weber", 1], [null, 1]]),
        ),
        (
            format!("SELECT {who} AS s, count(*) FROM statements GROUP BY s ORDER BY s"),
            json!([["Müller", 2], ["Weber", 1], [null, 1]]),
        ),
        (
            format!(
                "WITH t AS (SELECT {who} AS s, said_at FROM statements)
                 SELECT s, max(said_at)::date FROM t WHERE s IS NOT NULL GROUP BY s
                  HAVING count(*) > 1"
            ),
            json!([["Müller", "2026-10-26"]]),
        ),
        (
            format!("SELECT DISTINCT upper({who}) FROM statements WHERE {who} ILIKE 'web%'"),
            json!([["WEBER"]]),
        ),
        (
            format!("SELECT count(*) FROM statements WHERE {who} = 'Müller'"),
            json!([[2]]),
        ),
        (
            format!("SELECT sem_extract FROM (SELECT {who} FROM statements) t ORDER BY 1 LIMIT 1"),
            json!([["Müller"]]),
        ),
        (
            format!("SELECT count({who}), string_agg({who}, '+' ORDER BY said_at) FROM statements"),
            json!([[3, "Müller+Weber+Müller"]]),
        ),
    ] {
        assert_eq!(rows(&mut w, &model, &sql), gives, "{sql}");
    }
    assert_eq!(model.calls(), 1, "the question is one, however it is used");
}

/// A question in the list is asked only of the rows that are left, and one
/// answered by yes or no in the list is a column like another.
#[test]
fn a_question_in_the_list_is_asked_only_of_the_rows_that_are_left() {
    let mut w = world();
    supplier(&mut w);
    let model = gives_a_reason();
    let answer = select(
        &mut w,
        &model,
        &format!(
            "SELECT left(text, 7), sem_match(statement_id, '{WHY}') FROM statements
              WHERE text ILIKE '%drop%' ORDER BY said_at"
        ),
    );
    assert_eq!(answer.columns, ["left", "sem_match"]);
    assert_eq!(
        json!(answer.rows),
        json!([["We drop", true], ["Drop th", null]])
    );
    assert_eq!(
        model.shown(),
        [[
            "Drop them, for the reason above.",
            "We dropped Acme because every order came late."
        ]]
    );
    assert_eq!((answer.matches[0].yes, answer.matches[0].unsure), (1, 1));

    // In a query of both kinds the words are asked for only where the
    // answer was yes, and the two take nothing from each other.
    let both = FnTransport(|request: &ModelRequest| {
        let user: Value = serde_json::from_str(&request.user).unwrap();
        let shown = user["statements"].as_array().unwrap().clone();
        let words = request.system.contains("\"words\"");
        assert_eq!(shown.len(), if words { 1 } else { 4 });
        let answers: Vec<Value> = shown
            .iter()
            .map(|s| match words {
                true => json!({"id": s["id"], "tells": true, "words": "every order came late"}),
                false => {
                    let says = s["text"].as_str().unwrap().contains("because");
                    json!({"id": s["id"], "answer": if says { "yes" } else { "no" }})
                }
            })
            .collect();
        Ok(ModelResponse {
            text: json!({"answers": answers}).to_string(),
            usage: Usage::default(),
        })
    });
    let question = "Why was the supplier dropped?";
    let answer = select(
        &mut w,
        &both,
        &format!(
            "SELECT sem_extract(statement_id, '{question}') AS why FROM statements
              WHERE sem_match(statement_id, '{question}')"
        ),
    );
    assert_eq!(json!(answer.rows), json!([["every order came late"]]));
    assert_eq!((answer.matches.len(), answer.extracts.len()), (1, 1));
}

/// A model that makes words up has not read the statement: null is not
/// taken for its having no answer, nothing is stored, and it can be asked
/// again.
#[test]
fn words_that_are_not_in_the_statement_are_no_answer() {
    let mut w = world();
    orders(&mut w);
    let model = Quotes::new(|text| {
        if text.contains("Weber") {
            json!("Weber")
        } else {
            json!("Muller GmbH")
        }
    });
    let sql = format!("SELECT sem_extract(statement_id, '{WHO}') FROM statements ORDER BY said_at");
    let read = try_select(&mut w, Some(&model), &sql).unwrap();
    assert_eq!(
        json!(read.answer.rows),
        json!([[null], ["Weber"], [null], [null]])
    );
    assert_eq!(read.problems, ["quote_not_found"]);
    let tally = &read.answer.extracts[0];
    assert_eq!((tally.found, tally.none), (1, 0));
    assert_eq!(
        tally.unread,
        [MatchUnreadCount {
            why: MatchUnread::ReplyInvalid,
            statements: 3
        }]
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 1);
    let again = select(&mut w, &names(), &sql);
    assert_eq!((again.extracts[0].found, again.extracts[0].reused), (3, 1));

    // Where none was read there is no answer to give.
    let refusal = refused(
        &mut w,
        Some(&Quotes::new(|_| json!("not there"))),
        "SELECT sem_extract(statement_id, 'Who paid?') FROM statements",
    );
    assert_eq!(refusal.code(), "match_unavailable");
    assert!(refusal.is_passing());
}

/// Words are a source's. What a model wrote of a tool call has none, and
/// is not sent to be asked for them.
#[test]
fn a_tool_call_has_no_words_to_give() {
    let mut w = world();
    let (event, _) = w.accept(&tool_call(
        "call-1",
        "search",
        json!({"q": "chairs"}),
        "Müller has twelve.",
        None,
    ));
    let sql = format!("SELECT kind, sem_extract(statement_id, '{WHO}') FROM statements ORDER BY 1");
    let refusal = refused(&mut w, Some(&names()), &sql);
    assert_eq!(refusal.code(), "match_nothing_to_read");
    assert!(refusal.to_string().contains("kind = 'chunk'"), "{refusal}");
    say(&mut w, "1", 0, "Weber's invoice is paid.");
    let model = names();
    let answer = select(&mut w, &model, &sql);
    assert_eq!(
        json!(answer.rows),
        json!([["chunk", "Weber"], ["tool", null]])
    );
    assert_eq!(
        answer.extracts[0].unread,
        [MatchUnreadCount {
            why: MatchUnread::NothingToRead,
            statements: 1
        }]
    );
    assert_eq!(
        w.count(&format!(
            "SELECT count(*) FROM core_memory.outbound_calls
              WHERE '{}' = ANY (bead_ids)",
            event.0
        )),
        0
    );
}

/// What a statement said goes with it, and so does where in it something
/// stood.
#[test]
fn words_go_with_the_statement_that_held_them() {
    let mut w = world();
    let (event, _) = admitted(&mut w, &said_in("acme", "1", 0, "Weber's invoice is paid."));
    say(&mut w, "2", 5, "Two more tables from Müller, please.");
    let model = names();
    let sql = format!("SELECT sem_extract(statement_id, '{WHO}') FROM statements ORDER BY said_at");
    assert_eq!(rows(&mut w, &model, &sql), json!([["Weber"], ["Müller"]]));
    erase(&w, event);
    assert_eq!(rows(&mut w, &model, &sql), json!([["Müller"]]));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 1);

    // One that goes while a model reads it is in no row.
    let (event, _) = admitted(&mut w, &said_in("acme", "3", 9, "Weber called."));
    let admin = Mutex::new(w.db.connect());
    let model = FnTransport(|request: &ModelRequest| {
        admin
            .lock()
            .unwrap()
            .execute(
                "SELECT core_memory.erase_event($1, 'user_request', 'owner')",
                &[&event.0],
            )
            .unwrap();
        let user: Value = serde_json::from_str(&request.user).unwrap();
        assert_eq!(user["statements"].as_array().unwrap().len(), 1);
        Ok(ModelResponse {
            text: json!({"answers": [{"id": "S1", "tells": true, "words": "Weber"}]}).to_string(),
            usage: Usage::default(),
        })
    });
    assert_eq!(rows(&mut w, &model, &sql), json!([["Müller"]]));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.match_reads"), 1);
}

/// What is wrong with a query is said before a model reads anything for it.
#[test]
fn a_query_that_would_not_run_asks_nothing() {
    let mut w = world();
    orders(&mut w);
    let model = names();
    let who = format!("sem_extract(statement_id, '{WHO}')");
    for sql in [
        format!("SELECT {who}, count(*) FROM statements"),
        format!("SELECT {who}, colour FROM statements"),
        format!("SELECT {who} + 1 FROM statements"),
        format!("SELECT type FROM statements WHERE {who}"),
        format!("SELECT {who} AS s FROM statements GROUP BY type"),
        format!("WITH t AS (SELECT {who} AS s FROM statements) SELECT s, colour FROM t"),
    ] {
        let refusal = refused(&mut w, Some(&model), &sql);
        assert_eq!(refusal.code(), "sql_refused", "{sql}: {refusal}");
    }
    assert_eq!(model.calls(), 0);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        0
    );
}

/// The place of words is stored with words and with nothing else.
#[test]
fn the_database_holds_a_place_for_words_and_for_nothing_else() {
    let mut w = world();
    orders(&mut w);
    let model = names();
    select(
        &mut w,
        &model,
        &format!("SELECT sem_extract(statement_id, '{WHO}') FROM statements"),
    );
    let columns: Vec<String> =
        w.db.connect()
            .query(
                "SELECT quote_ident(attname) FROM pg_catalog.pg_attribute
                  WHERE attrelid = 'core_memory.match_reads'::regclass AND attnum > 0
                    AND NOT attisdropped AND attname NOT IN ('answer', 'byte_start', 'byte_end',
                                                             'question_key', 'seq')
                  ORDER BY attnum",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
    let columns = columns.join(", ");
    for (answer, start, end) in [
        ("words", "NULL", "NULL"),
        ("words", "0", "NULL"),
        ("words", "3", "3"),
        ("words", "-1", "3"),
        ("none", "0", "3"),
        ("yes", "0", "3"),
        ("perhaps", "NULL", "NULL"),
    ] {
        let refused =
            w.db.connect()
                .batch_execute(&format!(
                    "INSERT INTO core_memory.match_reads
                     ({columns}, question_key, seq, answer, byte_start, byte_end)
                 SELECT {columns}, sha256('another'), seq + 1000, '{answer}', {start}, {end}
                   FROM core_memory.match_reads LIMIT 1"
                ))
                .unwrap_err();
        let refused = refused.as_db_error().unwrap();
        assert_eq!(
            refused.code().code(),
            "23514",
            "{answer} {start} {end}: {refused}"
        );
    }
}
