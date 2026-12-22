//! Recall: what a caller may ask the store for.
//!
//! The store answers a [`RecallQuery`] with one read on one snapshot (see
//! [`crate::store::Store::recall`]). This module turns a caller's
//! [`RecallRequest`] into a query, or refuses it. A refusal never repeats
//! what the caller sent: a query may be words of what a source said.

use std::collections::BTreeSet;

use core_memory_contract::{
    ChunkId, RECALL_DEFAULT_FOLLOW, RECALL_DEFAULT_LIMIT, RECALL_MAX_CHARS, RECALL_MAX_FOLLOW,
    RECALL_MAX_LIMIT, RECALL_MAX_QUERY_BYTES, RECALL_MAX_SCOPES, RECALL_MAX_SOURCES,
    RECALL_MIN_CHARS, RecallAnswer, RecallMatch, RecallMeaning, RecallRequest, RecallSearch,
    SEARCH_DEFAULT_DEPTH, SEARCH_MAX_CHUNKS, SEARCH_MAX_DEPTH, SearchAnswer, SearchRequest,
    Sha256Digest,
};

use crate::engine::{Engine, ScopeGrants};
use crate::error::StoreError;
use crate::model::EmbedTransport;
use crate::store::{MeaningReady, Store};

/// Longest scope name, as the store's own table allows.
const MAX_SCOPE_BYTES: usize = 512;
/// Longest source name: an identifier of an event, as the contract bounds
/// one.
const MAX_SOURCE_BYTES: usize = 512;

/// A request that may be answered.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallQuery {
    /// The words, trimmed.
    pub query: String,
    /// How many of the words a chunk must hold, and so how the query is
    /// read.
    pub matching: RecallMatch,
    /// The scopes searched, and the only scopes whose beads the answer may
    /// hold.
    pub scopes: ScopeGrants,
    pub limit: u32,
    pub follow: u32,
    pub include_ended: bool,
    /// Which ways the caller wants searched.
    pub search: Search,
    /// The sources searched. They confine the search and nothing else:
    /// arrows are followed, and an ended match is stood in for, whatever
    /// source the bead they lead to came from.
    pub sources: Sources,
    /// The query as a vector to search by meaning with, or why there is
    /// none. A request never carries one: [`Engine::recall`] has the
    /// engine's embedder make it.
    pub meaning: MeaningLeg,
}

/// A search that may be answered: a recall's search alone, read as deep
/// as `depth`, with no arrows followed and no text returned.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchQuery {
    /// The words, trimmed.
    pub query: String,
    pub matching: RecallMatch,
    /// The scopes searched, and the only scopes whose beads the answer may
    /// name.
    pub scopes: ScopeGrants,
    /// Most matches to return.
    pub depth: u32,
    pub search: Search,
    /// The only chunks searched, each once, if the caller named any. They
    /// narrow the scopes and never add to them: a chunk of a scope that is
    /// not searched is not searched either.
    pub chunks: Option<Vec<ChunkId>>,
    /// The sources searched. With `chunks`, a chunk is searched only if it
    /// is named and its source is searched.
    pub sources: Sources,
    /// As in a [`RecallQuery`]: [`Engine::search`] has the engine's
    /// embedder make it.
    pub meaning: MeaningLeg,
}

/// Which sources a search reads, each named by the `source_ns` its events
/// came under.
///
/// A search kept to some sources, or kept from some, is the search of a
/// store that holds no others: which chunks match, how much each word
/// counts and how many matched are worked out from what is searched. The
/// names are sorted and each is held once, so two requests that name the
/// same sources make the same query.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Sources {
    /// Every source of the scopes searched.
    #[default]
    All,
    /// These sources and no other.
    Only(Vec<String>),
    /// Every source but these.
    Except(Vec<String>),
}

impl Sources {
    /// The sources searched as two lists a statement can take: the only
    /// ones, and the ones left out. At most one of the two is some.
    pub fn lists(&self) -> (Option<&[String]>, Option<&[String]>) {
        match self {
            Sources::All => (None, None),
            Sources::Only(only) => (Some(only), None),
            Sources::Except(except) => (None, Some(except)),
        }
    }
}

/// Which ways a query is searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Search {
    /// By the words and by meaning, as far as meaning can be searched.
    Both,
    /// By the words only. The query is sent nowhere.
    Words,
    /// By meaning only.
    Meaning,
}

/// The search by meaning a query gets.
#[derive(Debug, Clone, PartialEq)]
pub enum MeaningLeg {
    /// Compare this vector with the stored ones.
    Vector(QuestionVector),
    /// None, and why. Never [`RecallMeaning::Used`].
    Without(RecallMeaning),
}

/// A query as its embedder's vector.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestionVector {
    pub vector: Vec<f32>,
    /// The embedder that made it. Only vectors it made are compared.
    pub embedder_rev: Sha256Digest,
    /// Where the embedder sends text. Only vectors of scopes that allow it
    /// now are compared.
    pub destination: String,
    /// The farthest a chunk's vector may be and still match, as a cosine
    /// distance, if the embedder sets a limit.
    pub max_distance: Option<f32>,
}

/// Why a request is not answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RecallRefusal {
    #[error("the query has no words")]
    EmptyQuery,
    #[error("the query is longer than {RECALL_MAX_QUERY_BYTES} bytes")]
    QueryTooLong,
    #[error("the query holds a control character")]
    QueryControl,
    #[error("limit must be between 1 and {RECALL_MAX_LIMIT}")]
    Limit,
    #[error("follow must be between 0 and {RECALL_MAX_FOLLOW}")]
    Follow,
    #[error("max_chars must be between {RECALL_MIN_CHARS} and {RECALL_MAX_CHARS}")]
    MaxChars,
    #[error("depth must be between 1 and {SEARCH_MAX_DEPTH}")]
    Depth,
    #[error("chunks must name between 1 and {SEARCH_MAX_CHUNKS} chunks")]
    Chunks,
    #[error(
        "sources or except_sources, one of the two and not both, must name between 1 and \
         {RECALL_MAX_SOURCES} sources, each of at most {MAX_SOURCE_BYTES} bytes and without \
         control characters"
    )]
    Sources,
    #[error(
        "scopes must name between 1 and {RECALL_MAX_SCOPES} scopes, each of at most \
         {MAX_SCOPE_BYTES} bytes and without control characters"
    )]
    Scopes,
    #[error("the caller may not recall from every scope it named")]
    ScopeNotGranted,
    #[error("the caller may not recall from any scope")]
    NothingGranted,
}

impl RecallRefusal {
    /// The refusal as a code for an API's answer.
    pub fn code(self) -> &'static str {
        match self {
            RecallRefusal::EmptyQuery => "empty_query",
            RecallRefusal::QueryTooLong => "query_too_long",
            RecallRefusal::QueryControl => "query_control_character",
            RecallRefusal::Limit => "bad_limit",
            RecallRefusal::Follow => "bad_follow",
            RecallRefusal::MaxChars => "bad_max_chars",
            RecallRefusal::Depth => "bad_depth",
            RecallRefusal::Chunks => "bad_chunks",
            RecallRefusal::Sources => "bad_sources",
            RecallRefusal::Scopes => "bad_scopes",
            RecallRefusal::ScopeNotGranted => "scope_not_granted",
            RecallRefusal::NothingGranted => "recall_not_granted",
        }
    }

    /// Whether the caller's grants refused it, rather than its request.
    pub fn is_forbidden(self) -> bool {
        matches!(
            self,
            RecallRefusal::ScopeNotGranted | RecallRefusal::NothingGranted
        )
    }
}

fn has_control(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
}

/// The words a request asks for, trimmed, or why they are refused.
pub(crate) fn words(query: &str) -> Result<&str, RecallRefusal> {
    let query = query.trim();
    if query.is_empty() {
        return Err(RecallRefusal::EmptyQuery);
    }
    if query.len() > RECALL_MAX_QUERY_BYTES {
        return Err(RecallRefusal::QueryTooLong);
    }
    if has_control(query) {
        return Err(RecallRefusal::QueryControl);
    }
    Ok(query)
}

/// The scopes a request searches: those it names, if the caller may
/// recall from each, or every scope the caller may recall from.
pub(crate) fn scopes_of(
    named: &Option<Vec<String>>,
    may: &ScopeGrants,
) -> Result<ScopeGrants, RecallRefusal> {
    match named {
        None => match may {
            ScopeGrants::Only(none) if none.is_empty() => Err(RecallRefusal::NothingGranted),
            granted => Ok(granted.clone()),
        },
        Some(named) => {
            if named.is_empty()
                || named.len() > RECALL_MAX_SCOPES
                || named.iter().any(|s| {
                    s.is_empty() || s.len() > MAX_SCOPE_BYTES || s.chars().any(char::is_control)
                })
            {
                return Err(RecallRefusal::Scopes);
            }
            if !named.iter().all(|s| may.allows(s)) {
                return Err(RecallRefusal::ScopeNotGranted);
            }
            Ok(ScopeGrants::Only(
                named.iter().cloned().collect::<BTreeSet<_>>(),
            ))
        }
    }
}

/// The sources a request searches. An empty list could be read as "no
/// source" or as "no list", which searches every source, and both lists at
/// once could be read two ways as well: each is refused, as an empty list
/// of scopes is.
fn sources_of(
    only: &Option<Vec<String>>,
    except: &Option<Vec<String>>,
) -> Result<Sources, RecallRefusal> {
    let list = |named: &Vec<String>| {
        if named.is_empty()
            || named.len() > RECALL_MAX_SOURCES
            || named.iter().any(|s| {
                s.is_empty() || s.len() > MAX_SOURCE_BYTES || s.chars().any(char::is_control)
            })
        {
            return Err(RecallRefusal::Sources);
        }
        Ok(named
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>())
    };
    match (only, except) {
        (None, None) => Ok(Sources::All),
        (Some(only), None) => Ok(Sources::Only(list(only)?)),
        (None, Some(except)) => Ok(Sources::Except(list(except)?)),
        (Some(_), Some(_)) => Err(RecallRefusal::Sources),
    }
}

/// The ways a request asks to be searched, and the search by meaning it
/// has until an engine with an embedder says otherwise.
pub(crate) fn ways(search: Option<RecallSearch>) -> (Search, MeaningLeg) {
    let search = match search {
        None => Search::Both,
        Some(RecallSearch::Words) => Search::Words,
        Some(RecallSearch::Meaning) => Search::Meaning,
    };
    let meaning = MeaningLeg::Without(match search {
        Search::Words => RecallMeaning::NotAsked,
        Search::Both | Search::Meaning => RecallMeaning::NotConfigured,
    });
    (search, meaning)
}

impl RecallQuery {
    /// The query a caller who may recall from `may` asked for, or why it
    /// is refused. Without scopes named, every scope it may recall from is
    /// searched. The request's `max_chars` is checked here with the rest
    /// and is no part of the query: see [`Engine::recall`].
    pub fn from_request(request: &RecallRequest, may: &ScopeGrants) -> Result<Self, RecallRefusal> {
        let query = words(&request.query)?;
        let limit = request.limit.unwrap_or(RECALL_DEFAULT_LIMIT);
        if limit == 0 || limit > RECALL_MAX_LIMIT {
            return Err(RecallRefusal::Limit);
        }
        let follow = request.follow.unwrap_or(RECALL_DEFAULT_FOLLOW);
        if follow > RECALL_MAX_FOLLOW {
            return Err(RecallRefusal::Follow);
        }
        if request
            .max_chars
            .is_some_and(|most| !(RECALL_MIN_CHARS..=RECALL_MAX_CHARS).contains(&most))
        {
            return Err(RecallRefusal::MaxChars);
        }
        let sources = sources_of(&request.sources, &request.except_sources)?;
        let scopes = scopes_of(&request.scopes, may)?;
        let (search, meaning) = ways(request.search);
        Ok(Self {
            query: query.to_string(),
            matching: request.matching.unwrap_or_default(),
            scopes,
            limit,
            follow,
            include_ended: request.include_ended,
            search,
            sources,
            meaning,
        })
    }
}

impl SearchQuery {
    /// The search a caller who may recall from `may` asked for, or why it
    /// is refused. Its rules are a recall's.
    pub fn from_request(request: &SearchRequest, may: &ScopeGrants) -> Result<Self, RecallRefusal> {
        let query = words(&request.query)?;
        let depth = request.depth.unwrap_or(SEARCH_DEFAULT_DEPTH);
        if depth == 0 || depth > SEARCH_MAX_DEPTH {
            return Err(RecallRefusal::Depth);
        }
        // An empty list could be read as "search nothing" or as "no list",
        // which searches everything. It is refused, as an empty list of
        // scopes is.
        let chunks = match &request.chunks {
            None => None,
            Some(named) if named.is_empty() || named.len() > SEARCH_MAX_CHUNKS => {
                return Err(RecallRefusal::Chunks);
            }
            Some(named) => Some(
                named
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            ),
        };
        let sources = sources_of(&request.sources, &request.except_sources)?;
        let scopes = scopes_of(&request.scopes, may)?;
        let (search, meaning) = ways(request.search);
        Ok(Self {
            query: query.to_string(),
            matching: request.matching.unwrap_or_default(),
            scopes,
            depth,
            search,
            chunks,
            sources,
            meaning,
        })
    }
}

impl Engine {
    /// Answers a query: by its words, and by its meaning where this engine
    /// has an embedder, `ask` reaches it, and the scopes searched hold
    /// vectors to compare with.
    ///
    /// The query is the caller's own text, not stored text, so it is sent
    /// to the embedder without a receipt. It is sent only when a scope
    /// that would be searched holds vectors of this embedder, of a source
    /// that would be searched, and allows its destination now, and never
    /// when the caller asked for the words only. An embedder that does not answer is asked again, up to
    /// `embedder.question_attempts` times in all; then the answer is made
    /// from the words alone and says so. A failure that would repeat, such
    /// as a key the provider turns down, is not asked again.
    ///
    /// The answer is whole. How long it is depends on the form it is sent
    /// in, so a request's `max_chars` is for whoever sends it to apply,
    /// with [`AnswerForm::fit`](crate::AnswerForm::fit).
    pub fn recall(
        &self,
        store: &mut dyn Store,
        ask: Option<&dyn EmbedTransport>,
        mut query: RecallQuery,
    ) -> Result<RecallAnswer, StoreError> {
        if query.search != Search::Words {
            query.meaning = self.meaning_leg(
                store,
                ask,
                &query.scopes,
                None,
                &query.sources,
                &query.query,
            )?;
        }
        store.recall(&query)
    }

    /// Answers a search: a recall's search alone, on a recall's terms for
    /// the query and the embedder, read as deep as the query asks and
    /// answered with IDs.
    pub fn search(
        &self,
        store: &mut dyn Store,
        ask: Option<&dyn EmbedTransport>,
        mut query: SearchQuery,
    ) -> Result<SearchAnswer, StoreError> {
        if query.search != Search::Words {
            query.meaning = self.meaning_leg(
                store,
                ask,
                &query.scopes,
                query.chunks.as_deref(),
                &query.sources,
                &query.query,
            )?;
        }
        store.search(&query)
    }

    /// The search by meaning a query gets from this engine: the query as
    /// its embedder's vector, or why there is none. A query confined to
    /// `chunks`, or to some sources, is sent to the embedder only if a
    /// chunk it would search has a vector to compare it with.
    fn meaning_leg(
        &self,
        store: &mut dyn Store,
        ask: Option<&dyn EmbedTransport>,
        scopes: &ScopeGrants,
        chunks: Option<&[ChunkId]>,
        sources: &Sources,
        text: &str,
    ) -> Result<MeaningLeg, StoreError> {
        let (Some(embedder), Some(ask)) = (&self.embedder, ask) else {
            return Ok(MeaningLeg::Without(RecallMeaning::NotConfigured));
        };
        let ready = store.meaning_ready(
            scopes,
            chunks,
            sources,
            &embedder.destination,
            &embedder.embedder_ref.binding_rev,
        )?;
        Ok(match ready {
            MeaningReady::NoVectorType => MeaningLeg::Without(RecallMeaning::NotInstalled),
            MeaningReady::NoVectors => MeaningLeg::Without(RecallMeaning::NoVectors),
            MeaningReady::Ready => match embedder.question(ask, text) {
                Some(vector) => MeaningLeg::Vector(QuestionVector {
                    vector,
                    embedder_rev: embedder.embedder_ref.binding_rev,
                    destination: embedder.destination.clone(),
                    max_distance: embedder.settings.max_distance,
                }),
                None => MeaningLeg::Without(RecallMeaning::Unavailable),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn request(query: &str) -> RecallRequest {
        RecallRequest {
            query: query.into(),
            scopes: None,
            limit: None,
            follow: None,
            include_ended: false,
            search: None,
            matching: None,
            sources: None,
            except_sources: None,
            max_chars: None,
        }
    }

    fn only(scopes: &[&str]) -> ScopeGrants {
        ScopeGrants::Only(scopes.iter().map(|s| (*s).to_string()).collect())
    }

    #[test]
    fn a_request_takes_the_defaults_and_the_callers_scopes() {
        let q = RecallQuery::from_request(&request("  launch date \n"), &only(&["acme"])).unwrap();
        assert_eq!(q.query, "launch date");
        assert_eq!(q.scopes, only(&["acme"]));
        assert_eq!(
            (q.limit, q.follow),
            (RECALL_DEFAULT_LIMIT, RECALL_DEFAULT_FOLLOW)
        );
        assert!(!q.include_ended);
        // Any word matches unless the request asks for all of them.
        assert_eq!(q.matching, RecallMatch::Any);
        let all = RecallRequest {
            matching: Some(RecallMatch::All),
            ..request("launch date")
        };
        let q = RecallQuery::from_request(&all, &only(&["acme"])).unwrap();
        assert_eq!(q.matching, RecallMatch::All);
    }

    #[test]
    fn what_cannot_be_answered_is_refused_without_repeating_it() {
        let all = ScopeGrants::All;
        let refused =
            |r: &RecallRequest, may: &ScopeGrants| RecallQuery::from_request(r, may).unwrap_err();
        assert_eq!(refused(&request("   "), &all), RecallRefusal::EmptyQuery);
        let long = "a".repeat(RECALL_MAX_QUERY_BYTES + 1);
        assert_eq!(refused(&request(&long), &all), RecallRefusal::QueryTooLong);
        assert_eq!(
            refused(&request("launch\u{0}date"), &all),
            RecallRefusal::QueryControl
        );
        for limit in [0, RECALL_MAX_LIMIT + 1] {
            let r = RecallRequest {
                limit: Some(limit),
                ..request("launch")
            };
            assert_eq!(refused(&r, &all), RecallRefusal::Limit);
        }
        let r = RecallRequest {
            follow: Some(RECALL_MAX_FOLLOW + 1),
            ..request("launch")
        };
        assert_eq!(refused(&r, &all), RecallRefusal::Follow);
        for max_chars in [0, RECALL_MIN_CHARS - 1, RECALL_MAX_CHARS + 1] {
            let r = RecallRequest {
                max_chars: Some(max_chars),
                ..request("launch")
            };
            assert_eq!(refused(&r, &all), RecallRefusal::MaxChars);
        }
        for scopes in [vec![], vec![String::new()], vec!["a\u{7}".to_string()]] {
            let r = RecallRequest {
                scopes: Some(scopes),
                ..request("launch")
            };
            assert_eq!(refused(&r, &all), RecallRefusal::Scopes);
        }
        let r = RecallRequest {
            scopes: Some(vec!["acme".into(), "secret-scope".into()]),
            ..request("launch")
        };
        let refusal = refused(&r, &only(&["acme"]));
        assert_eq!(refusal, RecallRefusal::ScopeNotGranted);
        assert!(refusal.is_forbidden());
        assert!(!refusal.to_string().contains("secret"));
        assert_eq!(
            refused(&request("launch"), &only(&[])),
            RecallRefusal::NothingGranted
        );
    }

    #[test]
    fn a_search_is_asked_on_a_recalls_terms_and_as_deep_as_two_thousand() {
        let search = |depth: Option<u32>| SearchRequest {
            query: " launch date ".into(),
            matching: None,
            scopes: None,
            depth,
            search: Some(RecallSearch::Words),
            chunks: None,
            sources: None,
            except_sources: None,
        };
        let q = SearchQuery::from_request(&search(None), &only(&["acme"])).unwrap();
        assert_eq!(
            (q.query.as_str(), q.depth, q.matching, q.search),
            (
                "launch date",
                SEARCH_DEFAULT_DEPTH,
                RecallMatch::Any,
                Search::Words
            )
        );
        assert_eq!(q.scopes, only(&["acme"]));
        let deep = SearchQuery::from_request(&search(Some(SEARCH_MAX_DEPTH)), &ScopeGrants::All);
        assert_eq!(deep.unwrap().depth, SEARCH_MAX_DEPTH);
        for depth in [0, SEARCH_MAX_DEPTH + 1] {
            let refused = SearchQuery::from_request(&search(Some(depth)), &ScopeGrants::All);
            assert_eq!(refused.unwrap_err(), RecallRefusal::Depth);
        }
        assert_eq!(RecallRefusal::Depth.code(), "bad_depth");
        // The same scopes rule as a recall.
        let elsewhere = SearchRequest {
            scopes: Some(vec!["secret-scope".into()]),
            ..search(None)
        };
        assert_eq!(
            SearchQuery::from_request(&elsewhere, &only(&["acme"])).unwrap_err(),
            RecallRefusal::ScopeNotGranted
        );
        assert_eq!(
            SearchQuery::from_request(&search(None), &only(&[])).unwrap_err(),
            RecallRefusal::NothingGranted
        );
    }

    #[test]
    fn a_request_may_keep_to_some_sources_or_leave_some_out_and_never_both() {
        let names = |names: &[&str]| Some(names.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let recall = |only: Option<Vec<String>>, except: Option<Vec<String>>| {
            RecallQuery::from_request(
                &RecallRequest {
                    sources: only,
                    except_sources: except,
                    ..request("launch date")
                },
                &ScopeGrants::All,
            )
        };
        let search = |only: Option<Vec<String>>, except: Option<Vec<String>>| {
            SearchQuery::from_request(
                &SearchRequest {
                    query: "launch date".into(),
                    matching: None,
                    scopes: None,
                    depth: None,
                    search: None,
                    chunks: None,
                    sources: only,
                    except_sources: except,
                },
                &ScopeGrants::All,
            )
        };
        // Without either list, every source is searched.
        assert_eq!(recall(None, None).unwrap().sources, Sources::All);
        assert_eq!(search(None, None).unwrap().sources, Sources::All);
        // Each source is named once, in one order, however it was asked.
        let notes = names(&["harness/memory", "docs", "harness/memory"]);
        let once = vec!["docs".to_string(), "harness/memory".to_string()];
        assert_eq!(
            recall(notes.clone(), None).unwrap().sources,
            Sources::Only(once.clone())
        );
        assert_eq!(
            search(None, notes.clone()).unwrap().sources,
            Sources::Except(once.clone())
        );
        assert_eq!(
            Sources::Only(once.clone()).lists(),
            (Some(once.as_slice()), None)
        );
        assert_eq!(
            Sources::Except(once.clone()).lists(),
            (None, Some(once.as_slice()))
        );
        assert_eq!(Sources::All.lists(), (None, None));
        // As many as the limit, and not one more.
        let many = |n: usize| Some((0..n).map(|i| format!("s{i}")).collect::<Vec<_>>());
        assert!(recall(many(RECALL_MAX_SOURCES), None).is_ok());
        // What could be read two ways is refused: no source named, both
        // lists at once, and a name that could not be a source's.
        for (only, except) in [
            (names(&[]), None),
            (None, names(&[])),
            (names(&["docs"]), names(&["chat"])),
            (many(RECALL_MAX_SOURCES + 1), None),
            (names(&[""]), None),
            (None, names(&["a\u{7}b"])),
            (Some(vec!["x".repeat(MAX_SOURCE_BYTES + 1)]), None),
        ] {
            assert_eq!(
                recall(only.clone(), except.clone()).unwrap_err(),
                RecallRefusal::Sources
            );
            assert_eq!(search(only, except).unwrap_err(), RecallRefusal::Sources);
        }
        assert_eq!(RecallRefusal::Sources.code(), "bad_sources");
        assert!(!RecallRefusal::Sources.is_forbidden());
        // A refusal never repeats a name it was sent.
        assert!(!RecallRefusal::Sources.to_string().contains("docs"));
    }

    #[test]
    fn a_search_may_be_confined_to_chunks_and_an_empty_list_is_refused() {
        let chunk = |n: u128| format!("{n:032x}").parse::<ChunkId>().unwrap();
        let confined = |chunks: Vec<ChunkId>| SearchRequest {
            query: "launch date".into(),
            matching: None,
            scopes: None,
            depth: None,
            search: None,
            chunks: Some(chunks),
            sources: None,
            except_sources: None,
        };
        let unconfined = SearchRequest {
            chunks: None,
            ..confined(vec![])
        };
        let q = SearchQuery::from_request(&unconfined, &ScopeGrants::All).unwrap();
        assert_eq!(q.chunks, None);
        // Each chunk is searched once, however often it was named.
        let q = SearchQuery::from_request(
            &confined(vec![chunk(2), chunk(1), chunk(2)]),
            &ScopeGrants::All,
        )
        .unwrap();
        assert_eq!(q.chunks, Some(vec![chunk(1), chunk(2)]));
        let most: Vec<ChunkId> = (0..SEARCH_MAX_CHUNKS as u128).map(chunk).collect();
        let q = SearchQuery::from_request(&confined(most.clone()), &ScopeGrants::All).unwrap();
        assert_eq!(q.chunks.map(|c| c.len()), Some(SEARCH_MAX_CHUNKS));
        // No chunks could mean nothing or everything, and one too many is
        // more than a search returns.
        let mut too_many = most;
        too_many.push(chunk(u128::MAX));
        for chunks in [vec![], too_many] {
            let refused = SearchQuery::from_request(&confined(chunks), &ScopeGrants::All);
            assert_eq!(refused.unwrap_err(), RecallRefusal::Chunks);
        }
        assert_eq!(RecallRefusal::Chunks.code(), "bad_chunks");
        assert!(!RecallRefusal::Chunks.is_forbidden());
        // Naming chunks does not stand in for the right to a scope.
        assert_eq!(
            SearchQuery::from_request(&confined(vec![chunk(1)]), &only(&[])).unwrap_err(),
            RecallRefusal::NothingGranted
        );
    }

    #[test]
    fn named_scopes_narrow_what_the_caller_may_recall() {
        let r = RecallRequest {
            scopes: Some(vec!["acme".into(), "acme".into()]),
            limit: Some(RECALL_MAX_LIMIT),
            follow: Some(0),
            include_ended: true,
            ..request("launch")
        };
        let q = RecallQuery::from_request(&r, &ScopeGrants::All).unwrap();
        assert_eq!(q.scopes, only(&["acme"]));
        assert_eq!(
            (q.limit, q.follow, q.include_ended),
            (RECALL_MAX_LIMIT, 0, true)
        );
    }
}
