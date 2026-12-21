//! Recall: the stored text that holds some words, and what a judge said of
//! how it relates.
//!
//! An answer carries what a source said, verbatim, chunk by chunk, with the
//! IDs and keys to find it again. It never carries a summary, and nothing a
//! model wrote stands in for the text. What a judge said comes as arrows of
//! its directory between the beads returned, and as whether each bead is
//! still current.
//!
//! What a judge said is a reading, made when the later of two beads was
//! stored and without the question that is asked now. It comes beside the
//! text and never instead of it: a match a judge ended is returned as any
//! match is, marked, with what the judge said replaced it. Only a source's
//! own later version of an event takes the earlier one out of an answer.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::event::{Actor, EventKey};
use crate::ids::{BeadId, ChunkId, EventId};
use crate::record::TimeBasis;
use crate::relation::{Arrow, BeadKind, EdgeType};
use crate::timestamp::Timestamp;

/// Matches returned when a request does not say how many.
pub const RECALL_DEFAULT_LIMIT: u32 = 10;
/// Most matches one answer returns.
pub const RECALL_MAX_LIMIT: u32 = 50;
/// Steps along the judge's arrows taken when a request does not say.
pub const RECALL_DEFAULT_FOLLOW: u32 = 1;
/// Most steps along the judge's arrows one request may take.
pub const RECALL_MAX_FOLLOW: u32 = 2;
/// Longest query, in bytes.
pub const RECALL_MAX_QUERY_BYTES: usize = 1_024;
/// Most scopes one request may name.
pub const RECALL_MAX_SCOPES: usize = 256;
/// Most sources one request may name, to search or to leave out.
pub const RECALL_MAX_SOURCES: usize = 32;
/// Most beads one answer returns that were reached along arrows rather
/// than matched.
pub const RECALL_MAX_LINKED: u32 = 100;
/// Most bytes of text one answer carries. A bead whose text would take it
/// past this comes without its text, marked.
pub const RECALL_MAX_TEXT_BYTES: u64 = 1 << 20;
/// Characters an answer written as text takes at most when the request
/// does not say. An agent's harness often keeps back a longer output and
/// shows the agent only its start.
pub const RECALL_TEXT_CHARS: u32 = 20_000;
/// The least a request may cap its answer at, in characters.
pub const RECALL_MIN_CHARS: u32 = 1_000;
/// The most a request may cap its answer at, in characters.
pub const RECALL_MAX_CHARS: u32 = 1_000_000;

/// Matches a search returns when a request does not say how many.
pub const SEARCH_DEFAULT_DEPTH: u32 = 200;
/// Most matches one search returns.
pub const SEARCH_MAX_DEPTH: u32 = 2_000;
/// Most chunks one search may be confined to: as many as a search returns.
pub const SEARCH_MAX_CHUNKS: usize = 2_000;

/// What to recall.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecallRequest {
    /// The words to look for, or a question in plain language. Words are
    /// compared as English stems, so `deadlines` finds `deadline`, and
    /// common words such as `the` are ignored. `match` says how many of
    /// the words a chunk must hold.
    ///
    /// Where the engine has an embedder, the same text is also the
    /// question whose meaning is looked for, however it is worded.
    pub query: String,
    /// How the words are matched. `any` if not given.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matching: Option<RecallMatch>,
    /// The scopes to search. Without it, every scope the caller may recall
    /// from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// Most matches to return, from 1 to 50. 10 if not given. A match
    /// whose source sent a later version of it gives its place to what
    /// stands in for it, or to the next match where that is in the answer
    /// already, unless `include_ended` asks for such matches too. A match
    /// a judge ended keeps its place, and what follows it takes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Steps to take along the judge's arrows from each match, from 0 to 2.
    /// 1 if not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow: Option<u32>,
    /// Also return matches whose source sent a later version of them,
    /// marked `revised`. Without it, such a match is answered by the
    /// version in force. A match a judge ended is returned either way.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub include_ended: bool,
    /// Search one way only: by the words, or by meaning. Without it the
    /// engine searches both ways where it can and by the words where it
    /// cannot, and the answer says which it did. `words` sends the query
    /// nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<RecallSearch>,
    /// The only sources to search, each by the `source_ns` its events
    /// came under, at most 32. Without it, every source of the scopes
    /// searched.
    ///
    /// With it, nothing of another source is searched, counted or weighed:
    /// the search is what it would be if the scopes held no other source.
    /// It confines the search and nothing else. The judge's arrows are
    /// followed wherever they lead, and what follows a match a judge
    /// ended, or stands in for one its source replaced, is returned
    /// whatever source it came from. A name no event came under matches
    /// nothing, without a word.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
    /// The sources to leave out of the search, as `sources` names the
    /// ones to keep to. A request names one list or the other, not both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except_sources: Option<Vec<String>>,
    /// Most characters the answer may take as it is sent, from 1,000 to
    /// 1,000,000. Without it an answer in JSON is whole, and one written
    /// as text takes at most 20,000.
    ///
    /// Whole beads are left out until the rest fits, never part of one.
    /// They are taken in the answer's order, matches first, and one that
    /// does not fit is passed over for those after it that do. `left_out`
    /// counts what was left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<u32>,
}

/// How a query's words are matched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecallMatch {
    /// A chunk matches if it holds any of the words. A chunk that holds
    /// more of them, or rarer ones, comes first: a word counts for more
    /// the fewer of the matching chunks hold it, so a chunk that holds
    /// every word is never placed below one that holds only some. Chunks
    /// that hold the same words come newest first. The query is read as
    /// plain text: quotation marks, `or` and `-` mean nothing.
    #[default]
    Any,
    /// A chunk matches only if it holds every word, and the chunks whose
    /// words stand closest together come first. The query is read as a
    /// web search reads it: `"quoted words"` must stand together, `or`
    /// between two words takes either, and `-word` leaves out what holds
    /// it.
    All,
}

/// One way to search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecallSearch {
    /// Chunks whose text holds the query's words.
    Words,
    /// Chunks whose vector is nearest the query's, whatever their words.
    Meaning,
}

/// Whether anything was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecallFound {
    /// At least one chunk holds the words.
    Matched,
    /// No chunk in the scopes searched holds the words.
    NoMatch,
    /// The query has no word to look for: only common words such as `the`,
    /// punctuation, or words to leave out. Nothing was searched.
    NoTerms,
    /// No search could be made: the one by meaning that the request asked
    /// for alone, or either of the two. `words` and `meaning` say why.
    /// Nothing was searched.
    NotSearched,
}

/// Whether an answer was searched for by its words, and if not, why not.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecallWords {
    /// The chunks of the scopes searched were looked through for the
    /// words.
    #[default]
    Used,
    /// The request asked for a search by meaning only.
    NotAsked,
    /// The query has no word to look for.
    NoTerms,
    /// Looking for the words ran past the time one search may take
    /// (`store.search_timeout_ms`). The answer was made without it.
    Unavailable,
}

/// Whether an answer was searched for by meaning, and if not, why not.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecallMeaning {
    /// The query was embedded and compared with the vectors of the scopes
    /// searched.
    Used,
    /// The request asked for the words only.
    #[default]
    NotAsked,
    /// The engine has no embedder.
    NotConfigured,
    /// The database cannot compare vectors: the `vector` extension is not
    /// installed, or the engine's role may not use it.
    NotInstalled,
    /// No scope searched holds a vector of the engine's embedder and still
    /// allows text to be sent to it. The query was sent nowhere.
    NoVectors,
    /// The query could not be compared in time: the embedder did not give
    /// it a vector, or comparing it ran past the time one search may take
    /// (`store.search_timeout_ms`). The answer was made without it.
    Unavailable,
}

/// How much of what was searched a search by meaning could reach.
///
/// Where `vectors` is the smaller number, the other beads could be found
/// by their words only: text that has no vector yet, a scope that does not
/// allow the embedder, or a tool call, which is never given one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct RecallCompared {
    /// The vectors the query's was compared with: one for each chunk that
    /// has one of the engine's embedder, in a scope that allows it.
    pub vectors: u64,
    /// The beads of messages and tool calls in the scopes searched.
    pub beads: u64,
}

/// Which search found a match.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchedBy {
    #[default]
    Words,
    Meaning,
    Both,
}

/// An answer to a [`RecallRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecallAnswer {
    pub found: RecallFound,
    /// The matches, best first, each followed by the current end of its
    /// chain if it is no longer current; then the beads reached along
    /// arrows, nearest first and, at one distance, newest first.
    pub beads: Vec<RecalledBead>,
    /// Every arrow a judge wrote between two of the beads returned.
    pub arrows: Vec<RecalledArrow>,
    /// Beads reached along arrows that were left out because the answer
    /// holds at most 100 of them.
    pub linked_omitted: u32,
    /// Whether the query was also searched for by meaning.
    #[serde(default)]
    pub meaning: RecallMeaning,
    /// Whether the query was searched for by its words.
    #[serde(default)]
    pub words: RecallWords,
    /// When the query was searched for by meaning, how much of what was
    /// searched that search could reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared: Option<RecallCompared>,
    /// What was left out to keep the answer within the request's
    /// `max_chars`. Not there when nothing was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<RecallLeftOut>,
}

/// How many beads an answer left out to stay within `max_chars`. They were
/// found, and a longer answer would hold them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
pub struct RecallLeftOut {
    /// Matches, and what stood in the place of one.
    pub matches: u32,
    /// Beads that follow a match or were reached along arrows. Those left
    /// out because an answer holds at most 100 are in `linked_omitted` and
    /// not here.
    pub linked: u32,
}

/// What to search for: the same search recall makes, read far deeper and
/// answered with IDs alone.
///
/// A search is for a caller that reads the store itself, such as a host
/// that joins the matches to the engine's tables in a query of its own. It
/// follows no arrows and returns no text, and a match that is no longer
/// current is returned as any other: `bead_state` says what is current.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    /// The words to look for, or a question in plain language, as in a
    /// [`RecallRequest`].
    pub query: String,
    /// How the words are matched. `any` if not given.
    #[serde(default, rename = "match", skip_serializing_if = "Option::is_none")]
    pub matching: Option<RecallMatch>,
    /// The scopes to search. Without it, every scope the caller may recall
    /// from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// Most matches to return, from 1 to 2000. 200 if not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// Search one way only: by the words, or by meaning. Without it both
    /// are searched where they can be. `words` sends the query nowhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<RecallSearch>,
    /// The chunks to search, at most 2000. Without it, every chunk of the
    /// scopes searched.
    ///
    /// With it, nothing outside these chunks is searched, counted or
    /// weighed: the answer is what it would be if the store held no other
    /// chunk. It only narrows. A chunk outside the scopes searched, one
    /// that was erased and one that never existed are all left out without
    /// a word, so the answer never says which IDs exist. A message's chunk
    /// has its bead's ID; `bead_text` lists the chunks of a tool call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunks: Option<Vec<ChunkId>>,
    /// The only sources to search, as in a [`RecallRequest`]. With
    /// `chunks` as well, a chunk is searched only if it is named and its
    /// source is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
    /// The sources to leave out, as in a [`RecallRequest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub except_sources: Option<Vec<String>>,
}

/// An answer to a [`SearchRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchAnswer {
    pub found: RecallFound,
    /// The matches, best first.
    pub hits: Vec<SearchHit>,
    /// How many beads hold a word of the query in all, when the words were
    /// searched. `hits` holds at most `depth` of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<u64>,
    /// Whether the query was searched for by meaning.
    #[serde(default)]
    pub meaning: RecallMeaning,
    /// Whether the query was searched for by its words.
    #[serde(default)]
    pub words: RecallWords,
    /// When the query was searched for by meaning, how much of what was
    /// searched that search could reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared: Option<RecallCompared>,
}

/// One match of a search: a live bead of a message or a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SearchHit {
    pub bead_id: BeadId,
    /// Orders the matches of one answer, and means nothing across answers.
    pub rank: f32,
    /// Which search found it.
    pub by: MatchedBy,
    /// The cosine distance between its vector and the query's, when it was
    /// found by meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distance: Option<f32>,
}

/// How a bead came into an answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "via", rename_all = "snake_case")]
pub enum RecallVia {
    /// Its text holds words of the query, or its vector is among the
    /// nearest to the query's, as `by` says. `rank` orders the matches of
    /// one answer and means nothing across answers. `distance` is the cosine distance
    /// between its vector and the query's, from 0 for the same direction
    /// to 2 for the opposite, when it was found by meaning.
    Match {
        rank: f32,
        #[serde(default)]
        by: MatchedBy,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        distance: Option<f32>,
    },
    /// It is the current end of the chain that replaced or withdrew a
    /// match, or of the versions its source replaced it with. After a
    /// match a judge ended it takes no place. For a match its source
    /// replaced it takes that match's place.
    Successor { of: BeadId },
    /// It was reached from a match along `steps` arrows. An arrow that
    /// waits for its check counts as one from a match: see `proposed`.
    Linked { steps: u32 },
}

/// One bead of an answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecalledBead {
    pub bead_id: BeadId,
    pub kind: BeadKind,
    /// The event the bead belongs to, and its key, scope included. A group
    /// a judge made has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<RecalledEvent>,
    pub time_at: Timestamp,
    pub time_basis: TimeBasis,
    #[serde(flatten)]
    pub via: RecallVia,
    /// No `repl` or `withdraws` arrow points at it, and its source has
    /// sent no later version of its event. A bead stays current until one
    /// of those ends it: a contradiction does not. Where it is false,
    /// `revised` says its source ended it and `ended_with` that a judge
    /// did.
    pub current: bool,
    /// The bead that ended it, when it is not current and that bead is in
    /// a scope the caller may recall from: the bead whose arrow ended it,
    /// or else the bead that stands in its place in the version its source
    /// replaced it with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_by: Option<BeadId>,
    /// The arrow a judge ended it with, `repl` or `withdraws`, when one
    /// did and the caller may recall from the scope of `ended_by`. It is
    /// what a judge read when the later bead was stored, without the
    /// question asked now: a reading to weigh against the text of both,
    /// which the answer carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_with: Option<Arrow>,
    /// Its source sent a later version of its event: one that names it as
    /// what it revises, or an edit of the same record. The source said so
    /// in the event's own fields; no model read it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub revised: bool,
    /// A judge said another current bead contradicts it, and both are
    /// current: the dispute is open.
    pub disputed: bool,
    /// What a judge's first read said later beads do to it, where the
    /// check that confirms or drops that has not been made: an arrow that
    /// would end it, or one that would open a dispute. Until the check is
    /// made nothing has changed. It is current, and not disputed on this
    /// account. Only beads in a scope the caller may recall from are
    /// named, and nothing is listed for a bead that is no longer current.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proposed: Vec<ProposedArrow>,
    /// The type the most recent read of its chunk gave, if that read gave
    /// one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub type_key: Option<String>,
    /// Its text, chunk by chunk in order: one chunk for a message's bead,
    /// every chunk of a tool call. None for a group.
    pub chunks: Vec<RecalledChunk>,
    /// The text was left out because the answer had no room for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text_omitted: bool,
}

/// An arrow a judge's first read gave that waits for its check. The check
/// is made later, with what was said meanwhile in view, and writes the
/// arrow or drops it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProposedArrow {
    /// The later bead the arrow is said of.
    pub from_bead: BeadId,
    /// `repl` or `withdraws`, which would end the bead, or `!contradicts`,
    /// which would put the two in dispute.
    pub arrow: Arrow,
}

/// The event a bead belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecalledEvent {
    pub event_id: EventId,
    pub key: EventKey,
    /// Who the source said produced the event, as it declared it: whose
    /// words the text is. None where the source named no one. It is what
    /// was declared, never read from the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<Actor>,
}

/// A chunk's text as the source wrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecalledChunk {
    pub chunk_id: ChunkId,
    pub ordinal: u32,
    pub text: String,
}

/// An arrow a judge wrote between two beads of an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RecalledArrow {
    /// The bead the arrow's forward name is said of. An arrow without a
    /// direction has its beads in ID order.
    pub from_bead: BeadId,
    pub to_bead: BeadId,
    pub arrow: Arrow,
    pub edge_type: EdgeType,
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use serde_json::json;

    #[test]
    fn a_request_names_only_known_fields_and_defaults_the_rest() {
        let request: RecallRequest = serde_json::from_value(json!({"query": "launch"})).unwrap();
        assert_eq!(request.scopes, None);
        assert_eq!(request.limit, None);
        assert_eq!(request.follow, None);
        assert!(!request.include_ended);
        assert!(
            serde_json::from_value::<RecallRequest>(json!({"query": "x", "summary": true}))
                .is_err()
        );
    }

    #[test]
    fn a_request_may_cap_its_answer_and_the_answer_counts_what_was_left_out() {
        let request: RecallRequest =
            serde_json::from_value(json!({"query": "launch", "max_chars": 16000})).unwrap();
        assert_eq!(request.max_chars, Some(16_000));
        // A request that sets no cap, and an answer that left nothing out,
        // are written as they were before there was one.
        let plain: RecallRequest = serde_json::from_value(json!({"query": "launch"})).unwrap();
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({"query": "launch"})
        );
        let whole = json!({
            "found": "matched", "beads": [], "arrows": [], "linked_omitted": 0,
            "meaning": "not_asked", "words": "used",
        });
        let answer: RecallAnswer = serde_json::from_value(whole.clone()).unwrap();
        assert_eq!(answer.left_out, None);
        assert_eq!(serde_json::to_value(&answer).unwrap(), whole);
        let cut = RecallAnswer {
            left_out: Some(RecallLeftOut {
                matches: 2,
                linked: 7,
            }),
            ..answer
        };
        assert_eq!(
            serde_json::to_value(&cut).unwrap()["left_out"],
            json!({"matches": 2, "linked": 7})
        );
    }

    #[test]
    fn a_request_may_ask_for_one_search_and_an_answer_says_which_were_made() {
        let request: RecallRequest =
            serde_json::from_value(json!({"query": "launch", "search": "meaning"})).unwrap();
        assert_eq!(request.search, Some(RecallSearch::Meaning));
        assert!(
            serde_json::from_value::<RecallRequest>(json!({"query": "x", "search": "both"}))
                .is_err()
        );
        // A request that names no search is written as it was before there
        // was a choice.
        let plain: RecallRequest = serde_json::from_value(json!({"query": "launch"})).unwrap();
        assert_eq!(plain.search, None);
        assert_eq!(
            serde_json::to_value(&plain).unwrap(),
            json!({"query": "launch"})
        );

        // A match says which search found it, and how near it was if by
        // meaning. An answer written before either was said still reads.
        let found = RecallVia::Match {
            rank: 0.5,
            by: MatchedBy::Both,
            distance: Some(0.25),
        };
        assert_eq!(
            serde_json::to_value(&found).unwrap(),
            json!({"via": "match", "rank": 0.5, "by": "both", "distance": 0.25})
        );
        let older: RecallVia =
            serde_json::from_value(json!({"via": "match", "rank": 0.5})).unwrap();
        assert_eq!(
            older,
            RecallVia::Match {
                rank: 0.5,
                by: MatchedBy::Words,
                distance: None
            }
        );
        let answer: RecallAnswer = serde_json::from_value(json!({
            "found": "not_searched", "beads": [], "arrows": [], "linked_omitted": 0,
            "meaning": "unavailable",
        }))
        .unwrap();
        assert_eq!(
            (answer.found, answer.meaning),
            (RecallFound::NotSearched, RecallMeaning::Unavailable)
        );
        let older: RecallAnswer = serde_json::from_value(json!({
            "found": "matched", "beads": [], "arrows": [], "linked_omitted": 0,
        }))
        .unwrap();
        assert_eq!(older.meaning, RecallMeaning::NotAsked);
    }

    #[test]
    fn a_request_may_say_how_words_match_and_an_answer_says_what_was_searched() {
        let request: RecallRequest =
            serde_json::from_value(json!({"query": "launch date", "match": "all"})).unwrap();
        assert_eq!(request.matching, Some(RecallMatch::All));
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({"query": "launch date", "match": "all"})
        );
        assert!(
            serde_json::from_value::<RecallRequest>(json!({"query": "x", "match": "phrase"}))
                .is_err()
        );
        let plain: RecallRequest = serde_json::from_value(json!({"query": "launch"})).unwrap();
        assert_eq!(plain.matching, None);

        let answer: RecallAnswer = serde_json::from_value(json!({
            "found": "matched", "beads": [], "arrows": [], "linked_omitted": 0,
            "meaning": "used", "words": "unavailable",
            "compared": {"vectors": 4, "beads": 9},
        }))
        .unwrap();
        assert_eq!(answer.words, RecallWords::Unavailable);
        assert_eq!(
            answer.compared,
            Some(RecallCompared {
                vectors: 4,
                beads: 9
            })
        );
        // An answer written before either was said still reads, and one
        // that was not searched by meaning carries no count.
        let older: RecallAnswer = serde_json::from_value(json!({
            "found": "matched", "beads": [], "arrows": [], "linked_omitted": 0,
        }))
        .unwrap();
        assert_eq!((older.words, older.compared), (RecallWords::Used, None));
        assert!(
            serde_json::to_value(&older)
                .unwrap()
                .get("compared")
                .is_none()
        );
    }

    #[test]
    fn a_search_request_and_its_answer_are_ids_and_ranks_alone() {
        let request: SearchRequest = serde_json::from_value(
            json!({"query": "launch date", "depth": 500, "match": "all", "search": "words"}),
        )
        .unwrap();
        assert_eq!(
            (request.depth, request.matching, request.search),
            (Some(500), Some(RecallMatch::All), Some(RecallSearch::Words))
        );
        assert_eq!(request.chunks, None);
        assert!(
            serde_json::to_value(&request)
                .unwrap()
                .get("chunks")
                .is_none()
        );
        // The chunks to search are IDs, and anything else is refused.
        let confined: SearchRequest = serde_json::from_value(json!({
            "query": "launch date",
            "chunks": ["00000000-0000-0000-0000-000000000000"]
        }))
        .unwrap();
        assert_eq!(confined.chunks, Some(vec![ChunkId(uuid::Uuid::nil())]));
        assert!(
            serde_json::from_value::<SearchRequest>(json!({"query": "x", "chunks": ["acme"]}))
                .is_err()
        );
        // A search follows no arrows and asks for no ended matches: those
        // are a recall's to ask for.
        for not_a_search in ["follow", "include_ended", "limit"] {
            assert!(
                serde_json::from_value::<SearchRequest>(json!({"query": "x", not_a_search: 1}))
                    .is_err(),
                "{not_a_search}"
            );
        }
        let answer = SearchAnswer {
            found: RecallFound::Matched,
            hits: vec![SearchHit {
                bead_id: BeadId(uuid::Uuid::nil()),
                rank: 2.5,
                by: MatchedBy::Words,
                distance: None,
            }],
            matched: Some(841),
            meaning: RecallMeaning::NotAsked,
            words: RecallWords::Used,
            compared: None,
        };
        assert_eq!(
            serde_json::to_value(&answer).unwrap(),
            json!({
                "found": "matched",
                "hits": [{"bead_id": "00000000-0000-0000-0000-000000000000",
                          "rank": 2.5, "by": "words"}],
                "matched": 841, "meaning": "not_asked", "words": "used",
            })
        );
    }

    #[test]
    fn a_bead_says_how_it_came_into_the_answer() {
        let bead = RecalledBead {
            bead_id: BeadId(uuid::Uuid::nil()),
            kind: BeadKind::Chunk,
            event: None,
            time_at: Timestamp::from_unix_millis(0),
            time_basis: TimeBasis::Captured,
            via: RecallVia::Linked { steps: 2 },
            current: true,
            ended_by: None,
            ended_with: None,
            revised: false,
            disputed: false,
            proposed: Vec::new(),
            type_key: None,
            chunks: Vec::new(),
            text_omitted: false,
        };
        let value = serde_json::to_value(&bead).unwrap();
        assert_eq!(value["via"], "linked");
        assert_eq!(value["steps"], 2);
        assert!(value.get("text_omitted").is_none());
        // Said only of a bead whose source revised it, so an answer written
        // before the key existed reads as it did. So is the arrow a judge
        // ended a bead with.
        assert!(value.get("revised").is_none());
        assert!(value.get("ended_with").is_none());
        // And only of a bead an arrow waits on.
        assert!(value.get("proposed").is_none());
        let back: RecalledBead = serde_json::from_value(value).unwrap();
        assert_eq!(back, bead);

        let waited_on = RecalledBead {
            proposed: vec![ProposedArrow {
                from_bead: BeadId(uuid::Uuid::max()),
                arrow: Arrow::Replaces,
            }],
            ..bead.clone()
        };
        let value = serde_json::to_value(&waited_on).unwrap();
        assert_eq!(value["current"], true);
        assert_eq!(value["proposed"][0]["arrow"], "repl");
        let back: RecalledBead = serde_json::from_value(value).unwrap();
        assert_eq!(back, waited_on);

        // A bead a judge ended names the bead and the arrow, by the arrow's
        // key in the directory.
        let ended = RecalledBead {
            via: RecallVia::Match {
                rank: 1.0,
                by: MatchedBy::Words,
                distance: None,
            },
            current: false,
            ended_by: Some(BeadId(uuid::Uuid::nil())),
            ended_with: Some(Arrow::from_name("repl").unwrap()),
            ..bead
        };
        let value = serde_json::to_value(&ended).unwrap();
        assert_eq!(value["via"], "match");
        assert_eq!(value["current"], false);
        assert_eq!(value["ended_with"], "repl");
        let back: RecalledBead = serde_json::from_value(value).unwrap();
        assert_eq!(back, ended);
    }

    #[test]
    fn an_event_says_who_produced_it_only_where_the_source_did() {
        let key = EventKey {
            scope: "acme".to_owned(),
            source_ns: "chat".to_owned(),
            external_id: "m1".to_owned(),
            revision: None,
        };
        let said = RecalledEvent {
            event_id: EventId(uuid::Uuid::nil()),
            key: key.clone(),
            actor: Some(Actor {
                id: "U1".to_owned(),
                kind: "human".to_owned(),
                role: Some("user".to_owned()),
            }),
        };
        let value = serde_json::to_value(&said).unwrap();
        assert_eq!(
            value["actor"],
            json!({"id": "U1", "kind": "human", "role": "user"})
        );
        assert_eq!(
            serde_json::from_value::<RecalledEvent>(value).unwrap(),
            said
        );

        // An event whose source named no one has no `actor` key, and an
        // answer written before the key existed reads the same way.
        let unsaid = RecalledEvent {
            event_id: EventId(uuid::Uuid::nil()),
            key,
            actor: None,
        };
        let value = serde_json::to_value(&unsaid).unwrap();
        assert!(value.get("actor").is_none());
        assert_eq!(
            serde_json::from_value::<RecalledEvent>(value).unwrap(),
            unsaid
        );
    }
}
