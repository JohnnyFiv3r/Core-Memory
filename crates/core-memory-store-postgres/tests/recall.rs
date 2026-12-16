//! Recall against PostgreSQL: words find the chunks that hold them, what a
//! judge ended comes with what ended it, disputes and arrows come with
//! the beads, and nothing is returned of a scope the caller did not name or
//! of a message that was erased.

#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

mod common;

use common::{CONFIG, World, tool_call};
use std::collections::{BTreeMap, BTreeSet};

use core_memory_contract::{
    BeadId, BeadKind, ChunkId, RecallAnswer, RecallFound, RecallVia, RecallWords, RecalledBead,
    SourceEvent,
};
use core_memory_core::model::{FnTransport, ModelRequest, ModelResponse, TransportError, Usage};
use core_memory_core::store::Store;
use core_memory_core::{JudgeRound, RecallQuery, ScopeGrants, Sources};
use core_memory_store_postgres::testing::unique_name;
use core_memory_store_postgres::{ConnectConfig, PostgresStore};
use serde_json::{Value, json};
use uuid::Uuid;

const DESTINATION: &str = "judge.test:8080";

fn judge_config() -> String {
    format!(
        r#"{CONFIG}
[[profile]]
id = "big.notes"
rev = 1
source_type = "document"
content = "text"
max_event_bytes = 2000000
chunker = {{ id = "text.structural", rev = 1, max = 1000000 }}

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
    )
}

/// A world with a judge whose destination scopes `acme` and `other`, both
/// of workspace `w1`, have granted.
fn world() -> World {
    let w = World::with_config(&judge_config());
    w.db.connect()
        .batch_execute(&format!(
            "SELECT core_memory.enroll_scope('other', 'w1');
             SELECT core_memory.grant_destination('acme', '{DESTINATION}');
             SELECT core_memory.grant_destination('other', '{DESTINATION}');"
        ))
        .unwrap();
    w
}

/// A message written `minutes` after noon.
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
        let new: Vec<&Value> = memories
            .iter()
            .filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with('N')))
            .collect();
        let all: Vec<&Value> = memories.iter().collect();
        let handle = |part: &str| {
            all.iter()
                .find(|m| m["text"].as_str().is_some_and(|t| t.contains(part)))
                .map(|m| m["id"].clone())
        };
        let entries: Vec<Value> = new
            .iter()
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
            usage: Usage {
                input_tokens: 500,
                output_tokens: 40,
                ..Usage::default()
            },
        })
    });
    while let JudgeRound::Handled(_) = w.engine.judge_once(&mut w.store, &transport).unwrap() {}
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
        sources: Sources::All,
        meaning: core_memory_core::MeaningLeg::Without(
            core_memory_contract::RecallMeaning::NotAsked,
        ),
    }
}

/// The same, with every word required and the query read as a web search
/// reads it.
fn ask_all(query: &str) -> RecallQuery {
    RecallQuery {
        matching: core_memory_contract::RecallMatch::All,
        ..ask(query)
    }
}

/// A search by the words of every scope, as deep as `depth`.
fn seek(query: &str, depth: u32) -> core_memory_core::SearchQuery {
    core_memory_core::SearchQuery {
        query: query.into(),
        matching: core_memory_contract::RecallMatch::Any,
        scopes: ScopeGrants::All,
        depth,
        search: core_memory_core::Search::Words,
        chunks: None,
        sources: Sources::All,
        meaning: core_memory_core::MeaningLeg::Without(
            core_memory_contract::RecallMeaning::NotAsked,
        ),
    }
}

/// The same search, of `chunks` alone.
fn seek_in(query: &str, depth: u32, chunks: &[ChunkId]) -> core_memory_core::SearchQuery {
    core_memory_core::SearchQuery {
        chunks: Some(chunks.to_vec()),
        ..seek(query, depth)
    }
}

/// The source that keeps an assistant's own notes, in these tests.
const NOTES: &str = "claude-code/memory";

/// The same event, as the source `source` sent it.
fn from(source: &str, mut event: SourceEvent) -> SourceEvent {
    event.source_ns = source.into();
    event
}

/// The sources `names`, as a request's list of them is kept.
fn named(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

/// The same search, of what `sources` allows alone.
fn seek_of(query: &str, depth: u32, sources: Sources) -> core_memory_core::SearchQuery {
    core_memory_core::SearchQuery {
        sources,
        ..seek(query, depth)
    }
}

fn only(scopes: &[&str]) -> ScopeGrants {
    ScopeGrants::Only(scopes.iter().map(|s| (*s).to_string()).collect())
}

fn text(bead: &RecalledBead) -> String {
    bead.chunks.iter().map(|c| c.text.as_str()).collect()
}

/// The answer's beads as their text, with how each came into it.
fn told(answer: &RecallAnswer) -> Vec<(String, String)> {
    answer
        .beads
        .iter()
        .map(|b| {
            let via = match &b.via {
                RecallVia::Match { .. } => "match".to_string(),
                RecallVia::Successor { .. } => "successor".to_string(),
                RecallVia::Linked { steps } => format!("linked {steps}"),
            };
            (text(b), via)
        })
        .collect()
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.to_string(), b.to_string())
}

fn find<'a>(answer: &'a RecallAnswer, part: &str) -> &'a RecalledBead {
    answer
        .beads
        .iter()
        .find(|b| text(b).contains(part))
        .unwrap_or_else(|| panic!("no bead holds `{part}`"))
}

#[test]
fn words_find_the_chunks_that_hold_them_best_first() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "The export still takes three hours."));
    let early = bead(
        &mut w,
        &said(
            "3",
            9,
            "Launching early means launching without the export.",
        ),
    );
    bead(
        &mut w,
        &said_in("other", "4", 10, "Another team's launch plan."),
    );

    // Words are compared as stems, and asked for all of them, the chunk
    // that holds a word more often comes first. Every scope is searched
    // when none is named.
    let answer = w.store.recall(&ask_all("launches")).unwrap();
    assert_eq!(answer.found, RecallFound::Matched);
    assert_eq!(answer.beads.len(), 3);
    assert_eq!(answer.beads[0].bead_id, early);
    let first = &answer.beads[0];
    assert_eq!(first.kind, BeadKind::Chunk);
    assert_eq!(
        text(first),
        "Launching early means launching without the export."
    );
    let event = first.event.as_ref().unwrap();
    assert_eq!(
        (
            event.key.scope.as_str(),
            event.key.source_ns.as_str(),
            event.key.external_id.as_str()
        ),
        ("acme", "slack/T01", "3")
    );
    assert!(first.current && !first.disputed && !first.text_omitted);
    assert!(answer.arrows.is_empty());

    // Named scopes narrow the search, and limit the answer.
    let mut narrowed = ask_all("launch");
    narrowed.scopes = only(&["acme"]);
    let answer = w.store.recall(&narrowed).unwrap();
    let ids: Vec<BeadId> = answer.beads.iter().map(|b| b.bead_id).collect();
    assert_eq!(ids, [early, thursday]);
    narrowed.limit = 1;
    assert_eq!(w.store.recall(&narrowed).unwrap().beads.len(), 1);

    // Asked for all the words, each is required, a quoted phrase must
    // stand together, and a word after `-` leaves out what holds it.
    let ids = |w: &mut World, query: &str| -> Vec<BeadId> {
        let answer = w.store.recall(&ask_all(query)).unwrap();
        answer.beads.iter().map(|b| b.bead_id).collect()
    };
    assert_eq!(ids(&mut w, "launch export"), [early]);
    assert_eq!(ids(&mut w, "launch -export -plan"), [thursday]);
    let plan = w.store.recall(&ask_all("\"launch plan\"")).unwrap();
    assert_eq!(told(&plan), [pair("Another team's launch plan.", "match")]);
    assert!(ids(&mut w, "\"plan launch\"").is_empty());

    // Nothing found, and nothing that could be searched for, are told
    // apart, however the words match.
    for asked in [ask as fn(&str) -> RecallQuery, ask_all] {
        let none = w.store.recall(&asked("zeppelin")).unwrap();
        assert_eq!(
            (none.found, none.words),
            (RecallFound::NoMatch, RecallWords::Used)
        );
        let common = w.store.recall(&asked("the and of")).unwrap();
        assert_eq!(
            (common.found, common.words),
            (RecallFound::NoTerms, RecallWords::NoTerms)
        );
        assert!(common.beads.is_empty());
    }
    // Words to leave out alone name nothing to look for: the index could
    // not answer, and every chunk would be read.
    for nothing_to_find in ["-export", "launch or -export", "\"\" -the"] {
        assert_eq!(
            w.store.recall(&ask_all(nothing_to_find)).unwrap().found,
            RecallFound::NoTerms,
            "{nothing_to_find}"
        );
    }
}

#[test]
fn any_word_matches_and_rarer_words_count_for_more() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let hours = bead(&mut w, &said("2", 5, "The export still takes three hours."));
    let early = bead(
        &mut w,
        &said(
            "3",
            9,
            "Launching early means launching without the export.",
        ),
    );
    let plan = bead(
        &mut w,
        &said_in("other", "4", 10, "Another team's launch plan."),
    );
    let ids = |w: &mut World, query: &str| -> Vec<BeadId> {
        let answer = w.store.recall(&ask(query)).unwrap();
        assert_eq!(answer.words, RecallWords::Used);
        answer.beads.iter().map(|b| b.bead_id).collect()
    };

    // Four chunks hold one of the two words. The one that holds both comes
    // first. Two chunks hold `export` and three hold `launch`, so the
    // rarer word, `export`, counts for more. The two that hold `launch`
    // alone have one rank, and the newer comes first.
    assert_eq!(ids(&mut w, "launch export"), [early, hours, plan, thursday]);
    // Chunks that hold the one word asked for come newest first, however
    // often each holds it.
    assert_eq!(ids(&mut w, "launches"), [plan, early, thursday]);

    // A question is asked as it would be said. Its common words are
    // ignored, and `or`, `-` and quotation marks are not operators. No
    // chunk holds all of its words. Every chunk that holds one is found,
    // and the one that holds the rarest of them, `Thursday`, comes first.
    let asked = "Is the launch on Thursday, or \"later\" - and what about the -export?";
    assert_eq!(ids(&mut w, asked), [thursday, early, hours, plan]);
    // Asked for all the words, no chunk answers.
    let strict = w.store.recall(&ask_all("launch Thursday export")).unwrap();
    assert_eq!(strict.found, RecallFound::NoMatch);
    assert_eq!(ids(&mut w, "launch Thursday export").len(), 4);

    // A match's rank is higher the more it holds, and orders the answer.
    let answer = w.store.recall(&ask("launch export")).unwrap();
    let ranks: Vec<f32> = answer
        .beads
        .iter()
        .map(|bead| match bead.via {
            RecallVia::Match { rank, by, .. } => {
                assert_eq!(by, core_memory_contract::MatchedBy::Words);
                rank
            }
            _ => panic!("not a match"),
        })
        .collect();
    assert!(ranks[0] > ranks[1] && ranks[1] > ranks[2] && ranks[2] == ranks[3]);

    // Scopes narrow what is counted as well as what is found: among the
    // chunks of `acme` alone, `launch` and `export` are held by two each,
    // and the chunk with both still comes first.
    let mut narrowed = ask("launch export");
    narrowed.scopes = only(&["acme"]);
    let answer = w.store.recall(&narrowed).unwrap();
    let found: Vec<BeadId> = answer.beads.iter().map(|b| b.bead_id).collect();
    assert_eq!(found, [early, hours, thursday]);
    narrowed.limit = 1;
    assert_eq!(w.store.recall(&narrowed).unwrap().beads.len(), 1);
}

#[test]
fn a_search_gives_ids_deeper_than_a_recall_reads_and_says_how_many_matched() {
    let mut w = world();
    // More statements about the launch than one recall may return.
    let mut launches: Vec<BeadId> = (0..60)
        .map(|n| {
            bead(
                &mut w,
                &said(&format!("l{n}"), n, &format!("Launch note {n}.")),
            )
        })
        .collect();
    bead(
        &mut w,
        &said("x", 70, "The export still takes three hours."),
    );
    let both = bead(
        &mut w,
        &said(
            "b",
            71,
            "Launching early means launching without the export.",
        ),
    );
    let elsewhere = bead(&mut w, &said_in("other", "o", 72, "Another team's launch."));

    // Sixty-two beads hold the word. A search returns as many as it is
    // asked for, best first, and says how many there were. Beads that hold
    // the same words come newest first.
    let answer = w.store.search(&seek("launch", 55)).unwrap();
    assert_eq!(
        (answer.found, answer.words, answer.matched),
        (RecallFound::Matched, RecallWords::Used, Some(62))
    );
    assert_eq!(answer.hits.len(), 55);
    launches.reverse();
    let expected: Vec<BeadId> = [elsewhere, both]
        .into_iter()
        .chain(launches.iter().copied())
        .take(55)
        .collect();
    let found: Vec<BeadId> = answer.hits.iter().map(|hit| hit.bead_id).collect();
    assert_eq!(found, expected);
    assert!(
        answer
            .hits
            .iter()
            .all(|hit| hit.by == core_memory_contract::MatchedBy::Words && hit.distance.is_none())
    );
    // Asked for all of them, it returns all of them.
    assert_eq!(
        w.store.search(&seek("launch", 2000)).unwrap().hits.len(),
        62
    );

    // It is the search a recall makes: the same beads, in the same order,
    // with the same ranks.
    let mut recalled = ask("launch export");
    recalled.follow = 0;
    let recall = w.store.recall(&recalled).unwrap();
    let search = w.store.search(&seek("launch export", 10)).unwrap();
    let from_recall: Vec<(BeadId, f32)> = recall
        .beads
        .iter()
        .map(|bead| match bead.via {
            RecallVia::Match { rank, .. } => (bead.bead_id, rank),
            _ => panic!("not a match"),
        })
        .collect();
    let from_search: Vec<(BeadId, f32)> = search
        .hits
        .iter()
        .map(|hit| (hit.bead_id, hit.rank))
        .collect();
    assert_eq!(from_search, from_recall);
    assert_eq!(search.hits[0].bead_id, both);
    assert_eq!(search.matched, Some(63));

    // Scopes narrow it, and every word can be required.
    let mut narrowed = seek("launch", 2000);
    narrowed.scopes = only(&["other"]);
    let answer = w.store.search(&narrowed).unwrap();
    assert_eq!(
        answer.hits.iter().map(|h| h.bead_id).collect::<Vec<_>>(),
        [elsewhere]
    );
    let mut all = seek("launch export", 2000);
    all.matching = core_memory_contract::RecallMatch::All;
    let answer = w.store.search(&all).unwrap();
    assert_eq!(
        (
            answer.hits.iter().map(|h| h.bead_id).collect::<Vec<_>>(),
            answer.matched
        ),
        (vec![both], Some(1))
    );

    // Nothing found, and nothing to look for, are told apart.
    let none = w.store.search(&seek("zeppelin", 10)).unwrap();
    assert_eq!(
        (none.found, none.matched, none.hits.len()),
        (RecallFound::NoMatch, Some(0), 0)
    );
    let common = w.store.search(&seek("the and of", 10)).unwrap();
    assert_eq!(
        (common.found, common.words, common.matched),
        (RecallFound::NoTerms, RecallWords::NoTerms, None)
    );
}

#[test]
fn a_search_returns_a_statement_that_was_replaced_as_any_other() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let friday = bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    judge(&mut w, &[("Friday now", "Thursday", "repl")]);

    // A recall gives the match and what a judge said replaced it. A search
    // is for a caller that reads what is current for itself, so it returns
    // the match alone.
    let recall = w.store.recall(&ask("Thursday")).unwrap();
    assert_eq!(
        recall.beads.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
        [thursday, friday]
    );
    let search = w.store.search(&seek("Thursday", 10)).unwrap();
    assert_eq!(
        search.hits.iter().map(|h| h.bead_id).collect::<Vec<_>>(),
        [thursday]
    );
}

#[test]
fn a_statement_a_judge_ended_is_returned_with_what_replaced_it() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let friday = bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    judge(&mut w, &[("Friday now", "Thursday", "repl")]);

    // Only the old statement holds the word. It is returned, marked as
    // ended, by what and with which arrow, and what replaced it follows
    // it with the arrow between them. Nothing has to be asked for.
    let answer = w.store.recall(&ask("Thursday")).unwrap();
    assert_eq!(answer.found, RecallFound::Matched);
    assert_eq!(
        told(&answer),
        [
            pair("The launch is on Thursday.", "match"),
            pair("We moved it: Friday now.", "successor"),
        ]
    );
    let ended = &answer.beads[0];
    assert!(!ended.current && !ended.revised);
    assert_eq!(ended.ended_by, Some(friday));
    assert_eq!(
        ended.ended_with.map(core_memory_contract::Arrow::as_str),
        Some("repl")
    );
    let successor = &answer.beads[1];
    assert_eq!(successor.bead_id, friday);
    assert_eq!(successor.via, RecallVia::Successor { of: thursday });
    assert!(successor.current);
    assert_eq!((successor.ended_by, successor.ended_with), (None, None));
    assert_eq!(answer.arrows.len(), 1);
    let arrow = &answer.arrows[0];
    assert_eq!(
        (arrow.from_bead, arrow.to_bead, arrow.arrow.as_str()),
        (friday, thursday, "repl")
    );

    // Asking for ended matches changes nothing here: that is for versions
    // a source replaced.
    let mut asked = ask("Thursday");
    asked.include_ended = true;
    assert_eq!(w.store.recall(&asked).unwrap(), answer);

    // What replaced it follows it even when no arrow is followed.
    let mut alone = ask("Thursday");
    alone.follow = 0;
    assert_eq!(told(&w.store.recall(&alone).unwrap()), told(&answer));

    // Without following arrows, the ended statement is not reached from
    // what replaced it.
    let mut alone = ask("Friday");
    alone.follow = 0;
    assert_eq!(
        told(&w.store.recall(&alone).unwrap()),
        [pair("We moved it: Friday now.", "match")]
    );
    // One step along the arrows reaches it, marked as ended.
    let answer = w.store.recall(&ask("Friday")).unwrap();
    assert_eq!(
        told(&answer),
        [
            pair("We moved it: Friday now.", "match"),
            pair("The launch is on Thursday.", "linked 1"),
        ]
    );
    assert!(!answer.beads[1].current);
    assert_eq!(
        answer.beads[1]
            .ended_with
            .map(core_memory_contract::Arrow::as_str),
        Some("repl")
    );
}

#[test]
fn two_matches_a_judge_read_as_one_replacing_the_other_are_both_returned() {
    let mut w = world();
    let nonstop = bead(&mut w, &said("1", 0, "For flights, nonstop matters most."));
    let cheap = bead(&mut w, &said("2", 5, "For flights, keep the fare low."));
    let before = w.store.recall(&ask("flights")).unwrap();
    assert_eq!(before.beads.len(), 2);
    assert!(before.beads.iter().all(|b| b.current));

    // A judge reads the later statement as replacing the earlier, and its
    // check agrees. Both still match, and both are returned where they
    // ranked: what the judge said is beside the text, not in place of it.
    judge(&mut w, &[("fare low", "nonstop", "repl")]);
    let after = w.store.recall(&ask("flights")).unwrap();
    assert_eq!(
        after.beads.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
        before.beads.iter().map(|b| b.bead_id).collect::<Vec<_>>()
    );
    assert!(
        after
            .beads
            .iter()
            .all(|b| matches!(b.via, RecallVia::Match { .. }))
    );
    let earlier = find(&after, "nonstop");
    assert!(!earlier.current);
    assert_eq!(
        (
            earlier.ended_by,
            earlier.ended_with.map(core_memory_contract::Arrow::as_str)
        ),
        (Some(cheap), Some("repl"))
    );
    assert!(find(&after, "fare low").current);
    assert_eq!(after.arrows.len(), 1);
    assert_eq!(
        (after.arrows[0].from_bead, after.arrows[0].to_bead),
        (cheap, nonstop)
    );
}

#[test]
fn a_judges_arrows_take_no_match_out_of_an_answer_and_no_place_from_one() {
    let mut w = world();
    // Three statements hold the word, and a fourth does not. Statements
    // that hold the same words come newest first.
    bead(&mut w, &said("1", 0, "The travel budget is separate."));
    bead(&mut w, &said("2", 5, "The hiring budget is frozen."));
    bead(&mut w, &said("3", 9, "The budget is ten thousand."));
    bead(&mut w, &said("4", 12, "Revised figure: twelve thousand."));
    let mut asked = ask("budget");
    asked.limit = 2;
    let before = w.store.recall(&asked).unwrap();
    let matches = |answer: &RecallAnswer| -> Vec<BeadId> {
        answer
            .beads
            .iter()
            .filter(|b| matches!(b.via, RecallVia::Match { .. }))
            .map(|b| b.bead_id)
            .collect()
    };
    assert_eq!(matches(&before).len(), 2);
    assert_eq!(before.beads.len(), 2);
    assert!(text(&before.beads[0]).contains("ten thousand"));

    // A judge says the fourth replaced the first. The same two matches
    // hold the two places, in the same order. What replaced the first
    // follows it and takes no place from the second.
    judge(&mut w, &[("Revised figure", "ten thousand", "repl")]);
    let after = w.store.recall(&asked).unwrap();
    assert_eq!(matches(&after), matches(&before));
    assert_eq!(
        told(&after)[..2],
        [
            pair("The budget is ten thousand.", "match"),
            pair("Revised figure: twelve thousand.", "successor"),
        ]
    );
    assert_eq!(after.beads.len(), 3);
    assert_eq!(
        told(&after)[2],
        pair("The hiring budget is frozen.", "match")
    );
}

#[test]
fn a_version_its_source_replaced_gives_its_place_away_whatever_a_judge_said_of_it() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let friday = bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    judge(&mut w, &[("Friday now", "Thursday", "repl")]);
    // The source then sends a new version of the first message itself.
    let edited = bead(
        &mut w,
        &revising("3", 9, "The launch was to be on Thursday the 4th.", "1"),
    );

    // The source said the first version is over, and that is not a
    // reading: it gives its place away as any replaced version does.
    let answer = w.store.recall(&ask("Thursday")).unwrap();
    assert!(answer.beads.iter().all(|b| b.bead_id != thursday));
    assert!(answer.beads.iter().any(|b| b.bead_id == edited));

    // Asked for, it comes marked with both: what its source said and what
    // a judge said.
    let mut asked = ask("Thursday");
    asked.include_ended = true;
    let answer = w.store.recall(&asked).unwrap();
    let first = answer.beads.iter().find(|b| b.bead_id == thursday).unwrap();
    assert!(!first.current && first.revised);
    assert_eq!(
        (
            first.ended_by,
            first.ended_with.map(core_memory_contract::Arrow::as_str)
        ),
        (Some(friday), Some("repl"))
    );
}

/// A message whose source says it is a new version of the message `of`.
fn revising(id: &str, minutes: u32, text: &str, of: &str) -> SourceEvent {
    let mut event = said(id, minutes, text);
    event.structure.revision_of = Some(core_memory_contract::ObjectRef {
        source_ns: None,
        external_id: of.into(),
        revision: None,
    });
    event
}

#[test]
fn a_chain_runs_through_a_judges_arrows_and_a_sources_revisions_alike() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    judge(&mut w, &[("Friday now", "Thursday", "repl")]);
    // The source then sends a new version of the second message.
    let monday = bead(&mut w, &revising("3", 9, "We moved it again: Monday.", "2"));

    // A judge's arrow leads from the first to the second, and the source's
    // revision from the second to the third. The first keeps its place,
    // since only a judge ended it, and the end of the chain follows it.
    // The second is reached along the judge's arrow, marked as a version
    // its source replaced.
    let answer = w.store.recall(&ask("Thursday")).unwrap();
    assert_eq!(
        told(&answer),
        [
            pair("The launch is on Thursday.", "match"),
            pair("We moved it again: Monday.", "successor"),
            pair("We moved it: Friday now.", "linked 1"),
        ]
    );
    assert_eq!(answer.beads[1].bead_id, monday);
    assert_eq!(answer.beads[1].via, RecallVia::Successor { of: thursday });
    assert!(!answer.beads[2].current && answer.beads[2].revised);
    assert_eq!(answer.beads[2].ended_with, None);

    // The judge is still shown what the source names, and is shown it as
    // no longer current: the source replaced it, so no arrow of a judge
    // ends it again. What else the judge says of the two is written as any
    // relationship is, and the answer does not change.
    judge(&mut w, &[("Monday", "Friday now", "see")]);
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'repl'"),
        1
    );
    assert_eq!(
        w.count("SELECT count(*) FROM core_memory.edges WHERE arrow = 'see'"),
        1
    );
    let mut asked = ask("moved");
    asked.include_ended = true;
    let answer = w.store.recall(&asked).unwrap();
    let friday = find(&answer, "Friday now");
    assert!(!friday.current && friday.revised);
    assert_eq!(friday.ended_by, Some(monday));
    let last = find(&answer, "Monday");
    assert!(last.current && !last.revised);
    assert_eq!(
        w.store.recall(&ask("Thursday")).unwrap().beads[1].bead_id,
        monday
    );
    // The second version matches "moved" and gave its place to the third.
    let answer = w.store.recall(&ask("moved")).unwrap();
    assert_eq!(
        told(&answer)[0],
        pair("We moved it again: Monday.", "match")
    );
    assert!(answer.beads.iter().all(|b| !text(b).contains("Friday now")));
}

#[test]
fn a_dispute_with_a_version_its_source_replaced_is_not_open() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "No, the launch is on Friday."));
    judge(&mut w, &[("Friday", "Thursday", "!contradicts")]);
    let answer = w.store.recall(&ask("launch")).unwrap();
    assert!(answer.beads.iter().all(|b| b.current && b.disputed));

    // The source replaces one side. The other has nothing in force to
    // disagree with.
    bead(&mut w, &revising("3", 9, "The launch is on Saturday.", "2"));
    let mut asked = ask("launch");
    asked.include_ended = true;
    let answer = w.store.recall(&asked).unwrap();
    let thursday = find(&answer, "Thursday");
    assert!(thursday.current && !thursday.disputed);
    let friday = find(&answer, "Friday");
    assert!(!friday.current && friday.revised && !friday.disputed);
}

#[test]
fn a_dispute_is_open_while_both_sides_are_current() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    bead(&mut w, &said("2", 5, "No, the launch is on Friday."));
    judge(&mut w, &[("Friday", "Thursday", "!contradicts")]);

    let answer = w.store.recall(&ask("launch")).unwrap();
    assert_eq!(answer.beads.len(), 2);
    assert!(answer.beads.iter().all(|b| b.current && b.disputed));
    assert_eq!(answer.arrows.len(), 1);
    assert_eq!(answer.arrows[0].arrow.as_str(), "!contradicts");

    // Once one side is replaced, the other is no longer disputed.
    bead(&mut w, &said("3", 9, "Final word: Saturday."));
    judge(&mut w, &[("Saturday", "Friday", "repl")]);
    let mut asked = ask("launch");
    asked.include_ended = true;
    let answer = w.store.recall(&asked).unwrap();
    let thursday = find(&answer, "Thursday");
    assert!(thursday.current && !thursday.disputed);
    let friday = find(&answer, "Friday");
    assert!(!friday.current && !friday.disputed);
}

#[test]
fn arrows_are_followed_step_by_step_and_never_into_a_scope_not_named() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "Alpha milestone is done."));
    bead(&mut w, &said("2", 5, "Beta work started."));
    bead(&mut w, &said("3", 9, "Gamma shipped."));
    bead(&mut w, &said_in("other", "4", 12, "Delta depends on it."));
    judge(
        &mut w,
        &[
            ("Beta", "Alpha", "enables"),
            ("Gamma", "Beta", "enables"),
            ("Delta", "Alpha", "cause"),
        ],
    );

    let mut asked = ask("alpha");
    asked.follow = 0;
    assert_eq!(
        told(&w.store.recall(&asked).unwrap()),
        [pair("Alpha milestone is done.", "match")]
    );
    asked.follow = 1;
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(
        told(&answer),
        [
            pair("Alpha milestone is done.", "match"),
            // Nearest first and, at one distance, newest first.
            pair("Delta depends on it.", "linked 1"),
            pair("Beta work started.", "linked 1"),
        ]
    );
    assert_eq!(answer.arrows.len(), 2);
    asked.follow = 2;
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(told(&answer)[3], pair("Gamma shipped.", "linked 2"));
    assert_eq!(answer.arrows.len(), 3);

    // A scope that was not named is neither searched nor reached, and no
    // arrow to it is shown.
    asked.scopes = only(&["acme"]);
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(
        told(&answer),
        [
            pair("Alpha milestone is done.", "match"),
            pair("Beta work started.", "linked 1"),
            pair("Gamma shipped.", "linked 2"),
        ]
    );
    assert_eq!(answer.arrows.len(), 2);
    assert!(
        answer
            .beads
            .iter()
            .all(|b| b.event.as_ref().unwrap().key.scope == "acme")
    );
}

#[test]
fn a_group_costs_no_step_and_its_members_come_one_step_from_a_match() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "Rollout part one: staging."));
    bead(&mut w, &said("2", 5, "Rollout part two: production."));
    judge(&mut w, &[("part two", "part one", "same-memory")]);

    let answer = w.store.recall(&ask("staging")).unwrap();
    let kinds: Vec<(BeadKind, String)> = answer
        .beads
        .iter()
        .map(|b| {
            let via = match &b.via {
                RecallVia::Match { .. } => "match".to_string(),
                RecallVia::Linked { steps } => format!("linked {steps}"),
                RecallVia::Successor { .. } => "successor".to_string(),
            };
            (b.kind, via)
        })
        .collect();
    assert_eq!(
        kinds,
        [
            (BeadKind::Chunk, "match".to_string()),
            (BeadKind::Group, "linked 0".to_string()),
            (BeadKind::Chunk, "linked 1".to_string()),
        ]
    );
    let group = &answer.beads[1];
    assert!(group.chunks.is_empty() && group.event.is_none() && !group.text_omitted);
    assert_eq!(text(&answer.beads[2]), "Rollout part two: production.");
    assert_eq!(answer.arrows.len(), 2);
    assert!(answer.arrows.iter().all(|a| a.arrow.as_str() == "consists"));
}

#[test]
fn what_ended_a_statement_in_a_scope_not_named_is_not_shown() {
    let mut w = world();
    let mine = bead(&mut w, &said("1", 0, "The budget is ten thousand."));
    bead(&mut w, &said_in("other", "2", 5, "Revised figure: twelve."));
    judge(&mut w, &[("Revised figure", "budget", "repl")]);

    let mut asked = ask("budget");
    asked.scopes = only(&["acme"]);
    // A judge ended it, and what ended it is in a scope the caller did not
    // name. The match is returned and says it is no longer current; the
    // bead that ended it, the arrow and what stands in its place are not
    // shown.
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(answer.beads.len(), 1);
    let ended = &answer.beads[0];
    assert_eq!(ended.bead_id, mine);
    assert!(!ended.current);
    assert_eq!((ended.ended_by, ended.ended_with), (None, None));
    assert!(answer.arrows.is_empty());
}

#[test]
fn nothing_is_recalled_of_an_erased_message() {
    let mut w = world();
    let (gone, _) = w.accept(&said("1", 0, "The vault code is 4417."));
    bead(&mut w, &said("2", 5, "The vault opens at nine."));
    judge(&mut w, &[("opens at nine", "vault code", "note")]);
    let answer = w.store.recall(&ask("vault")).unwrap();
    assert_eq!(answer.beads.len(), 2);

    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&gone.0],
        )
        .unwrap();
    assert_eq!(
        w.store.recall(&ask("4417")).unwrap().found,
        RecallFound::NoMatch
    );
    // What is left is not linked to it any more.
    let answer = w.store.recall(&ask("vault")).unwrap();
    assert_eq!(told(&answer), [pair("The vault opens at nine.", "match")]);
    assert!(answer.arrows.is_empty());
}

#[test]
fn a_match_says_who_the_source_said_produced_it() {
    let mut w = world();
    let by = |id: &str, minutes: u32, text: &str, actor: Option<Value>| -> SourceEvent {
        let mut event = serde_json::to_value(said(id, minutes, text)).unwrap();
        match actor {
            Some(actor) => event["actor"] = actor,
            None => {
                event.as_object_mut().unwrap().remove("actor");
            }
        }
        serde_json::from_value(event).unwrap()
    };
    bead(
        &mut w,
        &said("1", 0, "Which harbour does the ferry leave from?"),
    );
    bead(
        &mut w,
        &by(
            "2",
            1,
            "The ferry leaves from the north harbour.",
            Some(json!({"id": "A1", "kind": "agent", "role": "assistant"})),
        ),
    );
    bead(
        &mut w,
        &by(
            "3",
            2,
            "Ferry notice: no sailings on Sunday.",
            Some(json!({"id": "port", "kind": "system"})),
        ),
    );
    bead(&mut w, &by("4", 3, "Ferry timetable, winter.", None));

    let answer = w.store.recall(&ask("ferry")).unwrap();
    assert_eq!(answer.beads.len(), 4);
    let who = |part: &str| {
        let event = find(&answer, part).event.as_ref().unwrap();
        event
            .actor
            .as_ref()
            .map(|a| (a.id.clone(), a.kind.clone(), a.role.clone()))
    };
    let named = |id: &str, kind: &str, role: Option<&str>| {
        Some((id.to_owned(), kind.to_owned(), role.map(str::to_owned)))
    };
    // What the source declared, as it declared it: the user's question
    // and the assistant's answer are told apart without reading either.
    assert_eq!(who("Which harbour"), named("U1", "human", Some("user")));
    assert_eq!(
        who("north harbour"),
        named("A1", "agent", Some("assistant"))
    );
    assert_eq!(who("no sailings"), named("port", "system", None));
    // A source that named no one is not given a speaker.
    assert_eq!(who("timetable"), None);
    let printed = serde_json::to_value(&answer).unwrap();
    let unnamed = printed["beads"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["chunks"][0]["text"] == "Ferry timetable, winter.")
        .unwrap();
    assert!(unnamed["event"].get("actor").is_none());
}

#[test]
fn a_tool_call_is_recalled_whole() {
    let mut w = world();
    let (event_id, chunks) = w.accept(&tool_call(
        "call-1",
        "search",
        json!({"q": "quarterly revenue"}),
        "Found three reports on quarterly revenue.",
        None,
    ));
    let answer = w.store.recall(&ask("revenue reports")).unwrap();
    assert_eq!(answer.beads.len(), 1);
    let call = &answer.beads[0];
    assert_eq!(call.kind, BeadKind::Tool);
    assert_eq!(call.bead_id, BeadId(event_id.0));
    let ids: Vec<_> = call.chunks.iter().map(|c| c.chunk_id).collect();
    assert_eq!(ids, chunks);
    assert!(text(call).contains("Found three reports"));
}

fn big(id: &str, text: &str) -> SourceEvent {
    serde_json::from_value(json!({
        "scope": "acme",
        "source_ns": "notes",
        "external_id": id,
        "profile_id": "big.notes",
        "media_type": "text/plain",
        "content": {"text": text},
        "parser_contract_version": "1"
    }))
    .unwrap()
}

#[test]
fn an_answer_carries_text_only_as_far_as_it_has_room() {
    let mut w = world();
    // Chunks longer than the index reads are stored, and found by their
    // first words.
    let filler = "x".repeat(700_000);
    let first = w.accept(&big("1", &format!("zebra {filler}"))).0;
    let second = w.accept(&big("2", &format!("zebra {filler}"))).0;
    w.accept(&big("3", "zebra crossing"));
    let answer = w.store.recall(&ask("zebra")).unwrap();
    assert_eq!(answer.beads.len(), 3);
    // Newest first at one rank: the short one, then the second long one;
    // the first long one would take the answer past its limit.
    assert_eq!(text(&answer.beads[0]), "zebra crossing");
    assert_eq!(answer.beads[1].event.as_ref().unwrap().event_id, second);
    assert!(!answer.beads[1].text_omitted);
    let omitted = &answer.beads[2];
    assert_eq!(omitted.event.as_ref().unwrap().event_id, first);
    assert!(omitted.text_omitted && omitted.chunks.is_empty());
}

#[test]
fn the_planner_keeps_no_sample_of_the_words_of_the_text() {
    let mut w = world();
    for n in 0..50 {
        bead(
            &mut w,
            &said(
                &n.to_string(),
                n,
                &format!("Codename hyacinth, report {n}."),
            ),
        );
    }
    let mut owner = w.db.connect();
    owner
        .batch_execute("ANALYZE core_memory.chunk_text")
        .unwrap();
    let sampled = |owner: &mut postgres::Client, index: &str| -> i64 {
        owner
            .query_one(
                &format!(
                    "SELECT count(*) FROM pg_catalog.pg_statistic
                      WHERE starelid = '{index}'::regclass"
                ),
                &[],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(sampled(&mut owner, "core_memory.chunk_text_search_idx"), 0);
    // The same index without that setting would keep the words: this test
    // can tell.
    owner
        .batch_execute(
            "CREATE INDEX probe_idx ON core_memory.chunk_text USING gin (
                 pg_catalog.to_tsvector('pg_catalog.english'::pg_catalog.regconfig,
                                        pg_catalog.\"left\"(text, 100000)));
             ANALYZE core_memory.chunk_text;",
        )
        .unwrap();
    assert!(sampled(&mut owner, "core_memory.probe_idx") > 0);
    owner
        .batch_execute("DROP INDEX core_memory.probe_idx")
        .unwrap();
}

#[test]
fn the_engine_role_recalls_and_the_search_uses_the_index() {
    let mut w = world();
    bead(&mut w, &said("1", 0, "Codename hyacinth is ready."));
    let role = unique_name("cm_t_recall_engine");
    let mut admin = w.db.connect();
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} LOGIN PASSWORD 'synthetic';
             GRANT core_memory_engine TO {role};"
        ))
        .unwrap();
    let (scheme, rest) = w.db.url.split_once("://").unwrap();
    let (_, host) = rest.split_once('@').unwrap();
    let url = format!("{scheme}://{role}:synthetic@{host}");
    let mut store = PostgresStore::new(&ConnectConfig::new(url)).unwrap();
    let answer = store.recall(&ask("hyacinth")).unwrap();
    assert_eq!(answer.beads.len(), 1);

    // The search's expression is the index's, so the index can find the
    // words instead of every chunk being read. On a table this small the
    // planner would rather read it all, so it is told not to.
    admin.batch_execute("SET enable_seqscan = off").unwrap();
    let plan: Vec<String> = admin
        .query(
            "EXPLAIN SELECT t.chunk_id FROM core_memory.chunk_text AS t
              WHERE pg_catalog.to_tsvector('pg_catalog.english'::pg_catalog.regconfig,
                                           pg_catalog.\"left\"(t.text, 100000))
                    @@ pg_catalog.websearch_to_tsquery('pg_catalog.english'::pg_catalog.regconfig,
                                                       'hyacinth')",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert!(
        plan.iter()
            .any(|line| line.contains("chunk_text_search_idx")),
        "{plan:?}"
    );
    drop(store);
    admin
        .batch_execute(&format!("DROP OWNED BY {role}; DROP ROLE {role};"))
        .unwrap();
}

// ---- The read views (migration 3) ------------------------------------------

/// What `bead_state` says of each live bead, read as the database owner:
/// whether it is current, what ended it and with which arrow, and whether
/// it is disputed.
fn states(w: &World) -> BTreeMap<BeadId, (bool, Option<BeadId>, Option<String>, bool)> {
    w.db.connect()
        .query(
            "SELECT bead_id, current, ended_by, ended_with, disputed FROM core_memory.bead_state",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| {
            (
                BeadId(r.get(0)),
                (
                    r.get(1),
                    r.get::<_, Option<Uuid>>(2).map(BeadId),
                    r.get(3),
                    r.get(4),
                ),
            )
        })
        .collect()
}

#[test]
fn the_read_views_say_what_recall_says_of_what_is_current() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let friday = bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    let three = bead(&mut w, &said("3", 9, "The demo is at 3pm."));
    let four = bead(&mut w, &said("4", 12, "I heard the demo is at 4pm."));
    judge(
        &mut w,
        &[
            ("Friday now", "Thursday", "repl"),
            ("4pm", "3pm", "!contradicts"),
        ],
    );

    let state = states(&w);
    assert_eq!(
        state[&thursday],
        (false, Some(friday), Some("repl".to_string()), false)
    );
    assert_eq!(state[&friday], (true, None, None, false));
    assert_eq!(state[&three], (true, None, None, true));
    assert_eq!(state[&four], (true, None, None, true));

    // Recall, asked for every statement, says the same of each.
    let mut asked = ask("Thursday or Friday or demo");
    asked.include_ended = true;
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(answer.beads.len(), 4);
    for recalled in &answer.beads {
        let (current, ended_by, ended_with, disputed) = &state[&recalled.bead_id];
        assert_eq!(
            (
                recalled.current,
                recalled.ended_by,
                recalled.ended_with.map(core_memory_contract::Arrow::as_str),
                recalled.disputed
            ),
            (*current, *ended_by, ended_with.as_deref(), *disputed),
            "{}",
            text(recalled)
        );
    }

    // bead_text holds each bead's own text.
    let texts: BTreeMap<BeadId, String> =
        w.db.connect()
            .query("SELECT bead_id, text FROM core_memory.bead_text", &[])
            .unwrap()
            .iter()
            .map(|r| (BeadId(r.get(0)), r.get(1)))
            .collect();
    assert_eq!(texts[&friday], "We moved it: Friday now.");
    assert_eq!(texts.len(), 4);
}

#[test]
fn an_erased_statement_leaves_the_views_and_what_it_replaced_stays_ended() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let (gone, gone_chunks) = w.accept(&said("2", 5, "We moved it: Friday now."));
    // A message's bead has its chunk's ID.
    let friday = BeadId(gone_chunks[0].0);
    judge(&mut w, &[("Friday now", "Thursday", "repl")]);
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&gone.0],
        )
        .unwrap();

    let state = states(&w);
    assert!(!state.contains_key(&friday));
    // As recall has it: the replacement stays in force.
    let (current, ended_by, ..) = &state[&thursday];
    assert!(!current);
    assert_eq!(*ended_by, Some(friday));
    let left: i64 =
        w.db.connect()
            .query_one(
                "SELECT count(*) FROM core_memory.bead_text WHERE text LIKE '%Friday%'",
                &[],
            )
            .unwrap()
            .get(0);
    assert_eq!(left, 0);
}

/// The links view as the owner reads it: this bead, the other, what the
/// link says from this bead, and its arrow.
fn links(w: &World) -> BTreeSet<(Uuid, Uuid, String, String)> {
    w.db.connect()
        .query(
            "SELECT bead_id, other_bead, says, arrow FROM core_memory.links",
            &[],
        )
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
}

#[test]
fn a_search_confined_to_chunks_is_the_search_of_a_store_that_holds_no_others() {
    // What the caller may search.
    let chosen = [
        said("a", 0, "The launch date is set."),
        said("b", 1, "A launch needs a date and a venue."),
        said("c", 2, "The date slipped."),
    ];
    // What it may not: statements that hold the same words, so that each
    // word is rarer or commoner in the whole store than among the three.
    let others = [
        said("m", 3, "Launch checklist."),
        said("n", 4, "Launch rehearsal on Tuesday."),
        said("o", 5, "The venue is booked."),
        said_in("other", "p", 6, "Their launch date and venue are public."),
    ];
    let mut w = world();
    let mut ids: Vec<ChunkId> = Vec::new();
    for (mine, theirs) in chosen.iter().zip(&others) {
        bead(&mut w, theirs);
        ids.push(ChunkId(bead(&mut w, mine).0));
    }
    bead(&mut w, &others[3]);
    let confined = w
        .store
        .search(&seek_in("launch date venue", 10, &ids))
        .unwrap();
    assert_eq!(
        (confined.found, confined.matched, confined.hits.len()),
        (RecallFound::Matched, Some(3), 3)
    );

    // A store that holds the three alone gives the same answer: the same
    // beads, in the same order, with the same ranks and the same count.
    let mut alone = world();
    for mine in &chosen {
        bead(&mut alone, mine);
    }
    assert_eq!(
        alone.store.search(&seek("launch date venue", 10)).unwrap(),
        confined
    );
    // The whole store ranks them otherwise, so the test would notice a
    // weight taken from outside the three.
    let whole = w.store.search(&seek("launch date venue", 10)).unwrap();
    assert_eq!(whole.matched, Some(7));
    let rank_in = |answer: &core_memory_contract::SearchAnswer, id: ChunkId| {
        answer
            .hits
            .iter()
            .find(|hit| hit.bead_id.0 == id.0)
            .map(|hit| hit.rank)
    };
    assert_ne!(rank_in(&whole, ids[2]), rank_in(&confined, ids[2]));

    // A better match than any of the three, stored outside them, changes
    // nothing: not the hits, their order, their ranks or the count.
    let better = bead(
        &mut w,
        &said("z", 9, "Launch date and venue: launch, date, venue."),
    );
    assert_eq!(
        w.store.search(&seek("launch date venue", 10)).unwrap().hits[0].bead_id,
        better
    );
    assert_eq!(
        w.store
            .search(&seek_in("launch date venue", 10, &ids))
            .unwrap(),
        confined
    );

    // The cut falls among the three, and the count is still of the three.
    let first = w
        .store
        .search(&seek_in("launch date venue", 1, &ids))
        .unwrap();
    assert_eq!(first.hits, confined.hits[..1]);
    assert_eq!(first.matched, Some(3));

    // Asked for every word, it is the same: of the statements that hold
    // "launch" and "date", the two among the three.
    let mut every = seek_in("launch date", 10, &ids);
    every.matching = core_memory_contract::RecallMatch::All;
    let found: BTreeSet<Uuid> = w
        .store
        .search(&every)
        .unwrap()
        .hits
        .iter()
        .map(|hit| hit.bead_id.0)
        .collect();
    assert_eq!(found, BTreeSet::from([ids[0].0, ids[1].0]));
}

#[test]
fn a_search_kept_to_some_sources_is_the_search_of_a_store_that_holds_no_others() {
    // What one source said.
    let chosen = [
        from(NOTES, said("a", 0, "The launch date is set.")),
        from(NOTES, said("b", 1, "A launch needs a date and a venue.")),
        from(NOTES, said("c", 2, "The date slipped.")),
    ];
    // What two others said: statements that hold the same words, so that
    // each word is rarer or commoner in the whole store than in the one
    // source.
    let others = [
        said("m", 3, "Launch checklist."),
        said("n", 4, "Launch rehearsal on Tuesday."),
        from("codex/memory", said("o", 5, "The venue is booked.")),
    ];
    let mut w = world();
    let mut ids: Vec<BeadId> = Vec::new();
    for (mine, theirs) in chosen.iter().zip(&others) {
        bead(&mut w, theirs);
        ids.push(bead(&mut w, mine));
    }
    let kept = Sources::Only(named(&[NOTES]));
    let confined = w
        .store
        .search(&seek_of("launch date venue", 10, kept.clone()))
        .unwrap();
    assert_eq!(
        (confined.found, confined.matched, confined.hits.len()),
        (RecallFound::Matched, Some(3), 3)
    );

    // A store that holds that source alone gives the same answer: the same
    // beads, in the same order, with the same ranks and the same count.
    let mut alone = world();
    for mine in &chosen {
        bead(&mut alone, mine);
    }
    assert_eq!(
        alone.store.search(&seek("launch date venue", 10)).unwrap(),
        confined
    );
    // The whole store ranks them otherwise, so the test would notice a
    // weight taken from another source.
    let whole = w.store.search(&seek("launch date venue", 10)).unwrap();
    assert_eq!(whole.matched, Some(6));
    let rank_in = |answer: &core_memory_contract::SearchAnswer, id: BeadId| {
        answer
            .hits
            .iter()
            .find(|hit| hit.bead_id == id)
            .map(|hit| hit.rank)
    };
    assert_ne!(rank_in(&whole, ids[2]), rank_in(&confined, ids[2]));

    // Leaving every other source out is the same search again.
    let left = Sources::Except(named(&["codex/memory", "slack/T01"]));
    assert_eq!(
        w.store
            .search(&seek_of("launch date venue", 10, left))
            .unwrap(),
        confined
    );
    // Leaving one out keeps the rest: the three, and the one statement of
    // the third source that holds a word.
    let fewer = w
        .store
        .search(&seek_of(
            "launch date venue",
            10,
            Sources::Except(named(&["slack/T01"])),
        ))
        .unwrap();
    assert_eq!((fewer.matched, fewer.hits.len()), (Some(4), 4));

    // A better match than any of the three, from another source, changes
    // nothing: not the hits, their order, their ranks or the count.
    let better = bead(
        &mut w,
        &said("z", 9, "Launch date and venue: launch, date, venue."),
    );
    assert_eq!(
        w.store.search(&seek("launch date venue", 10)).unwrap().hits[0].bead_id,
        better
    );
    assert_eq!(
        w.store
            .search(&seek_of("launch date venue", 10, kept.clone()))
            .unwrap(),
        confined
    );

    // The cut falls among the three, and the count is still of the three.
    let first = w
        .store
        .search(&seek_of("launch date venue", 1, kept.clone()))
        .unwrap();
    assert_eq!(first.hits, confined.hits[..1]);
    assert_eq!(first.matched, Some(3));

    // Asked for every word, it is the same: of the statements that hold
    // "launch" and "date", the two of that source.
    let mut every = seek_of("launch date", 10, kept.clone());
    every.matching = core_memory_contract::RecallMatch::All;
    let found: BTreeSet<BeadId> = w
        .store
        .search(&every)
        .unwrap()
        .hits
        .iter()
        .map(|hit| hit.bead_id)
        .collect();
    assert_eq!(found, BTreeSet::from([ids[0], ids[1]]));

    // A recall searches as the search does: its matches are the search's
    // hits, in the same order.
    let mut asked = ask("launch date venue");
    asked.follow = 0;
    asked.sources = kept;
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(answer.found, RecallFound::Matched);
    assert_eq!(
        answer.beads.iter().map(|b| b.bead_id).collect::<Vec<_>>(),
        confined
            .hits
            .iter()
            .map(|hit| hit.bead_id)
            .collect::<Vec<_>>()
    );
    assert!(
        answer
            .beads
            .iter()
            .all(|b| b.event.as_ref().unwrap().key.source_ns == NOTES)
    );
}

#[test]
fn a_source_is_named_whole_and_a_name_that_matches_none_finds_nothing() {
    let mut w = world();
    let note = bead(
        &mut w,
        &from(NOTES, said("a", 0, "The launch date is set.")),
    );
    bead(&mut w, &said("b", 1, "The launch date is public."));
    let found = |w: &mut World, sources: Sources| {
        let answer = w
            .store
            .search(&seek_of("launch date", 10, sources))
            .unwrap();
        (
            answer.found,
            answer.matched,
            answer
                .hits
                .iter()
                .map(|hit| hit.bead_id)
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        found(&mut w, Sources::Only(named(&[NOTES]))),
        (RecallFound::Matched, Some(1), vec![note])
    );

    // The start of a name, a name in other letters and a name that was
    // never used are each another source, and the answer is that of a
    // search that found nothing: it does not say which names exist.
    let nothing = (RecallFound::NoMatch, Some(0), Vec::new());
    for other in [
        "claude-code",
        "claude-code/",
        "Claude-Code/Memory",
        "no/such",
    ] {
        assert_eq!(found(&mut w, Sources::Only(named(&[other]))), nothing);
    }
    // Left out, such a name leaves nothing out.
    assert_eq!(
        found(&mut w, Sources::Except(named(&["claude-code", "no/such"]))).1,
        Some(2)
    );
    // Named with one that is used, it adds nothing.
    assert_eq!(
        found(&mut w, Sources::Only(named(&[NOTES, "no/such"]))),
        (RecallFound::Matched, Some(1), vec![note])
    );

    // What a source said in a scope the caller did not name is not found
    // by the source's name either.
    bead(
        &mut w,
        &from(
            NOTES,
            said_in("other", "p", 2, "Their launch date is a secret."),
        ),
    );
    let mut asked = seek_of("launch date", 10, Sources::Only(named(&[NOTES])));
    asked.scopes = only(&["acme"]);
    let answer = w.store.search(&asked).unwrap();
    assert_eq!(answer.matched, Some(1));
    assert_eq!(answer.hits[0].bead_id, note);

    // An erased statement has no source any more. It is found by neither
    // list.
    let (gone, _) = w.accept(&from(NOTES, said("g", 3, "The launch date was a rumour.")));
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&gone.0],
        )
        .unwrap();
    assert_eq!(found(&mut w, Sources::Only(named(&[NOTES]))).1, Some(2));
    assert_eq!(
        found(&mut w, Sources::Except(named(&["no/such"]))).1,
        Some(3)
    );
}

#[test]
fn chunks_and_sources_together_search_what_both_allow() {
    let mut w = world();
    let note = ChunkId(
        bead(
            &mut w,
            &from(NOTES, said("a", 0, "The launch date is set.")),
        )
        .0,
    );
    let other = ChunkId(
        bead(
            &mut w,
            &from(NOTES, said("b", 1, "The launch date may slip.")),
        )
        .0,
    );
    let message = ChunkId(bead(&mut w, &said("c", 2, "The launch date is public.")).0);

    let found = |w: &mut World, chunks: &[ChunkId], sources: Sources| {
        let mut asked = seek_in("launch date", 10, chunks);
        asked.sources = sources;
        let answer = w.store.search(&asked).unwrap();
        (
            answer.matched,
            answer
                .hits
                .iter()
                .map(|hit| hit.bead_id.0)
                .collect::<BTreeSet<Uuid>>(),
        )
    };
    // A chunk is searched when it is named and its source is searched.
    assert_eq!(
        found(&mut w, &[note, message], Sources::Only(named(&[NOTES]))),
        (Some(1), BTreeSet::from([note.0]))
    );
    assert_eq!(
        found(&mut w, &[note, message], Sources::Except(named(&[NOTES]))),
        (Some(1), BTreeSet::from([message.0]))
    );
    // Neither widens the other: a chunk of the source that was not named
    // is not searched, and a named chunk of another source is not either.
    assert_eq!(
        found(&mut w, &[message], Sources::Only(named(&[NOTES]))),
        (Some(0), BTreeSet::new())
    );
    assert_eq!(
        found(&mut w, &[note, other, message], Sources::All),
        (Some(3), BTreeSet::from([note.0, other.0, message.0]))
    );
}

#[test]
fn a_recall_kept_to_a_source_follows_arrows_out_of_it() {
    let mut w = world();
    let note = bead(
        &mut w,
        &from(NOTES, said("n1", 0, "The launch is on Thursday.")),
    );
    let reason = bead(&mut w, &said("1", 3, "Thursday suits the press."));
    let moved = bead(&mut w, &said("2", 5, "We moved the launch: Friday now."));
    let later = bead(
        &mut w,
        &from(NOTES, said("n2", 8, "The venue for the launch is booked.")),
    );
    bead(
        &mut w,
        &said("3", 9, "The caterer needs the venue by noon."),
    );
    judge(
        &mut w,
        &[
            ("Friday now", "The launch is on Thursday", "repl"),
            ("The caterer", "The venue for the launch", "enables"),
        ],
    );

    // Of the two statements that hold the word, only the note is searched.
    // A judge read it as replaced, and what replaced it follows it, though
    // another source said it: a filter chooses what is searched, never what
    // an answer says of it.
    let mut asked = ask("Thursday");
    asked.sources = Sources::Only(named(&[NOTES]));
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(
        told(&answer),
        [
            pair("The launch is on Thursday.", "match"),
            pair("We moved the launch: Friday now.", "successor"),
        ]
    );
    assert_eq!(answer.beads[0].bead_id, note);
    assert!(!answer.beads[0].current);
    assert_eq!(answer.beads[0].ended_by, Some(moved));
    assert_eq!(answer.beads[1].bead_id, moved);
    assert_eq!(answer.beads[1].via, RecallVia::Successor { of: note });
    assert_eq!(
        answer.beads[1].event.as_ref().unwrap().key.source_ns,
        "slack/T01"
    );
    // The message that only holds the word is not a match.
    assert!(answer.beads.iter().all(|b| b.bead_id != reason));

    // An arrow from a match is followed to a statement of another source.
    let mut asked = ask("venue booked");
    asked.sources = Sources::Only(named(&[NOTES]));
    let answer = w.store.recall(&asked).unwrap();
    assert_eq!(
        told(&answer),
        [
            pair("The venue for the launch is booked.", "match"),
            pair("The caterer needs the venue by noon.", "linked 1"),
        ]
    );
    assert_eq!(answer.beads[0].bead_id, later);
    assert_eq!(answer.arrows.len(), 1);

    // Left out, the notes are not searched, and are still reached: the
    // message is the match and the note comes one step from it.
    let mut asked = ask("caterer venue");
    asked.sources = Sources::Except(named(&[NOTES]));
    assert_eq!(
        told(&w.store.recall(&asked).unwrap()),
        [
            pair("The caterer needs the venue by noon.", "match"),
            pair("The venue for the launch is booked.", "linked 1"),
        ]
    );
}

#[test]
fn naming_a_chunk_never_widens_a_search_or_says_that_the_chunk_exists() {
    let mut w = world();
    let mine = ChunkId(bead(&mut w, &said("a", 0, "The launch date is set.")).0);
    let theirs = ChunkId(
        bead(
            &mut w,
            &said_in("other", "p", 1, "Their launch date is public."),
        )
        .0,
    );
    let (gone_event, gone_chunks) = w.accept(&said("g", 2, "The launch date was a secret."));
    let never = "00000000-0000-0000-0000-000000000001"
        .parse::<ChunkId>()
        .unwrap();
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&gone_event.0],
        )
        .unwrap();

    // A caller that may search `acme` names a chunk of its own, one of
    // another scope, one that was erased and one that never was. It is
    // answered as if it had named its own alone.
    let named = [mine, theirs, gone_chunks[0], never];
    let mut asked = seek_in("launch date", 10, &named);
    asked.scopes = only(&["acme"]);
    let mut own = seek_in("launch date", 10, &[mine]);
    own.scopes = only(&["acme"]);
    let answer = w.store.search(&asked).unwrap();
    assert_eq!(answer, w.store.search(&own).unwrap());
    let found: Vec<Uuid> = answer.hits.iter().map(|hit| hit.bead_id.0).collect();
    assert_eq!(found, [mine.0]);
    assert_eq!(answer.matched, Some(1));

    // Chunks that are all outside what it may search find nothing, and
    // that is all the answer says.
    let mut none = seek_in("launch date", 10, &[theirs, gone_chunks[0], never]);
    none.scopes = only(&["acme"]);
    let answer = w.store.search(&none).unwrap();
    assert_eq!(
        (answer.found, answer.matched, answer.hits.len()),
        (RecallFound::NoMatch, Some(0), 0)
    );
}

#[test]
fn a_tool_call_is_found_by_the_chunks_of_it_that_are_searched() {
    let mut w = world();
    // A call whose output is cut into more than one chunk: one word near
    // its start and another near its end.
    let output = format!(
        "zebra crossing report.\n\n{}\n\nwalrus count at the end.",
        "Nothing else was found in this section of the survey.\n\n".repeat(400)
    );
    let (event_id, chunks) = w.accept(&tool_call(
        "call-1",
        "survey",
        json!({"area": "north"}),
        &output,
        None,
    ));
    assert!(chunks.len() > 1, "the call is one chunk");
    let holding = |word: &str| -> ChunkId {
        let rows =
            w.db.connect()
                .query(
                    "SELECT chunk_id FROM core_memory.bead_text WHERE text LIKE '%' || $1 || '%'",
                    &[&word],
                )
                .unwrap();
        assert_eq!(rows.len(), 1, "{word}");
        ChunkId(rows[0].get(0))
    };
    let (first, last) = (holding("zebra"), holding("walrus"));
    assert_ne!(first, last);

    // The call is one bead. Searched whole, either word finds it.
    let mut found = |query: core_memory_core::SearchQuery| -> Vec<Uuid> {
        w.store
            .search(&query)
            .unwrap()
            .hits
            .iter()
            .map(|hit| hit.bead_id.0)
            .collect()
    };
    assert_eq!(found(seek("zebra", 10)), [event_id.0]);
    assert_eq!(found(seek("walrus", 10)), [event_id.0]);
    // Confined to one of its chunks, only the words of that chunk do.
    assert_eq!(found(seek_in("zebra", 10, &[first])), [event_id.0]);
    assert!(found(seek_in("walrus", 10, &[first])).is_empty());
    assert_eq!(found(seek_in("walrus", 10, &[last])), [event_id.0]);
    assert!(found(seek_in("zebra", 10, &[last])).is_empty());
}

#[test]
fn links_read_each_relationship_from_both_of_its_ends() {
    let mut w = world();
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    let friday = bead(&mut w, &said("2", 5, "We moved it: Friday now."));
    let (doubt_event, doubt_chunks) = w.accept(&said("3", 9, "I heard it slipped to June."));
    let doubt = BeadId(doubt_chunks[0].0);
    judge(
        &mut w,
        &[
            ("Friday now", "launch is on", "repl"),
            ("slipped to June", "Friday now", "!contradicts"),
        ],
    );
    let link = |a: BeadId, b: BeadId, says: &str, arrow: &str| {
        (a.0, b.0, says.to_string(), arrow.to_string())
    };

    // An edge is stored once, from the later statement to the one it
    // replaces. The view has it for each of the two, worded as it reads
    // from that one. An arrow without a direction reads the same from
    // both.
    assert_eq!(
        links(&w),
        BTreeSet::from([
            link(friday, thursday, "replaces", "repl"),
            link(thursday, friday, "is replaced by", "repl"),
            link(doubt, friday, "contradicts", "!contradicts"),
            link(friday, doubt, "contradicts", "!contradicts"),
        ])
    );
    // Each edge is two rows with its own place in the workspace's order,
    // one for the bead the arrow is said of and one for the other, and
    // each says the arrow's type.
    let rows =
        w.db.connect()
            .query(
                "SELECT count(*), count(DISTINCT seq), count(*) FILTER (WHERE outward),
                    count(*) FILTER (WHERE edge_type = 'leadsto')
               FROM core_memory.links",
                &[],
            )
            .unwrap();
    let counts: (i64, i64, i64, i64) = (
        rows[0].get(0),
        rows[0].get(1),
        rows[0].get(2),
        rows[0].get(3),
    );
    assert_eq!(counts, (4, 2, 2, 2));

    // A link is shown while both of its beads are live. The edge of an
    // erased bead stays, so what it said of another still holds, but no
    // link leads to it.
    w.db.connect()
        .execute(
            "SELECT core_memory.erase_event($1, 'user_request', 'test')",
            &[&doubt_event.0],
        )
        .unwrap();
    assert_eq!(
        links(&w),
        BTreeSet::from([
            link(friday, thursday, "replaces", "repl"),
            link(thursday, friday, "is replaced by", "repl"),
        ])
    );
}

/// What memory held at `at` and had not yet ended then, by the engine's own
/// clock, as the guide's query reads it: the bead's stored time, and the
/// stored time of the edge the view names as its ending.
fn held_at(w: &World, at_unix_millis: i64) -> BTreeSet<Uuid> {
    w.db.connect()
        .query(
            "SELECT s.bead_id
               FROM core_memory.bead_state AS s
               JOIN core_memory.beads AS b USING (bead_id)
               LEFT JOIN core_memory.edges AS e
                 ON e.to_bead = s.bead_id AND e.from_bead = s.ended_by
                AND e.arrow = s.ended_with
              WHERE b.created_at <= to_timestamp($1::float8 / 1000)
                AND (e.created_at IS NULL OR e.created_at > to_timestamp($1::float8 / 1000))",
            &[&(at_unix_millis as f64)],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

#[test]
fn the_stored_times_say_what_memory_held_by_a_date() {
    const DAY: i64 = 86_400_000;
    let mut w = world();
    // Said five minutes apart. Stored a day apart, and judged a day after
    // that: the source's time says none of this.
    let thursday = bead(&mut w, &said("1", 0, "The launch is on Thursday."));
    w.clock.advance_millis(DAY);
    let mut moved = said("2", 5, "We moved it: Friday now.");
    moved
        .attributes
        .insert("archive_captured_at".into(), "2026-10-20T08:00:00Z".into());
    let friday = bead(&mut w, &moved);
    w.clock.advance_millis(DAY);
    judge(&mut w, &[("Friday now", "launch is on", "repl")]);

    // A bead carries the engine's clock at its admission, and an edge the
    // clock when the judge's answer was stored.
    let millis =
        |sql: &str, id: &Uuid| -> i64 { w.db.connect().query_one(sql, &[id]).unwrap().get(0) };
    let stored = "SELECT (extract(epoch FROM created_at) * 1000)::bigint
                    FROM core_memory.beads WHERE bead_id = $1";
    assert_eq!(millis(stored, &thursday.0), common::T0);
    assert_eq!(millis(stored, &friday.0), common::T0 + DAY);
    assert_eq!(
        millis(
            "SELECT (extract(epoch FROM created_at) * 1000)::bigint
               FROM core_memory.edges WHERE to_bead = $1 AND arrow = 'repl'",
            &thursday.0
        ),
        common::T0 + 2 * DAY
    );

    // Half a day in, only the first was held. A day later both were, and
    // the first had not been replaced yet. After the judge, it had.
    assert_eq!(
        held_at(&w, common::T0 + DAY / 2),
        BTreeSet::from([thursday.0])
    );
    assert_eq!(
        held_at(&w, common::T0 + DAY + DAY / 2),
        BTreeSet::from([thursday.0, friday.0])
    );
    assert_eq!(
        held_at(&w, common::T0 + 3 * DAY),
        BTreeSet::from([friday.0])
    );

    // What a source said of when its own system held an event is kept as
    // it was given, with the event, for a reader to take or leave.
    let given: Vec<Option<String>> =
        w.db.connect()
            .query(
                "SELECT e.info -> 'attributes' ->> 'archive_captured_at'
                   FROM core_memory.beads AS b
                   JOIN core_memory.events AS e ON e.event_id = b.event_id
                  ORDER BY b.seq",
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect();
    assert_eq!(given, vec![None, Some("2026-10-20T08:00:00Z".to_string())]);
}

#[test]
fn a_reader_of_links_is_not_told_of_a_bead_it_may_not_read() {
    let mut w = world();
    let mine = bead(&mut w, &said_in("acme", "1", 0, "The demo is at 3pm."));
    let theirs = bead(
        &mut w,
        &said_in("other", "2", 5, "I heard the demo is at 4pm."),
    );
    judge(&mut w, &[("4pm", "3pm", "!contradicts")]);
    assert_eq!(links(&w).len(), 2, "the owner sees the link from both ends");

    let role = unique_name("cm_t_links_reader");
    let mut admin = w.db.connect();
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} NOLOGIN;
             GRANT USAGE ON SCHEMA core_memory TO {role};
             GRANT SELECT ON core_memory.links, core_memory.edges, core_memory.arrows,
                             core_memory.beads
                TO {role};"
        ))
        .unwrap();
    let seen = |admin: &mut postgres::Client| -> Vec<(Uuid, Uuid)> {
        let mut tx = admin.transaction().unwrap();
        tx.batch_execute(&format!("SET LOCAL ROLE {role}")).unwrap();
        let rows = tx
            .query(
                "SELECT bead_id, other_bead FROM core_memory.links ORDER BY outward DESC",
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        tx.rollback().unwrap();
        rows
    };

    // A grant without a policy shows nothing: the view reads as its
    // reader, and row security is on for every table underneath.
    assert!(seen(&mut admin).is_empty());

    // It may read every edge and the directory, and the beads of one
    // scope. The link joins a bead it may read to one it may not, so it
    // is not shown from either end: the reader is not told the other
    // bead exists.
    admin
        .batch_execute(&format!(
            "CREATE POLICY t_reader ON core_memory.edges FOR SELECT TO {role} USING (true);
             CREATE POLICY t_reader ON core_memory.arrows FOR SELECT TO {role} USING (true);
             CREATE POLICY t_reader ON core_memory.beads FOR SELECT TO {role}
                 USING (scope = 'acme');"
        ))
        .unwrap();
    assert!(seen(&mut admin).is_empty());

    // Allowed both scopes, it sees the link from both ends.
    admin
        .batch_execute(&format!(
            "DROP POLICY t_reader ON core_memory.beads;
             CREATE POLICY t_reader ON core_memory.beads FOR SELECT TO {role}
                 USING (scope IN ('acme', 'other'));"
        ))
        .unwrap();
    let both = seen(&mut admin);
    assert_eq!(both.len(), 2);
    assert!(both.contains(&(mine.0, theirs.0)) && both.contains(&(theirs.0, mine.0)));

    admin
        .batch_execute(&format!(
            "DROP POLICY t_reader ON core_memory.beads;
             DROP POLICY t_reader ON core_memory.edges;
             DROP POLICY t_reader ON core_memory.arrows;
             DROP OWNED BY {role};
             DROP ROLE {role};"
        ))
        .unwrap();
}

#[test]
fn a_tool_call_has_all_its_chunks_in_bead_text_in_order() {
    let mut w = world();
    let (event_id, chunks) = w.accept(&tool_call(
        "call-1",
        "search",
        json!({"q": "quarterly revenue"}),
        "Found three reports on quarterly revenue.",
        None,
    ));
    let rows: Vec<(Uuid, i32, Uuid)> =
        w.db.connect()
            .query(
                "SELECT bead_id, ordinal, chunk_id FROM core_memory.bead_text ORDER BY ordinal",
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
    assert!(rows.iter().all(|(bead, ..)| *bead == event_id.0));
    let ids: Vec<_> = rows.iter().map(|(_, _, chunk)| ChunkId(*chunk)).collect();
    assert_eq!(ids, chunks);
}

#[test]
fn a_reader_of_the_views_sees_only_what_its_own_policies_let_it() {
    let mut w = world();
    let mine = bead(&mut w, &said_in("acme", "1", 0, "The demo is at 3pm."));
    let theirs = bead(
        &mut w,
        &said_in("other", "2", 5, "I heard the demo is at 4pm."),
    );
    judge(&mut w, &[("4pm", "3pm", "!contradicts")]);
    assert!(states(&w)[&mine].3, "the owner sees the dispute");

    let role = unique_name("cm_t_view_reader");
    let mut admin = w.db.connect();
    admin
        .batch_execute(&format!(
            "CREATE ROLE {role} NOLOGIN;
             GRANT USAGE ON SCHEMA core_memory TO {role};
             GRANT SELECT ON core_memory.bead_state, core_memory.bead_text,
                             core_memory.beads, core_memory.edges, core_memory.chunk_reads,
                             core_memory.chunks, core_memory.chunk_text
                TO {role};"
        ))
        .unwrap();
    let seen = |admin: &mut postgres::Client| -> (Vec<(Uuid, bool)>, i64) {
        let mut tx = admin.transaction().unwrap();
        tx.batch_execute(&format!("SET LOCAL ROLE {role}")).unwrap();
        let state = tx
            .query("SELECT bead_id, disputed FROM core_memory.bead_state", &[])
            .unwrap()
            .iter()
            .map(|r| (r.get(0), r.get(1)))
            .collect();
        let texts: i64 = tx
            .query_one("SELECT count(*) FROM core_memory.bead_text", &[])
            .unwrap()
            .get(0);
        tx.rollback().unwrap();
        (state, texts)
    };

    // A grant without a policy shows nothing: the views read as their
    // reader, and row security is on for every table underneath.
    assert_eq!(seen(&mut admin), (vec![], 0));

    // Its own policies let it read one scope.
    admin
        .batch_execute(&format!(
            "CREATE POLICY t_reader ON core_memory.beads FOR SELECT TO {role}
                 USING (scope = 'acme');
             CREATE POLICY t_reader ON core_memory.edges FOR SELECT TO {role}
                 USING (true);
             CREATE POLICY t_reader ON core_memory.chunk_reads FOR SELECT TO {role}
                 USING (scope = 'acme');
             CREATE POLICY t_reader ON core_memory.chunks FOR SELECT TO {role}
                 USING (true);
             CREATE POLICY t_reader ON core_memory.chunk_text FOR SELECT TO {role}
                 USING (scope = 'acme');"
        ))
        .unwrap();
    // It sees its scope's bead and text only. The other side of the dispute
    // is in a scope it may not read, so the view does not show it as
    // disputed: no view shows more than its tables would.
    assert_eq!(seen(&mut admin), (vec![(mine.0, false)], 1));
    assert!(!seen(&mut admin).0.iter().any(|(b, _)| *b == theirs.0));

    admin
        .batch_execute(&format!(
            "DROP POLICY t_reader ON core_memory.beads;
             DROP POLICY t_reader ON core_memory.edges;
             DROP POLICY t_reader ON core_memory.chunk_reads;
             DROP POLICY t_reader ON core_memory.chunks;
             DROP POLICY t_reader ON core_memory.chunk_text;
             DROP OWNED BY {role};
             DROP ROLE {role};"
        ))
        .unwrap();
}

#[test]
fn the_read_views_name_the_arrows_the_directory_flags() {
    let w = world();
    let mut admin = w.db.connect();
    let flagged = |admin: &mut postgres::Client, flag: &str| -> Vec<String> {
        admin
            .query(
                &format!("SELECT arrow FROM core_memory.arrows WHERE {flag} ORDER BY arrow"),
                &[],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    };
    assert_eq!(flagged(&mut admin, "ends_currency"), ["repl", "withdraws"]);
    assert_eq!(flagged(&mut admin, "disputes"), ["!contradicts"]);
    let view: String = admin
        .query_one(
            "SELECT pg_catalog.pg_get_viewdef('core_memory.bead_state'::regclass)",
            &[],
        )
        .unwrap()
        .get(0);
    for arrow in ["'repl'", "'withdraws'", "'!contradicts'"] {
        assert!(view.contains(arrow), "{arrow} in {view}");
    }
}
