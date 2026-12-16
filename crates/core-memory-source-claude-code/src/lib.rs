//! Reads a Claude Code session transcript as SourceEvents.
//!
//! Claude Code appends one JSON object per line to a file as a session
//! runs. This crate reads what was said in it: what the person typed and
//! what the assistant answered, one event each. Everything else is left
//! out and counted under a fixed reason: tool calls and what they returned,
//! the model's thinking, a subagent's records, the summary written at a
//! compaction, and rows the harness wrote itself.
//!
//! An event is a function of its own record and of nothing else: not the
//! file's name, the line's place in it, or the records around it. A
//! transcript read twice, whole or from a stored position, gives the same
//! events under the same identities.
//!
//! A line counts once it ends in a line feed. Claude Code may be part way
//! through writing the last one, so what follows the last line feed is left
//! for the next reading.
//!
//! The format is Claude Code's own and not a published contract. What is
//! read here was checked against transcripts written by Claude Code 2.1.332
//! to 2.1.346. A record this reader does not know is left out and counted,
//! never guessed at, and a known field of another type makes its whole
//! record unreadable.

use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Seek, SeekFrom};

use core_memory_contract::event::{MAX_ATTRIBUTE_VALUE_BYTES, MAX_IDENTIFIER_BYTES};
use core_memory_contract::{
    Actor, Content, FieldHasher, OccurredAt, Sha256Digest, SourceEvent, Structure, TimePrecision,
    Timestamp,
};
use serde::Deserialize;
use serde::de::{SeqAccess, Visitor};

/// The namespace of every event read from a transcript. A record's own ID
/// is unique in it, whichever session's file the record is found in.
pub const SOURCE_NS: &str = "claude-code/sessions";
/// The built-in profile the events are admitted under.
pub const PROFILE_ID: &str = "core.chat_transcript";
/// The transcript does not say what kind of text a message is.
pub const MEDIA_TYPE: &str = "text/plain";
/// Names the rules in this file. A change to what an event holds for the
/// same record is a new version.
pub const PARSER_CONTRACT_VERSION: &str = "claude-code-transcript/1";
/// Default cap on one line, in bytes. A line with pictures pasted into it
/// runs to megabytes; a longer one is skipped without being held.
pub const DEFAULT_MAX_LINE_BYTES: usize = 64 << 20;

const POSITION_DOMAIN: &str = "core-memory/claude-code/position/v1";
/// What the harness marks a row with when it wrote the row itself, in the
/// person's place: an interruption, the echo of a local command, a hook's
/// text.
const HARNESS_ROWS: [&str; 3] = ["harness", "local", "hook"];
/// The model named on an assistant row no model wrote.
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// Why a line of the transcript gave no event. A report counts lines under
/// these names and never quotes a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LeftOut {
    /// Longer than the reader's cap. It was skipped without being held.
    TooLong,
    /// Not UTF-8, not a JSON object, a known field of another type, or a
    /// field named twice.
    Unreadable,
    /// Neither the person's record nor the assistant's: the harness's own
    /// bookkeeping.
    OtherRecord,
    /// Marked as the person's or the assistant's, in a shape this reader
    /// does not know.
    Unrecognised,
    /// A subagent's record.
    Subagent,
    /// What a tool returned.
    ToolResult,
    /// A row the harness wrote in the person's or the assistant's place.
    Harness,
    /// The summary that stands in for earlier turns after a compaction.
    CompactSummary,
    /// Entered by something other than the person: a notification, for one.
    NotTyped,
    /// Nothing said in words: thinking, a tool call, or pictures alone.
    NoText,
    /// A statement with no record ID to know it by.
    NoIdentity,
}

impl LeftOut {
    /// Every reason, in the order a report lists them.
    pub const ALL: [LeftOut; 11] = [
        LeftOut::ToolResult,
        LeftOut::NoText,
        LeftOut::OtherRecord,
        LeftOut::Subagent,
        LeftOut::Harness,
        LeftOut::CompactSummary,
        LeftOut::NotTyped,
        LeftOut::Unrecognised,
        LeftOut::NoIdentity,
        LeftOut::Unreadable,
        LeftOut::TooLong,
    ];

    pub fn name(self) -> &'static str {
        match self {
            LeftOut::TooLong => "too_long",
            LeftOut::Unreadable => "unreadable",
            LeftOut::OtherRecord => "other_record",
            LeftOut::Unrecognised => "unrecognised",
            LeftOut::Subagent => "subagent",
            LeftOut::ToolResult => "tool_result",
            LeftOut::Harness => "harness",
            LeftOut::CompactSummary => "compact_summary",
            LeftOut::NotTyped => "not_typed",
            LeftOut::NoText => "no_text",
            LeftOut::NoIdentity => "no_identity",
        }
    }
}

/// One finished line of a transcript.
#[derive(Debug)]
pub enum Item {
    /// Something the person or the assistant said.
    Statement {
        /// The byte of the file just past this line.
        end: u64,
        /// What a reader stores with `end` to know the position again:
        /// [`position_hash`] of `end` and the record's ID.
        position: Sha256Digest,
        event: Box<SourceEvent>,
    },
    LeftOut {
        end: u64,
        why: LeftOut,
    },
}

/// The fields of a record that decide what it is. Every other field is
/// passed over without being held.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    #[serde(rename = "type")]
    kind: Option<String>,
    uuid: Option<String>,
    session_id: Option<String>,
    timestamp: Option<String>,
    cwd: Option<String>,
    is_sidechain: Option<bool>,
    is_meta: Option<bool>,
    is_compact_summary: Option<bool>,
    is_api_error_message: Option<bool>,
    row_source: Option<String>,
    origin: Option<Origin>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Origin {
    kind: Option<String>,
}

#[derive(Deserialize)]
struct Message {
    role: Option<String>,
    model: Option<String>,
    content: Option<Body>,
}

/// A message's content: plain text, or a list of blocks.
enum Body {
    Text(String),
    Blocks(Vec<Block>),
}

/// One block of a message. Only its kind and its words are held: what a
/// tool returned, a picture's bytes and the model's thinking are not.
#[derive(Deserialize)]
struct Block {
    #[serde(rename = "type")]
    kind: Option<String>,
    text: Option<String>,
}

impl<'de> Deserialize<'de> for Body {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BodyVisitor;

        impl<'de> Visitor<'de> for BodyVisitor {
            type Value = Body;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("text or a list of content blocks")
            }

            fn visit_str<E>(self, text: &str) -> Result<Body, E> {
                Ok(Body::Text(text.to_owned()))
            }

            fn visit_string<E>(self, text: String) -> Result<Body, E> {
                Ok(Body::Text(text))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Body, A::Error> {
                let mut blocks = Vec::new();
                while let Some(block) = seq.next_element::<Block>()? {
                    blocks.push(block);
                }
                Ok(Body::Blocks(blocks))
            }
        }

        // Read where it stands, so a long list of tool results is passed
        // over block by block and never held whole.
        deserializer.deserialize_any(BodyVisitor)
    }
}

impl Body {
    fn holds(&self, kind: &str) -> bool {
        match self {
            Body::Text(_) => false,
            Body::Blocks(blocks) => blocks.iter().any(|b| b.kind.as_deref() == Some(kind)),
        }
    }

    /// The words of the message, byte for byte. Text blocks are joined by
    /// a blank line; every other block is left out.
    fn into_text(self) -> String {
        match self {
            Body::Text(text) => text,
            Body::Blocks(blocks) => {
                let mut out = String::new();
                for block in blocks {
                    if block.kind.as_deref() != Some("text") {
                        continue;
                    }
                    let Some(text) = block.text.filter(|t| !t.is_empty()) else {
                        continue;
                    };
                    if !out.is_empty() {
                        out.push_str("\n\n");
                    }
                    out.push_str(&text);
                }
                out
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Speaker {
    Person,
    Assistant,
}

impl Speaker {
    fn role(self) -> &'static str {
        match self {
            Speaker::Person => "user",
            Speaker::Assistant => "assistant",
        }
    }

    fn actor(self) -> Actor {
        let (id, kind) = match self {
            Speaker::Person => ("user", "human"),
            Speaker::Assistant => ("claude-code", "agent"),
        };
        Actor {
            id: id.into(),
            kind: kind.into(),
            role: Some(self.role().into()),
        }
    }
}

/// The contract's rule for an identifier.
fn is_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_IDENTIFIER_BYTES && !value.chars().any(char::is_control)
}

/// The record's time. One that does not parse is kept as the source wrote
/// it, and the event is then ordered by when it was admitted.
fn occurred_at(raw: &str) -> Option<OccurredAt> {
    let unknown = OccurredAt {
        at: None,
        end: None,
        precision: TimePrecision::Unknown,
        raw: None,
        timezone: None,
    };
    match Timestamp::parse(raw) {
        Ok(at) => Some(OccurredAt {
            at: Some(at),
            precision: TimePrecision::Instant,
            ..unknown
        }),
        Err(_) if is_identifier(raw) => Some(OccurredAt {
            raw: Some(raw.to_owned()),
            ..unknown
        }),
        Err(_) => None,
    }
}

/// Reads one line of a transcript, given without its line feed, as an
/// event of `scope`, or says why it gives none.
pub fn read_line(scope: &str, line: &str) -> Result<Box<SourceEvent>, LeftOut> {
    let record: Record = serde_json::from_str(line).map_err(|_| LeftOut::Unreadable)?;
    let speaker = match record.kind.as_deref() {
        Some("user") => Speaker::Person,
        Some("assistant") => Speaker::Assistant,
        _ => return Err(LeftOut::OtherRecord),
    };
    if record.is_sidechain == Some(true) {
        return Err(LeftOut::Subagent);
    }
    let Some(message) = record.message else {
        return Err(LeftOut::Unrecognised);
    };
    if message.role.as_deref() != Some(speaker.role()) {
        return Err(LeftOut::Unrecognised);
    }
    let Some(body) = message.content else {
        return Err(LeftOut::Unrecognised);
    };
    if record.is_meta == Some(true) {
        return Err(LeftOut::Harness);
    }
    if record.is_compact_summary == Some(true) {
        return Err(LeftOut::CompactSummary);
    }
    match speaker {
        Speaker::Person => {
            if body.holds("tool_result") {
                return Err(LeftOut::ToolResult);
            }
            match (&record.origin, record.row_source.as_deref()) {
                // The harness says who entered the row.
                (Some(origin), _) if origin.kind.as_deref() == Some("human") => {}
                (Some(_), _) => return Err(LeftOut::NotTyped),
                (None, Some(row)) if HARNESS_ROWS.contains(&row) => return Err(LeftOut::Harness),
                // An earlier build's row says neither. Leaving out what
                // the person typed would be the worse mistake.
                (None, _) => {}
            }
        }
        Speaker::Assistant => {
            if record.is_api_error_message == Some(true)
                || message.model.as_deref() == Some(SYNTHETIC_MODEL)
            {
                return Err(LeftOut::Harness);
            }
        }
    }
    let text = body.into_text();
    if text.trim().is_empty() {
        return Err(LeftOut::NoText);
    }
    let Some(uuid) = record.uuid.filter(|id| is_identifier(id)) else {
        return Err(LeftOut::NoIdentity);
    };

    let mut attributes = BTreeMap::new();
    if let Some(cwd) = record
        .cwd
        .filter(|c| !c.is_empty() && c.len() <= MAX_ATTRIBUTE_VALUE_BYTES)
    {
        attributes.insert("cwd".to_owned(), cwd);
    }
    Ok(Box::new(SourceEvent {
        scope: scope.to_owned(),
        source_ns: SOURCE_NS.into(),
        external_id: uuid,
        revision: None,
        profile_id: PROFILE_ID.into(),
        occurred_at: record.timestamp.as_deref().and_then(occurred_at),
        actor: Some(speaker.actor()),
        media_type: MEDIA_TYPE.into(),
        content: Content::Text(text),
        structure: Structure {
            session: record.session_id.filter(|s| is_identifier(s)),
            ..Structure::default()
        },
        attributes,
        parser_contract_version: PARSER_CONTRACT_VERSION.into(),
        checkpoint: None,
        extra: BTreeMap::new(),
    }))
}

/// The hash a reader stores with a position: which record's line ends
/// there.
///
/// It covers the position and the record's ID and none of the record's
/// text, so nothing derived from what was said is left in it when the
/// statement is erased.
pub fn position_hash(end: u64, record_id: &str) -> Sha256Digest {
    let mut hasher = FieldHasher::new(POSITION_DOMAIN);
    hasher.u64(end).str(record_id);
    Sha256Digest(hasher.finish())
}

/// Whether byte `position` of `file` is where the line of the record that
/// `hash` names ends. False for a file that is shorter, was written over,
/// or is another file altogether.
pub fn position_holds<F: Read + Seek>(
    file: &mut F,
    position: u64,
    hash: &Sha256Digest,
    max_line_bytes: usize,
) -> io::Result<bool> {
    let length = file.seek(SeekFrom::End(0))?;
    if position == 0 || position > length {
        return Ok(false);
    }
    // Walk back from the line feed that ends the line to the one before it.
    let line_feed = position - 1;
    let mut block = [0u8; 8192];
    let mut upto = line_feed;
    let start = loop {
        if line_feed - upto > max_line_bytes as u64 {
            return Ok(false);
        }
        let from = upto.saturating_sub(block.len() as u64);
        let wanted = &mut block[..(upto - from) as usize];
        file.seek(SeekFrom::Start(from))?;
        file.read_exact(wanted)?;
        if let Some(i) = wanted.iter().rposition(|b| *b == b'\n') {
            break from + i as u64 + 1;
        }
        if from == 0 {
            break 0;
        }
        upto = from;
    };
    if line_feed - start > max_line_bytes as u64 {
        return Ok(false);
    }
    let mut line = vec![0u8; (position - start) as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut line)?;
    if line.pop() != Some(b'\n') {
        return Ok(false);
    }
    let Ok(text) = std::str::from_utf8(&line) else {
        return Ok(false);
    };
    let Ok(record) = serde_json::from_str::<Record>(text.trim_end_matches('\r')) else {
        return Ok(false);
    };
    Ok(record
        .uuid
        .is_some_and(|uuid| position_hash(position, &uuid) == *hash))
}

/// The finished lines of a transcript, from a position on.
///
/// It ends at the first line with no line feed, and stays ended: to read
/// what was written since, open the file again at [`Transcript::end`].
#[derive(Debug)]
pub struct Transcript<R> {
    reader: R,
    scope: String,
    end: u64,
    max_line_bytes: usize,
    buf: Vec<u8>,
    done: bool,
}

impl<R: BufRead> Transcript<R> {
    /// Reads `reader`, which stands at the start of a transcript.
    pub fn new(reader: R, scope: impl Into<String>) -> Self {
        Self::from_position(reader, scope, 0)
    }

    /// Reads `reader`, which stands at byte `position` of a transcript,
    /// where a line ended.
    pub fn from_position(reader: R, scope: impl Into<String>, position: u64) -> Self {
        Self {
            reader,
            scope: scope.into(),
            end: position,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            buf: Vec::new(),
            done: false,
        }
    }

    pub fn with_max_line_bytes(mut self, max_line_bytes: usize) -> Self {
        self.max_line_bytes = max_line_bytes;
        self
    }

    /// The byte of the file just past the last finished line read.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// Reads one finished line into `buf` without growing past the cap.
    /// `None` when no finished line is left, `Some(false)` when the line
    /// was too long and was skipped.
    fn next_line(&mut self) -> io::Result<Option<bool>> {
        self.buf.clear();
        let mut fits = true;
        let mut length: u64 = 0;
        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                return Ok(None);
            }
            let (part, used, ended) = match available.iter().position(|b| *b == b'\n') {
                Some(i) => (&available[..i], i + 1, true),
                None => (available, available.len(), false),
            };
            if fits {
                if self.buf.len() + part.len() > self.max_line_bytes {
                    fits = false;
                    self.buf.clear();
                } else {
                    self.buf.extend_from_slice(part);
                }
            }
            length += used as u64;
            self.reader.consume(used);
            if ended {
                self.end += length;
                return Ok(Some(fits));
            }
        }
    }
}

impl<R: BufRead> Iterator for Transcript<R> {
    type Item = io::Result<Item>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            let fits = match self.next_line() {
                Ok(Some(fits)) => fits,
                Ok(None) => break,
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            };
            let end = self.end;
            let left_out = |why| Some(Ok(Item::LeftOut { end, why }));
            if !fits {
                return left_out(LeftOut::TooLong);
            }
            let Ok(text) = std::str::from_utf8(&self.buf) else {
                return left_out(LeftOut::Unreadable);
            };
            let text = text.trim_end_matches('\r');
            if text.trim().is_empty() {
                continue;
            }
            return match read_line(&self.scope, text) {
                Ok(event) => Some(Ok(Item::Statement {
                    end,
                    position: position_hash(end, &event.external_id),
                    event,
                })),
                Err(why) => left_out(why),
            };
        }
        self.done = true;
        None
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::{Value, json};

    use super::*;

    const SESSION: &str = "5b1f8a52-7a4e-4c53-9d0b-2f5a4c1e8d10";

    /// A record with the fields every row of a transcript carries.
    fn record(kind: &str, uuid: &str, message: Value) -> Value {
        json!({
            "parentUuid": null,
            "isSidechain": false,
            "type": kind,
            "message": message,
            "uuid": uuid,
            "timestamp": "2026-12-14T09:30:00.250Z",
            "sessionId": SESSION,
            "cwd": "/work/api",
            "gitBranch": "main",
            "version": "2.1.346",
        })
    }

    fn typed(uuid: &str, text: &str) -> Value {
        let mut r = record("user", uuid, json!({"role": "user", "content": text}));
        r["origin"] = json!({"kind": "human"});
        r["promptSource"] = json!("sdk");
        r
    }

    fn answer(uuid: &str, blocks: Value) -> Value {
        record(
            "assistant",
            uuid,
            json!({"id": "msg_1", "role": "assistant", "model": "a-model", "content": blocks}),
        )
    }

    fn with(mut record: Value, key: &str, value: Value) -> Value {
        record[key] = value;
        record
    }

    fn read(record: &Value) -> Result<Box<SourceEvent>, LeftOut> {
        let event = read_line("work", &record.to_string());
        if let Ok(event) = &event {
            event.validate().expect("an event the engine would refuse");
        }
        event
    }

    fn text_of(event: &SourceEvent) -> &str {
        match &event.content {
            Content::Text(text) => text,
            other => panic!("not text: {other:?}"),
        }
    }

    fn left_out(record: &Value) -> LeftOut {
        read(record).expect_err("an event")
    }

    #[test]
    fn what_the_person_typed_is_an_event_of_its_own_record() {
        let event = read(&typed("u-1", "Keep the retry at three.")).unwrap();
        assert_eq!(event.scope, "work");
        assert_eq!(event.source_ns, "claude-code/sessions");
        assert_eq!(event.external_id, "u-1");
        assert_eq!(event.revision, None);
        assert_eq!(event.profile_id, "core.chat_transcript");
        assert_eq!(event.media_type, "text/plain");
        assert_eq!(event.parser_contract_version, "claude-code-transcript/1");
        assert_eq!(text_of(&event), "Keep the retry at three.");
        assert_eq!(
            event.actor,
            Some(Actor {
                id: "user".into(),
                kind: "human".into(),
                role: Some("user".into()),
            })
        );
        let occurred = event.occurred_at.as_ref().unwrap();
        assert_eq!(occurred.precision, TimePrecision::Instant);
        assert_eq!(
            occurred.at,
            Some(Timestamp::parse("2026-12-14T09:30:00.250Z").unwrap())
        );
        assert_eq!(event.structure.session.as_deref(), Some(SESSION));
        assert_eq!(
            event.structure,
            Structure {
                session: Some(SESSION.into()),
                ..Structure::default()
            }
        );
        assert_eq!(
            event.attributes,
            BTreeMap::from([("cwd".to_owned(), "/work/api".to_owned())])
        );
        assert!(event.checkpoint.is_none() && event.extra.is_empty());
    }

    #[test]
    fn a_row_that_does_not_say_who_entered_it_is_taken_as_typed() {
        let old = record("user", "u-2", json!({"role": "user", "content": "hello"}));
        assert_eq!(text_of(&read(&old).unwrap()), "hello");
        // A mark this reader does not know is not taken for the harness's.
        let marked = with(old, "rowSource", json!("something-new"));
        assert!(read(&marked).is_ok());
    }

    #[test]
    fn the_text_is_kept_byte_for_byte() {
        let text = "  two  spaces\n\ttab — and ünïcode\r\n";
        assert_eq!(text_of(&read(&typed("u-3", text)).unwrap()), text);
    }

    #[test]
    fn pictures_are_left_out_and_the_words_beside_them_kept() {
        let picture = json!({"type": "image", "source": {"type": "base64", "data": "AAAA"}});
        let both = with(
            typed("u-4", ""),
            "message",
            json!({"role": "user", "content": [picture, {"type": "text", "text": "what is this?"}]}),
        );
        assert_eq!(text_of(&read(&both).unwrap()), "what is this?");
        let alone = with(
            typed("u-5", ""),
            "message",
            json!({"role": "user", "content": [picture]}),
        );
        assert_eq!(left_out(&alone), LeftOut::NoText);
    }

    #[test]
    fn what_a_tool_returned_is_left_out() {
        let result = record(
            "user",
            "u-6",
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": "file contents"},
                {"type": "text", "text": "a note beside it"},
            ]}),
        );
        assert_eq!(left_out(&result), LeftOut::ToolResult);
    }

    #[test]
    fn rows_the_harness_wrote_are_left_out() {
        let row = || {
            record(
                "user",
                "u-7",
                json!({"role": "user", "content": "[interrupted]"}),
            )
        };
        assert_eq!(
            left_out(&with(row(), "isMeta", json!(true))),
            LeftOut::Harness
        );
        for mark in ["harness", "local", "hook"] {
            assert_eq!(
                left_out(&with(row(), "rowSource", json!(mark))),
                LeftOut::Harness,
                "{mark}"
            );
        }
        assert_eq!(
            left_out(&with(row(), "isCompactSummary", json!(true))),
            LeftOut::CompactSummary
        );
        assert_eq!(
            left_out(&with(row(), "origin", json!({"kind": "task-notification"}))),
            LeftOut::NotTyped
        );
        // An origin that does not say `human` is not taken as the person.
        assert_eq!(
            left_out(&with(row(), "origin", json!({}))),
            LeftOut::NotTyped
        );
        // What the harness says of who entered a row outweighs its mark.
        let both = with(
            with(row(), "origin", json!({"kind": "human"})),
            "rowSource",
            json!("local"),
        );
        assert!(read(&both).is_ok());
    }

    #[test]
    fn what_the_assistant_said_is_its_words_alone() {
        let event = read(&answer(
            "a-1",
            json!([
                {"type": "thinking", "thinking": "private", "signature": "s"},
                {"type": "text", "text": "First part."},
                {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}},
                {"type": "text", "text": ""},
                {"type": "text", "text": "Second part."},
            ]),
        ))
        .unwrap();
        assert_eq!(text_of(&event), "First part.\n\nSecond part.");
        assert_eq!(
            event.actor,
            Some(Actor {
                id: "claude-code".into(),
                kind: "agent".into(),
                role: Some("assistant".into()),
            })
        );
        assert_eq!(event.external_id, "a-1");
    }

    #[test]
    fn thinking_and_tool_calls_alone_are_no_statement() {
        for blocks in [
            json!([{"type": "thinking", "thinking": "private"}]),
            json!([{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]),
            json!([{"type": "text", "text": " \n"}]),
            json!([]),
        ] {
            assert_eq!(left_out(&answer("a-2", blocks)), LeftOut::NoText);
        }
    }

    #[test]
    fn an_assistant_row_no_model_wrote_is_left_out() {
        let said = || answer("a-3", json!([{"type": "text", "text": "API Error: 529"}]));
        assert_eq!(
            left_out(&with(said(), "isApiErrorMessage", json!(true))),
            LeftOut::Harness
        );
        let mut synthetic = said();
        synthetic["message"]["model"] = json!("<synthetic>");
        assert_eq!(left_out(&synthetic), LeftOut::Harness);
    }

    #[test]
    fn a_subagents_records_are_left_out() {
        for row in [
            typed("u-8", "do the search"),
            answer("a-4", json!([{"type": "text", "text": "found it"}])),
        ] {
            assert_eq!(
                left_out(&with(row, "isSidechain", json!(true))),
                LeftOut::Subagent
            );
        }
    }

    #[test]
    fn other_records_and_unknown_shapes_are_told_apart() {
        for kind in ["system", "attachment", "summary", "queue-operation"] {
            let row = record(kind, "x-1", json!({"role": "user", "content": "text"}));
            assert_eq!(left_out(&row), LeftOut::OtherRecord, "{kind}");
        }
        assert_eq!(left_out(&json!({})), LeftOut::OtherRecord);
        // The person's or the assistant's by its type, but not by its shape.
        let mut no_message = typed("u-9", "x");
        no_message.as_object_mut().unwrap().remove("message");
        assert_eq!(left_out(&no_message), LeftOut::Unrecognised);
        let other_role = record("user", "u-10", json!({"role": "assistant", "content": "x"}));
        assert_eq!(left_out(&other_role), LeftOut::Unrecognised);
        let no_content = record("assistant", "a-5", json!({"role": "assistant"}));
        assert_eq!(left_out(&no_content), LeftOut::Unrecognised);
    }

    #[test]
    fn a_statement_without_a_usable_id_is_not_admitted() {
        let mut none = typed("u-11", "x");
        none.as_object_mut().unwrap().remove("uuid");
        assert_eq!(left_out(&none), LeftOut::NoIdentity);
        assert_eq!(left_out(&typed("", "x")), LeftOut::NoIdentity);
        assert_eq!(left_out(&typed(&"u".repeat(513), "x")), LeftOut::NoIdentity);
        assert_eq!(left_out(&typed("u\n12", "x")), LeftOut::NoIdentity);
    }

    #[test]
    fn what_could_be_read_two_ways_is_unreadable() {
        for line in [
            "not json",
            "[1, 2]",
            "\"user\"",
            // A known field of another type.
            r#"{"type":"user","isSidechain":"false","message":{"role":"user","content":"x"},"uuid":"u"}"#,
            r#"{"type":"user","message":{"role":"user","content":7},"uuid":"u"}"#,
            r#"{"type":"user","origin":"human","message":{"role":"user","content":"x"},"uuid":"u"}"#,
            // A field named twice.
            r#"{"type":"user","uuid":"u","uuid":"v","message":{"role":"user","content":"x"}}"#,
        ] {
            assert_eq!(
                read_line("work", line).unwrap_err(),
                LeftOut::Unreadable,
                "{line}"
            );
        }
    }

    #[test]
    fn a_time_that_does_not_parse_is_kept_as_written() {
        let odd = with(typed("u-13", "x"), "timestamp", json!("yesterday"));
        let occurred = read(&odd).unwrap().occurred_at.clone().unwrap();
        assert_eq!(occurred.at, None);
        assert_eq!(occurred.precision, TimePrecision::Unknown);
        assert_eq!(occurred.raw.as_deref(), Some("yesterday"));

        let mut none = typed("u-14", "x");
        none.as_object_mut().unwrap().remove("timestamp");
        assert!(read(&none).unwrap().occurred_at.is_none());
    }

    #[test]
    fn fields_that_do_not_fit_are_left_off_the_event() {
        let long = with(typed("u-15", "x"), "cwd", json!("d".repeat(513)));
        assert!(read(&long).unwrap().attributes.is_empty());
        let odd = with(typed("u-16", "x"), "sessionId", json!("s\u{0007}"));
        assert_eq!(read(&odd).unwrap().structure, Structure::default());
    }

    fn file_of(rows: &[Value]) -> Vec<u8> {
        let mut out = Vec::new();
        for row in rows {
            out.extend_from_slice(row.to_string().as_bytes());
            out.push(b'\n');
        }
        out
    }

    fn items(bytes: &[u8], from: u64) -> Vec<Item> {
        Transcript::from_position(&bytes[from as usize..], "work", from)
            .collect::<io::Result<_>>()
            .unwrap()
    }

    /// What a reading gives, without the events' own allocations: where
    /// each line ended and what it was.
    fn shape(items: &[Item]) -> Vec<(u64, String)> {
        items
            .iter()
            .map(|item| match item {
                Item::Statement {
                    end,
                    event,
                    position,
                } => {
                    assert_eq!(*position, position_hash(*end, &event.external_id));
                    (*end, serde_json::to_string(event).unwrap())
                }
                Item::LeftOut { end, why } => (*end, why.name().to_owned()),
            })
            .collect()
    }

    fn session() -> Vec<Value> {
        vec![
            json!({"type": "mode", "mode": "default"}),
            typed("u-1", "Why does the export time out?"),
            answer("a-1", json!([{"type": "thinking", "thinking": "hm"}])),
            answer(
                "a-2",
                json!([{"type": "tool_use", "id": "t", "name": "Read", "input": {}}]),
            ),
            record(
                "user",
                "u-2",
                json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t", "content": "…"}]}),
            ),
            answer(
                "a-3",
                json!([{"type": "text", "text": "The page size is unbounded."}]),
            ),
            typed("u-3", "Cap it at 500."),
            answer("a-4", json!([{"type": "text", "text": "Capped at 500."}])),
        ]
    }

    #[test]
    fn a_transcript_gives_its_statements_and_where_each_line_ends() {
        let rows = session();
        let bytes = file_of(&rows);
        let read = items(&bytes, 0);
        let mut end = 0;
        let ends: Vec<u64> = rows
            .iter()
            .map(|row| {
                end += row.to_string().len() as u64 + 1;
                end
            })
            .collect();
        assert_eq!(read.len(), rows.len());
        let said: Vec<(u64, &str)> = read
            .iter()
            .filter_map(|item| match item {
                Item::Statement { end, event, .. } => Some((*end, event.external_id.as_str())),
                Item::LeftOut { .. } => None,
            })
            .collect();
        assert_eq!(
            said,
            vec![
                (ends[1], "u-1"),
                (ends[5], "a-3"),
                (ends[6], "u-3"),
                (ends[7], "a-4")
            ]
        );
        let left: Vec<&str> = read
            .iter()
            .filter_map(|item| match item {
                Item::LeftOut { why, .. } => Some(why.name()),
                Item::Statement { .. } => None,
            })
            .collect();
        assert_eq!(
            left,
            vec!["other_record", "no_text", "no_text", "tool_result"]
        );
    }

    #[test]
    fn reading_on_from_a_position_gives_what_a_whole_reading_gives() {
        let bytes = file_of(&session());
        let whole = shape(&items(&bytes, 0));
        for (cut, _) in &whole {
            let mut parts = shape(&items(&bytes[..*cut as usize], 0));
            parts.extend(shape(&items(&bytes, *cut)));
            assert_eq!(parts, whole, "cut at {cut}");
        }
    }

    #[test]
    fn a_line_still_being_written_waits_for_its_line_feed() {
        let rows = session();
        let whole = file_of(&rows);
        let last = rows[7].to_string().len() + 1;
        for missing in [1, 2, last - 1] {
            let partial = &whole[..whole.len() - missing];
            let mut reader = Transcript::new(partial, "work");
            let read: Vec<Item> = reader.by_ref().collect::<io::Result<_>>().unwrap();
            assert_eq!(read.len(), rows.len() - 1, "missing {missing}");
            assert_eq!(reader.end() as usize, whole.len() - last);
            // It stays ended, whatever is still in the reader.
            assert!(reader.next().is_none());
        }
        // A file that is only an unfinished line gives nothing.
        assert!(items(b"{\"type\":\"user\"", 0).is_empty());
        assert!(items(b"", 0).is_empty());
    }

    #[test]
    fn blank_lines_and_carriage_returns_do_not_matter() {
        let row = typed("u-1", "hello");
        let bytes = format!("\n  \r\n{row}\r\n\n").into_bytes();
        let read = items(&bytes, 0);
        assert_eq!(read.len(), 1);
        let Item::Statement { end, event, .. } = &read[0] else {
            panic!("not a statement");
        };
        assert_eq!(event.external_id, "u-1");
        assert_eq!(*end as usize, bytes.len() - 1);
    }

    #[test]
    fn a_line_over_the_cap_is_skipped_without_being_held() {
        let big = typed("u-big", &"x".repeat(20_000));
        let rows = [big, typed("u-1", "after")];
        let bytes = file_of(&rows);
        let reader = io::BufReader::with_capacity(64, Cursor::new(&bytes));
        let mut transcript = Transcript::new(reader, "work").with_max_line_bytes(1_000);
        let read: Vec<Item> = transcript.by_ref().collect::<io::Result<_>>().unwrap();
        assert!(transcript.buf.capacity() <= 2_000);
        let first = rows[0].to_string().len() as u64 + 1;
        assert!(matches!(&read[0], Item::LeftOut { end, why: LeftOut::TooLong } if *end == first));
        assert!(matches!(&read[1], Item::Statement { end, event, .. }
                if event.external_id == "u-1" && *end as usize == bytes.len()));
    }

    #[test]
    fn bytes_that_are_not_text_are_unreadable() {
        let mut bytes = vec![0xff, 0xfe, b'\n'];
        bytes.extend(file_of(&[typed("u-1", "after")]));
        let read = items(&bytes, 0);
        assert!(matches!(
            read[0],
            Item::LeftOut {
                end: 3,
                why: LeftOut::Unreadable
            }
        ));
        assert!(matches!(read[1], Item::Statement { .. }));
    }

    #[test]
    fn a_position_is_known_again_only_in_the_file_it_was_taken_from() {
        let rows = session();
        let bytes = file_of(&rows);
        let cap = DEFAULT_MAX_LINE_BYTES;
        let holds = |bytes: &[u8], position: u64, hash: &Sha256Digest, cap: usize| {
            position_holds(&mut Cursor::new(bytes), position, hash, cap).unwrap()
        };
        for item in items(&bytes, 0) {
            let Item::Statement { end, position, .. } = item else {
                continue;
            };
            assert!(holds(&bytes, end, &position, cap));
            // The file grew since: the position still holds.
            let mut longer = bytes.clone();
            longer.extend_from_slice(b"{\"type\":\"system\"}\n{\"unfinished");
            assert!(holds(&longer, end, &position, cap));
            // Shorter than the position, or cut inside the line.
            assert!(!holds(&bytes[..end as usize - 1], end, &position, cap));
            // Not where a line ends, or where another record's line ends.
            assert!(!holds(&bytes, end - 1, &position, cap));
            assert!(!holds(&bytes, end, &position_hash(end, "another"), cap));
            assert!(!holds(&bytes, end, &position_hash(end + 1, "u-1"), cap));
            // A line longer than a reader would take is not searched whole.
            assert!(!holds(&bytes, end, &position, 8));
        }
        // Another file with a line that ends at the same byte.
        let first = rows[0].to_string().len() + 1;
        let end = (first + rows[1].to_string().len() + 1) as u64;
        let hash = position_hash(end, "u-1");
        assert!(holds(&bytes, end, &hash, cap));
        let mut other = bytes.clone();
        let at = first + rows[1].to_string().find("u-1").unwrap();
        other[at..at + 3].copy_from_slice(b"u-9");
        assert!(!holds(&other, end, &hash, cap));
        assert!(!holds(&bytes, 0, &hash, cap));
        assert!(!holds(b"", 0, &hash, cap));
    }

    #[test]
    fn a_position_in_a_file_of_long_lines_is_found_across_blocks() {
        let rows = [
            typed("u-1", &"a".repeat(30_000)),
            typed("u-2", &"b".repeat(9_000)),
        ];
        let bytes = file_of(&rows);
        for item in items(&bytes, 0) {
            let Item::Statement { end, position, .. } = item else {
                panic!("left out");
            };
            assert!(
                position_holds(&mut Cursor::new(&bytes), end, &position, 1 << 20).unwrap(),
                "{end}"
            );
        }
    }

    #[test]
    fn every_reason_has_a_name_of_its_own() {
        let names: std::collections::BTreeSet<&str> =
            LeftOut::ALL.iter().map(|why| why.name()).collect();
        assert_eq!(names.len(), LeftOut::ALL.len());
    }
}
