//! Select: one SQL `SELECT` over the stored statements, what a judge said
//! of how they relate, and what a search finds.
//!
//! A caller writes the query and reads the rows. It is never run as it was
//! written: the engine reads it, admits only what it knows, and runs a
//! query of its own that says the same. Every value a row holds is a
//! stored text, a source's own word, a judge's reading or a time, or is
//! computed from them by the caller's own query.
//!
//! Two things in a query may have a model called: `memory_search` has one
//! turn its words into a vector, where the engine searches by meaning, and
//! `sem_match` and `sem_extract` have one read statements and answer a
//! question of each, where the engine is set up for it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::matching::{ExtractTally, MatchTally};
use crate::recall::{RecallFound, RecallMeaning, RecallSearch, RecallWords};

/// Longest query, in bytes.
pub const SELECT_MAX_SQL_BYTES: usize = 16_384;
/// Most searches one query may make. The same search written twice is one.
pub const SELECT_MAX_SEARCHES: usize = 8;
/// Most questions one query may ask, by `sem_match` and `sem_extract`
/// together.
pub const SELECT_MAX_QUESTIONS: usize = 4;
/// Most rows one answer returns.
pub const SELECT_MAX_ROWS: u32 = 1_000;
/// Characters an answer takes at most when the request does not say. An
/// agent's harness often keeps back a longer output and shows the agent
/// only its start.
pub const SELECT_CHARS: u32 = 20_000;

/// What to select.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectRequest {
    /// One `SELECT`, in PostgreSQL's SQL, over three tables: `statements`,
    /// `links` and `memory_search('words')`.
    pub sql: String,
    /// The scopes the tables hold. Without it, every scope the caller may
    /// recall from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    /// How `memory_search` searches, as for a recall: by the words and by
    /// meaning where the engine can, or one way only. `words` sends
    /// nothing anywhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<RecallSearch>,
    /// Most characters the answer may take as it is sent, from 1,000 to
    /// 1,000,000. 20,000 if not given. Rows are left out from the end
    /// until the rest fits, never part of one, and `left_out` counts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<u32>,
}

/// The rows a query gave.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SelectAnswer {
    /// The name of each column, in order. Two may have one name.
    pub columns: Vec<String>,
    /// The rows, each with a value for each column: text, a number, true,
    /// false or null. An ID and a time are text, a time in UTC.
    pub rows: Vec<Vec<serde_json::Value>>,
    /// The rows this answer leaves out, if it leaves any out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<SelectLeftOut>,
    /// What each search of the query came to, in the order they are
    /// written in it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub searches: Vec<SelectSearched>,
    /// What each `sem_match` of the query came to, in the order they are
    /// asked. A statement counted in `unsure` or in `unread` has neither
    /// true nor false in the query, and is among no rows that need one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matches: Vec<MatchTally>,
    /// What each `sem_extract` of the query came to, in the order they are
    /// asked. A statement counted in `none` or in `unread` has null in the
    /// query.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extracts: Vec<ExtractTally>,
}

/// What an answer leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectLeftOut {
    /// Rows the query gave that did not fit, counted among the first
    /// 1,000.
    pub rows: u32,
    /// Whether the query gives more than 1,000 rows. Those after that are
    /// not counted.
    pub more: bool,
    /// The characters the first of the rows left out takes by itself, if
    /// one was left out for its length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_chars: Option<u64>,
}

/// What one search of a query came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectSearched {
    pub found: RecallFound,
    /// Rows the search gave the query: at most its depth.
    pub hits: u32,
    /// Statements that hold the words, in all, where the words were
    /// searched. More of them than `hits` means the query saw only the
    /// best of them, and a count over the search counts only those.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched: Option<u64>,
    /// How the search by meaning went.
    pub meaning: RecallMeaning,
    /// How the search by the words went.
    pub words: RecallWords,
}
