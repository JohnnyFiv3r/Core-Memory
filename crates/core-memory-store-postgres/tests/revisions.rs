//! What a source revised: an event that names another as what it revises,
//! or an edit of an editable record, ends the version before it. No judge
//! is asked. The earlier version takes no place in an answer and is
//! answered by the version that replaced it, the versions of one object
//! are a chain, and erasing the newer one does not bring the older back.
#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

mod common;

use common::{World, crm, kind_of};
use core_memory_contract::{
    BeadId, EventId, RecallAnswer, RecallFound, RecallVia, RecalledBead, SourceEvent,
};
use core_memory_core::store::{Change, Store};
use core_memory_core::{RecallQuery, ScopeGrants};
use core_memory_store_postgres::testing::{TestDb, unique_name};
use serde_json::{Value, json};
use uuid::Uuid;

/// A message written `minutes` after noon, with what its source says of
/// how it stands to others.
fn event(scope: &str, id: &str, minutes: u32, text: &str, structure: Value) -> SourceEvent {
    serde_json::from_value(json!({
        "scope": scope,
        "source_ns": "floor",
        "external_id": id,
        "profile_id": "core.chat_transcript",
        "occurred_at": {
            "at": format!("2026-10-26T{:02}:{:02}:00Z", 12 + minutes / 60, minutes % 60),
            "precision": "second"
        },
        "actor": {"id": "qa", "kind": "agent"},
        "media_type": "text/plain",
        "content": {"text": text},
        "structure": structure,
        "parser_contract_version": "floor/1"
    }))
    .unwrap()
}

/// A first version: it names nothing.
fn first(id: &str, minutes: u32, text: &str) -> SourceEvent {
    event("acme", id, minutes, text, json!({"thread": "item-1"}))
}

/// A version whose source says it replaces `of`.
fn revising(id: &str, minutes: u32, text: &str, of: &str) -> SourceEvent {
    event(
        "acme",
        id,
        minutes,
        text,
        json!({"thread": "item-1", "revision_of": {"external_id": of}}),
    )
}

/// Admits a message of one chunk and gives its event and its bead.
fn one(w: &mut World, event: &SourceEvent) -> (EventId, BeadId) {
    let (event_id, chunks) = w.accept(event);
    assert_eq!(chunks.len(), 1);
    (event_id, BeadId(chunks[0].0))
}

fn ask(query: &str) -> RecallQuery {
    RecallQuery {
        query: query.into(),
        scopes: ScopeGrants::All,
        limit: 10,
        follow: 1,
        include_ended: false,
        matching: core_memory_contract::RecallMatch::Any,
        search: core_memory_core::Search::Words,
        meaning: core_memory_core::MeaningLeg::Without(
            core_memory_contract::RecallMeaning::NotAsked,
        ),
    }
}

fn ask_ended(query: &str) -> RecallQuery {
    RecallQuery {
        include_ended: true,
        ..ask(query)
    }
}

fn text(bead: &RecalledBead) -> String {
    bead.chunks.iter().map(|c| c.text.as_str()).collect()
}

/// The answer's beads as their text, with how each came into it.
fn told(answer: &RecallAnswer) -> Vec<(String, &'static str)> {
    answer
        .beads
        .iter()
        .map(|b| {
            let via = match &b.via {
                RecallVia::Match { .. } => "match",
                RecallVia::Successor { .. } => "successor",
                RecallVia::Linked { .. } => "linked",
            };
            (text(b), via)
        })
        .collect()
}

/// Every revision stored, as (the later event, the one it replaced), in
/// the order they were recorded.
fn revisions(w: &World) -> Vec<(Uuid, Uuid)> {
    w.db.connect()
        .query(
            "SELECT event_id, revises FROM core_memory.revisions ORDER BY workspace_id, seq",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

fn erase(w: &World, event: EventId) {
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&event.0],
        )
        .unwrap();
}

#[test]
fn a_version_its_source_replaced_takes_no_place_and_the_new_one_answers_for_it() {
    let mut w = World::new();
    let (old_event, old) = one(
        &mut w,
        &first("qa-1", 0, "QA report: the login page fails."),
    );
    let (new_event, new) = one(
        &mut w,
        &revising("qa-2", 5, "QA report: every page passes.", "qa-1"),
    );
    assert_eq!(revisions(&w), [(new_event.0, old_event.0)]);
    // The source said it. No model was asked, and nothing was judged.
    assert_eq!(w.count("SELECT count(*) FROM core_memory.edges"), 0);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.verdicts"), 0);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.outbound_calls"),
        0
    );

    // Both versions hold the words. Only the one in force takes a place.
    let answer = w.store.recall(&ask("QA report")).unwrap();
    assert_eq!(
        told(&answer),
        [("QA report: every page passes.".into(), "match")]
    );
    assert!(answer.beads[0].current);
    assert!(!answer.beads[0].revised);

    // Only the old version holds this word. What replaced it answers.
    let answer = w.store.recall(&ask("login")).unwrap();
    assert_eq!(answer.found, RecallFound::Matched);
    assert_eq!(
        told(&answer),
        [("QA report: every page passes.".into(), "successor")]
    );
    assert_eq!(answer.beads[0].bead_id, new);
    assert_eq!(answer.beads[0].via, RecallVia::Successor { of: old });

    // Asked for, the old version comes too, marked as replaced by its
    // source and by what.
    let answer = w.store.recall(&ask_ended("login")).unwrap();
    assert_eq!(
        told(&answer),
        [
            ("QA report: the login page fails.".into(), "match"),
            ("QA report: every page passes.".into(), "successor"),
        ]
    );
    let ended = &answer.beads[0];
    assert!(!ended.current);
    assert!(ended.revised);
    assert_eq!(ended.ended_by, Some(new));
    // A revision is not a relationship: there is no arrow to show.
    assert!(answer.arrows.is_empty());
    let value = serde_json::to_value(ended).unwrap();
    assert_eq!(value["revised"], true);
    assert!(
        serde_json::to_value(&answer.beads[1])
            .unwrap()
            .get("revised")
            .is_none()
    );
}

#[test]
fn versions_replaced_one_after_another_lead_to_the_last() {
    let mut w = World::new();
    let (v1, b1) = one(
        &mut w,
        &first("qa-1", 0, "Round one: the importer crashes."),
    );
    let (v2, _) = one(
        &mut w,
        &revising("qa-2", 5, "Round two: exports are slow.", "qa-1"),
    );
    let (v3, _) = one(
        &mut w,
        &revising("qa-3", 10, "Round three: one typo left.", "qa-2"),
    );
    let (v4, b4) = one(
        &mut w,
        &revising("qa-4", 15, "Round four: all clear.", "qa-3"),
    );
    assert_eq!(revisions(&w), [(v2.0, v1.0), (v3.0, v2.0), (v4.0, v3.0)]);

    // Four rounds, one place: a word of the first round is answered by the
    // fourth.
    let answer = w.store.recall(&ask("importer")).unwrap();
    assert_eq!(
        told(&answer),
        [("Round four: all clear.".into(), "successor")]
    );
    assert_eq!(answer.beads[0].via, RecallVia::Successor { of: b1 });
    // A word every round holds finds the last alone.
    let answer = w.store.recall(&ask("Round")).unwrap();
    assert_eq!(told(&answer), [("Round four: all clear.".into(), "match")]);
    assert_eq!(answer.beads[0].bead_id, b4);

    // An event is replaced once. One that names a version already replaced
    // ends nothing more, and stands beside the version in force.
    let (late, _) = one(
        &mut w,
        &revising("qa-5", 20, "Round one again, by mistake.", "qa-1"),
    );
    assert_eq!(revisions(&w).len(), 3);
    assert!(revisions(&w).iter().all(|(later, _)| *later != late.0));
    let answer = w.store.recall(&ask("Round")).unwrap();
    let mut rounds: Vec<String> = answer.beads.iter().map(text).collect();
    rounds.sort();
    assert_eq!(
        rounds,
        ["Round four: all clear.", "Round one again, by mistake."]
    );
    assert!(answer.beads.iter().all(|b| b.current));
}

#[test]
fn only_what_is_named_and_stored_in_its_own_scope_is_replaced() {
    let mut w = World::new();
    w.db.connect()
        .batch_execute("SELECT core_memory.enroll_scope('other', 'w1')")
        .unwrap();

    // What it names is not stored: nothing is replaced, then or when that
    // arrives.
    one(&mut w, &revising("b", 0, "The plan, second draft.", "a"));
    assert!(revisions(&w).is_empty());
    one(&mut w, &first("a", 5, "The plan, first draft."));
    assert!(revisions(&w).is_empty());
    let answer = w.store.recall(&ask("plan")).unwrap();
    assert_eq!(answer.beads.len(), 2);
    assert!(answer.beads.iter().all(|b| b.current && !b.revised));

    // The same name in another scope is another object.
    one(
        &mut w,
        &event("other", "c", 10, "The budget, first figure.", json!({})),
    );
    one(
        &mut w,
        &revising("d", 15, "The budget, second figure.", "c"),
    );
    assert!(revisions(&w).is_empty());

    // Another source's object of that name is not the one meant, unless
    // the event names the source.
    let mut elsewhere = first("e", 20, "The roster, as the wiki has it.");
    elsewhere.source_ns = "wiki".into();
    let (wiki, _) = one(&mut w, &elsewhere);
    one(&mut w, &revising("f", 25, "The roster, second cut.", "e"));
    assert!(revisions(&w).is_empty());
    let (named, _) = one(
        &mut w,
        &event(
            "acme",
            "g",
            30,
            "The roster, third cut.",
            json!({"revision_of": {"source_ns": "wiki", "external_id": "e"}}),
        ),
    );
    assert_eq!(revisions(&w), [(named.0, wiki.0)]);
}

#[test]
fn a_revision_named_alone_is_replaced_alone_and_an_object_named_whole_is_replaced_whole() {
    let mut w = World::new();
    let versioned = |revision: &str, minutes: u32, text: &str| {
        let mut e = first("policy", minutes, text);
        e.revision = Some(revision.into());
        e
    };
    let (r1, _) = one(&mut w, &versioned("1", 0, "Refunds within fourteen days."));
    let (r2, _) = one(&mut w, &versioned("2", 5, "Refunds within thirty days."));
    // A source's own revision numbers are not an order the engine can
    // read, so two revisions of one object replace nothing by themselves.
    assert!(revisions(&w).is_empty());

    let (only_first, _) = one(
        &mut w,
        &event(
            "acme",
            "policy-note",
            10,
            "Fourteen days was withdrawn.",
            json!({"revision_of": {"external_id": "policy", "revision": "1"}}),
        ),
    );
    assert_eq!(revisions(&w), [(only_first.0, r1.0)]);

    let (r3, _) = one(&mut w, &versioned("3", 15, "Refunds within sixty days."));
    let (whole, _) = one(
        &mut w,
        &revising("policy-2026", 20, "Refunds: see the new policy.", "policy"),
    );
    // Every revision of the object that nothing had replaced yet.
    assert_eq!(
        revisions(&w),
        [(only_first.0, r1.0), (whole.0, r2.0), (whole.0, r3.0)]
    );
    // One place for the object as it stands, and one for what replaced the
    // revision that was named alone.
    let answer = w.store.recall(&ask("Refunds")).unwrap();
    assert_eq!(
        told(&answer),
        [
            ("Refunds: see the new policy.".into(), "match"),
            ("Fourteen days was withdrawn.".into(), "successor"),
        ]
    );
}

#[test]
fn an_edit_of_an_editable_record_replaces_the_version_before_it() {
    let mut w = World::new();
    let (opened, _) = w.accept(&crm("opp-1", "prospecting", 100));
    let (won, _) = w.accept(&crm("opp-1", "closed_won", 100));
    let (reopened, _) = w.accept(&crm("opp-1", "reopened", 100));
    assert_eq!(revisions(&w), [(won.0, opened.0), (reopened.0, won.0)]);
    // The same edit offered again is a replay, and records nothing more.
    w.admit(&crm("opp-1", "reopened", 100));
    assert_eq!(revisions(&w).len(), 2);

    // The record is one memory: what it says now.
    let answer = w.store.recall(&ask("prospecting")).unwrap();
    assert_eq!(answer.beads.len(), 1);
    assert!(text(&answer.beads[0]).contains("reopened"));
    assert!(matches!(answer.beads[0].via, RecallVia::Successor { .. }));
    let answer = w.store.recall(&ask_ended("closed_won")).unwrap();
    assert!(text(&answer.beads[0]).contains("closed_won"));
    assert!(answer.beads[0].revised && !answer.beads[0].current);
}

/// A document of the profile `acme.notes`, which cuts at 40 bytes.
fn document(id: &str, text: &str, of: Option<&str>) -> SourceEvent {
    let mut structure = json!({});
    if let Some(of) = of {
        structure = json!({"revision_of": {"external_id": of}});
    }
    serde_json::from_value(json!({
        "scope": "acme",
        "source_ns": "notes",
        "external_id": id,
        "profile_id": "acme.notes",
        "media_type": "text/plain",
        "content": {"text": text},
        "structure": structure,
        "parser_contract_version": "1"
    }))
    .unwrap()
}

#[test]
fn every_chunk_of_a_replaced_document_is_ended_and_the_same_numbered_chunk_stands_in() {
    let mut w = World::new();
    let (_, old) = w.accept(&document(
        "brew",
        "Alpha: boil the kettle first.\n\nBeta: grind the beans fine.\n\nGamma: pour in slow circles.",
        None,
    ));
    assert_eq!(old.len(), 3, "three paragraphs, three chunks");
    let (_, new) = w.accept(&document(
        "brew-2",
        "Alpha: boil the kettle first.\n\nBeta: grind the beans coarse.\n\nGamma: pour all at once.",
        Some("brew"),
    ));
    assert_eq!(new.len(), 3);

    // A word of the old second chunk is answered by the new second chunk.
    let answer = w.store.recall(&ask("fine")).unwrap();
    assert_eq!(answer.beads.len(), 1);
    assert_eq!(answer.beads[0].bead_id, BeadId(new[1].0));
    assert_eq!(
        answer.beads[0].via,
        RecallVia::Successor {
            of: BeadId(old[1].0)
        }
    );
    // Not one chunk of the old document takes a place, however many there
    // are: a judge would have been shown four of them at most.
    let answer = w.store.recall(&ask("Alpha Beta Gamma")).unwrap();
    let mut held: Vec<Uuid> = answer.beads.iter().map(|b| b.bead_id.0).collect();
    held.sort();
    let mut expected: Vec<Uuid> = new.iter().map(|c| c.0).collect();
    expected.sort();
    assert_eq!(held, expected);

    // A shorter version has no third chunk: its first stands in.
    let (_, short) = w.accept(&document(
        "brew-3",
        "Use the machine instead.",
        Some("brew-2"),
    ));
    assert_eq!(short.len(), 1);
    let answer = w.store.recall(&ask("slow circles")).unwrap();
    assert_eq!(answer.beads.len(), 1);
    assert_eq!(answer.beads[0].bead_id, BeadId(short[0].0));
    assert_eq!(
        answer.beads[0].via,
        RecallVia::Successor {
            of: BeadId(old[2].0)
        }
    );
}

#[test]
fn erasing_the_new_version_does_not_bring_the_old_one_back() {
    let mut w = World::new();
    let (old_event, old) = one(&mut w, &first("qa-1", 0, "The vault code is 4417."));
    let (new_event, _) = one(
        &mut w,
        &revising("qa-2", 5, "The vault code is 9020.", "qa-1"),
    );
    erase(&w, new_event);

    // The row holds two IDs, and stays.
    assert_eq!(revisions(&w), [(new_event.0, old_event.0)]);
    // The old version was replaced, and what replaced it is gone: there is
    // nothing in force to give.
    assert!(w.store.recall(&ask("vault")).unwrap().beads.is_empty());
    let answer = w.store.recall(&ask_ended("vault")).unwrap();
    assert_eq!(told(&answer), [("The vault code is 4417.".into(), "match")]);
    assert_eq!(answer.beads[0].bead_id, old);
    assert!(!answer.beads[0].current);
    assert!(answer.beads[0].revised);

    // Erasing the old version leaves the row too, and nothing of either.
    erase(&w, old_event);
    assert_eq!(revisions(&w).len(), 1);
    assert_eq!(
        w.store.recall(&ask_ended("vault")).unwrap().found,
        RecallFound::NoMatch
    );
    // Neither can be revised or revise again: both are gone.
    let (again, _) = one(&mut w, &revising("qa-3", 10, "A third code.", "qa-2"));
    assert!(revisions(&w).iter().all(|(later, _)| *later != again.0));
}

/// What a host's role is told of each bead: whether a judge's arrows leave
/// it current, the event that revised it, the bead that stands in its
/// place, and whether it is in force by the whole rule.
type Told = (Uuid, bool, Option<Uuid>, Option<Uuid>, bool);

#[test]
fn a_host_reads_what_was_revised_beside_bead_state_once_it_grants_it() {
    let mut w = World::new();
    let (_, old) = one(&mut w, &first("qa-1", 0, "Draft."));
    let (new_event, new) = one(&mut w, &revising("qa-2", 5, "Final.", "qa-1"));

    // A role with what a host granted before this version, for bead_state.
    let role = unique_name("cm_t_rev_reader");
    let mut admin = w.db.connect();
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} NOLOGIN;
             GRANT USAGE ON SCHEMA core_memory TO {role};
             GRANT SELECT ON core_memory.bead_state, core_memory.beads, core_memory.edges,
                             core_memory.chunk_reads
                TO {role};
             CREATE POLICY t_reader ON core_memory.beads FOR SELECT TO {role} USING (true);
             CREATE POLICY t_reader ON core_memory.edges FOR SELECT TO {role} USING (true);
             CREATE POLICY t_reader ON core_memory.chunk_reads FOR SELECT TO {role}
                 USING (true);"
        ))
        .unwrap();
    let read = |admin: &mut postgres::Client, sql: &str| {
        let mut tx = admin.transaction().unwrap();
        tx.batch_execute(&format!("SET LOCAL ROLE {role}")).unwrap();
        let rows = tx.query(sql, &[]);
        tx.rollback().unwrap();
        rows
    };

    // bead_state reads the tables it read, and says what it said: what a
    // judge's arrows say. Nothing the host already reads has changed.
    let state = read(
        &mut admin,
        "SELECT bead_id, current FROM core_memory.bead_state ORDER BY seq",
    )
    .unwrap();
    let state: Vec<(Uuid, bool)> = state.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(state, [(old.0, true), (new.0, true)]);
    // What a source revised is in a view of its own, which that role was
    // not granted.
    let whole = "SELECT s.bead_id, s.current, r.revised_by, r.stands_in,
                        s.current AND r.bead_id IS NULL
                   FROM core_memory.bead_state AS s
                   LEFT JOIN core_memory.revised_beads AS r USING (bead_id)
                  ORDER BY s.seq";
    assert!(read(&mut admin, whole).is_err());

    // Granted the view and its tables, with no policy on the new table, it
    // is shown no revision: row security is on.
    admin
        .batch_execute(&format!(
            "GRANT SELECT ON core_memory.revised_beads, core_memory.revisions,
                             core_memory.chunks
                TO {role};
             CREATE POLICY t_reader ON core_memory.chunks FOR SELECT TO {role} USING (true);"
        ))
        .unwrap();
    let told = |rows: Vec<postgres::Row>| -> Vec<Told> {
        rows.iter()
            .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3), r.get(4)))
            .collect()
    };
    assert_eq!(
        told(read(&mut admin, whole).unwrap()),
        [
            (old.0, true, None, None, true),
            (new.0, true, None, None, true)
        ]
    );
    // With a policy, the join gives recall's whole rule.
    admin
        .batch_execute(&format!(
            "CREATE POLICY t_reader ON core_memory.revisions FOR SELECT TO {role}
                 USING (scope = 'acme');"
        ))
        .unwrap();
    assert_eq!(
        told(read(&mut admin, whole).unwrap()),
        [
            (old.0, true, Some(new_event.0), Some(new.0), false),
            (new.0, true, None, None, true),
        ]
    );
    admin
        .batch_execute(&format!("DROP OWNED BY {role}; DROP ROLE {role};"))
        .unwrap();
}

#[test]
fn a_revision_is_exported_in_its_place_whatever_became_of_its_events() {
    let mut w = World::new();
    let (old_event, _) = one(&mut w, &first("qa-1", 0, "Draft."));
    let (new_event, _) = one(&mut w, &revising("qa-2", 5, "Final.", "qa-1"));
    let kinds: Vec<&str> = w.changes().iter().map(kind_of).collect();
    assert_eq!(kinds, ["event", "event", "revision"]);
    let changes = w.changes();
    let Change::Revision { scope, revision } = &changes[2] else {
        panic!("{:?}", changes[2]);
    };
    assert_eq!(scope, "acme");
    assert_eq!(
        (revision.event_id, revision.revises),
        (new_event, old_event)
    );
    // Numbered after the event that declared it and that event's bead.
    assert_eq!(revision.seq, 5);

    // A reader that had read everything meets nothing new. One that
    // resumes before the revision meets it.
    assert!(w.store.export("w1", 5, 100, None).unwrap().is_empty());
    assert_eq!(w.store.export("w1", 4, 100, None).unwrap().len(), 1);
    // Of another scope, nothing.
    assert!(
        w.store
            .export("w1", 0, 100, Some("other"))
            .unwrap()
            .is_empty()
    );

    erase(&w, new_event);
    let kinds: Vec<&str> = w.changes().iter().map(kind_of).collect();
    assert_eq!(kinds, ["event", "revision", "erasure"]);
}

#[test]
fn a_row_is_two_live_events_of_one_scope_and_is_never_changed() {
    let mut w = World::new();
    let (a, _) = one(&mut w, &first("a", 0, "First."));
    let (b, _) = one(&mut w, &first("b", 5, "Second."));
    let mut client = w.db.connect();
    let insert = "INSERT INTO core_memory.revisions
                      (workspace_id, seq, scope, event_id, revises, created_at)
                  VALUES ('w1', $1, 'acme', $2, $3, now())";
    // The earlier cannot revise the later, and nothing revises itself.
    assert!(client.execute(insert, &[&900_i64, &a.0, &b.0]).is_err());
    assert!(client.execute(insert, &[&901_i64, &a.0, &a.0]).is_err());
    client.execute(insert, &[&902_i64, &b.0, &a.0]).unwrap();
    // Replaced once.
    let (c, _) = one(&mut w, &first("c", 10, "Third."));
    assert!(client.execute(insert, &[&903_i64, &c.0, &a.0]).is_err());
    for change in [
        "UPDATE core_memory.revisions SET seq = 904",
        "DELETE FROM core_memory.revisions",
        "TRUNCATE core_memory.revisions",
    ] {
        assert!(client.batch_execute(change).is_err(), "{change}");
    }
    // Nor for an event that is gone.
    erase(&w, b);
    assert!(client.execute(insert, &[&905_i64, &c.0, &b.0]).is_err());
}

/// An event row as an engine before this version stored it. Only what the
/// migration reads matters: the key, the order and what the source said.
fn stored(
    client: &mut postgres::Client,
    seq: i64,
    scope: &str,
    external_id: &str,
    revision: Option<&str>,
    engine_assigned: bool,
    structure: Value,
) -> Uuid {
    let id = Uuid::from_u128(seq as u128);
    client
        .execute(
            "INSERT INTO core_memory.events (
                 event_id, workspace_id, scope, state, source_ns, external_id, revision,
                 engine_assigned_revision, event_hash, content_hash, info,
                 profile_id, profile_rev, chunker_id, chunker_rev, chunker_config_hash,
                 chunk_count, time_at, time_basis, captured_at, seq)
             VALUES ($1::uuid, 'w1', $2, 'live', 'floor', $3, $4, $5,
                     sha256($1::uuid::text::bytea), sha256($1::uuid::text::bytea), $6,
                     'p', 1, 'c', 1, sha256('c'), 1, now(), 'captured', now(), $7)",
            &[
                &id,
                &scope,
                &external_id,
                &revision,
                &engine_assigned,
                &postgres::types::Json(json!({"structure": structure})),
                &seq,
            ],
        )
        .unwrap();
    id
}

#[test]
fn the_migration_records_what_stored_events_already_say() {
    // A store as version 5 left it.
    let db = TestDb::create_at(5);
    let mut client = db.connect();
    client
        .batch_execute(
            "INSERT INTO core_memory.workspaces (workspace_id, id_key, created_at)
             VALUES ('w1', decode(repeat('07', 32), 'hex'), clock_timestamp());
             INSERT INTO core_memory.workspace_seq (workspace_id, last_seq) VALUES ('w1', 100);
             SELECT core_memory.enroll_scope('acme', 'w1');
             SELECT core_memory.enroll_scope('other', 'w1');",
        )
        .unwrap();
    let names = |of: &str| json!({"revision_of": {"external_id": of}});
    // Four rounds of one report, each naming the last.
    let v1 = stored(&mut client, 1, "acme", "qa-1", None, false, json!({}));
    let v2 = stored(&mut client, 2, "acme", "qa-2", None, false, names("qa-1"));
    let v3 = stored(&mut client, 3, "acme", "qa-3", None, false, names("qa-2"));
    let v4 = stored(&mut client, 4, "acme", "qa-4", None, false, names("qa-3"));
    // One that names a version already replaced, one that names what came
    // after it, and one that names another scope's object.
    stored(&mut client, 5, "acme", "qa-5", None, false, names("qa-1"));
    stored(&mut client, 6, "acme", "early", None, false, names("late"));
    stored(&mut client, 7, "acme", "late", None, false, json!({}));
    stored(&mut client, 8, "other", "theirs", None, false, json!({}));
    stored(&mut client, 9, "acme", "ours", None, false, names("theirs"));
    // An editable record and two edits of it.
    let r1 = stored(&mut client, 10, "acme", "opp", None, false, json!({}));
    let r2 = stored(
        &mut client,
        11,
        "acme",
        "opp",
        Some("cm-a"),
        true,
        json!({}),
    );
    let r3 = stored(
        &mut client,
        12,
        "acme",
        "opp",
        Some("cm-b"),
        true,
        json!({}),
    );
    // One whose earlier version was erased before the upgrade.
    let gone = stored(&mut client, 13, "acme", "gone", None, false, json!({}));
    stored(&mut client, 14, "acme", "after", None, false, names("gone"));
    client
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&gone],
        )
        .unwrap();
    let before: i64 = client
        .query_one("SELECT last_seq FROM core_memory.workspace_seq", &[])
        .unwrap()
        .get(0);

    db.migrate();

    let rows: Vec<(i64, Uuid, Uuid)> = client
        .query(
            "SELECT seq, event_id, revises FROM core_memory.revisions ORDER BY seq",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    // In the order the events were admitted, numbered from the counter as
    // it stood, so a reader that pages by seq meets them as new.
    assert_eq!(
        rows,
        [
            (before + 1, v2, v1),
            (before + 2, v3, v2),
            (before + 3, v4, v3),
            (before + 4, r2, r1),
            (before + 5, r3, r2),
        ]
    );
    let after: i64 = client
        .query_one("SELECT last_seq FROM core_memory.workspace_seq", &[])
        .unwrap()
        .get(0);
    assert_eq!(after, before + 5);
    // A second run of the migrations finds nothing to do.
    db.migrate();
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM core_memory.revisions", &[])
            .unwrap()
            .get::<_, i64>(0),
        5
    );
}
