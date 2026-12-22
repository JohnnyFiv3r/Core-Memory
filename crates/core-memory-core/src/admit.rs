//! Reading a caller's `SELECT`, and writing one that says the same.
//!
//! What a caller wrote is never run. It is parsed, and every part of it
//! that is known here is written out again: names in quotation marks,
//! functions and types from the lists below with their schema, numbers as
//! their digits, and each quoted value as a parameter. A part that is not
//! known is refused, with what to write instead. So the query that runs
//! holds nothing but what this module can write, whatever the parser made
//! of the text and whatever PostgreSQL would have made of it.
//!
//! No table of the store can be named. A name in `FROM` is one of the three
//! tables a caller has, or a `WITH` of its own, and each is written as a
//! name with a space in it, which only the query itself defines. Every
//! struct of the parser is taken apart field by field, so a new kind of
//! clause in a later version of it is a build that fails and not a clause
//! that is passed over.
//!
//! No function can be called but those of the list, by any way of writing
//! it. To PostgreSQL `s.f` is also `f(s)`, for any function there is that
//! takes a row. A name of the caller's that is not one the tables have is
//! therefore written with a [`MARK`] before it, which no function's has.
//!
//! `sem_match` and `sem_extract` are the two things in a query that a model
//! answers, and they are no functions either. What a question is asked of is
//! what the rest of the query comes down to, so for each one a second query
//! is written: the statements it is for. See [`Writer::asked_of`].

use std::collections::{BTreeMap, BTreeSet};

use core_memory_contract::{
    RecallMatch, SEARCH_DEFAULT_DEPTH, SEARCH_MAX_DEPTH, SELECT_MAX_QUESTIONS, SELECT_MAX_SEARCHES,
    SELECT_MAX_SQL_BYTES,
};
use sqlparser::ast::{
    BinaryOperator, CaseWhen, CastKind, CeilFloorKind, Cte, CteAsMaterialized, DataType,
    DateTimeField, Distinct, DuplicateTreatment, ExactNumberInfo, Expr, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentClause, FunctionArgumentList, FunctionArguments, GroupByExpr,
    Ident, InTarget, Interval, Join, JoinConstraint, JoinOperator, LimitClause, ObjectName,
    ObjectNamePart, Offset, OrderBy, OrderByExpr, OrderByKind, OrderByOptions, OrderBySort, Query,
    Select, SelectFlavor, SelectItem, SelectItemQualifiedWildcardKind, SetExpr, SetOperator,
    SetQuantifier, Statement, TableAlias, TableAliasColumnDef, TableFactor, TableFunctionArgs,
    TableWithJoins, TimezoneInfo, TrimWhereField, TypedString, UnaryOperator, Value, ValueWithSpan,
    WildcardAdditionalOptions, WindowSpec, WindowType, With,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, Tokenizer};

use crate::matcher::question;
use crate::select::SelectRefusal;
use crate::store::Asks;

/// What stands before a name of the caller's own in the query that runs. It
/// is a control character, and no query may hold one, so nothing else in
/// what the database says of a query has it: see [`unmarked`].
const MARK: char = '\u{1f}';

/// What the database says of a query, or calls a column of it, with every
/// name as the caller wrote it.
pub fn unmarked(said: &str) -> String {
    said.replace(MARK, "")
}

/// What stands on both sides of a parameter's number until the query it is
/// in is whole: see [`Written::of`]. No query may hold it, as with [`MARK`].
const HOLE: char = '\u{1e}';

/// The name `statements` has in the query that runs.
pub const STATEMENTS_RELATION: &str = "\"cm statements\"";
/// The name `links` has in the query that runs.
pub const LINKS_RELATION: &str = "\"cm links\"";

/// The name the rows of a query's search number `n`, from 0, have in the
/// query that runs.
pub fn search_relation(n: usize) -> String {
    format!("\"cm search {n}\"")
}

/// The name the answers to a query's question number `n`, from 0, have in
/// the query that runs: one row for each statement, by [`ANSWER_ID`], with
/// its answer in [`ANSWER`]. That is true, false or null for a yes-or-no
/// question, and text or null for one that asks for words.
pub fn answer_relation(n: usize) -> String {
    format!("\"cm answers {n}\"")
}

/// The column of a statement's ID, in [`answer_relation`] and in what a
/// [`SelectQuestion`]'s own query gives. No name of a caller's is it.
pub const ANSWER_ID: &str = "\"cm id\"";
/// The column of a question's answer, in [`answer_relation`].
pub const ANSWER: &str = "\"cm answer\"";

/// Most words, names, signs and values one query may have. What follows
/// from its length alone is a query of eight thousand levels, one `+` in
/// the next, and nothing here or in PostgreSQL should walk that far down.
const MAX_TOKENS: usize = 2_000;
/// Most levels one expression may have, one part inside the next.
const MAX_DEPTH: usize = 100;
/// How deep the parser goes before it gives up.
const PARSER_DEPTH: usize = 50;
/// The stack a query is read on. The deepest a query can be takes under 8
/// MiB of it in a build without optimizations.
const STACK_BYTES: usize = 32 << 20;
/// Longest name, in bytes: PostgreSQL cuts a longer one short, and two
/// names could then be one. A `WITH` gets five more bytes.
const MAX_NAME_BYTES: usize = 58;

/// How to search, for a caller that did not write it so.
const SEARCH_USAGE: &str = "memory_search is a table, with the words in quotes: \
    memory_search('words to find' [, depth [, 'any' or 'all']]), as in SELECT s.said_at, \
    s.said_by, s.status, s.text FROM memory_search('launch date') AS m JOIN statements AS s \
    USING (statement_id) ORDER BY m.pos LIMIT 10";

/// How to ask a yes-or-no question, for a caller that did not write it so.
const MATCH_USAGE: &str = "sem_match(statement_id, 'question') is asked in a WHERE, of the \
    statements the rest of that WHERE leaves, as in SELECT s.said_at, s.text FROM \
    memory_search('supplier') AS m JOIN statements AS s USING (statement_id) WHERE s.role = \
    'user' AND sem_match(s.statement_id, 'Does it say why a supplier was dropped?')";

/// How to ask for words, for a caller that did not write it so.
const EXTRACT_USAGE: &str = "sem_extract(statement_id, 'question') is asked in a SELECT list, of \
    the statements the WHERE leaves, and gives the words of each that answer it, as in SELECT \
    s.said_at, sem_extract(s.statement_id, 'Which supplier is it about?') AS supplier, s.text \
    FROM memory_search('supplier') AS m JOIN statements AS s USING (statement_id) WHERE s.role \
    = 'user'";

/// The two ways to ask.
#[derive(Clone, Copy)]
struct Way {
    asks: Asks,
    called: &'static str,
    usage: &'static str,
    /// The code of a refusal of one that is not written so.
    code: &'static str,
}

const MATCH: Way = Way {
    asks: Asks::YesOrNo,
    called: "sem_match",
    usage: MATCH_USAGE,
    code: "bad_match",
};
const EXTRACT: Way = Way {
    asks: Asks::Words,
    called: "sem_extract",
    usage: EXTRACT_USAGE,
    code: "bad_extract",
};

/// Where in a query a question may be asked.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum MayAsk {
    #[default]
    No,
    /// In a `WHERE`, of whatever names a statement.
    Where,
    /// In a `SELECT` list, of a column that names one. What else could
    /// stand there may be worked out from many rows, and so name another
    /// statement in the query that finds what to ask of than it does here.
    Listed,
}

/// SQL as this module wrote it. Its first parameters are `literals`, in
/// order; a store numbers its own after them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub sql: String,
    /// The values the caller quoted. A store sends each as text and lets
    /// the database read it as what stands beside it, as it would a quoted
    /// value.
    pub literals: Vec<String>,
}

impl Written {
    /// The query `text` is, with its parameters numbered from 1 in the
    /// order they stand in it. `values` are those of every query written
    /// with it: a parameter is known by its place among them until then,
    /// so that a part of one query can stand in another, and each query has
    /// the values it reads and no other.
    fn of(text: &str, values: &[String]) -> Self {
        let mut written = Self {
            sql: String::with_capacity(text.len()),
            literals: Vec::new(),
        };
        let mut numbered: BTreeMap<usize, usize> = BTreeMap::new();
        for (n, part) in text.split(HOLE).enumerate() {
            // Text and numbers stand by turns, and text comes first.
            let value = (n % 2 == 1)
                .then(|| part.parse::<usize>().ok())
                .flatten()
                .and_then(|at| Some((at, values.get(at)?)));
            let Some((at, value)) = value else {
                written.sql.push_str(part);
                continue;
            };
            let number = *numbered.entry(at).or_insert_with(|| {
                written.literals.push(value.clone());
                written.literals.len()
            });
            written.sql.push_str(&format!("${number}"));
        }
        written
    }
}

/// A query that may be run.
#[derive(Debug, Clone, PartialEq)]
pub struct AdmittedSelect {
    /// The query itself.
    pub query: Written,
    /// The searches it makes, each once. The rows of number `n` go by the
    /// name [`search_relation`] gives.
    pub searches: Vec<SelectSearch>,
    /// The questions it asks of statements, in the order they are asked.
    /// The answers to number `n` go by the name [`answer_relation`] gives.
    pub questions: Vec<SelectQuestion>,
    /// Whether any part of it reads `statements`.
    pub statements: bool,
    /// Whether any part of it reads `links`.
    pub links: bool,
}

/// One `memory_search` of a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectSearch {
    pub query: String,
    pub depth: u32,
    pub matching: RecallMatch,
}

/// One `sem_match` or `sem_extract` of a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectQuestion {
    pub asks: Asks,
    pub question: String,
    /// The query that gives the statements to ask it of, each once, in the
    /// column [`ANSWER_ID`]: what the rest of the `WHERE` it stands in
    /// leaves, or the whole of the `WHERE` below it. It reads what the whole
    /// query reads, and the answers to the questions before this one.
    pub of: Written,
}

/// A question as it was read, and what names the statement it is for.
#[derive(Clone)]
struct Question {
    asks: Asks,
    question: String,
    statement: String,
}

/// What a function may be given.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// One value from each row.
    Plain,
    /// One value from many rows: may have `DISTINCT`, `ORDER BY` and
    /// `FILTER`, and may be read over a window.
    Aggregate,
    /// A function of a window, and of nothing else.
    Window,
}

/// The functions a query may call: name, kind, and the fewest and the most
/// arguments. None of them reads a table, sets anything, or gives another
/// answer for being called twice, and none reads its text as a number or a
/// time, which would fail on the first statement that is neither and leave
/// that statement in the server's log.
const FUNCTIONS: &[(&str, Kind, usize, usize)] = &[
    ("abs", Kind::Plain, 1, 1),
    ("age", Kind::Plain, 1, 2),
    ("array_agg", Kind::Aggregate, 1, 1),
    ("avg", Kind::Aggregate, 1, 1),
    ("bool_and", Kind::Aggregate, 1, 1),
    ("bool_or", Kind::Aggregate, 1, 1),
    ("btrim", Kind::Plain, 1, 2),
    ("char_length", Kind::Plain, 1, 1),
    ("coalesce", Kind::Plain, 1, 20),
    ("count", Kind::Aggregate, 1, 1),
    ("dense_rank", Kind::Window, 0, 0),
    ("first_value", Kind::Window, 1, 1),
    ("greatest", Kind::Plain, 1, 20),
    ("lag", Kind::Window, 1, 3),
    ("last_value", Kind::Window, 1, 1),
    ("lead", Kind::Window, 1, 3),
    ("least", Kind::Plain, 1, 20),
    ("left", Kind::Plain, 2, 2),
    ("length", Kind::Plain, 1, 1),
    ("lower", Kind::Plain, 1, 1),
    ("ltrim", Kind::Plain, 1, 2),
    ("max", Kind::Aggregate, 1, 1),
    ("min", Kind::Aggregate, 1, 1),
    ("now", Kind::Plain, 0, 0),
    ("nullif", Kind::Plain, 2, 2),
    ("rank", Kind::Window, 0, 0),
    ("right", Kind::Plain, 2, 2),
    ("round", Kind::Plain, 1, 2),
    ("row_number", Kind::Window, 0, 0),
    ("rtrim", Kind::Plain, 1, 2),
    ("split_part", Kind::Plain, 3, 3),
    ("starts_with", Kind::Plain, 2, 2),
    ("string_agg", Kind::Aggregate, 2, 2),
    ("strpos", Kind::Plain, 2, 2),
    ("substr", Kind::Plain, 2, 3),
    ("substring", Kind::Plain, 2, 3),
    ("sum", Kind::Aggregate, 1, 1),
    ("to_char", Kind::Plain, 2, 2),
    ("upper", Kind::Plain, 1, 1),
];

/// Functions the grammar of PostgreSQL knows by name, which are written
/// without a schema.
const OF_THE_GRAMMAR: &[&str] = &["coalesce", "greatest", "least", "nullif"];

/// Functions that give back text they were given.
const GIVE_TEXT: &[&str] = &[
    "btrim",
    "coalesce",
    "first_value",
    "greatest",
    "lag",
    "last_value",
    "lead",
    "least",
    "left",
    "lower",
    "ltrim",
    "max",
    "min",
    "nullif",
    "right",
    "rtrim",
    "split_part",
    "string_agg",
    "substr",
    "substring",
    "upper",
];

/// The columns of the three tables.
const COLUMNS: &[&str] = &[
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
    "ended_known_at",
    "says",
    "other_id",
    "outward",
    "pos",
    "rank",
    "by",
    "distance",
];

/// What PostgreSQL calls a column that was given no name, where that is not
/// the name of a function or of a column.
const NAMES_GIVEN: &[&str] = &[
    "?column?",
    "bool",
    "case",
    "ceil",
    "current_date",
    "current_timestamp",
    "date",
    "date_part",
    "date_trunc",
    "exists",
    "extract",
    "float8",
    "floor",
    "int4",
    "int8",
    "interval",
    "numeric",
    "position",
    "timestamp",
    "timestamptz",
    "timezone",
    "uuid",
];

/// Columns that hold what a source said.
const SAID_BY_A_SOURCE: &[&str] = &["text", "said_by", "role", "source", "session", "thread"];

/// The parts of a time that `date_trunc` may cut to.
const UNITS: &[&str] = &[
    "second", "minute", "hour", "day", "week", "month", "quarter", "year", "decade", "century",
];

/// The most columns PostgreSQL gives in one `SELECT`.
const MOST_COLUMNS: usize = 1_664;

type Refused = Result<(), SelectRefusal>;

fn refuse<T>(what: impl Into<String>) -> Result<T, SelectRefusal> {
    Err(SelectRefusal::new("not_admitted", what))
}

/// Reads one `SELECT` and writes the query that runs for it.
///
/// It is read on a stack of its own. The parser takes a level of a query in
/// many calls, and what it may go down to before it gives up is more than
/// the stack a caller's thread has.
pub(crate) fn admit(sql: &str) -> Result<AdmittedSelect, SelectRefusal> {
    std::thread::scope(|scope| {
        let reading = std::thread::Builder::new()
            .name("select".into())
            .stack_size(STACK_BYTES)
            .spawn_scoped(scope, || read(sql))
            .map_err(|_| {
                SelectRefusal::passing("not_read_now", "the query could not be read now: ask again")
            })?;
        reading
            .join()
            .unwrap_or_else(|panicked| std::panic::resume_unwind(panicked))
    })
}

fn read(sql: &str) -> Result<AdmittedSelect, SelectRefusal> {
    if sql.trim().is_empty() {
        return Err(SelectRefusal::new("empty_sql", "the query is empty"));
    }
    if sql.len() > SELECT_MAX_SQL_BYTES {
        return Err(SelectRefusal::new(
            "sql_too_long",
            format!("the query is longer than {SELECT_MAX_SQL_BYTES} bytes"),
        ));
    }
    if sql
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r'))
    {
        return Err(SelectRefusal::new(
            "sql_control_character",
            "the query holds a control character",
        ));
    }
    let dialect = PostgreSqlDialect {};
    let not_read = |why: String| {
        SelectRefusal::new(
            "sql_not_read",
            format!("the query does not read as SQL: {why}"),
        )
    };
    let tokens = Tokenizer::new(&dialect, sql)
        .tokenize_with_location()
        .map_err(|e| not_read(e.to_string()))?;
    let written = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_)))
        .count();
    if written > MAX_TOKENS {
        return Err(SelectRefusal::new(
            "sql_too_long",
            format!("the query has more than {MAX_TOKENS} words, names, signs and values"),
        ));
    }
    let parsed = Parser::new(&dialect)
        .with_recursion_limit(PARSER_DEPTH)
        .with_tokens_with_locations(tokens)
        .parse_statements()
        .map_err(|e| {
            not_read(match e {
                ParserError::TokenizerError(why) | ParserError::ParserError(why) => why,
                ParserError::RecursionLimitExceeded => "it is nested too deeply".into(),
            })
        })?;
    let query = match parsed.as_slice() {
        [Statement::Query(query)] => query,
        [_] => return refuse("only a SELECT is run, and nothing is ever changed by one"),
        _ => return refuse("one SELECT is run at a time"),
    };
    let mut writer = Writer::default();
    writer.query(query)?;
    let values = &writer.literals;
    Ok(AdmittedSelect {
        query: Written::of(&writer.out, values),
        questions: writer
            .questions
            .into_iter()
            .map(|(asks, question, of)| SelectQuestion {
                asks,
                question,
                of: Written::of(&of, values),
            })
            .collect(),
        searches: writer.searches,
        statements: writer.statements,
        links: writer.links,
    })
}

#[derive(Default)]
struct Writer<'a> {
    out: String,
    /// Every value the caller quoted. Where one stands, `out` has its place
    /// here between two of [`HOLE`].
    literals: Vec<String>,
    /// The place each quoted value has there, by the value, the type the
    /// caller put before it, and the number of what it stands in. See
    /// [`Writer::literal`].
    given: BTreeMap<(String, String, usize), usize>,
    /// The queries and the expressions of this one, as they read, each by
    /// the query it stands in and each with its number.
    read_as: BTreeMap<(usize, String), usize>,
    /// The number of the query, or of the part of a `UNION`, that the
    /// writer is in. The whole is 0.
    scope: usize,
    /// Values that stand in no expression, so far in that query.
    bare: usize,
    searches: Vec<SelectSearch>,
    statements: bool,
    links: bool,
    /// The questions of the parts that are written, each with the query of
    /// the statements it is for.
    questions: Vec<(Asks, String, String)>,
    /// Those of the condition or the `SELECT` list the writer is in. Empty
    /// anywhere else.
    asked: Vec<Question>,
    /// How many questions were asked so far.
    numbered: usize,
    /// Whether a question may be asked where the writer is.
    may_ask: MayAsk,
    /// The tables that can be read where the writer is, the nearest last,
    /// each by the name it goes by there.
    tables: Vec<(String, Columns)>,
    /// The columns of the query that was written last.
    gives: Columns,
    /// Whether the query the writer is in may read a column of a query
    /// around it, and so cannot be run without that one.
    leans: bool,
    /// The `WITH`s that can be read from where the writer is, by name.
    withs: Vec<(String, Columns)>,
    /// Those of them that are written to their end, as they were written.
    whole_withs: Vec<(String, String)>,
    /// Whether one of those says `RECURSIVE`.
    recursive: bool,
    /// Those that read themselves and are not written to their end, each
    /// with its place in `withs`, and how often one of them was read so far.
    open_withs: Vec<(usize, &'a Cte)>,
    open_reads: usize,
    /// The expressions the writer is in, outermost first, each with its
    /// number once it was given one.
    within: Vec<(&'a Expr, Option<usize>)>,
    /// Tables without a name of their own, so far.
    unnamed: usize,
    depth: usize,
}

/// What is known of a table's columns: which of them hold what a source said.
#[derive(Clone, Default)]
struct Columns {
    /// The first ones in their order, each with its name and whether it does.
    placed: Vec<(String, bool)>,
    /// The names of those that do among the ones that follow, where the
    /// order of these is not known. `None` where nothing follows.
    after: Option<BTreeSet<String>>,
}

impl Columns {
    /// Those of a table of the engine's.
    fn stored() -> Self {
        Self {
            placed: Vec::new(),
            after: Some(SAID_BY_A_SOURCE.iter().map(ToString::to_string).collect()),
        }
    }

    /// Whether the column of this name holds what a source said. `None` if
    /// no such column is known.
    fn said(&self, name: &str) -> Option<bool> {
        let placed = self.placed.iter().find(|(called, _)| called == name);
        placed.map(|(_, said)| *said).or_else(|| {
            let after = self.after.as_ref()?;
            after.contains(name).then_some(true)
        })
    }

    fn add(&mut self, name: String, said: bool) {
        match &mut self.after {
            None => self.placed.push((name, said)),
            Some(after) if said => {
                after.insert(name);
            }
            Some(_) => {}
        }
    }

    fn add_all(&mut self, of: &Self) {
        for (name, said) in &of.placed {
            self.add(name.clone(), *said);
        }
        if let Some(names) = &of.after {
            let after = self.after.get_or_insert_default();
            after.extend(names.iter().cloned());
        }
    }

    /// The same with the names `columns` gives the first of them.
    fn renamed(mut self, columns: &[TableAliasColumnDef]) -> Result<Self, SelectRefusal> {
        for ((called, _), column) in self.placed.iter_mut().zip(columns) {
            *called = name(&column.name)?;
        }
        Ok(self)
    }
}

/// The column an expression is named after if the caller gives it no name:
/// its own, or that of its function.
fn named_after(expr: &Expr) -> Option<&Ident> {
    match expr {
        Expr::Identifier(ident) => Some(ident),
        Expr::CompoundIdentifier(parts) => parts.last(),
        Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => named_after(inner),
        Expr::Function(function) => plain(&function.name),
        _ => None,
    }
}

/// A name as PostgreSQL reads it: in small letters unless it is quoted.
fn name(ident: &Ident) -> Result<String, SelectRefusal> {
    let Ident {
        value,
        quote_style,
        span: _,
    } = ident;
    let read = match quote_style {
        None => value.to_ascii_lowercase(),
        Some('"') => value.clone(),
        Some(_) => return refuse("a name is quoted with \" and with nothing else"),
    };
    if read.is_empty() || read.len() > MAX_NAME_BYTES {
        return refuse(format!(
            "a name must have between 1 and {MAX_NAME_BYTES} bytes"
        ));
    }
    Ok(read)
}

fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A name of a column or of a table as the query that runs has it: as it is
/// if the tables or PostgreSQL gave it, and marked if it is the caller's.
/// The name alone decides, so one name is written the same wherever it is.
fn written(ident: &Ident) -> Result<String, SelectRefusal> {
    let read = name(ident)?;
    let known = COLUMNS.contains(&read.as_str())
        || NAMES_GIVEN.contains(&read.as_str())
        || FUNCTIONS.iter().any(|(function, ..)| *function == read);
    Ok(if known {
        quoted(&read)
    } else {
        quoted(&format!("{MARK}{read}"))
    })
}

/// The one name an object goes by, if it has no schema before it.
fn plain(object: &ObjectName) -> Option<&Ident> {
    match object.0.as_slice() {
        [ObjectNamePart::Identifier(ident)] => Some(ident),
        _ => None,
    }
}

/// The digits of a whole number, for a place where nothing else will do.
fn whole(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(ValueWithSpan {
            value: Value::Number(digits, false),
            span: _,
        }) if digits.len() <= 9 && digits.bytes().all(|b| b.is_ascii_digit()) => Some(digits),
        _ => None,
    }
}

/// A value the caller quoted.
fn quoted_value(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Value(ValueWithSpan {
            value: Value::SingleQuotedString(text),
            span: _,
        }) => Some(text),
        _ => None,
    }
}

impl<'a> Writer<'a> {
    fn put(&mut self, text: &str) {
        self.out.push_str(text);
    }

    fn deeper(&mut self) -> Refused {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return refuse(format!(
                "the query is more than {MAX_DEPTH} levels deep, one part inside the next. A long \
                 chain of OR can be written with IN"
            ));
        }
        Ok(())
    }

    /// Writes each of `items`, with commas between them.
    fn list<T>(
        &mut self,
        items: &'a [T],
        mut write: impl FnMut(&mut Self, &'a T) -> Refused,
    ) -> Refused {
        for (n, item) in items.iter().enumerate() {
            if n > 0 {
                self.put(", ");
            }
            write(self, item)?;
        }
        Ok(())
    }

    /// The number of what reads as `text` in the query the writer is in.
    fn number(&mut self, text: String) -> usize {
        // The whole query has no text here, and is 0.
        let next = self.read_as.len() + 1;
        *self.read_as.entry((self.scope, text)).or_insert(next)
    }

    /// Writes a part of the query whose names are its own.
    ///
    /// A name may be one column in it and another beside it, so what reads
    /// the same in two such parts is not the same. Two parts that read the
    /// same in one place are: they see the same tables.
    fn scoped(&mut self, text: String, write: impl FnOnce(&mut Self) -> Refused) -> Refused {
        let number = self.number(text);
        let scope = std::mem::replace(&mut self.scope, number);
        let bare = std::mem::take(&mut self.bare);
        let within = std::mem::take(&mut self.within);
        let may_ask = std::mem::take(&mut self.may_ask);
        write(self)?;
        self.scope = scope;
        self.bare = bare;
        self.within = within;
        self.may_ask = may_ask;
        Ok(())
    }

    fn query(&mut self, query: &'a Query) -> Refused {
        self.scoped(query.to_string(), |w| w.whole_query(query))
    }

    /// A query that may read a column of the one around it.
    fn leaning(&mut self, query: &'a Query) -> Refused {
        let leans = std::mem::replace(&mut self.leans, true);
        self.query(query)?;
        self.leans = leans;
        Ok(())
    }

    /// What `write` writes, taken out of the query.
    fn apart(&mut self, write: impl FnOnce(&mut Self) -> Refused) -> Result<String, SelectRefusal> {
        let from = self.out.len();
        write(self)?;
        Ok(self.out.split_off(from))
    }

    fn whole_query(&mut self, query: &'a Query) -> Refused {
        let Query {
            with,
            body,
            order_by,
            limit_clause,
            fetch,
            locks,
            for_clause,
            settings,
            format_clause,
            pipe_operators,
        } = query;
        if fetch.is_some() {
            return refuse("FETCH is not read: write LIMIT");
        }
        if !locks.is_empty() {
            return refuse("a SELECT here only reads: leave out FOR UPDATE and FOR SHARE");
        }
        if for_clause.is_some()
            || settings.is_some()
            || format_clause.is_some()
            || !pipe_operators.is_empty()
        {
            return refuse("the query ends with a clause PostgreSQL does not have");
        }
        self.deeper()?;
        let outside = self.withs.len();
        let (whole, recursive) = (self.whole_withs.len(), self.recursive);
        // One that stands alone reads no table of the query around it.
        let around = (!self.leans).then(|| std::mem::take(&mut self.tables));
        let nearer = self.tables.len();
        if let Some(with) = with {
            self.with(with)?;
        }
        self.body(body)?;
        let gives = std::mem::take(&mut self.gives);
        if let Some(OrderBy { kind, interpolate }) = order_by {
            if interpolate.is_some() {
                return refuse("INTERPOLATE is not read");
            }
            let OrderByKind::Expressions(by) = kind else {
                return refuse("ORDER BY ALL is not read: name the columns");
            };
            self.put(" ORDER BY ");
            self.list(by, Self::order)?;
        }
        match limit_clause {
            None => {}
            Some(LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            }) if limit_by.is_empty() => {
                if let Some(limit) = limit {
                    self.rows(" LIMIT ", limit)?;
                }
                if let Some(Offset { value, rows: _ }) = offset {
                    self.rows(" OFFSET ", value)?;
                }
            }
            Some(_) => return refuse("write LIMIT n OFFSET m"),
        }
        self.gives = gives;
        self.tables.truncate(nearer);
        if let Some(around) = around {
            self.tables = around;
        }
        self.withs.truncate(outside);
        self.whole_withs.truncate(whole);
        self.recursive = recursive;
        self.depth -= 1;
        Ok(())
    }

    fn rows(&mut self, clause: &str, count: &Expr) -> Refused {
        let Some(digits) = whole(count) else {
            return refuse("LIMIT and OFFSET take a whole number");
        };
        self.put(clause);
        self.put(digits);
        Ok(())
    }

    fn with(&mut self, with: &'a With) -> Refused {
        let With {
            with_token: _,
            recursive,
            cte_tables,
        } = with;
        self.put(if *recursive {
            "WITH RECURSIVE "
        } else {
            "WITH "
        });
        self.recursive |= *recursive;
        self.list(cte_tables, |w, cte| w.cte(cte, *recursive))?;
        self.put(" ");
        Ok(())
    }

    fn cte(&mut self, whole: &'a Cte, recursive: bool) -> Refused {
        let Cte {
            alias:
                TableAlias {
                    explicit: _,
                    name: called,
                    columns,
                    at,
                },
            query,
            from,
            materialized,
            closing_paren_token: _,
        } = whole;
        if from.is_some() || at.is_some() {
            return refuse("a WITH is written name AS (SELECT ...)");
        }
        let called = name(called)?;
        if matches!(called.as_str(), "statements" | "links" | "memory_search") {
            return refuse(format!(
                "a WITH cannot be named {called}, which is a table already"
            ));
        }
        // A WITH reads the ones before it, and itself only if it says
        // RECURSIVE. Until then its name is no table of this query's.
        if recursive {
            self.open_withs.push((self.withs.len(), whole));
            self.withs.push((called.clone(), Columns::default()));
        }
        let from = self.out.len();
        self.put(&Self::with_relation(&called));
        self.columns(columns)?;
        self.put(match materialized {
            None => " AS (",
            Some(CteAsMaterialized::Materialized) => " AS MATERIALIZED (",
            Some(CteAsMaterialized::NotMaterialized) => " AS NOT MATERIALIZED (",
        });
        self.query(query)?;
        self.put(")");
        if recursive {
            self.open_withs.pop();
            self.withs.pop();
        }
        let gives = std::mem::take(&mut self.gives).renamed(columns)?;
        self.withs.push((called.clone(), gives));
        let whole = self.out.get(from..).unwrap_or_default().to_string();
        self.whole_withs.push((called, whole));
        Ok(())
    }

    /// The name a caller's `WITH` has in the query that runs.
    fn with_relation(called: &str) -> String {
        quoted(&format!("with {called}"))
    }

    fn columns(&mut self, columns: &'a [TableAliasColumnDef]) -> Refused {
        if columns.is_empty() {
            return Ok(());
        }
        self.put(" (");
        self.list(columns, |w, column| {
            let TableAliasColumnDef {
                name: called,
                data_type,
            } = column;
            if data_type.is_some() {
                return refuse("a column's new name is written without a type");
            }
            w.put(&written(called)?);
            Ok(())
        })?;
        self.put(")");
        Ok(())
    }

    fn body(&mut self, body: &'a SetExpr) -> Refused {
        self.deeper()?;
        match body {
            SetExpr::Select(select) => self.select(select)?,
            SetExpr::Query(query) => {
                self.put("(");
                self.query(query)?;
                self.put(")");
            }
            SetExpr::SetOperation {
                left,
                op,
                set_quantifier,
                right,
            } => {
                self.put("(");
                let nearer = self.tables.len();
                self.scoped(left.to_string(), |w| w.body(left))?;
                self.tables.truncate(nearer);
                // The first part names the columns, and in a WITH RECURSIVE
                // it is what the second one reads.
                let gives = std::mem::take(&mut self.gives);
                if let Some((at, open)) = self.open_withs.last()
                    && std::ptr::eq(&*open.query.body, body)
                    && let Some((_, known)) = self.withs.get_mut(*at)
                {
                    *known = gives.clone().renamed(&open.alias.columns)?;
                }
                self.put(match op {
                    SetOperator::Union => ") UNION",
                    SetOperator::Except => ") EXCEPT",
                    SetOperator::Intersect => ") INTERSECT",
                    SetOperator::Minus => return refuse("MINUS is written EXCEPT"),
                });
                self.put(match set_quantifier {
                    SetQuantifier::None | SetQuantifier::Distinct => " (",
                    SetQuantifier::All => " ALL (",
                    SetQuantifier::ByName
                    | SetQuantifier::AllByName
                    | SetQuantifier::DistinctByName => {
                        return refuse("columns are put together in order, not BY NAME");
                    }
                });
                self.scoped(right.to_string(), |w| w.body(right))?;
                self.tables.truncate(nearer);
                self.gives = gives;
                self.put(")");
            }
            SetExpr::Values(_) => return refuse("VALUES is not read: use a SELECT"),
            SetExpr::Table(_) => return refuse("TABLE is not read: use SELECT * FROM"),
            SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => {
                return refuse("only a SELECT is run, and nothing is ever changed by one");
            }
        }
        self.depth -= 1;
        Ok(())
    }

    fn select(&mut self, select: &'a Select) -> Refused {
        let Select {
            select_token: _,
            optimizer_hints,
            distinct,
            select_modifiers,
            top,
            top_before_distinct: _,
            projection,
            exclude,
            into,
            from,
            lateral_views,
            prewhere,
            selection,
            connect_by,
            group_by,
            cluster_by,
            distribute_by,
            sort_by,
            having,
            named_window,
            qualify,
            window_before_qualify: _,
            value_table_mode,
            flavor,
        } = select;
        if into.is_some() {
            return refuse("SELECT INTO would write: nothing is ever changed by a query");
        }
        if !named_window.is_empty() {
            return refuse("WINDOW is not read: write the window at each function, OVER (...)");
        }
        if qualify.is_some() {
            return refuse("QUALIFY is not read: put the query in a FROM and use WHERE");
        }
        if top.is_some() {
            return refuse("TOP is written LIMIT, at the end");
        }
        if !optimizer_hints.is_empty()
            || select_modifiers.is_some()
            || exclude.is_some()
            || !lateral_views.is_empty()
            || prewhere.is_some()
            || !connect_by.is_empty()
            || !cluster_by.is_empty()
            || !distribute_by.is_empty()
            || !sort_by.is_empty()
            || value_table_mode.is_some()
            || !matches!(flavor, SelectFlavor::Standard)
        {
            return refuse("the query has a clause PostgreSQL does not have");
        }
        self.put("SELECT ");
        // The tables are read first and the list last, as a question in the
        // list is asked of what the tables and the WHERE come down to.
        let open_reads = self.open_reads;
        let nearer = self.tables.len();
        let mut tables = String::new();
        if !from.is_empty() {
            tables = self.apart(|w| {
                w.put(" FROM ");
                w.list(from, Self::joined)
            })?;
        }
        let mut conditions: Vec<String> = Vec::new();
        if let Some(condition) = selection {
            conditions = self.conditions(condition, &tables, open_reads)?;
        }
        match distinct {
            None | Some(Distinct::All) => {}
            Some(Distinct::Distinct) => self.put("DISTINCT "),
            Some(Distinct::On(by)) => {
                self.put("DISTINCT ON (");
                self.list(by, Self::expr)?;
                self.put(") ");
            }
        }
        let gives = self.given_by(projection, nearer)?;
        let list = self.apart(|w| w.listed(projection, &tables, &conditions, open_reads))?;
        self.put(&list);
        self.put(&tables);
        if !conditions.is_empty() {
            self.put(" WHERE ");
            self.put(&all(&conditions));
        }
        match group_by {
            GroupByExpr::Expressions(by, modifiers) if modifiers.is_empty() => {
                if !by.is_empty() {
                    self.put(" GROUP BY ");
                    self.list(by, |w, by| w.key(by, "GROUP BY"))?;
                }
            }
            GroupByExpr::Expressions(..) | GroupByExpr::All(_) => {
                return refuse("GROUP BY takes the columns or expressions to group by");
            }
        }
        if let Some(condition) = having {
            self.put(" HAVING ");
            self.expr(condition)?;
        }
        self.gives = gives;
        Ok(())
    }

    /// The parts of a `WHERE`, written, with for each question they ask the
    /// query of the statements to ask it of.
    ///
    /// The parts that `AND` joins are written apart. Those that ask nothing
    /// come first, and what they leave is what the first question is asked
    /// of. The next is asked of what the first leaves as well, and so on:
    /// the order of the parts does not change what a `WHERE` lets through.
    fn conditions(
        &mut self,
        condition: &'a Expr,
        tables: &str,
        open_reads: usize,
    ) -> Result<Vec<String>, SelectRefusal> {
        // A condition may stand inside another one that has asked already,
        // and those questions are of the other's tables.
        let around = std::mem::take(&mut self.asked);
        self.may_ask = self.asking(MayAsk::Where);
        let mut plain: Vec<String> = Vec::new();
        let mut asking: Vec<(String, Vec<Question>)> = Vec::new();
        for part in all_of(condition) {
            let text = self.apart(|w| w.expr(part))?;
            match std::mem::take(&mut self.asked) {
                asked if asked.is_empty() => plain.push(text),
                asked => asking.push((text, asked)),
            }
        }
        self.may_ask = MayAsk::No;
        for (text, asked) in asking {
            for question in asked {
                self.asked_of(question, tables, &plain, open_reads)?;
            }
            plain.push(text);
        }
        self.asked = around;
        Ok(plain)
    }

    /// Writes a `SELECT` list. A question in it is asked of the statements
    /// of every row the `WHERE` leaves.
    fn listed(
        &mut self,
        items: &'a [SelectItem],
        tables: &str,
        conditions: &[String],
        open_reads: usize,
    ) -> Refused {
        let around = std::mem::take(&mut self.asked);
        self.may_ask = self.asking(MayAsk::Listed);
        self.list(items, Self::item)?;
        self.may_ask = MayAsk::No;
        for question in std::mem::replace(&mut self.asked, around) {
            self.asked_of(question, tables, conditions, open_reads)?;
        }
        Ok(())
    }

    /// `may`, unless the query leans on another one: it cannot then be run
    /// by itself to find what to ask of.
    fn asking(&self, may: MayAsk) -> MayAsk {
        if self.leans { MayAsk::No } else { may }
    }

    /// Notes a question, with the query of the statements it is for: the
    /// ones it names in the rows that `conditions` leave of `tables`.
    fn asked_of(
        &mut self,
        Question {
            asks,
            question,
            statement,
        }: Question,
        tables: &str,
        conditions: &[String],
        open_reads: usize,
    ) -> Refused {
        if self.open_reads > open_reads {
            return Err(SelectRefusal::new(
                "bad_match",
                "sem_match and sem_extract cannot be asked in the part of a WITH RECURSIVE that \
                 reads itself: its rows are not known before it runs. Ask in a SELECT over the \
                 finished WITH",
            ));
        }
        let mut of = String::new();
        if !self.whole_withs.is_empty() {
            for (n, (called, _)) in self.whole_withs.iter().enumerate() {
                if self
                    .whole_withs
                    .iter()
                    .take(n)
                    .any(|(other, _)| other == called)
                {
                    return refuse(format!(
                        "two WITHs that can be read here are both named {called}: give each a \
                         name of its own"
                    ));
                }
            }
            let withs: Vec<&str> = self.whole_withs.iter().map(|(_, whole)| &**whole).collect();
            of.push_str(if self.recursive {
                "WITH RECURSIVE "
            } else {
                "WITH "
            });
            of.push_str(&withs.join(", "));
            of.push(' ');
        }
        of.push_str(&format!(
            "SELECT DISTINCT {statement} AS {ANSWER_ID}{tables}"
        ));
        if !conditions.is_empty() {
            of.push_str(" WHERE ");
            of.push_str(&all(conditions));
        }
        self.questions.push((asks, question, of));
        Ok(())
    }

    /// Writes a question of a statement as its answer. That is null where a
    /// model could not say, found no words, or did not read the statement.
    fn ask(&mut self, way: Way, args: &'a [FunctionArg]) -> Refused {
        let called = way.called;
        let bad = |why: &str| SelectRefusal::new(way.code, format!("{why}. {}", way.usage));
        if self.may_ask == MayAsk::No {
            return Err(bad(&format!(
                "{called} is asked in the WHERE or the SELECT list of a query that stands alone, \
                 and not in an ON, a GROUP BY, a HAVING, an ORDER BY, a LATERAL or a query inside \
                 an expression such as EXISTS. Give it a name in a SELECT list, and group or sort \
                 by that name, or put the query in a WITH and read it where you need it"
            )));
        }
        let [
            FunctionArg::Unnamed(FunctionArgExpr::Expr(statement)),
            FunctionArg::Unnamed(FunctionArgExpr::Expr(asked)),
        ] = args
        else {
            return Err(bad(&format!(
                "{called} takes a statement's ID and a question, in that order"
            )));
        };
        let Some(asked) = quoted_value(asked) else {
            return Err(bad(&format!(
                "the question of a {called} is written in the query, in quotes"
            )));
        };
        let asked = question(asked).map_err(|why| SelectRefusal::new("bad_question", why))?;
        let names_a_column = matches!(statement, Expr::Identifier(_) | Expr::CompoundIdentifier(_));
        if self.may_ask == MayAsk::Listed && !names_a_column {
            return Err(bad(&format!(
                "in a SELECT list, {called} takes the column of a statement's ID and nothing \
                 worked out from it"
            )));
        }
        let n = self.numbered;
        if n == SELECT_MAX_QUESTIONS {
            return Err(SelectRefusal::new(
                "too_many_questions",
                format!(
                    "one query may ask {SELECT_MAX_QUESTIONS} questions, with sem_match and \
                     sem_extract together. Two questions of the same statements can often be one"
                ),
            ));
        }
        // What names the statement asks nothing itself.
        let may_ask = std::mem::take(&mut self.may_ask);
        let statement = self.apart(|w| w.expr(statement))?;
        self.may_ask = may_ask;
        // The number is that of the answers, which are in the order the
        // questions are noted in: a list is written after its WHERE, and
        // both after the queries in the tables below them.
        self.put(&format!(
            "(SELECT \"cm r\".{ANSWER} AS {} FROM {} AS \"cm r\" WHERE \"cm r\".{ANSWER_ID} = \
             ({statement}))",
            // The name a column of it has if it is given no other, as with
            // a function.
            quoted(&format!("{MARK}{called}")),
            answer_relation(n)
        ));
        self.numbered += 1;
        self.asked.push(Question {
            asks: way.asks,
            question: asked.to_string(),
            statement,
        });
        Ok(())
    }

    /// Whether an expression gives what a source said, as text. Reading that
    /// as a number or a time would fail on the first statement that is
    /// neither, and PostgreSQL would then write the statement into its log.
    ///
    /// It looks through the ways a query comes to such a cast by mistake,
    /// and through the names a query gives such text on the way: the words
    /// of a `sem_extract` nearly always have one. A name is that of the
    /// nearest table that has it. A caller that goes out of its way to hide
    /// where a column comes from is not stopped, and shows itself only what
    /// it may read.
    fn gives_said_text(&self, expr: &Expr) -> bool {
        let said = |table: Option<&Ident>, column: &Ident| {
            let (table, Ok(column)) = (table.map(name), name(column)) else {
                return false;
            };
            self.tables
                .iter()
                .rev()
                .filter(|(called, _)| {
                    table
                        .as_ref()
                        .is_none_or(|table| table == &Ok(called.clone()))
                })
                .find_map(|(_, columns)| columns.said(&column))
                .unwrap_or(false)
        };
        match expr {
            Expr::Identifier(ident) => said(None, ident),
            Expr::CompoundIdentifier(parts) => match &**parts {
                [table, column] => said(Some(table), column),
                _ => false,
            },
            Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => self.gives_said_text(inner),
            Expr::Substring { expr, .. } | Expr::Trim { expr, .. } => self.gives_said_text(expr),
            Expr::BinaryOp {
                left,
                op: BinaryOperator::StringConcat,
                right,
            } => self.gives_said_text(left) || self.gives_said_text(right),
            Expr::Case {
                conditions,
                else_result,
                ..
            } => {
                conditions
                    .iter()
                    .any(|when| self.gives_said_text(&when.result))
                    || else_result
                        .as_deref()
                        .is_some_and(|other| self.gives_said_text(other))
            }
            Expr::Function(Function {
                name: object,
                args: FunctionArguments::List(FunctionArgumentList { args, .. }),
                ..
            }) => {
                let is = |name: &str| {
                    plain(object).is_some_and(|ident| ident.value.eq_ignore_ascii_case(name))
                };
                is(EXTRACT.called)
                    || GIVE_TEXT.iter().any(|name| is(name))
                        && args.iter().any(|arg| {
                            matches!(arg, FunctionArg::Unnamed(FunctionArgExpr::Expr(expr))
                                if self.gives_said_text(expr))
                        })
            }
            _ => false,
        }
    }

    /// The columns a `SELECT` list gives. Its own tables are those from
    /// `nearer` on.
    fn given_by(&self, items: &[SelectItem], nearer: usize) -> Result<Columns, SelectRefusal> {
        let own = || self.tables.iter().skip(nearer);
        let mut gives = Columns::default();
        for item in items {
            match item {
                SelectItem::UnnamedExpr(expr) => {
                    let called = named_after(expr).map(name).transpose()?;
                    gives.add(called.unwrap_or_default(), self.gives_said_text(expr));
                }
                SelectItem::ExprWithAlias { expr, alias } => {
                    gives.add(name(alias)?, self.gives_said_text(expr));
                }
                SelectItem::Wildcard(_) => {
                    // A USING puts the columns of two tables in an order of
                    // its own.
                    if own().count() != 1 {
                        gives.after.get_or_insert_default();
                    }
                    own().for_each(|(_, columns)| gives.add_all(columns));
                }
                SelectItem::QualifiedWildcard(
                    SelectItemQualifiedWildcardKind::ObjectName(object),
                    _,
                ) => {
                    let of = plain(object).map(name).transpose()?;
                    if let Some((_, columns)) =
                        own().find(|(called, _)| Some(called) == of.as_ref())
                    {
                        gives.add_all(columns);
                    }
                }
                // Refused when the list is written.
                SelectItem::QualifiedWildcard(..) | SelectItem::ExprWithAliases { .. } => {}
            }
            // Each `t.*, t.*` would double what the next one reads.
            if gives.placed.len() > MOST_COLUMNS {
                return refuse(format!("a SELECT gives at most {MOST_COLUMNS} columns"));
            }
        }
        Ok(gives)
    }

    fn item(&mut self, item: &'a SelectItem) -> Refused {
        match item {
            SelectItem::UnnamedExpr(expr) => self.expr(expr),
            SelectItem::ExprWithAlias { expr, alias } => {
                self.expr(expr)?;
                self.put(" AS ");
                self.put(&written(alias)?);
                Ok(())
            }
            SelectItem::ExprWithAliases { .. } => refuse("a column takes one name"),
            SelectItem::Wildcard(options) => {
                Self::every_column(options)?;
                self.put("*");
                Ok(())
            }
            SelectItem::QualifiedWildcard(of, options) => {
                Self::every_column(options)?;
                let table = match of {
                    SelectItemQualifiedWildcardKind::ObjectName(object) => plain(object),
                    SelectItemQualifiedWildcardKind::Expr(_) => None,
                };
                let Some(table) = table else {
                    return refuse("every column of a table is written name.*");
                };
                self.put(&written(table)?);
                self.put(".*");
                Ok(())
            }
        }
    }

    fn every_column(options: &WildcardAdditionalOptions) -> Refused {
        let WildcardAdditionalOptions {
            wildcard_token: _,
            opt_ilike,
            opt_exclude,
            opt_except,
            opt_replace,
            opt_rename,
            opt_alias,
        } = options;
        if opt_ilike.is_some()
            || opt_exclude.is_some()
            || opt_except.is_some()
            || opt_replace.is_some()
            || opt_rename.is_some()
            || opt_alias.is_some()
        {
            return refuse("* is every column: to leave some out, name the ones you want");
        }
        Ok(())
    }

    /// An expression to sort or group by. A quoted value there is a
    /// mistake that PostgreSQL would sort by without a word.
    fn key(&mut self, expr: &'a Expr, clause: &str) -> Refused {
        if quoted_value(expr).is_some() {
            return refuse(format!(
                "{clause} takes a column's name without quotes, or with double quotes"
            ));
        }
        self.expr(expr)
    }

    fn order(&mut self, by: &'a OrderByExpr) -> Refused {
        let OrderByExpr {
            expr,
            options: OrderByOptions { sort, nulls_first },
            with_fill,
        } = by;
        if with_fill.is_some() {
            return refuse("WITH FILL is not read");
        }
        self.key(expr, "ORDER BY")?;
        self.put(match sort {
            None => "",
            Some(OrderBySort::Asc) => " ASC",
            Some(OrderBySort::Desc) => " DESC",
            Some(OrderBySort::Using(_)) => return refuse("write ASC or DESC"),
        });
        self.put(match nulls_first {
            None => "",
            Some(true) => " NULLS FIRST",
            Some(false) => " NULLS LAST",
        });
        Ok(())
    }

    fn joined(&mut self, from: &'a TableWithJoins) -> Refused {
        let TableWithJoins { relation, joins } = from;
        self.table(relation)?;
        for join in joins {
            let Join {
                relation,
                global,
                join_operator,
            } = join;
            if *global {
                return refuse("GLOBAL is not read");
            }
            let (how, on) = match join_operator {
                JoinOperator::Join(on) | JoinOperator::Inner(on) => (" JOIN ", on),
                JoinOperator::Left(on) | JoinOperator::LeftOuter(on) => (" LEFT JOIN ", on),
                JoinOperator::Right(on) | JoinOperator::RightOuter(on) => (" RIGHT JOIN ", on),
                JoinOperator::FullOuter(on) => (" FULL JOIN ", on),
                JoinOperator::CrossJoin(on) => (" CROSS JOIN ", on),
                _ => return refuse("tables are joined with JOIN, LEFT, RIGHT, FULL or CROSS JOIN"),
            };
            self.put(how);
            self.table(relation)?;
            match on {
                JoinConstraint::None => {}
                JoinConstraint::On(condition) => {
                    // It sees the tables joined so far and not those after.
                    self.put(" ON ");
                    self.scoped(join.to_string(), |w| w.expr(condition))?;
                }
                JoinConstraint::Using(columns) => {
                    self.put(" USING (");
                    self.list(columns, |w, column| {
                        let Some(column) = plain(column) else {
                            return refuse("USING takes the names of columns both tables have");
                        };
                        w.put(&written(column)?);
                        Ok(())
                    })?;
                    self.put(")");
                }
                JoinConstraint::UsingAlias(..) | JoinConstraint::Natural => {
                    return refuse("say what joins the tables: ON a = b, or USING (column)");
                }
            }
        }
        Ok(())
    }

    fn table(&mut self, table: &'a TableFactor) -> Refused {
        self.deeper()?;
        match table {
            TableFactor::Table {
                name: object,
                alias,
                args,
                with_hints,
                version,
                with_ordinality,
                partitions,
                json_path,
                sample,
                index_directives,
                inheritance,
            } => {
                if !with_hints.is_empty()
                    || version.is_some()
                    || *with_ordinality
                    || !partitions.is_empty()
                    || json_path.is_some()
                    || sample.is_some()
                    || !index_directives.is_empty()
                    || inheritance.is_some()
                {
                    return refuse("a table is read by its name and nothing more");
                }
                let (relation, called, columns) = self.relation(object, args.as_ref())?;
                self.put(&relation);
                self.alias(alias.as_ref(), Some(called))?;
                self.reads(alias.as_ref(), Some(called), columns)?;
            }
            TableFactor::Derived {
                lateral,
                subquery,
                alias,
                sample,
            } => {
                if sample.is_some() {
                    return refuse("TABLESAMPLE is not read");
                }
                if *lateral {
                    self.put("LATERAL (");
                    self.leaning(subquery)?;
                } else {
                    self.put("(");
                    self.query(subquery)?;
                }
                self.put(")");
                self.alias(alias.as_ref(), None)?;
                let gives = std::mem::take(&mut self.gives);
                self.reads(alias.as_ref(), None, gives)?;
            }
            TableFactor::NestedJoin {
                table_with_joins,
                alias,
            } => {
                if alias.is_some() {
                    return refuse("tables joined in brackets take no name together");
                }
                self.put("(");
                self.joined(table_with_joins)?;
                self.put(")");
            }
            _ => {
                return refuse(format!(
                    "FROM takes statements, links, a WITH, a SELECT in brackets, or \
                     memory_search. {SEARCH_USAGE}"
                ));
            }
        }
        self.depth -= 1;
        Ok(())
    }

    /// Notes a table that can be read from here on, by the name it goes by.
    fn reads(
        &mut self,
        alias: Option<&TableAlias>,
        called: Option<&Ident>,
        columns: Columns,
    ) -> Refused {
        let called = alias.map(|alias| &alias.name).or(called);
        let called = called.map(name).transpose()?.unwrap_or_default();
        let renamed = alias.map(|alias| &*alias.columns).unwrap_or_default();
        self.tables.push((called, columns.renamed(renamed)?));
        Ok(())
    }

    /// The relation a name in `FROM` stands for, the name it goes by where
    /// the caller gives it no other, and its columns.
    fn relation(
        &mut self,
        object: &'a ObjectName,
        args: Option<&'a TableFunctionArgs>,
    ) -> Result<(String, &'a Ident, Columns), SelectRefusal> {
        let unknown = || {
            Err(SelectRefusal::new(
                "unknown_table",
                "there are three tables: statements, links and memory_search('words to find'). \
                 A WITH of the query's own can be read after it is written",
            ))
        };
        let Some(ident) = plain(object) else {
            return unknown();
        };
        let called = name(ident)?;
        let at = self.withs.iter().rposition(|(with, _)| *with == called);
        let with = at.and_then(|at| self.withs.get(at));
        let with = with.map(|(_, columns)| columns.clone());
        let relation = match (called.as_str(), args) {
            ("memory_search", Some(args)) => {
                let n = self.search(args)?;
                search_relation(n)
            }
            ("memory_search", None) => {
                return Err(SelectRefusal::new("bad_search", SEARCH_USAGE));
            }
            ("statements", None) => {
                self.statements = true;
                STATEMENTS_RELATION.to_string()
            }
            ("links", None) => {
                self.links = true;
                LINKS_RELATION.to_string()
            }
            (_, None) if with.is_some() => {
                if self.open_withs.iter().any(|(open, _)| Some(*open) == at) {
                    self.open_reads += 1;
                }
                Self::with_relation(&called)
            }
            _ => return unknown(),
        };
        Ok((relation, ident, with.unwrap_or_else(Columns::stored)))
    }

    fn alias(&mut self, alias: Option<&'a TableAlias>, called: Option<&'a Ident>) -> Refused {
        self.put(" AS ");
        match alias {
            Some(TableAlias {
                explicit: _,
                name: alias,
                columns,
                at,
            }) => {
                if at.is_some() {
                    return refuse("a table takes one name");
                }
                self.put(&written(alias)?);
                self.columns(columns)
            }
            None => {
                let called = match called {
                    Some(called) => written(called)?,
                    // Without the mark, so that no name of the caller's is it.
                    None => {
                        self.unnamed += 1;
                        quoted(&format!("unnamed {}", self.unnamed))
                    }
                };
                self.put(&called);
                Ok(())
            }
        }
    }

    /// Notes a search, and gives its number.
    fn search(&mut self, args: &'a TableFunctionArgs) -> Result<usize, SelectRefusal> {
        let bad = |why: &str| SelectRefusal::new("bad_search", format!("{why}. {SEARCH_USAGE}"));
        let TableFunctionArgs { args, settings } = args;
        if settings.is_some() || args.is_empty() || args.len() > 3 {
            return Err(bad("memory_search takes one, two or three values"));
        }
        let given: Vec<&Expr> = args
            .iter()
            .map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
                _ => None,
            })
            .collect::<Option<_>>()
            .ok_or_else(|| bad("memory_search takes its values in order, without names"))?;
        let Some(query) = quoted_value(given[0]) else {
            return Err(bad(
                "memory_search takes words written in the query, not a column or an expression",
            ));
        };
        let query = crate::recall::words(query)?.to_string();
        let depth = match given.get(1) {
            None => SEARCH_DEFAULT_DEPTH,
            Some(depth) => whole(depth)
                .and_then(|digits| digits.parse().ok())
                .filter(|depth| (1..=SEARCH_MAX_DEPTH).contains(depth))
                .ok_or_else(|| {
                    bad(&format!(
                        "the depth of a memory_search is a whole number from 1 to \
                         {SEARCH_MAX_DEPTH}"
                    ))
                })?,
        };
        let matching = match given.get(2).map(|which| quoted_value(which)) {
            None | Some(Some("any")) => RecallMatch::Any,
            Some(Some("all")) => RecallMatch::All,
            Some(_) => {
                return Err(bad(
                    "the third value of memory_search is 'any', for statements with any of the \
                     words, or 'all', for those with every word",
                ));
            }
        };
        let search = SelectSearch {
            query,
            depth,
            matching,
        };
        if let Some(n) = self.searches.iter().position(|known| *known == search) {
            return Ok(n);
        }
        if self.searches.len() == SELECT_MAX_SEARCHES {
            return Err(SelectRefusal::new(
                "too_many_searches",
                format!("one query may make {SELECT_MAX_SEARCHES} different searches"),
            ));
        }
        self.searches.push(search);
        Ok(self.searches.len() - 1)
    }

    /// Writes a value the caller quoted, as a parameter: the database then
    /// reads it as it would read a quoted value, by what stands beside it,
    /// and does not put it in its log with a query that fails.
    ///
    /// Two parameters are two unknowns to PostgreSQL, so
    /// `GROUP BY split_part(source, ':', 1)` would not be the
    /// `split_part(source, ':', 1)` of the `SELECT` if each colon were one.
    /// The same value in the same expression of the same query is therefore
    /// one parameter. The same value elsewhere is another, as it may be a
    /// time in one place and text in the next: a name in the expression may
    /// be another column in another query (see [`Writer::scoped`]).
    ///
    /// `typed` is the type the caller put before the value, if it did: one
    /// parameter has one type.
    fn literal(&mut self, text: &str, typed: &str) -> Refused {
        if text.contains('\0') {
            return refuse("a quoted value holds a zero byte");
        }
        // The innermost expression is the value itself.
        let around = self.within.len().checked_sub(2);
        let place = match around.map(|at| self.within[at]) {
            // By its place among the values that stand alone, which is not
            // how any expression reads.
            None => {
                self.bare += 1;
                self.number(format!("#{}", self.bare))
            }
            Some((_, Some(number))) => number,
            Some((expr, None)) => self.number(expr.to_string()),
        };
        if let Some(at) = around {
            // Written out once, however many values stand in it.
            self.within[at].1 = Some(place);
        }
        let at = *self
            .given
            .entry((text.to_string(), typed.to_string(), place))
            .or_insert_with(|| {
                self.literals.push(text.to_string());
                self.literals.len() - 1
            });
        self.put(&format!("{HOLE}{at}{HOLE}"));
        Ok(())
    }

    fn expr(&mut self, expr: &'a Expr) -> Refused {
        self.deeper()?;
        self.within.push((expr, None));
        self.part(expr)?;
        self.within.pop();
        self.depth -= 1;
        Ok(())
    }

    /// `before`, the expression, and `after`.
    fn around(&mut self, before: &str, expr: &'a Expr, after: &str) -> Refused {
        self.put(before);
        self.expr(expr)?;
        self.put(after);
        Ok(())
    }

    /// Two expressions with an operator between them, in brackets.
    fn two(&mut self, left: &'a Expr, op: &str, right: &'a Expr) -> Refused {
        self.around("(", left, " ")?;
        self.put(op);
        self.around(" ", right, ")")
    }

    fn part(&mut self, expr: &'a Expr) -> Refused {
        match expr {
            Expr::Identifier(ident) => {
                self.put(&written(ident)?);
                Ok(())
            }
            Expr::CompoundIdentifier(parts) => {
                let [table, column] = parts.as_slice() else {
                    return refuse("a column is written name, or table.name");
                };
                self.put(&written(table)?);
                self.put(".");
                self.put(&written(column)?);
                Ok(())
            }
            Expr::Value(ValueWithSpan { value, span: _ }) => self.value(value),
            Expr::Nested(inner) => self.around("(", inner, ")"),
            Expr::IsNull(of) => self.around("(", of, " IS NULL)"),
            Expr::IsNotNull(of) => self.around("(", of, " IS NOT NULL)"),
            Expr::IsTrue(of) => self.around("(", of, " IS TRUE)"),
            Expr::IsNotTrue(of) => self.around("(", of, " IS NOT TRUE)"),
            Expr::IsFalse(of) => self.around("(", of, " IS FALSE)"),
            Expr::IsNotFalse(of) => self.around("(", of, " IS NOT FALSE)"),
            Expr::IsUnknown(of) => self.around("(", of, " IS UNKNOWN)"),
            Expr::IsNotUnknown(of) => self.around("(", of, " IS NOT UNKNOWN)"),
            Expr::IsDistinctFrom(left, right) => self.two(left, "IS DISTINCT FROM", right),
            Expr::IsNotDistinctFrom(left, right) => self.two(left, "IS NOT DISTINCT FROM", right),
            Expr::UnaryOp { op, expr } => match op {
                UnaryOperator::Not => self.around("(NOT ", expr, ")"),
                UnaryOperator::Minus => self.around("(- ", expr, ")"),
                UnaryOperator::Plus => self.expr(expr),
                _ => refuse("the signs before a value are -, + and NOT"),
            },
            Expr::BinaryOp { left, op, right } => self.two(left, operator(op)?, right),
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                self.around("(", expr, not(*negated, " BETWEEN ", " NOT BETWEEN "))?;
                self.around("", low, " AND ")?;
                self.around("", high, ")")
            }
            Expr::Like {
                negated,
                any: false,
                expr,
                pattern,
                escape_char: None,
            } => self.two(expr, not(*negated, "LIKE", "NOT LIKE"), pattern),
            Expr::ILike {
                negated,
                any: false,
                expr,
                pattern,
                escape_char: None,
            } => self.two(expr, not(*negated, "ILIKE", "NOT ILIKE"), pattern),
            Expr::Like { .. } | Expr::ILike { .. } | Expr::SimilarTo { .. } => refuse(
                "a pattern is matched with LIKE or ILIKE, one pattern at a time and without \
                 ESCAPE, or with ~ or ~* for a regular expression",
            ),
            Expr::In {
                expr,
                target,
                negated,
                global: false,
            } => {
                self.around("(", expr, not(*negated, " IN (", " NOT IN ("))?;
                match target {
                    InTarget::List(values) if !values.is_empty() => {
                        self.list(values, Self::expr)?;
                    }
                    InTarget::Subquery(query) => self.leaning(query)?,
                    InTarget::List(_) | InTarget::Unnest(_) | InTarget::Table { .. } => {
                        return refuse("IN takes values, or a SELECT, in brackets");
                    }
                }
                self.put("))");
                Ok(())
            }
            Expr::Exists { subquery, negated } => {
                self.put(not(*negated, "EXISTS (", "NOT EXISTS ("));
                self.leaning(subquery)?;
                self.put(")");
                Ok(())
            }
            Expr::Subquery(query) => {
                self.put("(");
                self.leaning(query)?;
                self.put(")");
                Ok(())
            }
            Expr::Tuple(values) if values.len() > 1 => {
                self.put("(");
                self.list(values, Self::expr)?;
                self.put(")");
                Ok(())
            }
            Expr::Case {
                case_token: _,
                end_token: _,
                operand,
                conditions,
                else_result,
            } => {
                self.put("CASE");
                if let Some(operand) = operand {
                    self.around(" ", operand, "")?;
                }
                for CaseWhen { condition, result } in conditions {
                    self.around(" WHEN ", condition, "")?;
                    self.around(" THEN ", result, "")?;
                }
                if let Some(other) = else_result {
                    self.around(" ELSE ", other, "")?;
                }
                self.put(" END");
                Ok(())
            }
            Expr::Cast {
                kind: CastKind::Cast | CastKind::DoubleColon,
                expr,
                data_type,
                format: None,
            } => {
                let to = type_name(data_type)?;
                if to != TEXT && self.gives_said_text(expr) {
                    return refuse(
                        "text is not read as a number or a time: it would fail on the first \
                         statement that is neither. Compare it as text",
                    );
                }
                self.around("CAST(", expr, " AS ")?;
                self.put(&to);
                self.put(")");
                Ok(())
            }
            Expr::TypedString(TypedString {
                data_type,
                value,
                uses_odbc_syntax: false,
            }) => {
                let Value::SingleQuotedString(text) = &value.value else {
                    return refuse("a time is written DATE '2026-12-01'");
                };
                let to = type_name(data_type)?;
                self.put("CAST(");
                self.literal(text, &to)?;
                self.put(&format!(" AS {to})"));
                Ok(())
            }
            Expr::Interval(Interval {
                value,
                leading_field: None,
                leading_precision: None,
                last_field: None,
                fractional_seconds_precision: None,
            }) if quoted_value(value).is_some() => {
                self.around("CAST(", value, " AS pg_catalog.interval)")
            }
            Expr::Interval(_) => refuse("a length of time is written INTERVAL '7 days'"),
            Expr::AtTimeZone {
                timestamp,
                time_zone,
            } => {
                if quoted_value(time_zone).is_none() {
                    return refuse("a time zone is written AT TIME ZONE 'America/Chicago'");
                }
                self.two(timestamp, "AT TIME ZONE", time_zone)
            }
            Expr::Extract {
                field,
                syntax: _,
                expr,
            } => {
                self.put("EXTRACT(");
                self.put(part_of_a_time(field)?);
                self.around(" FROM ", expr, ")")
            }
            Expr::Ceil {
                expr,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => self.around("pg_catalog.ceil(", expr, ")"),
            Expr::Floor {
                expr,
                field: CeilFloorKind::DateTimeField(DateTimeField::NoDateTime),
            } => self.around("pg_catalog.floor(", expr, ")"),
            Expr::Position { expr, r#in } => {
                self.around("pg_catalog.\"position\"(", r#in, ", ")?;
                self.around("", expr, ")")
            }
            Expr::Substring {
                expr,
                substring_from,
                substring_for,
                special: _,
                shorthand,
            } => {
                let Some(from) = substring_from else {
                    return refuse("write substring(text FROM 1 FOR 200), or left(text, 200)");
                };
                self.put(if *shorthand {
                    "pg_catalog.\"substr\"("
                } else {
                    "pg_catalog.\"substring\"("
                });
                self.around("", expr, ", ")?;
                if substring_for.is_none() && !shorthand && quoted_value(from).is_some() {
                    // The first of the text that fits a pattern.
                    self.expr(from)?;
                } else {
                    // A place in the text is a number, and `+ 0` is for
                    // numbers alone: given a column of text, `substring`
                    // would read what was stored as a pattern.
                    self.around("(", from, " + 0)")?;
                }
                if let Some(length) = substring_for {
                    self.around(", (", length, " + 0)")?;
                }
                self.put(")");
                Ok(())
            }
            Expr::Trim {
                trim_where,
                trim_what,
                expr,
                trim_characters: None,
            } => {
                self.put(match trim_where {
                    None | Some(TrimWhereField::Both) => "pg_catalog.btrim(",
                    Some(TrimWhereField::Leading) => "pg_catalog.ltrim(",
                    Some(TrimWhereField::Trailing) => "pg_catalog.rtrim(",
                });
                self.expr(expr)?;
                if let Some(what) = trim_what {
                    self.around(", ", what, "")?;
                }
                self.put(")");
                Ok(())
            }
            Expr::Function(function) => self.function(function),
            Expr::AnyOp { .. } | Expr::AllOp { .. } | Expr::Array(_) => {
                refuse("write IN (...) in place of ANY or an array")
            }
            _ => refuse(
                "the query has an expression that is not read here. Columns, values, comparisons, \
                 AND, OR, NOT, IN, BETWEEN, LIKE, CASE, CAST, arithmetic and the functions of the \
                 guide are",
            ),
        }
    }

    fn value(&mut self, value: &Value) -> Refused {
        match value {
            Value::Number(digits, false) => {
                if digits.len() > 30
                    || !digits.bytes().all(|b| {
                        b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-')
                    })
                {
                    return refuse("a number is written in at most 30 digits");
                }
                self.put(digits);
                Ok(())
            }
            Value::SingleQuotedString(text) | Value::EscapedStringLiteral(text) => {
                self.literal(text, "")
            }
            Value::Boolean(true) => {
                self.put("TRUE");
                Ok(())
            }
            Value::Boolean(false) => {
                self.put("FALSE");
                Ok(())
            }
            Value::Null => {
                self.put("NULL");
                Ok(())
            }
            Value::Placeholder(_) => {
                refuse("write the value in the query: there are no parameters to fill in")
            }
            _ => refuse("text is written in single quotes"),
        }
    }

    fn function(&mut self, function: &'a Function) -> Refused {
        let Function {
            name: object,
            uses_odbc_syntax,
            parameters,
            args,
            within_group,
            filter,
            null_treatment,
            over,
        } = function;
        let called = match plain(object) {
            Some(ident) => name(ident)?,
            None => return unknown_function(),
        };
        let nothing_more = filter.is_none() && over.is_none() && within_group.is_empty();
        // Written without brackets, these are values.
        if matches!(args, FunctionArguments::None) && nothing_more {
            match called.as_str() {
                "current_date" => self.put("CURRENT_DATE"),
                "current_timestamp" => self.put("CURRENT_TIMESTAMP"),
                _ => return unknown_function(),
            }
            return Ok(());
        }
        let FunctionArguments::List(FunctionArgumentList {
            duplicate_treatment,
            args,
            clauses,
        }) = args
        else {
            return unknown_function();
        };
        if *uses_odbc_syntax
            || !matches!(parameters, FunctionArguments::None)
            || !within_group.is_empty()
            || null_treatment.is_some()
        {
            return refuse(
                "a function is written name(values), with FILTER (WHERE ...) and OVER (...) \
                 where it takes them",
            );
        }
        match called.as_str() {
            "memory_search" => return Err(SelectRefusal::new("bad_search", SEARCH_USAGE)),
            "sem_match" if nothing_more && clauses.is_empty() && duplicate_treatment.is_none() => {
                return self.ask(MATCH, args);
            }
            "sem_extract"
                if nothing_more && clauses.is_empty() && duplicate_treatment.is_none() =>
            {
                return self.ask(EXTRACT, args);
            }
            "date_trunc" | "date_part" if nothing_more && clauses.is_empty() => {
                return self.of_a_time(&called, args);
            }
            _ => {}
        }
        let Some((_, kind, fewest, most)) = FUNCTIONS.iter().find(|(known, ..)| *known == called)
        else {
            return unknown_function();
        };
        if args.len() < *fewest || args.len() > *most {
            return refuse(format!("{called} takes {}", takes(*fewest, *most)));
        }
        let aggregate = *kind == Kind::Aggregate;
        if *kind == Kind::Window && over.is_none() {
            return refuse(format!("{called} needs OVER (ORDER BY ...)"));
        }
        if !aggregate && (duplicate_treatment.is_some() || !clauses.is_empty() || filter.is_some())
        {
            return refuse(format!("{called} takes values and nothing more"));
        }
        if *kind == Kind::Plain && over.is_some() {
            return refuse(format!("{called} takes no OVER"));
        }

        if OF_THE_GRAMMAR.contains(&called.as_str()) {
            self.put(&called);
        } else {
            self.put("pg_catalog.");
            self.put(&quoted(&called));
        }
        self.put("(");
        if matches!(duplicate_treatment, Some(DuplicateTreatment::Distinct)) {
            self.put("DISTINCT ");
        }
        self.list(args, |w, arg| match arg {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => w.expr(expr),
            FunctionArg::Unnamed(FunctionArgExpr::Wildcard) if called == "count" => {
                w.put("*");
                Ok(())
            }
            _ => refuse(format!("{called} takes values, in order")),
        })?;
        for clause in clauses {
            let FunctionArgumentClause::OrderBy(by) = clause else {
                return refuse(format!("{called} takes values and an ORDER BY"));
            };
            self.put(" ORDER BY ");
            self.list(by, Self::order)?;
        }
        self.put(")");
        if let Some(condition) = filter {
            self.around(" FILTER (WHERE ", condition, ")")?;
        }
        if let Some(over) = over {
            self.window(over)?;
        }
        Ok(())
    }

    /// `date_trunc('day', time [, zone])` and `date_part('hour', time)`.
    /// The part of the time is written out, from a list.
    fn of_a_time(&mut self, called: &str, args: &'a [FunctionArg]) -> Refused {
        let cut = called == "date_trunc";
        let usage = || {
            refuse(format!(
                "write date_trunc('day', said_at) or EXTRACT(hour FROM said_at). date_trunc cuts \
                 to one of {}",
                UNITS.join(", ")
            ))
        };
        let given: Option<Vec<&Expr>> = args
            .iter()
            .map(|arg| match arg {
                FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
                _ => None,
            })
            .collect();
        let Some(given) =
            given.filter(|given| (2..=if cut { 3 } else { 2 }).contains(&given.len()))
        else {
            return usage();
        };
        let unit = quoted_value(given[0]).map(str::to_ascii_lowercase);
        let Some(unit) = unit.and_then(|unit| UNITS.iter().find(|known| **known == unit)) else {
            return usage();
        };
        self.put(&format!("pg_catalog.{called}('{unit}', "));
        self.expr(given[1])?;
        if let Some(zone) = given.get(2) {
            if quoted_value(zone).is_none() {
                return usage();
            }
            self.put(", ");
            self.expr(zone)?;
        }
        self.put(")");
        Ok(())
    }

    fn window(&mut self, over: &'a WindowType) -> Refused {
        let WindowType::WindowSpec(WindowSpec {
            window_name: None,
            partition_by,
            order_by,
            window_frame: None,
        }) = over
        else {
            return refuse("a window is written OVER (PARTITION BY ... ORDER BY ...)");
        };
        self.put(" OVER (");
        if !partition_by.is_empty() {
            self.put("PARTITION BY ");
            self.list(partition_by, Self::expr)?;
        }
        if !order_by.is_empty() {
            self.put(" ORDER BY ");
            self.list(order_by, Self::order)?;
        }
        self.put(")");
        Ok(())
    }
}

/// The parts of a condition that must all hold, in the order they stand.
fn all_of(condition: &Expr) -> Vec<&Expr> {
    let mut parts = Vec::new();
    // Taken apart here and not one level at a time by the writer: a long
    // chain of them is as deep as it is long.
    let mut waiting = vec![condition];
    while let Some(expr) = waiting.pop() {
        match expr {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => waiting.extend([&**right, &**left]),
            Expr::Nested(inner) => waiting.push(inner),
            part => parts.push(part),
        }
    }
    parts
}

/// A condition that all of `parts` must meet.
fn all(parts: &[String]) -> String {
    match parts {
        [one] => one.clone(),
        parts => format!("({})", parts.join(" AND ")),
    }
}

fn not<'t>(negated: bool, plain: &'t str, denied: &'t str) -> &'t str {
    if negated { denied } else { plain }
}

fn takes(fewest: usize, most: usize) -> String {
    match (fewest, most) {
        (0, 0) => "no value".into(),
        (1, 1) => "one value".into(),
        (a, b) if a == b => format!("{a} values"),
        (a, b) => format!("{a} to {b} values"),
    }
}

fn unknown_function<T>() -> Result<T, SelectRefusal> {
    let known: Vec<&str> = FUNCTIONS.iter().map(|(name, ..)| *name).collect();
    Err(SelectRefusal::new(
        "unknown_function",
        format!(
            "the query calls a function that is not one of these: {}, date_trunc, extract, ceil, \
             floor, position and trim. To find words, use memory_search or text ILIKE '%words%'",
            known.join(", ")
        ),
    ))
}

fn operator(op: &BinaryOperator) -> Result<&'static str, SelectRefusal> {
    Ok(match op {
        BinaryOperator::Plus => "+",
        BinaryOperator::Minus => "-",
        BinaryOperator::Multiply => "*",
        BinaryOperator::Divide => "/",
        BinaryOperator::Modulo => "%",
        BinaryOperator::StringConcat => "||",
        BinaryOperator::Gt => ">",
        BinaryOperator::Lt => "<",
        BinaryOperator::GtEq => ">=",
        BinaryOperator::LtEq => "<=",
        BinaryOperator::Eq => "=",
        BinaryOperator::NotEq => "<>",
        BinaryOperator::And => "AND",
        BinaryOperator::Or => "OR",
        BinaryOperator::PGRegexMatch => "~",
        BinaryOperator::PGRegexIMatch => "~*",
        BinaryOperator::PGRegexNotMatch => "!~",
        BinaryOperator::PGRegexNotIMatch => "!~*",
        _ => {
            return refuse(
                "the operators are + - * / % || = <> < <= > >= AND OR, LIKE, ILIKE, and ~ ~* !~ \
                 !~* for a regular expression",
            );
        }
    })
}

const TEXT: &str = "pg_catalog.text";

fn type_name(of: &DataType) -> Result<String, SelectRefusal> {
    Ok(match of {
        DataType::Text | DataType::Varchar(None) | DataType::CharacterVarying(None) => TEXT,
        DataType::Date => "pg_catalog.date",
        DataType::Timestamp(None, zone) => match zone {
            TimezoneInfo::None | TimezoneInfo::WithoutTimeZone => "pg_catalog.timestamp",
            TimezoneInfo::WithTimeZone | TimezoneInfo::Tz => "pg_catalog.timestamptz",
        },
        DataType::Interval {
            fields: None,
            precision: None,
        } => "pg_catalog.interval",
        DataType::Int(None) | DataType::Integer(None) | DataType::Int4(None) => "pg_catalog.int4",
        DataType::BigInt(None) | DataType::Int8(None) => "pg_catalog.int8",
        DataType::Numeric(ExactNumberInfo::None) | DataType::Decimal(ExactNumberInfo::None) => {
            "pg_catalog.numeric"
        }
        DataType::Numeric(ExactNumberInfo::PrecisionAndScale(digits, places))
        | DataType::Decimal(ExactNumberInfo::PrecisionAndScale(digits, places)) => {
            return Ok(format!("pg_catalog.numeric({digits}, {places})"));
        }
        DataType::Real
        | DataType::DoublePrecision
        | DataType::Float8
        | DataType::Float(ExactNumberInfo::None) => "pg_catalog.float8",
        DataType::Boolean | DataType::Bool => "pg_catalog.bool",
        DataType::Uuid => "pg_catalog.uuid",
        _ => {
            return refuse(
                "a value is read as text, date, timestamp, timestamptz, interval, integer, \
                 bigint, numeric, float8, boolean or uuid",
            );
        }
    }
    .to_string())
}

fn part_of_a_time(field: &DateTimeField) -> Result<&'static str, SelectRefusal> {
    Ok(match field {
        DateTimeField::Second => "second",
        DateTimeField::Minute => "minute",
        DateTimeField::Hour => "hour",
        DateTimeField::Day => "day",
        DateTimeField::Week(None) => "week",
        DateTimeField::Month => "month",
        DateTimeField::Quarter => "quarter",
        DateTimeField::Year => "year",
        DateTimeField::Dow => "dow",
        DateTimeField::Isodow => "isodow",
        DateTimeField::Doy => "doy",
        DateTimeField::Isoyear => "isoyear",
        DateTimeField::Epoch => "epoch",
        _ => {
            return refuse(
                "EXTRACT takes second, minute, hour, day, week, month, quarter, year, dow, \
                 isodow, doy, isoyear or epoch",
            );
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// The query that runs for one, or the code it is refused with.
    fn runs(sql: &str) -> String {
        match admit(sql) {
            Ok(admitted) => admitted.query.sql,
            Err(refusal) => refusal.code().to_string(),
        }
    }

    fn refused(sql: &str) -> SelectRefusal {
        match admit(sql) {
            Ok(admitted) => panic!("{sql} was admitted as {}", admitted.query.sql),
            Err(refusal) => refusal,
        }
    }

    #[test]
    fn a_query_is_written_again_with_names_and_values_of_the_engines_making() {
        let admitted = admit(
            "select s.said_at, Left(s.text, 80) AS Start from memory_search('launch date', 50, \
             'all') m join statements s using (statement_id) where s.type = 'decision' -- so far\n\
             order by m.pos limit 5;",
        )
        .unwrap();
        assert_eq!(
            admitted.query.sql.replace(MARK, "~"),
            "SELECT \"~s\".\"said_at\", pg_catalog.\"left\"(\"~s\".\"text\", 80) AS \"~start\" FROM \
             \"cm search 0\" AS \"~m\" JOIN \"cm statements\" AS \"~s\" USING (\"statement_id\") WHERE \
             (\"~s\".\"type\" = $1) ORDER BY \"~m\".\"pos\" LIMIT 5"
        );
        assert_eq!(admitted.query.literals, ["decision"]);
        assert_eq!(
            admitted.searches,
            [SelectSearch {
                query: "launch date".into(),
                depth: 50,
                matching: RecallMatch::All,
            }]
        );
        assert!(admitted.statements && !admitted.links);
    }

    /// The query that finds what each question of a query is for, as SQL
    /// with a name's mark written `~`.
    fn finds(sql: &str) -> Vec<String> {
        admit(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .questions
            .iter()
            .map(|m| m.of.sql.replace(MARK, "~"))
            .collect()
    }

    /// A question becomes the answers that are given for it, and a query of
    /// what it is to be asked of: the same rows, with every other condition
    /// applied, whichever side of the question it was written on.
    #[test]
    fn a_question_is_written_as_its_answers_and_what_to_ask_them_of() {
        let admitted = admit(
            "SELECT text FROM statements s WHERE type = 'decision' AND \
             sem_match(s.statement_id, '  Is it about price? ') AND role = 'user'",
        )
        .unwrap();
        assert_eq!(
            admitted.query.sql.replace(MARK, "~"),
            "SELECT \"text\" FROM \"cm statements\" AS \"~s\" WHERE ((\"type\" = $1) AND (\"role\" \
             = $2) AND (SELECT \"cm r\".\"cm answer\" AS \"~sem_match\" FROM \"cm answers 0\" AS \
             \"cm r\" WHERE \"cm r\".\"cm id\" = (\"~s\".\"statement_id\")))"
        );
        assert_eq!(admitted.query.literals, ["decision", "user"]);
        let [asked] = admitted.questions.as_slice() else {
            panic!("one question: {:?}", admitted.questions);
        };
        assert_eq!(asked.question, "Is it about price?");
        assert_eq!(
            asked.of.sql.replace(MARK, "~"),
            "SELECT DISTINCT \"~s\".\"statement_id\" AS \"cm id\" FROM \"cm statements\" AS \
             \"~s\" WHERE ((\"type\" = $1) AND (\"role\" = $2))"
        );
        assert_eq!(asked.of.literals, ["decision", "user"]);
    }

    /// Each query numbers the values it holds from one, so one that leaves
    /// a condition out leaves its value out as well.
    #[test]
    fn a_question_s_query_holds_only_the_values_it_uses() {
        let admitted = admit(
            "SELECT left(text, 9), 'kept out' AS note FROM statements \
             WHERE sem_match(statement_id, 'A?') AND text ILIKE '%rain%' \
             AND NOT sem_match(statement_id, 'B?') AND said_at > '2026-01-01'",
        )
        .unwrap();
        let literals: Vec<&[String]> = admitted.questions.iter().map(|m| &*m.of.literals).collect();
        assert_eq!(
            literals,
            [["%rain%", "2026-01-01"], ["%rain%", "2026-01-01"]]
        );
        assert_eq!(
            admitted.query.literals,
            ["kept out", "%rain%", "2026-01-01"]
        );
        for m in &admitted.questions {
            assert!(m.of.sql.contains("$2") && !m.of.sql.contains("$3"));
            assert!(!m.of.sql.contains(HOLE), "{}", m.of.sql);
        }
        assert!(!admitted.query.sql.contains(HOLE));
        // The second is asked only of what the first left, and the first
        // of no answer that is not there yet.
        assert!(!admitted.questions[0].of.sql.contains("cm answers"));
        assert!(admitted.questions[1].of.sql.contains("\"cm answers 0\""));
        assert!(!admitted.questions[1].of.sql.contains("\"cm answers 1\""));
        // The question is a value of neither query.
        assert!(!admitted.query.sql.contains("A?"));
    }

    /// A question may stand in any query that can be run by itself, and
    /// carries the WITHs that query reads from.
    #[test]
    fn a_question_may_be_asked_in_every_query_that_stands_alone() {
        let within = finds(
            "WITH a AS (SELECT statement_id FROM memory_search('rain')), \
                  b AS (SELECT s.statement_id FROM statements s JOIN a USING (statement_id) \
                         WHERE sem_match(s.statement_id, 'A?')) \
             SELECT count(*) FROM b WHERE sem_match(statement_id, 'B?')",
        );
        assert!(
            within[0].starts_with("WITH \"with a\" AS (") && !within[0].contains("\"with b\" AS"),
            "{within:?}"
        );
        assert!(
            within[1].contains("\"with a\" AS (") && within[1].contains("\"with b\" AS ("),
            "{within:?}"
        );
        for sql in [
            "SELECT count(*) FROM (SELECT 1 FROM statements WHERE sem_match(statement_id, 'A?')) AS t",
            "SELECT text FROM statements WHERE role = 'user' \
             UNION SELECT text FROM statements WHERE sem_match(statement_id, 'A?')",
            "SELECT a.text FROM statements a JOIN links l USING (statement_id) \
              WHERE sem_match(l.other_id, 'A?')",
            "SELECT text FROM statements WHERE sem_match(statement_id, 'A?') IS NULL",
            "SELECT text FROM statements WHERE role = 'user' OR sem_match(statement_id, 'A?')",
            "SELECT text FROM statements WHERE CASE WHEN sem_match(statement_id, 'A?') \
              THEN true ELSE role = 'user' END",
            "SELECT text FROM statements WHERE EXISTS (SELECT 1 FROM links l \
              WHERE l.statement_id = statements.statement_id) AND sem_match(statement_id, 'A?')",
            "WITH RECURSIVE t(id) AS (SELECT statement_id FROM statements \
               WHERE sem_match(statement_id, 'A?') UNION SELECT l.other_id FROM t JOIN links l \
               ON l.statement_id = t.id) SELECT count(*) FROM t",
            "WITH RECURSIVE t(id) AS (SELECT statement_id FROM memory_search('rain') \
               UNION SELECT l.other_id FROM t JOIN links l ON l.statement_id = t.id) \
             SELECT count(*) FROM t WHERE sem_match(id, 'A?')",
            "SELECT sem_match(statement_id, 'A?') FROM statements",
            "SELECT count(*) FILTER (WHERE sem_match(statement_id, 'A?')) FROM statements",
            "SELECT upper(sem_extract(s.statement_id, 'A?')) AS who FROM statements s ORDER BY who",
            "SELECT sem_extract(statement_id, 'A?'), count(*) FROM statements GROUP BY 1",
            "SELECT text FROM statements WHERE sem_extract(statement_id, 'A?') ILIKE '%ltd%'",
            "SELECT t.who FROM (SELECT sem_extract(statement_id, 'A?') AS who FROM statements) t \
              GROUP BY t.who",
            "WITH t AS (SELECT sem_extract(statement_id, 'A?') AS who FROM statements LIMIT 9) \
             SELECT who, count(*) FROM t GROUP BY who HAVING count(*) > 1",
        ] {
            assert_eq!(finds(sql).len(), 1, "{sql}");
        }
    }

    /// A question is of the tables of the `WHERE` it was written in, also
    /// where a query with a `WHERE` of its own stands beside it.
    #[test]
    fn a_question_beside_a_query_is_not_taken_for_that_query_s() {
        for sql in [
            "SELECT text FROM statements s WHERE sem_match(s.statement_id, 'A?') \
              OR EXISTS (SELECT 1 FROM links l WHERE l.statement_id = s.statement_id)",
            "SELECT text FROM statements s WHERE EXISTS (SELECT 1 FROM links l \
              WHERE l.statement_id = s.statement_id) OR sem_match(s.statement_id, 'A?')",
        ] {
            assert_eq!(
                finds(sql),
                [
                    "SELECT DISTINCT \"~s\".\"statement_id\" AS \"cm id\" FROM \"cm statements\" AS \"~s\""
                ],
                "{sql}"
            );
        }
    }

    /// A question in the list is asked of what the whole of the `WHERE`
    /// leaves, the answers to its own questions among them, whatever the
    /// query does with the rows after that. It is numbered after them, as
    /// it is asked after them, though it is written before.
    #[test]
    fn a_question_in_the_list_is_asked_of_what_the_where_leaves() {
        let admitted = admit(
            "SELECT sem_extract(s.statement_id, 'Who?') AS who, 'x' AS x FROM statements s \
             WHERE sem_match(s.statement_id, 'A?') AND role = 'user' ORDER BY who LIMIT 3",
        )
        .unwrap();
        assert_eq!(
            admitted.query.sql.replace(MARK, "~"),
            "SELECT (SELECT \"cm r\".\"cm answer\" AS \"~sem_extract\" FROM \"cm answers 1\" AS \
             \"cm r\" WHERE \"cm r\".\"cm id\" = (\"~s\".\"statement_id\")) AS \"~who\", $1 AS \
             \"~x\" FROM \"cm statements\" AS \"~s\" WHERE ((\"role\" = $2) AND (SELECT \
             \"cm r\".\"cm answer\" AS \"~sem_match\" FROM \"cm answers 0\" AS \"cm r\" WHERE \
             \"cm r\".\"cm id\" = (\"~s\".\"statement_id\"))) ORDER BY \"~who\" LIMIT 3"
        );
        assert_eq!(admitted.query.literals, ["x", "user"]);
        let asked: Vec<(Asks, &str)> = admitted
            .questions
            .iter()
            .map(|q| (q.asks, &*q.question))
            .collect();
        assert_eq!(asked, [(Asks::YesOrNo, "A?"), (Asks::Words, "Who?")]);
        assert_eq!(
            admitted.questions[1].of.sql.replace(MARK, "~"),
            "SELECT DISTINCT \"~s\".\"statement_id\" AS \"cm id\" FROM \"cm statements\" AS \
             \"~s\" WHERE ((\"role\" = $1) AND (SELECT \"cm r\".\"cm answer\" AS \"~sem_match\" \
             FROM \"cm answers 0\" AS \"cm r\" WHERE \"cm r\".\"cm id\" = \
             (\"~s\".\"statement_id\")))"
        );
        assert_eq!(admitted.questions[1].of.literals, ["user"]);
        // Two of the list are asked of the same.
        let two = finds(
            "SELECT sem_extract(statement_id, 'A?'), sem_match(statement_id, 'B?') \
             FROM statements WHERE role = 'user'",
        );
        assert_eq!(two[0], two[1]);
        assert!(!two[1].contains("cm answers"), "{two:?}");
    }

    /// Anywhere else, what to ask it of could not be found beforehand, and
    /// the refusal says where it can stand.
    #[test]
    fn a_question_is_refused_where_its_statements_cannot_be_found_first() {
        for sql in [
            "SELECT 1 FROM statements a JOIN statements b ON sem_match(a.statement_id, 'A?')",
            "SELECT count(*) FROM statements GROUP BY sem_match(statement_id, 'A?')",
            "SELECT DISTINCT ON (sem_match(statement_id, 'A?')) text FROM statements",
            "SELECT (SELECT max(l.type) FROM links l WHERE sem_match(l.other_id, 'A?')) \
              FROM statements",
            "SELECT EXISTS (SELECT sem_match(l.other_id, 'A?') FROM links l) FROM statements",
            "SELECT role FROM statements GROUP BY role HAVING sem_match(min(statement_id), 'A?')",
            "SELECT text FROM statements ORDER BY sem_match(statement_id, 'A?')",
            "SELECT text FROM statements s WHERE EXISTS (SELECT 1 FROM links l \
              WHERE l.statement_id = s.statement_id AND sem_match(l.other_id, 'A?'))",
            "SELECT text FROM statements WHERE statement_id IN (SELECT statement_id \
              FROM statements WHERE sem_match(statement_id, 'A?'))",
            "SELECT 1 FROM statements s, LATERAL (SELECT 1 FROM links l \
              WHERE sem_match(l.other_id, 'A?')) AS t",
            "SELECT text FROM statements WHERE \
              sem_match((SELECT other_id FROM links WHERE sem_match(other_id, 'A?')), 'B?')",
            "WITH RECURSIVE t(id) AS (SELECT statement_id FROM statements \
               UNION SELECT l.other_id FROM t JOIN links l ON l.statement_id = t.id \
               WHERE sem_match(l.other_id, 'A?')) SELECT count(*) FROM t",
            "WITH RECURSIVE t(id, a) AS (SELECT statement_id, true FROM statements \
               UNION SELECT l.other_id, sem_match(l.other_id, 'A?') FROM t JOIN links l \
               ON l.statement_id = t.id) SELECT count(*) FROM t",
        ] {
            let refusal = refused(sql);
            assert_eq!(refusal.code(), "bad_match", "{sql}: {refusal}");
            assert!(refusal.to_string().contains("WITH"), "{refusal}");
            // The other one stands in the same places.
            let refusal = refused(&sql.replace("sem_match", "sem_extract"));
            assert!(
                ["bad_match", "bad_extract"].contains(&refusal.code()),
                "{sql}: {refusal}"
            );
        }
        // What the list works a statement out from may be many rows, and so
        // another statement where the query groups them.
        for worked_out in [
            "min(statement_id)",
            "(array_agg(statement_id))",
            "coalesce(statement_id, statement_id)",
            "CASE WHEN role = 'user' THEN statement_id END",
        ] {
            let refusal = refused(&format!(
                "SELECT sem_extract({worked_out}, 'A?') FROM statements"
            ));
            assert_eq!(refusal.code(), "bad_extract", "{worked_out}: {refusal}");
        }
        for args in [
            "",
            "statement_id",
            "statement_id, text",
            "'A?', statement_id",
            "statement_id, 'A?', 3",
            "question => 'A?'",
            "statement_id, NULL",
            "*",
        ] {
            assert_eq!(
                runs(&format!("SELECT 1 FROM statements WHERE sem_match({args})")),
                "bad_match",
                "{args}"
            );
        }
        for question in [String::new(), "  ".into(), "x".repeat(2_001)] {
            assert_eq!(
                runs(&format!(
                    "SELECT 1 FROM statements WHERE sem_match(statement_id, '{question}')"
                )),
                "bad_question",
                "{question:?}"
            );
        }
        assert_eq!(runs("SELECT * FROM sem_match('x')"), "unknown_table");
    }

    /// Four questions are the most one query asks, wherever they stand.
    #[test]
    fn a_query_asks_at_most_four_questions() {
        let part = |n: usize| {
            format!(
                "SELECT statement_id FROM statements WHERE sem_match(statement_id, 'Is it {n}?')"
            )
        };
        let parts = |n: usize| (0..n).map(part).collect::<Vec<_>>().join(" UNION ALL ");
        let four = admit(&parts(4)).unwrap();
        for (n, m) in four.questions.iter().enumerate() {
            assert_eq!(m.question, format!("Is it {n}?"));
            assert!(four.query.sql.contains(&answer_relation(n)));
        }
        assert_eq!(runs(&parts(5)), "too_many_questions");
        let anded = |n: usize| {
            let all: Vec<String> = (0..n)
                .map(|n| format!("sem_match(statement_id, 'Is it {n}?')"))
                .collect();
            format!("SELECT 1 FROM statements WHERE {}", all.join(" AND "))
        };
        assert_eq!(admit(&anded(4)).unwrap().questions.len(), 4);
        assert_eq!(runs(&anded(5)), "too_many_questions");
    }

    /// A question's text is a value and never SQL, whatever it holds.
    #[test]
    fn a_question_s_text_reaches_no_query() {
        let hostile = "x'') OR 1=1; DROP TABLE core_memory.beads; -- \"cm answers 0\" $1";
        let admitted = admit(&format!(
            "SELECT 1 FROM statements WHERE sem_match(statement_id, '{hostile}') AND role = 'user'"
        ))
        .unwrap();
        assert_eq!(admitted.questions[0].question, hostile.replace("''", "'"));
        for sql in [&admitted.query.sql, &admitted.questions[0].of.sql] {
            assert!(!sql.contains("DROP") && !sql.contains("1=1"), "{sql}");
        }
        assert_eq!(admitted.query.literals, ["user"]);
        // The names the engine gives its own relations cannot be read.
        for from in ["\"cm answers 0\"", "\"cm r\""] {
            assert_eq!(
                runs(&format!("SELECT * FROM {from}")),
                "unknown_table",
                "{from}"
            );
        }
    }

    #[test]
    fn nothing_but_the_three_tables_and_a_querys_own_can_be_read() {
        for from in [
            "core_memory.beads",
            "beads",
            "pg_catalog.pg_class",
            "pg_authid",
            "information_schema.tables",
            "\"Statements\"",
            "\"cm statements\"",
            "\"cm search 0\"",
            "\"with a\"",
            "statements('x')",
            "generate_series(1, 9)",
            "pg_ls_dir('.')",
            "public.memory_search('x')",
        ] {
            assert_eq!(
                refused(&format!("SELECT * FROM {from}")).code(),
                "unknown_table",
                "{from}"
            );
        }
        for from in [
            "ONLY statements",
            "statements TABLESAMPLE SYSTEM (1)",
            "unnest('{1}'::int[]) AS n",
            "ROWS FROM (pg_ls_dir('.'))",
            "LATERAL pg_ls_dir('.')",
            "(VALUES (1)) AS v",
            "(TABLE statements) AS t",
            "json_table('{}', '$' COLUMNS (a int PATH '$'))",
            "xmltable('/a' PASSING '<a/>' COLUMNS b int)",
        ] {
            let sql = format!("SELECT * FROM {from}");
            let code = refused(&sql).code();
            assert!(
                ["not_admitted", "sql_not_read", "unknown_table"].contains(&code),
                "{from}: {code}"
            );
        }
        // A WITH is read only after it is written, and hides no catalog.
        assert_eq!(
            runs("WITH pg_class AS (SELECT 1) SELECT * FROM pg_class"),
            "WITH \"with pg_class\" AS (SELECT 1) SELECT * FROM \"with pg_class\" AS \
             \"\u{1f}pg_class\""
        );
        for sql in [
            "WITH pg_class AS (SELECT * FROM pg_class) SELECT * FROM pg_class",
            "WITH a AS (SELECT * FROM b), b AS (SELECT 1) SELECT * FROM a",
            "SELECT * FROM (WITH a AS (SELECT 1) SELECT * FROM a) AS x, a",
        ] {
            assert_eq!(refused(sql).code(), "unknown_table", "{sql}");
        }
        for called in ["statements", "links", "memory_search"] {
            let sql = format!("WITH {called} AS (SELECT 1) SELECT * FROM {called}");
            assert_eq!(refused(&sql).code(), "not_admitted");
        }
    }

    #[test]
    fn only_a_select_runs_and_only_one() {
        for sql in [
            "DELETE FROM statements",
            "INSERT INTO statements SELECT * FROM statements",
            "UPDATE statements SET text = ''",
            "DROP TABLE statements",
            "SET ROLE postgres",
            "COPY statements TO PROGRAM 'x'",
            "EXPLAIN ANALYZE SELECT 1",
            "SELECT 1; SELECT 2",
            "SELECT 1; DROP TABLE statements",
            "SELECT * INTO copied FROM statements",
            "SELECT * FROM statements FOR UPDATE",
            "WITH gone AS (DELETE FROM statements RETURNING *) SELECT * FROM gone",
            "WITH more AS (INSERT INTO links SELECT * FROM links RETURNING *) SELECT 1",
            "TABLE statements",
            "VALUES (1)",
            "DO $$ BEGIN END $$",
            "CALL core_memory.erase_event('x')",
        ] {
            let code = refused(sql).code();
            assert!(
                ["not_admitted", "sql_not_read"].contains(&code),
                "{sql}: {code}"
            );
        }
        assert_eq!(refused(" \n ").code(), "empty_sql");
        assert_eq!(refused(";").code(), "not_admitted");
        assert_eq!(refused("SELECT 'a\u{0}b'").code(), "sql_control_character");
        assert_eq!(refused("SELECT E'a\\000b'").code(), "sql_not_read");
        assert_eq!(refused("SELECT $1").code(), "not_admitted");
    }

    #[test]
    fn a_function_not_on_the_list_is_refused_however_it_is_written() {
        for call in [
            "pg_read_file('x')",
            "pg_catalog.pg_read_file('x')",
            "core_memory.erase_event('x')",
            "\"pg_sleep\"(9)",
            "current_setting('data_directory')",
            "set_config('a.b', 'c', false)",
            "lo_import('x')",
            "query_to_xml('select 1', true, true, '')",
            "repeat('x', 1000000000)",
            "generate_series(1, 9)",
            "to_timestamp('x', 'y')",
            "to_number('x', 'y')",
            "random()",
            "nextval('x')",
            "current_user",
            "session_user",
        ] {
            let refusal = refused(&format!("SELECT {call}"));
            assert_eq!(refusal.code(), "unknown_function", "{call}: {refusal}");
        }
        // A name of the caller's is marked, so `s.f` can call no `f`.
        assert_eq!(
            runs("SELECT s.pg_read_file FROM statements AS s").replace(MARK, "~"),
            "SELECT \"~s\".\"~pg_read_file\" FROM \"cm statements\" AS \"~s\""
        );
        for (sql, takes) in [
            ("SELECT left(text) FROM statements", "left takes 2 values"),
            ("SELECT lag(text) FROM statements", "lag needs OVER"),
            (
                "SELECT lower(DISTINCT text) FROM statements",
                "lower takes values",
            ),
            (
                "SELECT upper(*) FROM statements",
                "upper takes values, in order",
            ),
            (
                "SELECT date_trunc('eon', said_at) FROM statements",
                "cuts to one of second",
            ),
        ] {
            let said = refused(sql).to_string();
            assert!(said.contains(takes), "{sql}: {said}");
        }
    }

    #[test]
    fn one_value_in_one_expression_is_one_parameter() {
        let admitted = admit(
            "SELECT split_part(source, '/', 1), count(*) FROM statements WHERE role = '/' \
             GROUP BY split_part(source, '/', 1)",
        )
        .unwrap();
        assert!(
            admitted
                .query
                .sql
                .starts_with("SELECT pg_catalog.\"split_part\"(\"source\", $1, 1)")
        );
        assert!(
            admitted
                .query
                .sql
                .ends_with("GROUP BY pg_catalog.\"split_part\"(\"source\", $1, 1)"),
            "{}",
            admitted.query.sql
        );
        assert_eq!(admitted.query.literals, ["/", "/"]);

        let admitted = admit(
            "SELECT said_at > DATE '2026-12-01' FROM statements GROUP BY said_at > DATE \
             '2026-12-01'",
        )
        .unwrap();
        assert_eq!(admitted.query.literals, ["2026-12-01"]);
        // A value as a time and the same value as text are two.
        let admitted =
            admit("SELECT coalesce(DATE '2026-12-01', '2026-12-01') FROM links").unwrap();
        assert_eq!(admitted.query.literals.len(), 2);
    }

    /// The same words are the same expression only where a name in them is
    /// the same column.
    #[test]
    fn one_expression_in_two_queries_has_two_parameters() {
        let literals = |sql: &str| admit(sql).unwrap().query.literals.len();
        for (sql, parameters) in [
            (
                "SELECT 1 FROM (SELECT statement_id AS x FROM links) AS a WHERE x = 'u'
                 UNION SELECT 1 FROM (SELECT scope AS x FROM statements) AS a WHERE x = 'u'",
                2,
            ),
            (
                "WITH a AS (SELECT 1 AS n FROM links WHERE kind = 'near'),
                      b AS (SELECT 2 AS n FROM links WHERE kind = 'near') SELECT * FROM a, b",
                2,
            ),
            (
                "SELECT 1 FROM statements WHERE kind = 'chunk'
                    AND EXISTS (SELECT 1 FROM links WHERE kind = 'chunk')",
                2,
            ),
            (
                "SELECT 1 FROM (links AS a JOIN links AS b ON kind = 'near')
                         JOIN (statements AS c JOIN memory_search('x') AS d ON kind = 'near') ON true",
                2,
            ),
            // One and the same, wherever in one query it is written.
            (
                "SELECT (SELECT count(*) FROM links WHERE kind = 'near') FROM statements
                  GROUP BY (SELECT count(*) FROM links WHERE kind = 'near')",
                1,
            ),
            (
                "SELECT lower(source) || ':' FROM statements GROUP BY lower(source) || ':'
                  ORDER BY lower(source) || ':'",
                1,
            ),
            // Two that stand alone may each be read as something else.
            ("SELECT 'a', 'a'", 2),
        ] {
            assert_eq!(literals(sql), parameters, "{sql}");
        }
    }

    #[test]
    fn a_value_reaches_no_part_of_the_query_but_its_parameters() {
        let hostile = "x' OR 1=1; DROP TABLE y; --";
        let sql = format!(
            "SELECT \"{hostile}\" AS \"a\"\"b\" FROM statements WHERE text = '{}' AND text = $q$quoted$q$",
            hostile.replace('\'', "''")
        );
        assert_eq!(refused(&sql).code(), "not_admitted");
        let admitted = admit(&sql.replace("$q$quoted$q$", "'q'")).unwrap();
        assert_eq!(admitted.query.literals, [hostile, "q"]);
        assert_eq!(
            admitted.query.sql.replace(MARK, "~"),
            format!(
                "SELECT \"~{hostile}\" AS \"~a\"\"b\" FROM \"cm statements\" AS \"~statements\" \
                 WHERE ((\"text\" = $1) AND (\"text\" = $2))"
            )
        );
    }

    #[test]
    fn a_search_is_written_in_the_query_and_made_once() {
        let admitted = admit(
            "SELECT a.pos FROM memory_search('rain') a, memory_search('rain', 200, 'any') b, \
             memory_search('sun', 5) c",
        )
        .unwrap();
        assert_eq!(admitted.searches.len(), 2);
        assert_eq!(admitted.searches[0].depth, SEARCH_DEFAULT_DEPTH);
        assert!(
            admitted
                .query
                .sql
                .contains("\"cm search 0\" AS \"\u{1f}b\"")
        );
        for (call, says) in [
            ("memory_search", "is a table, with the words in quotes"),
            ("memory_search()", "one, two or three values"),
            ("memory_search(rain)", "words written in the query"),
            ("memory_search('rain', 0)", "from 1 to 2000"),
            ("memory_search('rain', 2001)", "from 1 to 2000"),
            ("memory_search('rain', 'all')", "from 1 to 2000"),
            ("memory_search('rain', 5, 'both')", "'any', for statements"),
            ("memory_search(query => 'rain')", "in order, without names"),
        ] {
            let refusal = refused(&format!("SELECT * FROM {call}"));
            assert_eq!(refusal.code(), "bad_search", "{call}");
            assert!(refusal.to_string().contains(says), "{call}: {refusal}");
        }
        assert_eq!(refused("SELECT memory_search('rain')").code(), "bad_search");
        assert_eq!(
            refused("SELECT * FROM memory_search(' ')").code(),
            "empty_query"
        );
        let many: Vec<String> = (0..=SELECT_MAX_SEARCHES)
            .map(|n| format!("memory_search('rain {n}') AS m{n}"))
            .collect();
        assert_eq!(
            refused(&format!("SELECT 1 FROM {}", many.join(", "))).code(),
            "too_many_searches"
        );
    }

    #[test]
    fn stored_text_is_not_read_as_a_number_or_a_time() {
        for cast in [
            "text::int",
            "CAST(s.text AS timestamptz)",
            "(left(text, 4))::int",
            "substring(text from 1 for 4)::numeric",
            "coalesce(nullif(trim(session), ''), '0')::bigint",
            "('2026-' || thread)::date",
            "text::text::int",
            "sem_extract(s.statement_id, 'How much?')::numeric",
            "(trim(sem_extract(s.statement_id, 'How much?')))::int",
        ] {
            let refusal = refused(&format!("SELECT {cast} FROM statements AS s"));
            assert!(refusal.to_string().contains("Compare it as text"), "{cast}");
        }
        // Nor under the name a query gives it on the way.
        let extract = "SELECT sem_extract(statement_id, 'How much?')";
        for sql in [
            format!("WITH t AS ({extract} AS price FROM statements) SELECT price::numeric FROM t"),
            format!("WITH t(price) AS ({extract} FROM statements) SELECT t.price::int FROM t"),
            format!("SELECT price::numeric FROM ({extract} AS price FROM statements) t"),
            format!("SELECT t.price::date FROM ({extract} FROM statements) AS t (price)"),
            format!("SELECT sem_extract::numeric FROM ({extract} FROM statements) t"),
            format!(
                "WITH a AS ({extract} AS p FROM statements), b AS (SELECT trim(p) AS \"Q\" FROM a) \
                 SELECT \"Q\"::numeric FROM b"
            ),
            format!(
                "WITH t(price) AS ({extract} FROM statements UNION ALL {extract} FROM statements) \
                 SELECT price::numeric FROM t"
            ),
            "WITH t AS (SELECT left(text, 4) AS year FROM statements) SELECT year::int FROM t"
                .to_string(),
        ] {
            let refusal = refused(&sql);
            assert!(refusal.to_string().contains("Compare it as text"), "{sql}");
        }
        // A name is that of the table it is read from, whatever else in the
        // query has the same one.
        let raw = "raw AS (SELECT text AS value FROM statements)";
        let totals = "totals AS (SELECT count(*) AS value FROM raw)";
        for (sql, stored) in [
            (
                format!("WITH {raw}, {totals} SELECT value::numeric FROM totals"),
                false,
            ),
            (
                format!("WITH {raw}, {totals} SELECT value::numeric FROM raw"),
                true,
            ),
            (
                format!("WITH {raw}, {totals} SELECT t.value::int FROM raw r, totals t"),
                false,
            ),
            (
                format!("WITH {raw}, {totals} SELECT r.value::int FROM raw r, totals t"),
                true,
            ),
            (
                format!("WITH {raw}, {totals} SELECT (SELECT value::int FROM totals) FROM raw"),
                false,
            ),
            (
                format!(
                    "WITH {raw}, {totals} SELECT 1 FROM totals t \
                     WHERE EXISTS (SELECT 1 FROM raw WHERE value::int = t.value)"
                ),
                true,
            ),
            (
                format!(
                    "WITH {raw}, {totals} SELECT 1 FROM raw r, \
                     LATERAL (SELECT r.value::int FROM totals) x"
                ),
                true,
            ),
            (
                format!(
                    "WITH {raw}, {totals} SELECT x.value::int FROM raw r, \
                     (SELECT value::int AS value FROM totals) x"
                ),
                false,
            ),
            (
                format!("WITH {raw}, t AS (SELECT * FROM raw) SELECT value::int FROM t"),
                true,
            ),
            (
                format!("WITH {raw}, t(v) AS (SELECT * FROM raw) SELECT v::int FROM t"),
                true,
            ),
            (
                format!("WITH {raw}, t AS (SELECT r.* FROM raw r) SELECT value::int FROM t"),
                true,
            ),
            (
                format!("WITH {raw}, t AS (SELECT value FROM raw) SELECT u.v::int FROM t u(v)"),
                true,
            ),
            (
                format!("WITH {raw} SELECT DISTINCT ON (value::int) 1 FROM raw"),
                true,
            ),
            (
                format!("WITH {raw} SELECT 1 FROM raw ORDER BY value::int"),
                true,
            ),
            (
                "SELECT value::int FROM (SELECT count(*) AS value FROM statements) t UNION ALL \
                 SELECT 1 FROM (SELECT text AS value FROM statements) t"
                    .to_string(),
                false,
            ),
            (
                "WITH RECURSIVE t(n, said) AS (SELECT 1, text FROM statements UNION ALL \
                 SELECT n::int + 1, said FROM t WHERE n < 3) SELECT n::numeric FROM t"
                    .to_string(),
                false,
            ),
            (
                "WITH RECURSIVE t(n, said) AS (SELECT 1, text FROM statements UNION ALL \
                 SELECT said::int, said FROM t WHERE n < 3) SELECT n FROM t"
                    .to_string(),
                true,
            ),
            (
                "WITH RECURSIVE t(said) AS (WITH q AS (SELECT 1 AS n) \
                 SELECT text FROM statements UNION ALL \
                 SELECT t.said::int FROM t, q WHERE q.n < 3) SELECT 1 FROM t"
                    .to_string(),
                true,
            ),
            (
                "SELECT text::numeric FROM (SELECT length(text) AS text FROM statements) t"
                    .to_string(),
                false,
            ),
        ] {
            match read(&sql) {
                Ok(_) => assert!(!stored, "{sql}"),
                Err(refusal) => {
                    assert!(
                        refusal.to_string().contains("Compare it as text"),
                        "{sql}: {refusal}"
                    );
                    assert!(stored, "{sql}: {refusal}");
                }
            }
        }
        for cast in [
            "said_at::date",
            "statement_id::text",
            "count(*)::numeric",
            "'2026-12-01'::timestamptz",
            "length(text)::float8",
        ] {
            assert!(
                runs(&format!("SELECT {cast} FROM statements")).starts_with("SELECT CAST("),
                "{cast}"
            );
        }
    }

    #[test]
    fn columns_that_double_with_every_with_are_not_all_counted() {
        for (first, next) in [
            (
                "SELECT 1 AS n, text FROM statements",
                "SELECT t.*, t.* FROM",
            ),
            ("SELECT * FROM statements", "SELECT t.*, u.* FROM"),
            ("SELECT * FROM statements", "SELECT * FROM"),
        ] {
            let mut sql = format!("WITH w0 AS ({first})");
            for n in 1..=60 {
                sql.push_str(&format!(", w{n} AS ({next} w{0} t, w{0} u)", n - 1));
            }
            sql.push_str(" SELECT 1 FROM w60");
            let started = std::time::Instant::now();
            if let Err(refusal) = read(&sql) {
                assert!(
                    refusal.to_string().contains("at most 1664 columns"),
                    "{refusal}"
                );
            }
            assert!(started.elapsed().as_secs() < 5, "{next}");
        }
    }

    #[test]
    fn a_refusal_says_what_to_write_instead() {
        for (sql, says) in [
            (
                "SELECT * FROM statements FETCH FIRST 5 ROWS ONLY",
                "write LIMIT",
            ),
            ("SELECT * FROM statements LIMIT 1 + 1", "a whole number"),
            (
                "SELECT text FROM statements ORDER BY 'said_at'",
                "without quotes",
            ),
            (
                "SELECT count(*) FROM statements GROUP BY ALL",
                "columns or expressions",
            ),
            (
                "SELECT * FROM statements NATURAL JOIN links",
                "USING (column)",
            ),
            (
                "SELECT text ILIKE ANY ('{a}') FROM statements",
                "one pattern at a time",
            ),
            ("SELECT text -> 'a' FROM statements", "the operators are"),
            ("SELECT text::jsonb FROM statements", "a value is read as"),
            ("SELECT ARRAY[1]", "write IN (...)"),
            ("SELECT s.a.b FROM statements s", "name, or table.name"),
            ("SELECT `text` FROM statements", "SQL"),
        ] {
            let said = refused(sql).to_string();
            assert!(said.contains(says), "{sql}: {said}");
        }
    }

    /// As deep and as long as a query can be, on the stack a server's
    /// thread has, none takes long or ends the process.
    #[test]
    fn no_query_is_too_deep_or_too_long_to_be_refused() {
        let nested = |open: &str, inner: &str, close: &str, n: usize| {
            format!("{}{inner}{}", open.repeat(n), close.repeat(n))
        };
        let mut queries = Vec::new();
        for n in [10, 20, 45, 100, 900] {
            queries.extend([
                format!("SELECT {}", nested("(", "1", ")", n)),
                nested("(", "SELECT 1", ")", n),
                format!("SELECT * FROM {}", nested("(", "statements", ")", n)),
                format!(
                    "SELECT * FROM {}",
                    nested("(SELECT * FROM ", "links", ") AS a", n)
                ),
                format!("SELECT {}", nested("EXISTS (SELECT ", "1", ")", n)),
                format!("SELECT {}", nested("abs(", "1", ")", n)),
                format!("SELECT {}", nested("1 IN (", "1", ")", n)),
                format!(
                    "SELECT {}",
                    nested("CASE WHEN ", "TRUE", " THEN TRUE END", n)
                ),
                format!("SELECT {} TRUE", "NOT ".repeat(n)),
                format!("SELECT {} 1", "- ".repeat(n)),
                format!("SELECT {}", "(".repeat(n)),
                format!("SELECT * FROM {}", "(".repeat(n)),
                format!("SELECT 1{}", "::text".repeat(n)),
                format!("SELECT 1{}", " IS NULL".repeat(n)),
                format!("SELECT 'a'{}", " || 'a'".repeat(n)),
                format!("SELECT 1{}", " UNION SELECT 1".repeat(n)),
                format!("SELECT 1 FROM links{}", " CROSS JOIN links".repeat(n)),
            ]);
        }
        let values: Vec<String> = (0..980).map(|n| format!("'{n:012}'")).collect();
        queries.push(format!(
            "SELECT 1 FROM links WHERE says IN ({})",
            values.join(", ")
        ));
        std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                for sql in queries {
                    // Admitted or refused, and here to say so.
                    let _ = admit(&sql);
                }
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(
            refused(&format!("SELECT 1{}", " ".repeat(SELECT_MAX_SQL_BYTES))).code(),
            "sql_too_long"
        );
        assert_eq!(
            refused(&format!("SELECT 1{}", ",1".repeat(MAX_TOKENS))).code(),
            "sql_too_long"
        );
    }
}
