//! Judging how beads relate, against PostgreSQL and a stand-in judge: what
//! a judge is shown, consent bead by bead, verdicts for every pair, chains,
//! groups, name links, the second read, repair, retries and erasure.

#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

mod common;

use std::sync::Mutex;
use std::time::SystemTime;

use common::{CONFIG, World, behind_a_migration, kind_of};
use core_memory_contract::{
    BeadId, EventId, ObjectRef, RECALL_MAX_LINKED, RecallAnswer, RecallMatch, RecallMeaning,
    RecallVia, RecalledBead, SourceEvent,
};
use core_memory_core::judge::Fault;
use core_memory_core::model::{
    FnTransport, ModelRequest, ModelResponse, ModelTransport, Reported, ScriptedTransport,
    TransportError, Usage,
};
use core_memory_core::store::{
    Change, JudgeClaim, JudgePermit, JudgePermitRequest, JudgeWork, Purpose, Sending, Store,
    WindowOf, Withheld,
};
use core_memory_core::{
    Clock, JudgeReport, JudgeRound, MeaningLeg, RecallQuery, ScopeGrants, Search,
};
use core_memory_store_postgres::testing::{STANDING_AFTER_SQL, TestRole};
use core_memory_store_postgres::{ConnectConfig, PostgresStore, QueuedReads};
use serde_json::{Value, json};

const DESTINATION: &str = "judge.test:8080";

fn judge_config(judge: &str, extra: &str) -> String {
    // A check is made as soon as its arrow is held, and is shown nothing
    // that followed, unless a test sets otherwise: most tests are of
    // something else.
    let mut settings = String::new();
    for (name, value) in [("check_after_ms", 0), ("max_check_later_beads", 0)] {
        if !judge.contains(name) {
            settings.push_str(&format!("{name} = {value}\n"));
        }
    }
    format!(
        r#"{CONFIG}
[judge]
binding = "careful"
debounce_ms = 0
max_attempts = 3
retry_backoff_ms = 1000
{settings}{judge}

[[binding]]
id = "careful"
provider = "stand-in"
endpoint = "http://Judge.Test:8080/v1"
model = "stand-in-1"
max_output_tokens = 2000
{extra}
"#
    )
}

/// A world whose engine judges, with the judge's destination granted to
/// scope `acme`. Labels are written at once unless a test turns the second
/// read on.
fn judging(judge: &str) -> World {
    let judge = if judge.contains("second_read") {
        judge.to_string()
    } else {
        format!("second_read = false\n{judge}")
    };
    let w = World::with_config(&judge_config(&judge, ""));
    allow(&w, "acme");
    w
}

fn allow(w: &World, scope: &str) {
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.grant_destination('{scope}', '{DESTINATION}')"
        ))
        .unwrap();
}

/// A message written `minutes` after noon, whenever it is admitted.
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
        "media_type": "text/plain",
        "content": {"text": text},
        "parser_contract_version": "slack-export/1"
    }))
    .unwrap()
}

fn said(id: &str, minutes: u32, text: &str) -> SourceEvent {
    said_in("acme", id, minutes, text)
}

/// A message written at `at`, whenever it is admitted.
fn said_at(id: &str, at: &str, text: &str) -> SourceEvent {
    let mut event = serde_json::to_value(said(id, 0, text)).unwrap();
    event["occurred_at"]["at"] = json!(at);
    serde_json::from_value(event).unwrap()
}

/// Admits a one-chunk message and returns its bead.
fn bead(w: &mut World, event: &SourceEvent) -> BeadId {
    let (_, chunks) = w.accept(event);
    assert_eq!(chunks.len(), 1);
    BeadId(chunks[0].0)
}

/// The memories of a request whose handles begin with `prefix`: `B` for
/// those already stored, `N` for the new ones. They are shown as one list
/// in the order of their times.
fn memories_of(shown: &Value, prefix: &str) -> Vec<Value> {
    shown["memories"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|memory| {
            memory["id"]
                .as_str()
                .is_some_and(|id| id.starts_with(prefix))
        })
        .cloned()
        .collect()
}

/// What a request shows the judge: the stored memories and the new ones.
fn shown(request: &ModelRequest) -> (Vec<Value>, Vec<Value>) {
    let user: Value = serde_json::from_str(
        request
            .user
            .split("\n\nYour previous reply")
            .next()
            .unwrap(),
    )
    .unwrap();
    (memories_of(&user, "B"), memories_of(&user, "N"))
}

/// The handle of the memory whose text holds `part`.
fn handle(memories: &[Value], part: &str) -> Option<String> {
    memories
        .iter()
        .find(|memory| {
            memory["text"]
                .as_str()
                .is_some_and(|text| text.contains(part))
        })
        .map(|memory| memory["id"].as_str().unwrap().to_string())
}

fn answer(reply: Value) -> Result<ModelResponse, TransportError> {
    Ok(ModelResponse {
        text: reply.to_string(),
        usage: Usage {
            input_tokens: 500,
            output_tokens: 40,
            ..Usage::default()
        },
    })
}

/// Whether a request is a check: it asks whether memories still stand,
/// where a read asks what the new ones are related to.
fn is_check(request: &ModelRequest) -> bool {
    request.response_schema["properties"]
        .get("standing")
        .is_some()
}

/// The reply of a check: of each memory shown beside the new one, what
/// `now` says of the new memory and it.
fn checked(
    request: &ModelRequest,
    now: impl Fn(&Value, &Value) -> &'static str,
) -> Result<ModelResponse, TransportError> {
    let (listed, new) = shown(request);
    let standing: Vec<Value> = listed
        .iter()
        .map(|memory| json!({"id": memory["id"], "now": now(&new[0], memory)}))
        .collect();
    answer(json!({"standing": standing}))
}

/// A judge that relates nothing, whatever it is shown, and to whose check
/// everything stands.
fn nothing(request: &ModelRequest) -> Result<ModelResponse, TransportError> {
    if is_check(request) {
        return checked(request, |_, _| "stands");
    }
    let (_, new) = shown(request);
    answer(json!({
        "new": new.iter().map(|m| json!({"id": m["id"], "related": [], "unsure": []})).collect::<Vec<_>>(),
        "names": [],
    }))
}

/// What a check says of a statement and another memory, where a read gave
/// them `arrow` from the statement's side.
fn standing(arrow: &str) -> &'static str {
    match arrow {
        "repl" => "replaced",
        "withdraws" => "withdrawn",
        "!contradicts" => "disputed",
        _ => "stands",
    }
}

/// A judge that says what `relates` says: for each new memory, the pairs
/// it relates, as `(text of the new memory, text of the other, arrow)`.
/// Its check says the same of the same two memories, whichever of them it
/// is shown as the new one.
fn judge_saying(
    relates: &'static [(&'static str, &'static str, &'static str)],
) -> impl Fn(&ModelRequest) -> Result<ModelResponse, TransportError> + Send + Sync {
    move |request| {
        if is_check(request) {
            return checked(request, |new, other| {
                let text = |memory: &Value| memory["text"].as_str().unwrap_or_default().to_string();
                let (new, other) = (text(new), text(other));
                relates
                    .iter()
                    .find_map(|(of, with, arrow)| {
                        if new.contains(of) && other.contains(with) {
                            Some(standing(arrow))
                        } else if new.contains(with) && other.contains(of) {
                            // Said from the other side: the statement the
                            // check is about is the one that replaces.
                            Some(standing(arrow.strip_suffix("-by").unwrap_or("")))
                        } else {
                            None
                        }
                    })
                    .unwrap_or("stands")
            });
        }
        let (listed, new) = shown(request);
        let all: Vec<Value> = listed.iter().chain(&new).cloned().collect();
        let entries: Vec<Value> = new
            .iter()
            .map(|memory| {
                let text = memory["text"].as_str().unwrap_or_default();
                let related: Vec<Value> = relates
                    .iter()
                    .filter(|(of, ..)| text.contains(of))
                    .filter_map(|(_, other, arrow)| {
                        let to = handle(&all, other)?;
                        Some(json!({"to": to, "arrow": arrow}))
                    })
                    .collect();
                json!({"id": memory["id"], "related": related, "unsure": []})
            })
            .collect();
        answer(json!({"new": entries, "names": []}))
    }
}

fn handled(round: JudgeRound) -> JudgeReport {
    match round {
        JudgeRound::Handled(report) => report,
        JudgeRound::Idle => panic!("nothing was due"),
    }
}

fn round(w: &mut World, transport: &dyn ModelTransport) -> JudgeRound {
    w.engine.judge_once(&mut w.store, transport).unwrap()
}

/// Rows of a query as strings, for comparing what a table holds.
fn rows(w: &World, sql: &str) -> Vec<Vec<String>> {
    w.db.connect()
        .query(sql, &[])
        .unwrap()
        .iter()
        .map(|row| {
            (0..row.len())
                .map(|column| row.get::<_, Option<String>>(column).unwrap_or_default())
                .collect()
        })
        .collect()
}

/// The verdicts stored, as `(earlier, later, verdict, direction, arrow, note)`
/// with each bead named by the text of its chunk.
fn verdicts(w: &World) -> Vec<Vec<String>> {
    rows(
        w,
        "SELECT a.text, b.text, v.verdict, v.direction, coalesce(v.arrow, ''),
                coalesce(v.note, '')
           FROM core_memory.verdicts AS v
           JOIN core_memory.chunk_text AS a ON a.chunk_id = v.earlier_bead
           JOIN core_memory.chunk_text AS b ON b.chunk_id = v.later_bead
          ORDER BY v.seq",
    )
}

fn row(cells: &[&str]) -> Vec<String> {
    cells.iter().map(|cell| (*cell).to_string()).collect()
}

#[test]
fn new_beads_are_judged_against_the_beads_near_them_and_every_pair_gets_a_verdict() {
    let mut w = judging("");
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let export = bead(&mut w, &said("2", 5, "The export still takes three hours."));
    let slipped = bead(&mut w, &said("3", 9, "So the launch slips a day."));
    // Each bead is owed to the judge from the moment it is stored.
    assert_eq!(w.store.work_counts(Purpose::Judge).unwrap().ready, 3);

    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[
        ("launch slips", "export still takes", "cause-by"),
        ("launch slips", "launch is on Thursday", "see"),
    ]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        report,
        JudgeReport {
            workspace: "w1".into(),
            second_read: false,
            new_beads: 3,
            window_beads: 0,
            judged: 3,
            verdicts: 3,
            edges: 2,
            calls: 1,
            input_tokens: 500,
            output_tokens: 40,
            // The reply said nothing of a cache: not known, and not zero.
            cache_read_tokens: Reported::NotByAll,
            cache_write_tokens: Reported::NotByAll,
            ..JudgeReport::default()
        }
    );
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);

    // The three were new together, in the order of their times.
    let (listed, new) = shown(&requests.lock().unwrap()[0]);
    assert!(listed.is_empty());
    assert_eq!(
        new.iter()
            .map(|m| m["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "The launch is on Thursday.",
            "The export still takes three hours.",
            "So the launch slips a day.",
        ]
    );
    assert_eq!(new[0]["at"], "2026-10-26T12:00:00Z");
    assert_eq!(
        (new[0]["from"].as_str(), new[0]["by"].as_str()),
        (Some("S1"), Some("A1"))
    );

    // A row for every pair that was read, a no included.
    assert_eq!(
        verdicts(&w),
        [
            row(&[
                "The launch is on Thursday.",
                "The export still takes three hours.",
                "none",
                "undirected",
                "",
                ""
            ]),
            row(&[
                "The launch is on Thursday.",
                "So the launch slips a day.",
                "near",
                "undirected",
                "see",
                ""
            ]),
            row(&[
                "The export still takes three hours.",
                "So the launch slips a day.",
                "leadsto",
                "earlier_to_later",
                "cause",
                ""
            ]),
        ]
    );
    // Relationships hold IDs and nothing else. A near edge has no
    // direction and is stored from the smaller ID.
    let edges: Vec<(String, uuid::Uuid, uuid::Uuid)> =
        w.db.connect()
            .query(
                "SELECT edge_type, from_bead, to_bead FROM core_memory.edges ORDER BY seq",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2)))
            .collect();
    assert_eq!(
        edges,
        [
            (
                "near".to_string(),
                thursday.0.min(slipped.0),
                thursday.0.max(slipped.0)
            ),
            ("leadsto".to_string(), export.0, slipped.0),
        ]
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);

    // The call has a receipt that names every bead shown and no scope,
    // and a read that names the new ones.
    let receipt = &rows(
        &w,
        "SELECT o.purpose, o.scope, o.destination, cardinality(o.bead_ids)::text,
                cardinality(o.chunk_ids)::text, o.bytes_sent::text, r.result,
                cardinality(j.new_beads)::text, cardinality(j.window_beads)::text,
                j.read_no::text
           FROM core_memory.outbound_calls AS o
           JOIN core_memory.outbound_results AS r USING (call_id)
           JOIN core_memory.judge_reads AS j USING (call_id)",
    )[0];
    let bytes = "The launch is on Thursday.".len()
        + "The export still takes three hours.".len()
        + "So the launch slips a day.".len();
    assert_eq!(
        receipt,
        &row(&[
            "judge",
            "",
            DESTINATION,
            "3",
            "3",
            &bytes.to_string(),
            "accepted",
            "3",
            "0",
            "1"
        ])
    );

    // A bead that comes later is read against these three, and they are
    // not read against each other again.
    w.clock.advance_millis(60_000);
    bead(&mut w, &said("4", 12, "Friday it is, then."));
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.new_beads, report.window_beads, report.verdicts),
        (1, 3, 3)
    );
    let (listed, new) = shown(&requests.lock().unwrap()[1]);
    assert_eq!(listed.len(), 3);
    assert_eq!(new[0]["text"], "Friday it is, then.");
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 6);
    assert_eq!(
        w.count(
            "SELECT count(*) FROM (SELECT DISTINCT earlier_bead, later_bead
                                     FROM core_memory.verdicts) AS pairs"
        ),
        6
    );
    // What a judge wrote is part of the workspace's changes, in order.
    let kinds: Vec<&str> = w.changes().iter().map(kind_of).collect();
    assert_eq!(
        kinds,
        [
            "event", "event", "event", "verdict", "verdict", "verdict", "edge", "edge", "event",
            "verdict", "verdict", "verdict"
        ]
    );
}

#[test]
fn two_memories_take_every_arrow_a_judge_gives_them() {
    // The slip was said because of the slow export, and has its fact from
    // it: two arrows of the same two memories. Each is an edge and a
    // verdict of its own, and a reader of the links meets both from either
    // end.
    let mut w = judging("");
    let export = bead(&mut w, &said("1", 0, "The export still takes three hours."));
    let slipped = bead(&mut w, &said("2", 9, "So the launch slips a day."));
    let says = FnTransport(judge_saying(&[
        ("launch slips", "export still takes", "cause-by"),
        ("launch slips", "export still takes", "source"),
    ]));
    let report = handled(round(&mut w, &says));
    assert_eq!((report.verdicts, report.edges), (2, 2));
    assert_eq!(
        verdicts(&w),
        [
            row(&[
                "The export still takes three hours.",
                "So the launch slips a day.",
                "leadsto",
                "earlier_to_later",
                "cause",
                ""
            ]),
            row(&[
                "The export still takes three hours.",
                "So the launch slips a day.",
                "express",
                "later_to_earlier",
                "source",
                ""
            ]),
        ]
    );
    assert_eq!(
        rows(
            &w,
            "SELECT arrow, from_bead::text, to_bead::text FROM core_memory.edges ORDER BY seq"
        ),
        [
            row(&["cause", &export.0.to_string(), &slipped.0.to_string()]),
            row(&["source", &slipped.0.to_string(), &export.0.to_string()]),
        ]
    );
    assert_eq!(
        w.count(&format!(
            "SELECT count(*) FROM core_memory.links WHERE bead_id = '{}'",
            slipped.0
        )),
        2
    );
    // Said again by a later read, each is still stored once.
    bead(&mut w, &said("3", 12, "Noted."));
    handled(round(&mut w, &says));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 2);
}

#[test]
fn the_arrow_directory_in_the_store_is_the_contracts() {
    use core_memory_contract::{Arrow, ArrowOrigin};
    // What a host reads of the arrows is what the engine writes by: each
    // arrow's type, names and nature, row for row.
    let w = judging("");
    let mut stored = rows(
        &w,
        "SELECT arrow, edge_type, forward, coalesce(inverse, ''), coalesce(inverse_name, ''),
                ends_currency::text, disputes::text, origin
           FROM core_memory.arrows",
    );
    stored.sort();
    let mut expected: Vec<Vec<String>> = Arrow::ALL
        .iter()
        .map(|arrow| {
            let (inverse, inverse_name) = arrow.backward().unwrap_or(("", ""));
            row(&[
                arrow.as_str(),
                arrow.edge_type().as_str(),
                arrow.forward(),
                inverse,
                inverse_name,
                &arrow.ends_currency().to_string(),
                &arrow.disputes().to_string(),
                match arrow.origin() {
                    ArrowOrigin::Sstorytime => "sstorytime",
                    ArrowOrigin::Engine => "engine",
                },
            ])
        })
        .collect();
    expected.sort();
    assert_eq!(stored, expected);
}

#[test]
fn a_bead_is_shown_only_while_its_own_scope_allows_the_judge() {
    let mut w = judging("");
    w.store.enroll_scope("beta", "w1").unwrap();
    w.store.enroll_scope("gamma", "w1").unwrap();
    allow(&w, "gamma");
    let ours = bead(&mut w, &said("1", 0, "Ours, and allowed."));
    let theirs = bead(&mut w, &said_in("beta", "1", 1, "Theirs, and not allowed."));
    bead(&mut w, &said_in("gamma", "1", 2, "A third scope, allowed."));

    let seen: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        seen.lock().unwrap().push(request.user.clone());
        nothing(request)
    });
    // The bead whose scope gave no consent is left out and put off. The
    // other two are judged, across their two scopes.
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.new_beads,
            report.judged,
            report.verdicts,
            report.problem
        ),
        (3, 2, 1, None)
    );
    assert!(!seen.lock().unwrap()[0].contains("Theirs"));
    assert!(seen.lock().unwrap()[0].contains(r#""from":"S2""#));
    assert_eq!(
        rows(
            &w,
            "SELECT state, problem, attempts::text FROM core_memory.work"
        ),
        [row(&["ready", "no_consent", "0"])]
    );
    let named: Vec<uuid::Uuid> =
        w.db.connect()
            .query_one("SELECT bead_ids FROM core_memory.outbound_calls", &[])
            .unwrap()
            .get(0);
    assert!(named.contains(&ours.0) && !named.contains(&theirs.0) && named.len() == 2);

    // Nothing is sent for it alone either, until its scope allows it.
    w.clock.advance_millis(300_000);
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.calls, report.problem), (0, Some("no_consent")));
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
    allow(&w, "beta");
    w.clock.advance_millis(300_000);
    // Then it is read against the others, which are near it in time.
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.new_beads, report.window_beads, report.verdicts),
        (1, 2, 2)
    );

    // A scope that is paused, or withdraws its consent, is not shown from
    // then on: not as a new bead, and not beside one.
    w.store
        .set_scope_state("gamma", core_memory_core::store::ScopeState::Paused)
        .unwrap();
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.revoke_destination('beta', '{DESTINATION}')"
        ))
        .unwrap();
    bead(&mut w, &said("2", 3, "Ours again."));
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.new_beads, report.window_beads, report.verdicts),
        (1, 1, 1)
    );
    let last = seen.lock().unwrap().last().unwrap().clone();
    assert!(
        last.contains("Ours, and allowed.") && !last.contains("Theirs") && !last.contains("third")
    );
}

/// The arrows that end currency, as `(arrow, text of the later statement,
/// text of the bead it ends)`. A bead that was erased has no text.
fn chain(w: &World) -> Vec<Vec<String>> {
    rows(
        w,
        "SELECT e.arrow, coalesce(s.text, ''), coalesce(t.text, '')
           FROM core_memory.edges AS e
           LEFT JOIN core_memory.chunk_text AS s ON s.chunk_id = e.from_bead
           LEFT JOIN core_memory.chunk_text AS t ON t.chunk_id = e.to_bead
          WHERE e.arrow IN ('repl', 'withdraws')
          ORDER BY e.seq",
    )
}

#[test]
fn an_arrow_that_changes_what_is_current_waits_for_a_second_read_that_agrees() {
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 9, "The launch moves to Friday."));
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });

    // The first read gives the arrow. It is held: nothing is replaced.
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.verdicts,
            report.chains,
            report.held,
            report.second_read
        ),
        (1, 0, 1, false)
    );
    assert_eq!(
        verdicts(&w),
        [row(&[
            "The launch is on Thursday.",
            "The launch moves to Friday.",
            "leadsto",
            "later_to_earlier",
            "repl",
            "awaits_second_read"
        ])]
    );
    assert!(chain(&w).is_empty());
    assert_eq!(
        rows(&w, "SELECT kind, state FROM core_memory.work"),
        [row(&["second_read", "ready"])]
    );
    assert_eq!(
        rows(
            &w,
            "SELECT arrow, cardinality(head_beads)::text FROM core_memory.pending_chains"
        ),
        [row(&["repl", "1"])]
    );

    // The second read is of those two beads, with nothing between them to
    // show, and is not told what the first one said.
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.second_read,
            report.new_beads,
            report.window_beads,
            report.verdicts,
            report.chains,
            report.held
        ),
        (true, 1, 1, 1, 1, 0)
    );
    let second = requests.lock().unwrap()[1].clone();
    let (listed, new) = shown(&second);
    assert_eq!((listed.len(), new.len()), (1, 1));
    assert_eq!(listed[0]["text"], "The launch is on Thursday.");
    assert_eq!(new[0]["text"], "The launch moves to Friday.");
    assert!(!second.user.contains("\"repl\"") && !second.user.contains("\"chain\""));
    // It agrees, so the arrow is written: an edge from the later statement
    // to the bead it replaces, and no bead of its own.
    assert_eq!(
        chain(&w),
        [row(&[
            "repl",
            "The launch moves to Friday.",
            "The launch is on Thursday."
        ])]
    );
    assert_eq!(
        verdicts(&w)[1],
        row(&[
            "The launch is on Thursday.",
            "The launch moves to Friday.",
            "leadsto",
            "later_to_earlier",
            "repl",
            ""
        ])
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    assert_eq!(
        rows(
            &w,
            "SELECT e.edge_type, j.read_no::text, o.purpose
               FROM core_memory.edges AS e
               JOIN core_memory.judge_reads AS j ON j.call_id = e.call_id
               JOIN core_memory.outbound_calls AS o ON o.call_id = e.call_id
              WHERE e.arrow = 'repl'"
        ),
        [row(&["leadsto", "2", "second_read"])]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.beads WHERE created_by = 'judge'"),
        0
    );

    // From now on the judge is shown which of the two is current, and
    // the arrow by which the later one ended the earlier.
    bead(&mut w, &said("3", 12, "Friday works for everyone."));
    handled(round(
        &mut w,
        &FnTransport(|request: &ModelRequest| {
            requests.lock().unwrap().push(request.clone());
            nothing(request)
        }),
    ));
    let (listed, _) = shown(requests.lock().unwrap().last().unwrap());
    assert_eq!(listed[0]["current"], false);
    assert_eq!(listed[1]["chain"], "repl");
    assert!(listed[1].get("current").is_none() && listed[0].get("chain").is_none());
}

#[test]
fn a_check_waits_and_is_shown_what_was_said_meanwhile() {
    // An arrow's check is made an hour after the arrow is held, and is
    // shown up to two memories that followed the statement.
    let mut w = judging("second_read = true\ncheck_after_ms = 3600000\nmax_check_later_beads = 2");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 9, "The launch moves to Friday."));
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.held, report.chains), (1, 0));

    // The arrow is held, and nothing is due: no check is made yet.
    assert!(matches!(round(&mut w, &transport), JudgeRound::Idle));
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(chain(&w).is_empty());
    assert_eq!(held(&w).len(), 1);

    // More is said meanwhile: three messages, of which the check is shown
    // the two nearest the statement.
    for (id, minutes, text) in [
        ("3", 12, "Invites for Friday went out."),
        ("4", 15, "Catering is booked for Friday."),
        ("5", 20, "Parking passes are ordered."),
    ] {
        bead(&mut w, &said(id, minutes, text));
    }
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.second_read, report.new_beads, report.held),
        (false, 3, 0)
    );
    assert!(matches!(round(&mut w, &transport), JudgeRound::Idle));

    // Forty minutes on it still waits. After the hour it is made.
    w.clock.advance_millis(40 * 60_000);
    assert!(matches!(round(&mut w, &transport), JudgeRound::Idle));
    w.clock.advance_millis(21 * 60_000);
    let before = requests.lock().unwrap().len();
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.second_read,
            report.new_beads,
            report.window_beads,
            report.chains
        ),
        (true, 1, 3, 1)
    );
    let check = requests.lock().unwrap()[before].clone();
    let (listed, new) = shown(&check);
    assert_eq!(new[0]["text"], "The launch moves to Friday.");
    assert_eq!(
        listed
            .iter()
            .map(|m| m["text"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "The launch is on Thursday.",
            "Invites for Friday went out.",
            "Catering is booked for Friday."
        ]
    );
    // What followed is context: the check answers for it, and nothing
    // comes of the answer.
    assert_eq!(chain(&w).len(), 1);
    assert!(held(&w).is_empty());
}

/// A recall by words of what the caller may read from `scopes`, or from
/// every scope.
fn recalled(w: &mut World, query: &str, follow: u32, scopes: Option<&[&str]>) -> RecallAnswer {
    w.store
        .recall(&RecallQuery {
            query: query.into(),
            scopes: match scopes {
                None => ScopeGrants::All,
                Some(scopes) => ScopeGrants::Only(scopes.iter().map(|s| s.to_string()).collect()),
            },
            limit: 10,
            follow,
            include_ended: false,
            matching: RecallMatch::Any,
            search: Search::Words,
            meaning: MeaningLeg::Without(RecallMeaning::NotAsked),
            sources: core_memory_core::Sources::All,
        })
        .unwrap()
}

/// A bead of an answer: its text, how it came into the answer, whether it
/// is current, and the arrows that wait on it as the text of the later
/// bead and the arrow.
type Told = (String, String, bool, Vec<(String, String)>);

fn recalled_as(answer: &RecallAnswer) -> Vec<Told> {
    let text =
        |bead: &RecalledBead| -> String { bead.chunks.iter().map(|c| c.text.as_str()).collect() };
    answer
        .beads
        .iter()
        .map(|bead| {
            let via = match &bead.via {
                RecallVia::Match { .. } => "match".to_string(),
                RecallVia::Successor { .. } => "successor".to_string(),
                RecallVia::Linked { steps } => format!("linked {steps}"),
            };
            let waits = bead
                .proposed
                .iter()
                .map(|p| {
                    let from = answer
                        .beads
                        .iter()
                        .find(|b| b.bead_id == p.from_bead)
                        .map(text)
                        .unwrap_or_else(|| "not in the answer".to_string());
                    (from, p.arrow.as_str().to_string())
                })
                .collect();
            (text(bead), via, bead.current, waits)
        })
        .collect()
}

#[test]
fn recall_says_what_waits_for_its_check() {
    // The check of an ending is made an hour after the statement. Until
    // then nothing is ended, and an answer says what waits.
    let mut w = judging("second_read = true\ncheck_after_ms = 3600000");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "The export still takes three hours."));
    bead(&mut w, &said("3", 9, "The launch moves to Friday."));
    let transport = FnTransport(judge_saying(&[(
        "moves to Friday",
        "is on Thursday",
        "repl",
    )]));
    assert_eq!(handled(round(&mut w, &transport)).held, 1);
    assert!(matches!(round(&mut w, &transport), JudgeRound::Idle));

    let thursday = || "The launch is on Thursday.".to_string();
    let friday = || "The launch moves to Friday.".to_string();
    let waits = || vec![(friday(), "repl".to_string())];

    // Asked for what was said first: it is current, it says a later
    // statement may have replaced it, and that statement is beside it.
    let answer = recalled(&mut w, "Thursday", 1, None);
    assert_eq!(
        recalled_as(&answer),
        [
            (thursday(), "match".into(), true, waits()),
            (friday(), "linked 1".into(), true, vec![]),
        ]
    );
    // No arrow is written, so none is given.
    assert!(answer.arrows.is_empty());
    assert!(!answer.beads[0].disputed);

    // With nothing followed the later statement is not brought in. The
    // match still says that it waits, and on which bead.
    let answer = recalled(&mut w, "Thursday", 0, None);
    assert_eq!(answer.beads.len(), 1);
    assert_eq!(answer.beads[0].proposed.len(), 1);
    assert_eq!(answer.beads[0].proposed[0].arrow.as_str(), "repl");

    // Asked for the later statement, the earlier one is beside it and says
    // the same.
    let answer = recalled(&mut w, "Friday", 1, None);
    assert_eq!(
        recalled_as(&answer),
        [
            (friday(), "match".into(), true, vec![]),
            (thursday(), "linked 1".into(), true, waits()),
        ]
    );

    // Both matched: each is listed once, as the match it is.
    let answer = recalled(&mut w, "launch", 1, None);
    assert_eq!(answer.beads.len(), 2);
    assert!(
        answer
            .beads
            .iter()
            .all(|b| matches!(b.via, RecallVia::Match { .. }))
    );

    // The check is made and agrees. The arrow is written, and the answer
    // is what it is for any bead a judge ended: the earlier statement is
    // returned as ended, the later one follows it, and nothing waits.
    w.clock.advance_millis(61 * 60_000);
    assert_eq!(handled(round(&mut w, &transport)).chains, 1);
    let answer = recalled(&mut w, "Thursday", 1, None);
    assert_eq!(
        recalled_as(&answer),
        [
            (thursday(), "match".into(), false, vec![]),
            (friday(), "successor".into(), true, vec![]),
        ]
    );
    assert_eq!(answer.arrows.len(), 1);
}

#[test]
fn what_a_check_drops_no_longer_waits_and_a_caller_sees_only_its_own_scopes() {
    let mut w = judging("second_read = true\ncheck_after_ms = 3600000");
    w.store.enroll_scope("beta", "w1").unwrap();
    allow(&w, "beta");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(
        &mut w,
        &said_in("beta", "2", 9, "The launch moves to Friday."),
    );
    // A first read that takes the later statement for a replacement, and a
    // check that lets the earlier one stand.
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(move |request: &ModelRequest| {
        if is_check(request) {
            return checked(request, |_, _| "stands");
        }
        says(request)
    });
    assert_eq!(handled(round(&mut w, &transport)).held, 1);

    // A caller that may read both scopes is told what waits.
    let answer = recalled(&mut w, "Thursday", 1, None);
    assert_eq!(answer.beads.len(), 2);
    assert_eq!(answer.beads[0].proposed.len(), 1);
    // One that may not read the later statement's scope is told nothing of
    // it: not the statement, and not that one exists.
    let answer = recalled(&mut w, "Thursday", 1, Some(&["acme"]));
    assert_eq!(
        recalled_as(&answer),
        [(
            "The launch is on Thursday.".to_string(),
            "match".to_string(),
            true,
            vec![]
        )]
    );

    // The check does not agree: nothing was ended, and nothing waits.
    w.clock.advance_millis(61 * 60_000);
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.second_read, report.chains), (true, 0));
    let answer = recalled(&mut w, "Thursday", 1, None);
    assert_eq!(
        recalled_as(&answer),
        [(
            "The launch is on Thursday.".to_string(),
            "match".to_string(),
            true,
            vec![]
        )]
    );
}

#[test]
fn an_arrow_added_to_a_waiting_check_waits_its_own_time() {
    const DAY: i64 = 86_400_000;
    // A statement already waits with a contradiction. An earlier one that
    // arrives late gives it a second arrow of either kind, and the one
    // check that settles both waits until the second has waited too.
    for second in ["!contradicts", "repl-by"] {
        let mut w = judging("second_read = true\ncheck_after_ms = 86400000");
        let relates: &'static [_] = if second == "repl-by" {
            &[
                ("Common source", "First account", "!contradicts"),
                ("Late arrival", "Common source", "repl-by"),
            ]
        } else {
            &[
                ("Common source", "First account", "!contradicts"),
                ("Late arrival", "Common source", "!contradicts"),
            ]
        };
        let transport = FnTransport(judge_saying(relates));
        bead(&mut w, &said("a", 0, "First account."));
        bead(&mut w, &said("s", 10, "Common source."));
        assert_eq!(handled(round(&mut w, &transport)).held, 1, "{second}");

        w.clock.advance_millis(DAY - 1);
        bead(&mut w, &said("b", 5, "Late arrival."));
        assert_eq!(handled(round(&mut w, &transport)).held, 1, "{second}");
        // The first arrow's day is over. The second's has barely begun.
        w.clock.advance_millis(1);
        assert_eq!(round(&mut w, &transport), JudgeRound::Idle, "{second}");
        w.clock.advance_millis(DAY - 2);
        assert_eq!(round(&mut w, &transport), JudgeRound::Idle, "{second}");
        w.clock.advance_millis(1);
        let report = handled(round(&mut w, &transport));
        assert!(report.second_read, "{second}");
        assert!(held(&w).is_empty(), "{second}");
    }
}

#[test]
fn a_maintenance_pass_leaves_a_check_that_was_put_off_or_is_retried() {
    // A check turned away before it was read gives its attempt back, and
    // one that failed has spent one. Both wait for their own time.
    for (failure, wait_ms) in [
        (
            TransportError::LimitReached {
                message: "the plan's limit".into(),
                started: false,
            },
            600_000,
        ),
        (
            TransportError::Transient {
                message: "overloaded".into(),
                retry_after_ms: Some(5_000),
            },
            5_000,
        ),
    ] {
        let mut w = judging("second_read = true\ncheck_after_ms = 86400000");
        bead(&mut w, &said("1", 0, "The launch is on Thursday."));
        bead(&mut w, &said("2", 9, "The launch moves to Friday."));
        let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
        assert_eq!(handled(round(&mut w, &FnTransport(&says))).held, 1);
        let now = w.clock.now();
        assert_eq!(w.store.checks_due_now(None, now).unwrap(), 1);
        let turned_away = ScriptedTransport::new(vec![Err(failure)]);
        assert!(handled(round(&mut w, &turned_away)).second_read);

        let now = w.clock.now();
        assert_eq!(w.store.checks_due_now(None, now).unwrap(), 0);
        assert_eq!(round(&mut w, &FnTransport(&says)), JudgeRound::Idle);
        w.clock.advance_millis(wait_ms);
        let report = handled(round(&mut w, &FnTransport(&says)));
        assert_eq!((report.second_read, report.chains), (true, 1));
    }
}

#[test]
fn a_maintenance_pass_finds_the_check_an_erasure_left_owed() {
    let mut w = judging("second_read = true\ncheck_after_ms = 86400000");
    bead(
        &mut w,
        &said("1", 0, "The vendor contract renews by itself."),
    );
    let (thursday, _) = message(&mut w, &said("2", 3, "The launch is on Thursday."));
    bead(
        &mut w,
        &said("3", 9, "It does not renew. The launch moves to Friday."),
    );
    let says = judge_saying(&[
        ("moves to Friday", "is on Thursday", "repl"),
        ("does not renew", "renews by itself", "!contradicts"),
    ]);
    assert_eq!(handled(round(&mut w, &FnTransport(&says))).held, 2);
    // The erasure takes the statement's check with the arrow it removes.
    // No judge round has run since to owe it again.
    erase(&w, thursday);
    assert_eq!(held(&w).len(), 1);
    let now = w.clock.now();
    assert_eq!(w.store.checks_due_now(Some("w2"), now).unwrap(), 0);
    assert_eq!(w.store.checks_due_now(Some("w1"), now).unwrap(), 1);
    let report = handled(round(&mut w, &FnTransport(&says)));
    assert_eq!((report.second_read, report.edges), (true, 1));
    assert!(held(&w).is_empty());
}

#[test]
fn what_waits_takes_its_place_among_the_linked_beads_by_its_time() {
    let mut w = judging("second_read = true\ncheck_after_ms = 3600000");
    bead(&mut w, &said("1", 0, "Anchor: the launch is on Thursday."));
    bead(&mut w, &said("2", 1, "It moves to Friday."));
    bead(&mut w, &said("3", 2, "Marketing was told."));
    let transport = FnTransport(judge_saying(&[
        ("moves to Friday", "Anchor", "repl"),
        ("Marketing was told", "Anchor", "see"),
    ]));
    assert_eq!(handled(round(&mut w, &transport)).held, 1);

    let answer = recalled(&mut w, "Anchor", 1, None);
    assert_eq!(
        recalled_as(&answer)
            .into_iter()
            .map(|(text, via, ..)| (text, via))
            .collect::<Vec<_>>(),
        [
            ("Anchor: the launch is on Thursday.".into(), "match".into()),
            ("Marketing was told.".to_string(), "linked 1".to_string()),
            ("It moves to Friday.".into(), "linked 1".into()),
        ]
    );
}

#[test]
fn a_bead_that_waits_and_is_related_is_counted_once_when_it_is_left_out() {
    // One more reply than an answer may bring in, each related to the
    // anchor by a written arrow and by one that waits.
    let mut w = judging("second_read = true\ncheck_after_ms = 3600000");
    bead(&mut w, &said("anchor", 0, "Anchor statement."));
    for n in 1..=RECALL_MAX_LINKED + 1 {
        let reply = said(&n.to_string(), n, &format!("Reply {n}."));
        bead(&mut w, &naming(reply, "reply_to", "anchor"));
    }
    let transport = FnTransport(judge_saying(&[
        ("Reply", "Anchor", "see"),
        ("Reply", "Anchor", "!contradicts"),
    ]));
    while round(&mut w, &transport) != JudgeRound::Idle {}

    let answer = recalled(&mut w, "Anchor", 1, None);
    assert_eq!(answer.beads.len(), RECALL_MAX_LINKED as usize + 1);
    assert_eq!(
        answer.beads[0].proposed.len(),
        RECALL_MAX_LINKED as usize + 1
    );
    assert_eq!(answer.linked_omitted, 1);
}

#[test]
fn a_maintenance_pass_brings_checks_forward() {
    let mut w = judging("second_read = true\ncheck_after_ms = 86400000");
    w.store.create_workspace("w2").unwrap();
    w.store.enroll_scope("beta", "w2").unwrap();
    allow(&w, "beta");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 9, "The launch moves to Friday."));
    bead(&mut w, &said_in("beta", "1", 0, "The offsite is in May."));
    bead(
        &mut w,
        &said_in("beta", "2", 9, "The offsite moves to June."),
    );
    let says = judge_saying(&[
        ("moves to Friday", "is on Thursday", "repl"),
        ("moves to June", "is in May", "repl"),
    ]);
    let transport = FnTransport(says);
    // One read in each workspace, and an arrow held in each.
    assert_eq!(handled(round(&mut w, &transport)).held, 1);
    assert_eq!(handled(round(&mut w, &transport)).held, 1);
    assert!(matches!(round(&mut w, &transport), JudgeRound::Idle));
    assert_eq!(held(&w).len(), 2);

    // One workspace's checks are asked for. Only that one is made.
    let now = w.clock.now();
    assert_eq!(w.store.checks_due_now(Some("w2"), now).unwrap(), 1);
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.second_read, report.chains), (true, 1));
    assert!(matches!(round(&mut w, &transport), JudgeRound::Idle));
    assert_eq!(
        rows(&w, "SELECT workspace_id FROM core_memory.pending_chains"),
        [row(&["w1"])]
    );
    // Asked again, nothing in that workspace waits. Asked of all, the
    // other one's check comes forward.
    assert_eq!(w.store.checks_due_now(Some("w2"), now).unwrap(), 0);
    assert_eq!(w.store.checks_due_now(None, now).unwrap(), 1);
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.second_read, report.chains), (true, 1));
    assert!(held(&w).is_empty());
    assert_eq!(w.store.checks_due_now(None, now).unwrap(), 0);
}

#[test]
fn a_second_read_that_differs_changes_nothing_and_both_verdicts_are_kept() {
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 9, "Maybe Friday would be better?"));
    let first = FnTransport(judge_saying(&[("Maybe Friday", "is on Thursday", "repl")]));
    assert_eq!(handled(round(&mut w, &first)).held, 1);
    // Asked whether Thursday still stands, the judge sees a question and
    // not a decision: it stands. That is the check's answer to its own
    // question, kept as a verdict of `none`.
    let second = FnTransport(judge_saying(&[("Maybe Friday", "is on Thursday", "see")]));
    let report = handled(round(&mut w, &second));
    assert_eq!(
        (
            report.second_read,
            report.chains,
            report.edges,
            report.verdicts
        ),
        (true, 0, 0, 1)
    );
    assert_eq!(
        verdicts(&w),
        [
            row(&[
                "The launch is on Thursday.",
                "Maybe Friday would be better?",
                "leadsto",
                "later_to_earlier",
                "repl",
                "awaits_second_read"
            ]),
            row(&[
                "The launch is on Thursday.",
                "Maybe Friday would be better?",
                "none",
                "undirected",
                "",
                ""
            ]),
        ]
    );
    // Nothing is replaced, no arrow is held any more, and the check wrote
    // no relationship of its own.
    assert!(chain(&w).is_empty());
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 0);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);

    // A check that ends the bead with the other arrow agrees that it is
    // ended, and not on whether something takes its place. What both reads
    // support is written: the bead is ended, with the first read's arrow,
    // and the check's verdict says its own arrow was not the one written.
    bead(&mut w, &said("3", 20, "It is Friday. Decided."));
    let first = FnTransport(judge_saying(&[("Decided", "is on Thursday", "repl")]));
    assert_eq!(handled(round(&mut w, &first)).held, 1);
    let second = FnTransport(judge_saying(&[("Decided", "is on Thursday", "withdraws")]));
    let report = handled(round(&mut w, &second));
    // It was shown the bead that the first read showed between the two,
    // and what it said of that pair is kept as well.
    assert_eq!(
        (report.chains, report.window_beads, report.verdicts),
        (1, 2, 2)
    );
    assert!(verdicts(&w).contains(&row(&[
        "The launch is on Thursday.",
        "It is Friday. Decided.",
        "leadsto",
        "later_to_earlier",
        "withdraws",
        "second_read_differs"
    ])));
    assert_eq!(
        chain(&w),
        [row(&[
            "repl",
            "It is Friday. Decided.",
            "The launch is on Thursday."
        ])]
    );
}

#[test]
fn a_second_read_is_shown_what_lay_between_the_two_statements() {
    // A change of mind said in words that only the message between
    // explains. Read with that message, as the first read was, the second
    // read gives the arrow again. Shown the two alone it could not. What
    // the first read showed from before the earlier statement, or after
    // the later one, is not shown again: it is a second read of one arrow.
    let mut w = judging("second_read = true");
    bead(&mut w, &said("0", 0, "Lunch is at noon."));
    bead(&mut w, &said("1", 5, "I'd rather wait for the paperback."));
    bead(
        &mut w,
        &said("2", 7, "The hardback is half price this week."),
    );
    bead(
        &mut w,
        &said("3", 9, "OK, you've convinced me. I'll wait for Saturday."),
    );
    bead(&mut w, &said("4", 11, "The car is at the garage."));
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        let (listed, new) = shown(request);
        let all: Vec<Value> = listed.iter().chain(&new).cloned().collect();
        // A judge that reads the change of mind only where it can see what
        // brought it about, and whose check does the same.
        if is_check(request) {
            let explained = handle(&all, "half price").is_some();
            return checked(request, |_, other| {
                let waits = other["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("wait for the paperback"));
                if waits && explained {
                    "replaced"
                } else {
                    "stands"
                }
            });
        }
        let (Some(wait), Some(price), Some(convinced)) = (
            handle(&all, "wait for the paperback"),
            handle(&all, "half price"),
            handle(&all, "convinced"),
        ) else {
            return nothing(request);
        };
        let entries: Vec<Value> = new
            .iter()
            .map(|memory| {
                let related = if memory["id"] == convinced.as_str() {
                    json!([{"to": wait, "arrow": "repl"}, {"to": price, "arrow": "cause-by"}])
                } else {
                    json!([])
                };
                json!({"id": memory["id"], "related": related, "unsure": []})
            })
            .collect();
        answer(json!({"new": entries, "names": []}))
    });
    let first = handled(round(&mut w, &transport));
    assert_eq!((first.new_beads, first.held, first.edges), (5, 1, 1));
    assert!(chain(&w).is_empty());

    let second = handled(round(&mut w, &transport));
    assert_eq!(
        (
            second.second_read,
            second.new_beads,
            second.window_beads,
            second.verdicts,
            second.chains,
            second.edges
        ),
        (true, 1, 2, 2, 1, 0)
    );
    // The bead the arrow would end and the one between it and the arrow's
    // source, in the order of their times, and the source as the one to
    // judge. Not the lunch before them or the car after.
    let (listed, new) = shown(requests.lock().unwrap().last().unwrap());
    assert_eq!(
        listed.iter().map(|m| m["text"].clone()).collect::<Vec<_>>(),
        [
            "I'd rather wait for the paperback.",
            "The hardback is half price this week."
        ]
    );
    assert_eq!(new.len(), 1);
    assert_eq!(
        new[0]["text"],
        "OK, you've convinced me. I'll wait for Saturday."
    );
    assert_eq!(
        chain(&w),
        [row(&[
            "repl",
            "OK, you've convinced me. I'll wait for Saturday.",
            "I'd rather wait for the paperback."
        ])]
    );
    // What the second read said of the bead beside them is a verdict, and
    // no second edge: the first read wrote that relationship.
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'cause'"),
        1
    );
    assert_eq!(
        w.count(
            "SELECT count(*) FROM core_memory.verdicts AS v
               JOIN core_memory.judge_reads AS r ON r.call_id = v.call_id
              WHERE r.read_no = 2"
        ),
        2
    );
}

#[test]
fn a_bead_only_one_read_ends_stays_current_and_the_other_is_ended() {
    // The first read ends two beads with one statement. The second read
    // ends one of them. That one is ended, the other stays current, and
    // the arrow is no longer held.
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 1, "The rehearsal is on Wednesday."));
    bead(
        &mut w,
        &said("3", 9, "Launch and rehearsal both move a week."),
    );
    let first = FnTransport(judge_saying(&[
        ("both move a week", "launch is on Thursday", "repl"),
        ("both move a week", "rehearsal is on Wednesday", "repl"),
    ]));
    assert_eq!(handled(round(&mut w, &first)).held, 1);
    assert_eq!(
        rows(
            &w,
            "SELECT cardinality(head_beads)::text FROM core_memory.pending_chains"
        ),
        [row(&["2"])]
    );
    let second = FnTransport(judge_saying(&[(
        "both move a week",
        "launch is on Thursday",
        "repl",
    )]));
    let report = handled(round(&mut w, &second));
    assert_eq!((report.second_read, report.chains), (true, 1));
    assert_eq!(
        chain(&w),
        [row(&[
            "repl",
            "Launch and rehearsal both move a week.",
            "The launch is on Thursday."
        ])]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    assert_eq!(
        current(&w),
        [
            row(&["The rehearsal is on Wednesday."]),
            row(&["Launch and rehearsal both move a week."]),
        ]
    );
}

#[test]
fn a_second_read_goes_ahead_without_a_bead_that_only_stood_between() {
    // The bead between the two is erased before the second read. The read
    // is about the bead the arrow would end, which is still there, so it
    // is made, with what may still be shown.
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let (aside, _) = message(&mut w, &said("2", 2, "Lunch is at noon."));
    bead(&mut w, &said("3", 4, "The launch moves to Friday."));
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    assert_eq!(handled(round(&mut w, &transport)).held, 1);
    erase(&w, aside);

    let second = handled(round(&mut w, &transport));
    assert_eq!(
        (second.second_read, second.window_beads, second.chains),
        (true, 1, 1)
    );
    let (listed, _) = shown(requests.lock().unwrap().last().unwrap());
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["text"], "The launch is on Thursday.");
    assert_eq!(
        chain(&w),
        [row(&[
            "repl",
            "The launch moves to Friday.",
            "The launch is on Thursday."
        ])]
    );
}

/// The arrows that wait for a check: the statement, the arrow and the
/// memories it is about.
fn held(w: &World) -> Vec<Vec<String>> {
    rows(
        w,
        "SELECT (SELECT t.text FROM core_memory.chunk_text AS t WHERE t.chunk_id = p.source_bead),
                p.arrow,
                (SELECT string_agg(t.text, ' | ' ORDER BY t.text)
                   FROM core_memory.chunk_text AS t WHERE t.chunk_id = ANY (p.head_beads))
           FROM core_memory.pending_chains AS p
          ORDER BY p.ordinal",
    )
}

const VENDOR: &str = "The vendor says the contract renews by itself.";
const LEGAL: &str = "Legal says it does not renew.";

#[test]
fn a_contradiction_waits_for_a_check_that_gives_it_again() {
    let disputes = "SELECT count(*) FROM core_memory.edges WHERE arrow = '!contradicts'";
    let says = judge_saying(&[("does not renew", "renews by itself", "!contradicts")]);
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, VENDOR));
    bead(&mut w, &said("2", 9, LEGAL));
    // The first read gives it. Nothing is written but the verdict, which
    // says that the arrow waits.
    let first = handled(round(&mut w, &FnTransport(&says)));
    assert_eq!((first.held, first.edges, first.verdicts), (1, 0, 1));
    assert_eq!(w.count(disputes), 0);
    assert_eq!(
        verdicts(&w),
        [row(&[
            VENDOR,
            LEGAL,
            "near",
            "undirected",
            "!contradicts",
            "awaits_second_read"
        ])]
    );
    assert_eq!(held(&w), [row(&[LEGAL, "!contradicts", VENDOR])]);
    // The check is asked whether the vendor's account still stands. It
    // says the two cannot both hold, and the contradiction is written.
    let second = handled(round(&mut w, &FnTransport(&says)));
    assert_eq!(
        (
            second.second_read,
            second.edges,
            second.chains,
            second.verdicts
        ),
        (true, 1, 0, 1)
    );
    assert_eq!(w.count(disputes), 1);
    assert_eq!(
        verdicts(&w)[1],
        row(&[VENDOR, LEGAL, "near", "undirected", "!contradicts", ""])
    );
    assert!(held(&w).is_empty());
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    // Both statements stay current: a contradiction ends nothing.
    assert!(chain(&w).is_empty());

    // A check to which the account still stands writes nothing. The two
    // are not in dispute, and no later read is shown them as if they were.
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, VENDOR));
    bead(&mut w, &said("2", 9, LEGAL));
    assert_eq!(handled(round(&mut w, &FnTransport(&says))).held, 1);
    let second = handled(round(&mut w, &FnTransport(nothing)));
    assert_eq!((second.second_read, second.edges), (true, 0));
    assert_eq!(w.count(disputes), 0);
    assert_eq!(
        verdicts(&w)[1],
        row(&[VENDOR, LEGAL, "none", "undirected", "", ""])
    );
    assert!(held(&w).is_empty());
    // One that ends the account instead agrees that the two cannot both be
    // gone by, and not that the later one settles it. What both reads
    // support is written: the contradiction, and nothing is ended.
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, VENDOR));
    bead(&mut w, &said("2", 9, LEGAL));
    assert_eq!(handled(round(&mut w, &FnTransport(&says))).held, 1);
    let ends = judge_saying(&[("does not renew", "renews by itself", "repl")]);
    let second = handled(round(&mut w, &FnTransport(ends)));
    assert_eq!((second.edges, second.chains), (1, 0));
    assert_eq!(w.count(disputes), 1);
    assert_eq!(
        verdicts(&w)[1],
        row(&[
            VENDOR,
            LEGAL,
            "leadsto",
            "later_to_earlier",
            "repl",
            "second_read_differs"
        ])
    );
    assert!(chain(&w).is_empty());
    assert!(held(&w).is_empty());

    // With no second read, a contradiction is written at once, as it was.
    let mut w = judging("second_read = false");
    bead(&mut w, &said("1", 0, VENDOR));
    bead(&mut w, &said("2", 9, LEGAL));
    let only = handled(round(&mut w, &FnTransport(&says)));
    assert_eq!((only.held, only.edges), (0, 1));
    assert_eq!(w.count(disputes), 1);
}

#[test]
fn a_statement_that_ends_one_memory_and_contradicts_another_is_checked_once() {
    const THURSDAY: &str = "The launch is on Thursday.";
    const BOTH: &str = "Legal says it does not renew. The launch moves to Friday.";
    let says = judge_saying(&[
        ("moves to Friday", "is on Thursday", "repl"),
        ("does not renew", "renews by itself", "!contradicts"),
    ]);
    let world = || {
        let mut w = judging("second_read = true");
        bead(&mut w, &said("1", 0, VENDOR));
        let (thursday, _) = message(&mut w, &said("2", 3, THURSDAY));
        bead(&mut w, &said("3", 9, BOTH));
        let first = handled(round(&mut w, &FnTransport(&says)));
        assert_eq!((first.held, first.edges, first.chains), (2, 0, 0));
        (w, thursday)
    };
    let (mut w, _) = world();
    // The statement waits with both arrows, and is owed one check.
    assert_eq!(
        held(&w),
        [
            row(&[BOTH, "repl", THURSDAY]),
            row(&[BOTH, "!contradicts", VENDOR])
        ]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'second_read'"),
        1
    );
    let second = handled(round(&mut w, &FnTransport(&says)));
    assert_eq!(
        (
            second.second_read,
            second.calls,
            second.chains,
            second.edges
        ),
        (true, 1, 1, 1)
    );
    assert_eq!(chain(&w), [row(&["repl", BOTH, THURSDAY])]);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = '!contradicts'"),
        1
    );
    assert!(held(&w).is_empty());
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls WHERE purpose = 'second_read'"),
        1
    );

    // Erasing the memory one of the arrows is about takes that arrow with
    // it. The statement still waits with the other, and is owed its check.
    let (mut w, thursday) = world();
    erase(&w, thursday);
    assert_eq!(held(&w), [row(&[BOTH, "!contradicts", VENDOR])]);
    let second = handled(round(&mut w, &FnTransport(&says)));
    assert_eq!(
        (second.second_read, second.chains, second.edges),
        (true, 0, 1)
    );
    assert!(held(&w).is_empty());
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
}

#[test]
fn a_chain_has_one_head_and_grows_only_there() {
    let mut w = judging("");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "The launch moves to Friday."));
    let transport = FnTransport(judge_saying(&[
        ("moves to Friday", "is on Thursday", "repl"),
        ("Friday is final", "moves to Friday", "repl"),
        // A statement that arrives late and is older than the one that
        // is current: the current one replaces it too.
        ("was Wednesday at first", "Friday is final", "repl-by"),
        ("Saturday, says ops", "Friday is final", "!contradicts"),
        ("launch is off", "Friday is final", "withdraws"),
    ]));
    // With no second read, an arrow is written by the read that gives it.
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.chains, report.held), (1, 0));
    bead(&mut w, &said("3", 9, "Friday is final, not Thursday."));
    assert_eq!(handled(round(&mut w, &transport)).chains, 1);
    assert_eq!(
        chain(&w),
        [
            row(&[
                "repl",
                "The launch moves to Friday.",
                "The launch is on Thursday."
            ]),
            row(&[
                "repl",
                "Friday is final, not Thursday.",
                "The launch moves to Friday."
            ]),
        ]
    );

    // The late arrival is replaced by the statement that is current, which
    // already replaces one bead: it now replaces two.
    bead(&mut w, &said("4", 2, "It was Wednesday at first."));
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.chains, report.chains_dropped), (1, 0));
    assert_eq!(
        chain(&w)[2],
        row(&[
            "repl",
            "Friday is final, not Thursday.",
            "It was Wednesday at first."
        ])
    );
    assert_eq!(
        verdicts(&w).last().unwrap(),
        &row(&[
            "It was Wednesday at first.",
            "Friday is final, not Thursday.",
            "leadsto",
            "later_to_earlier",
            "repl",
            ""
        ])
    );

    // A contradiction ends nothing: both stay current, and it is an edge
    // between them that has no direction.
    bead(&mut w, &said("5", 15, "Saturday, says ops."));
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.chains, report.edges), (0, 1));
    assert_eq!(
        rows(
            &w,
            "SELECT e.edge_type FROM core_memory.edges AS e WHERE e.arrow = '!contradicts'"
        ),
        [row(&["near"])]
    );
    // A withdrawal grows the chain at its head like a replacement.
    bead(&mut w, &said("6", 20, "The launch is off."));
    assert_eq!(handled(round(&mut w, &transport)).chains, 1);
    assert_eq!(
        chain(&w).last().unwrap(),
        &row(&[
            "withdraws",
            "The launch is off.",
            "Friday is final, not Thursday."
        ])
    );
    // What is current: what nothing has replaced or withdrawn, the
    // statement that contradicted a withdrawn one included. Each bead was
    // ended at most once.
    assert_eq!(
        rows(
            &w,
            "SELECT t.text FROM core_memory.beads AS b
               JOIN core_memory.chunk_text AS t ON t.chunk_id = b.chunk_id
              WHERE NOT EXISTS (SELECT 1 FROM core_memory.edges AS e
                                 WHERE e.to_bead = b.bead_id
                                   AND e.arrow IN ('repl', 'withdraws'))
              ORDER BY b.time_at"
        ),
        [row(&["Saturday, says ops."]), row(&["The launch is off."])]
    );
    assert_eq!(
        w.count(
            "SELECT count(*) FROM (SELECT to_bead FROM core_memory.edges
                                    WHERE arrow IN ('repl', 'withdraws')
                                    GROUP BY to_bead HAVING count(*) > 1) AS twice"
        ),
        0
    );
}

#[test]
fn an_arrow_its_source_cannot_join_is_not_written_and_the_verdict_says_so() {
    let mut w = judging("");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 1, "The budget is forty thousand."));
    bead(&mut w, &said("3", 2, "The owner is Priya."));
    bead(
        &mut w,
        &said("4", 9, "Launch Friday, budget fifty, owner Sam."),
    );
    let transport = FnTransport(judge_saying(&[
        ("Launch Friday, budget", "is on Thursday", "repl"),
        ("Launch Friday, budget", "budget is forty", "repl"),
    ]));
    assert_eq!(handled(round(&mut w, &transport)).chains, 1);
    assert_eq!(chain(&w).len(), 2);

    // A judge that now says the same statement replaces a third bead: it
    // replaces two already. The verdict is stored, and says why no edge
    // was written.
    let third = FnTransport(|request: &ModelRequest| {
        let (listed, new) = shown(request);
        let source = handle(&listed, "Launch Friday, budget").unwrap();
        answer(
            json!({"new": [{"id": new[0]["id"], "unsure": [], "related": [
            {"to": source, "arrow": "repl-by"}]}], "names": []}),
        )
    });
    bead(&mut w, &said("5", 3, "The owner was Priya until now."));
    let report = handled(round(&mut w, &third));
    assert_eq!(
        (report.chains, report.chains_dropped, report.verdicts),
        (0, 1, 4)
    );
    assert_eq!(
        verdicts(&w).last().unwrap(),
        &row(&[
            "The owner was Priya until now.",
            "Launch Friday, budget fifty, owner Sam.",
            "leadsto",
            "later_to_earlier",
            "repl",
            "chain_taken"
        ])
    );
    assert_eq!(chain(&w).len(), 2);

    // And one that says it withdraws a bead, where it already replaces.
    let other = FnTransport(|request: &ModelRequest| {
        let (listed, new) = shown(request);
        let source = handle(&listed, "Launch Friday, budget").unwrap();
        answer(
            json!({"new": [{"id": new[0]["id"], "unsure": [], "related": [
            {"to": source, "arrow": "withdrawn-by"}]}], "names": []}),
        )
    });
    bead(&mut w, &said("6", 4, "Sam was never the owner before."));
    let report = handled(round(&mut w, &other));
    assert_eq!((report.chains, report.chains_dropped), (0, 1));
    assert_eq!(verdicts(&w).last().unwrap()[5], "chain_taken");
    assert_eq!(
        w.count(
            "SELECT count(DISTINCT from_bead) FROM core_memory.edges
              WHERE arrow IN ('repl', 'withdraws')"
        ),
        1
    );
}

#[test]
fn chunks_of_one_memory_become_a_group_and_a_later_part_joins_it() {
    let mut w = judging("");
    // A note the chunker cuts in three.
    let (_, parts) = w.accept(&common::note(
        "plan",
        "Phase one moves read traffic.\n\nPhase two moves the writes.\n\nPhase three retires it.",
    ));
    assert_eq!(parts.len(), 3);
    allow(&w, "acme");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[
        ("Phase two", "Phase one", "same-memory"),
        ("Phase three", "Phase one", "same-memory"),
        ("Phase three", "Phase two", "same-memory"),
        ("Phase four", "Phase one", "same-memory"),
        ("Phase four", "Phase two", "same-memory"),
        ("Phase four", "Phase three", "same-memory"),
    ]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.new_beads,
            report.verdicts,
            report.groups,
            report.edges
        ),
        (3, 3, 1, 0)
    );
    // The judge was shown that the three are pieces of one message.
    let (_, new) = shown(&requests.lock().unwrap()[0]);
    assert_eq!(
        new.iter()
            .map(|m| (m["message"].as_str().unwrap(), m["part"].as_str().unwrap()))
            .collect::<Vec<_>>(),
        [("M1", "1 of 3"), ("M1", "2 of 3"), ("M1", "3 of 3")]
    );
    // One group bead, which contains each of them.
    let groups = |w: &World| {
        rows(
            w,
            "SELECT g.bead_id::text, count(*)::text, g.state
               FROM core_memory.beads AS g
               JOIN core_memory.edges AS e ON e.from_bead = g.bead_id AND e.arrow = 'consists'
              WHERE g.kind = 'group'
              GROUP BY g.bead_id, g.state",
        )
    };
    let made = groups(&w);
    assert_eq!(
        (made.len(), made[0][1].as_str(), made[0][2].as_str()),
        (1, "3", "live")
    );

    // A message that continues the same account joins that group. It is
    // shown the group, and no second one is made.
    w.clock.advance_millis(60_000);
    bead(
        &mut w,
        &said("later", 30, "Phase four was added afterwards."),
    );
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.window_beads, report.groups), (3, 1));
    let (listed, _) = shown(requests.lock().unwrap().last().unwrap());
    assert!(listed.iter().all(|memory| memory["group"] == "G1"));
    let joined = groups(&w);
    assert_eq!(joined.len(), 1);
    assert_eq!(
        (joined[0][0].as_str(), joined[0][1].as_str()),
        (made[0][0].as_str(), "4")
    );
}

#[test]
fn an_account_told_message_after_message_is_one_group_from_one_call() {
    let mut w = judging("");
    // Four messages of one account, and a stored message that began it.
    bead(&mut w, &said("1", 0, "Opening: the migration plan."));
    handled(round(&mut w, &FnTransport(nothing)));
    for (id, minutes, text) in [
        ("2", 5, "Second: we copy the tables."),
        ("3", 6, "Third: we replay the log."),
        ("4", 7, "Fourth: we switch readers."),
        ("5", 8, "Fifth: we retire the old store."),
    ] {
        bead(&mut w, &said(id, minutes, text));
    }
    // The judge joins each to the one it carries on from, and says no
    // more than that.
    let calls = Mutex::new(0_u32);
    let says = judge_saying(&[
        ("Second", "Opening", "same-memory"),
        ("Third", "Second", "same-memory"),
        ("Fourth", "Third", "same-memory"),
        ("Fifth", "Fourth", "same-memory"),
    ]);
    let transport = FnTransport(|request: &ModelRequest| {
        *calls.lock().unwrap() += 1;
        says(request)
    });
    let report = handled(round(&mut w, &transport));
    // One call, with nothing to repair: what is joined is one memory.
    assert_eq!(*calls.lock().unwrap(), 1);
    assert_eq!((report.new_beads, report.groups), (4, 1));
    assert_eq!(
        rows(
            &w,
            "SELECT count(*)::text FROM core_memory.edges AS e
               JOIN core_memory.beads AS g ON g.bead_id = e.from_bead AND g.kind = 'group'
              WHERE e.arrow = 'consists'",
        ),
        [["5"]]
    );
    // Every two of the five that the read was about are one memory: the
    // four new ones with the stored one, and with each other.
    assert_eq!(
        rows(
            &w,
            "SELECT verdict, count(*)::text FROM core_memory.verdicts
              WHERE arrow = 'same-memory' GROUP BY verdict",
        ),
        [["contains", "10"]]
    );
    assert_eq!(
        w.count(
            "SELECT count(*) FROM core_memory.verdicts WHERE arrow IS DISTINCT FROM 'same-memory'"
        ),
        0
    );
}

#[test]
fn joining_two_ends_neither_and_an_arrow_between_them_still_does() {
    for ends_it in [false, true] {
        let mut w = judging("");
        bead(&mut w, &said("1", 0, "First plan uses A."));
        bead(&mut w, &said("2", 5, "Middle part of the plan."));
        handled(round(
            &mut w,
            &FnTransport(judge_saying(&[("Middle", "First", "same-memory")])),
        ));
        bead(&mut w, &said("3", 9, "Last part replaces A."));
        let relates: &'static [_] = if ends_it {
            &[
                ("Last part", "Middle", "same-memory"),
                ("Last part", "First", "repl"),
            ]
        } else {
            &[("Last part", "Middle", "same-memory")]
        };
        let report = handled(round(&mut w, &FnTransport(judge_saying(relates))));
        assert_eq!(report.chains, u32::from(ends_it));
        // The three are one memory either way. Only the arrow ends one.
        assert_eq!(
            w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'consists'"),
            3
        );
        assert_eq!(
            current(&w).contains(&row(&["First plan uses A."])),
            !ends_it
        );
    }
}

#[test]
fn a_join_across_more_than_a_day_is_sent_back_and_nothing_of_it_stored() {
    // A microsecond over a day, as the store holds the times; and a first
    // and last more than a day apart, joined only through the one between.
    type Case = (
        &'static [&'static str],
        &'static [(&'static str, &'static str, &'static str)],
    );
    let cases: [Case; 2] = [
        (
            &["2026-10-01T12:00:00Z", "2026-10-02T12:00:00.000001Z"],
            &[("Second", "First", "same-memory")],
        ),
        (
            &[
                "2026-10-01T00:00:00Z",
                "2026-10-01T18:00:00Z",
                "2026-10-02T12:00:00Z",
            ],
            &[
                ("Second", "First", "same-memory"),
                ("Third", "Second", "same-memory"),
            ],
        ),
    ];
    for (times, relates) in cases {
        let mut w = judging("");
        for (n, (at, name)) in times.iter().zip(["First", "Second", "Third"]).enumerate() {
            bead(
                &mut w,
                &said_at(&n.to_string(), at, &format!("{name} of the account.")),
            );
        }
        let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
        let says = judge_saying(relates);
        // The judge joins them, and gives nothing when told it may not.
        let transport = FnTransport(|request: &ModelRequest| {
            let mut requests = requests.lock().unwrap();
            requests.push(request.clone());
            if requests.len() == 1 {
                says(request)
            } else {
                nothing(request)
            }
        });
        let report = handled(round(&mut w, &transport));
        assert_eq!(report.reply_faults, [Fault::Group], "{times:?}");
        assert_eq!(report.groups, 0, "{times:?}");
        assert!(
            requests.lock().unwrap()[1]
                .user
                .contains("were written more than a day apart"),
            "{times:?}"
        );
        assert_eq!(
            w.count("SELECT count(*) FROM core_memory.verdicts WHERE arrow = 'same-memory'"),
            0,
            "{times:?}"
        );
    }
}

#[test]
fn a_recorded_group_in_the_reply_lets_no_two_new_tellings_join_with_it() {
    let mut w = judging("");
    bead(
        &mut w,
        &said_at("1", "2026-10-01T00:00:00Z", "Recorded alpha."),
    );
    bead(
        &mut w,
        &said_at("2", "2026-10-01T00:01:00Z", "Recorded beta."),
    );
    let began = judge_saying(&[("Recorded beta", "Recorded alpha", "same-memory")]);
    assert_eq!(handled(round(&mut w, &FnTransport(began))).groups, 1);
    for (id, at, text) in [
        ("3", "2026-10-01T00:02:00Z", "Fresh alpha."),
        ("4", "2026-10-01T18:02:00Z", "Fresh beta."),
        ("5", "2026-10-02T12:02:00Z", "Fresh gamma."),
    ] {
        bead(&mut w, &said_at(id, at, text));
    }
    // The judge runs the three on from the group, each within a day of
    // the one before. Told it may not, it leaves the last one out.
    let calls = Mutex::new(0_u32);
    let all = judge_saying(&[
        ("Fresh alpha", "Recorded beta", "same-memory"),
        ("Fresh beta", "Fresh alpha", "same-memory"),
        ("Fresh gamma", "Fresh beta", "same-memory"),
    ]);
    let near = judge_saying(&[
        ("Fresh alpha", "Recorded beta", "same-memory"),
        ("Fresh beta", "Fresh alpha", "same-memory"),
    ]);
    let transport = FnTransport(|request: &ModelRequest| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            all(request)
        } else {
            near(request)
        }
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!(report.reply_faults, [Fault::Group]);
    // The two near ones still join the group that was recorded.
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.beads WHERE kind = 'group'"),
        1
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'consists'"),
        4
    );
    assert_eq!(
        w.count(
            "SELECT count(*) FROM core_memory.verdicts AS v
               JOIN core_memory.chunk_text AS e ON e.chunk_id = v.earlier_bead
               JOIN core_memory.chunk_text AS l ON l.chunk_id = v.later_bead
              WHERE v.arrow = 'same-memory'
                AND e.text = 'Fresh alpha.' AND l.text = 'Fresh gamma.'"
        ),
        0
    );
}

#[test]
fn a_part_of_a_whole_is_an_edge_and_makes_no_group() {
    let mut w = judging("");
    let agenda = bead(&mut w, &said("1", 0, "Agenda: budget, hiring, offsite."));
    let item = bead(&mut w, &said("2", 3, "On hiring: we open two roles."));
    let says = judge_saying(&[("On hiring", "Agenda", "pt-of")]);
    let report = handled(round(&mut w, &FnTransport(says)));
    assert_eq!((report.edges, report.groups), (1, 0));
    let edges: Vec<(String, String, uuid::Uuid, uuid::Uuid)> =
        w.db.connect()
            .query(
                "SELECT edge_type, arrow, from_bead, to_bead FROM core_memory.edges",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3)))
            .collect();
    assert_eq!(
        edges,
        [(
            "contains".to_string(),
            "has-pt".to_string(),
            agenda.0,
            item.0
        )]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.beads WHERE kind = 'group'"),
        0
    );
}

#[test]
fn two_writers_at_once_cannot_give_one_statement_two_arrows() {
    let mut w = judging("");
    let first_head = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let second_head = bead(&mut w, &said("2", 1, "The budget is forty thousand."));
    let source = bead(&mut w, &said("3", 2, "Launch Friday, budget fifty."));
    handled(round(&mut w, &FnTransport(nothing)));
    let insert = |seq: i64, arrow: &str, to: BeadId| {
        format!(
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                 to_bead, call_id, created_at)
             SELECT 'w1', {seq}, 'leadsto', '{arrow}', '{}', '{}', r.call_id, now()
               FROM core_memory.judge_reads AS r LIMIT 1",
            source.0, to.0
        )
    };
    // The owner writes one arrow and has not committed. Another writer,
    // without the workspace's lock, gives the same statement the other.
    let mut first = postgres::Client::connect(&w.db.url, postgres::NoTls).unwrap();
    let mut tx = first.transaction().unwrap();
    tx.batch_execute(&insert(900001, "repl", first_head))
        .unwrap();
    let url = w.db.url.clone();
    let other = insert(900002, "withdraws", second_head);
    let second = std::thread::spawn(move || {
        let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        client
            .batch_execute(&other)
            .map_err(|e| e.as_db_error().unwrap().message().to_string())
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    tx.commit().unwrap();
    // It waited for the first, and then saw it.
    let refused = second.join().unwrap().unwrap_err();
    assert!(
        refused.contains("ends at most two beads, with one arrow"),
        "{refused}"
    );
}

#[test]
fn a_name_link_is_two_ranges_and_points_into_both_chunks() {
    let mut w = judging("");
    let first = bead(&mut w, &said("1", 0, "Ask Priya Raman about the export."));
    let second = bead(&mut w, &said("2", 4, "Done, PR says an hour."));
    let transport = FnTransport(|request: &ModelRequest| {
        let (_, new) = shown(request);
        answer(json!({"new": [
            {"id": new[0]["id"], "related": [], "unsure": []},
            {"id": new[1]["id"], "related": [], "unsure": ["N1"]},
        ], "names": [{"a": "N2", "a_name": "PR", "b": "N1", "b_name": "Priya Raman"}]}))
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.names, report.names_rejected, report.verdicts),
        (1, 0, 1)
    );
    let link =
        w.db.connect()
            .query_one(
                "SELECT a_bead, a_start, a_end, b_bead, b_start, b_end FROM core_memory.name_links",
                &[],
            )
            .unwrap();
    assert_eq!(
        (
            link.get::<_, uuid::Uuid>(0),
            link.get::<_, i64>(1),
            link.get::<_, i64>(2),
            link.get::<_, uuid::Uuid>(3),
            link.get::<_, i64>(4),
            link.get::<_, i64>(5),
        ),
        // A link's ends are in the order of their beads' IDs.
        if first < second {
            (first.0, 4, 15, second.0, 6, 8)
        } else {
            (second.0, 6, 8, first.0, 4, 15)
        }
    );
    // No name is copied anywhere: the link is IDs and offsets.
    assert_eq!(
        verdicts(&w),
        [row(&[
            "Ask Priya Raman about the export.",
            "Done, PR says an hour.",
            "unsure",
            "undirected",
            "",
            ""
        ])]
    );
}

/// Admits a one-chunk message and returns its event and its bead.
fn message(w: &mut World, event: &SourceEvent) -> (EventId, BeadId) {
    let (event_id, chunks) = w.accept(event);
    assert_eq!(chunks.len(), 1);
    (event_id, BeadId(chunks[0].0))
}

fn erase(w: &World, event: EventId) {
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'owner')",
            &[&event.0],
        )
        .unwrap();
}

/// The texts of the beads nothing has replaced or withdrawn.
fn current(w: &World) -> Vec<Vec<String>> {
    rows(
        w,
        "SELECT t.text FROM core_memory.beads AS b
           JOIN core_memory.chunk_text AS t ON t.chunk_id = b.chunk_id
          WHERE b.state = 'live'
            AND NOT EXISTS (SELECT 1 FROM core_memory.edges AS e
                             WHERE e.to_bead = b.bead_id AND e.arrow IN ('repl', 'withdraws'))
          ORDER BY b.seq",
    )
}

#[test]
fn erasing_a_message_removes_what_was_said_about_it_and_leaves_the_chain_as_it_was() {
    let mut w = judging("");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let (middle, _) = message(&mut w, &said("2", 5, "The launch moves to Friday."));
    let (head, _) = message(&mut w, &said("3", 9, "Friday is final."));
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[
        ("moves to Friday", "is on Thursday", "repl"),
        ("Friday is final", "moves to Friday", "repl"),
        ("Friday is final", "is on Thursday", "see"),
    ]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.verdicts, report.chains, report.edges), (3, 2, 1));
    assert_eq!(current(&w), [row(&["Friday is final."])]);

    // The middle of the chain is erased. Every verdict about it goes: its
    // columns were computed from what it said.
    erase(&w, middle);
    assert_eq!(
        verdicts(&w),
        [row(&[
            "The launch is on Thursday.",
            "Friday is final.",
            "near",
            "undirected",
            "see",
            ""
        ])]
    );
    // Its edges stay, as IDs, so what it replaced is not current again.
    assert_eq!(
        chain(&w),
        [
            row(&["repl", "", "The launch is on Thursday."]),
            row(&["repl", "Friday is final.", ""])
        ]
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 3);
    assert_eq!(current(&w), [row(&["Friday is final."])]);
    // A consumer is told of the erasure. It still gets the edges, which
    // name a bead it no longer has.
    let changes = w.changes();
    let kinds: Vec<&str> = changes.iter().map(kind_of).collect();
    assert_eq!(
        kinds,
        [
            "event", "event", "verdict", "edge", "edge", "edge", "erasure"
        ]
    );

    // The next read is shown what is left: the first statement, still
    // marked as replaced, and the one that is current.
    bead(&mut w, &said("4", 12, "When is the launch again?"));
    handled(round(&mut w, &transport));
    let (listed, _) = shown(requests.lock().unwrap().last().unwrap());
    assert_eq!(
        listed
            .iter()
            .map(|m| (m["text"].as_str().unwrap(), m["current"].as_bool()))
            .collect::<Vec<_>>(),
        [
            ("The launch is on Thursday.", Some(false)),
            ("Friday is final.", None)
        ]
    );

    // The head is erased. The chain's head is now a bead that is gone,
    // and nothing it stood on comes back as current.
    erase(&w, head);
    assert_eq!(
        chain(&w),
        [
            row(&["repl", "", "The launch is on Thursday."]),
            row(&["repl", "", ""])
        ]
    );
    assert_eq!(current(&w), [row(&["When is the launch again?"])]);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 3);
    assert_eq!(
        verdicts(&w),
        [row(&[
            "The launch is on Thursday.",
            "When is the launch again?",
            "none",
            "undirected",
            "",
            ""
        ])]
    );
    // No table holds a word of what was erased.
    for word in ["moves to Friday", "Friday is final"] {
        assert_eq!(
            w.count(&format!(
                "SELECT count(*) FROM core_memory.chunk_text WHERE text LIKE '%{word}%'"
            )),
            0
        );
    }
}

#[test]
fn erasing_reaches_name_links_held_arrows_and_groups() {
    let mut w = judging("second_read = true");
    let (asked, _) = message(&mut w, &said("1", 0, "Ask Priya Raman about the export."));
    let (answered, _) = message(&mut w, &said("2", 1, "PR says the export takes an hour."));
    let (corrected, _) = message(&mut w, &said("3", 2, "PR says the export takes two hours."));
    let transport = FnTransport(|request: &ModelRequest| {
        let (_, new) = shown(request);
        if new.len() < 3 {
            return nothing(request);
        }
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "related": [{"to": "N1", "arrow": "same-memory"}], "unsure": []},
            {"id": "N3", "unsure": [], "related": [
                {"to": "N2", "arrow": "repl"}]},
        ], "names": [{"a": "N2", "a_name": "PR", "b": "N1", "b_name": "Priya Raman"},
                     {"a": "N3", "a_name": "PR", "b": "N1", "b_name": "Priya Raman"}]}))
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.names, report.groups, report.held), (2, 1, 1));
    let counts = |w: &World| {
        (
            w.count("SELECT count(*) FROM core_memory.name_links"),
            w.count("SELECT count(*) FROM core_memory.pending_chains"),
            w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'second_read'"),
            w.count(
                "SELECT count(*) FROM core_memory.beads WHERE kind = 'group' AND state = 'live'",
            ),
        )
    };
    assert_eq!(counts(&w), (2, 1, 1, 1));

    // A bead a held arrow would end is erased: the arrow is no longer
    // held, and its second read no longer owed. One name link pointed into the
    // erased chunk. The group keeps its other member.
    erase(&w, answered);
    assert_eq!(counts(&w), (1, 0, 0, 1));
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    // The group goes with its last live member, and the other link with
    // the chunk it pointed into.
    erase(&w, asked);
    assert_eq!(counts(&w), (0, 0, 0, 0));
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.beads WHERE kind = 'group' AND state = 'erased'"),
        1
    );
    // The edges of the group stay, as IDs.
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'consists'"),
        2
    );
    let _ = corrected;
}

#[test]
fn nothing_is_stored_about_a_bead_erased_or_stopped_while_the_judge_was_reading() {
    let mut w = judging("");
    w.store.enroll_scope("beta", "w1").unwrap();
    allow(&w, "beta");
    let (gone, _) = message(&mut w, &said("1", 0, "Erased while it was read."));
    bead(&mut w, &said("2", 1, "Kept."));
    bead(
        &mut w,
        &said_in("beta", "1", 2, "Its scope is paused meanwhile."),
    );
    let url = w.db.url.clone();
    // The judge relates all three. While it does, one is erased and the
    // scope of another is paused.
    let transport = FnTransport(move |_: &ModelRequest| {
        let mut host = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        host.execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'owner')",
            &[&gone.0],
        )
        .unwrap();
        host.batch_execute("SELECT core_memory.set_scope_state('beta', 'paused')")
            .unwrap();
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "related": [{"to": "N1", "arrow": "see"}], "unsure": []},
            {"id": "N3", "related": [{"to": "N1", "arrow": "see"}, {"to": "N2", "arrow": "see"}],
             "unsure": []},
        ], "names": [{"a": "N2", "a_name": "Kept", "b": "N1", "b_name": "Erased"}]}))
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.judged,
            report.verdicts,
            report.dropped,
            report.edges,
            report.names
        ),
        (1, 0, 3, 0, 0)
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 0);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 0);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.name_links"), 0);
    // The call is on record as made, and as answered.
    assert_eq!(
        rows(&w, "SELECT r.result FROM core_memory.outbound_results AS r"),
        [row(&["accepted"])]
    );
    // The paused scope's bead keeps its work, put back in the queue: a
    // lease left on it would keep every judge out of the workspace. It is
    // judged once its scope is active again, against the bead that was
    // kept.
    assert_eq!(
        rows(
            &w,
            "SELECT scope, state, attempts::text, problem FROM core_memory.work"
        ),
        [row(&["beta", "ready", "0", "scope_not_active"])]
    );
    w.store
        .set_scope_state("beta", core_memory_core::store::ScopeState::Active)
        .unwrap();
    let report = handled(round(&mut w, &FnTransport(nothing)));
    assert_eq!(
        (report.new_beads, report.window_beads, report.verdicts),
        (1, 1, 1)
    );
}

#[test]
fn a_reply_that_breaks_the_rules_is_repaired_once_and_then_each_bead_is_read_alone() {
    let mut w = judging("");
    for (id, text) in [("1", "One."), ("2", "Two.")] {
        bead(&mut w, &said(id, 0, text));
    }
    let both = json!({"new": [
        {"id": "N1", "related": [], "unsure": []},
        {"id": "N2", "related": [{"to": "N1", "arrow": "see"}], "unsure": []},
    ], "names": []});
    let transport = ScriptedTransport::new(vec![
        // The second bead is not answered for.
        answer(json!({"new": [{"id": "N1", "related": [], "unsure": []}], "names": []})),
        answer(both),
    ]);
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.calls, report.judged, report.verdicts, report.problem),
        (2, 2, 1, None)
    );
    // The repair put it right, and the round still says what was wrong.
    assert_eq!(report.reply_faults, [Fault::MissingEntry]);
    let requests = transport.requests();
    assert!(requests[1].user.starts_with(&requests[0].user));
    assert!(
        requests[1]
            .user
            .contains("Your previous reply was rejected:\n- no entry for N2")
    );
    assert_eq!(
        rows(
            &w,
            "SELECT o.attempt::text, (o.repairs IS NOT NULL)::text, r.result
               FROM core_memory.outbound_calls AS o
               JOIN core_memory.outbound_results AS r USING (call_id) ORDER BY o.seq"
        ),
        [
            row(&["1", "false", "rejected"]),
            row(&["2", "true", "accepted"])
        ]
    );

    // A judge that never answers for its beads. After the repair fails,
    // each bead is read on its own, so that one cannot hold another back.
    w.clock.advance_millis(60_000);
    for (id, text) in [("3", "Three."), ("4", "Four.")] {
        bead(&mut w, &said(id, 30, text));
    }
    let silent = FnTransport(|_: &ModelRequest| answer(json!({"new": [], "names": []})));
    let report = handled(round(&mut w, &silent));
    assert_eq!(
        (report.new_beads, report.calls, report.problem),
        (2, 2, Some("reply_invalid"))
    );
    assert_eq!(report.reply_faults, [Fault::MissingEntry]);
    assert_eq!(
        rows(
            &w,
            "SELECT state, alone::text, attempts::text, problem FROM core_memory.work"
        ),
        [
            row(&["ready", "true", "1", "reply_invalid"]),
            row(&["ready", "true", "1", "reply_invalid"])
        ]
    );
    assert_eq!(round(&mut w, &silent), JudgeRound::Idle);
    let mut alone = 0;
    for _ in 0..12 {
        match round(&mut w, &silent) {
            JudgeRound::Handled(report) => {
                assert_eq!(report.new_beads, 1, "one bead to a read from now on");
                alone += 1;
            }
            JudgeRound::Idle => w.clock.advance_millis(1_500),
        }
    }
    // Two more attempts for each, and then they are set aside.
    assert_eq!(alone, 4);
    let counts = w.store.work_counts(Purpose::Judge).unwrap();
    assert_eq!((counts.ready, counts.leased, counts.failed), (0, 0, 2));
    assert_eq!(counts.problems, [("reply_invalid".to_string(), 2)]);
    // No judgment was stored for them, and no pair of theirs is a no.
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 1);
    // An operator puts them back.
    let now = w.clock.now();
    assert_eq!(w.store.retry_failed_reads(Some("acme"), now).unwrap(), 2);
    let report = handled(round(&mut w, &FnTransport(nothing)));
    assert_eq!((report.new_beads, report.judged), (1, 1));
}

#[test]
fn a_call_that_fails_is_recorded_and_a_bead_the_judge_declines_alone_is_set_aside() {
    let mut w = judging("");
    // A bead from before, so that a bead read alone has one to be read
    // with. By itself it had none, and no call was made for it.
    bead(&mut w, &said("0", 0, "Zero."));
    let report = handled(round(&mut w, &FnTransport(nothing)));
    assert_eq!(
        (report.calls, report.problem),
        (0, Some("nothing_to_compare"))
    );
    bead(&mut w, &said("1", 1, "One."));
    bead(&mut w, &said("2", 2, "Two."));
    let declined = || {
        Err(TransportError::Refused {
            message: "the model declined".into(),
        })
    };
    let transport = ScriptedTransport::new(vec![
        Err(TransportError::Transient {
            message: "overloaded".into(),
            retry_after_ms: Some(5_000),
        }),
        // Declined with two new beads: either may be the reason, so each
        // is tried alone.
        declined(),
        declined(),
        nothing(&ModelRequest {
            system: String::new(),
            user: r#"{"memories":[{"id":"N1"}],"new":["N1"]}"#.into(),
            stable_cuts: Vec::new(),
            response_schema: Value::Null,
            enforce_schema: true,
            max_output_tokens: 0,
        }),
    ]);
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.calls, report.problem),
        (1, Some("provider_unavailable"))
    );
    w.clock.advance_millis(4_000);
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    w.clock.advance_millis(1_000);
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.new_beads, report.problem),
        (2, Some("model_refused"))
    );
    w.clock.advance_millis(1_000);
    // Alone, the first is declined again and is set aside at once.
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.new_beads, report.problem),
        (1, Some("model_refused"))
    );
    // The second is judged, alone: the first is waiting no more, but it
    // was not judged either, so it is not shown beside it.
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.new_beads,
            report.window_beads,
            report.judged,
            report.problem
        ),
        (1, 1, 1, None)
    );
    assert_eq!(
        rows(
            &w,
            "SELECT state, attempts::text, problem FROM core_memory.work"
        ),
        [row(&["failed", "3", "model_refused"])]
    );
    assert_eq!(
        rows(
            &w,
            "SELECT r.result FROM core_memory.outbound_calls AS o
               JOIN core_memory.outbound_results AS r USING (call_id) ORDER BY o.seq"
        ),
        [
            row(&["not_sent"]),
            row(&["refused"]),
            row(&["refused"]),
            row(&["accepted"])
        ]
    );
}

fn claim(w: &World, max_new: u32) -> JudgeClaim {
    let now = w.clock.now();
    JudgeClaim {
        now,
        lease_until: now.plus_millis(60_000),
        max_new,
        max_attempts: 3,
        within_ms: 3_600_000,
        wait_for_reads_ms: None,
        check_after_ms: 0,
    }
}

#[test]
fn one_judge_reads_in_a_workspace_at_a_time_and_a_bead_is_handed_out_only_so_often() {
    let mut w = judging("");
    for (id, text) in [("1", "One."), ("2", "Two."), ("3", "Three.")] {
        bead(&mut w, &said(id, 0, text));
    }
    w.clock.advance_millis(10);
    w.store.create_workspace("w2").unwrap();
    w.store.enroll_scope("other", "w2").unwrap();
    allow(&w, "other");
    bead(&mut w, &said_in("other", "1", 0, "In another workspace."));

    // The work that has waited longest is the first workspace's. Two of
    // its beads are taken, and the third must wait: a second judge in the
    // same workspace would read pairs the first is reading.
    let first = w.store.claim_judgment(&claim(&w, 2)).unwrap().unwrap();
    let JudgeWork::Window(taken) = &first.work else {
        panic!("not a window read");
    };
    assert_eq!(
        (first.workspace.as_str(), taken.len(), taken[0].attempts),
        ("w1", 2, 1)
    );
    let second = w.store.claim_judgment(&claim(&w, 2)).unwrap().unwrap();
    assert_eq!(second.workspace, "w2");
    // Each workspace has its own key for the IDs of what a judge makes.
    assert_ne!(first.id_key, second.id_key);
    assert!(w.store.claim_judgment(&claim(&w, 2)).unwrap().is_none());
    assert_eq!(w.store.work_counts(Purpose::Judge).unwrap().ready, 1);

    // Both judges die. Their work is handed out again when the lease has
    // run out, three times in all, and then set aside.
    for attempt in 2..=3 {
        w.clock.advance_millis(60_001);
        let again = w.store.claim_judgment(&claim(&w, 2)).unwrap().unwrap();
        let JudgeWork::Window(taken) = &again.work else {
            panic!("not a window read");
        };
        assert!(
            taken.iter().any(|bead| bead.attempts == attempt),
            "{taken:?}"
        );
        w.store.claim_judgment(&claim(&w, 2)).unwrap().unwrap();
    }
    w.clock.advance_millis(60_001);
    // What is left to hand out is the bead that was never taken with the
    // other two.
    let rest = w.store.claim_judgment(&claim(&w, 2)).unwrap();
    let handed: usize = match rest.map(|batch| batch.work) {
        Some(JudgeWork::Window(taken)) => taken.len(),
        _ => 0,
    };
    assert!(handed <= 1);
    assert!(
        w.count(
            "SELECT count(*) FROM core_memory.work
              WHERE kind = 'judge' AND state = 'failed' AND attempts = 3
                AND problem = 'attempts_spent'"
        ) >= 3
    );
}

#[test]
fn a_bead_that_arrives_late_meets_the_beads_after_it_and_no_pair_is_read_twice() {
    // One new bead to a read and a window of an hour, so that each step
    // can be told apart.
    let mut w = judging("max_new_beads = 1\nwindow_ms = 3600000");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    let texts = |memories: &[Value]| -> Vec<String> {
        memories
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    };
    let read = |w: &mut World| {
        let report = handled(round(w, &transport));
        let (listed, new) = shown(requests.lock().unwrap().last().unwrap());
        (texts(&listed), texts(&new), report.verdicts)
    };
    // A bead with no other to be read with is settled without a call.
    let alone = |w: &mut World| {
        let sent = requests.lock().unwrap().len();
        let report = handled(round(w, &transport));
        assert_eq!(
            (report.calls, report.verdicts, report.problem),
            (0, 0, Some("nothing_to_compare"))
        );
        assert_eq!(requests.lock().unwrap().len(), sent);
    };

    bead(&mut w, &said("a", 10, "a"));
    bead(&mut w, &said("b", 20, "b"));
    // The first comes up while the second still waits its turn, so it has
    // none to be read with. The second is then shown the first.
    alone(&mut w);
    assert_eq!(
        read(&mut w),
        (vec!["a".to_string()], vec!["b".to_string()], 1)
    );

    // A message written between the two arrives after both. It is read
    // against the one before it and the one after it.
    bead(&mut w, &said("c", 15, "c"));
    assert_eq!(
        read(&mut w),
        (
            vec!["a".to_string(), "b".to_string()],
            vec!["c".to_string()],
            2
        )
    );
    // In the verdict the pair is in the order of the times, whichever of
    // the two was new.
    assert_eq!(
        verdicts(&w).last().unwrap(),
        &row(&["c", "b", "none", "undirected", "", ""])
    );
    // A message more than the window away from all of them meets none.
    bead(&mut w, &said("d", 200, "d"));
    alone(&mut w);
    bead(&mut w, &said("e", 30, "e"));
    assert_eq!(
        read(&mut w),
        (
            vec!["a".to_string(), "c".to_string(), "b".to_string()],
            vec!["e".to_string()],
            3
        )
    );
    // Every pair within the window was read, and each once.
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 6);
    assert_eq!(
        w.count(
            "SELECT count(*) FROM (
                 SELECT DISTINCT least(earlier_bead, later_bead), greatest(earlier_bead, later_bead)
                   FROM core_memory.verdicts) AS pairs"
        ),
        6
    );
}

#[test]
fn with_no_limit_in_time_the_nearest_beads_are_shown_however_long_ago() {
    // One new bead to a read and the two nearest shown. No `window_ms`.
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 2\nmax_conflict_beads = 0");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    let texts = |memories: &[Value]| -> Vec<String> {
        memories
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    };
    let read = |w: &mut World| {
        handled(round(w, &transport));
        let (listed, new) = shown(requests.lock().unwrap().last().unwrap());
        (texts(&listed), texts(&new))
    };
    bead(&mut w, &said("a", 10, "a"));
    bead(&mut w, &said("b", 20, "b"));
    bead(&mut w, &said("c", 30, "c"));
    assert_eq!(handled(round(&mut w, &transport)).calls, 0);
    assert_eq!(read(&mut w), (vec!["a".to_string()], vec!["b".to_string()]));
    assert_eq!(
        read(&mut w),
        (
            vec!["a".to_string(), "b".to_string()],
            vec!["c".to_string()]
        )
    );
    // Forty days on, a message is still read with the two before it: how
    // many are shown is the only limit.
    bead(&mut w, &said_at("d", "2026-12-05T12:00:00Z", "d"));
    assert_eq!(
        read(&mut w),
        (
            vec!["b".to_string(), "c".to_string()],
            vec!["d".to_string()]
        )
    );
    // And one written long before them all, arriving late, with the two
    // after it.
    bead(&mut w, &said_at("e", "2026-09-01T12:00:00Z", "e"));
    assert_eq!(
        read(&mut w),
        (
            vec!["a".to_string(), "b".to_string()],
            vec!["e".to_string()]
        )
    );
}

#[test]
fn a_window_is_found_among_a_bounded_number_of_the_nearest_beads() {
    // One bead shown, so the fifty nearest in time are read to find it.
    let world = |waiting: u32| {
        let mut w = judging("max_new_beads = 1\nmax_window_beads = 1\nmax_conflict_beads = 0");
        let transport = FnTransport(nothing);
        bead(&mut w, &said("a", 0, "a"));
        assert_eq!(handled(round(&mut w, &transport)).calls, 0);
        // The last message arrives first, then those written before it,
        // which wait their own turn and are shown to nobody until then.
        bead(&mut w, &said("z", 700, "z"));
        w.clock.advance_millis(1);
        for n in 0..waiting {
            bead(&mut w, &said(&format!("m{n}"), 600 + n, "m"));
        }
        handled(round(&mut w, &transport))
    };
    // Forty wait between the two: the read goes past them and finds `a`.
    let near = world(40);
    assert_eq!((near.calls, near.verdicts), (1, 1));
    // Sixty: the fifty nearest all wait, and the read stops there. The
    // message is settled with nothing beside it, as when nothing is near.
    let far = world(60);
    assert_eq!(
        (far.calls, far.verdicts, far.problem),
        (0, 0, Some("nothing_to_compare"))
    );
}

#[test]
fn the_window_is_the_nearest_beads_up_to_its_limits_and_open_disputes_come_first() {
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 3\nmax_conflict_beads = 2");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[(
        "Saturday, says ops",
        "The launch is on Friday",
        "!contradicts",
    )]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let listed = |requests: &Mutex<Vec<ModelRequest>>| -> Vec<String> {
        shown(requests.lock().unwrap().last().unwrap())
            .0
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    };
    // A contradiction, early in the day.
    bead(&mut w, &said("1", 0, "The launch is on Friday."));
    handled(round(&mut w, &transport));
    bead(&mut w, &said("2", 1, "Saturday, says ops."));
    assert_eq!(handled(round(&mut w, &transport)).edges, 1);
    // Then five messages about other things, hours later.
    for n in 0..5u32 {
        bead(
            &mut w,
            &said(
                &format!("later-{n}"),
                300 + n,
                &format!("Other business {n}."),
            ),
        );
        handled(round(&mut w, &transport));
    }
    // The last of them was shown both sides of the open contradiction,
    // and of the rest the nearest and the one before it. Three is the
    // limit, and a window keeps its start: the read before this one opened
    // with that one, so this one does too, one bead over.
    assert_eq!(
        listed(&requests),
        [
            "The launch is on Friday.",
            "Saturday, says ops.",
            "Other business 2.",
            "Other business 3."
        ]
    );
    // Both sides are current: neither replaced the other.
    let (memories, _) = shown(requests.lock().unwrap().last().unwrap());
    assert!(memories[..2].iter().all(|m| m.get("current").is_none()));

    // With no room kept for disputes, the three nearest in time.
    w.engine = common::engine_with(
        &judge_config(
            "second_read = false\nmax_new_beads = 1\nmax_window_beads = 3\nmax_conflict_beads = 0",
            "",
        ),
        &w.clock,
    );
    bead(&mut w, &said("last", 310, "One more."));
    handled(round(&mut w, &transport));
    assert_eq!(
        listed(&requests),
        [
            "Other business 2.",
            "Other business 3.",
            "Other business 4."
        ]
    );
    // And a limit on the bytes shown beside the new bead: the nearest
    // that fit, and no further.
    w.engine = common::engine_with(
        &judge_config(
            "second_read = false\nmax_new_beads = 1\nmax_conflict_beads = 0\nmax_window_bytes = 40",
            "",
        ),
        &w.clock,
    );
    bead(&mut w, &said("very last", 311, "And another."));
    handled(round(&mut w, &transport));
    assert_eq!(listed(&requests), ["Other business 4.", "One more."]);
    // The receipt counts the content that was shown, the new bead's too.
    assert_eq!(
        w.count("SELECT bytes_sent FROM core_memory.outbound_calls ORDER BY seq DESC LIMIT 1"),
        ("Other business 4.".len() + "One more.".len() + "And another.".len()) as i64
    );
}

/// What the reads since `from` were shown beside their new bead: the
/// number of the first statement and how many.
fn windows(requests: &Mutex<Vec<ModelRequest>>, from: usize) -> Vec<(u32, usize)> {
    requests.lock().unwrap()[from..]
        .iter()
        .map(|request| {
            let (listed, _) = shown(request);
            let first = listed[0]["text"].as_str().unwrap();
            let first = first.trim_start_matches("Statement ").trim_end_matches('.');
            (first.parse().unwrap(), listed.len())
        })
        .collect()
}

#[test]
fn a_window_keeps_its_start_where_the_source_says_only_the_day() {
    // Every statement has the one time of its day, so only the order they
    // arrived in says which are the latest.
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 6\nmax_conflict_beads = 0");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    for n in 0..14 {
        let text = format!("Statement {n}.");
        let mut event = serde_json::to_value(said(&format!("m{n}"), n, &text)).unwrap();
        event["occurred_at"]["precision"] = json!("day");
        bead(&mut w, &serde_json::from_value(event).unwrap());
        handled(round(&mut w, &transport));
    }
    assert_eq!(
        rows(
            &w,
            "SELECT count(DISTINCT time_at)::text FROM core_memory.beads"
        ),
        [["1"]]
    );
    assert_eq!(
        windows(&requests, 5),
        [
            (0, 6),
            (0, 7),
            (0, 8),
            (3, 6),
            (3, 7),
            (3, 8),
            (6, 6),
            (6, 7)
        ]
    );
}

#[test]
fn a_window_keeps_its_start_for_new_beads_of_two_times() {
    // Two beads are new at once, a minute apart, and every stored bead has
    // the time of the first. As many of those as a window may hold, then
    // more: the window opens where the read before it opened.
    for (stored, kept) in [(8, 0), (11, 3)] {
        let mut w = judging("max_new_beads = 2\nmax_window_beads = 6\nmax_conflict_beads = 0");
        let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
        let transport = FnTransport(|request: &ModelRequest| {
            requests.lock().unwrap().push(request.clone());
            nothing(request)
        });
        let say = |w: &mut World, n: u32, minutes: u32| {
            bead(
                w,
                &said(&format!("m{n}"), minutes, &format!("Statement {n}.")),
            );
        };
        for n in 0..stored {
            say(&mut w, n, 10);
            handled(round(&mut w, &transport));
        }
        let before = requests.lock().unwrap().len();
        say(&mut w, stored, 10);
        say(&mut w, stored + 1, 11);
        handled(round(&mut w, &transport));
        assert_eq!(windows(&requests, before), [(kept, 8)], "{stored} stored");
    }
}

#[test]
fn a_window_the_bytes_keep_from_its_start_holds_the_nearest() {
    let mut w = judging(
        "max_new_beads = 1\nmax_window_beads = 6\nmax_conflict_beads = 0\nmax_window_bytes = 7",
    );
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    // One byte each.
    for n in 0..9u32 {
        bead(&mut w, &said(&format!("m{n}"), 10 + n, &n.to_string()));
        handled(round(&mut w, &transport));
    }
    // From the first, the last read would pass seven bytes: the nearest
    // six, not the seven that fit.
    assert_eq!(windows(&requests, 5), [(0, 6), (0, 7), (2, 6)]);
}

#[test]
fn a_late_arrival_keeps_no_start_where_what_is_later_lies_beyond_window_ms() {
    // Two later statements are judged first, further off than `window_ms`
    // from what arrives after them. The last of those arrivals names the
    // later of the two, which is then shown with it.
    for (names, window) in [(false, (1, 6)), (true, (2, 6))] {
        let mut w = judging(
            "max_new_beads = 1\nmax_window_beads = 6\nmax_conflict_beads = 0\nwindow_ms = 1200000",
        );
        let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
        let transport = FnTransport(|request: &ModelRequest| {
            requests.lock().unwrap().push(request.clone());
            nothing(request)
        });
        for (id, at) in [("neighbor", "13:59"), ("anchor", "14:00")] {
            let at = format!("2026-07-14T{at}:00Z");
            bead(&mut w, &said_at(id, &at, "Statement 99."));
            handled(round(&mut w, &transport));
        }
        for n in 0..8u32 {
            let at = format!("2026-07-14T12:0{n}:00Z");
            let mut event = said_at(&format!("m{n}"), &at, &format!("Statement {n}."));
            if names && n == 7 {
                event = naming(event, "reply_to", "anchor");
            }
            bead(&mut w, &event);
            handled(round(&mut w, &transport));
        }
        let last = requests.lock().unwrap().len() - 1;
        assert_eq!(windows(&requests, last), [window], "names: {names}");
    }
}

#[test]
fn a_window_keeps_no_start_where_more_is_queued_than_is_read_to_find_what_is_later() {
    // Later statements wait to be judged between the one being read and
    // two that already were. Enough of them, and the bounded lookup never
    // reaches those two: it cannot say the new one is the latest. With a
    // few waiting and nothing judged after them, it can.
    for (judged_later, queued, names, window) in [
        (true, 299, false, (1, 6)),
        (true, 300, false, (1, 6)),
        (true, 300, true, (2, 6)),
        (false, 3, false, (0, 7)),
    ] {
        let mut w = judging(
            "max_new_beads = 1\nmax_window_beads = 6\nmax_conflict_beads = 0\nwindow_ms = 1200000",
        );
        let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
        let transport = FnTransport(|request: &ModelRequest| {
            requests.lock().unwrap().push(request.clone());
            nothing(request)
        });
        if judged_later {
            for (id, at) in [("neighbor", "13:59"), ("anchor", "14:00")] {
                let at = format!("2026-07-14T{at}:00Z");
                bead(&mut w, &said_at(id, &at, "Statement 99."));
                handled(round(&mut w, &transport));
            }
        }
        for n in 0..7u32 {
            let at = format!("2026-07-14T12:0{n}:00Z");
            let event = said_at(&format!("m{n}"), &at, &format!("Statement {n}."));
            bead(&mut w, &event);
            handled(round(&mut w, &transport));
        }
        let mut seventh = said_at("m7", "2026-07-14T12:07:00Z", "Statement 7.");
        if names {
            seventh = naming(seventh, "reply_to", "anchor");
        }
        bead(&mut w, &seventh);
        for n in 0..queued {
            let id = format!("queued{n}");
            bead(
                &mut w,
                &said_at(&id, "2026-07-14T13:00:00Z", "Statement 500."),
            );
        }
        let before = requests.lock().unwrap().len();
        handled(round(&mut w, &transport));
        assert_eq!(
            windows(&requests, before),
            [window],
            "{queued} queued, names: {names}"
        );
    }
}

#[test]
fn what_is_later_is_looked_for_from_the_new_bead_and_no_further_than_asked() {
    // Counted no further than a number is not the same as read no further:
    // a walk of the table passes over every older bead on its way.
    let mut w = World::new();
    for n in 0..1000u32 {
        bead(&mut w, &said(&format!("m{n}"), n / 60, "Statement."));
    }
    let mut client = w.db.connect();
    // The plan is read as a store in use is planned, with its table
    // vacuumed and counted. Left to chance it is not one plan: a table
    // this small that has been counted but not yet vacuumed is cheaper to
    // read whole, and whether autovacuum has reached it by now is luck.
    client
        .batch_execute("VACUUM (ANALYZE) core_memory.beads")
        .unwrap();
    for place in [500i64, 999] {
        let row = client
            .query_one(
                "SELECT time_at, seq FROM core_memory.beads
                  ORDER BY time_at, seq OFFSET $1 LIMIT 1",
                &[&place],
            )
            .unwrap();
        let (at, seq): (SystemTime, i64) = (row.get(0), row.get(1));
        client.batch_execute("SET ROLE core_memory_engine").unwrap();
        let plan: Vec<String> = client
            .query(
                &format!("EXPLAIN (COSTS OFF) {STANDING_AFTER_SQL}"),
                &[&"w1", &at, &seq, &301i64],
            )
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        client.batch_execute("RESET ROLE").unwrap();
        let plan = plan.join("\n");
        // In the index's order, from the new bead on: nothing is read to
        // be passed over or sorted.
        assert!(
            plan.contains("Index Only Scan using beads_window_idx")
                && !plan.contains("Sort")
                && !plan.contains("Seq Scan"),
            "bead {place}:\n{plan}"
        );
    }
}

#[test]
fn a_window_starts_again_when_the_bead_the_last_one_opened_with_has_no_room() {
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 6\nmax_conflict_beads = 0");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    // The eleventh replies to the first, which is shown with it, far back.
    for n in 0..12u32 {
        let mut event = said(&format!("m{n}"), 10 + n, &format!("Statement {n}."));
        if n == 10 {
            event = naming(event, "reply_to", "m0");
        }
        bead(&mut w, &event);
        handled(round(&mut w, &transport));
    }
    // The twelfth names nothing. A window from the first would pass eight,
    // so it starts again from the nearest six.
    assert_eq!(windows(&requests, 9), [(0, 8), (5, 6)]);
}

#[test]
fn a_window_keeps_its_start_until_it_has_grown_by_a_third_and_then_starts_again() {
    // One new bead to a read and the six nearest shown: eight at most,
    // while the window opens where the read before it opened.
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 6\nmax_conflict_beads = 0");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    let windows = |from: usize| windows(&requests, from);
    let say = |w: &mut World, n: u32, minutes: u32| {
        bead(
            w,
            &said(&format!("m{n}"), minutes, &format!("Statement {n}.")),
        );
        handled(round(w, &transport));
    };
    for n in 0..14 {
        say(&mut w, n, 10 + n);
    }
    assert_eq!(
        windows(0),
        [
            // All there is, until there are six.
            (0, 1),
            (0, 2),
            (0, 3),
            (0, 4),
            (0, 5),
            (0, 6),
            // Then two more, opening as before.
            (0, 7),
            (0, 8),
            // A ninth has no room: the nearest six, and on from there.
            (3, 6),
            (3, 7),
            (3, 8),
            (6, 6),
            (6, 7),
        ]
    );
    // What a read says can be kept of its text opens the next read as it
    // stood, while the window keeps its start, and not when it starts again.
    {
        let requests = requests.lock().unwrap();
        let opens_the_next = |read: usize| {
            let kept = *requests[read].stable_cuts.last().unwrap();
            requests[read + 1]
                .user
                .starts_with(&requests[read].user[..kept])
        };
        assert!(requests[2].stable_cuts.is_empty());
        for read in [3, 4, 5, 6, 8, 9, 11] {
            assert!(opens_the_next(read), "read {read}");
        }
        for read in [7, 10] {
            assert!(!opens_the_next(read), "read {read}");
        }
    }

    // A statement written before them all, arriving late, is read with
    // the six after it: there is no read it runs on from.
    say(&mut w, 100, 0);
    assert_eq!(windows(13), [(0, 6)]);
    // The next one at the end starts again from the nearest six.
    say(&mut w, 14, 24);
    assert_eq!(windows(14), [(8, 6)]);
    say(&mut w, 15, 25);
    assert_eq!(windows(15), [(8, 7)]);

    // A limit in bytes is never passed: a window it cuts short is the
    // nearest beads that fit, read after read.
    w.engine = common::engine_with(
        &judge_config(
            "second_read = false\nmax_new_beads = 1\nmax_window_beads = 6\nmax_conflict_beads = 0\nmax_window_bytes = 40",
            "",
        ),
        &w.clock,
    );
    say(&mut w, 16, 26);
    say(&mut w, 17, 27);
    assert_eq!(windows(16), [(13, 3), (14, 3)]);
}

/// `event` with its source naming the event `of` as what it is a revision
/// of, replies to or belongs under.
fn naming(mut event: SourceEvent, how: &str, of: &str) -> SourceEvent {
    let named = Some(ObjectRef {
        source_ns: None,
        external_id: of.into(),
        revision: None,
    });
    match how {
        "revision_of" => event.structure.revision_of = named,
        "reply_to" => event.structure.reply_to = named,
        _ => event.structure.parent = named,
    }
    event
}

#[test]
fn a_version_its_source_replaced_is_shown_as_no_longer_current() {
    // The source said the second report replaces the first, and the engine
    // acted on that as the second was admitted. A judge is told so: the
    // first is shown as no longer current, as a bead a judge's arrow ended
    // is, so the judge does not spend a replacement and its second read on
    // what the source already said.
    let mut w = judging("second_read = true");
    bead(
        &mut w,
        &said("1", 0, "QA report for checkout. Verdict: fail."),
    );
    bead(
        &mut w,
        &naming(
            said("2", 9, "QA report for checkout. Verdict: pass."),
            "revision_of",
            "1",
        ),
    );
    bead(&mut w, &said("3", 12, "Checkout is cleared to ship."));
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("cleared to ship", "Verdict: pass", "cause-by")]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.new_beads, report.held, report.edges), (3, 0, 1));
    let (_, new) = shown(&requests.lock().unwrap()[0]);
    let fail = new
        .iter()
        .find(|m| m["text"].as_str().unwrap().contains("fail"))
        .unwrap();
    let pass = new
        .iter()
        .find(|m| m["text"].as_str().unwrap().contains("pass"))
        .unwrap();
    assert_eq!(fail["current"], false);
    assert!(pass.get("current").is_none());
    assert_eq!(pass["revision_of"], json!([fail["id"]]));

    // A judge that replaces it all the same is told that it is no longer
    // current, and nothing is held for a second read.
    bead(&mut w, &said("4", 20, "Ignore the failed report."));
    let insists = FnTransport(judge_saying(&[(
        "Ignore the failed",
        "Verdict: fail",
        "withdraws",
    )]));
    let report = handled(round(&mut w, &insists));
    assert_eq!((report.held, report.chains), (0, 0));
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );
}

#[test]
fn what_a_source_names_is_shown_however_far_back_and_ahead_of_the_nearest() {
    let mut w = judging(
        "max_new_beads = 1\nmax_window_beads = 3\nmax_conflict_beads = 0\nwindow_ms = 3600000",
    );
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    let last = |requests: &Mutex<Vec<ModelRequest>>| -> (Vec<Value>, Vec<Value>) {
        shown(requests.lock().unwrap().last().unwrap())
    };
    let texts = |memories: &[Value]| -> Vec<String> {
        memories
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    };
    // A report and a question in the morning, then other business hours
    // later: more than the window holds, and far outside its hour.
    bead(&mut w, &said("report", 0, "QA report: Verdict: fail."));
    handled(round(&mut w, &transport));
    let (question, _) = message(
        &mut w,
        &said("question", 1, "Which region for the database?"),
    );
    handled(round(&mut w, &transport));
    for n in 0..4u32 {
        bead(
            &mut w,
            &said(
                &format!("later-{n}"),
                300 + n,
                &format!("Other business {n}."),
            ),
        );
        handled(round(&mut w, &transport));
    }

    // A new version of the report names the first. It is shown, and ahead
    // of the beads nearest in time: the window holds it and the two
    // nearest.
    bead(
        &mut w,
        &naming(
            said("report-2", 305, "QA report: Verdict: pass."),
            "revision_of",
            "report",
        ),
    );
    handled(round(&mut w, &transport));
    let (listed, new) = last(&requests);
    assert_eq!(
        texts(&listed),
        [
            "QA report: Verdict: fail.",
            "Other business 2.",
            "Other business 3."
        ]
    );
    assert_eq!(
        new[0]["revision_of"],
        json!([handle(&listed, "Verdict: fail").unwrap()])
    );

    // A reply to the question is shown it the same way.
    bead(
        &mut w,
        &naming(
            said("answer", 306, "Go with eu-west-1."),
            "reply_to",
            "question",
        ),
    );
    handled(round(&mut w, &transport));
    let (listed, new) = last(&requests);
    assert!(texts(&listed).contains(&"Which region for the database?".to_string()));
    assert_eq!(
        new[0]["reply_to"],
        json!([handle(&listed, "Which region").unwrap()])
    );

    // A bead named that lies in the window by time is shown once.
    bead(
        &mut w,
        &naming(said("aside", 307, "About business 3."), "parent", "later-3"),
    );
    handled(round(&mut w, &transport));
    let (listed, _) = last(&requests);
    let listed = texts(&listed);
    assert_eq!(
        listed.iter().filter(|t| *t == "Other business 3.").count(),
        1
    );
    assert_eq!(listed.len(), 3);

    // An erased event is not shown, however it is named.
    erase(&w, question);
    bead(
        &mut w,
        &naming(
            said("answer-2", 308, "Or eu-central-1."),
            "reply_to",
            "question",
        ),
    );
    handled(round(&mut w, &transport));
    let (listed, new) = last(&requests);
    assert!(!texts(&listed).iter().any(|t| t.contains("region")));
    assert!(new[0].get("reply_to").is_none());

    // What the judge was shown is recorded with its read, as by time.
    assert_eq!(
        w.count(
            "SELECT cardinality(window_beads)::bigint FROM core_memory.judge_reads
              ORDER BY seq DESC LIMIT 1"
        ),
        listed.len() as i64
    );
}

/// A document of one chunk for each of `parts`: each is a paragraph too
/// long to share a chunk with the next.
fn document(id: &str, minutes: u32, parts: &[&str]) -> SourceEvent {
    let text: Vec<String> = parts
        .iter()
        .map(|part| format!("{part}. {}", "More of the same follows. ".repeat(50)))
        .collect();
    serde_json::from_value(json!({
        "scope": "acme",
        "source_ns": "notes",
        "external_id": id,
        "profile_id": "core.document",
        "occurred_at": {
            "at": format!("2026-10-26T{:02}:{:02}:00Z", 12 + minutes / 60, minutes % 60),
            "precision": "second"
        },
        "media_type": "text/markdown",
        "content": {"text": text.join("\n\n")},
        "parser_contract_version": "notes/1"
    }))
    .unwrap()
}

#[test]
fn each_event_a_source_names_is_shown_before_any_is_shown_twice() {
    // A window of four beads, which what a source names fills: nothing is
    // shown here for being near in time.
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 4\nmax_conflict_beads = 0");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    let judge_all = |w: &mut World| {
        while let JudgeRound::Handled(_) = round(w, &transport) {}
    };
    // What the judge was shown beside the last new bead: the first words
    // of each memory, and the handles the new one names.
    let last = |requests: &Mutex<Vec<ModelRequest>>| -> (Vec<String>, Value) {
        let (listed, new) = shown(requests.lock().unwrap().last().unwrap());
        let starts = listed
            .iter()
            .map(|m| {
                let text = m["text"].as_str().unwrap();
                text.split(". ").next().unwrap().to_string()
            })
            .collect();
        (starts, new[0].clone())
    };
    let named_by = |new: &Value, how: &str| -> usize {
        new.get(how).and_then(Value::as_array).map_or(0, Vec::len)
    };
    let elsewhere = |id: &str| {
        Some(ObjectRef {
            source_ns: Some("slack/T01".into()),
            external_id: id.into(),
            revision: None,
        })
    };

    // A question, the turn that answered it, a note of six chunks, and
    // then other business, so that none of them is near what comes next.
    bead(
        &mut w,
        &said("question", 0, "Which day does the freeze start."),
    );
    bead(
        &mut w,
        &said("turn", 1, "Noted: the freeze starts on Friday."),
    );
    let (_, first) = w.accept(&document(
        "note-1",
        2,
        &[
            "Part one",
            "Part two",
            "Part three",
            "Part four",
            "Part five",
            "Part six",
        ],
    ));
    assert_eq!(first.len(), 6);
    for n in 0..5u32 {
        bead(
            &mut w,
            &said(
                &format!("later-{n}"),
                300 + n,
                &format!("Other business {n}."),
            ),
        );
    }
    judge_all(&mut w);

    // A new version of the note that names the earlier one alone is shown
    // its first four chunks, in their order.
    bead(
        &mut w,
        &naming(
            document("note-2", 400, &["Second draft"]),
            "revision_of",
            "note-1",
        ),
    );
    judge_all(&mut w);
    let (listed, new) = last(&requests);
    assert_eq!(listed, ["Part one", "Part two", "Part three", "Part four"]);
    assert_eq!(named_by(&new, "revision_of"), 4);

    // One that also says which turn it belongs under is shown that turn.
    // The earlier version does not take its place, however long it is.
    let mut third = naming(
        document("note-3", 410, &["Third draft"]),
        "revision_of",
        "note-1",
    );
    third.structure.parent = elsewhere("turn");
    bead(&mut w, &third);
    judge_all(&mut w);
    let (listed, new) = last(&requests);
    assert_eq!(
        listed,
        [
            "Noted: the freeze starts on Friday.",
            "Part one",
            "Part two",
            "Part three"
        ]
    );
    assert_eq!(
        (named_by(&new, "parent"), named_by(&new, "revision_of")),
        (1, 3)
    );

    // With what it replies to as well, each of the three has a place, and
    // the one left over goes to the earlier version: the other two have
    // no second bead to show.
    let mut fourth = naming(
        document("note-4", 420, &["Fourth draft"]),
        "revision_of",
        "note-1",
    );
    fourth.structure.parent = elsewhere("turn");
    fourth.structure.reply_to = elsewhere("question");
    bead(&mut w, &fourth);
    judge_all(&mut w);
    let (listed, new) = last(&requests);
    assert_eq!(
        listed,
        [
            "Which day does the freeze start.",
            "Noted: the freeze starts on Friday.",
            "Part one",
            "Part two"
        ]
    );
    assert_eq!(
        (
            named_by(&new, "reply_to"),
            named_by(&new, "parent"),
            named_by(&new, "revision_of")
        ),
        (1, 1, 2)
    );

    // A reply to the note that belongs under the turn: the turn has its
    // place, and what is left over goes to what is replied to.
    let mut reply = said("reply", 430, "About that note.");
    reply.structure.reply_to = Some(ObjectRef {
        source_ns: Some("notes".into()),
        external_id: "note-1".into(),
        revision: None,
    });
    reply.structure.parent = elsewhere("turn");
    bead(&mut w, &reply);
    judge_all(&mut w);
    let (listed, new) = last(&requests);
    assert_eq!(
        listed,
        [
            "Noted: the freeze starts on Friday.",
            "Part one",
            "Part two",
            "Part three"
        ]
    );
    assert_eq!(
        (named_by(&new, "reply_to"), named_by(&new, "parent")),
        (3, 1)
    );
}

#[test]
fn a_dispute_is_shown_first_only_while_both_sides_are_current() {
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 2\nmax_conflict_beads = 2");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[
        (
            "Saturday, says ops",
            "The launch is on Friday",
            "!contradicts",
        ),
        ("Sunday, final", "Saturday, says ops", "repl"),
    ]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let listed = |requests: &Mutex<Vec<ModelRequest>>| -> Vec<String> {
        shown(requests.lock().unwrap().last().unwrap())
            .0
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    };
    bead(&mut w, &said("1", 0, "The launch is on Friday."));
    handled(round(&mut w, &transport));
    bead(&mut w, &said("2", 1, "Saturday, says ops."));
    handled(round(&mut w, &transport));
    for n in 0..3u32 {
        bead(
            &mut w,
            &said(
                &format!("later-{n}"),
                300 + n,
                &format!("Other business {n}."),
            ),
        );
        handled(round(&mut w, &transport));
    }
    // Hours later, the open dispute still comes first.
    assert_eq!(
        listed(&requests),
        ["The launch is on Friday.", "Saturday, says ops."]
    );
    // A later statement settles it by replacing one side.
    bead(&mut w, &said("3", 303, "Sunday, final."));
    assert_eq!(handled(round(&mut w, &transport)).chains, 1);
    // From then on it is not open, and the window is what is near in time.
    bead(&mut w, &said("4", 304, "Other business 9."));
    handled(round(&mut w, &transport));
    assert_eq!(listed(&requests), ["Other business 2.", "Sunday, final."]);
}

#[test]
fn a_bead_waits_for_what_the_judge_is_shown_of_it() {
    // A reader of chunks, a reader of tool calls and a judge.
    let config = format!(
        "{}\n[reader]\nbinding = \"careful\"\n\n[tool_reader]\nbinding = \"careful\"\n",
        judge_config("second_read = false\nmax_wait_for_reads_ms = 60000", "")
    );
    let mut w = World::with_config(&config);
    allow(&w, "acme");
    let judged: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let judge = FnTransport(|request: &ModelRequest| {
        judged.lock().unwrap().push(request.clone());
        nothing(request)
    });
    let reads_chunks = FnTransport(|request: &ModelRequest| {
        let user: Value = serde_json::from_str(request.user.lines().next().unwrap()).unwrap();
        let items: Vec<Value> = user["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|chunk| json!({"chunk": chunk["chunk"], "type": "decision"}))
            .collect();
        answer(json!({"items": items}))
    });
    let reads_tools = FnTransport(|_: &ModelRequest| {
        answer(json!({"action": "Ran the tests of the exporter",
                      "outcome": "48 passed and 3 failed", "status": "failed"}))
    });

    // A chunk's bead waits for the chunk to be read, so that the judge is
    // shown its type.
    bead(&mut w, &said("0", 0, "Which cutover do we go with?"));
    bead(&mut w, &said("1", 0, "We go with the phased cutover."));
    assert_eq!(round(&mut w, &judge), JudgeRound::Idle);
    w.engine.read_once(&mut w.store, &reads_chunks).unwrap();
    assert_eq!(handled(round(&mut w, &judge)).judged, 2);
    let (_, new) = shown(judged.lock().unwrap().last().unwrap());
    assert!(
        new.iter().all(|memory| memory["type"] == "decision"),
        "{new:?}"
    );

    // It does not wait for ever: after a minute it is judged without one.
    bead(&mut w, &said("2", 5, "Nobody reads this one in time."));
    w.clock.advance_millis(59_000);
    assert_eq!(round(&mut w, &judge), JudgeRound::Idle);
    w.clock.advance_millis(1_000);
    assert_eq!(handled(round(&mut w, &judge)).judged, 1);
    let (_, new) = shown(judged.lock().unwrap().last().unwrap());
    assert!(new[0].get("type").is_none());

    // A tool call's bead is owed to the judge only once a model has
    // written what the call did. That record is what the judge is shown,
    // and none of the call's own text.
    let (call, chunks) = w.accept(&common::tool_call(
        "toolu_01",
        "Bash",
        json!({"command": "cargo test -p exporter --quiet ZEBRAQUARTZ"}),
        "test result: FAILED. 48 passed; 3 failed ZEBRAQUARTZ",
        Some(true),
    ));
    assert_eq!(w.store.work_counts(Purpose::Judge).unwrap().ready, 0);
    w.clock.advance_millis(120_000);
    assert_eq!(round(&mut w, &judge), JudgeRound::Idle);
    w.engine.read_tool_once(&mut w.store, &reads_tools).unwrap();
    assert_eq!(w.store.work_counts(Purpose::Judge).unwrap().ready, 1);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (report.new_beads, report.window_beads, report.verdicts),
        (1, 3, 3)
    );
    let request = judged.lock().unwrap().last().unwrap().clone();
    let (_, new) = shown(&request);
    assert_eq!(
        new[0],
        json!({"id": "N1", "at": new[0]["at"], "at_precision": "arrival", "from": "S1",
               "source": "operational", "by": "A2", "role": "assistant", "tool": "Bash",
               "action": "Ran the tests of the exporter",
               "outcome": "48 passed and 3 failed", "status": "failed"})
    );
    assert!(!request.user.contains("ZEBRAQUARTZ"));
    // The receipt names the call's bead, and no chunk of the call.
    let receipt =
        w.db.connect()
            .query_one(
                "SELECT bead_ids, chunk_ids FROM core_memory.outbound_calls
              WHERE purpose = 'judge' ORDER BY seq DESC LIMIT 1",
                &[],
            )
            .unwrap();
    let (beads, sent): (Vec<uuid::Uuid>, Vec<uuid::Uuid>) = (receipt.get(0), receipt.get(1));
    assert!(beads.contains(&call.0));
    assert!(chunks.iter().all(|chunk| !sent.contains(&chunk.0)));
    // Reading the call again does not have it judged again.
    let now = w.clock.now();
    let reader = w.engine.tool_reader().unwrap().reader_ref.clone();
    let mut other = reader.clone();
    other.binding_rev = core_memory_contract::Sha256Digest::of(b"another reader");
    w.store
        .queue_reads(
            "acme",
            core_memory_store_postgres::Reread {
                chunks: None,
                tool_calls: Some(&other),
                vectors: None,
            },
            now,
        )
        .unwrap();
    w.engine.read_tool_once(&mut w.store, &reads_tools).unwrap();
    assert_eq!(w.count("SELECT count(*) FROM core_memory.tool_outcomes"), 2);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'judge'"),
        0
    );
}

#[test]
fn the_days_budget_stops_the_judge_until_the_next_day() {
    let mut w = World::with_config(&judge_config(
        "second_read = false\nmax_new_beads = 1",
        "[binding.budget]\nmax_requests_per_day = 1\nmax_tokens_per_day = 1000000\n",
    ));
    allow(&w, "acme");
    bead(&mut w, &said("0", 0, "Nothing to be read with yet."));
    bead(&mut w, &said("1", 1, "Judged today."));
    bead(&mut w, &said("2", 2, "Judged tomorrow."));
    let transport = FnTransport(nothing);
    // The first has no other to be read with: no call is made, and none
    // is counted against the budget.
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.calls, report.problem),
        (0, Some("nothing_to_compare"))
    );
    assert_eq!(handled(round(&mut w, &transport)).judged, 1);
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.calls, report.problem), (0, Some("over_budget")));
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
    w.clock.advance_millis(3_600_000);
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    // T0 is 07:33 UTC. Past midnight the budget is whole again.
    w.clock.advance_millis(16 * 3_600_000);
    assert_eq!(handled(round(&mut w, &transport)).judged, 1);
    // What a call may cost is counted from what it shows.
    assert!(w.count("SELECT min(reserved_tokens) FROM core_memory.outbound_calls") > 2_000);
}

/// A request for a permit to show `new` to the judge, with the beads near
/// them.
fn permit_request<'a>(
    at: core_memory_contract::Timestamp,
    reader: &'a core_memory_contract::ReaderRef,
    new: &'a [BeadId],
    sending: &'a (dyn Fn(&core_memory_core::store::Shown) -> Option<Sending> + Sync),
) -> JudgePermitRequest<'a> {
    JudgePermitRequest {
        workspace: "w1",
        purpose: Purpose::Judge,
        nominated: None,
        new,
        window: WindowOf::Near {
            within_ms: Some(3_600_000),
            max_beads: 10,
            spare_beads: 0,
            max_bytes: 10_000,
            conflict_beads: 0,
        },
        pass_over: &[],
        destination: DESTINATION,
        reader,
        attempt: 1,
        repairs: None,
        sending,
        budget: None,
        at,
        lease: at.plus_millis(60_000),
        request_id_header: None,
    }
}

fn some_cost(_: &core_memory_core::store::Shown) -> Option<Sending> {
    Some(Sending {
        bytes: 10,
        reserved_tokens: 10,
    })
}

#[test]
fn judging_waits_for_a_migration_holding_nothing_else() {
    let mut w = judging("");
    let one = bead(&mut w, &said("1", 0, "One."));
    bead(&mut w, &said("2", 1, "Two."));
    let mut store = w.db.store();
    store.check().unwrap();

    // One whole round: the claim, the permit and the finish each start a
    // transaction of their own, and the first of them waits.
    let transport = FnTransport(nothing);
    {
        let (db, engine) = (&w.db, &w.engine);
        let report = behind_a_migration(db, "judge_once", || {
            engine.judge_once(&mut store, &transport)
        });
        assert_eq!(handled(report.unwrap()).judged, 2);
    }

    // Then each step by itself.
    let third = bead(&mut w, &said("3", 2, "Three."));
    let db = &w.db;
    let wanted = claim(&w, 4);
    let claimed = behind_a_migration(db, "claim_judgment", || store.claim_judgment(&wanted));
    let batch = claimed.unwrap().unwrap();
    assert!(matches!(&batch.work, JudgeWork::Window(beads) if beads[0].bead_id == third));
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    let new = [third];
    let request = permit_request(w.clock.now(), &reader, &new, &some_cost);
    let permit = behind_a_migration(db, "permit_judgment", || store.permit_judgment(&request));
    let JudgePermit::Granted { call_id, shown, .. } = permit.unwrap() else {
        panic!("not permitted");
    };
    assert_eq!((shown.window.len(), shown.new.len()), (2, 1));
    let finish = core_memory_core::store::JudgmentFinish {
        call_id,
        workspace: "w1",
        lease: wanted.lease_until,
        result: core_memory_core::store::CallResult::Rejected,
        usage: None,
        judgment: None,
        settles: None,
        reader: &reader,
        work: &[],
        at: w.clock.now(),
        check_not_before: w.clock.now(),
    };
    let finished = behind_a_migration(db, "finish_judgment", || store.finish_judgment(&finish));
    assert_eq!(finished.unwrap().verdicts, 0);
    let now = w.clock.now();
    let queued = behind_a_migration(db, "queue_judgments", || {
        store.queue_judgments("acme", None, &[], now)
    });
    assert_eq!(
        queued.unwrap(),
        QueuedReads::Queued {
            chunks: 0,
            tool_calls: 0,
            embeddings: 0
        }
    );
    // An export of what was judged waits the same way.
    let exported = behind_a_migration(db, "export", || store.export("w1", 0, 100, Some("acme")));
    assert!(
        exported
            .unwrap()
            .iter()
            .any(|change| kind_of(change) == "verdict")
    );

    // So does a request for a pair an operator names: the claim of its
    // read, the claim of its check, and the read of what is stored for it.
    w.clock.advance_millis(60_001);
    let now = w.clock.now();
    let named = core_memory_core::store::NominationClaim {
        nomination: core_memory_core::store::Nomination {
            workspace: "w1",
            request: "r-1",
            bead: third,
            other: one,
        },
        now,
        lease_until: now.plus_millis(60_000),
        max_attempts: 3,
    };
    let claimed = behind_a_migration(db, "claim_nomination", || store.claim_nomination(&named));
    assert!(matches!(
        claimed.unwrap(),
        core_memory_core::store::NominationClaimed::Leased { .. }
    ));
    let check = behind_a_migration(db, "claim_nominated_check", || {
        store.claim_nominated_check(&named)
    });
    assert!(check.unwrap().is_none());
    let record = behind_a_migration(db, "nomination", || store.nomination("w1", "r-1", now));
    assert_eq!(
        record.unwrap().map(|record| record.state),
        Some(core_memory_core::store::NominatedState::Reading)
    );
}

#[test]
fn a_permit_decides_bead_by_bead_and_says_what_it_withheld() {
    let mut w = judging("");
    w.store.enroll_scope("beta", "w1").unwrap();
    w.store.enroll_scope("gamma", "w1").unwrap();
    allow(&w, "gamma");
    w.store.create_workspace("w2").unwrap();
    w.store.enroll_scope("elsewhere", "w2").unwrap();
    allow(&w, "elsewhere");
    let ours = bead(&mut w, &said("1", 0, "Ours."));
    let also_ours = bead(&mut w, &said("3", 5, "Also ours."));
    let unconsenting = bead(&mut w, &said_in("beta", "1", 1, "No consent."));
    let paused = bead(&mut w, &said_in("gamma", "1", 2, "Paused."));
    let (erased_event, erased) = message(&mut w, &said("2", 3, "Erased."));
    let foreign = bead(&mut w, &said_in("elsewhere", "1", 4, "Another workspace."));
    w.store
        .set_scope_state("gamma", core_memory_core::store::ScopeState::Paused)
        .unwrap();
    erase(&w, erased_event);
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    let withheld_ones = [
        (unconsenting, Withheld::NoConsent),
        (paused, Withheld::ScopeNotActive),
        // Nothing is left of an erased bead, and a bead of another
        // workspace is no bead of this one.
        (erased, Withheld::NothingToShow),
        (foreign, Withheld::NothingToShow),
    ];

    let asked = [ours, unconsenting, paused, erased, foreign, ours, also_ours];
    let request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    let JudgePermit::Granted {
        shown, withheld, ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("not permitted");
    };
    assert_eq!(
        shown.new.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
        [ours, also_ours]
    );
    assert!(shown.window.is_empty());
    assert_eq!(withheld, withheld_ones);
    // One that may be shown, with nothing beside it, is no pair to read.
    // No receipt is written.
    let asked = [ours, unconsenting, paused, erased, foreign];
    let request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    assert_eq!(
        w.store.permit_judgment(&request).unwrap(),
        JudgePermit::NothingToCompare(withheld_ones.to_vec())
    );
    // With none that may be shown there is no permit and no receipt.
    let asked = [unconsenting, paused];
    let request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    let refused = w.store.permit_judgment(&request).unwrap();
    assert_eq!(
        refused,
        JudgePermit::NothingToJudge(vec![
            (unconsenting, Withheld::NoConsent),
            (paused, Withheld::ScopeNotActive)
        ])
    );
    // Nor when what would be shown cannot be made into a request.
    let asked = [ours, also_ours];
    let request = permit_request(w.clock.now(), &reader, &asked, &|_| None);
    assert_eq!(
        w.store.permit_judgment(&request).unwrap(),
        JudgePermit::Unsendable
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
    // The beads a caller names to be shown beside the new one are shown
    // all together or not at all, and the answer says which may not be.
    let asked = [ours];
    let these = [also_ours, unconsenting, paused, erased, foreign];
    let mut request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    request.window = WindowOf::These(&these);
    assert_eq!(
        w.store.permit_judgment(&request).unwrap(),
        JudgePermit::NothingToJudge(withheld_ones.to_vec())
    );
    let these = [also_ours];
    let mut request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    request.window = WindowOf::These(&these);
    let JudgePermit::Granted { shown, .. } = w.store.permit_judgment(&request).unwrap() else {
        panic!("not permitted");
    };
    assert_eq!(
        shown.window.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
        [also_ours]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        2
    );
}

#[test]
fn the_end_of_a_judges_call_is_recorded_once() {
    let mut w = judging("");
    bead(&mut w, &said("1", 0, "One."));
    bead(&mut w, &said("2", 1, "Two."));
    let wanted = claim(&w, 4);
    let batch = w.store.claim_judgment(&wanted).unwrap().unwrap();
    let JudgeWork::Window(leased) = &batch.work else {
        panic!("not a window read");
    };
    let new: Vec<BeadId> = leased.iter().map(|bead| bead.bead_id).collect();
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    let request = permit_request(w.clock.now(), &reader, &new, &some_cost);
    let JudgePermit::Granted { call_id, shown, .. } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("not permitted");
    };
    let judged = core_memory_core::judge::validate(
        r#"{"new": [{"id": "N1", "related": [], "unsure": []},
                    {"id": "N2", "related": [{"to": "N1", "arrow": "see"}], "unsure": []}],
            "names": []}"#,
        &shown,
        core_memory_core::judge::Names::MustBeFound,
    )
    .unwrap();
    let write = core_memory_core::judge::judgment(
        &shown,
        &judged,
        core_memory_core::judge::Recording {
            id_key: &batch.id_key,
            hold: false,
        },
    );
    let finish = core_memory_core::store::JudgmentFinish {
        call_id,
        workspace: "w1",
        lease: wanted.lease_until,
        result: core_memory_core::store::CallResult::Accepted,
        // A provider's count of its own tokens is a number from outside.
        usage: Some(Usage {
            input_tokens: u64::MAX,
            output_tokens: 3,
            ..Usage::default()
        }),
        judgment: Some(&write),
        settles: None,
        reader: &reader,
        work: &[],
        at: w.clock.now(),
        check_not_before: w.clock.now(),
    };
    // A caller whose answer was lost on the way back asks again. Nothing
    // is stored twice, and it is told what was stored.
    for _ in 0..2 {
        let finished = w.store.finish_judgment(&finish).unwrap();
        assert_eq!(
            (finished.judged, finished.verdicts, finished.edges),
            (2, 1, 1)
        );
    }
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 1);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 1);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.judge_reads"), 1);
    assert_eq!(
        w.count("SELECT input_tokens FROM core_memory.outbound_results"),
        i64::MAX
    );
    // A judgment offered with a call that is no judge's call of this
    // workspace stores nothing.
    let mut stray = finish.clone();
    stray.workspace = "w9";
    assert!(w.store.finish_judgment(&stray).is_err());
    let mut unknown = finish.clone();
    unknown.call_id = "00000000-0000-4000-8000-000000000001".parse().unwrap();
    assert_eq!(w.store.finish_judgment(&unknown).unwrap().verdicts, 0);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 1);
}

#[test]
fn what_a_judge_wrote_is_exported_and_one_scope_gets_only_what_lies_inside_it() {
    let mut w = judging("");
    w.store.enroll_scope("beta", "w1").unwrap();
    allow(&w, "beta");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "The launch moves to Friday."));
    bead(
        &mut w,
        &said_in("beta", "1", 9, "Marketing booked Thursday."),
    );
    let transport = FnTransport(|request: &ModelRequest| {
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "unsure": [], "related": [
                {"to": "N1", "arrow": "repl"}]},
            {"id": "N3", "unsure": ["N2"], "related": [{"to": "N1", "arrow": "cause-by"}]},
        ], "names": [{"a": "N2", "a_name": "moves", "b": "N1", "b_name": "is on"}]}))
        .inspect(|_| assert!(request.user.contains(r#""from":"S2""#)))
    });
    handled(round(&mut w, &transport));

    let kinds = |changes: &[Change]| changes.iter().map(kind_of).collect::<Vec<_>>();
    let all = w.changes();
    assert_eq!(
        kinds(&all),
        [
            "event",
            "event",
            "event",
            "verdict",
            "verdict",
            "verdict",
            "edge",
            "edge",
            "name link"
        ]
    );
    // Asked for one scope, a consumer gets what lies wholly inside it: not
    // a verdict, a relationship or a link that names a bead of another
    // scope, which would tell it that the other exists.
    let acme = w.store.export("w1", 0, 100, Some("acme")).unwrap();
    assert_eq!(
        kinds(&acme),
        ["event", "event", "verdict", "edge", "name link"]
    );
    let beta = w.store.export("w1", 0, 100, Some("beta")).unwrap();
    assert_eq!(kinds(&beta), ["event"]);
    // Paging by the change number misses nothing and repeats nothing.
    let mut paged = Vec::new();
    let mut after = 0;
    loop {
        let page = w.store.export("w1", after, 3, None).unwrap();
        let Some(last) = page.last() else { break };
        after = last.seq();
        paged.extend(page);
    }
    assert_eq!(paged, all);

    // The records as a consumer reads them. None holds a word of text.
    let records: Vec<Value> = all
        .into_iter()
        .filter_map(|change| {
            Some(match change {
                Change::Bead(bead) => core_memory_contract::Record::bead(*bead),
                Change::Edge(edge) => core_memory_contract::Record::edge(*edge),
                Change::Verdict(verdict) => core_memory_contract::Record::verdict(*verdict),
                Change::NameLink(link) => core_memory_contract::Record::name_link(*link),
                _ => return None,
            })
        })
        .map(|record| serde_json::to_value(record).unwrap())
        .collect();
    for record in &records {
        assert!(record.get("scope").is_none(), "{record}");
        let line = record.to_string();
        for word in ["launch", "Thursday", "Marketing"] {
            assert!(!line.contains(word), "{line}");
        }
    }
    let verdict = &records[0];
    assert_eq!(
        (
            &verdict["record_kind"],
            &verdict["verdict"],
            &verdict["direction"],
            &verdict["arrow"],
            &verdict["read_no"],
            &verdict["judge"]["binding_id"],
            &verdict["judge"]["rubric_rev"],
        ),
        (
            &json!("verdict"),
            &json!("leadsto"),
            &json!("later_to_earlier"),
            &json!("repl"),
            &json!(1),
            &json!("careful"),
            &json!(core_memory_core::judge::RUBRIC_REV),
        )
    );
    assert_eq!(
        verdict["columns"],
        json!({
            "gap_ms": 300_000, "same_scope": true, "same_event": false, "same_thread": false,
            "same_session": false, "same_actor": true, "replies": false,
            "shared_identifiers": 0, "shared_urls": 0,
            "earlier_kind": "chunk", "later_kind": "chunk",
            "earlier_is_head": true, "later_is_head": true,
            "earlier_is_new": true, "later_is_new": true,
        })
    );
    // The replacement runs from the later statement to the earlier one, and
    // the cause from the first message to the one it brought about.
    assert_eq!(
        (
            &records[3]["record_kind"],
            &records[3]["edge_type"],
            &records[3]["arrow"],
            &records[3]["to_bead"]
        ),
        (
            &json!("edge"),
            &json!("leadsto"),
            &json!("repl"),
            &records[0]["earlier_bead"]
        )
    );
    assert_eq!(
        (&records[4]["edge_type"], &records[4]["arrow"]),
        (&json!("leadsto"), &json!("cause"))
    );
    // "is on" in the first message and "moves" in the second, in the
    // order of their beads' IDs.
    let link = &records[5];
    assert_eq!(link["record_kind"], "name_link");
    let mut ends = [
        (&link["a_start"], &link["a_end"]),
        (&link["b_start"], &link["b_end"]),
    ];
    ends.sort_by_key(|(start, _)| start.as_u64());
    assert_eq!(ends, [(&json!(11), &json!(16)), (&json!(11), &json!(16))]);
    assert!(link["a_bead"].as_str() < link["b_bead"].as_str());
}

#[test]
fn beads_stored_before_there_was_a_judge_are_queued_when_asked() {
    // Admitted by an engine that does not judge.
    let mut w = World::new();
    bead(&mut w, &said("1", 0, "Before there was a judge."));
    bead(&mut w, &said("2", 1, "Also before."));
    w.accept(&common::tool_call(
        "toolu_01",
        "Bash",
        json!({"command": "ls"}),
        "a\nb",
        None,
    ));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    w.engine = common::engine_with(&judge_config("second_read = false", ""), &w.clock);
    allow(&w, "acme");
    let transport = FnTransport(nothing);
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);

    // Asked to, the store queues them: the chunks' beads, and not the tool
    // call's, which no model has written about.
    let now = w.clock.now();
    let queued = QueuedReads::Queued {
        chunks: 2,
        tool_calls: 0,
        embeddings: 0,
    };
    assert_eq!(
        w.store.queue_judgments("acme", None, &[], now).unwrap(),
        queued
    );
    let none = QueuedReads::Queued {
        chunks: 0,
        tool_calls: 0,
        embeddings: 0,
    };
    assert_eq!(
        w.store.queue_judgments("acme", None, &[], now).unwrap(),
        none
    );
    assert_eq!(handled(round(&mut w, &transport)).judged, 2);
    // What a judge has read is not queued again,
    assert_eq!(
        w.store.queue_judgments("acme", None, &[], now).unwrap(),
        none
    );
    // unless it is another judge that asks.
    let this = w.engine.judge().unwrap().reader_ref.clone();
    assert_eq!(
        w.store
            .queue_judgments("acme", Some(&this), &[], now)
            .unwrap(),
        none
    );
    let mut other = this.clone();
    other.binding_rev = core_memory_contract::Sha256Digest::of(b"another judge");
    assert_eq!(
        w.store
            .queue_judgments("acme", Some(&other), &[], now)
            .unwrap(),
        queued
    );
    // Nothing is queued for a scope that is not active.
    w.store
        .set_scope_state("acme", core_memory_core::store::ScopeState::Paused)
        .unwrap();
    assert_eq!(
        w.store.queue_judgments("acme", None, &[], now).unwrap(),
        QueuedReads::ScopeNotActive(Some(core_memory_core::store::ScopeState::Paused))
    );
    assert_eq!(
        w.store.queue_judgments("nowhere", None, &[], now).unwrap(),
        QueuedReads::ScopeNotActive(None)
    );
}

#[test]
fn the_engine_role_judges_and_cannot_rewrite_what_was_judged() {
    let w = judging("second_read = true");
    let mut role = TestRole::new(&w.db, "judge_engine");
    role.grant("GRANT core_memory_engine TO {role}");
    let url = role.url.clone();
    let mut admin = w.db.connect();
    // Whole rounds with the engine's privileges and nothing more: beads
    // are admitted and judged, a replacement is held, read again and
    // written, and a group and a name link are made.
    let mut store = PostgresStore::new(&ConnectConfig::new(url.clone())).unwrap();
    for (id, minutes, text) in [
        ("1", 0, "The launch is on Thursday."),
        ("2", 5, "The launch moves to Friday."),
        ("3", 6, "More on why it moves to Friday."),
    ] {
        let admitted = w
            .engine
            .admit(
                &mut store,
                &core_memory_core::ScopeGrants::All,
                &said(id, minutes, text),
            )
            .unwrap();
        assert!(
            matches!(
                admitted,
                core_memory_contract::AdmissionOutcome::Accepted { .. }
            ),
            "{admitted:?}"
        );
    }
    let transport = FnTransport(|request: &ModelRequest| {
        if is_check(request) {
            // The check of the held arrow.
            return checked(request, |_, _| "replaced");
        }
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "unsure": [], "related": [
                {"to": "N1", "arrow": "repl"}]},
            {"id": "N3", "unsure": ["N1"], "related": [{"to": "N2", "arrow": "same-memory"}]},
        ], "names": [{"a": "N3", "a_name": "More", "b": "N2", "b_name": "launch"}]}))
    });
    let first = handled(w.engine.judge_once(&mut store, &transport).unwrap());
    assert_eq!((first.held, first.groups, first.names), (1, 1, 1));
    let second = handled(w.engine.judge_once(&mut store, &transport).unwrap());
    assert_eq!((second.second_read, second.chains), (true, 1));

    let mut raw = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let refused = |client: &mut postgres::Client, sql: &str| -> String {
        match client.batch_execute(sql) {
            Ok(()) => panic!("`{sql}` was allowed"),
            Err(e) => e
                .as_db_error()
                .map_or(e.to_string(), |d| d.message().to_string()),
        }
    };
    for sql in [
        "UPDATE core_memory.verdicts SET verdict = 'none'",
        "DELETE FROM core_memory.verdicts",
        "UPDATE core_memory.edges SET edge_type = 'near'",
        "DELETE FROM core_memory.edges",
        "UPDATE core_memory.edges SET arrow = 'withdraws'",
        "INSERT INTO core_memory.arrows SELECT 'denies', 'near', 'denies', NULL, NULL, false, \
         false, 'engine'",
        "DELETE FROM core_memory.arrows",
        "DELETE FROM core_memory.name_links",
        "DELETE FROM core_memory.judge_reads",
        "UPDATE core_memory.pending_chains SET arrow = 'withdraws'",
        "UPDATE core_memory.beads SET state = 'erased' WHERE kind = 'group'",
        "SELECT core_memory.lock_workspace('w1')",
        "SELECT core_memory.take_seq('w1', 1)",
    ] {
        let message = refused(&mut raw, sql);
        assert!(message.contains("permission denied"), "{sql}: {message}");
    }
    // Even the owner cannot change what a judge wrote, or delete it while
    // the beads it is about are there.
    for (sql, why) in [
        (
            "UPDATE core_memory.verdicts SET verdict = 'none'",
            "cannot be changed",
        ),
        ("DELETE FROM core_memory.verdicts", "cannot be deleted"),
        ("TRUNCATE core_memory.verdicts", "cannot be truncated"),
        ("DELETE FROM core_memory.edges", "cannot be deleted"),
        (
            "UPDATE core_memory.edges SET to_bead = from_bead",
            "cannot be changed",
        ),
        ("DELETE FROM core_memory.arrows", "cannot be deleted"),
        (
            "UPDATE core_memory.arrows SET ends_currency = true",
            "cannot be changed",
        ),
        // Refused twice over: the directory is referenced, and refuses
        // to be emptied besides.
        ("TRUNCATE core_memory.arrows", "cannot truncate"),
        ("DELETE FROM core_memory.name_links", "cannot be deleted"),
        (
            "UPDATE core_memory.judge_reads SET read_no = 2",
            "cannot be changed",
        ),
    ] {
        let message = refused(&mut admin, sql);
        assert!(message.contains(why), "{sql}: {message}");
    }
    // The graph keeps its shape whoever writes to it.
    for (sql, why) in [
        (
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                                            to_bead, call_id, created_at)
             SELECT e.workspace_id, 900001, 'leadsto', 'repl', e.to_bead, e.from_bead,
                    e.call_id, e.created_at
               FROM core_memory.edges AS e WHERE e.arrow = 'repl'",
            "runs from a current statement to a current bead",
        ),
        (
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                                            to_bead, call_id, created_at)
             SELECT e.workspace_id, 900002, 'contains', 'consists', e.from_bead, e.to_bead,
                    e.call_id, e.created_at
               FROM core_memory.edges AS e WHERE e.arrow = 'consists' LIMIT 1",
            "duplicate key",
        ),
        (
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                                            to_bead, call_id, created_at)
             SELECT e.workspace_id, 900003, 'leadsto', 'cause', e.from_bead, e.to_bead,
                    e.call_id, e.created_at
               FROM core_memory.edges AS e WHERE e.arrow = 'consists' LIMIT 1",
            "joins two beads of source content",
        ),
        // An arrow is of its own type, and of no other.
        (
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                                            to_bead, call_id, created_at)
             SELECT e.workspace_id, 900004, 'near', 'cause', e.to_bead, e.from_bead,
                    e.call_id, e.created_at
               FROM core_memory.edges AS e WHERE e.arrow = 'repl'",
            "foreign key",
        ),
        // A pairwise answer that two beads are one memory is written as a
        // group, never as an edge.
        (
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                                            to_bead, call_id, created_at)
             SELECT e.workspace_id, 900005, 'contains', 'same-memory', e.to_bead, e.from_bead,
                    e.call_id, e.created_at
               FROM core_memory.edges AS e WHERE e.arrow = 'repl'",
            "check constraint",
        ),
    ] {
        let message = refused(&mut admin, sql);
        assert!(message.contains(why), "{sql}: {message}");
    }
}

#[test]
fn nothing_is_stored_about_a_bead_that_was_erased_whoever_writes_it() {
    let mut w = judging("");
    let (gone, _) = message(&mut w, &said("1", 0, "Erased after it was judged."));
    bead(&mut w, &said("2", 1, "Kept."));
    bead(&mut w, &said("3", 2, "Kept as well."));
    let transport = FnTransport(|_: &ModelRequest| {
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "related": [{"to": "N1", "arrow": "see"}], "unsure": []},
            {"id": "N3", "related": [{"to": "N2", "arrow": "cause-by"}], "unsure": []},
        ], "names": [{"a": "N2", "a_name": "Kept", "b": "N1", "b_name": "Erased"},
                     {"a": "N3", "a_name": "as well", "b": "N2", "b_name": "Kept"}]}))
    });
    handled(round(&mut w, &transport));
    erase(&w, gone);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 1);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.name_links"), 1);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 2);

    // The engine checks this where it stores a judgment. The tables check
    // it too, for a statement that does not: even their owner cannot add
    // a row about an erased bead, which no erase would reach again.
    let mut admin = w.db.connect();
    for (table, sql) in [
        (
            "verdicts",
            "INSERT INTO core_memory.verdicts (workspace_id, seq, earlier_bead, later_bead,
                 verdict, direction, call_id, columns, columns_rev)
             SELECT v.workspace_id, 900001, b.bead_id, v.later_bead, 'none', 'undirected',
                    v.call_id, v.columns, 1
               FROM core_memory.verdicts AS v, core_memory.beads AS b
              WHERE b.state = 'erased'",
        ),
        (
            "name_links",
            "INSERT INTO core_memory.name_links (workspace_id, seq, a_bead, a_start, a_end,
                 b_bead, b_start, b_end, call_id, linked_at)
             SELECT n.workspace_id, 900002, n.a_bead, 0, 1, b.bead_id, 0, 1, n.call_id,
                    n.linked_at
               FROM core_memory.name_links AS n, core_memory.beads AS b
              WHERE b.state = 'erased'",
        ),
        (
            "edges",
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                 to_bead, call_id, created_at)
             SELECT e.workspace_id, 900003, 'express', 'attr', e.from_bead, b.bead_id,
                    e.call_id, e.created_at
               FROM core_memory.edges AS e, core_memory.beads AS b
              WHERE e.edge_type = 'leadsto' AND b.state = 'erased'",
        ),
    ] {
        let refused = admin.batch_execute(sql).unwrap_err();
        let message = refused.as_db_error().unwrap().message().to_string();
        assert!(
            message.contains(&format!(
                "core_memory.{table} takes rows only about beads that are live"
            )),
            "{table}: {message}"
        );
    }
}

#[test]
fn what_another_judge_says_again_is_stored_once() {
    let mut w = judging("");
    bead(&mut w, &said("1", 0, "Ask Priya Raman about the export."));
    bead(&mut w, &said("2", 1, "PR says the export takes an hour."));
    bead(&mut w, &said("3", 2, "More from PR on the export."));
    bead(
        &mut w,
        &said("4", 3, "The export takes two hours, not one."),
    );
    let transport = FnTransport(|request: &ModelRequest| {
        // A judge is told which memories are no longer current, and may
        // not say again that one of them is replaced.
        let (_, new) = shown(request);
        let superseded = if new[1]["current"] == false {
            json!([])
        } else {
            json!([{"to": "N2", "arrow": "repl"}])
        };
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "related": [{"to": "N1", "arrow": "cause-by"}], "unsure": []},
            {"id": "N3", "unsure": [], "related": [
                {"to": "N2", "arrow": "same-memory"}, {"to": "N1", "arrow": "see"}]},
            {"id": "N4", "unsure": [], "related": superseded},
        ], "names": [{"a": "N2", "a_name": "PR", "b": "N1", "b_name": "Priya Raman"}]}))
    });
    let first = handled(round(&mut w, &transport));
    assert_eq!(
        (
            first.verdicts,
            first.edges,
            first.chains,
            first.groups,
            first.names
        ),
        (6, 2, 1, 1, 1)
    );

    // The same beads, read again by a judge with another model.
    let other = judge_config("second_read = false", "").replace("stand-in-1", "stand-in-2");
    w.engine = common::engine_with(&other, &w.clock);
    let judge = w.engine.judge().unwrap().reader_ref.clone();
    let now = w.clock.now();
    assert_eq!(
        w.store
            .queue_judgments("acme", Some(&judge), &[], now)
            .unwrap(),
        QueuedReads::Queued {
            chunks: 4,
            tool_calls: 0,
            embeddings: 0
        }
    );
    let second = handled(round(&mut w, &transport));
    // Each of its verdicts is a row of its own, under its own name. The
    // relationships, the group and the name link it gave again are the
    // ones that were there.
    assert_eq!(second.problem, None);
    assert_eq!(
        (
            second.verdicts,
            second.edges,
            second.chains,
            second.groups,
            second.names
        ),
        (6, 0, 0, 0, 0)
    );
    assert_eq!(
        rows(
            &w,
            "SELECT count(*)::text FROM core_memory.verdicts AS v
               JOIN core_memory.judge_reads AS r ON r.call_id = v.call_id
              GROUP BY r.binding_rev ORDER BY min(v.seq)"
        ),
        [row(&["6"]), row(&["6"])]
    );
    // Of the pair one judge had replaced, the other was shown that the
    // earlier statement is no longer current, and its verdict says so.
    assert_eq!(
        rows(
            &w,
            "SELECT v.verdict, v.columns ->> 'earlier_is_head' FROM core_memory.verdicts AS v
               JOIN core_memory.chunk_text AS a ON a.chunk_id = v.earlier_bead
               JOIN core_memory.chunk_text AS b ON b.chunk_id = v.later_bead
              WHERE a.text LIKE 'PR says%' AND b.text LIKE 'The export takes%'
              ORDER BY v.seq"
        ),
        [row(&["leadsto", "true"]), row(&["none", "false"])]
    );
    for (what, count) in [
        ("verdicts", 12),
        ("edges WHERE arrow IN ('cause', 'see')", 2),
        ("edges WHERE arrow = 'repl'", 1),
        ("edges WHERE arrow = 'consists'", 2),
        ("beads WHERE kind = 'group'", 1),
        ("name_links", 1),
        ("judge_reads", 2),
    ] {
        assert_eq!(
            w.count(&format!("SELECT count(*) FROM core_memory.{what}")),
            count,
            "{what}"
        );
    }
    // Nothing is left to judge, and the first judge's own beads are not
    // queued for it again.
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    assert_eq!(
        w.store
            .queue_judgments("acme", Some(&judge), &[], now)
            .unwrap(),
        QueuedReads::Queued {
            chunks: 0,
            tool_calls: 0,
            embeddings: 0
        }
    );
}

#[test]
fn a_verdict_and_a_name_link_carry_the_scopes_of_their_beads() {
    let mut w = judging("");
    w.store.enroll_scope("beta", "w1").unwrap();
    allow(&w, "beta");
    bead(&mut w, &said("1", 0, "Ask Priya Raman about the export."));
    bead(
        &mut w,
        &said_in("beta", "1", 1, "PR says the export takes an hour."),
    );
    bead(&mut w, &said("2", 2, "Thanks."));
    let transport = FnTransport(|_: &ModelRequest| {
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "related": [{"to": "N1", "arrow": "cause-by"}], "unsure": []},
            {"id": "N3", "related": [], "unsure": []},
        ], "names": [{"a": "N2", "a_name": "PR", "b": "N1", "b_name": "Priya Raman"}]}))
    });
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.verdicts, report.names), (3, 1));

    // A judge reads across the scopes of a workspace. Each row says which
    // scopes its two beads belong to.
    assert_eq!(
        rows(
            &w,
            "SELECT a.text, v.earlier_scope, b.text, v.later_scope
               FROM core_memory.verdicts AS v
               JOIN core_memory.chunk_text AS a ON a.chunk_id = v.earlier_bead
               JOIN core_memory.chunk_text AS b ON b.chunk_id = v.later_bead
              ORDER BY v.seq"
        ),
        [
            row(&[
                "Ask Priya Raman about the export.",
                "acme",
                "PR says the export takes an hour.",
                "beta"
            ]),
            row(&[
                "Ask Priya Raman about the export.",
                "acme",
                "Thanks.",
                "acme"
            ]),
            row(&[
                "PR says the export takes an hour.",
                "beta",
                "Thanks.",
                "acme"
            ]),
        ]
    );
    assert_eq!(
        w.count(
            "SELECT count(*) FROM core_memory.name_links AS n
               JOIN core_memory.beads AS a ON a.bead_id = n.a_bead
               JOIN core_memory.beads AS b ON b.bead_id = n.b_bead
              WHERE a.scope = n.a_scope AND b.scope = n.b_scope AND n.a_scope <> n.b_scope"
        ),
        1
    );
    // The exported records say the same.
    let exported: Vec<(String, String)> = w
        .changes()
        .into_iter()
        .filter_map(|change| match change {
            Change::Verdict(verdict) => Some((verdict.earlier_scope, verdict.later_scope)),
            _ => None,
        })
        .collect();
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(
        exported,
        [
            pair("acme", "beta"),
            pair("acme", "acme"),
            pair("beta", "acme")
        ]
    );

    // So a host can let a role that reads one scope read what was judged
    // inside it, with a policy that looks at the row and nothing else.
    let mut role = TestRole::new(&w.db, "verdict_reader");
    role.grant(
        "GRANT USAGE ON SCHEMA core_memory TO {role};
         GRANT SELECT ON core_memory.verdicts, core_memory.name_links
            TO {role};
         CREATE POLICY host_reads ON core_memory.verdicts FOR SELECT TO {role}
             USING (earlier_scope = 'acme' AND later_scope = 'acme');
         CREATE POLICY host_reads ON core_memory.name_links FOR SELECT
             TO {role} USING (a_scope = 'acme' AND b_scope = 'acme');",
    );
    let mut admin = w.db.connect();
    admin
        .batch_execute(&format!("SET ROLE {}", role.name))
        .unwrap();
    let seen: i64 = admin
        .query_one("SELECT count(*) FROM core_memory.verdicts", &[])
        .unwrap()
        .get(0);
    let links: i64 = admin
        .query_one("SELECT count(*) FROM core_memory.name_links", &[])
        .unwrap()
        .get(0);
    assert_eq!((seen, links), (1, 0));
    admin.batch_execute("RESET ROLE").unwrap();

    // The scopes are read from the beads, whatever a statement gives, so a
    // row cannot say another scope than its beads have.
    admin
        .batch_execute(
            "INSERT INTO core_memory.verdicts (workspace_id, seq, earlier_bead, later_bead,
                 earlier_scope, later_scope, verdict, direction, call_id, columns, columns_rev)
             SELECT v.workspace_id, 900001, v.earlier_bead, v.later_bead, 'acme', 'acme',
                    'none', 'undirected', v.call_id, v.columns, 1
               FROM core_memory.verdicts AS v
              WHERE v.earlier_scope = 'acme' AND v.later_scope = 'beta'",
        )
        .unwrap();
    assert_eq!(
        rows(
            &w,
            "SELECT earlier_scope, later_scope FROM core_memory.verdicts WHERE seq = 900001"
        ),
        [row(&["acme", "beta"])]
    );
    // A bead a judge made belongs to no scope, and nothing is judged of it.
    let refused = admin
        .batch_execute(
            "INSERT INTO core_memory.beads (bead_id, workspace_id, scope, kind, state, event_id,
                 chunk_id, created_by, call_id, time_at, time_basis, created_at, seq)
             SELECT gen_random_uuid(), r.workspace_id, NULL, 'group', 'live', NULL, NULL,
                    'judge', r.call_id, r.judged_at, 'captured', r.judged_at, 900002
               FROM core_memory.judge_reads AS r;
             INSERT INTO core_memory.verdicts (workspace_id, seq, earlier_bead, later_bead,
                 verdict, direction, call_id, columns, columns_rev)
             SELECT v.workspace_id, 900003, g.bead_id, v.later_bead, 'none', 'undirected',
                    v.call_id, v.columns, 1
               FROM core_memory.verdicts AS v, core_memory.beads AS g
              WHERE v.seq = 900001 AND g.kind = 'group'",
        )
        .unwrap_err();
    let message = refused.as_db_error().unwrap().message().to_string();
    assert!(message.contains("earlier_scope"), "{message}");
}

#[test]
fn the_planner_keeps_no_sample_of_what_was_computed_from_two_beads() {
    let mut w = judging("");
    for n in 0..24 {
        bead(
            &mut w,
            &said(
                &format!("{n}"),
                n,
                &format!("OPS-{n} is remark number {n}."),
            ),
        );
    }
    let transport = FnTransport(nothing);
    while let JudgeRound::Handled(report) = round(&mut w, &transport) {
        assert_eq!(report.problem, None);
    }
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 276);
    w.db.connect()
        .batch_execute("ANALYZE core_memory.verdicts")
        .unwrap();
    let sampled = |columns: &str| {
        w.count(&format!(
            "SELECT count(*) FROM pg_stats
              WHERE schemaname = 'core_memory' AND tablename = 'verdicts'
                AND attname IN ({columns})"
        ))
    };
    assert!(
        sampled("'seq', 'verdict', 'earlier_scope', 'columns_rev'") >= 4,
        "ANALYZE collected statistics"
    );
    // What code computed about a pair says what both beads hold: how many
    // identifiers they share, for one.
    assert_eq!(sampled("'columns'"), 0);
}

// ---- what a review of the judge found ----

#[test]
fn a_reply_that_comes_after_its_lease_ran_out_stores_nothing_for_work_another_worker_holds() {
    use core_memory_core::judge::{Names, Recording, judgment, validate};
    use core_memory_core::store::{CallResult, JudgmentFinish};

    let mut w = judging("");
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    // A bead from before, with nothing to be read with: settled without a
    // call, so that each read below has a pair.
    bead(&mut w, &said("w", 0, "Said first."));
    handled(round(&mut w, &FnTransport(nothing)));
    // X is claimed by worker A, which is permitted to show it.
    let x = bead(&mut w, &said("x", 10, "X was said at ten past."));
    let a_claim = claim(&w, 4);
    let a_batch = w.store.claim_judgment(&a_claim).unwrap().unwrap();
    let a_new = [x];
    let request = permit_request(w.clock.now(), &reader, &a_new, &some_cost);
    let JudgePermit::Granted {
        call_id: a_call,
        shown: a_shown,
        ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("A was not permitted");
    };
    // Z was written before X and arrives after it. A's lease runs out and
    // worker B claims what is due: X again, and Z.
    let z = bead(&mut w, &said("z", 5, "Z was said at five past."));
    w.clock.advance_millis(60_001);
    let mut b_store = w.db.store();
    let b_claim = claim(&w, 4);
    let b_batch = b_store.claim_judgment(&b_claim).unwrap().unwrap();
    let JudgeWork::Window(b_leased) = &b_batch.work else {
        panic!("not a window read");
    };
    let b_new: Vec<BeadId> = b_leased.iter().map(|leased| leased.bead_id).collect();
    let request = permit_request(w.clock.now(), &reader, &b_new, &some_cost);
    let JudgePermit::Granted {
        call_id: b_call,
        shown: b_shown,
        ..
    } = b_store.permit_judgment(&request).unwrap()
    else {
        panic!("B was not permitted");
    };
    assert_eq!(
        b_shown.new.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
        [z, x]
    );
    let finish = |store: &mut PostgresStore,
                  call_id,
                  lease,
                  shown: &core_memory_core::store::Shown,
                  id_key,
                  reply: &str| {
        let judged = validate(reply, shown, Names::MustBeFound).unwrap();
        let write = judgment(
            shown,
            &judged,
            Recording {
                id_key,
                hold: false,
            },
        );
        store
            .finish_judgment(&JudgmentFinish {
                call_id,
                workspace: "w1",
                lease,
                result: CallResult::Accepted,
                usage: None,
                judgment: Some(&write),
                settles: None,
                reader: &reader,
                work: &[],
                at: w.clock.now(),
                check_not_before: w.clock.now(),
            })
            .unwrap()
    };

    // A's reply arrives, late. X is B's now: A stores nothing for it.
    let a_finished = finish(
        &mut w.store,
        a_call,
        a_claim.lease_until,
        &a_shown,
        &a_batch.id_key,
        r#"{"new": [{"id": "N1", "related": [], "unsure": []}], "names": []}"#,
    );
    assert_eq!((a_finished.judged, a_finished.verdicts), (0, 0));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 2);
    // B's reply: Z and X are near each other. Every pair B was shown is
    // stored, and each pair once.
    let b_finished = finish(
        &mut b_store,
        b_call,
        b_claim.lease_until,
        &b_shown,
        &b_batch.id_key,
        r#"{"new": [{"id": "N1", "related": [], "unsure": []},
                    {"id": "N2", "related": [{"to": "N1", "arrow": "see"}], "unsure": []}],
            "names": []}"#,
    );
    assert_eq!(
        (b_finished.judged, b_finished.verdicts, b_finished.edges),
        (2, 3, 1)
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 3);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
}

#[test]
fn a_late_second_read_settles_no_arrow_it_did_not_read() {
    use core_memory_core::judge::{second_judgment, validate_check};
    use core_memory_core::store::{CallResult, JudgmentFinish};

    let mut w = judging("second_read = true");
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    let (h_event, h) = message(&mut w, &said("h", 0, "The launch is on Thursday."));
    let s = bead(&mut w, &said("s", 10, "The launch moves to Friday."));
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    assert_eq!(handled(round(&mut w, &FnTransport(says))).held, 1);

    // Worker A claims the second read and is permitted.
    let a_claim = claim(&w, 4);
    let a_batch = w.store.claim_judgment(&a_claim).unwrap().unwrap();
    let JudgeWork::SecondRead { held: a_held, .. } = &a_batch.work else {
        panic!("not a second read: {:?}", a_batch.work);
    };
    let (_, heads) = a_held.chain.as_ref().expect("an arrow that ends a bead");
    assert_eq!(heads.as_slice(), [h]);
    let a_new = [s];
    let mut request = permit_request(w.clock.now(), &reader, &a_new, &some_cost);
    request.purpose = Purpose::SecondRead;
    request.window = WindowOf::These(heads);
    let JudgePermit::Granted {
        call_id: a_call,
        shown: a_shown,
        ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("the second read was not permitted");
    };
    // H is erased while A's call is out, which drops the held arrow.
    erase(&w, h_event);
    // A statement written before S arrives. A judge reads it and says S
    // replaces it: an arrow of the same source, held in turn.
    let h2 = bead(&mut w, &said("h2", 5, "The launch is on Wednesday."));
    let mut b_store = w.db.store();
    let other = FnTransport(|_: &ModelRequest| {
        answer(json!({"new": [
            {"id": "N1", "unsure": [], "related": [
                {"to": "B1", "arrow": "repl-by"}]},
        ], "names": []}))
    });
    let report = handled(w.engine.judge_once(&mut b_store, &other).unwrap());
    assert_eq!(report.held, 1, "{report:?}");
    let held = |w: &World| {
        rows(
            w,
            "SELECT source_bead::text, head_beads::text FROM core_memory.pending_chains",
        )
    };
    assert_eq!(held(&w), [vec![s.0.to_string(), format!("{{{}}}", h2.0)]]);

    // A's reply arrives: its read of (S, H) agreed. It settles nothing it
    // did not read: the arrow of (S, H2) still waits for its own.
    let a_checked = validate_check(
        r#"{"standing": [{"id": "B1", "now": "replaced"}]}"#,
        &a_shown,
    )
    .unwrap();
    let a_write = second_judgment(&a_shown, &a_checked, a_held);
    let a_finished = w
        .store
        .finish_judgment(&JudgmentFinish {
            call_id: a_call,
            workspace: "w1",
            lease: a_claim.lease_until,
            result: CallResult::Accepted,
            usage: None,
            judgment: Some(&a_write),
            settles: Some(s),
            reader: &reader,
            work: &[],
            at: w.clock.now(),
            check_not_before: w.clock.now(),
        })
        .unwrap();
    assert_eq!((a_finished.verdicts, a_finished.chains), (0, 0));
    assert_eq!(held(&w).len(), 1);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'second_read'"),
        1
    );
    assert!(chain(&w).is_empty());
}

#[test]
fn a_chain_given_in_one_read_is_written_from_its_oldest_statement_on() {
    const CHAIN: &[(&str, &str, &str)] = &[
        ("moves to Friday", "is on Thursday", "repl"),
        ("Friday is off", "moves to Friday", "withdraws"),
    ];
    let mut w = judging("second_read = true");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "The launch moves to Friday."));
    bead(&mut w, &said("3", 9, "Friday is off for now."));
    let transport = FnTransport(judge_saying(CHAIN));
    // Both wait for their second reads. Written first, the withdrawal
    // would end the statement whose replacement waits, and that could
    // then never be written.
    let first = handled(round(&mut w, &transport));
    assert_eq!((first.chains, first.held), (0, 2));
    // They are read again in the order they were held: the oldest first.
    for _ in 0..2 {
        let report = handled(round(&mut w, &transport));
        assert_eq!((report.second_read, report.chains), (true, 1), "{report:?}");
    }
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    assert_eq!(
        chain(&w),
        [
            row(&[
                "repl",
                "The launch moves to Friday.",
                "The launch is on Thursday."
            ]),
            row(&[
                "withdraws",
                "Friday is off for now.",
                "The launch moves to Friday."
            ]),
        ]
    );
    assert_eq!(current(&w), [row(&["Friday is off for now."])]);

    // Two replacements in one chain, both held: whichever source has the
    // smaller ID, the older is read first, and both are written.
    const TWO: &[(&str, &str, &str)] = &[
        ("moves to Friday", "is on Thursday", "repl"),
        ("moves to Monday", "moves to Friday", "repl"),
    ];
    let mut orders = std::collections::BTreeSet::new();
    for n in 0..8 {
        let mut w = judging("second_read = true");
        bead(
            &mut w,
            &said(&format!("a{n}"), 0, "The launch is on Thursday."),
        );
        let friday = bead(
            &mut w,
            &said(&format!("b{n}"), 5, "The launch moves to Friday."),
        );
        let monday = bead(
            &mut w,
            &said(&format!("c{n}"), 9, "The launch moves to Monday."),
        );
        orders.insert(friday < monday);
        let transport = FnTransport(judge_saying(TWO));
        while let JudgeRound::Handled(report) = round(&mut w, &transport) {
            assert_eq!(report.problem, None, "{report:?}");
        }
        assert_eq!(chain(&w).len(), 2, "run {n}");
        assert_eq!(
            current(&w),
            [row(&["The launch moves to Monday."])],
            "run {n}"
        );
    }
    assert_eq!(orders.len(), 2, "the IDs fell in one order only");
}

#[test]
fn a_held_arrow_that_can_no_longer_be_written_is_dropped_without_a_call() {
    let mut w = judging("second_read = true");
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "The launch moves to Friday."));
    let saturday = bead(&mut w, &said("3", 7, "Marketing moved it to Saturday."));
    let calls = Mutex::new(0u32);
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        *calls.lock().unwrap() += 1;
        says(request)
    });
    assert_eq!(handled(round(&mut w, &transport)).held, 1);
    // Something else replaces Thursday meanwhile: here an edge written by
    // the database's owner, as an older engine might have.
    w.db.connect()
        .execute(
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                 to_bead, call_id, created_at)
             SELECT 'w1', 900001, 'leadsto', 'repl', $1, $2, r.call_id, now()
               FROM core_memory.judge_reads AS r",
            &[&saturday.0, &thursday.0],
        )
        .unwrap();
    // The held arrow can no longer be written. It is dropped when its
    // second read comes up, and no call is made for it.
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    assert_eq!(*calls.lock().unwrap(), 1);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    // Its verdict still says what the first read said, and that it waited.
    assert_eq!(
        rows(
            &w,
            "SELECT verdict, note FROM core_memory.verdicts WHERE arrow = 'repl'"
        ),
        [row(&["leadsto", "awaits_second_read"])]
    );
}

#[test]
fn a_second_read_waits_without_a_receipt_while_a_bead_it_needs_may_not_be_shown() {
    let mut w = judging("second_read = true");
    w.store.enroll_scope("beta", "w1").unwrap();
    allow(&w, "beta");
    bead(
        &mut w,
        &said_in("beta", "1", 0, "The launch is on Thursday."),
    );
    bead(&mut w, &said("2", 9, "The launch moves to Friday."));
    let calls = Mutex::new(0u32);
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        *calls.lock().unwrap() += 1;
        says(request)
    });
    assert_eq!(handled(round(&mut w, &transport)).held, 1);
    // The scope of the earlier statement withdraws its consent. The two
    // cannot be read together now.
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.revoke_destination('beta', '{DESTINATION}')"
        ))
        .unwrap();
    for _ in 0..3 {
        let report = handled(round(&mut w, &transport));
        assert_eq!(
            (report.second_read, report.calls, report.problem),
            (true, 0, Some("no_consent"))
        );
        assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
        w.clock.advance_millis(300_000);
    }
    // No receipt was written for a call that was not made, so nothing was
    // counted against a budget, and no attempt was spent.
    assert_eq!(*calls.lock().unwrap(), 1);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
    assert_eq!(
        rows(
            &w,
            "SELECT kind, state, attempts::text, problem FROM core_memory.work"
        ),
        [row(&["second_read", "ready", "0", "no_consent"])]
    );
    // Consent comes back, and the second read is made.
    allow(&w, "beta");
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.second_read, report.chains), (true, 1));
    assert_eq!(*calls.lock().unwrap(), 2);
}

#[test]
fn a_held_arrow_whose_head_stops_while_its_second_read_is_made_is_read_again() {
    let mut w = judging("second_read = true");
    w.store.enroll_scope("beta", "w1").unwrap();
    allow(&w, "beta");
    bead(
        &mut w,
        &said_in("beta", "1", 0, "The launch is on Thursday."),
    );
    bead(&mut w, &said("2", 9, "The launch moves to Friday."));
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let calls = Mutex::new(0u32);
    let url = w.db.url.clone();
    // The second read gives the arrow again. While it is made, the scope
    // of the statement it would end is paused.
    let transport = FnTransport(|request: &ModelRequest| {
        let mut calls = calls.lock().unwrap();
        *calls += 1;
        if *calls == 2 {
            postgres::Client::connect(&url, postgres::NoTls)
                .unwrap()
                .batch_execute("SELECT core_memory.set_scope_state('beta', 'paused')")
                .unwrap();
        }
        says(request)
    });
    assert_eq!(handled(round(&mut w, &transport)).held, 1);
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.second_read,
            report.calls,
            report.chains,
            report.verdicts
        ),
        (true, 1, 0, 0)
    );
    // Nothing may be stored about the paused scope's bead now, so the
    // arrow is not written, and it is not lost either: it is still held,
    // and its second read is owed again, without an attempt spent.
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'repl'"),
        0
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        1
    );
    assert_eq!(
        rows(
            &w,
            "SELECT kind, scope, state, attempts::text, problem FROM core_memory.work"
        ),
        [row(&[
            "second_read",
            "acme",
            "ready",
            "0",
            "scope_not_active"
        ])]
    );
    assert_eq!(
        rows(
            &w,
            "SELECT verdict, note FROM core_memory.verdicts WHERE arrow = 'repl'"
        ),
        [row(&["leadsto", "awaits_second_read"])]
    );
    // The scope is active again. The second read is made again, agrees,
    // and the arrow is written.
    w.store
        .set_scope_state("beta", core_memory_core::store::ScopeState::Active)
        .unwrap();
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.second_read, report.chains), (true, 1));
    assert_eq!(*calls.lock().unwrap(), 3);
    assert_eq!(
        chain(&w),
        [row(&[
            "repl",
            "The launch moves to Friday.",
            "The launch is on Thursday."
        ])]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
}

#[test]
fn a_bead_withheld_from_the_first_call_keeps_its_reason_when_the_repair_is_not_sent() {
    for max_attempts in [3, 1] {
        let config = judge_config("second_read = false", "").replace(
            "max_attempts = 3",
            &format!("max_attempts = {max_attempts}"),
        );
        let mut w = World::with_config(&config);
        allow(&w, "acme");
        w.store.enroll_scope("beta", "w1").unwrap();
        let (gone, _) = w.accept(&said("1", 0, "One."));
        bead(&mut w, &said("2", 1, "Two."));
        // Its scope never allowed the judge: it is never shown.
        bead(&mut w, &said_in("beta", "1", 2, "Theirs."));
        let url = w.db.url.clone();
        let transport = FnTransport(|_: &ModelRequest| {
            // While the judge reads, a bead it was shown is erased, and the
            // reply is not valid: the repair cannot be made.
            let mut host = postgres::Client::connect(&url, postgres::NoTls).unwrap();
            host.execute(
                "SELECT core_memory.erase_event($1, 'user_request', 'owner')",
                &[&gone.0],
            )
            .unwrap();
            answer(json!({"new": [], "names": []}))
        });
        let report = handled(round(&mut w, &transport));
        assert_eq!((report.calls, report.problem), (1, Some("batch_changed")));
        // The bead that was never shown is put off for want of consent, as
        // it was when the first call was made: no attempt counted, and due
        // once its scope allows the judge.
        assert_eq!(
            rows(
                &w,
                "SELECT state, attempts::text, problem FROM core_memory.work
                  WHERE scope = 'beta'"
            ),
            [row(&["ready", "0", "no_consent"])],
            "max_attempts = {max_attempts}"
        );
    }
}

#[test]
fn beads_queued_after_later_ones_were_read_beside_them_are_not_read_with_them_again() {
    // Two messages stored before there was a judge.
    let mut w = World::new();
    bead(&mut w, &said("1", 0, "Before there was a judge."));
    bead(&mut w, &said("2", 1, "Also before."));
    w.engine = common::engine_with(&judge_config("second_read = false", ""), &w.clock);
    allow(&w, "acme");
    let transport = FnTransport(nothing);
    // A third arrives and is read beside the two.
    bead(&mut w, &said("3", 2, "After."));
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.new_beads, report.window_beads, report.verdicts),
        (1, 2, 2)
    );
    // The two are then queued. They are read with each other, and not
    // again with the third: this judge has read both of those pairs.
    let now = w.clock.now();
    w.store.queue_judgments("acme", None, &[], now).unwrap();
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.new_beads, report.window_beads, report.verdicts),
        (2, 0, 1)
    );
    assert_eq!(
        w.count(
            "SELECT count(*) FROM (
                 SELECT least(earlier_bead, later_bead), greatest(earlier_bead, later_bead)
                   FROM core_memory.verdicts GROUP BY 1, 2 HAVING count(*) > 1) AS twice"
        ),
        0
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 3);
    // Another judge reads them all again, as it was asked to.
    let mut other = w.engine.judge().unwrap().reader_ref.clone();
    other.binding_rev = core_memory_contract::Sha256Digest::of(b"another judge");
    let other_config = judge_config("second_read = false", "").replace("stand-in-1", "stand-in-2");
    w.engine = common::engine_with(&other_config, &w.clock);
    let this = w.engine.judge().unwrap().reader_ref.clone();
    let queued = w
        .store
        .queue_judgments("acme", Some(&this), &[], now)
        .unwrap();
    assert_eq!(
        queued,
        QueuedReads::Queued {
            chunks: 3,
            tool_calls: 0,
            embeddings: 0
        }
    );
    let report = handled(round(&mut w, &transport));
    assert_eq!((report.new_beads, report.verdicts), (3, 3));
}

#[test]
fn an_export_of_one_scope_gives_only_what_lies_inside_it_and_keeps_what_it_gave() {
    let mut w = judging("");
    w.store.enroll_scope("beta", "w1").unwrap();
    allow(&w, "beta");
    let kinds = |changes: &[Change]| changes.iter().map(kind_of).collect::<Vec<_>>();
    // A statement of `acme` takes the place of one of `beta`. Its edge
    // points into `beta`, so it is not `acme`'s.
    bead(
        &mut w,
        &said_in("beta", "1", 0, "Marketing booked Thursday."),
    );
    bead(&mut w, &said("1", 5, "The launch moves to Friday."));
    let supersedes = FnTransport(|_: &ModelRequest| {
        answer(json!({"new": [
            {"id": "N1", "related": [], "unsure": []},
            {"id": "N2", "unsure": [], "related": [
                {"to": "N1", "arrow": "repl"}]},
        ], "names": []}))
    });
    assert_eq!(handled(round(&mut w, &supersedes)).chains, 1);
    let acme = w.store.export("w1", 0, 100, Some("acme")).unwrap();
    assert_eq!(kinds(&acme), ["event"]);
    let beta = w.store.export("w1", 0, 100, Some("beta")).unwrap();
    assert_eq!(kinds(&beta), ["event"]);

    // Two parts of one account in `acme` are one memory. A consumer of
    // `acme` is given the group.
    bead(&mut w, &said("2", 60, "First half of the account."));
    bead(&mut w, &said("3", 61, "Second half of the account."));
    let grouping = FnTransport(|request: &ModelRequest| {
        let (listed, new) = shown(request);
        let halves: Vec<Value> = listed
            .iter()
            .chain(&new)
            .filter(|m| m["text"].as_str().unwrap_or_default().contains("half"))
            .map(|m| m["id"].clone())
            .collect();
        let entries: Vec<Value> = new
            .iter()
            .map(|m| {
                let mine = m["text"].as_str().unwrap_or_default().contains("part")
                    || m["text"].as_str().unwrap_or_default().contains("half");
                let related: Vec<Value> = if mine {
                    halves
                        .iter()
                        .filter(|id| **id != m["id"])
                        .filter(|id| {
                            // A new memory is compared with the listed ones
                            // and the new ones before it.
                            let at = |handle: &Value| {
                                listed.iter().chain(&new).position(|x| x["id"] == *handle)
                            };
                            at(id) < at(&m["id"])
                        })
                        .map(|id| json!({"to": id, "arrow": "same-memory"}))
                        .collect()
                } else {
                    Vec::new()
                };
                json!({"id": m["id"], "related": related, "unsure": []})
            })
            .collect();
        answer(json!({"new": entries, "names": []}))
    });
    assert_eq!(handled(round(&mut w, &grouping)).groups, 1);
    let before = w.store.export("w1", 0, 100, Some("acme")).unwrap();
    // The two halves and the earlier statement of `acme`: three pairs.
    // The pairs with `beta`'s statement are not `acme`'s.
    assert_eq!(
        kinds(&before)[1..],
        [
            "event", "event", "verdict", "verdict", "verdict", "bead", "edge", "edge"
        ]
    );
    let seen = before.last().unwrap().seq();
    // A third part arrives from `beta`, and joins the group. What `acme`
    // was given stays given: the group stays in its export, without the
    // member from `beta`, and nothing after the consumer's position names
    // `beta`'s bead.
    bead(
        &mut w,
        &said_in("beta", "2", 62, "A third half of the account."),
    );
    assert_eq!(handled(round(&mut w, &grouping)).groups, 1);
    let after = w.store.export("w1", 0, 100, Some("acme")).unwrap();
    assert_eq!(kinds(&after), kinds(&before));
    assert!(
        w.store
            .export("w1", seen, 100, Some("acme"))
            .unwrap()
            .is_empty()
    );
    // The whole workspace's export has all of it.
    let all = kinds(&w.changes());
    assert_eq!(all.iter().filter(|kind| **kind == "edge").count(), 4);
}

#[test]
fn the_tables_keep_a_chain_growing_at_its_head_whoever_writes_to_them() {
    let mut w = judging("");
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let friday = bead(&mut w, &said("2", 5, "The launch moves to Friday."));
    let saturday = bead(&mut w, &said("3", 9, "Ops says Saturday."));
    let (gone_event, gone) = message(&mut w, &said("4", 10, "Erased later."));
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    assert_eq!(handled(round(&mut w, &FnTransport(says))).chains, 1);
    erase(&w, gone_event);
    let mut admin = w.db.connect();
    // An edge by which `source` replaces `bead`, written by the owner.
    let replaces = |admin: &mut postgres::Client, source: BeadId, bead: BeadId, seq: i64| {
        admin
            .execute(
                "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                     to_bead, call_id, created_at)
                 SELECT 'w1', $3, 'leadsto', 'repl', $1, $2, r.call_id, now()
                   FROM core_memory.judge_reads AS r",
                &[&source.0, &bead.0, &seq],
            )
            .map_err(|e| e.as_db_error().unwrap().message().to_string())
    };
    // A statement that was itself replaced takes the place of nothing more,
    // and so no two statements take each other's place.
    let refused = replaces(&mut admin, thursday, saturday, 900001).unwrap_err();
    assert!(
        refused.contains("runs from a current statement to a current bead"),
        "{refused}"
    );
    let refused = replaces(&mut admin, saturday, thursday, 900002).unwrap_err();
    assert!(
        refused.contains("runs from a current statement to a current bead"),
        "{refused}"
    );
    // Nor does a statement replace itself.
    let refused = replaces(&mut admin, saturday, saturday, 900003).unwrap_err();
    assert!(refused.contains("check constraint"), "{refused}");
    // The current statement may replace the current bead.
    assert_eq!(replaces(&mut admin, saturday, friday, 900004), Ok(1));
    // A statement ends at most two beads, and all with one arrow.
    let fourth = bead(&mut w, &said("5", 11, "Ops again: Sunday."));
    let fifth = bead(&mut w, &said("6", 12, "Ops once more: Monday."));
    let refused = admin
        .execute(
            "INSERT INTO core_memory.edges (workspace_id, seq, edge_type, arrow, from_bead,
                 to_bead, call_id, created_at)
             SELECT 'w1', 900005, 'leadsto', 'withdraws', $1, $2, r.call_id, now()
               FROM core_memory.judge_reads AS r",
            &[&saturday.0, &fourth.0],
        )
        .unwrap_err();
    assert!(
        refused
            .as_db_error()
            .unwrap()
            .message()
            .contains("ends at most two beads, with one arrow"),
        "{refused}"
    );
    assert_eq!(replaces(&mut admin, saturday, fourth, 900006), Ok(1));
    let refused = replaces(&mut admin, saturday, fifth, 900007).unwrap_err();
    assert!(
        refused.contains("ends at most two beads, with one arrow"),
        "{refused}"
    );

    let refused = |admin: &mut postgres::Client,
                   sql: &str,
                   params: &[&(dyn postgres::types::ToSql + Sync)]| {
        admin
            .execute(sql, params)
            .unwrap_err()
            .as_db_error()
            .unwrap()
            .message()
            .to_string()
    };
    // A held arrow about an erased bead.
    let told = refused(
        &mut admin,
        "INSERT INTO core_memory.pending_chains (source_bead, workspace_id, arrow, head_beads,
             ordinal, call_id, proposed_at)
         SELECT $1, 'w1', 'repl', ARRAY[$2::uuid], 900008, r.call_id, now()
           FROM core_memory.judge_reads AS r",
        &[&saturday.0, &gone.0],
    );
    assert!(told.contains("only about beads that are live"), "{told}");
    // A verdict filed under a workspace that is not its beads'.
    w.store.create_workspace("w2").unwrap();
    let told = refused(
        &mut admin,
        "INSERT INTO core_memory.verdicts (workspace_id, seq, earlier_bead, later_bead,
             verdict, direction, call_id, columns, columns_rev)
         SELECT 'w2', 1, v.earlier_bead, v.later_bead, 'none', 'undirected', v.call_id,
                v.columns, 1
           FROM core_memory.verdicts AS v LIMIT 1",
        &[],
    );
    assert!(told.contains("only about beads that are live"), "{told}");
    // A name past the end of its chunk's text, and a name in a tool call,
    // which has no text of its own.
    let link = |a: uuid::Uuid, b: uuid::Uuid, end: i64| -> String {
        let (a, b) = (a.min(b), a.max(b));
        format!(
            "INSERT INTO core_memory.name_links (workspace_id, seq, a_bead, a_start, a_end,
                 b_bead, b_start, b_end, call_id, linked_at)
             SELECT 'w1', 900008, '{a}', 0, {end}, '{b}', 0, 1, r.call_id, now()
               FROM core_memory.judge_reads AS r"
        )
    };
    let told = refused(&mut admin, &link(thursday.0, friday.0, 100_000), &[]);
    assert!(
        told.contains("inside the text of each of its chunks"),
        "{told}"
    );
    let (call, _) = w.accept(&common::tool_call(
        "toolu_9",
        "Bash",
        json!({"command": "ls"}),
        "a\nb",
        None,
    ));
    let told = refused(&mut admin, &link(thursday.0, call.0, 1), &[]);
    assert!(
        told.contains("inside the text of each of its chunks"),
        "{told}"
    );
}

#[test]
fn version_7_changes_the_rules_of_held_arrows_and_nothing_else_a_host_sees() {
    let db = core_memory_store_postgres::testing::TestDb::create_at(6);
    let mut client = db.connect();
    let names: Vec<String> = client
        .query(
            "SELECT c.relname::text FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind IN ('r', 'v')
             UNION
             SELECT p.proname::text FROM pg_catalog.pg_proc AS p
              WHERE p.pronamespace = 'core_memory'::regnamespace",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    let before = common::fingerprint(&mut client, &names);
    assert!(before.len() > 200, "{}", before.len());

    core_memory_store_postgres::testing::migrate_to(&mut client, 7);

    // No table, view or function is added, and every column, right, view
    // and function is as it was. What changes are four rules, each named:
    // a statement may wait with a contradiction beside the arrow that
    // would end beads, and a contradiction's verdict may say that it
    // waits.
    let after = common::fingerprint(&mut client, &names);
    let named = |lines: Vec<&String>| -> Vec<String> {
        lines
            .iter()
            .map(|line| line.split(' ').take(3).collect::<Vec<_>>().join(" "))
            .collect()
    };
    assert_eq!(
        named(before.iter().filter(|line| !after.contains(line)).collect()),
        [
            "constraint pending_chains pending_chains_arrow_check",
            "constraint pending_chains pending_chains_head_beads_check",
            "constraint pending_chains pending_chains_pkey",
            "constraint verdicts verdicts_check3",
        ]
    );
    assert_eq!(
        named(after.iter().filter(|line| !before.contains(line)).collect()),
        [
            "constraint pending_chains pending_chains_arrow_check",
            "constraint pending_chains pending_chains_head_beads_check",
            "constraint pending_chains pending_chains_pkey",
            "constraint verdicts verdicts_note_arrow_check",
        ]
    );
    let relations = client
        .query_one(
            "SELECT count(*) FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind IN ('r', 'v')
                AND NOT c.relname = ANY ($1)",
            &[&names],
        )
        .unwrap()
        .get::<_, i64>(0);
    assert_eq!(relations, 0);
    // The rules themselves: a statement waits with one row for each kind
    // of arrow, and a contradiction is one of the kinds.
    let rule = |client: &mut postgres::Client, name: &str| -> String {
        client
            .query_one(
                "SELECT pg_catalog.pg_get_constraintdef(k.oid) FROM pg_catalog.pg_constraint AS k
                  WHERE k.conrelid = 'core_memory.pending_chains'::regclass AND k.conname = $1",
                &[&name],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(
        rule(&mut client, "pending_chains_pkey"),
        "PRIMARY KEY (source_bead, arrow)"
    );
    assert!(rule(&mut client, "pending_chains_arrow_check").contains("'!contradicts'"));
}

// ---------------------------------------------------------------------------
// A pair an operator names
// ---------------------------------------------------------------------------

const THURSDAY: &str = "The launch is on Thursday.";
const LUNCH: &str = "Lunch was good.";
const FRIDAY: &str = "The launch moves to Friday.";

/// Has the judge read `bead` beside `other`, under the request `request`.
fn nominate(
    w: &mut World,
    transport: &dyn ModelTransport,
    request: &str,
    bead: BeadId,
    other: BeadId,
) -> core_memory_core::PairRound {
    let nomination = core_memory_core::store::Nomination {
        workspace: "w1",
        request,
        bead,
        other,
    };
    w.engine
        .judge_pair(&mut w.store, transport, &nomination)
        .unwrap()
}

/// Why a request was refused, as `(code, bead)`.
fn refusal(round: &core_memory_core::PairRound) -> Option<(&'static str, Option<BeadId>)> {
    round.refused.map(|refused| (refused.problem, refused.bead))
}

/// A judge that must not be asked.
fn unasked(_: &ModelRequest) -> Result<ModelResponse, TransportError> {
    panic!("a call was made");
}

/// The texts of the memories a request shows, stored and new.
fn texts_shown(request: &ModelRequest) -> (Vec<String>, Vec<String>) {
    let texts = |memories: Vec<Value>| -> Vec<String> {
        memories
            .iter()
            .map(|memory| memory["text"].as_str().unwrap().to_string())
            .collect()
    };
    let (listed, new) = shown(request);
    (texts(listed), texts(new))
}

#[test]
fn a_pair_an_operator_names_is_read_once_and_what_it_would_end_waits_for_its_check() {
    use core_memory_core::store::{CallResult, NominatedCheck, NominatedState};

    // One new bead to a read and one shown beside it, so the judge is
    // never handed the first statement with the third. `second_read` is
    // off: what the judge's own reads end is written at once. A pair that
    // was named is checked all the same.
    let mut w = judging("max_new_beads = 1\nmax_window_beads = 1\nmax_conflict_beads = 0");
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    let lunch = bead(&mut w, &said("2", 5, LUNCH));
    let friday = bead(&mut w, &said("3", 9, FRIDAY));
    let quiet = FnTransport(nothing);
    assert_eq!(
        handled(round(&mut w, &quiet)).problem,
        Some("nothing_to_compare")
    );
    assert_eq!(handled(round(&mut w, &quiet)).verdicts, 1);
    assert_eq!(handled(round(&mut w, &quiet)).verdicts, 1);
    let judged_before = verdicts(&w);
    assert_eq!(
        judged_before,
        [
            row(&[THURSDAY, LUNCH, "none", "undirected", "", ""]),
            row(&[LUNCH, FRIDAY, "none", "undirected", "", ""]),
        ]
    );
    // Work of the judge's own that this request has nothing to do with.
    bead(&mut w, &said("4", 30, "Unrelated, and still to be judged."));
    let queue = "SELECT kind, item_id::text, state, attempts::text FROM core_memory.work";
    let text = "SELECT chunk_id::text, text FROM core_memory.chunk_text ORDER BY 1";
    let (queued, stored) = (rows(&w, queue), rows(&w, text));
    assert_eq!(queued.len(), 1);

    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let first = nominate(&mut w, &transport, "review-1", friday, thursday);

    // The read, and then its check. Each showed the two beads and no
    // other, with the bead that was named first as the new one.
    assert_eq!(first.refused, None);
    assert_eq!(first.made.len(), 2, "{first:?}");
    let (read, check) = (&first.made[0], &first.made[1]);
    assert_eq!(
        (
            read.second_read,
            read.new_beads,
            read.window_beads,
            read.calls
        ),
        (false, 1, 1, 1)
    );
    assert_eq!((read.verdicts, read.held, read.chains), (1, 1, 0));
    assert_eq!((check.second_read, check.calls, check.chains), (true, 1, 1));
    {
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(!is_check(&sent[0]) && is_check(&sent[1]));
        for request in sent.iter() {
            assert_eq!(
                texts_shown(request),
                (vec![THURSDAY.to_string()], vec![FRIDAY.to_string()])
            );
        }
    }

    // What the request returns: its calls with what each used, what was
    // said of the pair, what that wrote, and the check that wrote it.
    let record = first.record.clone().expect("a record");
    assert_eq!(record.state, NominatedState::Judged);
    assert!(record.state.is_final());
    assert_eq!((record.bead, record.other), (friday, thursday));
    assert!(record.bead_live && record.other_live);
    assert_eq!(
        record
            .calls
            .iter()
            .map(|call| (
                call.purpose,
                call.attempt,
                call.result,
                call.input_tokens,
                call.output_tokens
            ))
            .collect::<Vec<_>>(),
        [
            (
                Purpose::PairRead,
                1,
                Some(CallResult::Accepted),
                Some(500),
                Some(40)
            ),
            (
                Purpose::SecondRead,
                1,
                Some(CallResult::Accepted),
                Some(500),
                Some(40)
            ),
        ]
    );
    assert!(record.calls.iter().all(|call| call.reserved_tokens > 0));
    assert_eq!(
        first.calls,
        record
            .calls
            .iter()
            .map(|call| call.call_id)
            .collect::<Vec<_>>()
    );
    let (read_call, check_call) = (record.calls[0].call_id, record.calls[1].call_id);
    assert_eq!(
        record
            .verdicts
            .iter()
            .map(|verdict| (
                verdict.call_id,
                verdict.read_no,
                verdict.verdict.as_str(),
                verdict.arrow.map(|arrow| arrow.as_str()),
                verdict.note.map(|note| note.as_str()),
            ))
            .collect::<Vec<_>>(),
        [
            (
                read_call,
                1,
                "leadsto",
                Some("repl"),
                Some("awaits_second_read")
            ),
            (check_call, 2, "leadsto", Some("repl"), None),
        ]
    );
    assert_eq!(
        record.check,
        NominatedCheck::Made {
            call_id: check_call
        }
    );
    // The ending is written once, by the check, and says so.
    assert_eq!(
        record
            .edges
            .iter()
            .map(|edge| (
                edge.arrow.as_str(),
                edge.from_bead,
                edge.to_bead,
                edge.call_id
            ))
            .collect::<Vec<_>>(),
        [("repl", friday, thursday, check_call)]
    );
    assert_eq!(chain(&w), [row(&["repl", FRIDAY, THURSDAY])]);

    // What was there before is as it was: the text, the verdicts of the
    // judge's own reads, and the work that waits for the judge.
    assert_eq!(rows(&w, text), stored);
    assert_eq!(verdicts(&w)[..2], judged_before[..]);
    assert_eq!(verdicts(&w).len(), 4);
    assert_eq!(rows(&w, queue), queued);
    assert_eq!(
        rows(
            &w,
            "SELECT purpose FROM core_memory.outbound_calls ORDER BY seq"
        ),
        [
            row(&["judge"]),
            row(&["judge"]),
            row(&["pair_read"]),
            row(&["second_read"])
        ]
    );
    // The read's receipt has the ID its nomination holds.
    assert_eq!(
        rows(
            &w,
            "SELECT request_id, new_bead::text, other_bead::text, call_id::text
               FROM core_memory.nominations"
        ),
        [vec![
            "review-1".to_string(),
            friday.0.to_string(),
            thursday.0.to_string(),
            read_call.0.to_string()
        ]]
    );

    // Asked again, nothing is sent and the same is returned.
    let again = nominate(&mut w, &FnTransport(unasked), "review-1", friday, thursday);
    assert!(again.made.is_empty() && again.calls.is_empty());
    assert_eq!(again.refused, None);
    assert_eq!(again.record, first.record);
    // The name is that pair's, for good: other beads under it are
    // refused, the same two the other way round included.
    for (bead, other) in [(friday, lunch), (lunch, thursday), (thursday, friday)] {
        let other_pair = nominate(&mut w, &FnTransport(unasked), "review-1", bead, other);
        assert_eq!(refusal(&other_pair), Some(("request_reused", None)));
        assert_eq!(other_pair.record, None);
    }
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        4
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.nominations"), 1);
    assert_eq!(rows(&w, queue), queued);

    // The bead that waited for the judge is judged as it would have been.
    assert_eq!(handled(round(&mut w, &quiet)).verdicts, 1);
}

#[test]
fn a_bead_read_beside_a_named_one_is_still_owed_its_own_read() {
    let mut w = judging("");
    let first = bead(&mut w, &said("1", 0, THURSDAY));
    let second = bead(&mut w, &said("2", 9, FRIDAY));
    // As beads stored before a judge was configured are: nothing queued.
    w.db.connect()
        .batch_execute("DELETE FROM core_memory.work")
        .unwrap();
    let named = nominate(&mut w, &FnTransport(nothing), "r-1", second, first);
    assert_eq!(named.made.len(), 1);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 1);
    // A read of one pair is not the bead's read against the beads near
    // it. Asked to queue what no judge has read, both are queued.
    assert_eq!(
        w.store
            .queue_judgments("acme", None, &[], w.clock.now())
            .unwrap(),
        QueuedReads::Queued {
            chunks: 2,
            tool_calls: 0,
            embeddings: 0
        }
    );
    // The judge's own read does not read the named pair again: this judge
    // has said what it has to say of the two.
    let sent = Mutex::new(0u32);
    let counting = FnTransport(|request: &ModelRequest| {
        *sent.lock().unwrap() += 1;
        nothing(request)
    });
    let report = handled(round(&mut w, &counting));
    assert_eq!((report.new_beads, report.calls), (2, 1));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 2);
}

/// What each call was permitted to show and what its read is stored as
/// having shown, oldest first: the purpose, how many beads the receipt
/// names and their texts, the texts of the read's new beads, and those of
/// the beads listed beside them.
fn shown_by_calls(w: &World) -> Vec<Vec<String>> {
    let texts = |ids: &str| {
        format!(
            "(SELECT string_agg(t.text, ' | ' ORDER BY t.text)
                FROM core_memory.chunk_text AS t WHERE t.chunk_id = ANY ({ids}))"
        )
    };
    rows(
        w,
        &format!(
            "SELECT o.purpose, cardinality(o.bead_ids)::text, {}, {}, {}
               FROM core_memory.outbound_calls AS o
               LEFT JOIN core_memory.judge_reads AS r ON r.call_id = o.call_id
              ORDER BY o.seq",
            texts("o.bead_ids"),
            texts("r.new_beads"),
            texts("r.window_beads")
        ),
    )
}

const NOTE: &str = "The planning meeting is on Tuesday at ten.";
const GARDEN: &str = "The tomatoes need staking before the weekend.";
const CORRECTION: &str = "Correction: the planning meeting is on Wednesday at ten.";
const FERRY: &str = "The morning ferry now leaves at seven.";

/// Four memories stored in order by an engine that does not judge: a
/// note, something unrelated, a correction of the note, and something
/// unrelated again. Then a judge is configured and its destination
/// allowed. Its checks are as a config that says nothing of them has
/// them: made a day after an arrow is held, and shown up to twenty-four
/// memories that followed the statement. Nothing is queued for it.
/// Returns the note and the correction.
fn a_note_and_its_correction_among_others() -> (World, BeadId, BeadId) {
    let mut w = World::new();
    let note = bead(&mut w, &said("1", 0, NOTE));
    bead(&mut w, &said("2", 5, GARDEN));
    let correction = bead(&mut w, &said("3", 9, CORRECTION));
    bead(&mut w, &said("4", 12, FERRY));
    let checks = "second_read = true\ncheck_after_ms = 86400000\nmax_check_later_beads = 24";
    w.engine = common::engine_with(&judge_config(checks, ""), &w.clock);
    allow(&w, "acme");
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    (w, note, correction)
}

/// That a call for the pair of [`a_note_and_its_correction_among_others`]
/// showed the two and nothing else, in what was sent.
fn shows_the_pair_alone(request: &ModelRequest) {
    assert_eq!(
        texts_shown(request),
        (vec![NOTE.to_string()], vec![CORRECTION.to_string()])
    );
    for other in [GARDEN, FERRY] {
        assert!(!request.user.contains(other) && !request.system.contains(other));
    }
}

#[test]
fn every_call_made_for_a_named_pair_shows_its_two_beads_and_no_other() {
    use core_memory_core::store::NominatedCheck;

    // What a receipt names and what a read is stored as having shown, for
    // a call of the pair: the two, the correction as the new memory.
    let of_the_pair = |purpose: &str| {
        row(&[
            purpose,
            "2",
            &format!("{CORRECTION} | {NOTE}"),
            CORRECTION,
            NOTE,
        ])
    };
    let says = judge_saying(&[("Correction", "is on Tuesday", "repl")]);

    // ---- the read, and its check at once ----
    // A memory followed the correction, in a scope that allows the judge,
    // and a check of the judge's own would be shown it. This one is not.
    let (mut w, note, correction) = a_note_and_its_correction_among_others();
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let first = nominate(&mut w, &transport, "review-1", correction, note);
    assert_eq!(first.made.len(), 2, "{first:?}");
    assert!(matches!(
        first.record.as_ref().expect("a record").check,
        NominatedCheck::Made { .. }
    ));
    {
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(!is_check(&sent[0]) && is_check(&sent[1]));
        sent.iter().for_each(shows_the_pair_alone);
    }
    assert_eq!(
        shown_by_calls(&w),
        [of_the_pair("pair_read"), of_the_pair("second_read")]
    );
    assert_eq!(chain(&w), [row(&["repl", CORRECTION, NOTE])]);

    // ---- a check that was put off, made by the queue's worker ----
    // The scope takes its consent back while the pair is read, so the
    // check is refused its permit. A day on, with consent given again, a
    // worker draining the queue makes it: the same two beads.
    let (mut w, note, correction) = a_note_and_its_correction_among_others();
    let url = w.db.url.clone();
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let revoking = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        postgres::Client::connect(&url, postgres::NoTls)
            .unwrap()
            .batch_execute(&format!(
                "SELECT core_memory.revoke_destination('acme', '{DESTINATION}')"
            ))
            .unwrap();
        says(request)
    });
    let first = nominate(&mut w, &revoking, "review-1", correction, note);
    assert_eq!(
        first.record.expect("a record").check,
        NominatedCheck::Pending {
            source: correction,
            set_aside: false,
            problem: Some("no_consent".to_string()),
            shared: false
        }
    );
    allow(&w, "acme");
    w.clock.advance_millis(24 * 3_600_000);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let report = handled(round(&mut w, &transport));
    assert!(report.second_read);
    assert_eq!((report.new_beads, report.window_beads), (1, 1));
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    {
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(!is_check(&sent[0]) && is_check(&sent[1]));
        sent.iter().for_each(shows_the_pair_alone);
    }
    assert_eq!(
        shown_by_calls(&w),
        [of_the_pair("pair_read"), of_the_pair("second_read")]
    );
    assert_eq!(chain(&w), [row(&["repl", CORRECTION, NOTE])]);
    // The request, asked again, is answered from what the worker's check
    // stored.
    let asked = nominate(&mut w, &FnTransport(unasked), "review-1", correction, note);
    assert!(matches!(
        asked.record.expect("a record").check,
        NominatedCheck::Made { .. }
    ));

    // ---- a check whose call failed, made again by the same request ----
    let (mut w, note, correction) = a_note_and_its_correction_among_others();
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let failing = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        if is_check(request) {
            return Err(TransportError::Transient {
                message: "overloaded".into(),
                retry_after_ms: Some(5_000),
            });
        }
        says(request)
    });
    let first = nominate(&mut w, &failing, "review-1", correction, note);
    assert!(matches!(
        first.record.expect("a record").check,
        NominatedCheck::Pending { shared: false, .. }
    ));
    w.clock.advance_millis(5_000);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let again = nominate(&mut w, &transport, "review-1", correction, note);
    assert_eq!(again.made.len(), 1, "{again:?}");
    assert!(again.made[0].second_read);
    assert!(matches!(
        again.record.expect("a record").check,
        NominatedCheck::Made { .. }
    ));
    {
        let sent = requests.lock().unwrap();
        assert_eq!(
            sent.iter().map(is_check).collect::<Vec<_>>(),
            [false, true, true]
        );
        sent.iter().for_each(shows_the_pair_alone);
    }
    // Three receipts, and each names the two. A call that failed stored
    // no read.
    assert_eq!(
        shown_by_calls(&w),
        [
            of_the_pair("pair_read"),
            row(&[
                "second_read",
                "2",
                &format!("{CORRECTION} | {NOTE}"),
                "",
                ""
            ]),
            of_the_pair("second_read"),
        ]
    );
    assert_eq!(chain(&w), [row(&["repl", CORRECTION, NOTE])]);
}

#[test]
fn a_named_pair_is_checked_at_once_unless_its_statement_already_waits() {
    use core_memory_core::store::NominatedCheck;
    const DAY: i64 = 86_400_000;
    const INVITES: &str = "Invites for Friday went out.";

    // A check waits a day here, and one of the judge's own is shown up to
    // two memories that followed its statement. One new bead to a read
    // and one shown beside it, so the judge's own reads never show the
    // first statement with the third.
    let settings = "max_new_beads = 1\nmax_window_beads = 1\nmax_conflict_beads = 0\n\
                    second_read = true\ncheck_after_ms = 86400000\nmax_check_later_beads = 2";

    // Naming a pair asks for its check now, and the check shows the pair:
    // not what followed the statement, which no one named.
    let mut w = judging(settings);
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    bead(&mut w, &said("2", 5, LUNCH));
    let friday = bead(&mut w, &said("3", 9, FRIDAY));
    bead(&mut w, &said("4", 12, INVITES));
    let quiet = FnTransport(nothing);
    while round(&mut w, &quiet) != JudgeRound::Idle {}
    assert!(held(&w).is_empty());
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    let first = nominate(&mut w, &transport, "review-1", friday, thursday);
    assert_eq!(first.made.len(), 2, "{first:?}");
    assert!(matches!(
        first.record.as_ref().expect("a record").check,
        NominatedCheck::Made { .. }
    ));
    {
        let sent = requests.lock().unwrap();
        assert!(!is_check(&sent[0]) && is_check(&sent[1]));
        for request in sent.iter() {
            assert_eq!(
                texts_shown(request),
                (vec![THURSDAY.to_string()], vec![FRIDAY.to_string()])
            );
        }
    }
    assert_eq!(chain(&w), [row(&["repl", FRIDAY, THURSDAY])]);

    // A statement whose check already waits has one check, and naming a
    // pair of it does not bring that forward: the arrow the judge's own
    // read held has not waited its day.
    let mut w = judging(settings);
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    bead(&mut w, &said("2", 5, LUNCH));
    let friday = bead(&mut w, &said("3", 9, FRIDAY));
    bead(&mut w, &said("4", 12, INVITES));
    let says = judge_saying(&[
        ("moves to Friday", "Lunch was good", "!contradicts"),
        ("moves to Friday", "is on Thursday", "repl"),
    ]);
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    while round(&mut w, &transport) != JudgeRound::Idle {}
    assert_eq!(held(&w), [row(&[FRIDAY, "!contradicts", LUNCH])]);

    // That one check would show the bead of each arrow, and what followed.
    // It is more than the pair, so the request does not make it, and says
    // that the statement's check is shared.
    let shared = NominatedCheck::Pending {
        source: friday,
        set_aside: false,
        problem: None,
        shared: true,
    };
    let first = nominate(&mut w, &transport, "review-1", friday, thursday);
    assert_eq!(first.made.len(), 1, "{first:?}");
    assert_eq!((first.made[0].second_read, first.made[0].held), (false, 1));
    assert_eq!(first.record.as_ref().expect("a record").check, shared);
    assert_eq!(held(&w).len(), 2);
    assert!(chain(&w).is_empty());

    // Not a moment before the day is over, and not after it: asked again,
    // the request sends nothing. The check is the queue's, in its turn.
    w.clock.advance_millis(DAY - 1);
    assert_eq!(round(&mut w, &FnTransport(unasked)), JudgeRound::Idle);
    w.clock.advance_millis(1);
    let waiting = nominate(&mut w, &FnTransport(unasked), "review-1", friday, thursday);
    assert!(waiting.made.is_empty());
    assert_eq!(waiting.record.as_ref().expect("a record").check, shared);

    // The worker makes it, as a check of the judge's own: the bead of each
    // arrow and the memory that followed. The one check settles both.
    let before = requests.lock().unwrap().len();
    let report = handled(round(&mut w, &transport));
    assert!(report.second_read);
    {
        let sent = requests.lock().unwrap();
        assert_eq!(sent.len(), before + 1);
        assert_eq!(
            texts_shown(&sent[before]),
            (
                vec![THURSDAY.to_string(), LUNCH.to_string(), INVITES.to_string()],
                vec![FRIDAY.to_string()]
            )
        );
    }
    let settled = nominate(&mut w, &FnTransport(unasked), "review-1", friday, thursday);
    assert!(settled.made.is_empty());
    assert!(matches!(
        settled.record.as_ref().expect("a record").check,
        NominatedCheck::Made { .. }
    ));
    assert!(held(&w).is_empty());
    assert_eq!(chain(&w), [row(&["repl", FRIDAY, THURSDAY])]);
}

#[test]
fn a_check_is_shown_what_followed_only_for_an_arrow_of_the_judges_own_reads() {
    use core_memory_core::store::NominatedCheck;
    const DAY: i64 = 86_400_000;
    const INVITES: &str = "Invites for Friday went out.";
    let settings = "max_new_beads = 1\nmax_window_beads = 1\nmax_conflict_beads = 0\n\
                    second_read = true\ncheck_after_ms = 86400000\nmax_check_later_beads = 2";
    // The memories a check of FRIDAY showed beside it.
    let listed = |request: &ModelRequest| {
        assert!(is_check(request));
        let (listed, new) = texts_shown(request);
        assert_eq!(new, [FRIDAY]);
        listed
    };

    // ---- a named pair adds to a contradiction the judge's own read held ----
    // The statement waits with one arrow, about two beads. A read of the
    // judge's own held it first, so its check is shown what followed,
    // whichever read added to it last.
    let mut w = judging(settings);
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    bead(&mut w, &said("2", 5, LUNCH));
    let friday = bead(&mut w, &said("3", 9, FRIDAY));
    bead(&mut w, &said("4", 12, INVITES));
    let says = judge_saying(&[
        ("moves to Friday", "Lunch was good", "!contradicts"),
        ("moves to Friday", "is on Thursday", "!contradicts"),
    ]);
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    while round(&mut w, &transport) != JudgeRound::Idle {}
    assert_eq!(held(&w), [row(&[FRIDAY, "!contradicts", LUNCH])]);
    let first = nominate(&mut w, &transport, "review-1", friday, thursday);
    assert_eq!(first.made.len(), 1, "{first:?}");
    assert!(matches!(
        first.record.expect("a record").check,
        NominatedCheck::Pending { shared: true, .. }
    ));
    assert_eq!(
        held(&w),
        [row(&[
            FRIDAY,
            "!contradicts",
            &format!("{LUNCH} | {THURSDAY}")
        ])]
    );
    w.clock.advance_millis(DAY);
    assert!(handled(round(&mut w, &transport)).second_read);
    assert_eq!(
        listed(requests.lock().unwrap().last().unwrap()),
        [THURSDAY, LUNCH, INVITES]
    );
    assert!(held(&w).is_empty());

    // ---- two named pairs of one statement ----
    // The first request's check fails in transit and is owed again. A
    // second request names the statement with another bead, and the
    // statement now waits with an arrow about both. That check is more
    // than either pair, so neither request makes it. The worker does, and
    // shows the beads operators named and nothing that followed: no read
    // of the judge's own held any of it.
    let mut w = judging(settings);
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    let lunch = bead(&mut w, &said("2", 5, LUNCH));
    let friday = bead(&mut w, &said("3", 9, FRIDAY));
    bead(&mut w, &said("4", 12, INVITES));
    let quiet = FnTransport(nothing);
    while round(&mut w, &quiet) != JudgeRound::Idle {}
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let failing = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        if is_check(request) {
            return Err(TransportError::Transient {
                message: "overloaded".into(),
                retry_after_ms: Some(5_000),
            });
        }
        says(request)
    });
    let first = nominate(&mut w, &failing, "review-1", friday, thursday);
    assert!(matches!(
        first.record.expect("a record").check,
        NominatedCheck::Pending { shared: false, .. }
    ));
    assert_eq!(listed(requests.lock().unwrap().last().unwrap()), [THURSDAY]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    w.clock.advance_millis(5_000);
    let before = requests.lock().unwrap().len();
    let second = nominate(&mut w, &transport, "review-2", friday, lunch);
    assert_eq!(second.made.len(), 1, "{second:?}");
    assert!(!second.made[0].second_read);
    assert_eq!(
        texts_shown(&requests.lock().unwrap()[before]),
        (vec![LUNCH.to_string()], vec![FRIDAY.to_string()])
    );
    for (request, other) in [("review-1", thursday), ("review-2", lunch)] {
        let asked = nominate(&mut w, &FnTransport(unasked), request, friday, other);
        assert!(asked.made.is_empty());
        assert!(matches!(
            asked.record.expect("a record").check,
            NominatedCheck::Pending { shared: true, .. }
        ));
    }
    assert!(handled(round(&mut w, &transport)).second_read);
    assert_eq!(
        listed(requests.lock().unwrap().last().unwrap()),
        [THURSDAY, LUNCH]
    );
    assert!(held(&w).is_empty());
    for (request, other) in [("review-1", thursday), ("review-2", lunch)] {
        let asked = nominate(&mut w, &FnTransport(unasked), request, friday, other);
        assert!(matches!(
            asked.record.expect("a record").check,
            NominatedCheck::Made { .. }
        ));
    }
}

#[test]
fn a_named_pair_is_refused_before_anything_is_sent() {
    use core_memory_core::store::{NominatedState, ScopeState};

    let mut w = judging("");
    // A scope of the same workspace that has not allowed the judge, and a
    // workspace of its own.
    w.store.enroll_scope("beta", "w1").unwrap();
    w.db.connect()
        .batch_execute(
            "INSERT INTO core_memory.workspaces (workspace_id, id_key, created_at)
             VALUES ('w2', decode(repeat('09', 32), 'hex'), clock_timestamp());
             INSERT INTO core_memory.workspace_seq (workspace_id, last_seq) VALUES ('w2', 0);
             SELECT core_memory.enroll_scope('elsewhere', 'w2');",
        )
        .unwrap();
    allow(&w, "elsewhere");
    let (ours_event, ours) = message(&mut w, &said("1", 0, "Ours, and allowed."));
    let kept = bead(&mut w, &said("2", 1, "Ours too."));
    let theirs = bead(&mut w, &said_in("beta", "1", 2, "Theirs, and not allowed."));
    let foreign = bead(
        &mut w,
        &said_in("elsewhere", "1", 3, "Another workspace's."),
    );
    let nowhere = BeadId(uuid::Uuid::from_u128(7));

    let sent = Mutex::new(0u32);
    let transport = FnTransport(|request: &ModelRequest| {
        *sent.lock().unwrap() += 1;
        nothing(request)
    });
    let receipts = |w: &World| w.count("SELECT count(*) FROM core_memory.outbound_calls");

    // A request that names nothing the judge could read.
    for (request, bead, other, why) in [
        ("not a name", ours, kept, ("bad_request_id", None)),
        ("r-same", ours, ours, ("same_bead", Some(ours))),
        ("r-unknown", ours, nowhere, ("unknown_bead", Some(nowhere))),
        // A bead of another workspace is refused as one that does not
        // exist is.
        ("r-foreign", foreign, ours, ("unknown_bead", Some(foreign))),
    ] {
        let round = nominate(&mut w, &transport, request, bead, other);
        assert_eq!(refusal(&round), Some(why), "{request}");
        assert_eq!(round.record, None);
    }
    let elsewhere = core_memory_core::store::Nomination {
        workspace: "w3",
        request: "r-1",
        bead: ours,
        other: kept,
    };
    let round = w
        .engine
        .judge_pair(&mut w.store, &transport, &elsewhere)
        .unwrap();
    assert_eq!(refusal(&round), Some(("unknown_workspace", None)));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.nominations"), 0);

    // A scope that has not allowed the judge's destination, whichever of
    // the two beads is its own. The request is on record with nothing
    // sent, and may be asked again.
    for (request, bead, other) in [("r-other", ours, theirs), ("r-new", theirs, ours)] {
        let round = nominate(&mut w, &transport, request, bead, other);
        assert_eq!(refusal(&round), Some(("no_consent", Some(theirs))));
        let record = round.record.expect("a record");
        assert_eq!(record.state, NominatedState::NotRead);
        assert!(!record.state.is_final() && record.calls.is_empty());
    }
    // A scope that is no longer active.
    w.store.set_scope_state("acme", ScopeState::Paused).unwrap();
    let round = nominate(&mut w, &transport, "r-paused", kept, ours);
    assert_eq!(refusal(&round), Some(("scope_not_active", Some(kept))));
    w.store.set_scope_state("acme", ScopeState::Active).unwrap();
    // A judge reading in the workspace: one reads at a time. Nothing is
    // kept of a request that was turned away for that.
    let reading = w.store.claim_judgment(&claim(&w, 4)).unwrap();
    assert!(reading.is_some());
    let round = nominate(&mut w, &transport, "r-busy", kept, ours);
    assert_eq!(refusal(&round), Some(("judge_busy", None)));
    assert_eq!(round.record, None);
    w.clock.advance_millis(60_001);

    assert_eq!((*sent.lock().unwrap(), receipts(&w)), (0, 0));
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'pair_read'"),
        0
    );

    // Once the scope allows the judge, the same request is decided afresh
    // and read.
    allow(&w, "beta");
    let round = nominate(&mut w, &transport, "r-other", ours, theirs);
    assert_eq!(round.refused, None);
    let record = round.record.expect("a record");
    assert_eq!(record.state, NominatedState::Judged);
    assert_eq!(
        record
            .verdicts
            .iter()
            .map(|verdict| verdict.verdict.as_str())
            .collect::<Vec<_>>(),
        ["none"]
    );
    assert_eq!((*sent.lock().unwrap(), receipts(&w)), (1, 1));

    // A bead that was erased: refused for a new request, and for one that
    // was put off before.
    erase(&w, ours_event);
    let round = nominate(&mut w, &transport, "r-erased", kept, ours);
    assert_eq!(refusal(&round), Some(("bead_erased", Some(ours))));
    assert_eq!(round.record, None);
    let round = nominate(&mut w, &transport, "r-new", theirs, ours);
    assert_eq!(refusal(&round), Some(("bead_erased", Some(ours))));
    assert_eq!(
        round.record.map(|record| (record.state, record.other_live)),
        Some((NominatedState::NotRead, false))
    );
    // What was read of it before it was erased went with it, and the
    // request is not read again.
    let round = nominate(&mut w, &transport, "r-other", ours, theirs);
    assert_eq!(round.refused, None);
    let record = round.record.expect("a record");
    assert_eq!(
        (record.state, record.bead_live, record.verdicts.len()),
        (NominatedState::Judged, false, 0)
    );
    assert_eq!((*sent.lock().unwrap(), receipts(&w)), (1, 1));
}

#[test]
fn a_named_pair_waits_for_the_days_budget_as_every_read_does() {
    use core_memory_core::store::NominatedState;

    let mut w = World::with_config(&judge_config(
        "second_read = false\nmax_new_beads = 1",
        "[binding.budget]\nmax_requests_per_day = 1\nmax_tokens_per_day = 1000000\n",
    ));
    allow(&w, "acme");
    let first = bead(&mut w, &said("0", 0, "Said first."));
    let second = bead(&mut w, &said("1", 1, "Said second."));
    let quiet = FnTransport(nothing);
    assert_eq!(handled(round(&mut w, &quiet)).calls, 0);
    // The day's one call goes to the judge's own read of the two.
    assert_eq!(handled(round(&mut w, &quiet)).judged, 1);

    let refused = nominate(&mut w, &FnTransport(unasked), "r-1", second, first);
    assert_eq!(refusal(&refused), Some(("over_budget", None)));
    assert_eq!(
        refused.record.map(|record| record.state),
        Some(NominatedState::NotRead)
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);

    // T0 is 07:33 UTC. Past midnight the budget is whole again, and the
    // same request is read. The judge read these two before, as its own
    // work: what it said then stands beside what it says now.
    w.clock.advance_millis(17 * 3_600_000);
    let read = nominate(&mut w, &quiet, "r-1", second, first);
    assert_eq!(read.refused, None);
    assert_eq!(
        read.record.map(|record| record.state),
        Some(NominatedState::Judged)
    );
    assert_eq!(
        rows(
            &w,
            "SELECT o.purpose, v.verdict
               FROM core_memory.verdicts AS v
               JOIN core_memory.outbound_calls AS o ON o.call_id = v.call_id
              ORDER BY v.seq"
        ),
        [row(&["judge", "none"]), row(&["pair_read", "none"])]
    );
}

#[test]
fn a_named_pair_is_decided_again_before_its_check_and_before_anything_is_stored() {
    use core_memory_core::store::{CallResult, NominatedCheck, NominatedState};

    let mut w = judging("");
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    let friday = bead(&mut w, &said("2", 9, FRIDAY));
    let url = w.db.url.clone();
    let checks: Mutex<Vec<bool>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    // While the judge reads the pair, the scope takes its consent back.
    let transport = FnTransport(|request: &ModelRequest| {
        checks.lock().unwrap().push(is_check(request));
        if !is_check(request) {
            postgres::Client::connect(&url, postgres::NoTls)
                .unwrap()
                .batch_execute(&format!(
                    "SELECT core_memory.revoke_destination('acme', '{DESTINATION}')"
                ))
                .unwrap();
        }
        says(request)
    });
    let first = nominate(&mut w, &transport, "r-1", friday, thursday);
    // What was sent while the scope allowed it is on record, with what it
    // used, and what the judge said is kept. Its check is a call of its
    // own and is permitted on its own: nothing is sent for it now, and no
    // receipt is written. The earlier statement stands.
    assert_eq!(first.refused, None);
    assert_eq!(*checks.lock().unwrap(), [false]);
    assert_eq!(first.made.len(), 2, "{first:?}");
    assert_eq!(
        (first.made[1].calls, first.made[1].problem),
        (0, Some("no_consent"))
    );
    let record = first.record.expect("a record");
    assert_eq!(record.state, NominatedState::Judged);
    assert_eq!(
        record
            .calls
            .iter()
            .map(|call| (call.purpose, call.result, call.input_tokens))
            .collect::<Vec<_>>(),
        [(Purpose::PairRead, Some(CallResult::Accepted), Some(500))]
    );
    assert_eq!(
        record.check,
        NominatedCheck::Pending {
            source: friday,
            set_aside: false,
            problem: Some("no_consent".to_string()),
            shared: false
        }
    );
    assert!(record.edges.is_empty() && chain(&w).is_empty());
    assert_eq!(current(&w), [row(&[THURSDAY]), row(&[FRIDAY])]);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );

    // Consent is given again. The request, asked again, does not read the
    // pair a second time. It gives the check that is still owed its turn.
    allow(&w, "acme");
    w.clock.advance_millis(24 * 3_600_000);
    let second = nominate(&mut w, &transport, "r-1", friday, thursday);
    assert_eq!(*checks.lock().unwrap(), [false, true]);
    assert_eq!(second.made.len(), 1);
    assert!(second.made[0].second_read);
    let record = second.record.expect("a record");
    assert!(matches!(record.check, NominatedCheck::Made { .. }));
    assert_eq!(record.calls.len(), 2);
    assert_eq!(chain(&w), [row(&["repl", FRIDAY, THURSDAY])]);

    // A bead erased while the judge reads the pair: the call is on record
    // as made and answered, with what it used, and nothing is stored of
    // what it said.
    let (monday_event, monday) = message(&mut w, &said("3", 20, "The review is on Monday."));
    let tuesday = bead(&mut w, &said("4", 29, "The review moves to Tuesday."));
    let url = w.db.url.clone();
    let says = judge_saying(&[("moves to Tuesday", "is on Monday", "repl")]);
    let erasing = FnTransport(move |request: &ModelRequest| {
        postgres::Client::connect(&url, postgres::NoTls)
            .unwrap()
            .execute(
                "SELECT core_memory.erase_event($1, 'user_request', 'owner')",
                &[&monday_event.0],
            )
            .unwrap();
        says(request)
    });
    let stored = w.count("SELECT count(*) FROM core_memory.verdicts");
    let lost = nominate(&mut w, &erasing, "r-2", tuesday, monday);
    assert_eq!(lost.refused, None);
    assert_eq!(lost.made.len(), 1);
    assert_eq!((lost.made[0].calls, lost.made[0].judged), (1, 0));
    let record = lost.record.expect("a record");
    assert_eq!(
        (record.state, record.bead_live, record.other_live),
        (NominatedState::NotStored, true, false)
    );
    assert_eq!(
        record
            .calls
            .iter()
            .map(|call| (call.result, call.input_tokens, call.output_tokens))
            .collect::<Vec<_>>(),
        [(Some(CallResult::Accepted), Some(500), Some(40))]
    );
    assert!(record.verdicts.is_empty() && record.edges.is_empty());
    assert_eq!(record.check, NominatedCheck::NotNeeded);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), stored);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'pair_read'"),
        0
    );
    // It is over: asked again, nothing is sent.
    let again = nominate(&mut w, &FnTransport(unasked), "r-2", tuesday, monday);
    assert!(again.made.is_empty());
    assert_eq!(
        again.record.map(|record| record.state),
        Some(NominatedState::NotStored)
    );
}

#[test]
fn a_named_pair_whose_call_may_have_been_made_is_held_and_never_read_again() {
    use core_memory_core::store::{
        CallResult, NominatedRead, NominatedState, Nomination, NominationClaim, NominationClaimed,
    };

    let mut w = judging("");
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    let first = bead(&mut w, &said("1", 0, THURSDAY));
    let second = bead(&mut w, &said("2", 9, FRIDAY));

    // A call that timed out after it was sent.
    let sent = Mutex::new(0u32);
    let timeout = FnTransport(|_: &ModelRequest| {
        *sent.lock().unwrap() += 1;
        Err(TransportError::InDoubt {
            message: "timed out".into(),
        })
    });
    let timed_out = nominate(&mut w, &timeout, "r-1", second, first);
    assert_eq!(timed_out.refused, None);
    let record = timed_out.record.expect("a record");
    assert_eq!(record.state, NominatedState::InDoubt);
    assert!(record.state.is_final());
    assert_eq!(
        record
            .calls
            .iter()
            .map(|call| call.result)
            .collect::<Vec<_>>(),
        [Some(CallResult::InDoubt)]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'pair_read'"),
        0
    );
    // It is not read again, by this judge or a working one.
    let again = nominate(&mut w, &FnTransport(unasked), "r-1", second, first);
    assert!(again.made.is_empty());
    assert_eq!(
        again.record.map(|record| record.state),
        Some(NominatedState::InDoubt)
    );
    assert_eq!(*sent.lock().unwrap(), 1);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 0);

    // A worker that was permitted and never said how its call ended.
    let now = w.clock.now();
    let nomination = Nomination {
        workspace: "w1",
        request: "r-2",
        bead: second,
        other: first,
    };
    let claimed = NominationClaim {
        nomination,
        now,
        lease_until: now.plus_millis(60_000),
        max_attempts: 3,
    };
    let NominationClaimed::Leased { call_id, .. } = w.store.claim_nomination(&claimed).unwrap()
    else {
        panic!("the request was not handed out");
    };
    // Another worker asking for the same request is told it is being
    // read.
    assert_eq!(
        w.db.store().claim_nomination(&claimed).unwrap(),
        NominationClaimed::InProgress
    );
    let (new, beside) = ([second], [first]);
    let mut request = permit_request(now, &reader, &new, &some_cost);
    request.purpose = Purpose::PairRead;
    request.window = WindowOf::These(&beside);
    // A permit names the lease its work is held under. Under another,
    // nothing is permitted and no receipt is written.
    request.nominated = Some(NominatedRead {
        call_id,
        lease: now.plus_millis(1),
    });
    assert_eq!(
        w.store.permit_judgment(&request).unwrap(),
        JudgePermit::NothingToJudge(Vec::new())
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
    // A pair is read for a nomination and for nothing else.
    request.nominated = None;
    assert!(w.store.permit_judgment(&request).is_err());
    request.nominated = Some(NominatedRead {
        call_id,
        lease: claimed.lease_until,
    });
    let JudgePermit::Granted {
        call_id: permitted, ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("the read was not permitted");
    };
    // Its receipt has the ID the nomination holds, and a receipt has one
    // ID: the same read cannot be permitted twice.
    assert_eq!(permitted, call_id);
    assert!(w.store.permit_judgment(&request).is_err());
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        2
    );

    // While its lease lasts the request is being read. After that it is
    // in doubt: a call was permitted, and nothing says how it ended.
    let during = nominate(&mut w, &FnTransport(unasked), "r-2", second, first);
    assert_eq!(during.refused, None);
    assert_eq!(
        during.record.map(|record| record.state),
        Some(NominatedState::Reading)
    );
    // One judge reads in a workspace at a time, and this is one: the
    // queue's judge is handed nothing meanwhile, though both beads wait
    // for it.
    assert!(matches!(
        round(&mut w, &FnTransport(unasked)),
        JudgeRound::Idle
    ));
    w.clock.advance_millis(60_001);
    let after = nominate(&mut w, &FnTransport(unasked), "r-2", second, first);
    let record = after.record.expect("a record");
    assert_eq!(record.state, NominatedState::InDoubt);
    assert_eq!(
        record
            .calls
            .iter()
            .map(|call| (call.call_id, call.result))
            .collect::<Vec<_>>(),
        [(call_id, None)]
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'pair_read'"),
        0
    );
    assert_eq!(*sent.lock().unwrap(), 1);
    // The queue's judge reads again, and its own work is as it was left.
    assert!(matches!(
        round(&mut w, &FnTransport(nothing)),
        JudgeRound::Handled(_)
    ));
}

#[test]
fn a_request_keeps_its_own_check_when_its_pair_is_named_again() {
    use core_memory_core::store::NominatedCheck;

    let mut w = judging("");
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    let friday = bead(&mut w, &said("2", 9, FRIDAY));
    let waiting = "SELECT count(*) FROM core_memory.pending_chains";
    // A read that says the later statement replaces the earlier, and a
    // check that says the earlier stands.
    let reads = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let unconfirmed = FnTransport(|request: &ModelRequest| {
        if is_check(request) {
            nothing(request)
        } else {
            reads(request)
        }
    });
    let first = nominate(&mut w, &unconfirmed, "r-1", friday, thursday);
    let settled = first.record.clone().expect("a record");
    let NominatedCheck::Made {
        call_id: first_check,
    } = settled.check
    else {
        panic!("the check was not made: {settled:?}");
    };
    assert_eq!((settled.calls.len(), settled.verdicts.len()), (2, 2));
    assert!(settled.edges.is_empty());
    assert_eq!(w.count(waiting), 0);

    // The same two under a new name, which is a new read of them. Its
    // check cannot be made: the scope took its consent back meanwhile.
    let url = w.db.url.clone();
    let revoking = FnTransport(|request: &ModelRequest| {
        postgres::Client::connect(&url, postgres::NoTls)
            .unwrap()
            .batch_execute(&format!(
                "SELECT core_memory.revoke_destination('acme', '{DESTINATION}')"
            ))
            .unwrap();
        reads(request)
    });
    let second = nominate(&mut w, &revoking, "r-2", friday, thursday);
    assert_eq!(
        second.record.expect("a record").check,
        NominatedCheck::Pending {
            source: friday,
            set_aside: false,
            problem: Some("no_consent".to_string()),
            shared: false
        }
    );
    assert_eq!(w.count(waiting), 1);

    // What the first request has is its own, and as it was: its check,
    // the calls and what they said. The arrow that waits is the second's.
    let again = nominate(&mut w, &FnTransport(unasked), "r-1", friday, thursday);
    assert_eq!(again.record, first.record);
    // Nor does the first make the second's check for it once that may be
    // made: a request that has had its read and its check makes no call.
    allow(&w, "acme");
    w.clock.advance_millis(24 * 3_600_000);
    let again = nominate(&mut w, &FnTransport(unasked), "r-1", friday, thursday);
    assert!(again.made.is_empty() && again.calls.is_empty());
    assert_eq!(again.record, first.record);
    assert_eq!(w.count(waiting), 1);

    // The second, asked again, gives its own check its turn.
    let checked = nominate(&mut w, &unconfirmed, "r-2", friday, thursday);
    assert_eq!(checked.made.len(), 1);
    let record = checked.record.expect("a record");
    let NominatedCheck::Made {
        call_id: second_check,
    } = record.check
    else {
        panic!("the check was not made: {record:?}");
    };
    assert_ne!(second_check, first_check);
    assert_eq!((record.calls.len(), record.verdicts.len()), (2, 2));
    assert_eq!(w.count(waiting), 0);
    let again = nominate(&mut w, &FnTransport(unasked), "r-1", friday, thursday);
    assert_eq!(again.record, first.record);
}

#[test]
fn a_named_pair_no_worker_read_holds_no_work_once_a_bead_of_it_is_erased() {
    use core_memory_core::store::{
        NominatedState, Nomination, NominationClaim, NominationClaimed, NominationRefusal,
    };

    let mut w = judging("");
    let (first_event, first) = message(&mut w, &said("1", 0, THURSDAY));
    let (_, second) = message(&mut w, &said("2", 9, FRIDAY));
    let held = "SELECT count(*) FROM core_memory.work WHERE kind = 'pair_read'";
    let claim = |w: &World| {
        let now = w.clock.now();
        NominationClaim {
            nomination: Nomination {
                workspace: "w1",
                request: "r-1",
                bead: second,
                other: first,
            },
            now,
            lease_until: now.plus_millis(60_000),
            max_attempts: 3,
        }
    };

    // A worker takes the request and is not heard of again.
    let taken = claim(&w);
    assert!(matches!(
        w.store.claim_nomination(&taken).unwrap(),
        NominationClaimed::Leased { .. }
    ));
    assert_eq!(w.count(held), 1);
    // The bead shown beside the other is erased. The work is the other
    // bead's, so the erasure leaves it.
    erase(&w, first_event);
    assert_eq!(w.count(held), 1);
    assert_eq!(
        w.store.claim_nomination(&claim(&w)).unwrap(),
        NominationClaimed::InProgress
    );

    // Once the lease has run out the request is refused, for good, and
    // its work goes: nothing would ever take it.
    w.clock.advance_millis(60_001);
    assert_eq!(
        w.store.claim_nomination(&claim(&w)).unwrap(),
        NominationClaimed::Refused(NominationRefusal::Erased(first))
    );
    assert_eq!(w.count(held), 0);
    let asked = nominate(&mut w, &FnTransport(unasked), "r-1", second, first);
    assert_eq!(refusal(&asked), Some(("bead_erased", Some(first))));
    assert_eq!(
        asked
            .record
            .map(|record| (record.state, record.bead_live, record.other_live)),
        Some((NominatedState::NotRead, true, false))
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        0
    );
}

#[test]
fn what_a_named_pair_is_given_is_kept_as_said_and_nothing_ends_without_its_check() {
    use core_memory_core::store::NominatedCheck;

    // `second_read` is off for the judge's own reads.
    let mut w = judging("");
    let thursday = bead(&mut w, &said("1", 0, THURSDAY));
    let maybe = bead(&mut w, &said("2", 9, "Maybe Friday would be better?"));
    let vendor = bead(&mut w, &said("3", 20, VENDOR));
    let legal = bead(&mut w, &said("4", 25, LEGAL));
    let said_of = |round: &core_memory_core::PairRound| -> Vec<(u8, String, Option<String>)> {
        round
            .record
            .as_ref()
            .expect("a record")
            .verdicts
            .iter()
            .map(|verdict| {
                (
                    verdict.read_no,
                    verdict.verdict.as_str().to_string(),
                    verdict.note.map(|note| note.as_str().to_string()),
                )
            })
            .collect()
    };

    // A judge that cannot tell is not a judge that says no.
    let cannot_tell = FnTransport(|request: &ModelRequest| {
        let (_, new) = shown(request);
        answer(json!({"new": [
            {"id": new[0]["id"], "related": [], "unsure": ["B1"]},
        ], "names": []}))
    });
    let unsure = nominate(&mut w, &cannot_tell, "r-unsure", legal, thursday);
    assert_eq!(said_of(&unsure), [(1, "unsure".to_string(), None)]);
    let none = nominate(&mut w, &FnTransport(nothing), "r-none", vendor, thursday);
    assert_eq!(said_of(&none), [(1, "none".to_string(), None)]);
    for round in [&unsure, &none] {
        let record = round.record.as_ref().unwrap();
        assert_eq!(round.made.len(), 1);
        assert_eq!(record.check, NominatedCheck::NotNeeded);
        assert!(record.edges.is_empty());
    }

    // An ending the check does not give again: the earlier statement
    // stands, and both verdicts are kept.
    let says = judge_saying(&[("Maybe Friday", "is on Thursday", "repl")]);
    let doubted = FnTransport(|request: &ModelRequest| {
        if is_check(request) {
            return checked(request, |_, _| "stands");
        }
        says(request)
    });
    let ending = nominate(&mut w, &doubted, "r-ending", maybe, thursday);
    assert_eq!(ending.made.len(), 2);
    assert_eq!((ending.made[0].held, ending.made[0].chains), (1, 0));
    assert_eq!(
        said_of(&ending),
        [
            (
                1,
                "leadsto".to_string(),
                Some("awaits_second_read".to_string())
            ),
            (2, "none".to_string(), None),
        ]
    );
    let record = ending.record.as_ref().unwrap();
    assert!(matches!(record.check, NominatedCheck::Made { .. }));
    assert!(record.edges.is_empty() && chain(&w).is_empty());
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.pending_chains"),
        0
    );

    // A contradiction is held for its check too, and written by it. Both
    // statements stay current.
    let says = judge_saying(&[("does not renew", "renews by itself", "!contradicts")]);
    let odds = nominate(&mut w, &FnTransport(says), "r-odds", legal, vendor);
    assert_eq!(odds.made.len(), 2);
    assert_eq!((odds.made[0].held, odds.made[0].edges), (1, 0));
    let record = odds.record.as_ref().unwrap();
    let check_call = record.calls[1].call_id;
    assert_eq!(
        record.check,
        NominatedCheck::Made {
            call_id: check_call
        }
    );
    assert_eq!(
        record
            .edges
            .iter()
            .map(|edge| (edge.arrow.as_str(), edge.call_id))
            .collect::<Vec<_>>(),
        [("!contradicts", check_call)]
    );
    assert_eq!(current(&w).len(), 4);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 1);
}

#[test]
fn a_check_under_way_settles_no_arrow_held_since_it_was_asked() {
    use core_memory_core::judge::{
        Names, Recording, judgment, second_judgment, validate, validate_check,
    };
    use core_memory_core::store::{
        CallResult, JudgmentFinish, NominatedRead, Nomination, NominationClaim, NominationClaimed,
    };

    let mut w = judging("second_read = true");
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    bead(&mut w, &said("h", 0, THURSDAY));
    let c = bead(&mut w, &said("c", 5, "Friday is a holiday at the venue."));
    let s = bead(&mut w, &said("s", 10, FRIDAY));
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    assert_eq!(handled(round(&mut w, &FnTransport(says))).held, 1);

    // Worker A claims the check of that arrow and is permitted.
    let a_claim = claim(&w, 4);
    let a_batch = w.store.claim_judgment(&a_claim).unwrap().unwrap();
    let JudgeWork::SecondRead { held: a_held, .. } = &a_batch.work else {
        panic!("not a second read: {:?}", a_batch.work);
    };
    let (_, heads) = a_held.chain.as_ref().expect("an arrow that ends a bead");
    let a_new = [s];
    let mut request = permit_request(w.clock.now(), &reader, &a_new, &some_cost);
    request.purpose = Purpose::SecondRead;
    request.window = WindowOf::These(heads);
    let JudgePermit::Granted {
        call_id: a_call,
        shown: a_shown,
        ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("the check was not permitted");
    };

    // A's lease runs out while its call is out. An operator names the
    // same statement and another memory, and the judge finds them at
    // odds: a second arrow is held for the statement.
    w.clock.advance_millis(60_001);
    let mut b_store = w.db.store();
    let now = w.clock.now();
    let b_claim = NominationClaim {
        nomination: Nomination {
            workspace: "w1",
            request: "r-1",
            bead: s,
            other: c,
        },
        now,
        lease_until: now.plus_millis(60_000),
        max_attempts: 3,
    };
    let NominationClaimed::Leased {
        call_id: b_call,
        id_key,
    } = b_store.claim_nomination(&b_claim).unwrap()
    else {
        panic!("the request was not handed out");
    };
    let (b_new, b_beside) = ([s], [c]);
    let mut request = permit_request(now, &reader, &b_new, &some_cost);
    request.purpose = Purpose::PairRead;
    request.window = WindowOf::These(&b_beside);
    request.nominated = Some(NominatedRead {
        call_id: b_call,
        lease: b_claim.lease_until,
    });
    let JudgePermit::Granted { shown: b_shown, .. } = b_store.permit_judgment(&request).unwrap()
    else {
        panic!("the read was not permitted");
    };
    let judged = validate(
        r#"{"new": [{"id": "N1", "unsure": [], "related": [
            {"to": "B1", "arrow": "!contradicts"}]}], "names": []}"#,
        &b_shown,
        Names::MustBeFound,
    )
    .unwrap();
    let b_write = judgment(
        &b_shown,
        &judged,
        Recording {
            id_key: &id_key,
            hold: true,
        },
    );
    let b_finished = b_store
        .finish_judgment(&JudgmentFinish {
            call_id: b_call,
            workspace: "w1",
            lease: b_claim.lease_until,
            result: CallResult::Accepted,
            usage: None,
            judgment: Some(&b_write),
            settles: None,
            reader: &reader,
            work: &[],
            at: now,
            // A named pair's check does not wait.
            check_not_before: now,
        })
        .unwrap();
    assert_eq!((b_finished.verdicts, b_finished.held), (1, 1));
    assert_eq!(held(&w).len(), 2);

    // A's reply arrives: the first arrow is given again. A was not asked
    // about the second, so what it says settles neither. Both wait for a
    // check that is asked about both.
    let a_checked = validate_check(
        r#"{"standing": [{"id": "B1", "now": "replaced"}]}"#,
        &a_shown,
    )
    .unwrap();
    let a_write = second_judgment(&a_shown, &a_checked, a_held);
    let a_finished = w
        .store
        .finish_judgment(&JudgmentFinish {
            call_id: a_call,
            workspace: "w1",
            lease: a_claim.lease_until,
            result: CallResult::Accepted,
            usage: None,
            judgment: Some(&a_write),
            settles: Some(s),
            reader: &reader,
            work: &[],
            at: w.clock.now(),
            check_not_before: w.clock.now(),
        })
        .unwrap();
    assert_eq!((a_finished.verdicts, a_finished.chains), (0, 0));
    assert_eq!(held(&w).len(), 2);
    assert!(chain(&w).is_empty());
    assert_eq!(
        rows(
            &w,
            "SELECT state FROM core_memory.work WHERE kind = 'second_read'"
        ),
        [row(&["ready"])]
    );

    // That check is made, of the statement and both memories, and writes
    // what it gives again.
    let both = FnTransport(|request: &ModelRequest| {
        checked(request, |_, other| {
            if other["text"]
                .as_str()
                .unwrap_or_default()
                .contains("Thursday")
            {
                "replaced"
            } else {
                "disputed"
            }
        })
    });
    let report = handled(round(&mut w, &both));
    assert_eq!(
        (report.second_read, report.window_beads, report.chains),
        (true, 2, 1)
    );
    assert!(held(&w).is_empty());
    assert_eq!(chain(&w), [row(&["repl", FRIDAY, THURSDAY])]);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = '!contradicts'"),
        1
    );
}

#[test]
fn version_8_adds_nominations_and_changes_nothing_else_a_host_sees() {
    let db = core_memory_store_postgres::testing::TestDb::create_at(7);
    let mut client = db.connect();
    let names: Vec<String> = client
        .query(
            "SELECT c.relname::text FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind IN ('r', 'v')
             UNION
             SELECT p.proname::text FROM pg_catalog.pg_proc AS p
              WHERE p.pronamespace = 'core_memory'::regnamespace",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    let before = common::fingerprint(&mut client, &names);
    assert!(before.len() > 200, "{}", before.len());

    core_memory_store_postgres::testing::migrate_to(&mut client, 8);

    let after = common::fingerprint(&mut client, &names);
    let named = |lines: Vec<&String>| -> Vec<String> {
        lines
            .iter()
            .map(|line| line.split(' ').take(3).collect::<Vec<_>>().join(" "))
            .collect()
    };
    assert_eq!(
        named(before.iter().filter(|line| !after.contains(line)).collect()),
        [
            "constraint outbound_calls outbound_calls_purpose_check",
            "constraint work work_kind_check",
        ]
    );
    assert_eq!(
        named(after.iter().filter(|line| !before.contains(line)).collect()),
        [
            "constraint outbound_calls outbound_calls_purpose_check",
            "constraint work work_kind_check",
            "trigger outbound_calls CREATE",
        ]
    );
    // One table and the two functions that keep its rules are added: no
    // view, and no table or view a host already reads is given a column.
    let added = |client: &mut postgres::Client, sql: &str| -> Vec<String> {
        client
            .query(sql, &[&names])
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    };
    assert_eq!(
        added(
            &mut client,
            "SELECT c.relname::text || ' ' || c.relkind::text FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind IN ('r', 'v')
                AND NOT c.relname = ANY ($1) ORDER BY 1",
        ),
        ["nominations r"]
    );
    assert_eq!(
        added(
            &mut client,
            "SELECT p.proname::text FROM pg_catalog.pg_proc AS p
              WHERE p.pronamespace = 'core_memory'::regnamespace
                AND NOT p.proname = ANY ($1) ORDER BY 1",
        ),
        ["nominations_keep_their_shape", "pair_reads_are_nominated"]
    );
    // The two rules that changed each take one more name, and keep every
    // name they had.
    let rule = |client: &mut postgres::Client, name: &str| -> String {
        client
            .query_one(
                "SELECT pg_catalog.pg_get_constraintdef(k.oid) FROM pg_catalog.pg_constraint AS k
                  WHERE k.connamespace = 'core_memory'::regnamespace AND k.conname = $1",
                &[&name],
            )
            .unwrap()
            .get(0)
    };
    let names_in = |rule: &str| -> Vec<String> {
        rule.split('\'')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect()
    };
    assert_eq!(
        names_in(&rule(&mut client, "work_kind_check")),
        [
            "chunk_read",
            "tool_read",
            "judge",
            "second_read",
            "embed",
            "pair_read"
        ]
    );
    assert_eq!(
        names_in(&rule(&mut client, "outbound_calls_purpose_check")),
        [
            "chunk_read",
            "tool_read",
            "judge",
            "second_read",
            "embed",
            "pair_read"
        ]
    );
}

#[test]
fn the_engine_role_reads_a_named_pair_and_the_tables_keep_what_was_asked() {
    use core_memory_core::store::{NominatedCheck, NominatedState, Nomination};

    let w = judging("max_new_beads = 1\nmax_window_beads = 1\nmax_conflict_beads = 0");
    let mut role = TestRole::new(&w.db, "pair_engine");
    role.grant("GRANT core_memory_engine TO {role}");
    let url = role.url.clone();
    let mut admin = w.db.connect();
    let mut store = PostgresStore::new(&ConnectConfig::new(url.clone())).unwrap();
    let mut beads = Vec::new();
    for (id, minutes, text) in [("1", 0, THURSDAY), ("2", 5, LUNCH), ("3", 9, FRIDAY)] {
        let admitted = w
            .engine
            .admit(
                &mut store,
                &core_memory_core::ScopeGrants::All,
                &said(id, minutes, text),
            )
            .unwrap();
        match admitted {
            core_memory_contract::AdmissionOutcome::Accepted { chunk_ids, .. } => {
                beads.push(BeadId(chunk_ids[0].0));
            }
            other => panic!("{other:?}"),
        }
    }
    let quiet = FnTransport(nothing);
    for _ in 0..3 {
        handled(w.engine.judge_once(&mut store, &quiet).unwrap());
    }

    // The whole request with the engine's privileges and nothing more: the
    // nomination, its leased work, the read, the check and the answer.
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| says(request));
    let named = w
        .engine
        .judge_pair(
            &mut store,
            &transport,
            &Nomination {
                workspace: "w1",
                request: "review-1",
                bead: beads[2],
                other: beads[0],
            },
        )
        .unwrap();
    let record = named.record.expect("a record");
    assert_eq!(record.state, NominatedState::Judged);
    assert!(matches!(record.check, NominatedCheck::Made { .. }));
    assert_eq!(record.edges.len(), 1);

    let mut raw = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let refused = |client: &mut postgres::Client, sql: &str| -> String {
        match client.batch_execute(sql) {
            Ok(()) => panic!("`{sql}` was allowed"),
            Err(e) => e
                .as_db_error()
                .map_or(e.to_string(), |d| d.message().to_string()),
        }
    };
    // The engine cannot change what was asked, or take a request back.
    for sql in [
        "UPDATE core_memory.nominations SET request_id = 'another'",
        "UPDATE core_memory.nominations SET other_bead = new_bead",
        "DELETE FROM core_memory.nominations",
        "TRUNCATE core_memory.nominations",
    ] {
        let message = refused(&mut raw, sql);
        assert!(message.contains("permission denied"), "{sql}: {message}");
    }
    // Nor can the owner.
    for (sql, why) in [
        (
            "UPDATE core_memory.nominations SET request_id = 'another'",
            "cannot be changed",
        ),
        ("DELETE FROM core_memory.nominations", "cannot be deleted"),
        ("TRUNCATE core_memory.nominations", "cannot be truncated"),
    ] {
        let message = refused(&mut admin, sql);
        assert!(message.contains(why), "{sql}: {message}");
    }
    // The tables keep the rules of a request whoever writes to them.
    let receipt = |call: &str, seq: u32, attempt: u32, repairs: &str, beads: &str| -> String {
        format!(
            "INSERT INTO core_memory.outbound_calls
                    (call_id, workspace_id, seq, purpose, scope, destination, binding_id,
                     binding_rev, model, attempt, repairs, chunk_ids, bead_ids, bytes_sent,
                     reserved_tokens, permitted_at)
             SELECT {call}, o.workspace_id, {seq}, 'pair_read', o.scope, o.destination,
                    o.binding_id, o.binding_rev, o.model, {attempt}, {repairs}, o.chunk_ids,
                    {beads}, o.bytes_sent, o.reserved_tokens, o.permitted_at
               FROM core_memory.outbound_calls AS o
              WHERE o.purpose = 'pair_read' AND o.repairs IS NULL"
        )
    };
    let nomination = |seq: u32, request: &str, new: &str, other: &str| -> String {
        format!(
            "INSERT INTO core_memory.nominations
                    (workspace_id, seq, request_id, new_bead, other_bead, call_id, nominated_at)
             SELECT n.workspace_id, {seq}, '{request}', {new}, {other},
                    pg_catalog.gen_random_uuid(), n.nominated_at
               FROM core_memory.nominations AS n"
        )
    };
    let lunch = format!("'{}'::uuid", beads[1].0);
    for (sql, why) in [
        // A pair read that no request asked for.
        (
            receipt(
                "pg_catalog.gen_random_uuid()",
                900_001,
                1,
                "NULL",
                "o.bead_ids",
            ),
            "takes a pair read only for a nomination and its two beads",
        ),
        // A repair that shows a bead the request did not name.
        (
            receipt(
                "pg_catalog.gen_random_uuid()",
                900_002,
                2,
                "o.call_id",
                &format!("o.bead_ids || {lunch}"),
            ),
            "takes a pair read only for a nomination and its two beads",
        ),
        (
            receipt(
                "pg_catalog.gen_random_uuid()",
                900_003,
                2,
                "o.call_id",
                &format!("ARRAY[o.bead_ids[1], {lunch}]"),
            ),
            "takes a pair read only for a nomination and its two beads",
        ),
        // The read of a request, a second time.
        (
            receipt("o.call_id", 900_004, 1, "NULL", "o.bead_ids"),
            "duplicate key",
        ),
        // A request's name, a second time.
        (
            nomination(900_005, "review-1", "n.new_bead", &lunch),
            "duplicate key",
        ),
        // A bead beside itself.
        (
            nomination(900_006, "review-2", "n.new_bead", "n.new_bead"),
            "takes a row only for two live beads of source content of its workspace",
        ),
        // A name that could hold anything.
        (
            nomination(900_007, "what was said", "n.new_bead", &lunch),
            "nominations_request_id_check",
        ),
    ] {
        let message = refused(&mut admin, &sql);
        assert!(message.contains(why), "{sql}: {message}");
    }
    // A bead that was erased is named by no new request. The request that
    // named it stays, as two IDs and a name.
    let event: uuid::Uuid = admin
        .query_one(
            "SELECT event_id FROM core_memory.beads WHERE bead_id = $1",
            &[&beads[0].0],
        )
        .unwrap()
        .get(0);
    erase(&w, EventId(event));
    let message = refused(
        &mut admin,
        &nomination(900_010, "review-3", "n.new_bead", "n.other_bead"),
    );
    assert!(
        message.contains("takes a row only for two live beads"),
        "{message}"
    );
    assert_eq!(w.count("SELECT count(*) FROM core_memory.nominations"), 1);
    let after = store
        .nomination("w1", "review-1", w.clock.now())
        .unwrap()
        .expect("the request");
    assert_eq!(after.state, NominatedState::Judged);
    assert!(after.bead_live && !after.other_live);
    // What was said of the pair went with the bead: it was computed from
    // what the bead held. So the request no longer says whether a check
    // was owed, and does not say that none was. The edge stays in the
    // store, as IDs, and the bead it ended is not current again.
    assert!(after.verdicts.is_empty());
    assert_eq!(after.check, NominatedCheck::Erased);
    assert!(after.edges.is_empty());
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'repl'"),
        1
    );
    // A reply is repaired once, and the table says so: one repair of the
    // read is taken, and no second. (A receipt with no result is a call
    // that may have been made, so this is asked last.)
    admin
        .batch_execute(&receipt(
            "pg_catalog.gen_random_uuid()",
            900_008,
            2,
            "o.call_id",
            "o.bead_ids",
        ))
        .unwrap();
    let message = refused(
        &mut admin,
        &receipt(
            "pg_catalog.gen_random_uuid()",
            900_009,
            2,
            "o.call_id",
            "o.bead_ids",
        ),
    );
    assert!(
        message.contains("outbound_calls_pair_repair_idx"),
        "{message}"
    );
}

// ---------------------------------------------------------------------------
// What became of a call that never said how it ended (schema version 9)
// ---------------------------------------------------------------------------

use common::{Died, ID_HEADER, dies};
use core_memory_store_postgres::{
    CallEvidence, CallOutcome, Effective, Evidence, Finding, Resolution, WorkOwed,
};

/// The config of a judging world whose binding has every call carry its
/// own ID, with `extra` more lines for the binding.
fn accountable_config(judge: &str, extra: &str) -> String {
    let judge = if judge.contains("second_read") {
        judge.to_string()
    } else {
        format!("second_read = false\n{judge}")
    };
    judge_config(
        &judge,
        &format!("request_id_header = \"{ID_HEADER}\"\n{extra}"),
    )
}

/// A judging world whose calls carry their IDs, and its config, for the
/// engine a restart builds.
fn accountable(judge: &str, extra: &str) -> (World, String) {
    let config = accountable_config(judge, extra);
    let w = World::with_config(&config);
    allow(&w, "acme");
    (w, config)
}

type Reply = Box<dyn Fn(&ModelRequest) -> Result<ModelResponse, TransportError> + Send + Sync>;

/// What happens to the next request a worker hands the responder.
enum Act {
    /// The worker dies with its call permitted and nothing sent.
    DieBeforeDispatch,
    /// The responder takes the request in, and the worker dies before it
    /// has kept anything of the reply.
    DieAfterReceipt,
    /// The responder takes the request in and answers.
    Reply(Reply),
}

/// A local stand-in for a model behind a gateway that keeps a record of
/// the requests it took in: of each, the ID it carried under the header
/// the binding names. Afterwards that record is all there is to say which
/// calls arrived.
struct Responder {
    acts: Mutex<std::collections::VecDeque<Act>>,
    record: Mutex<Vec<Option<String>>>,
}

impl Responder {
    fn new(acts: impl IntoIterator<Item = Act>) -> Self {
        Self {
            acts: Mutex::new(acts.into_iter().collect()),
            record: Mutex::new(Vec::new()),
        }
    }

    /// How many requests it took in.
    fn received(&self) -> usize {
        self.record.lock().unwrap().len()
    }

    /// What its record shows of a call: a request that carried the call's
    /// ID, or none. A request that carried no ID is no call's.
    fn finding(&self, call: core_memory_contract::CallId) -> Finding {
        let id = call.to_string();
        let held = self.record.lock().unwrap();
        if held.iter().flatten().any(|carried| *carried == id) {
            Finding::Processed
        } else {
            Finding::NotProcessed
        }
    }
}

impl std::fmt::Debug for Responder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Responder")
    }
}

impl ModelTransport for Responder {
    fn send(
        &self,
        binding: &core_memory_core::model::BindingConfig,
        request: &ModelRequest,
        call: Option<core_memory_contract::CallId>,
    ) -> Result<ModelResponse, TransportError> {
        let act = self.acts.lock().unwrap().pop_front();
        let Some(act) = act else {
            panic!("a call the test did not expect");
        };
        if matches!(act, Act::DieBeforeDispatch) {
            std::panic::resume_unwind(Box::new(Died));
        }
        // The ID arrives beside the request, as a header would: the
        // responder never looks for it in what the model reads.
        let carried = binding.request_id(call).map(|(header, id)| {
            assert_eq!(header, ID_HEADER);
            id
        });
        self.record.lock().unwrap().push(carried);
        match act {
            Act::Reply(reply) => reply(request),
            _ => std::panic::resume_unwind(Box::new(Died)),
        }
    }
}

/// A new process: a store and an engine that know only what was committed.
fn restart(w: &mut World, config: &str) {
    w.store = w.db.store();
    w.engine = common::engine_with(config, &w.clock);
}

/// How long the judge of a world holds its work, in milliseconds.
fn lease_of(w: &World) -> i64 {
    i64::try_from(w.engine.judge().unwrap().settings.lease_ms).unwrap()
}

/// Evidence about a call, bound to the permit that `call show` gives for
/// it: its workspace, purpose, binding revision, destination and attempt.
fn evidence<'a>(of: &'a CallOutcome, finding: Finding, reference: &'a str) -> CallEvidence<'a> {
    CallEvidence {
        workspace: &of.workspace,
        call_id: of.call_id,
        purpose: of.purpose,
        binding_rev: of.binding_rev,
        destination: &of.destination,
        attempt: of.attempt,
        finding,
        evidence: Evidence::GatewayRecord,
        reference,
        actor: "operator@host",
    }
}

/// Everything a resolution must leave as it was: each receipt and what it
/// reserved, each result, the queue, every request for a pair, what scopes
/// allow, and all that a judge wrote.
fn untouched(w: &World) -> Vec<Vec<String>> {
    [
        "SELECT 'call', call_id::text, seq::text, purpose, attempt::text, repairs::text,
                reserved_tokens::text, permitted_at::text, held_until::text, request_id_header
           FROM core_memory.outbound_calls ORDER BY seq",
        "SELECT 'result', call_id::text, result, input_tokens::text, output_tokens::text,
                finished_at::text
           FROM core_memory.outbound_results ORDER BY call_id",
        "SELECT 'work', kind, item_id::text, state, attempts::text, alone::text,
                not_before::text, leased_until::text, problem
           FROM core_memory.work ORDER BY kind, item_id",
        "SELECT 'request', request_id, call_id::text FROM core_memory.nominations ORDER BY seq",
        "SELECT 'consent', scope, destination, state FROM core_memory.scope_destinations
          ORDER BY scope, destination",
        "SELECT 'verdicts', count(*)::text FROM core_memory.verdicts",
        "SELECT 'edges', count(*)::text FROM core_memory.edges",
        "SELECT 'held arrows', count(*)::text FROM core_memory.pending_chains",
        "SELECT 'judge reads', count(*)::text FROM core_memory.judge_reads",
        "SELECT 'name links', count(*)::text FROM core_memory.name_links",
        "SELECT 'beads', count(*)::text FROM core_memory.beads",
    ]
    .iter()
    .flat_map(|sql| rows(w, sql))
    .collect()
}

/// What every receipt of the store has reserved, and how many there are.
fn reserved(w: &World) -> (i64, i64) {
    (
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        w.count("SELECT coalesce(sum(reserved_tokens), 0)::bigint FROM core_memory.outbound_calls"),
    )
}

fn outcome(w: &mut World, call: core_memory_contract::CallId) -> CallOutcome {
    w.store
        .call_outcome("w1", call)
        .unwrap()
        .expect("the call's receipt")
}

fn open_calls(w: &mut World) -> Vec<CallOutcome> {
    w.store.open_calls("w1", 0, 100).unwrap()
}

#[test]
fn a_named_pair_whose_worker_died_is_accounted_for_from_the_record_of_the_id_its_call_carried() {
    use core_memory_core::store::NominatedState;

    let (mut w, config) = accountable("", "");
    let lease_ms = lease_of(&w);
    let first = bead(&mut w, &said("1", 0, THURSDAY));
    let second = bead(&mut w, &said("2", 9, FRIDAY));

    // Two requests for one pair. The worker of the first dies with its
    // read permitted and nothing sent. The worker of the second dies after
    // the responder took the request in, before anything of a reply was
    // kept. Each time a new process starts, and the lease runs out.
    let responder = Responder::new([Act::DieBeforeDispatch, Act::DieAfterReceipt]);
    for request in ["r-1", "r-2"] {
        dies(|| {
            nominate(&mut w, &responder, request, second, first);
        });
        restart(&mut w, &config);
        w.clock.advance_millis(lease_ms + 1);
    }
    assert_eq!(responder.received(), 1);
    // Neither request is read again, and both say a call may have been
    // made: the engine cannot tell the two apart.
    for request in ["r-1", "r-2"] {
        let asked = nominate(&mut w, &FnTransport(unasked), request, second, first);
        assert!(asked.made.is_empty());
        let record = asked.record.expect("a record");
        assert_eq!(record.state, NominatedState::InDoubt);
        assert_eq!(
            record
                .calls
                .iter()
                .map(|call| call.result)
                .collect::<Vec<_>>(),
            [None]
        );
    }

    // What an operator is shown: two calls nobody has accounted for, each
    // with the ID it carried, the lease it was made under and what it
    // reserved. Nothing is known of what either used.
    let open = open_calls(&mut w);
    assert_eq!(open.len(), 2);
    for call in &open {
        assert_eq!(
            (call.purpose, call.attempt, call.repairs),
            (Purpose::PairRead, 1, None)
        );
        assert_eq!(call.effective, Effective::Unresolved);
        assert!(call.effective.open());
        assert_eq!(
            (
                call.result,
                call.input_tokens,
                call.output_tokens,
                call.finished_at
            ),
            (None, None, None, None)
        );
        assert_eq!(call.resolution, None);
        assert_eq!(call.request_id_header.as_deref(), Some(ID_HEADER));
        assert_eq!(
            call.held_until,
            Some(call.permitted_at.plus_millis(lease_ms.unsigned_abs()))
        );
        assert_eq!(call.destination, DESTINATION);
        assert!(call.reserved_tokens > 0);
        // The request is over: the engine owes it no more work.
        assert_eq!(call.work, WorkOwed::default());
    }
    assert!(open[0].seq < open[1].seq);

    // The responder's record is looked up by each call's own ID. It holds
    // the second and not the first.
    let found: Vec<Finding> = open
        .iter()
        .map(|call| responder.finding(call.call_id))
        .collect();
    assert_eq!(found, [Finding::NotProcessed, Finding::Processed]);
    let before = untouched(&w);
    let counted = reserved(&w);
    let references = ["gateway-log:2026-12-15:0001", "gateway-log:2026-12-15:0002"];
    for ((call, finding), reference) in open.iter().zip(&found).zip(references) {
        let said = evidence(call, *finding, reference);
        assert_eq!(w.store.resolve_call(&said).unwrap(), Resolution::Resolved);
    }

    // Each call now has both: how it ended as the engine knows it, which
    // is not at all, and what was found. The outcome follows from the two.
    let after: Vec<CallOutcome> = open
        .iter()
        .map(|call| outcome(&mut w, call.call_id))
        .collect();
    for (((was, now), finding), reference) in open.iter().zip(&after).zip(&found).zip(references) {
        assert_eq!(now.effective, Effective::Found(*finding));
        assert!(!now.effective.open());
        let resolution = now.resolution.as_ref().expect("a resolution");
        assert_eq!(
            (
                resolution.finding,
                resolution.evidence,
                resolution.reference.as_str(),
                resolution.actor.as_str()
            ),
            (
                *finding,
                Evidence::GatewayRecord,
                reference,
                "operator@host"
            )
        );
        // Nothing else about the call is different. What it used is still
        // not known, and is not made up.
        let mut unresolved = now.clone();
        unresolved.resolution = None;
        unresolved.effective = Effective::Unresolved;
        assert_eq!(&unresolved, was);
        assert_eq!(
            (now.result, now.input_tokens, now.output_tokens),
            (None, None, None)
        );
    }
    assert!(open_calls(&mut w).is_empty());

    // Nothing was sent and nothing permitted. What the two calls reserved
    // is counted as before, and nothing was judged, written, queued,
    // retried or released because of it.
    assert_eq!(responder.received(), 1);
    assert_eq!(reserved(&w), counted);
    assert_eq!(untouched(&w), before);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        2
    );
    for request in ["r-1", "r-2"] {
        let asked = nominate(&mut w, &FnTransport(unasked), request, second, first);
        assert!(asked.made.is_empty());
        assert_eq!(
            asked.record.map(|record| record.state),
            Some(NominatedState::InDoubt)
        );
    }

    // The answer was lost on its way back, and the same finding is given
    // again: by a process that has just started, and by someone else.
    // Nothing is written, and the resolution is the one first recorded.
    let mut another = w.db.store();
    let mut again = evidence(&open[1], Finding::Processed, references[1]);
    again.actor = "someone-else@host";
    assert_eq!(another.resolve_call(&again).unwrap(), Resolution::Unchanged);
    assert!(Resolution::Unchanged.stands() && Resolution::Resolved.stands());
    assert_eq!(
        another
            .call_outcome("w1", open[1].call_id)
            .unwrap()
            .as_ref(),
        Some(&after[1])
    );
    // Evidence that says otherwise, or points somewhere else, is refused,
    // and what is recorded stands.
    for said in [
        evidence(&open[1], Finding::NotProcessed, references[1]),
        evidence(&open[1], Finding::Processed, "gateway-log:2026-12-15:0009"),
        CallEvidence {
            evidence: Evidence::ProviderRecord,
            ..evidence(&open[1], Finding::Processed, references[1])
        },
    ] {
        assert_eq!(w.store.resolve_call(&said).unwrap(), Resolution::Conflicts);
        assert!(!Resolution::Conflicts.stands());
    }
    assert_eq!(outcome(&mut w, open[1].call_id), after[1]);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        2
    );
    assert_eq!(untouched(&w), before);
}

/// Each call of the store as the read view gives it, in the order the
/// calls were permitted: purpose, attempt, whether it repairs another,
/// result, tokens in and out, and the outcome that follows.
fn outcomes(w: &World) -> Vec<Vec<String>> {
    rows(
        w,
        "SELECT purpose, attempt::text, (repairs IS NOT NULL)::text, coalesce(result, '-'),
                coalesce(input_tokens::text, '-'), coalesce(output_tokens::text, '-'), effective
           FROM core_memory.call_outcomes ORDER BY seq",
    )
}

#[test]
fn evidence_is_taken_only_for_the_permit_it_names_and_only_while_the_outcome_is_open() {
    use core_memory_core::store::{CallResult, NominatedState};

    let (mut w, config) = accountable("", "");
    let lease_ms = lease_of(&w);
    let first = bead(&mut w, &said("1", 0, THURSDAY));
    let second = bead(&mut w, &said("2", 9, FRIDAY));
    let declined = |_: &ModelRequest| {
        Err(TransportError::Refused {
            message: "the model declined".into(),
        })
    };
    let timed_out = |_: &ModelRequest| {
        Err(TransportError::InDoubt {
            message: "timed out".into(),
        })
    };
    let unanswered = |_: &ModelRequest| answer(json!({"new": [], "names": []}));
    let responder = Responder::new([
        // r-1: the read is answered, and its check is declined.
        Act::Reply(Box::new(judge_saying(&[(
            "moves to Friday",
            "is on Thursday",
            "repl",
        )]))),
        Act::Reply(Box::new(declined)),
        // r-2: the transport says it does not know.
        Act::Reply(Box::new(timed_out)),
        // r-3: a reply that breaks the rules, and a worker that dies once
        // the repair has been taken in.
        Act::Reply(Box::new(unanswered)),
        Act::DieAfterReceipt,
    ]);
    let checked = nominate(&mut w, &responder, "r-1", second, first);
    assert_eq!(
        checked.record.map(|record| record.state),
        Some(NominatedState::Judged)
    );
    w.clock.advance_millis(lease_ms + 1);
    let doubted = nominate(&mut w, &responder, "r-2", second, first);
    assert_eq!(
        doubted.record.map(|record| record.state),
        Some(NominatedState::InDoubt)
    );
    w.clock.advance_millis(lease_ms + 1);
    dies(|| {
        nominate(&mut w, &responder, "r-3", second, first);
    });
    restart(&mut w, &config);
    w.clock.advance_millis(lease_ms + 1);
    let repaired = nominate(&mut w, &FnTransport(unasked), "r-3", second, first);
    assert_eq!(
        repaired.record.map(|record| record.state),
        Some(NominatedState::InDoubt)
    );
    assert_eq!(responder.received(), 5);

    // Five calls. Three say how they ended, and one of those is a check
    // that was declined: it used nothing anyone counted, and it is not an
    // unanswered call. Two are open.
    assert_eq!(
        outcomes(&w),
        [
            row(&[
                "pair_read",
                "1",
                "false",
                "accepted",
                "500",
                "40",
                "accepted"
            ]),
            row(&["second_read", "1", "false", "refused", "-", "-", "refused"]),
            row(&[
                "pair_read",
                "1",
                "false",
                "in_doubt",
                "-",
                "-",
                "unresolved"
            ]),
            row(&[
                "pair_read",
                "1",
                "false",
                "rejected",
                "500",
                "40",
                "rejected"
            ]),
            row(&["pair_read", "2", "true", "-", "-", "-", "unresolved"]),
        ]
    );
    let ids: Vec<core_memory_contract::CallId> =
        w.db.connect()
            .query(
                "SELECT call_id FROM core_memory.outbound_calls ORDER BY seq",
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| core_memory_contract::CallId(row.get(0)))
            .collect();
    let calls: Vec<CallOutcome> = ids.iter().map(|id| outcome(&mut w, *id)).collect();
    let (read, check, doubt, rejected, repair) =
        (&calls[0], &calls[1], &calls[2], &calls[3], &calls[4]);
    assert_eq!(
        open_calls(&mut w)
            .iter()
            .map(|call| call.call_id)
            .collect::<Vec<_>>(),
        [doubt.call_id, repair.call_id]
    );
    let before = untouched(&w);
    let counted = reserved(&w);

    // A call that said how it ended takes no finding, whatever a record
    // shows: the read that was answered, the reply that was rejected, and
    // the check that was declined.
    for known in [read, check, rejected] {
        let said = evidence(known, Finding::Processed, "gateway-log:0001");
        assert_eq!(
            w.store.resolve_call(&said).unwrap(),
            Resolution::OutcomeKnown
        );
    }
    // The declined check keeps what it is: a result, no count of tokens,
    // what it reserved, and the check the engine set aside for an
    // operator to put back. A request's own ID never named it: the
    // request holds the ID of its read.
    assert_eq!(
        (check.result, check.input_tokens, check.output_tokens),
        (Some(CallResult::Refused), None, None)
    );
    assert_eq!(check.effective, Effective::Ended(CallResult::Refused));
    assert!(!check.effective.open() && check.reserved_tokens > 0);
    assert_eq!(
        check.work,
        WorkOwed {
            failed: 1,
            ..WorkOwed::default()
        }
    );
    assert_ne!(check.call_id, read.call_id);

    // The repair is a call of its own, under its own ID, and evidence
    // about it is taken for that permit only. Said of the reply it
    // repairs, of another attempt, of a check, of the queue's read, of
    // another binding or of another destination, it is evidence about
    // some other call.
    assert_eq!(
        (repair.purpose, repair.attempt, repair.repairs),
        (Purpose::PairRead, 2, Some(rejected.call_id))
    );
    let found = responder.finding(repair.call_id);
    assert_eq!(found, Finding::Processed);
    let right = evidence(repair, found, "gateway-log:0005");
    for wrong in [
        CallEvidence {
            call_id: rejected.call_id,
            ..right
        },
        CallEvidence {
            attempt: 1,
            ..right
        },
        CallEvidence {
            purpose: Purpose::SecondRead,
            ..right
        },
        CallEvidence {
            purpose: Purpose::Judge,
            ..right
        },
        CallEvidence {
            binding_rev: core_memory_contract::Sha256Digest::of(b"another binding"),
            ..right
        },
        CallEvidence {
            destination: "elsewhere.test:8080",
            ..right
        },
    ] {
        assert_eq!(
            w.store.resolve_call(&wrong).unwrap(),
            Resolution::NotThisCall
        );
    }
    // A call is a workspace's. Asked of another, or of one that does not
    // exist, or by an ID no receipt has, there is no such call.
    w.db.connect()
        .batch_execute(
            "INSERT INTO core_memory.workspaces (workspace_id, id_key, created_at)
             VALUES ('w2', decode(repeat('08', 32), 'hex'), clock_timestamp());
             INSERT INTO core_memory.workspace_seq (workspace_id, last_seq) VALUES ('w2', 0);",
        )
        .unwrap();
    for unknown in [
        CallEvidence {
            workspace: "w2",
            ..right
        },
        CallEvidence {
            workspace: "w9",
            ..right
        },
        CallEvidence {
            call_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            ..right
        },
    ] {
        assert_eq!(
            w.store.resolve_call(&unknown).unwrap(),
            Resolution::UnknownCall
        );
    }
    assert_eq!(w.store.call_outcome("w2", repair.call_id).unwrap(), None);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        0
    );
    assert_eq!(outcome(&mut w, repair.call_id), *repair);

    // Said of the right permit, each open call takes what the record
    // shows. The responder took both in. A call the transport put in
    // doubt keeps that result beside what was found.
    assert_eq!(w.store.resolve_call(&right).unwrap(), Resolution::Resolved);
    let said = evidence(doubt, responder.finding(doubt.call_id), "gateway-log:0003");
    assert_eq!(w.store.resolve_call(&said).unwrap(), Resolution::Resolved);
    let (doubt, repair) = (
        outcome(&mut w, doubt.call_id),
        outcome(&mut w, repair.call_id),
    );
    assert_eq!(
        (doubt.result, doubt.input_tokens, doubt.effective),
        (
            Some(CallResult::InDoubt),
            None,
            Effective::Found(Finding::Processed)
        )
    );
    assert_eq!(
        (repair.result, repair.input_tokens, repair.effective),
        (None, None, Effective::Found(Finding::Processed))
    );
    assert!(open_calls(&mut w).is_empty());

    // Nothing was sent, permitted, judged or put back: the check is still
    // set aside, and every request is as it was.
    assert_eq!(responder.received(), 5);
    assert_eq!(reserved(&w), counted);
    assert_eq!(untouched(&w), before);
}

/// A reply that names nothing for the one new bead it was shown.
const UNRELATED: &str = r#"{"new": [{"id": "N1", "related": [], "unsure": []}], "names": []}"#;

#[test]
fn a_reply_that_arrives_after_a_finding_is_stored_as_ever_and_one_that_says_otherwise_stays_open() {
    use core_memory_core::judge::{Names, Recording, judgment, validate};
    use core_memory_core::store::{CallResult, JudgmentFinish};

    let (mut w, _) = accountable("", "");
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    // A bead from before, settled without a call, so that each read below
    // has a pair.
    bead(&mut w, &said("w", 0, "Said first."));
    handled(round(&mut w, &FnTransport(nothing)));

    // A worker claims what is due and is permitted to show it, with a
    // call that carries its ID. It is not heard from while its lease
    // lasts.
    let permitted = |w: &mut World| {
        let wanted = claim(w, 4);
        let batch = w.store.claim_judgment(&wanted).unwrap().unwrap();
        let JudgeWork::Window(leased) = &batch.work else {
            panic!("not a window read");
        };
        let new: Vec<BeadId> = leased.iter().map(|leased| leased.bead_id).collect();
        let mut request = permit_request(w.clock.now(), &reader, &new, &some_cost);
        request.lease = wanted.lease_until;
        request.request_id_header = Some(ID_HEADER);
        let JudgePermit::Granted { call_id, shown, .. } =
            w.store.permit_judgment(&request).unwrap()
        else {
            panic!("not permitted");
        };
        w.clock.advance_millis(60_001);
        (call_id, shown, batch.id_key, wanted.lease_until)
    };
    // Its reply, when it comes after all: from a process that never heard
    // of any finding.
    let late = |w: &World, call_id, shown: &core_memory_core::store::Shown, id_key, lease| {
        let judged = validate(UNRELATED, shown, Names::MustBeFound).unwrap();
        let write = judgment(
            shown,
            &judged,
            Recording {
                id_key,
                hold: false,
            },
        );
        w.db.store()
            .finish_judgment(&JudgmentFinish {
                call_id,
                workspace: "w1",
                lease,
                result: CallResult::Accepted,
                usage: Some(Usage {
                    input_tokens: 500,
                    output_tokens: 40,
                    ..Usage::default()
                }),
                judgment: Some(&write),
                settles: None,
                reader: &reader,
                work: &[],
                at: w.clock.now(),
                check_not_before: w.clock.now(),
            })
            .unwrap()
    };

    // An operator finds no record of the first call, and says so.
    bead(&mut w, &said("x", 10, "X was said at ten past."));
    let (call, shown, id_key, lease) = permitted(&mut w);
    let open = outcome(&mut w, call);
    assert_eq!(open.effective, Effective::Unresolved);
    assert_eq!(
        open.work,
        WorkOwed {
            lapsed: 1,
            ..WorkOwed::default()
        }
    );
    let said_of = evidence(&open, Finding::NotProcessed, "provider-ticket:4411");
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::Resolved
    );
    // The reply arrives. Nobody else took the work, so it is stored as it
    // would have been: a finding takes nothing from a call that is still
    // being made.
    let finished = late(&w, call, &shown, &id_key, lease);
    assert_eq!((finished.judged, finished.verdicts), (1, 1));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    // A reply came from a request that was found not processed. Neither
    // is taken back: both are shown, and the call is open again.
    let now = outcome(&mut w, call);
    assert_eq!(
        (now.result, now.input_tokens, now.output_tokens),
        (Some(CallResult::Accepted), Some(500), Some(40))
    );
    assert_eq!(
        now.resolution.as_ref().map(|found| found.finding),
        Some(Finding::NotProcessed)
    );
    assert_eq!(now.effective, Effective::Contradicted);
    assert!(now.effective.open());
    assert_eq!(
        open_calls(&mut w)
            .iter()
            .map(|call| call.call_id)
            .collect::<Vec<_>>(),
        [call]
    );
    // Nothing settles it from here. The finding given again is the one on
    // record, and another is refused.
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::Unchanged
    );
    let other = evidence(&open, Finding::Processed, "provider-ticket:4412");
    assert_eq!(w.store.resolve_call(&other).unwrap(), Resolution::Conflicts);
    assert_eq!(outcome(&mut w, call), now);

    // The second call is found processed, and then its reply arrives:
    // the two agree, and how the call ended is its own result.
    bead(&mut w, &said("y", 20, "Y was said at twenty past."));
    let (call, shown, id_key, lease) = permitted(&mut w);
    let open = outcome(&mut w, call);
    let said_of = evidence(&open, Finding::Processed, "provider-ticket:4413");
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::Resolved
    );
    assert_eq!(late(&w, call, &shown, &id_key, lease).judged, 1);
    let now = outcome(&mut w, call);
    assert_eq!(now.effective, Effective::Ended(CallResult::Accepted));
    assert!(!now.effective.open());
    assert!(now.resolution.is_some());

    // A reply that arrives first leaves nothing to find out.
    bead(&mut w, &said("z", 30, "Z was said at half past."));
    let (call, shown, id_key, lease) = permitted(&mut w);
    let open = outcome(&mut w, call);
    assert_eq!(late(&w, call, &shown, &id_key, lease).judged, 1);
    let said_of = evidence(&open, Finding::NotProcessed, "provider-ticket:4414");
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::OutcomeKnown
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        2
    );
}

#[test]
fn a_finding_waits_for_a_result_being_written_and_what_follows_from_the_two_is_fixed() {
    use std::time::{Duration, Instant};

    let (mut w, config) = accountable("", "");
    let lease_ms = lease_of(&w);
    let first = bead(&mut w, &said("1", 0, THURSDAY));
    let second = bead(&mut w, &said("2", 9, FRIDAY));
    // What was found, the result that arrived after it, and what follows.
    // A reply cannot come from a request that was not processed, and one
    // the model processed was neither turned away nor left unsent. A
    // refusal goes with either, and a result that is itself in doubt
    // leaves what was found.
    let cases = [
        ("not_processed", "accepted", "contradicted"),
        ("not_processed", "rejected", "contradicted"),
        ("not_processed", "refused", "refused"),
        ("not_processed", "not_sent", "not_sent"),
        ("not_processed", "failed", "failed"),
        ("not_processed", "in_doubt", "not_processed"),
        ("processed", "accepted", "accepted"),
        ("processed", "rejected", "rejected"),
        ("processed", "refused", "refused"),
        ("processed", "not_sent", "contradicted"),
        ("processed", "failed", "contradicted"),
        ("processed", "in_doubt", "processed"),
    ];
    // A call for each, and one more: every worker dies with its call made.
    let responder = Responder::new((0..=cases.len()).map(|_| Act::DieAfterReceipt));
    for n in 0..=cases.len() {
        dies(|| {
            nominate(&mut w, &responder, &format!("r-{n}"), second, first);
        });
        restart(&mut w, &config);
        w.clock.advance_millis(lease_ms + 1);
    }
    let open = open_calls(&mut w);
    assert_eq!(open.len(), cases.len() + 1);
    let mut admin = w.db.connect();
    let late = "INSERT INTO core_memory.outbound_results (call_id, result, finished_at)
                VALUES ($1, $2, clock_timestamp())";
    for (call, (finding, result, effective)) in open.iter().zip(cases) {
        let said_of = evidence(
            call,
            Finding::from_name(finding).unwrap(),
            "gateway-log:0001",
        );
        assert_eq!(
            w.store.resolve_call(&said_of).unwrap(),
            Resolution::Resolved
        );
        admin.execute(late, &[&call.call_id.0, &result]).unwrap();
        let now = outcome(&mut w, call.call_id);
        assert_eq!(
            now.effective.as_str(),
            effective,
            "{finding}, then {result}"
        );
        assert_eq!(now.effective.open(), effective == "contradicted");
        // Whatever follows, both are kept as they were given.
        assert_eq!(now.result.map(|result| result.as_str()), Some(result));
        assert_eq!(
            now.resolution.map(|found| found.finding.as_str()),
            Some(finding)
        );
    }
    let last = &open[cases.len()];
    assert_eq!(
        open_calls(&mut w)
            .iter()
            .map(|call| call.call_id)
            .collect::<Vec<_>>(),
        [
            open[0].call_id,
            open[1].call_id,
            open[9].call_id,
            open[10].call_id,
            last.call_id
        ]
    );

    // A result is written with the workspace held. A finding given
    // meanwhile waits for the workspace, and then reads what was written:
    // it is never decided from what was true before.
    let mut holder = w.db.connect();
    let mut writing = holder.transaction().unwrap();
    writing
        .batch_execute("SELECT core_memory.lock_workspace('w1')")
        .unwrap();
    let said_of = evidence(last, Finding::NotProcessed, "gateway-log:0002");
    let resolved = std::thread::scope(|s| {
        let mut store = w.db.store();
        let waiting = s.spawn(move || store.resolve_call(&said_of).unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let held_up: i64 = admin
                .query_one(
                    "SELECT count(*) FROM pg_catalog.pg_stat_activity
                      WHERE datname = current_database() AND wait_event_type = 'Lock'",
                    &[],
                )
                .unwrap()
                .get(0);
            if held_up > 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the finding did not wait for the workspace"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        writing
            .execute(late, &[&last.call_id.0, &"accepted"])
            .unwrap();
        writing.commit().unwrap();
        waiting.join().unwrap()
    });
    assert_eq!(resolved, Resolution::OutcomeKnown);
    assert_eq!(outcome(&mut w, last.call_id).resolution, None);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        i64::try_from(cases.len()).unwrap()
    );
}

#[test]
fn a_call_that_carried_no_id_stays_unresolved_and_a_belief_is_not_evidence() {
    use core_memory_core::error::StoreError;
    use core_memory_core::store::CallResult;

    // A binding that names no header, as every binding was before schema
    // version 9: nothing leaves the engine that could find a call again.
    let config = judge_config("second_read = false\n", "");
    let mut w = World::with_config(&config);
    allow(&w, "acme");
    let lease_ms = lease_of(&w);
    let first = bead(&mut w, &said("1", 0, THURSDAY));
    let second = bead(&mut w, &said("2", 9, FRIDAY));
    let responder = Responder::new([Act::DieAfterReceipt, Act::Reply(Box::new(nothing))]);
    dies(|| {
        nominate(&mut w, &responder, "r-1", second, first);
    });
    restart(&mut w, &config);
    w.clock.advance_millis(lease_ms + 1);

    // The responder took a request in, and its record cannot say whose.
    // Looked up by the call's ID it shows nothing, which would be wrong:
    // so no finding is taken for such a call, either way.
    assert_eq!(responder.received(), 1);
    let open = open_calls(&mut w);
    assert_eq!(open.len(), 1);
    let call = &open[0];
    assert_eq!(call.request_id_header, None);
    assert_eq!(responder.finding(call.call_id), Finding::NotProcessed);
    for finding in [Finding::NotProcessed, Finding::Processed] {
        for kind in [Evidence::ProviderRecord, Evidence::GatewayRecord] {
            let said_of = CallEvidence {
                evidence: kind,
                ..evidence(call, finding, "gateway-log:0001")
            };
            assert_eq!(
                w.store.resolve_call(&said_of).unwrap(),
                Resolution::NoRequestId
            );
        }
    }

    // A call that said how it ended is not such a call. Nothing is owed
    // for it, and that is the answer whether or not it carried an ID: it
    // is never told apart from an open one by what it happened to carry.
    let answered = nominate(&mut w, &responder, "r-2", second, first).calls[0];
    let known = outcome(&mut w, answered);
    assert_eq!(
        (known.request_id_header.as_deref(), known.effective),
        (None, Effective::Ended(CallResult::Accepted))
    );
    for finding in [Finding::NotProcessed, Finding::Processed] {
        assert_eq!(
            w.store
                .resolve_call(&evidence(&known, finding, "gateway-log:0002"))
                .unwrap(),
            Resolution::OutcomeKnown
        );
    }
    assert_eq!(open_calls(&mut w), open);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        0
    );

    // What an operator believes, what a clock shows, and a sentence where
    // a reference belongs are not evidence of anything, for any call.
    let mut admin = w.db.connect();
    let mut refused = |finding: &str, kind: &str, reference: &str, actor: &str| -> String {
        let asked = admin.query_one(
            "SELECT core_memory.resolve_call('w1', $1, 'pair_read', $2, $3, 1, $4, $5, $6, $7)",
            &[
                &call.call_id.0,
                &call.binding_rev.as_bytes().as_slice(),
                &call.destination,
                &finding,
                &kind,
                &reference,
                &actor,
            ],
        );
        match asked {
            Ok(row) => panic!("taken: {}", row.get::<_, String>(0)),
            Err(e) => e
                .as_db_error()
                .map_or(e.to_string(), |d| d.message().to_string()),
        }
    };
    for kind in [
        "operator_assertion",
        "timeout",
        "lease_expired",
        "bead_ids",
        "",
    ] {
        let message = refused("not_processed", kind, "gateway-log:0001", "operator@host");
        assert!(
            message.contains("evidence is a provider_record or a gateway_record"),
            "{kind}: {message}"
        );
    }
    for reference in [
        "the provider says it never arrived",
        "",
        "-leading",
        &"r".repeat(129),
    ] {
        let message = refused(
            "not_processed",
            "gateway_record",
            reference,
            "operator@host",
        );
        assert!(message.contains("a reference is one token"), "{message}");
    }
    for finding in ["unknown", "accepted", "resolved", ""] {
        let message = refused(
            finding,
            "gateway_record",
            "gateway-log:0001",
            "operator@host",
        );
        assert!(message.contains("a finding is"), "{finding}: {message}");
    }
    for actor in ["", "   ", &"a".repeat(257)] {
        let message = refused("not_processed", "gateway_record", "gateway-log:0001", actor);
        assert!(message.contains("an actor is"), "{message}");
    }
    // The store says the same as a refusal, not as a failure of its own.
    let said_of = evidence(call, Finding::NotProcessed, "two words");
    assert!(matches!(
        w.store.resolve_call(&said_of),
        Err(StoreError::Rejected(_))
    ));

    // The call is as it was: open, and nobody's guess.
    assert_eq!(open_calls(&mut w), open);
    assert_eq!(open[0].effective, Effective::Unresolved);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        0
    );
}

#[test]
fn a_call_that_is_being_made_takes_no_finding_until_its_lease_has_run_out() {
    use std::time::{Duration, Instant};

    let (mut w, _) = accountable("", "");
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    bead(&mut w, &said("w", 0, "Said first."));
    handled(round(&mut w, &FnTransport(nothing)));
    bead(&mut w, &said("x", 10, "X was said at ten past."));

    // The engine's clock and the database's agree here, as they do outside
    // a test: a lease that is running is running for both.
    let really: i64 = w.count("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint");
    w.clock.advance_millis(really - common::T0);
    let now = w.clock.now();
    let wanted = JudgeClaim {
        lease_until: now.plus_millis(4_000),
        ..claim(&w, 4)
    };
    let batch = w.store.claim_judgment(&wanted).unwrap().unwrap();
    let JudgeWork::Window(leased) = &batch.work else {
        panic!("not a window read");
    };
    let new: Vec<BeadId> = leased.iter().map(|leased| leased.bead_id).collect();
    let mut request = permit_request(now, &reader, &new, &some_cost);
    request.lease = wanted.lease_until;
    request.request_id_header = Some(ID_HEADER);
    let JudgePermit::Granted { call_id, .. } = w.store.permit_judgment(&request).unwrap() else {
        panic!("not permitted");
    };

    // While the lease runs the worker may yet say how its call ended.
    // Whatever a record shows, it is not taken.
    let during = outcome(&mut w, call_id);
    assert_eq!(during.effective, Effective::InFlight);
    assert!(during.effective.open());
    assert_eq!(during.held_until, Some(wanted.lease_until));
    assert_eq!(
        during.work,
        WorkOwed {
            held: 1,
            ..WorkOwed::default()
        }
    );
    let said_of = evidence(&during, Finding::NotProcessed, "gateway-log:0001");
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::InFlight
    );
    assert_eq!(open_calls(&mut w), std::slice::from_ref(&during));
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        0
    );

    // Once it has run out, nothing more is coming that the engine waits
    // for, and the call is one nobody has accounted for.
    let deadline = Instant::now() + Duration::from_secs(30);
    let after = loop {
        let seen = outcome(&mut w, call_id);
        if seen.effective != Effective::InFlight {
            break seen;
        }
        assert!(Instant::now() < deadline, "the lease did not run out");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(after.effective, Effective::Unresolved);
    assert_eq!(
        after.work,
        WorkOwed {
            lapsed: 1,
            ..WorkOwed::default()
        }
    );
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::Resolved
    );
    assert_eq!(
        outcome(&mut w, call_id).effective,
        Effective::Found(Finding::NotProcessed)
    );
}

#[test]
fn a_call_with_no_id_takes_no_finding_while_it_is_being_made_and_may_still_finish() {
    use core_memory_core::store::CallResult;

    // A binding that names no header, and a call through it that is being
    // made: its worker holds a lease that has not run out.
    let config = judge_config("second_read = false\n", "");
    let mut w = World::with_config(&config);
    allow(&w, "acme");
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    bead(&mut w, &said("w", 0, "Said first."));
    handled(round(&mut w, &FnTransport(nothing)));
    bead(&mut w, &said("x", 10, "X was said at ten past."));
    let really: i64 = w.count("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint");
    w.clock.advance_millis(really - common::T0);
    let now = w.clock.now();
    let wanted = JudgeClaim {
        lease_until: now.plus_millis(600_000),
        ..claim(&w, 4)
    };
    let batch = w.store.claim_judgment(&wanted).unwrap().unwrap();
    let JudgeWork::Window(leased) = &batch.work else {
        panic!("not a window read");
    };
    let new: Vec<BeadId> = leased.iter().map(|leased| leased.bead_id).collect();
    let mut request = permit_request(now, &reader, &new, &some_cost);
    request.lease = wanted.lease_until;
    let JudgePermit::Granted { call_id, .. } = w.store.permit_judgment(&request).unwrap() else {
        panic!("not permitted");
    };

    // No finding can be recorded for it, and that is the answer now as it
    // will be later: it is not told to ask again, as a call that carried
    // its ID is.
    let during = outcome(&mut w, call_id);
    assert_eq!(
        (during.request_id_header.as_deref(), during.effective),
        (None, Effective::InFlight)
    );
    for finding in [Finding::NotProcessed, Finding::Processed] {
        assert_eq!(
            w.store
                .resolve_call(&evidence(&during, finding, "gateway-log:0001"))
                .unwrap(),
            Resolution::NoRequestId
        );
    }
    assert_eq!(open_calls(&mut w), std::slice::from_ref(&during));

    // That answer says nothing of whether the call is over. Its worker
    // finishes after all, and the call has said how it ended: the same
    // receipt, nothing found and nothing sent again.
    w.db.connect()
        .execute(
            "INSERT INTO core_memory.outbound_results (call_id, result, finished_at)
             VALUES ($1, 'accepted', clock_timestamp())",
            &[&call_id.0],
        )
        .unwrap();
    let after = outcome(&mut w, call_id);
    assert_eq!(after.effective, Effective::Ended(CallResult::Accepted));
    assert_eq!(
        (after.call_id, after.seq, after.reserved_tokens),
        (during.call_id, during.seq, during.reserved_tokens)
    );
    for finding in [Finding::NotProcessed, Finding::Processed] {
        assert_eq!(
            w.store
                .resolve_call(&evidence(&after, finding, "gateway-log:0001"))
                .unwrap(),
            Resolution::OutcomeKnown
        );
    }
    assert!(open_calls(&mut w).is_empty());
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        0
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
}
#[test]
fn a_call_found_not_processed_still_counts_against_the_days_budget() {
    use core_memory_core::store::NominatedState;

    let (mut w, config) = accountable(
        "max_new_beads = 1",
        "[binding.budget]\nmax_requests_per_day = 1\nmax_tokens_per_day = 1000000\n",
    );
    let lease_ms = lease_of(&w);
    let first = bead(&mut w, &said("0", 0, "Said first."));
    let second = bead(&mut w, &said("1", 1, "Said second."));
    // The day's one call is permitted, and its worker dies before sending.
    let responder = Responder::new([Act::DieBeforeDispatch]);
    dies(|| {
        nominate(&mut w, &responder, "r-1", second, first);
    });
    restart(&mut w, &config);
    w.clock.advance_millis(lease_ms + 1);
    let open = open_calls(&mut w);
    assert_eq!(open.len(), 1);
    let counted = reserved(&w);
    let said_of = evidence(
        &open[0],
        responder.finding(open[0].call_id),
        "gateway-log:0001",
    );
    assert_eq!(said_of.finding, Finding::NotProcessed);
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::Resolved
    );

    // Nothing was sent, and it is known. The call was permitted all the
    // same, and what a permit reserved is spent: no other call is made
    // that day, for a request or for the queue.
    let refused = nominate(&mut w, &FnTransport(unasked), "r-2", second, first);
    assert_eq!(refusal(&refused), Some(("over_budget", None)));
    let quiet = FnTransport(unasked);
    assert_eq!(handled(round(&mut w, &quiet)).calls, 0);
    let report = handled(round(&mut w, &quiet));
    assert_eq!((report.calls, report.problem), (0, Some("over_budget")));
    assert_eq!(reserved(&w), counted);
    assert_eq!(counted.0, 1);

    // T0 is 07:33 UTC. Past midnight the budget is whole again, as after
    // any call.
    w.clock.advance_millis(17 * 3_600_000);
    let read = nominate(&mut w, &FnTransport(nothing), "r-2", second, first);
    assert_eq!(
        read.record.map(|record| record.state),
        Some(NominatedState::Judged)
    );
}

#[test]
fn a_finding_about_a_read_of_the_queues_changes_nothing_of_the_work_it_was_for() {
    use core_memory_core::store::CallResult;

    let (mut w, config) = accountable("", "");
    let lease_ms = lease_of(&w);
    bead(&mut w, &said("0", 0, "Zero."));
    assert_eq!(handled(round(&mut w, &FnTransport(nothing))).calls, 0);
    bead(&mut w, &said("1", 1, "One."));
    bead(&mut w, &said("2", 2, "Two."));

    // The queue's judge reads the two new beads, and its worker dies with
    // the call made.
    let responder = Responder::new([Act::DieAfterReceipt, Act::Reply(Box::new(nothing))]);
    dies(|| {
        round(&mut w, &responder);
    });
    restart(&mut w, &config);
    w.clock.advance_millis(lease_ms + 1);

    // The call is open, and it says what the engine still owes for what
    // it read: both beads, under a lease that ran out.
    let open = open_calls(&mut w);
    assert_eq!(open.len(), 1);
    let call = &open[0];
    assert_eq!((call.purpose, call.attempt), (Purpose::Judge, 1));
    assert_eq!(call.effective, Effective::Unresolved);
    assert_eq!(
        call.work,
        WorkOwed {
            lapsed: 2,
            ..WorkOwed::default()
        }
    );
    let before = untouched(&w);
    let said_of = evidence(call, responder.finding(call.call_id), "gateway-log:0001");
    assert_eq!(said_of.finding, Finding::Processed);
    assert_eq!(
        w.store.resolve_call(&said_of).unwrap(),
        Resolution::Resolved
    );
    // The finding is about the call. The beads are owed their read as
    // before, and it is neither made nor put off because of it.
    assert_eq!(untouched(&w), before);
    assert_eq!(outcome(&mut w, call.call_id).work, call.work);
    assert_eq!(responder.received(), 1);

    // The queue hands them out again by its own rules, in a call with a
    // receipt of its own. What was found of the first call stays.
    let report = handled(round(&mut w, &responder));
    assert_eq!((report.calls, report.judged), (1, 2));
    assert_eq!(responder.received(), 2);
    assert_eq!(
        outcomes(&w),
        [
            row(&["judge", "1", "false", "-", "-", "-", "processed"]),
            row(&["judge", "1", "false", "accepted", "500", "40", "accepted"]),
        ]
    );
    let first = outcome(&mut w, call.call_id);
    assert_eq!(first.work, WorkOwed::default());
    assert_eq!(first.result, None::<CallResult>);
    assert!(open_calls(&mut w).is_empty());
}

#[test]
fn only_a_governor_says_what_became_of_a_call_and_nobody_changes_what_was_said() {
    use core_memory_core::error::StoreError;

    let (mut w, config) = accountable("", "");
    let lease_ms = lease_of(&w);
    let first = bead(&mut w, &said("1", 0, THURSDAY));
    let second = bead(&mut w, &said("2", 9, FRIDAY));
    // Two calls nobody has accounted for, and one that was answered.
    let responder = Responder::new([
        Act::DieAfterReceipt,
        Act::DieAfterReceipt,
        Act::Reply(Box::new(nothing)),
    ]);
    for request in ["r-1", "r-2"] {
        dies(|| {
            nominate(&mut w, &responder, request, second, first);
        });
        restart(&mut w, &config);
        w.clock.advance_millis(lease_ms + 1);
    }
    let answered = nominate(&mut w, &responder, "r-3", second, first).calls[0];
    let open = open_calls(&mut w);
    assert_eq!(open.len(), 2);

    let mut admin = w.db.connect();
    let mut engine_role = TestRole::new(&w.db, "call_engine");
    engine_role.grant("GRANT core_memory_engine TO {role}");
    let mut governor_role = TestRole::new(&w.db, "call_governor");
    governor_role.grant("GRANT core_memory_governor TO {role}");
    let engine_url = engine_role.url.clone();
    let mut engine = PostgresStore::new(&ConnectConfig::new(engine_url.clone())).unwrap();
    let mut governor = PostgresStore::new(&ConnectConfig::new(governor_role.url.clone())).unwrap();
    let said_of = evidence(&open[0], Finding::Processed, "gateway-log:0001");

    // The engine's role reads what became of a call. It cannot say.
    assert_eq!(engine.open_calls("w1", 0, 100).unwrap(), open);
    assert_eq!(
        engine.call_outcome("w1", open[0].call_id).unwrap().as_ref(),
        Some(&open[0])
    );
    match engine.resolve_call(&said_of) {
        Err(StoreError::Rejected(message)) => {
            assert!(message.contains("permission denied"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    // A governor says, through the function, and reads nothing.
    assert_eq!(
        governor.resolve_call(&said_of).unwrap(),
        Resolution::Resolved
    );
    assert!(governor.call_outcome("w1", open[0].call_id).is_err());
    assert!(governor.open_calls("w1", 0, 100).is_err());
    let found = engine
        .call_outcome("w1", open[0].call_id)
        .unwrap()
        .expect("the call");
    assert_eq!(found.effective, Effective::Found(Finding::Processed));

    let refused = |client: &mut postgres::Client, sql: &str| -> String {
        match client.batch_execute(sql) {
            Ok(()) => panic!("`{sql}` was allowed"),
            Err(e) => e
                .as_db_error()
                .map_or(e.to_string(), |d| d.message().to_string()),
        }
    };
    let row_for = |call: core_memory_contract::CallId, seq: u32, workspace: &str| -> String {
        format!(
            "INSERT INTO core_memory.call_resolutions
                    (workspace_id, seq, call_id, finding, evidence, reference, actor, resolved_at)
             VALUES ('{workspace}', {seq}, '{}', 'processed', 'gateway_record', 'gateway-log:0002',
                     'someone', clock_timestamp())",
            call.0
        )
    };
    // The engine's role reads the table and writes nothing to it.
    let mut raw = postgres::Client::connect(&engine_url, postgres::NoTls).unwrap();
    assert_eq!(
        raw.query_one("SELECT count(*) FROM core_memory.call_resolutions", &[])
            .unwrap()
            .get::<_, i64>(0),
        1
    );
    for sql in [
        row_for(open[1].call_id, 900_001, "w1"),
        "UPDATE core_memory.call_resolutions SET finding = 'not_processed'".to_string(),
        "DELETE FROM core_memory.call_resolutions".to_string(),
        "TRUNCATE core_memory.call_resolutions".to_string(),
    ] {
        let message = refused(&mut raw, &sql);
        assert!(message.contains("permission denied"), "{sql}: {message}");
    }
    // Nobody takes back or rewrites what was said, the owner included.
    for (sql, why) in [
        (
            "UPDATE core_memory.call_resolutions SET finding = 'not_processed'",
            "cannot be changed",
        ),
        (
            "DELETE FROM core_memory.call_resolutions",
            "cannot be deleted",
        ),
        (
            "TRUNCATE core_memory.call_resolutions",
            "cannot be truncated",
        ),
    ] {
        let message = refused(&mut admin, sql);
        assert!(message.contains(why), "{sql}: {message}");
    }
    // The table keeps its rules whoever writes to it. A receipt like the
    // open one's, of a call that carried no ID:
    admin
        .batch_execute(&format!(
            "INSERT INTO core_memory.outbound_calls
                    (call_id, workspace_id, seq, purpose, scope, destination, binding_id,
                     binding_rev, model, attempt, repairs, chunk_ids, bead_ids, bytes_sent,
                     reserved_tokens, permitted_at, held_until)
             SELECT '00000000-0000-4000-8000-000000000009', o.workspace_id, 900000, 'judge',
                    o.scope, o.destination, o.binding_id, o.binding_rev, o.model, 1, NULL,
                    o.chunk_ids, o.bead_ids, o.bytes_sent, o.reserved_tokens, o.permitted_at,
                    o.held_until
               FROM core_memory.outbound_calls AS o WHERE o.call_id = '{}'",
            open[1].call_id.0
        ))
        .unwrap();
    let unmarked: core_memory_contract::CallId =
        "00000000-0000-4000-8000-000000000009".parse().unwrap();
    admin
        .batch_execute(
            "INSERT INTO core_memory.workspaces (workspace_id, id_key, created_at)
             VALUES ('w2', decode(repeat('08', 32), 'hex'), clock_timestamp());
             INSERT INTO core_memory.workspace_seq (workspace_id, last_seq) VALUES ('w2', 0);",
        )
        .unwrap();
    let shape = "takes a row only for a call of its workspace that carried its ID and has no \
                 known outcome";
    for (sql, why) in [
        // A call that said how it ended.
        (row_for(answered, 900_002, "w1"), shape),
        // A call that carried no ID.
        (row_for(unmarked, 900_003, "w1"), shape),
        // A call of another workspace.
        (row_for(open[1].call_id, 1, "w2"), shape),
        // A second word about a call that has one.
        (row_for(open[0].call_id, 900_004, "w1"), "duplicate key"),
        // A call that is not there.
        (
            row_for(
                "00000000-0000-4000-8000-000000000001".parse().unwrap(),
                900_005,
                "w1",
            ),
            shape,
        ),
        // Evidence, a finding and a reference from outside their sets.
        (
            row_for(open[1].call_id, 900_006, "w1")
                .replace("'gateway_record'", "'operator_assertion'"),
            "call_resolutions_evidence_check",
        ),
        (
            row_for(open[1].call_id, 900_007, "w1").replace("'processed'", "'accepted'"),
            "call_resolutions_finding_check",
        ),
        (
            row_for(open[1].call_id, 900_008, "w1")
                .replace("'gateway-log:0002'", "'it never arrived'"),
            "call_resolutions_reference_check",
        ),
    ] {
        let message = refused(&mut admin, &sql);
        assert!(message.contains(why), "{sql}: {message}");
    }
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.call_resolutions"),
        1
    );
    // The planner keeps no sample of what an operator wrote.
    assert_eq!(
        rows(
            &w,
            "SELECT a.attname::text FROM pg_catalog.pg_attribute AS a
              WHERE a.attrelid = 'core_memory.call_resolutions'::regclass
                AND a.attnum > 0 AND a.attstattarget = 0 ORDER BY 1"
        ),
        [row(&["actor"]), row(&["reference"])]
    );
}

#[test]
fn version_9_adds_call_resolutions_and_changes_nothing_else_a_host_sees() {
    let db = core_memory_store_postgres::testing::TestDb::create_at(8);
    let mut client = db.connect();
    // A receipt as the released engine wrote it: a call that was permitted
    // and never said how it ended.
    client
        .batch_execute(
            "INSERT INTO core_memory.workspaces (workspace_id, id_key, created_at)
             VALUES ('w1', decode(repeat('07', 32), 'hex'), clock_timestamp());
             INSERT INTO core_memory.workspace_seq (workspace_id, last_seq) VALUES ('w1', 1);
             INSERT INTO core_memory.outbound_calls
                    (call_id, workspace_id, seq, purpose, destination, binding_id, binding_rev,
                     model, attempt, chunk_ids, bead_ids, bytes_sent, reserved_tokens,
                     permitted_at)
             VALUES ('00000000-0000-4000-8000-000000000008', 'w1', 1, 'judge',
                     'judge.test:8080', 'careful', decode(repeat('0a', 32), 'hex'), 'stand-in-1',
                     1, '{}', ARRAY['00000000-0000-4000-8000-0000000000b1'::uuid], 10, 7345,
                     clock_timestamp() - interval '1 day');",
        )
        .unwrap();
    let names: Vec<String> = client
        .query(
            "SELECT c.relname::text FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind IN ('r', 'v')
             UNION
             SELECT p.proname::text FROM pg_catalog.pg_proc AS p
              WHERE p.pronamespace = 'core_memory'::regnamespace",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    let before = common::fingerprint(&mut client, &names);
    assert!(before.len() > 200, "{}", before.len());

    core_memory_store_postgres::testing::migrate_to(&mut client, 9);

    let after = common::fingerprint(&mut client, &names);
    let named = |lines: Vec<&String>| -> Vec<String> {
        lines
            .iter()
            .map(|line| line.split(' ').take(3).collect::<Vec<_>>().join(" "))
            .collect()
    };
    // Nothing a host reads or calls is taken away or given another shape.
    assert_eq!(
        named(before.iter().filter(|line| !after.contains(line)).collect()),
        Vec::<String>::new()
    );
    // A receipt has two more columns, and one rule for what the second
    // may hold.
    assert_eq!(
        named(after.iter().filter(|line| !before.contains(line)).collect()),
        [
            "column outbound_calls.held_until timestamp",
            "column outbound_calls.request_id_header text",
            "constraint outbound_calls outbound_calls_request_id_header_check",
        ]
    );
    let added = |client: &mut postgres::Client, sql: &str| -> Vec<String> {
        client
            .query(sql, &[&names])
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    };
    assert_eq!(
        added(
            &mut client,
            "SELECT c.relname::text || ' ' || c.relkind::text FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind IN ('r', 'v')
                AND NOT c.relname = ANY ($1) ORDER BY 1",
        ),
        ["call_outcomes v", "call_resolutions r"]
    );
    assert_eq!(
        added(
            &mut client,
            "SELECT p.proname::text FROM pg_catalog.pg_proc AS p
              WHERE p.pronamespace = 'core_memory'::regnamespace
                AND NOT p.proname = ANY ($1) ORDER BY 1",
        ),
        ["call_resolutions_keep_their_shape", "resolve_call"]
    );

    // The receipt from before carried no ID and names no lease. It is
    // shown as a call nobody has accounted for, with what it reserved, and
    // it stays one: nothing can be known to be a record of it.
    let old = client
        .query_one(
            "SELECT (held_until IS NULL)::text, (request_id_header IS NULL)::text, effective,
                    reserved_tokens::text, coalesce(result, '-')
               FROM core_memory.call_outcomes",
            &[],
        )
        .unwrap();
    assert_eq!(
        (0..5)
            .map(|column| old.get::<_, String>(column))
            .collect::<Vec<_>>(),
        ["true", "true", "unresolved", "7345", "-"]
    );
    let answer: String = client
        .query_one(
            "SELECT core_memory.resolve_call(
                 'w1', '00000000-0000-4000-8000-000000000008', 'judge',
                 decode(repeat('0a', 32), 'hex'), 'judge.test:8080', 1, 'not_processed',
                 'provider_record', 'ticket:1', 'operator@host')",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(answer, "no_request_id");
}

/// A judge that passes over what a reader types `social`, the reader that
/// gives the types, and a vocabulary that has the type.
fn passing_over_config(judge: &str) -> String {
    let second_read = if judge.contains("second_read") {
        ""
    } else {
        "second_read = false\n"
    };
    format!(
        "{}\n[reader]\nbinding = \"careful\"\n",
        judge_config(
            &format!("{second_read}pass_over_types = [\"social\"]\n{judge}"),
            ""
        )
    )
    .replace(
        "types = [\n",
        "types = [\n  { key = \"social\", rev = 1 },\n",
    )
}

fn passing_over(judge: &str) -> World {
    let w = World::with_config(&passing_over_config(judge));
    allow(&w, "acme");
    w
}

/// A reader that types a thanks or a greeting `social`, has no type for
/// "Hm.", and types anything else a decision.
fn reads_small_talk(request: &ModelRequest) -> Result<ModelResponse, TransportError> {
    let user: Value = serde_json::from_str(request.user.lines().next().unwrap()).unwrap();
    let items: Vec<Value> = user["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|chunk| {
            let text = chunk["text"].as_str().unwrap_or_default();
            if text.starts_with("Thanks") || text.starts_with("Good morning") {
                json!({"chunk": chunk["chunk"], "type": "social"})
            } else if text == "Hm." {
                json!({"chunk": chunk["chunk"], "abstain": "no_fit"})
            } else {
                json!({"chunk": chunk["chunk"], "type": "decision"})
            }
        })
        .collect();
    answer(json!({"items": items}))
}

/// Reads every chunk that waits for the reader.
fn read_all(w: &mut World) {
    let reader = FnTransport(reads_small_talk);
    while matches!(
        w.engine.read_once(&mut w.store, &reader).unwrap(),
        core_memory_core::ReadRound::Handled(_)
    ) {}
}

const NOTHING_QUEUED: QueuedReads = QueuedReads::Queued {
    chunks: 0,
    tool_calls: 0,
    embeddings: 0,
};

#[test]
fn a_judge_passes_over_a_new_bead_of_a_type_it_is_told_to() {
    let mut w = passing_over("");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let judge = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    bead(&mut w, &said("1", 0, "We ship the importer on Thursday."));
    bead(&mut w, &said("2", 1, "The export still takes three hours."));
    read_all(&mut w);
    assert_eq!(handled(round(&mut w, &judge)).judged, 2);

    let thanks = bead(&mut w, &said("3", 2, "Thanks, that is great news!"));
    bead(&mut w, &said("4", 3, "The importer slips to Friday."));
    // A reader that has no type for a message gave it none: it is read.
    bead(&mut w, &said("5", 4, "Hm."));
    read_all(&mut w);
    assert_eq!(
        rows(
            &w,
            "SELECT coalesce(r.type_key, r.abstained)
               FROM core_memory.chunk_reads AS r
               JOIN core_memory.beads AS b ON b.bead_id = r.chunk_id
              ORDER BY b.time_at"
        )
        .concat(),
        ["decision", "decision", "social", "decision", "no_fit"]
    );

    // One call, which asks about two of the three. The thanks is counted,
    // nothing more is owed for it, and it is shown beside the two, with
    // what was stored before them.
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (
            report.new_beads,
            report.judged,
            report.passed_over,
            report.window_beads,
            report.calls,
            report.problem
        ),
        (3, 2, 1, 3, 1, None)
    );
    assert_eq!(
        texts_shown(&requests.lock().unwrap()[1]),
        (
            vec![
                "We ship the importer on Thursday.".to_string(),
                "The export still takes three hours.".to_string(),
                "Thanks, that is great news!".to_string()
            ],
            vec![
                "The importer slips to Friday.".to_string(),
                "Hm.".to_string()
            ]
        )
    );
    assert_eq!(round(&mut w, &judge), JudgeRound::Idle);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'judge'"),
        0
    );
    // The receipt names it, as it names every bead shown.
    assert_eq!(
        rows(
            &w,
            &format!(
                "SELECT cardinality(bead_ids)::text, (bead_ids @> ARRAY['{}'::uuid])::text
                   FROM core_memory.outbound_calls WHERE purpose = 'judge'
                  ORDER BY seq DESC LIMIT 1",
                thanks.0
            )
        ),
        [row(&["5", "true"])]
    );
    // A verdict of it with each of the two that were read beside it, and
    // none with the two before it: that was not asked.
    let with_thanks = |w: &World| -> Vec<(String, String)> {
        verdicts(w)
            .into_iter()
            .filter(|verdict| verdict[..2].iter().any(|text| text.starts_with("Thanks")))
            .map(|verdict| (verdict[0].clone(), verdict[1].clone()))
            .collect()
    };
    assert_eq!(verdicts(&w).len(), 8);
    assert_eq!(
        with_thanks(&w),
        [
            (
                "Thanks, that is great news!".to_string(),
                "The importer slips to Friday.".to_string()
            ),
            ("Thanks, that is great news!".to_string(), "Hm.".to_string())
        ]
    );

    // It stands beside what is said later, as any stored bead does.
    bead(&mut w, &said("6", 5, "Invites went out for Friday."));
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (report.new_beads, report.window_beads, report.passed_over),
        (1, 5, 0)
    );
    let (window, _) = texts_shown(&requests.lock().unwrap()[2]);
    assert_eq!(window[2], "Thanks, that is great news!");
    assert_eq!(with_thanks(&w).len(), 3);

    // It is stored as it was sent, and recall finds it as before.
    let answer = recalled(&mut w, "great news", 0, None);
    assert_eq!(recalled_as(&answer)[0].0, "Thanks, that is great news!");

    // Asked to queue what no judge has read as new, the store leaves it
    // alone while the list names its type.
    let now = w.clock.now();
    let social = ["social".to_string()];
    assert_eq!(
        w.store.queue_judgments("acme", None, &social, now).unwrap(),
        NOTHING_QUEUED
    );

    // A judge that is no longer told to pass it over is asked what was
    // left unasked: it reads the thanks as new, beside the two it was
    // never read with. It is the same judge: the list is no part of what
    // a reading was made by.
    let config = passing_over_config("").replace("pass_over_types = [\"social\"]\n", "");
    let this = w.engine.judge().unwrap().reader_ref.clone();
    w.engine = common::engine_with(&config, &w.clock);
    assert_eq!(w.engine.judge().unwrap().reader_ref, this);
    assert_eq!(
        w.store.queue_judgments("acme", None, &[], now).unwrap(),
        QueuedReads::Queued {
            chunks: 1,
            tool_calls: 0,
            embeddings: 0,
        }
    );
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (
            report.new_beads,
            report.window_beads,
            report.judged,
            report.passed_over
        ),
        (1, 2, 1, 0)
    );
    assert_eq!(
        texts_shown(&requests.lock().unwrap()[3]),
        (
            vec![
                "We ship the importer on Thursday.".to_string(),
                "The export still takes three hours.".to_string()
            ],
            vec!["Thanks, that is great news!".to_string()]
        )
    );
    assert_eq!(with_thanks(&w).len(), 5);
}

#[test]
fn a_round_of_nothing_but_passed_over_beads_makes_no_call_and_writes_no_receipt() {
    let mut w = passing_over("");
    let transport = FnTransport(unasked);
    bead(&mut w, &said("1", 0, "Thanks for sorting that out."));
    bead(&mut w, &said("2", 1, "Good morning, all."));
    read_all(&mut w);
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (
            report.new_beads,
            report.judged,
            report.passed_over,
            report.calls,
            report.problem
        ),
        (2, 0, 2, 0, Some("passed_over"))
    );
    assert_eq!(round(&mut w, &transport), JudgeRound::Idle);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls WHERE purpose = 'judge'"),
        0
    );
    let counts = w.store.work_counts(Purpose::Judge).unwrap();
    assert_eq!((counts.ready, counts.leased, counts.failed), (0, 0, 0));

    // The next statement is read beside the two: a bead that was passed
    // over is another to read it with.
    bead(&mut w, &said("3", 2, "We ship on Thursday."));
    read_all(&mut w);
    let report = handled(round(&mut w, &FnTransport(nothing)));
    assert_eq!(
        (
            report.new_beads,
            report.window_beads,
            report.judged,
            report.problem
        ),
        (1, 2, 1, None)
    );
    assert_eq!(
        verdicts(&w)
            .iter()
            .map(|verdict| (
                verdict[0].as_str(),
                verdict[1].as_str(),
                verdict[2].as_str()
            ))
            .collect::<Vec<_>>(),
        [
            (
                "Thanks for sorting that out.",
                "We ship on Thursday.",
                "none"
            ),
            ("Good morning, all.", "We ship on Thursday.", "none")
        ]
    );
}

#[test]
fn a_bead_with_no_other_to_be_read_with_says_so_beside_one_that_was_passed_over() {
    // A window with no room for the thanks.
    let mut w = passing_over("max_window_bytes = 16");
    bead(&mut w, &said("1", 0, "We ship on Thursday."));
    bead(
        &mut w,
        &said("2", 1, "Thanks, that is noted and much appreciated."),
    );
    read_all(&mut w);
    let report = handled(round(&mut w, &FnTransport(unasked)));
    assert_eq!(
        (
            report.new_beads,
            report.passed_over,
            report.calls,
            report.problem
        ),
        (2, 1, 0, Some("nothing_to_compare"))
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls WHERE purpose = 'judge'"),
        0
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.work WHERE kind = 'judge'"),
        0
    );
}

#[test]
fn what_is_passed_over_is_shown_beside_what_is_read_after_it() {
    let mut w = passing_over("");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[
        ("Not yet", "landlord fixed the heating", "see"),
        ("It was, in March", "is the boiler serviced", "see"),
    ]);
    let judge = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    // A question a reader types `social`, and the short answer to it,
    // which says nothing a reader could place without the question. The
    // two arrive one at a time.
    bead(
        &mut w,
        &said("1", 0, "Good morning, has the landlord fixed the heating?"),
    );
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (report.passed_over, report.calls, report.problem),
        (1, 0, Some("passed_over"))
    );
    bead(&mut w, &said("2", 1, "Not yet. He says Thursday."));
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (report.new_beads, report.window_beads, report.judged),
        (1, 1, 1)
    );
    assert_eq!(
        texts_shown(&requests.lock().unwrap()[0]),
        (
            vec!["Good morning, has the landlord fixed the heating?".to_string()],
            vec!["Not yet. He says Thursday.".to_string()]
        )
    );

    // And two that arrive together, as where a store is read in one go:
    // the question is passed over in the read that asks about its answer,
    // and is shown in it.
    bead(&mut w, &said("3", 2, "Thanks, and is the boiler serviced?"));
    bead(&mut w, &said("4", 3, "It was, in March."));
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (
            report.new_beads,
            report.judged,
            report.passed_over,
            report.window_beads,
            report.calls
        ),
        (2, 1, 1, 3, 1)
    );
    assert_eq!(
        texts_shown(&requests.lock().unwrap()[1]),
        (
            vec![
                "Good morning, has the landlord fixed the heating?".to_string(),
                "Not yet. He says Thursday.".to_string(),
                "Thanks, and is the boiler serviced?".to_string()
            ],
            vec!["It was, in March.".to_string()]
        )
    );
    assert_eq!(round(&mut w, &judge), JudgeRound::Idle);
    let related: Vec<(String, String)> = verdicts(&w)
        .into_iter()
        .filter(|verdict| verdict[4] == "see")
        .map(|verdict| (verdict[0].clone(), verdict[1].clone()))
        .collect();
    assert_eq!(
        related,
        [
            (
                "Good morning, has the landlord fixed the heating?".to_string(),
                "Not yet. He says Thursday.".to_string()
            ),
            (
                "Thanks, and is the boiler serviced?".to_string(),
                "It was, in March.".to_string()
            )
        ]
    );
}

#[test]
fn a_bead_that_a_later_one_was_read_before_is_not_passed_over() {
    let mut w = passing_over("");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let judge = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    bead(&mut w, &said("2", 5, "We ship on Thursday."));
    bead(&mut w, &said("3", 6, "The export takes three hours."));
    read_all(&mut w);
    assert_eq!(handled(round(&mut w, &judge)).judged, 2);

    // A message of an earlier time arrives late. The two after it were
    // read without it, and no read to come would show it beside them: its
    // own does, whatever its type.
    bead(&mut w, &said("1", 0, "Thanks, and is the importer ready?"));
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (
            report.new_beads,
            report.judged,
            report.passed_over,
            report.window_beads,
            report.calls
        ),
        (1, 1, 0, 2, 1)
    );
    assert_eq!(
        texts_shown(&requests.lock().unwrap()[1]),
        (
            vec![
                "We ship on Thursday.".to_string(),
                "The export takes three hours.".to_string()
            ],
            vec!["Thanks, and is the importer ready?".to_string()]
        )
    );

    // One that arrives in its turn has nothing after it, and is passed
    // over. A bead that follows it and waits to be read is nothing read
    // before it: that one's own read shows the two together.
    bead(&mut w, &said("4", 7, "Thanks, all."));
    bead(&mut w, &said("5", 8, "The importer is ready."));
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (
            report.new_beads,
            report.judged,
            report.passed_over,
            report.window_beads
        ),
        (2, 1, 1, 4)
    );
    assert_eq!(requests.lock().unwrap().len(), 3);

    // Nor is a later bead that was passed over itself. No read asked what
    // that one relates to among the beads before it, and one that arrives
    // late before it is one of those.
    bead(&mut w, &said("7", 20, "Thanks again."));
    read_all(&mut w);
    assert_eq!(handled(round(&mut w, &judge)).problem, Some("passed_over"));
    bead(&mut w, &said("6", 15, "Good morning, everyone."));
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (
            report.new_beads,
            report.passed_over,
            report.calls,
            report.problem
        ),
        (1, 1, 0, Some("passed_over"))
    );
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[test]
fn only_the_type_a_reader_gave_last_passes_a_bead_over() {
    let mut w = passing_over("max_wait_for_reads_ms = 60000");
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let judge = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        nothing(request)
    });
    // No reader reads these in time. A bead with no type is read, whatever
    // a reader would have said of it.
    bead(&mut w, &said("1", 0, "We ship the importer on Thursday."));
    bead(&mut w, &said("2", 1, "Thanks, that is great news!"));
    assert_eq!(round(&mut w, &judge), JudgeRound::Idle);
    w.clock.advance_millis(60_000);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (report.new_beads, report.judged, report.passed_over),
        (2, 2, 0)
    );

    // The reader comes to them afterwards, and to a third. That one has a
    // type when its turn comes, and is passed over.
    bead(&mut w, &said("3", 2, "Thanks for the update."));
    read_all(&mut w);
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (report.new_beads, report.passed_over, report.calls),
        (1, 1, 0)
    );
    let now = w.clock.now();
    let social = ["social".to_string()];
    assert_eq!(
        w.store.queue_judgments("acme", None, &social, now).unwrap(),
        NOTHING_QUEUED
    );

    // A later reader has no type for it. The latest read is the one that
    // counts: the store queues it, and the judge reads it as new.
    let other = common::engine_with(
        &passing_over_config("max_wait_for_reads_ms = 60000").replace("stand-in-1", "stand-in-2"),
        &w.clock,
    );
    let changed = other.reader().unwrap().reader_ref.clone();
    let vocabulary = other.vocabulary().unwrap().catalog().clone();
    w.store
        .queue_reads(
            "acme",
            core_memory_store_postgres::Reread {
                chunks: Some((&changed, &vocabulary)),
                tool_calls: None,
                vectors: None,
            },
            now,
        )
        .unwrap();
    let abstains = FnTransport(|request: &ModelRequest| {
        let user: Value = serde_json::from_str(request.user.lines().next().unwrap()).unwrap();
        let items: Vec<Value> = user["chunks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|chunk| json!({"chunk": chunk["chunk"], "abstain": "no_fit"}))
            .collect();
        answer(json!({"items": items}))
    });
    while matches!(
        other.read_once(&mut w.store, &abstains).unwrap(),
        core_memory_core::ReadRound::Handled(_)
    ) {}
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.chunk_reads WHERE abstained = 'no_fit'"),
        3
    );
    assert_eq!(
        w.store.queue_judgments("acme", None, &social, now).unwrap(),
        QueuedReads::Queued {
            chunks: 1,
            tool_calls: 0,
            embeddings: 0,
        }
    );
    let report = handled(round(&mut w, &judge));
    assert_eq!(
        (
            report.new_beads,
            report.judged,
            report.passed_over,
            report.window_beads
        ),
        (1, 1, 0, 2)
    );
    assert_eq!(
        texts_shown(requests.lock().unwrap().last().unwrap()),
        (
            vec![
                "We ship the importer on Thursday.".to_string(),
                "Thanks, that is great news!".to_string()
            ],
            vec!["Thanks for the update.".to_string()]
        )
    );
}

#[test]
fn a_check_is_shown_what_followed_whatever_its_type() {
    // An arrow's check is made an hour after the arrow is held, and is
    // shown up to two memories that followed the statement.
    let mut w =
        passing_over("second_read = true\ncheck_after_ms = 3600000\nmax_check_later_beads = 2");
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 9, "The launch moves to Friday."));
    read_all(&mut w);
    let requests: Mutex<Vec<ModelRequest>> = Mutex::new(Vec::new());
    let says = judge_saying(&[("moves to Friday", "is on Thursday", "repl")]);
    let transport = FnTransport(|request: &ModelRequest| {
        requests.lock().unwrap().push(request.clone());
        says(request)
    });
    assert_eq!(handled(round(&mut w, &transport)).held, 1);

    // Of the three that follow, the nearest is a thanks. It is passed
    // over as a new bead, and is a bead that followed as any other is.
    for (id, minutes, text) in [
        ("3", 12, "Thanks, that is good to know!"),
        ("4", 15, "Invites for Friday went out."),
        ("5", 20, "Catering is booked for Friday."),
    ] {
        bead(&mut w, &said(id, minutes, text));
    }
    read_all(&mut w);
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.second_read, report.new_beads, report.passed_over),
        (false, 3, 1)
    );

    w.clock.advance_millis(61 * 60_000);
    let before = requests.lock().unwrap().len();
    let report = handled(round(&mut w, &transport));
    assert_eq!(
        (report.second_read, report.window_beads, report.chains),
        (true, 3, 1)
    );
    let (listed, new) = texts_shown(&requests.lock().unwrap()[before]);
    assert_eq!(new, ["The launch moves to Friday."]);
    assert_eq!(
        listed,
        [
            "The launch is on Thursday.",
            "Thanks, that is good to know!",
            "Invites for Friday went out."
        ]
    );
}

#[test]
fn a_permit_passes_over_only_in_a_read_of_what_is_near() {
    let mut w = passing_over("");
    let thanks = bead(&mut w, &said("1", 0, "Thanks for that!"));
    let ship = bead(&mut w, &said("2", 1, "We ship on Thursday."));
    read_all(&mut w);
    let reader = w.engine.judge().unwrap().reader_ref.clone();
    let social = ["social".to_string()];
    let receipts = |w: &World| {
        w.count("SELECT count(*) FROM core_memory.outbound_calls WHERE purpose = 'judge'")
    };

    // Asked for alone, the bead of that type is withheld and the permit
    // says why. Nothing is sent and no receipt is written.
    let asked = [thanks];
    let mut request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    request.pass_over = &social;
    assert_eq!(
        w.store.permit_judgment(&request).unwrap(),
        JudgePermit::NothingToJudge(vec![(thanks, Withheld::PassedOver)])
    );
    assert_eq!(receipts(&w), 0);
    // Asked for with another, it is withheld as a new bead and shown
    // beside the one that is read.
    let asked = [thanks, ship];
    let mut request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    request.pass_over = &social;
    let JudgePermit::Granted {
        shown, withheld, ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("not permitted");
    };
    assert_eq!(
        (
            shown.window.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
            shown.new.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
            withheld
        ),
        (
            vec![thanks],
            vec![ship],
            vec![(thanks, Withheld::PassedOver)]
        )
    );

    // Beads a caller names are read whatever their type: the beads of a
    // repair, and the two an operator named. Beside the new one,
    let (asked, these) = ([ship], [thanks]);
    let mut request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    (request.window, request.pass_over) = (WindowOf::These(&these), &social);
    let JudgePermit::Granted {
        shown, withheld, ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("not permitted");
    };
    assert_eq!(shown.window[0].bead_id, thanks);
    assert!(withheld.is_empty());
    // and as the new one.
    let (asked, these) = ([thanks], [ship]);
    let mut request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    (request.window, request.pass_over) = (WindowOf::These(&these), &social);
    let JudgePermit::Granted { shown, .. } = w.store.permit_judgment(&request).unwrap() else {
        panic!("not permitted");
    };
    assert_eq!(shown.new[0].bead_id, thanks);

    // With no type named, nothing is passed over.
    let asked = [thanks, ship];
    let request = permit_request(w.clock.now(), &reader, &asked, &some_cost);
    let JudgePermit::Granted {
        shown, withheld, ..
    } = w.store.permit_judgment(&request).unwrap()
    else {
        panic!("not permitted");
    };
    assert_eq!(
        shown.new.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
        [thanks, ship]
    );
    assert!(withheld.is_empty());
    assert_eq!(receipts(&w), 4);
}
