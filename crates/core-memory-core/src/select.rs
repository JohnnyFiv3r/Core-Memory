//! Select: a caller's own query over the stored statements.
//!
//! A query is read and written again by [`crate::admit`] before anything
//! runs. Its searches are made first, each as [`Engine::search`] makes one,
//! and the store then runs the query over what they found and over the
//! statements and links of the scopes the caller may recall from, in one
//! read on one snapshot.
//!
//! A question it asks with `sem_match` is answered between the two (see
//! [`crate::matcher`]): the store says which statements the rest of the
//! query leaves for it, a model reads those, and the query is then run over
//! what it said. Each question is a read of its own, so a statement that is
//! stored meanwhile has no answer and is in no row that needs one.
//!
//! A refusal says what to write instead. It may name a part of the query,
//! so it goes to the caller that wrote it and to no log.

use std::collections::BTreeMap;
use std::fmt::Write;

use core_memory_contract::{
    BeadId, ExtractTally, MatchTally, MatchUnread, MatchUnreadCount, RECALL_MAX_CHARS,
    RECALL_MIN_CHARS, RecallFound, RecallMeaning, RecallWords, SELECT_CHARS, SELECT_MAX_ROWS,
    SearchAnswer, SelectAnswer, SelectLeftOut, SelectRequest, SelectSearched,
};

use crate::admit::{AdmittedSelect, admit};
use crate::answer::{AnswerForm, many, on_one_line};
use crate::engine::{Engine, ScopeGrants};
use crate::error::StoreError;
use crate::matcher::{MatchQuery, Spent, extract_tally, match_tally, nothing_read, too_many};
use crate::model::{EmbedTransport, ModelTransport};
use crate::recall::{MeaningLeg, RecallRefusal, Search, SearchQuery, Sources, scopes_of, ways};
use crate::store::{AnsweredStatement, Asks, Store};

/// What a caller may select from, for a caller that asks: the tables, what
/// a query may hold, and queries that work.
pub const SELECT_GUIDE: &str = "\
One SELECT, in PostgreSQL's SQL, over three tables.

statements: one row for each stored message or tool call.
  statement_id    its ID
  said_at         when it was said, in UTC
  time_basis      source, source_bucket (the start of a period) or captured
                  (the source gave no time: when it was stored)
  said_by, role   who said it, and as what: user, assistant
  source, scope   where it came from, and the scope that holds it
  session, thread the source's own names for the conversation
  kind            chunk (a message, or a part of a long one) or tool (a call
                  and its result)
  type            what a reader model took it for, such as decision; null if
                  it was not read
  status          current, superseded or withdrawn (a judge model read a
                  later statement as replacing or withdrawing it), ended (as
                  either, by one you may not read), or revised (its source
                  sent a later version)
  ended_by        the statement that ended it
  ended_with      repl or withdraws, where a judge ended it
  disputed        true if a judge read it as contradicting another that
                  still stands
  text            what was said, word for word
  known_at        when it was stored
  ended_known_at  when what ended it was stored

links: how a judge model read two statements to relate, a row from each end.
  statement_id, says, other_id   as in: A 'replaces' B, B 'is replaced by' A
  kind                           near, leadsto, contains or express
  outward                        true on the end the arrow starts from

memory_search('words' [, depth [, 'any' or 'all']]): what a search finds.
  pos             1 for the best match
  statement_id
  rank            higher is better, within one search
  by              words, meaning or both
  distance        how far in meaning, from 0 to 2; null for words alone
  The words are written in the query, 200 matches deep unless it says
  otherwise and 2,000 at most.

sem_match(statement_id, 'question'): whether a statement answers a yes-or-no
question. A model reads each statement and says; null if it cannot.
sem_extract(statement_id, 'question'): the words of the statement that answer
the question, as they stand in it; null if it gives no answer. Tool calls give
none.
  They cost a model call for every 20 statements or so, once for each
  question, and work where whoever runs the engine has set a model for them.
  Each is asked in a WHERE, of the statements the rest of that WHERE leaves,
  or in the SELECT list, of all the WHERE leaves. Narrow them first, by a
  memory_search, type, status, role or time: more than 200 are refused. A
  LIMIT narrows only where it is in a WITH of its own.
  Ask one thing, in full, as you would ask a person who sees one message.
  Words are text as someone wrote it, so two that mean the same may differ.
  To group or sort by them, give the column a name and use that.

A query may have WITH (RECURSIVE too), JOIN, UNION, GROUP BY, HAVING,
windows, subqueries, ORDER BY, LIMIT and OFFSET. It only reads, and it is
stopped after the time one search may take.

What was decided about a matter, and whether it still stands:
  SELECT s.said_at, s.role, s.status, s.text
  FROM memory_search('launch date') AS m
  JOIN statements AS s USING (statement_id)
  WHERE s.type = 'decision' ORDER BY m.pos LIMIT 10

How a statement came about and what became of it:
  SELECT l.says, o.said_at, o.role, o.status, o.text
  FROM links AS l JOIN statements AS o ON o.statement_id = l.other_id
  WHERE l.statement_id = '...' ORDER BY o.said_at

What was said for a reason no word would find:
  SELECT s.said_at, s.role, s.text
  FROM memory_search('supplier') AS m
  JOIN statements AS s USING (statement_id)
  WHERE s.kind = 'chunk' AND sem_match(s.statement_id,
        'Does it give a reason for dropping a supplier?')
  ORDER BY s.said_at

Who took on what, of the newest 40 decisions:
  WITH d AS (SELECT statement_id, said_at, text FROM statements
             WHERE type = 'decision' ORDER BY said_at DESC LIMIT 40)
  SELECT said_at, sem_extract(statement_id, 'Who is to do it?') AS who, text
  FROM d ORDER BY said_at

What there is:
  SELECT type, status, count(*) FROM statements GROUP BY 1, 2 ORDER BY 3 DESC";

/// A query that may be answered.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectQuery {
    pub admitted: AdmittedSelect,
    /// The scopes whose statements the tables hold.
    pub scopes: ScopeGrants,
    /// How its searches are made.
    pub search: Search,
    /// Most characters the answer may take.
    pub max_chars: u32,
}

/// Why a query is not run, or did not run to its end, for its caller to
/// mend.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct SelectRefusal {
    code: &'static str,
    message: String,
    fault: Fault,
}

/// Where a refusal's reason lies, which says what a caller can do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// In the request: another one may be answered.
    Request,
    /// In the caller's grants.
    Grants,
    /// In neither, and only for now: the same request may be answered in a
    /// moment.
    Passing,
    /// In neither, and not only for now: in how the engine is set up, or in
    /// a budget that is spent.
    Standing,
}

impl SelectRefusal {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self::by(Fault::Request, code, message)
    }

    /// The refusal of a request that is not at fault, and that may be
    /// answered if it is made again.
    pub(crate) fn passing(code: &'static str, message: impl Into<String>) -> Self {
        Self::by(Fault::Passing, code, message)
    }

    /// The refusal of a request that is not at fault, and that would be
    /// refused again if it were made again at once.
    pub(crate) fn standing(code: &'static str, message: impl Into<String>) -> Self {
        Self::by(Fault::Standing, code, message)
    }

    fn by(fault: Fault, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            fault,
        }
    }

    /// The refusal as a code for an API's answer, and for a log.
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// Whether the caller's grants refused it, rather than its request.
    pub fn is_forbidden(&self) -> bool {
        self.fault == Fault::Grants
    }

    /// Whether the request is not at fault, and the same one may be
    /// answered later.
    pub fn is_passing(&self) -> bool {
        self.fault == Fault::Passing
    }

    /// Whether the request is not at fault, and asking again at once would
    /// change nothing.
    pub fn is_standing(&self) -> bool {
        self.fault == Fault::Standing
    }
}

impl From<RecallRefusal> for SelectRefusal {
    fn from(refusal: RecallRefusal) -> Self {
        let fault = if refusal.is_forbidden() {
            Fault::Grants
        } else {
            Fault::Request
        };
        Self::by(fault, refusal.code(), refusal.to_string())
    }
}

/// Why a query has no answer.
#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    /// The query is at fault, and its caller can mend it.
    #[error(transparent)]
    Refused(#[from] SelectRefusal),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl SelectQuery {
    /// The query a caller who may recall from `may` asked for, or why it
    /// is refused.
    pub fn from_request(request: &SelectRequest, may: &ScopeGrants) -> Result<Self, SelectRefusal> {
        let max_chars = request.max_chars.unwrap_or(SELECT_CHARS);
        if !(RECALL_MIN_CHARS..=RECALL_MAX_CHARS).contains(&max_chars) {
            return Err(RecallRefusal::MaxChars.into());
        }
        let scopes = scopes_of(&request.scopes, may)?;
        let (search, _) = ways(request.search);
        Ok(Self {
            admitted: admit(&request.sql)?,
            scopes,
            search,
            max_chars,
        })
    }
}

/// A query's answer, and what whoever runs the engine should know of how
/// it came about.
#[derive(Debug, Clone, PartialEq)]
pub struct Selected {
    pub answer: SelectAnswer,
    /// What went wrong with calls to the matcher, each once, by code.
    pub problems: Vec<&'static str>,
}

impl Engine {
    /// Answers a query: makes its searches, has a model answer its
    /// questions, then has the store run it.
    ///
    /// Each search is one [`Engine::search`], on the same terms: its words
    /// go to the embedder only where a scope that is searched holds that
    /// embedder's vectors and allows its destination now, and nowhere when
    /// the caller asked for the words only. A statement that is erased
    /// between a search and the read is in no row.
    ///
    /// Each question is one [`Engine::match_statements`], over the
    /// statements the rest of its `WHERE` leaves. One that would be asked
    /// of too many is refused, and so is one that no statement was read
    /// for: no rows would look like a no.
    pub fn select(
        &self,
        store: &mut dyn Store,
        ask: Option<&dyn EmbedTransport>,
        matcher: Option<&dyn ModelTransport>,
        query: &SelectQuery,
    ) -> Result<Selected, SelectError> {
        if !query.admitted.questions.is_empty() {
            // Before anything is searched for a query that would not run.
            self.matching(matcher)?;
        }
        let mut found: Vec<SearchAnswer> = Vec::with_capacity(query.admitted.searches.len());
        for search in &query.admitted.searches {
            found.push(self.search(
                store,
                ask,
                SearchQuery {
                    query: search.query.clone(),
                    matching: search.matching,
                    scopes: query.scopes.clone(),
                    depth: search.depth,
                    search: query.search,
                    chunks: None,
                    sources: Sources::All,
                    // Until the embedder, if there is one, has made it.
                    meaning: MeaningLeg::Without(RecallMeaning::NotConfigured),
                },
            )?);
        }
        let mut answered: Vec<Vec<AnsweredStatement>> = Vec::new();
        let (mut matches, mut extracts) = (Vec::new(), Vec::new());
        let mut problems: Vec<&'static str> = Vec::new();
        // By question, so that one asked twice gets one answer of each
        // statement, and one that could not be read is not asked for again.
        let mut said: BTreeMap<(Asks, &str), BTreeMap<BeadId, AnsweredStatement>> = BTreeMap::new();
        for asked in &query.admitted.questions {
            let most = self.matching(matcher)?.0.settings.max_statements;
            let of = store.select_candidates(query, &found, &answered, most)?;
            if of.total > u64::from(most) {
                return Err(too_many(of.total, most).into());
            }
            let known = said.entry((asked.asks, &asked.question)).or_default();
            let statements: Vec<BeadId> = of
                .statements
                .iter()
                .filter(|statement| !known.contains_key(statement))
                .copied()
                .collect();
            // Answered already, by a question of this query's own.
            let before = of
                .statements
                .iter()
                .filter_map(|statement| known.get(statement))
                .filter(|statement| statement.answer.is_ok())
                .count();
            let mut spent = Spent::default();
            let mut went_wrong = Vec::new();
            if !statements.is_empty() {
                let asking = MatchQuery {
                    question: asked.question.clone(),
                    statements,
                    scopes: query.scopes.clone(),
                };
                let read = self.ask(store, matcher, asked.asks, &asking)?;
                spent = read.spent;
                went_wrong = read.problems;
                for problem in &went_wrong {
                    if !problems.contains(problem) {
                        problems.push(problem);
                    }
                }
                known.extend(
                    read.statements
                        .into_iter()
                        .map(|statement| (statement.statement_id, statement)),
                );
            }
            let answers: Vec<AnsweredStatement> = of
                .statements
                .iter()
                .filter_map(|statement| known.get(statement).copied())
                .collect();
            if let Some(refusal) = nothing_read(asked.asks, &answers, &went_wrong) {
                return Err(refusal.into());
            }
            spent.reused = spent
                .reused
                .saturating_add(u32::try_from(before).unwrap_or(u32::MAX));
            match asked.asks {
                Asks::YesOrNo => matches.push(match_tally(&answers, spent)),
                Asks::Words => extracts.push(extract_tally(&answers, spent)),
            }
            answered.push(answers);
        }
        let mut answer = store.select(query, &found, &answered)?;
        answer.matches = matches;
        answer.extracts = extracts;
        answer.searches = found
            .iter()
            .map(|search| SelectSearched {
                found: search.found,
                hits: u32::try_from(search.hits.len()).unwrap_or(u32::MAX),
                matched: search.matched,
                meaning: search.meaning,
                words: search.words,
            })
            .collect();
        Ok(Selected { answer, problems })
    }
}

impl AnswerForm {
    /// The answer with rows left out from its end until it takes at most
    /// `max_chars` characters in this form.
    ///
    /// Rows are left out from the end only, never passed over, so what is
    /// left is the start of what the query gave and `OFFSET` reads on. An
    /// answer that is too long without any row is refused: the names of
    /// many columns can take that much.
    pub fn fit_rows(
        self,
        mut answer: SelectAnswer,
        max_chars: u32,
    ) -> Result<SelectAnswer, SelectRefusal> {
        let most = usize::try_from(max_chars).unwrap_or(usize::MAX);
        let mut length = self.rows_length(&answer);
        while length > most {
            let Some(last) = answer.rows.pop() else {
                return Err(SelectRefusal::new(
                    "max_chars_too_small",
                    format!(
                        "without any row the answer takes {length} characters, for the names of \
                         its columns and what its searches found: raise max_chars, or take fewer \
                         columns"
                    ),
                ));
            };
            let takes = row_line(&last).chars().count();
            let left = answer.left_out.get_or_insert(SelectLeftOut {
                rows: 0,
                more: false,
                next_chars: None,
            });
            left.rows = left.rows.saturating_add(1);
            left.next_chars = Some(takes as u64);
            // Each row is at least this much of the answer, so rows go
            // without the rest being written out for every one of them.
            // What is said of the rows goes with the last.
            length = length.saturating_sub(takes);
            if length <= most || answer.rows.is_empty() {
                length = self.rows_length(&answer);
            }
        }
        Ok(answer)
    }

    /// The answer as it is sent in this form, without a newline at its end.
    /// It is not cut here: see [`AnswerForm::fit_rows`].
    pub fn write_rows(self, answer: &SelectAnswer) -> Result<String, serde_json::Error> {
        match self {
            AnswerForm::Json => serde_json::to_string(answer),
            AnswerForm::Text => Ok(rows_as_text(answer)),
        }
    }

    fn rows_length(self, answer: &SelectAnswer) -> usize {
        // An answer that cannot be written is caught when it is.
        self.write_rows(answer)
            .map(|text| text.chars().count())
            .unwrap_or(0)
    }
}

/// A row as one line of JSON. Whatever a value holds, it starts with a
/// bracket, holds no line break, and nothing in it acts on what shows it.
fn row_line(row: &[serde_json::Value]) -> String {
    on_one_line(&serde_json::to_string(row).unwrap_or_default())
}

/// The answer as text: what the rows are and what is not among them, then
/// the rows, a line of JSON each. No line of the engine's own starts with a
/// bracket, and every row does.
fn rows_as_text(answer: &SelectAnswer) -> String {
    let mut out = String::new();
    if answer.rows.is_empty() && answer.left_out.is_none() {
        out.push_str("No rows.");
    } else {
        let _ = write!(out, "{}. ", many(answer.rows.len(), "row", "rows"));
    }
    let names: Vec<String> = answer.columns.iter().map(|c| on_one_line(c)).collect();
    if !answer.rows.is_empty() {
        let _ = write!(out, "Each is [{}].", names.join(", "));
    }
    if let Some(left) = &answer.left_out {
        out.push_str(&left_out(left, answer.rows.len()));
    }
    for (n, search) in answer.searches.iter().enumerate() {
        if let Some(note) = searched(search) {
            let _ = write!(out, "\nSearch {}: {note}.", n + 1);
        }
    }
    for (n, tally) in answer.matches.iter().enumerate() {
        let _ = write!(out, "\nMatch {}: {}.", n + 1, asked_of(tally));
    }
    for (n, tally) in answer.extracts.iter().enumerate() {
        let _ = write!(out, "\nExtract {}: {}.", n + 1, words_of(tally));
    }
    for row in &answer.rows {
        out.push('\n');
        out.push_str(&row_line(row));
    }
    out
}

/// What is not among the rows, and how to come by it.
fn left_out(left: &SelectLeftOut, given: usize) -> String {
    let mut out = String::from("\nNot shown: ");
    if left.rows > 0 {
        let _ = write!(
            out,
            "{}{} after these, for length",
            many(left.rows as usize, "row", "rows"),
            if left.more { " and more" } else { "" }
        );
    } else {
        let _ = write!(
            out,
            "the query gives more than {SELECT_MAX_ROWS} rows, and these are the first"
        );
    }
    if given == 0 {
        let _ = write!(
            out,
            ". The first takes {} characters by itself: take part of a long text, as in \
             left(text, 2000), or raise the cap.",
            left.next_chars.unwrap_or_default()
        );
    } else {
        let _ = write!(
            out,
            ". To read on, add OFFSET {given} to the query's own, under an ORDER BY. For more rows \
             at once, take fewer columns or part of each text, as in left(text, 300)."
        );
    }
    out
}

/// What a reader of the rows should know of a search: that it found
/// nothing, or could not look, or gave only the best of what it found.
fn searched(search: &SelectSearched) -> Option<String> {
    match search.found {
        RecallFound::NoTerms => {
            return Some(
                "it has no word to look for: common words are not searched by the words".into(),
            );
        }
        RecallFound::NotSearched => {
            return Some("nothing was searched, so its rows being none says nothing".into());
        }
        RecallFound::NoMatch => return Some("nothing matched".into()),
        RecallFound::Matched => {}
    }
    if search.words == RecallWords::Unavailable {
        return Some("the words took too long to look for, so it went by meaning alone".into());
    }
    if search.meaning == RecallMeaning::Unavailable {
        return Some("meaning could not be searched now, so it went by the words alone".into());
    }
    let matched = search.matched.filter(|all| *all > u64::from(search.hits))?;
    Some(format!(
        "{matched} statements hold its words and it gave the best {}, so a count over it counts \
         no others",
        search.hits
    ))
}

/// What a model answered to one question, in numbers. Always said: a
/// statement that was not read is in no row, and nothing else shows it.
fn asked_of(tally: &MatchTally) -> String {
    let mut out = format!(
        "asked of {}: {} yes, {} no",
        many(tally.statements as usize, "statement", "statements"),
        tally.yes,
        tally.no
    );
    if tally.unsure > 0 {
        let _ = write!(out, ", {} the model could not say", tally.unsure);
    }
    out.push_str(&not_read(Asks::YesOrNo, &tally.unread));
    out
}

/// What asking for words came to, in numbers. Always said: a statement that
/// was not read has null, as one that gives no answer has.
fn words_of(tally: &ExtractTally) -> String {
    format!(
        "asked of {}: {} give words that answer, {} do not{}",
        many(tally.statements as usize, "statement", "statements"),
        tally.found,
        tally.none,
        not_read(Asks::Words, &tally.unread)
    )
}

/// The statements that were not read, and why, after what others were.
fn not_read(asks: Asks, unread: &[MatchUnreadCount]) -> String {
    let mut out = String::new();
    for group in unread {
        let why = match group.why {
            MatchUnread::NotAllowed => "their scope does not allow the model",
            MatchUnread::NothingToRead => match asks {
                Asks::YesOrNo => "tool calls no model has described, or erased",
                Asks::Words => "tool calls, or erased",
            },
            MatchUnread::OverBudget => "the day's budget for the model is spent",
            MatchUnread::ModelUnavailable => "the model did not answer, ask again",
            MatchUnread::ModelRefused => "the model would not read them",
            MatchUnread::ReplyInvalid => match asks {
                Asks::YesOrNo => "the model left them out, ask again",
                Asks::Words => {
                    "the model left them out or gave words that are not theirs, ask again"
                }
            },
            MatchUnread::ModelMisconfigured => {
                "the model cannot be used until its binding is mended"
            }
        };
        let _ = write!(out, ", {} not read ({why})", group.statements);
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::{Value, json};

    use super::*;

    fn answer(rows: Vec<Vec<Value>>) -> SelectAnswer {
        SelectAnswer {
            columns: vec!["n".into(), "text".into()],
            rows,
            left_out: None,
            searches: Vec::new(),
            matches: Vec::new(),
            extracts: Vec::new(),
        }
    }

    fn long(rows: usize) -> SelectAnswer {
        answer(
            (0..rows)
                .map(|n| vec![json!(n), json!("é".repeat(100))])
                .collect(),
        )
    }

    /// Every query the guide shows is one that is admitted.
    #[test]
    fn the_guide_shows_queries_that_run() {
        let mut shown = 0;
        for part in SELECT_GUIDE.split("\n\n") {
            let starts = ["\n  WITH", "\n  SELECT"].map(|starts| part.find(starts));
            let Some(at) = starts.into_iter().flatten().min() else {
                continue;
            };
            admit(&part[at..]).unwrap();
            shown += 1;
        }
        assert_eq!(shown, 5);
    }

    #[test]
    fn a_request_is_held_to_its_scopes_and_its_length() {
        let request = |change: Value| -> SelectRequest {
            let mut request = json!({"sql": "SELECT 1"});
            request
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            serde_json::from_value(request).unwrap()
        };
        let may = ScopeGrants::Only(["acme".to_string()].into());
        let query = SelectQuery::from_request(&request(json!({})), &may).unwrap();
        assert_eq!((query.scopes, query.max_chars), (may.clone(), SELECT_CHARS));
        for (change, code, forbidden) in [
            (json!({"scopes": ["other"]}), "scope_not_granted", true),
            (json!({"scopes": []}), "bad_scopes", false),
            (json!({"max_chars": 999}), "bad_max_chars", false),
            (json!({"sql": "DROP TABLE x"}), "not_admitted", false),
        ] {
            let refusal = SelectQuery::from_request(&request(change), &may).unwrap_err();
            assert_eq!((refusal.code(), refusal.is_forbidden()), (code, forbidden));
        }
    }

    #[test]
    fn rows_are_left_out_from_the_end_until_the_rest_fits() {
        for form in [AnswerForm::Json, AnswerForm::Text] {
            let whole = form.fit_rows(long(5), 20_000).unwrap();
            assert_eq!(whole, long(5));

            let cut = form.fit_rows(long(50), 2_000).unwrap();
            let sent = form.write_rows(&cut).unwrap();
            assert!(sent.chars().count() <= 2_000, "{}", sent.chars().count());
            let given = cut.rows.len();
            assert!((10..19).contains(&given), "{given}");
            assert_eq!(cut.rows, long(50).rows[..given]);
            let left = cut.left_out.unwrap();
            assert_eq!(left.rows as usize, 50 - given);
            assert_eq!(left.next_chars, Some(107));
            assert!(!left.more);
        }
    }

    /// No answer is longer than its caller allowed, rows or none.
    #[test]
    fn an_answer_too_long_without_a_row_is_refused() {
        let wide = |rows: Vec<Vec<Value>>| SelectAnswer {
            columns: (0..20).map(|n| format!("{n:0>58}")).collect(),
            ..answer(rows)
        };
        for rows in [vec![], vec![vec![json!(1); 20]]] {
            let refusal = AnswerForm::Json.fit_rows(wide(rows), 1_000).unwrap_err();
            assert_eq!(refusal.code(), "max_chars_too_small");
            assert!(refusal.to_string().contains("raise max_chars"), "{refusal}");
        }
        // Text names the columns only beside a row.
        let text = AnswerForm::Text.fit_rows(wide(vec![vec![json!(1); 20]]), 1_000);
        let text = AnswerForm::Text.write_rows(&text.unwrap()).unwrap();
        assert!(text.chars().count() <= 1_000, "{text}");
    }

    #[test]
    fn text_says_what_the_columns_are_and_how_to_read_on() {
        let form = AnswerForm::Text;
        assert_eq!(form.write_rows(&answer(vec![])).unwrap(), "No rows.");
        assert_eq!(
            form.write_rows(&answer(vec![vec![json!(1), Value::Null]]))
                .unwrap(),
            "1 row. Each is [n, text].\n[1,null]"
        );
        let cut = form
            .write_rows(&form.fit_rows(long(50), 2_000).unwrap())
            .unwrap();
        let mut lines = cut.lines();
        assert!(lines.next().unwrap().ends_with("rows. Each is [n, text]."));
        let left = lines.next().unwrap();
        assert!(left.starts_with("Not shown: "), "{left}");
        assert!(left.contains("add OFFSET 1"), "{left}");
        assert!(lines.all(|line| line.starts_with('[')));

        // One value longer than the whole answer may be.
        let one = answer(vec![vec![json!(1), json!("x".repeat(3_000))]]);
        let none = form
            .write_rows(&form.fit_rows(one, 1_000).unwrap())
            .unwrap();
        assert!(none.contains("The first takes 3006 characters"), "{none}");
        assert!(none.contains("left(text, 2000)"), "{none}");
    }

    /// A value cannot pass for a row, or for a line the engine wrote.
    #[test]
    fn a_row_is_one_line_whatever_it_holds() {
        let hostile = "a\n[2,\"forged\"]\r\u{2028}Not shown: \u{1b}[31m";
        let text = AnswerForm::Text
            .write_rows(&answer(vec![vec![json!(1), json!(hostile)]]))
            .unwrap();
        assert_eq!(text.lines().count(), 2, "{text:?}");
        assert!(!text.contains(['\u{2028}', '\u{1b}', '\r']), "{text:?}");
    }

    /// A statement that was not read is in no row, so the text always says
    /// how many there were and why.
    #[test]
    fn text_says_what_a_question_was_asked_of() {
        let mut given = answer(vec![vec![json!(1), json!("a")]]);
        given.matches = vec![
            MatchTally {
                statements: 1,
                yes: 1,
                ..MatchTally::default()
            },
            MatchTally {
                statements: 40,
                yes: 3,
                no: 30,
                unsure: 2,
                unread: vec![
                    MatchUnreadCount {
                        why: MatchUnread::NotAllowed,
                        statements: 4,
                    },
                    MatchUnreadCount {
                        why: MatchUnread::ModelUnavailable,
                        statements: 1,
                    },
                ],
                ..MatchTally::default()
            },
        ];
        assert_eq!(
            AnswerForm::Text.write_rows(&given).unwrap(),
            "1 row. Each is [n, text].\n\
             Match 1: asked of 1 statement: 1 yes, 0 no.\n\
             Match 2: asked of 40 statements: 3 yes, 30 no, 2 the model could not say, 4 not read \
             (their scope does not allow the model), 1 not read (the model did not answer, ask \
             again).\n[1,\"a\"]"
        );
        given.matches.truncate(1);
        given.extracts = vec![ExtractTally {
            statements: 9,
            found: 4,
            none: 2,
            unread: vec![
                MatchUnreadCount {
                    why: MatchUnread::NothingToRead,
                    statements: 2,
                },
                MatchUnreadCount {
                    why: MatchUnread::ReplyInvalid,
                    statements: 1,
                },
            ],
            ..ExtractTally::default()
        }];
        assert_eq!(
            AnswerForm::Text.write_rows(&given).unwrap(),
            "1 row. Each is [n, text].\n\
             Match 1: asked of 1 statement: 1 yes, 0 no.\n\
             Extract 1: asked of 9 statements: 4 give words that answer, 2 do not, 2 not read \
             (tool calls, or erased), 1 not read (the model left them out or gave words that are \
             not theirs, ask again).\n[1,\"a\"]"
        );
    }

    #[test]
    fn text_says_what_a_search_could_not_do() {
        let searched = |found, hits, matched, meaning, words| SelectSearched {
            found,
            hits,
            matched,
            meaning,
            words,
        };
        use RecallMeaning as M;
        use RecallWords as W;
        for (search, says) in [
            (
                searched(RecallFound::NoMatch, 0, Some(0), M::NotConfigured, W::Used),
                Some("nothing matched"),
            ),
            (
                searched(RecallFound::NoTerms, 0, None, M::NotConfigured, W::NoTerms),
                Some("no word to look for"),
            ),
            (
                searched(
                    RecallFound::NotSearched,
                    0,
                    None,
                    M::Unavailable,
                    W::Unavailable,
                ),
                Some("nothing was searched"),
            ),
            (
                searched(RecallFound::Matched, 9, Some(9), M::Unavailable, W::Used),
                Some("meaning could not be searched"),
            ),
            (
                searched(RecallFound::Matched, 9, Some(12), M::NotConfigured, W::Used),
                Some("12 statements hold its words and it gave the best 9"),
            ),
            (
                searched(RecallFound::Matched, 9, Some(9), M::NotConfigured, W::Used),
                None,
            ),
        ] {
            let mut given = answer(vec![]);
            given.searches = vec![search];
            let text = AnswerForm::Text.write_rows(&given).unwrap();
            match says {
                Some(says) => assert!(text.contains(says), "{text}"),
                None => assert_eq!(text, "No rows."),
            }
        }
    }
}
