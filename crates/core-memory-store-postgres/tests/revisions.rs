//! What a source revised: an event that names another as what it revises,
//! or an edit of an editable record, ends the version before it. No judge
//! is asked. The earlier version takes no place in an answer and is
//! answered by the version that replaced it, the versions of one object
//! are a chain, and erasing the newer one does not bring the older back.
#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

mod common;

use common::{World, crm, kind_of, tool_call};
use core_memory_contract::{
    AdmissionOutcome, BeadId, EventId, RecallAnswer, RecallFound, RecallVia, RecalledBead,
    SourceEvent,
};
use core_memory_core::store::{Change, Store};
use core_memory_core::{RecallQuery, ScopeGrants};
use core_memory_store_postgres::testing::{TestDb, unique_name};
use core_memory_store_postgres::{ConnectConfig, PostgresStore};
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
fn what_is_named_is_replaced_whichever_of_the_two_arrives_first() {
    let mut w = World::new();
    // What it names is not stored yet: nothing is replaced.
    let (second, _) = one(&mut w, &revising("b", 5, "The plan, second draft.", "a"));
    assert!(revisions(&w).is_empty());
    // It arrives, late. The source had already said what replaces it.
    let (first_draft, _) = one(&mut w, &first("a", 0, "The plan, first draft."));
    assert_eq!(revisions(&w), [(second.0, first_draft.0)]);
    let answer = w.store.recall(&ask("plan")).unwrap();
    assert_eq!(told(&answer), [("The plan, second draft.".into(), "match")]);

    // What is never stored replaces nothing and is replaced by nothing.
    one(&mut w, &revising("d", 10, "The menu, second draft.", "c"));
    assert_eq!(revisions(&w).len(), 1);
    let answer = w.store.recall(&ask("menu")).unwrap();
    assert!(answer.beads[0].current && !answer.beads[0].revised);
}

#[test]
fn only_what_is_named_in_its_own_scope_and_source_is_replaced() {
    let mut w = World::new();
    w.db.connect()
        .batch_execute("SELECT core_memory.enroll_scope('other', 'w1')")
        .unwrap();

    // The same name in another scope is another object, whichever comes
    // first.
    one(
        &mut w,
        &event("other", "c", 10, "The budget, first figure.", json!({})),
    );
    one(
        &mut w,
        &revising("d", 15, "The budget, second figure.", "c"),
    );
    one(
        &mut w,
        &event("other", "d", 16, "Their own second figure.", json!({})),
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
    w.db.connect()
        .batch_execute("SELECT core_memory.enroll_scope('other', 'w1')")
        .unwrap();
    let (a, _) = one(&mut w, &first("a", 0, "First."));
    let (b, _) = one(&mut w, &first("b", 5, "Second."));
    let (elsewhere, _) = one(&mut w, &event("other", "x", 6, "Elsewhere.", json!({})));
    let mut client = w.db.connect();
    let insert = "INSERT INTO core_memory.revisions
                      (workspace_id, seq, scope, event_id, revises, created_at)
                  VALUES ('w1', $1, 'acme', $2, $3, now())";
    // Nothing revises itself, and nothing of another scope is revised.
    assert!(client.execute(insert, &[&901_i64, &a.0, &a.0]).is_err());
    assert!(
        client
            .execute(insert, &[&902_i64, &b.0, &elsewhere.0])
            .is_err()
    );
    assert!(
        client
            .execute(insert, &[&903_i64, &elsewhere.0, &a.0])
            .is_err()
    );
    // Either of two events may have arrived first.
    client.execute(insert, &[&904_i64, &a.0, &b.0]).unwrap();
    // Replaced once.
    let (c, _) = one(&mut w, &first("c", 10, "Third."));
    assert!(client.execute(insert, &[&905_i64, &c.0, &b.0]).is_err());
    for change in [
        "UPDATE core_memory.revisions SET seq = 906",
        "DELETE FROM core_memory.revisions",
        "TRUNCATE core_memory.revisions",
    ] {
        assert!(client.batch_execute(change).is_err(), "{change}");
    }
    // Nor for an event that is gone.
    erase(&w, a);
    assert!(client.execute(insert, &[&907_i64, &c.0, &a.0]).is_err());
}

#[test]
fn a_record_edited_hundreds_of_times_takes_one_place_and_leaves_the_rest_to_others() {
    let mut w = World::new();
    // Ten other things that hold one word of the question.
    for n in 0..10 {
        one(
            &mut w,
            &first(&format!("note-{n}"), n, &format!("Note {n} on the stage.")),
        );
    }
    // One record, edited three hundred times. Every version but the last
    // holds both words of the question, so the replaced versions are the
    // three hundred best matches there are.
    for n in 0..299 {
        w.accept(&crm("opp-1", &format!("walrus stage {n}"), 100));
    }
    let (last, _) = w.accept(&crm("opp-1", "stage final", 100));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.revisions"), 299);

    let started = std::time::Instant::now();
    let answer = w.store.recall(&ask("walrus stage")).unwrap();
    let took = started.elapsed();
    // The record takes one place, with what it says now, and the other nine
    // go to the notes: the places its old versions gave up are filled from
    // further down. Read only as deep as the answer is long, this would be
    // one bead.
    assert_eq!(answer.beads.len(), 10);
    assert!(answer.beads.iter().all(|b| b.current));
    let of_the_record: Vec<&RecalledBead> = answer
        .beads
        .iter()
        .filter(|b| {
            b.event
                .as_ref()
                .is_some_and(|e| e.key.external_id == "opp-1")
        })
        .collect();
    assert_eq!(of_the_record.len(), 1);
    assert_eq!(
        of_the_record[0].event.as_ref().map(|e| e.event_id),
        Some(last),
        "the version in force"
    );
    assert!(matches!(of_the_record[0].via, RecallVia::Successor { .. }));
    assert_eq!(answer.beads[0].bead_id, of_the_record[0].bead_id);
    assert_eq!(
        answer
            .beads
            .iter()
            .filter(|b| text(b).starts_with("Note"))
            .count(),
        9
    );
    // Every chain is read once, so three hundred versions cost about what
    // three do.
    assert!(took.as_secs() < 10, "recall took {took:?}");

    // Asked for the ended ones too, they take the places, as any match
    // does, and the version in force stands after the first of them.
    let answer = w.store.recall(&ask_ended("walrus stage")).unwrap();
    assert_eq!(answer.beads.iter().filter(|b| !b.current).count(), 10);
    assert_eq!(answer.beads.len(), 11);
    assert!(answer.beads[1].current);

    // A smaller answer is the start of a larger one.
    let ids = |limit: u32| -> Vec<Uuid> {
        let mut query = ask("walrus stage");
        query.limit = limit;
        let mut store = w.db.store();
        store
            .recall(&query)
            .unwrap()
            .beads
            .iter()
            .map(|b| b.bead_id.0)
            .collect()
    };
    let (five, eight) = (ids(5), ids(8));
    assert_eq!(five.len(), 5);
    assert_eq!(eight.len(), 8);
    assert_eq!(eight[..5], five[..]);
}

/// Every order in which four things can arrive.
fn orders() -> Vec<[usize; 4]> {
    let mut all = Vec::new();
    for a in 0..4 {
        for b in 0..4 {
            for c in 0..4 {
                for d in 0..4 {
                    let order = [a, b, c, d];
                    let mut seen = order;
                    seen.sort_unstable();
                    if seen == [0, 1, 2, 3] {
                        all.push(order);
                    }
                }
            }
        }
    }
    assert_eq!(all.len(), 24);
    all
}

/// The events among `ids` that nothing has replaced.
fn in_force(w: &World, ids: &[EventId]) -> Vec<Uuid> {
    let ids: Vec<Uuid> = ids.iter().map(|e| e.0).collect();
    w.db.connect()
        .query(
            "SELECT e.event_id FROM core_memory.events AS e
              WHERE e.event_id = ANY ($1)
                AND NOT EXISTS (SELECT 1 FROM core_memory.revisions AS r
                                 WHERE r.revises = e.event_id)",
            &[&ids],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

#[test]
fn the_same_versions_in_any_order_of_arrival_leave_the_last_one_in_force() {
    let mut w = World::new();
    for (n, order) in orders().into_iter().enumerate() {
        // Four rounds of one report, each its own object naming the last.
        let chained = [
            first(&format!("c{n}-1"), 0, "Chained, round one."),
            revising(
                &format!("c{n}-2"),
                5,
                "Chained, round two.",
                &format!("c{n}-1"),
            ),
            revising(
                &format!("c{n}-3"),
                10,
                "Chained, round three.",
                &format!("c{n}-2"),
            ),
            revising(
                &format!("c{n}-4"),
                15,
                "Chained, round four.",
                &format!("c{n}-3"),
            ),
        ];
        // Four revisions of one object. The source numbers them, and every
        // one after the first names the object.
        let numbered: Vec<SourceEvent> = (0..4)
            .map(|v: u32| {
                let mut e = event(
                    "acme",
                    &format!("n{n}"),
                    v * 5,
                    &format!("Numbered, round {}.", v + 1),
                    if v == 0 {
                        json!({})
                    } else {
                        json!({"revision_of": {"external_id": format!("n{n}")}})
                    },
                );
                e.revision = Some(format!("r{v}"));
                e
            })
            .collect();
        // Four states of one editable record, each dated by its source.
        let record: Vec<SourceEvent> = (0..4)
            .map(|v: u32| {
                let mut e = crm(&format!("opp-{n}"), &format!("stage_{v}"), 100);
                e.occurred_at = serde_json::from_value(json!({
                    "at": format!("2026-10-26T12:{:02}:00Z", v * 5),
                    "precision": "second"
                }))
                .unwrap();
                e
            })
            .collect();

        for (shape, versions) in [
            ("chained", &chained[..]),
            ("numbered", &numbered[..]),
            ("record", &record[..]),
        ] {
            let mut ids = [EventId(Uuid::nil()); 4];
            for at in order {
                ids[at] = w.accept(&versions[at]).0;
            }
            assert_eq!(
                in_force(&w, &ids),
                [ids[3].0],
                "{shape}, arriving in the order {order:?}"
            );
        }
    }
    // Nothing is replaced twice, and nothing replaces itself.
    assert_eq!(
        w.count("SELECT count(*) - count(DISTINCT revises) FROM core_memory.revisions"),
        0
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.revisions"),
        24 * 3 * 3
    );
}

#[test]
fn an_older_state_of_a_record_that_arrives_late_does_not_end_the_newer_one() {
    let mut w = World::new();
    let state = |stage: &str, minute: u32| {
        let mut e = crm("opp-1", stage, 100);
        e.occurred_at = serde_json::from_value(json!({
            "at": format!("2026-10-26T12:{minute:02}:00Z"),
            "precision": "second"
        }))
        .unwrap();
        e
    };
    // A change feed delivers the newest state first and an older one after.
    let (won, _) = w.accept(&state("closed_won", 30));
    let (late, _) = w.accept(&state("negotiating", 10));
    assert_eq!(revisions(&w), [(won.0, late.0)]);
    let answer = w.store.recall(&ask("negotiating")).unwrap();
    assert_eq!(answer.beads.len(), 1);
    assert!(text(&answer.beads[0]).contains("closed_won"));

    // One that falls between two already stored is replaced by the next.
    let (middle, _) = w.accept(&state("proposal", 20));
    assert_eq!(
        revisions(&w),
        [(won.0, late.0), (won.0, middle.0)],
        "the newest replaces it; what it would have replaced is replaced already"
    );
    // And a newer one still replaces what was in force.
    let (reopened, _) = w.accept(&state("reopened", 40));
    assert_eq!(in_force(&w, &[won, late, middle, reopened]), [reopened.0]);
}

#[test]
fn events_that_name_each_other_in_a_ring_do_not_all_end() {
    let mut w = World::new();
    // Two that name each other: the first stored stays.
    let (a, _) = one(
        &mut w,
        &revising("a", 0, "A, which says it revises B.", "b"),
    );
    let (b, _) = one(
        &mut w,
        &revising("b", 5, "B, which says it revises A.", "a"),
    );
    assert_eq!(revisions(&w), [(a.0, b.0)]);
    // Three in a ring: one stays in force.
    let (p, _) = one(&mut w, &revising("p", 10, "P revises Q.", "q"));
    let (q, _) = one(&mut w, &revising("q", 15, "Q revises R.", "r"));
    let (r, _) = one(&mut w, &revising("r", 20, "R revises P.", "p"));
    assert_eq!(in_force(&w, &[p, q, r]), [p.0]);
    // An event that names itself replaces nothing.
    one(&mut w, &revising("self", 25, "Names itself.", "self"));
    assert_eq!(revisions(&w).len(), 3);
    // A recall that meets a ring still ends.
    let answer = w.store.recall(&ask("revises")).unwrap();
    assert_eq!(answer.beads.len(), 2);
    assert!(answer.beads.iter().all(|b| b.current));
}

#[test]
fn a_version_that_never_arrived_breaks_a_chain_of_objects_but_not_one_object() {
    let mut w = World::new();
    // Each version its own object, naming the one before. The second never
    // arrives, so nothing says the first was replaced.
    let (c1, _) = one(&mut w, &first("c-1", 0, "Chained, round one."));
    let (c3, _) = one(&mut w, &revising("c-3", 10, "Chained, round three.", "c-2"));
    assert_eq!(in_force(&w, &[c1, c3]).len(), 2);

    // One object with a revision for each version, each naming the object.
    // The second never arrives, and the third still replaces the first.
    let version = |revision: &str, minutes: u32, text: &str| {
        let mut e = event(
            "acme",
            "report",
            minutes,
            text,
            json!({"revision_of": {"external_id": "report"}}),
        );
        e.revision = Some(revision.into());
        e
    };
    let (r1, _) = one(&mut w, &version("1", 0, "Report, round one."));
    let (r3, _) = one(&mut w, &version("3", 10, "Report, round three."));
    assert_eq!(in_force(&w, &[r1, r3]), [r3.0]);
}

#[test]
fn a_later_revision_that_says_nothing_is_not_replaced_by_an_earlier_one_that_names_the_object() {
    let mut w = World::new();
    let version = |revision: &str, minutes: u32, names: bool| {
        let mut e = event(
            "acme",
            "policy",
            minutes,
            &format!("Policy, revision {revision}."),
            if names {
                json!({"revision_of": {"external_id": "policy"}})
            } else {
                json!({})
            },
        );
        e.revision = Some(revision.into());
        e
    };
    let (r1, _) = one(&mut w, &version("1", 0, false));
    let (r2, _) = one(&mut w, &version("2", 5, true));
    // The third does not say it revises anything. The second, which named
    // the object, replaces what came before it and not what came after.
    let (r3, _) = one(&mut w, &version("3", 10, false));
    assert_eq!(revisions(&w), [(r2.0, r1.0)]);
    let mut current = in_force(&w, &[r1, r2, r3]);
    current.sort();
    let mut expected = [r2.0, r3.0];
    expected.sort();
    assert_eq!(current, expected);
    // Named by its revision, a later one is replaced: the source said which.
    let (fix, _) = one(
        &mut w,
        &event(
            "acme",
            "policy-fix",
            1,
            "Revision 3 was sent in error.",
            json!({"revision_of": {"external_id": "policy", "revision": "3"}}),
        ),
    );
    assert_eq!(revisions(&w), [(r2.0, r1.0), (fix.0, r3.0)]);
}

#[test]
fn an_edit_that_also_names_another_object_replaces_both() {
    let mut w = World::new();
    let (note_event, _) = one(&mut w, &first("note", 0, "A note the record now covers."));
    let (opened, _) = w.accept(&crm("opp-1", "open", 100));
    let mut edit = crm("opp-1", "closed_won", 100);
    edit.structure.revision_of = Some(core_memory_contract::ObjectRef {
        source_ns: Some("floor".into()),
        external_id: "note".into(),
        revision: None,
    });
    let (won, _) = w.accept(&edit);
    let mut rows = revisions(&w);
    rows.sort();
    let mut expected = [(won.0, note_event.0), (won.0, opened.0)];
    expected.sort();
    assert_eq!(rows, expected);
}

#[test]
fn a_tool_call_is_replaced_whole_and_stands_in_whole() {
    let mut w = World::new();
    let (first_call, _) = w.accept(&tool_call(
        "call-1",
        "search",
        json!({"q": "walrus"}),
        "nothing found",
        None,
    ));
    let mut again = tool_call(
        "call-2",
        "search",
        json!({"q": "otters"}),
        "three pages",
        None,
    );
    again.structure.revision_of = Some(core_memory_contract::ObjectRef {
        source_ns: None,
        external_id: "call-1".into(),
        revision: None,
    });
    let (second_call, _) = w.accept(&again);
    assert_eq!(revisions(&w), [(second_call.0, first_call.0)]);
    // A tool call is one bead, with its event's ID.
    let answer = w.store.recall(&ask("walrus")).unwrap();
    assert_eq!(answer.beads.len(), 1);
    assert_eq!(answer.beads[0].bead_id, BeadId(second_call.0));
    assert_eq!(
        answer.beads[0].via,
        RecallVia::Successor {
            of: BeadId(first_call.0)
        }
    );
    // A message that replaces a tool call stands in with its first chunk.
    let (note_event, note_bead) = one(&mut w, &revising("n", 30, "Searched by hand.", "call-2"));
    let mut by_hand = revising("n", 30, "Searched by hand.", "call-2");
    by_hand.structure.revision_of.as_mut().unwrap().source_ns = Some("agent/session-1".into());
    by_hand.external_id = "n2".into();
    let (named, named_bead) = one(&mut w, &by_hand);
    // The first named its own source, where no such call is.
    assert!(
        revisions(&w)
            .iter()
            .all(|(later, _)| *later != note_event.0)
    );
    assert!(revisions(&w).contains(&(named.0, second_call.0)));
    let answer = w.store.recall(&ask("walrus")).unwrap();
    assert_eq!(answer.beads.len(), 1);
    assert_eq!(answer.beads[0].bead_id, named_bead);
    let _ = note_bead;
}

#[test]
fn two_revisions_of_one_event_admitted_at_once_replace_it_once() {
    let mut w = World::new();
    let (original, _) = one(&mut w, &first("doc", 0, "The original."));
    let versions = [
        revising("doc-a", 5, "One revision.", "doc"),
        revising("doc-b", 6, "Another revision.", "doc"),
    ];
    let (db, engine) = (&w.db, &w.engine);
    let outcomes: Vec<AdmissionOutcome> = std::thread::scope(|s| {
        let running: Vec<_> = versions
            .iter()
            .map(|event| {
                s.spawn(move || {
                    let mut store = db.store();
                    engine.admit(&mut store, &ScopeGrants::All, event).unwrap()
                })
            })
            .collect();
        running.into_iter().map(|r| r.join().unwrap()).collect()
    });
    assert!(
        outcomes
            .iter()
            .all(|o| matches!(o, AdmissionOutcome::Accepted { .. })),
        "{outcomes:?}"
    );
    // Both are stored. One of them replaced the original, and both stand.
    let rows = revisions(&w);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, original.0);
    let answer = w.store.recall(&ask("revision")).unwrap();
    assert_eq!(answer.beads.len(), 2);
    assert!(answer.beads.iter().all(|b| b.current));
}

/// Everything a host can see of the tables, views and functions of
/// `core_memory` named in `names`: columns, rules, rights and definitions.
fn fingerprint(client: &mut postgres::Client, names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (what, sql) in [
        (
            "column",
            "SELECT c.relname || '.' || a.attname || ' ' ||
                    pg_catalog.format_type(a.atttypid, a.atttypmod) || ' ' || a.attnotnull::text
                    || ' ' || coalesce(a.attstattarget::text, 'default')
               FROM pg_catalog.pg_attribute AS a
               JOIN pg_catalog.pg_class AS c ON c.oid = a.attrelid
              WHERE c.relnamespace = 'core_memory'::regnamespace AND a.attnum > 0
                AND NOT a.attisdropped AND c.relkind IN ('r', 'v') AND c.relname = ANY ($1)",
        ),
        (
            "relation",
            "SELECT c.relname || ' ' || c.relkind::text || ' ' || c.relrowsecurity::text || ' '
                    || coalesce(c.reloptions::text, '') || ' ' || coalesce(c.relacl::text, '')
                    || ' ' || CASE WHEN c.relkind = 'v'
                                   THEN pg_catalog.pg_get_viewdef(c.oid) ELSE '' END
               FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace
                AND c.relkind IN ('r', 'v') AND c.relname = ANY ($1)",
        ),
        (
            "constraint",
            "SELECT c.relname || ' ' || k.conname || ' ' || pg_catalog.pg_get_constraintdef(k.oid)
               FROM pg_catalog.pg_constraint AS k
               JOIN pg_catalog.pg_class AS c ON c.oid = k.conrelid
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relname = ANY ($1)",
        ),
        (
            "trigger",
            "SELECT c.relname || ' ' || pg_catalog.pg_get_triggerdef(t.oid)
               FROM pg_catalog.pg_trigger AS t
               JOIN pg_catalog.pg_class AS c ON c.oid = t.tgrelid
              WHERE c.relnamespace = 'core_memory'::regnamespace AND NOT t.tgisinternal
                AND c.relname = ANY ($1)",
        ),
        (
            "policy",
            "SELECT p.tablename || ' ' || p.policyname || ' ' || p.roles::text || ' ' || p.cmd
                    || ' ' || coalesce(p.qual, '') || ' ' || coalesce(p.with_check, '')
               FROM pg_catalog.pg_policies AS p
              WHERE p.schemaname = 'core_memory' AND p.tablename = ANY ($1)",
        ),
        (
            "function",
            "SELECT p.proname || ' ' || pg_catalog.pg_get_functiondef(p.oid) || ' '
                    || coalesce(p.proacl::text, '')
               FROM pg_catalog.pg_proc AS p
              WHERE p.pronamespace = 'core_memory'::regnamespace AND p.proname = ANY ($1)",
        ),
    ] {
        for row in client.query(sql, &[&names]).unwrap() {
            out.push(format!("{what} {}", row.get::<_, String>(0)));
        }
    }
    out.sort();
    out
}

#[test]
fn the_migration_changes_nothing_that_was_there_before_it() {
    let db = TestDb::create_at(5);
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
    assert!(names.contains(&"bead_state".to_string()));
    let before = fingerprint(&mut client, &names);
    assert!(before.len() > 200, "{}", before.len());

    db.migrate();

    // Every table, view and function a host could already read or call is
    // as it was: its columns, its rules, its rights, its definition. What
    // version 6 adds is beside them.
    assert_eq!(fingerprint(&mut client, &names), before);
    let added: Vec<String> = client
        .query(
            "SELECT c.relname::text FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relkind IN ('r', 'v')
                AND NOT c.relname = ANY ($1)
              ORDER BY 1",
            &[&names],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(added, ["revised_beads", "revisions"]);
    // One index is added to a table that was there, and nothing else.
    let indexes: Vec<String> = client
        .query(
            "SELECT indexname::text FROM pg_catalog.pg_indexes
              WHERE schemaname = 'core_memory' AND tablename = 'events' ORDER BY 1",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert!(
        indexes.contains(&"events_revision_of_idx".to_string()),
        "{indexes:?}"
    );
}

/// An event row as an engine before this version stored it, dated `hour`
/// hours into a day. Only what the migration reads matters: the key, the
/// order, the time and what the source said.
#[allow(clippy::too_many_arguments)]
fn stored(
    client: &mut postgres::Client,
    seq: i64,
    hour: i32,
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
                     'p', 1, 'c', 1, sha256('c'), 1,
                     '2026-10-01T00:00:00Z'::timestamptz + make_interval(hours => $8),
                     'source', now(), $7)",
            &[
                &id,
                &scope,
                &external_id,
                &revision,
                &engine_assigned,
                &postgres::types::Json(json!({"structure": structure})),
                &seq,
                &hour,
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
    let c = &mut client;
    // Four rounds of one report, each naming the last.
    let v1 = stored(c, 1, 1, "acme", "qa-1", None, false, json!({}));
    let v2 = stored(c, 2, 2, "acme", "qa-2", None, false, names("qa-1"));
    let v3 = stored(c, 3, 3, "acme", "qa-3", None, false, names("qa-2"));
    let v4 = stored(c, 4, 4, "acme", "qa-4", None, false, names("qa-3"));
    // One that names a version already replaced.
    stored(c, 5, 5, "acme", "qa-5", None, false, names("qa-1"));
    // One that arrived before what it names.
    let early = stored(c, 6, 7, "acme", "early", None, false, names("late"));
    let late = stored(c, 7, 6, "acme", "late", None, false, json!({}));
    // One that names another scope's object.
    stored(c, 8, 8, "other", "theirs", None, false, json!({}));
    stored(c, 9, 9, "acme", "ours", None, false, names("theirs"));
    // An editable record and two edits of it.
    let r1 = stored(c, 10, 10, "acme", "opp", None, false, json!({}));
    let r2 = stored(c, 11, 11, "acme", "opp", Some("cm-a"), true, json!({}));
    let r3 = stored(c, 12, 12, "acme", "opp", Some("cm-b"), true, json!({}));
    // One whose earlier version was erased before the upgrade.
    let gone = stored(c, 13, 13, "acme", "gone", None, false, json!({}));
    stored(c, 14, 14, "acme", "after", None, false, names("gone"));
    // An editable record whose older state arrived after its newer one.
    let newer = stored(c, 15, 20, "acme", "cdc", None, false, json!({}));
    let older = stored(c, 16, 19, "acme", "cdc", Some("cm-c"), true, json!({}));
    // Two revisions of one object that both name it: the later in time
    // replaces the earlier, though it arrived first.
    let plain = stored(c, 17, 21, "acme", "doc", Some("1"), false, json!({}));
    let third = stored(c, 18, 23, "acme", "doc", Some("3"), false, names("doc"));
    let second = stored(c, 19, 22, "acme", "doc", Some("2"), false, names("doc"));
    // Two that name each other: one of them stays.
    let ring_a = stored(c, 20, 24, "acme", "ring-a", None, false, names("ring-b"));
    let ring_b = stored(c, 21, 25, "acme", "ring-b", None, false, names("ring-a"));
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
    // Numbered from the counter as it stood, so a reader that pages by seq
    // meets them as new: the editable records first, then what each event
    // names, in the order the events were admitted.
    let expected = [
        (r2, r1),
        (r3, r2),
        (newer, older),
        (v2, v1),
        (v3, v2),
        (v4, v3),
        (early, late),
        (third, plain),
        (third, second),
        (ring_a, ring_b),
    ];
    let numbered: Vec<(i64, Uuid, Uuid)> = expected
        .iter()
        .zip(1..)
        .map(|((later, earlier), n)| (before + n, *later, *earlier))
        .collect();
    assert_eq!(rows, numbered);
    let after: i64 = client
        .query_one("SELECT last_seq FROM core_memory.workspace_seq", &[])
        .unwrap()
        .get(0);
    // One step of the counter for the workspace, for all of them.
    assert_eq!(after, before + expected.len() as i64);
    // Nothing of the migration's own is left behind.
    assert_eq!(
        client
            .query_one(
                "SELECT count(*) FROM pg_class WHERE relname = 'cm_revisions_found'",
                &[]
            )
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    let _ = ring_b;
    // A second run of the migrations finds nothing to do.
    db.migrate();
    assert_eq!(
        client
            .query_one("SELECT count(*) FROM core_memory.revisions", &[])
            .unwrap()
            .get::<_, i64>(0),
        expected.len() as i64
    );
}

#[test]
fn a_database_owner_that_is_no_superuser_migrates_a_store_that_holds_revisions() {
    // Any migrated database in the cluster means the engine's roles exist.
    let _existing = TestDb::create();
    let db = TestDb::create_empty();
    let role = unique_name("cm_t_owner");
    let mut admin = db.connect();
    let name: String = admin
        .query_one("SELECT quote_ident(current_database())", &[])
        .unwrap()
        .get(0);
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'synthetic';
             ALTER DATABASE {name} OWNER TO {role};"
        ))
        .unwrap();
    let (scheme, rest) = db.url.split_once("://").unwrap();
    let (_, host) = rest.split_once('@').unwrap();
    let url = format!("{scheme}://{role}:synthetic@{host}");
    {
        // The owner builds the store as version 5 left it, and fills it.
        let mut owner = postgres::Client::connect(&url, postgres::NoTls).unwrap();
        core_memory_store_postgres::testing::migrate_to(&mut owner, 5);
        owner
            .batch_execute(
                "RESET ALL;
                 INSERT INTO core_memory.workspaces (workspace_id, id_key, created_at)
                 VALUES ('w1', decode(repeat('07', 32), 'hex'), clock_timestamp());
                 INSERT INTO core_memory.workspace_seq (workspace_id, last_seq)
                 VALUES ('w1', 10);
                 SELECT core_memory.enroll_scope('acme', 'w1');",
            )
            .unwrap();
        let names = |of: &str| json!({"revision_of": {"external_id": of}});
        let v1 = stored(&mut owner, 1, 1, "acme", "qa-1", None, false, json!({}));
        let v2 = stored(&mut owner, 2, 2, "acme", "qa-2", None, false, names("qa-1"));
        let r1 = stored(&mut owner, 3, 3, "acme", "opp", None, false, json!({}));
        let r2 = stored(
            &mut owner,
            4,
            4,
            "acme",
            "opp",
            Some("cm-a"),
            true,
            json!({}),
        );
        drop(owner);

        // The same role upgrades it. It owns the tables, and nothing more.
        let mut store = PostgresStore::new(&ConnectConfig::new(url.clone())).unwrap();
        let report = store.migrate().unwrap();
        assert_eq!((report.from, report.to), (5, 6));
        let rows: Vec<(i64, Uuid, Uuid)> = admin
            .query(
                "SELECT seq, event_id, revises FROM core_memory.revisions ORDER BY seq",
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
        assert_eq!(rows, [(11, r2, r1), (12, v2, v1)]);
    }
    // Hand the database back so the role can be dropped.
    admin
        .batch_execute(&format!(
            "REASSIGN OWNED BY {role} TO CURRENT_USER; DROP OWNED BY {role}; DROP ROLE {role};"
        ))
        .unwrap();
}
