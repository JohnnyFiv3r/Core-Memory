//! The store (OPS-01): the durable system of record.
//!
//! It holds scopes and their state, events, chunks and their text, beads,
//! reader checkpoints and profile pins. What admission commits here is the
//! record: there is no outbox and no delivery step. Consumers read its
//! tables or its export, or recall: a query over the stored text and what
//! a judge said of it, which keeps nothing of its own.
//!
//! The engine's guarantees are transactional, so there is one real
//! implementation, on PostgreSQL (`core-memory-store-postgres`), and no
//! in-memory stand-in.

use core_memory_contract::{
    Arrow, BeadId, BeadRecord, CallId, CatalogRef, Checkpoint, CheckpointReceipt, ChunkFacets,
    ChunkId, ChunkReadRecord, ChunkRecord, ChunkerRef, CompressorRef, Direction, EdgeRecord,
    ErasureRecord, EventDetails, EventId, EventKey, EventRecord, IdKey, MatchReply, MatchUnread,
    NameLinkRecord, PairColumns, ProfileRef, ReadDecision, ReadSpan, ReaderRef, RecallAnswer,
    RevisionRecord, SearchAnswer, SelectAnswer, Sha256Digest, TimeBasis, Timestamp,
    ToolCallDetails, ToolOutcomeRecord, ToolStatus, Verdict, VerdictNote, VerdictRecord,
};

use crate::engine::ScopeGrants;
use crate::error::StoreError;
use crate::model::{BudgetConfig, Usage};
use crate::recall::{RecallQuery, SearchQuery, Sources};
use crate::select::{SelectError, SelectQuery};

/// Whether a scope takes new events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeState {
    Active,
    /// Capture is stopped for now. Nothing is admitted until it is resumed.
    Paused,
    /// The connection was withdrawn. Nothing is admitted.
    Revoked,
}

impl ScopeState {
    pub fn as_str(self) -> &'static str {
        match self {
            ScopeState::Active => "active",
            ScopeState::Paused => "paused",
            ScopeState::Revoked => "revoked",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [ScopeState::Active, ScopeState::Paused, ScopeState::Revoked]
            .into_iter()
            .find(|s| s.as_str() == name)
    }
}

/// An enrolled scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeInfo {
    pub workspace: String,
    pub state: ScopeState,
    /// The workspace's ID key. It never changes.
    pub id_key: IdKey,
}

/// What the store holds for an event ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredEvent {
    Live {
        event_hash: Sha256Digest,
        chunk_ids: Vec<ChunkId>,
    },
    /// Erased. The ID is all that is left, and it blocks re-admission.
    Erased,
}

/// Everything one admission writes, committed atomically.
#[derive(Debug, Clone)]
pub struct AdmissionWrite<'a> {
    pub event_id: EventId,
    pub workspace: &'a str,
    pub key: &'a EventKey,
    pub engine_assigned_revision: bool,
    pub event_hash: Sha256Digest,
    pub content_hash: Sha256Digest,
    pub details: &'a EventDetails,
    pub profile: &'a ProfileRef,
    pub chunker: &'a ChunkerRef,
    pub chunks: &'a [ChunkWrite],
    pub time_at: Timestamp,
    pub time_basis: TimeBasis,
    pub captured_at: Timestamp,
    pub checkpoint: Option<&'a Checkpoint>,
    /// The first version of the record this event is an edit of. The edit
    /// is stored only if that event is still live when it commits.
    pub revises: Option<EventId>,
    /// How the event is represented among beads.
    pub beads: BeadsOf,
    /// What a model is still to read in the event, if a reader for it is
    /// configured: each chunk, or the tool call as a whole.
    pub queue: Option<Purpose>,
    /// When a judge may first read the event's beads, if a judge is
    /// configured. A tool call's bead is queued for the judge later, by
    /// the transaction that stores what a model wrote about the call.
    pub judge: Option<Timestamp>,
    /// Whether each chunk is owed a vector: an embedder is configured and
    /// the event is not a tool call.
    pub embed: bool,
}

/// How an event is represented among beads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeadsOf {
    /// Each chunk is a bead, with the chunk's ID. A message, a document or
    /// a record.
    Chunks,
    /// The event is one bead, with the event's ID. A tool call.
    Event,
}

impl BeadsOf {
    /// How many beads an event of `chunks` chunks has.
    pub fn count(self, chunks: usize) -> usize {
        match self {
            BeadsOf::Chunks => chunks,
            BeadsOf::Event => 1,
        }
    }
}

/// One chunk of an admission, with its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkWrite {
    pub chunk_id: ChunkId,
    pub ordinal: u32,
    pub byte_start: u64,
    pub byte_end: u64,
    pub char_start: u64,
    pub char_end: u64,
    pub content_hash: Sha256Digest,
    pub text: String,
    pub facets: ChunkFacets,
}

/// How [`Store::commit_admission`] ended. Only `Committed` wrote anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionCommit {
    Committed {
        checkpoint: Option<CheckpointReceipt>,
    },
    /// The event ID is already stored: another admission of the same key
    /// committed first.
    AlreadyPresent(StoredEvent),
    /// The record this event edits was erased.
    RevisedEventErased,
    /// The scope is not active. `None` means it is not enrolled.
    ScopeNotActive(Option<ScopeState>),
    /// The offered checkpoint does not follow the stored one.
    CheckpointConflict(CheckpointState),
}

/// A reader's stored position. Sequence 0 with no hash means nothing is
/// stored under the key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointState {
    pub sequence: u64,
    pub hash: Option<Sha256Digest>,
}

/// How [`Store::advance_checkpoint`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckpointAdvance {
    /// The stored position now equals the offered one, either because this
    /// call moved it or because an earlier identical call did.
    Advanced(CheckpointReceipt),
    Conflict(CheckpointState),
    ScopeNotActive(Option<ScopeState>),
}

/// A live event with its chunks, as exported.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportedEvent {
    pub event: EventRecord,
    pub chunks: Vec<ChunkRecord>,
}

/// One change to a workspace, as exported. Changes come in `seq` order.
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    /// An event was admitted. It is live when exported.
    Event(Box<ExportedEvent>),
    /// A model read a chunk. Reads of erased events are not exported.
    Read {
        scope: String,
        read: Box<ChunkReadRecord>,
    },
    /// A model read a tool call. Outcomes of erased events are not exported.
    ToolOutcome {
        scope: String,
        outcome: Box<ToolOutcomeRecord>,
    },
    /// A judge made a bead: a group.
    Bead(Box<BeadRecord>),
    /// A judge wrote a relationship.
    Edge(Box<EdgeRecord>),
    /// A judge gave a verdict on a pair. Verdicts about erased beads are
    /// not exported.
    Verdict(Box<VerdictRecord>),
    /// A judge linked two names.
    NameLink(Box<NameLinkRecord>),
    /// An event was erased.
    Erasure {
        scope: String,
        erasure: ErasureRecord,
    },
    /// A source's event replaced an earlier one of its own. Exported
    /// whatever has become of either: it holds two IDs.
    Revision {
        scope: String,
        revision: RevisionRecord,
    },
}

impl Change {
    pub fn seq(&self) -> u64 {
        match self {
            Change::Event(e) => e.event.seq,
            Change::Read { read, .. } => read.seq,
            Change::ToolOutcome { outcome, .. } => outcome.seq,
            Change::Bead(bead) => bead.seq,
            Change::Edge(edge) => edge.seq,
            Change::Verdict(verdict) => verdict.seq,
            Change::NameLink(link) => link.seq,
            Change::Erasure { erasure, .. } => erasure.seq,
            Change::Revision { revision, .. } => revision.seq,
        }
    }
}

// ---- model calls ----

/// Chunks of one scope and one source profile, reserved for one worker
/// until the lease runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadBatch {
    pub scope: String,
    pub workspace: String,
    pub profile: ProfileRef,
    pub chunks: Vec<LeasedChunk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeasedChunk {
    pub chunk_id: ChunkId,
    /// Times the chunk has been handed to a worker, this one included.
    pub attempts: u32,
}

/// A tool call reserved for one worker until the lease runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeasedToolCall {
    pub scope: String,
    pub workspace: String,
    pub event_id: EventId,
    /// The event's chunks, in order. Together their text is the call's.
    pub chunk_ids: Vec<ChunkId>,
    /// The tool, and where its arguments end in the text.
    pub tool_call: ToolCallDetails,
    /// Times the call has been handed to a worker, this one included.
    pub attempts: u32,
}

/// What a model call is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Purpose {
    /// Reading chunks: their type, entities, actions and outcomes.
    ChunkRead,
    /// Reading one tool call: what it did and what came of it.
    ToolRead,
    /// Judging how new beads relate to the recent ones of their workspace.
    Judge,
    /// Reading one held arrow that ends currency a second time, blind.
    SecondRead,
    /// Judging one pair of beads an operator named.
    PairRead,
    /// Turning chunks into vectors, for recall by meaning.
    Embed,
    /// Asking a caller's yes-or-no question of statements. A caller waits
    /// for it, so nothing is ever queued for it.
    Match,
}

impl Purpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Purpose::ChunkRead => "chunk_read",
            Purpose::ToolRead => "tool_read",
            Purpose::Judge => "judge",
            Purpose::SecondRead => "second_read",
            Purpose::PairRead => "pair_read",
            Purpose::Embed => "embed",
            Purpose::Match => "match",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [
            Purpose::ChunkRead,
            Purpose::ToolRead,
            Purpose::Judge,
            Purpose::SecondRead,
            Purpose::PairRead,
            Purpose::Embed,
            Purpose::Match,
        ]
        .into_iter()
        .find(|purpose| purpose.as_str() == name)
    }
}

/// Asks to send chunks of one scope to a model.
#[derive(Clone, Copy)]
pub struct PermitRequest<'a> {
    pub scope: &'a str,
    pub chunk_ids: &'a [ChunkId],
    pub purpose: Purpose,
    /// Where the text would go: the binding's endpoint host.
    pub destination: &'a str,
    pub reader: &'a ReaderRef,
    /// 1 for a first call, 2 for the repair of a rejected reply.
    pub attempt: u8,
    /// The call a repair repairs.
    pub repairs: Option<CallId>,
    /// What a call that sends these chunks will send and may cost. The
    /// store asks once it has read the text, inside the transaction that
    /// permits the call, and writes the answer on the receipt. `None`
    /// means the text cannot be sent as it is: nothing is permitted then,
    /// and no receipt is written.
    pub sending: &'a (dyn Fn(&[PermittedChunk]) -> Option<Sending> + Sync),
    pub budget: Option<BudgetConfig>,
    pub at: Timestamp,
    /// When the lease runs out that the call's work is held under. It is
    /// written on the receipt: a call with no result is in flight until
    /// then, and not after.
    pub lease: Timestamp,
    /// The header the call will carry its ID under, if its binding names
    /// one ([`BindingConfig::request_id`]). Written on the receipt, so it
    /// says for good whether the call can be matched to a record kept
    /// outside the engine.
    pub request_id_header: Option<&'a str>,
}

impl std::fmt::Debug for PermitRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermitRequest")
            .field("scope", &self.scope)
            .field("chunk_ids", &self.chunk_ids)
            .field("purpose", &self.purpose)
            .field("destination", &self.destination)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// What a model call will send of the chunks it is permitted, and what it
/// may cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sending {
    /// Bytes of the chunks' text as it will be sent: all of it, or what is
    /// left of it once code has shortened it.
    pub bytes: u64,
    /// The tokens to count against the budget: the instructions, the text
    /// as it will be sent, and the most the reply may use.
    pub reserved_tokens: u64,
}

/// An estimate of the tokens in `bytes` of text, at three bytes to a token.
pub fn tokens_in(bytes: u64) -> u64 {
    bytes / 3
}

/// The answer to a [`PermitRequest`]. Only `Granted` wrote a receipt, and
/// only `Granted` hands out text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permit {
    /// The scope is active and has granted the destination. The receipt is
    /// committed; these are the chunks to send. A chunk erased since it
    /// was queued is not among them.
    Granted {
        call_id: CallId,
        chunks: Vec<PermittedChunk>,
    },
    /// The scope is paused or revoked, or was never enrolled.
    ScopeNotActive(Option<ScopeState>),
    /// The scope has not granted the destination, or has revoked it.
    NoConsent,
    /// The binding's budget for the day is spent in this workspace.
    OverBudget,
    /// None of the chunks has text any more.
    NothingToSend,
    /// The text is stored and cannot be made into a request: it does not
    /// hold what its event says it holds. Asking again would find the same.
    Unsendable,
}

/// One chunk a permit hands out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermittedChunk {
    pub chunk_id: ChunkId,
    pub text: String,
    /// The conversational role of whoever wrote it, if the source said.
    pub role: Option<String>,
}

/// How a model call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallResult {
    /// The reply was valid.
    Accepted,
    /// The reply was not valid.
    Rejected,
    /// The model declined, or the request or its reply did not fit.
    Refused,
    /// The provider did not process the request.
    NotSent,
    /// The request may have been processed.
    InDoubt,
    /// The provider turned the request itself down.
    Failed,
}

impl CallResult {
    pub fn as_str(self) -> &'static str {
        match self {
            CallResult::Accepted => "accepted",
            CallResult::Rejected => "rejected",
            CallResult::Refused => "refused",
            CallResult::NotSent => "not_sent",
            CallResult::InDoubt => "in_doubt",
            CallResult::Failed => "failed",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        [
            CallResult::Accepted,
            CallResult::Rejected,
            CallResult::Refused,
            CallResult::NotSent,
            CallResult::InDoubt,
            CallResult::Failed,
        ]
        .into_iter()
        .find(|result| result.as_str() == name)
    }
}

/// What a model read in one chunk, to be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadWrite {
    pub chunk_id: ChunkId,
    pub decision: ReadDecision,
    pub spans: Vec<ReadSpan>,
    pub spans_rejected: u32,
}

/// What a model read in one tool call, to be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcomeWrite {
    pub event_id: EventId,
    pub status: ToolStatus,
    pub action: String,
    pub outcome: String,
    pub compressor: CompressorRef,
    /// Bytes of the shortened text the model was shown.
    pub compressed_bytes: u64,
}

/// What a piece of queued work is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkItem {
    /// A chunk to be read.
    Chunk(ChunkId),
    /// A tool-call event to be read.
    ToolCall(EventId),
    /// A new bead to be judged.
    NewBead(BeadId),
    /// The source of an arrow that ends currency, held for its second read.
    HeldChain(BeadId),
    /// The read of a pair an operator named, by the ID its receipt takes.
    Nominated(CallId),
    /// A chunk to be given a vector.
    Embedding(ChunkId),
}

impl WorkItem {
    /// The kind of work the item is queued for.
    pub fn purpose(self) -> Purpose {
        match self {
            WorkItem::Chunk(_) => Purpose::ChunkRead,
            WorkItem::ToolCall(_) => Purpose::ToolRead,
            WorkItem::NewBead(_) => Purpose::Judge,
            WorkItem::HeldChain(_) => Purpose::SecondRead,
            WorkItem::Nominated(_) => Purpose::PairRead,
            WorkItem::Embedding(_) => Purpose::Embed,
        }
    }
}

/// What becomes of an item's queued work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkUpdate {
    pub item: WorkItem,
    pub next: WorkNext,
    /// A short code for why. Never model or source text.
    pub problem: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkNext {
    /// No call was made for it, so the attempt does not count. Offer it
    /// again not before the given time.
    Defer { not_before: Timestamp },
    /// A call was made and did not read it. Try again, not before the
    /// given time. With `alone`, it is never put in a batch again.
    Retry { not_before: Timestamp, alone: bool },
    /// Set aside for an operator.
    Failed,
    /// Nothing more is owed for it, and no call was made: a judge's new
    /// bead that had nothing to be compared with.
    Done,
}

/// Records how a call ended and what it produced, in one transaction.
#[derive(Debug, Clone)]
pub struct CallFinish<'a> {
    pub call_id: CallId,
    pub scope: &'a str,
    pub result: CallResult,
    pub usage: Option<Usage>,
    /// What to store of chunks read. Empty unless the reply was valid.
    pub reads: &'a [ReadWrite],
    /// What to store of a tool call read. `None` unless the reply was valid.
    pub tool_outcome: Option<&'a ToolOutcomeWrite>,
    /// The vocabulary the reads' types were chosen from. `None` only when
    /// there are no reads to store.
    pub vocabulary: Option<&'a CatalogRef>,
    pub reader: &'a ReaderRef,
    /// What to do with the work of chunks that were not read.
    pub work: &'a [WorkUpdate],
    pub at: Timestamp,
    /// When a judge may first read the tool call's bead, if a judge is
    /// configured and `tool_outcome` is stored.
    pub judge_after: Option<Timestamp>,
}

/// What [`Store::finish_call`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallFinished {
    /// Reads and tool outcomes stored.
    pub stored: u32,
    /// Reads and tool outcomes not stored: the event was erased, or the
    /// scope stopped being active, while the model was reading.
    pub dropped: u32,
}

// ---- embedding ----

/// Chunks of one scope that are owed a vector, reserved for one worker
/// until the lease runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedBatch {
    pub scope: String,
    pub workspace: String,
    pub chunks: Vec<LeasedChunk>,
}

/// The vector a model gave one chunk, to be stored.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorWrite {
    pub chunk_id: ChunkId,
    /// Bytes of the chunk's text the vector was made from, counted from
    /// its start: all of it, or as much as the embedder takes.
    pub input_bytes: u64,
    pub vector: Vec<f32>,
}

/// Records how an embedding call ended and what it produced, in one
/// transaction.
#[derive(Debug, Clone)]
pub struct EmbedFinish<'a> {
    pub call_id: CallId,
    pub scope: &'a str,
    pub result: CallResult,
    /// Tokens the provider counted in what was sent, if it answered.
    pub input_tokens: Option<u64>,
    /// What to store. Empty unless the reply was valid.
    pub vectors: &'a [VectorWrite],
    /// The embedder that made them: its binding, its revision and its
    /// model.
    pub embedder: &'a ReaderRef,
    /// What to do with the work of chunks that got no vector.
    pub work: &'a [WorkUpdate],
    pub at: Timestamp,
}

/// Whether a question can be compared with stored vectors at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeaningReady {
    /// The database can compare vectors, and a scope that would be
    /// searched holds some of this embedder's and still allows its
    /// destination.
    Ready,
    /// The database has no vector type: the `vector` extension is not
    /// installed, or the engine may not use it.
    NoVectorType,
    /// No scope that would be searched holds a vector of this embedder's
    /// while allowing its destination.
    NoVectors,
}

// ---- judging ----

/// A bead as a judge may be shown it, with what code needs to compute the
/// columns of a pair. It lives in memory for one read and is never stored.
#[derive(Debug, Clone, PartialEq)]
pub struct ShownBead {
    pub bead_id: BeadId,
    pub scope: String,
    pub seq: u64,
    pub time_at: Timestamp,
    pub time_basis: TimeBasis,
    pub content: ShownContent,
    /// The type a model gave the chunk, as a key of the vocabulary.
    pub type_key: Option<String>,
    /// Whether it is current: no arrow has replaced or withdrawn it, and
    /// its source has sent no later version of its event.
    pub is_head: bool,
    /// The arrow by which it already replaced or withdrew one or two
    /// beads, if it did.
    pub chain: Option<Arrow>,
    /// The group bead it is a member of, if any.
    pub group: Option<BeadId>,
    /// For a chunk of a message that was cut into several: which chunk it
    /// is, counted from 1, and how many there are.
    pub part: Option<(u32, u32)>,
    /// The key and the declared details of its event.
    pub key: EventKey,
    pub details: EventDetails,
    /// The facets of its chunk. A tool call's bead has none.
    pub facets: Option<ChunkFacets>,
}

/// What of a bead a judge is shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShownContent {
    /// One chunk of a message, a document or a record: its exact text.
    Text(String),
    /// A tool call, as a model recorded it. Never the tool's own text.
    ToolCall {
        tool: String,
        action: String,
        outcome: String,
        status: ToolStatus,
    },
}

impl ShownContent {
    /// Bytes of text a judge is shown for the bead.
    pub fn bytes(&self) -> u64 {
        match self {
            ShownContent::Text(text) => text.len() as u64,
            ShownContent::ToolCall {
                tool,
                action,
                outcome,
                ..
            } => (tool.len() + action.len() + outcome.len()) as u64,
        }
    }
}

/// Everything one judge call shows: the window, in the order of the beads'
/// times, and the new beads in the same order. A judge is shown the two as
/// one list in the order of their times (`judge::render`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Shown {
    pub window: Vec<ShownBead>,
    pub new: Vec<ShownBead>,
}

impl Shown {
    /// The beads in the order of their handles: the window, then the new
    /// beads.
    pub fn listed(&self) -> impl Iterator<Item = &ShownBead> {
        self.window.iter().chain(&self.new)
    }
}

/// A bead reserved for a judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeasedBead {
    pub bead_id: BeadId,
    /// Times the bead has been handed to a judge, this one included.
    pub attempts: u32,
}

/// Work of one workspace, reserved for one judge until the lease runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgeBatch {
    pub workspace: String,
    /// The workspace's ID key, for the IDs of the beads a judge makes.
    pub id_key: IdKey,
    pub work: JudgeWork,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JudgeWork {
    /// New beads to read against the window.
    Window(Vec<LeasedBead>),
    /// The arrows a first read gave one statement that wait for their
    /// check: a second read, made without the first, of whether the beads
    /// they are about still stand.
    SecondRead {
        source: LeasedBead,
        held: HeldArrows,
    },
}

/// The arrows of one statement that are held until a check gives them
/// again: the one that would end beads, and the contradictions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HeldArrows {
    /// The arrow that replaces or withdraws, and the beads the first read
    /// would end with it: one or two.
    pub chain: Option<(Arrow, Vec<BeadId>)>,
    /// The beads the first read said the statement contradicts.
    pub disputes: Vec<BeadId>,
}

impl HeldArrows {
    /// Every bead a held arrow is about, each once: those it would end,
    /// then those it would be in dispute with.
    pub fn beads(&self) -> Vec<BeadId> {
        let mut beads: Vec<BeadId> = Vec::new();
        let ended = self.chain.iter().flat_map(|(_, heads)| heads.iter());
        for bead in ended.chain(self.disputes.iter()) {
            if !beads.contains(bead) {
                beads.push(*bead);
            }
        }
        beads
    }
}

/// How a judge's claim chooses its work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JudgeClaim {
    pub now: Timestamp,
    pub lease_until: Timestamp,
    /// Most new beads in one read.
    pub max_new: u32,
    /// Times a bead is handed out at most. One that was handed out that
    /// often and never settled is set aside instead.
    pub max_attempts: u32,
    /// The new beads of one read lie within this long of each other, so
    /// that each lies in the window of the others.
    pub within_ms: u64,
    /// How long a chunk's bead waits for a model to read the chunk before
    /// it is judged without that. `None` when no reader is configured, and
    /// there is nothing to wait for.
    pub wait_for_reads_ms: Option<u64>,
    /// How long a held arrow waits, from when it was held, before its
    /// check may be made. A check that is found to be owed and has no work
    /// of its own is queued for that time.
    pub check_after_ms: u64,
}

/// Which beads a judge is shown beside the new ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowOf<'a> {
    /// The beads of the workspace near the new ones, chosen by time alone:
    /// those before or after the new beads, nearest first, up to
    /// `max_beads` of them and `max_bytes` of content, and no further than
    /// `within_ms` from the new beads where that is set. With no limit in
    /// time the nearest are shown however long ago they were. The store
    /// reads a bounded number of beads to find them, so a window may come
    /// up short where most of the beads nearest in time may not be shown.
    /// A bead that is itself waiting to be judged is left out:
    /// it meets the new ones when its own turn comes, so no pair is read
    /// twice. So is a bead this judge has already read with every new
    /// bead. Up to `conflict_beads` beads of open disputes come first,
    /// whatever their time: two beads that contradict each other, or of
    /// which one says the other is wrong, while both are current.
    ///
    /// A window keeps its start. Where no bead that may be shown stands
    /// after the new ones, however long after, it opens with the bead the
    /// judge's read before this one opened with, and so holds more than
    /// `max_beads`: `spare_beads` more at most. A window that would hold
    /// more than that starts again from the nearest `max_beads`. So
    /// whatever a window of `max_beads` would hold is shown. `max_bytes`
    /// bounds every window: where the bytes do not reach back to that
    /// bead, the window is the nearest beads that fit.
    ///
    /// A read that keeps its start usually opens with the same text as the
    /// one before, which a provider that keeps what it was sent can charge
    /// less for. Not always: how a bead is written depends on what else is
    /// shown and what has been recorded since.
    Near {
        within_ms: Option<u64>,
        max_beads: u32,
        spare_beads: u32,
        max_bytes: u64,
        conflict_beads: u32,
    },
    /// Exactly these: the same beads again, for a repair, or the one bead
    /// an operator named to be read beside the new one. Every one of them
    /// is shown, or nothing is: if one may not be shown, the answer is
    /// [`JudgePermit::NothingToJudge`] and names it.
    These(&'a [BeadId]),
    /// For the check of held arrows: the beads they are about, and with
    /// them the beads their first read showed that lie between those and
    /// the arrows' source in time. A change of mind is often said in
    /// words that only the message between the two explains, and a read of
    /// the two alone cannot give the arrow again. What the first read
    /// showed from before the earliest of them is left out: it is a check
    /// of those arrows, not a read of the window.
    ///
    /// With them come up to `later` beads of the workspace that follow the
    /// source in time, nearest first. A check is made some time after its
    /// arrows were held, and what was said meanwhile may show what became
    /// of the matter: a statement that a later one still treats as open
    /// was not ended.
    ///
    /// All come in the order of their times, so that nothing in the order
    /// says which of them an arrow is held for.
    ///
    /// The beads the arrows are about are shown, every one, or nothing is,
    /// as with [`WindowOf::These`]: the read is about them. Each of the
    /// others is decided on its own, and one that may no longer be shown is
    /// left out.
    Held { about: &'a [BeadId], later: u32 },
}

/// The read of a nomination that a permit is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NominatedRead {
    /// The ID the nomination holds for its read's receipt. The first call
    /// takes it, so a nomination is read once, whoever asks.
    pub call_id: CallId,
    /// The lease its claim set. Nothing is permitted for a nomination whose
    /// work is no longer held under it.
    pub lease: Timestamp,
}

/// Asks to show beads of one workspace to a judge.
#[derive(Clone, Copy)]
pub struct JudgePermitRequest<'a> {
    pub workspace: &'a str,
    /// [`Purpose::Judge`], [`Purpose::SecondRead`] or, with `nominated`,
    /// [`Purpose::PairRead`].
    pub purpose: Purpose,
    /// For the read of a pair an operator named: whose read it is. The
    /// window is then [`WindowOf::These`], of the one other bead.
    pub nominated: Option<NominatedRead>,
    pub new: &'a [BeadId],
    pub window: WindowOf<'a>,
    /// Types the judge passes over. With a [`WindowOf::Near`], a new bead
    /// of a chunk whose latest read gave it one of these is not read as a
    /// new bead. It is named in the answer as [`Withheld::PassedOver`],
    /// and is shown in the window beside the beads that are read.
    ///
    /// Only what a bead relates to among those before it goes unasked. A
    /// bead of such a type that a later bead was read before is read as
    /// any other. No bead is left out of a window for its type, and one no
    /// reader gave a type is never passed over.
    pub pass_over: &'a [String],
    pub destination: &'a str,
    pub reader: &'a ReaderRef,
    pub attempt: u8,
    pub repairs: Option<CallId>,
    /// What a call that shows these beads will send and may cost. `None`
    /// means nothing can be sent, and nothing is permitted.
    pub sending: &'a (dyn Fn(&Shown) -> Option<Sending> + Sync),
    pub budget: Option<BudgetConfig>,
    pub at: Timestamp,
    /// When the lease runs out that the read's work is held under, as on
    /// a [`PermitRequest`].
    pub lease: Timestamp,
    /// The header the call will carry its ID under, as on a
    /// [`PermitRequest`].
    pub request_id_header: Option<&'a str>,
}

impl std::fmt::Debug for JudgePermitRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JudgePermitRequest")
            .field("workspace", &self.workspace)
            .field("purpose", &self.purpose)
            .field("new", &self.new)
            .field("destination", &self.destination)
            .field("attempt", &self.attempt)
            .finish_non_exhaustive()
    }
}

/// Why a bead was not shown to a judge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Withheld {
    /// Its scope is paused or revoked.
    ScopeNotActive,
    /// Its scope has not granted the judge's destination.
    NoConsent,
    /// It was erased, or is a tool call no model has read yet.
    NothingToShow,
    /// A reader gave it a type the judge passes over. Nothing is wrong
    /// with it: it was asked for as a new bead and is not read as one.
    /// Where the read is permitted, it is shown in the window.
    PassedOver,
}

/// The answer to a [`JudgePermitRequest`]. Only `Granted` wrote a receipt,
/// and only `Granted` hands out text.
#[derive(Debug, Clone, PartialEq)]
pub enum JudgePermit {
    /// The receipt is committed. `shown` is what to send: every bead of it
    /// belongs to an active scope that has granted the destination.
    /// `withheld` are the new beads that were asked for and not shown.
    Granted {
        call_id: CallId,
        shown: Shown,
        withheld: Vec<(BeadId, Withheld)>,
    },
    /// None of the new beads may be shown, or a bead named by
    /// [`WindowOf::These`] may not. The list says which, and why. It is
    /// empty for a nomination whose work the caller no longer holds.
    NothingToJudge(Vec<(BeadId, Withheld)>),
    /// One new bead may be shown and there is nothing beside it, so there
    /// is no pair to read. No receipt is written and nothing is sent. The
    /// list holds the new beads that were withheld, if any.
    NothingToCompare(Vec<(BeadId, Withheld)>),
    /// The binding's budget for the day is spent in this workspace.
    OverBudget,
    /// What would be shown cannot be made into a request.
    Unsendable,
}

/// What a question asks of each statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Asks {
    /// Yes or no.
    YesOrNo,
    /// The words of the statement that answer the question. Only of what a
    /// source wrote: a tool call is shown as what a model wrote about it,
    /// and has none.
    Words,
}

/// What a model answered of one statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answered {
    Said(MatchReply),
    /// Where the words stand in the statement's text, in bytes.
    Words {
        start: u64,
        end: u64,
    },
    /// It read the statement, which gives no answer.
    NoWords,
}

/// One statement's answer to a question of a query, or why it has none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnsweredStatement {
    pub statement_id: BeadId,
    pub answer: Result<Answered, MatchUnread>,
}

/// A question for statements of the scopes a caller may recall from, and
/// who would answer it.
#[derive(Clone, Copy)]
pub struct MatchAsked<'a> {
    pub asks: Asks,
    /// The question. A store keeps a hash of it, under the workspace's key,
    /// and never the question.
    pub question: &'a str,
    pub scopes: &'a ScopeGrants,
    /// Where a statement's text would go.
    pub destination: &'a str,
    pub reader: &'a ReaderRef,
}

impl std::fmt::Debug for MatchAsked<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The question is the caller's, and may be words of a source's.
        f.debug_struct("MatchAsked")
            .field("asks", &self.asks)
            .field("scopes", &self.scopes)
            .field("destination", &self.destination)
            .field("reader", &self.reader)
            .finish_non_exhaustive()
    }
}

/// What a store knows of statements before a question is asked of them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MatchPlan {
    /// Statements this reader has answered the same question of.
    pub known: Vec<(BeadId, Answered)>,
    /// Those a model can be asked about now, by workspace. Within one they
    /// are in the order of their IDs.
    pub ask: Vec<MatchWork>,
    /// Those that may not be shown, or of which there is nothing to show.
    /// A statement outside the caller's scopes is as one that is not
    /// stored: an ID says nothing of whose it is.
    pub withheld: Vec<(BeadId, Withheld)>,
}

/// Statements of one workspace to ask a question of, each with the bytes
/// of what a model would be shown of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchWork {
    pub workspace: String,
    pub statements: Vec<(BeadId, u64)>,
}

/// Asks to show statements of one workspace to a model that answers a
/// question of each.
#[derive(Clone, Copy)]
pub struct MatchPermitRequest<'a> {
    pub asked: MatchAsked<'a>,
    pub workspace: &'a str,
    pub statements: &'a [BeadId],
    /// What a call that shows these statements will send and may cost.
    pub sending: &'a (dyn Fn(&[ShownBead]) -> Sending + Sync),
    pub budget: Option<BudgetConfig>,
    pub at: Timestamp,
    /// Until when the call may be under way, as a [`PermitRequest`]'s
    /// lease: a caller waits for it, and nothing is held.
    pub until: Timestamp,
    /// The header the call will carry its ID under, as on a
    /// [`PermitRequest`].
    pub request_id_header: Option<&'a str>,
}

impl std::fmt::Debug for MatchPermitRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatchPermitRequest")
            .field("asked", &self.asked)
            .field("workspace", &self.workspace)
            .field("statements", &self.statements)
            .finish_non_exhaustive()
    }
}

/// The answer to a [`MatchPermitRequest`]. Only `Granted` wrote a receipt,
/// and only `Granted` hands out text.
#[derive(Debug, Clone, PartialEq)]
pub enum MatchPermit {
    /// The receipt is committed. `shown` is what to send, in the order it
    /// was asked for: each belongs to an active scope that has granted the
    /// destination. `withheld` are the others.
    Granted {
        call_id: CallId,
        shown: Vec<ShownBead>,
        withheld: Vec<(BeadId, Withheld)>,
    },
    /// None of the statements may be shown.
    NothingToAsk(Vec<(BeadId, Withheld)>),
    /// The binding's budget for the day is spent in this workspace.
    OverBudget,
}

/// How a call that asked a question ended, and what it answered.
#[derive(Debug, Clone, Copy)]
pub struct MatchFinish<'a> {
    pub asked: MatchAsked<'a>,
    pub workspace: &'a str,
    pub call_id: CallId,
    pub result: CallResult,
    pub usage: Option<Usage>,
    pub answers: &'a [(BeadId, Answered)],
    pub at: Timestamp,
}

/// The statements a query would ask a question of.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MatchCandidates {
    /// The first of them by ID, at most as many as were asked for.
    pub statements: Vec<BeadId>,
    /// How many there are.
    pub total: u64,
}

/// A verdict to store for one pair.
#[derive(Debug, Clone, PartialEq)]
pub struct VerdictWrite {
    pub earlier: BeadId,
    pub later: BeadId,
    /// The new bead the pair was read for. The verdict is stored only if
    /// that bead was still owed a judgment.
    pub read_for: BeadId,
    pub verdict: Verdict,
    /// The arrow given, with any verdict but `none` and `unsure`.
    pub arrow: Option<Arrow>,
    pub direction: Direction,
    /// Set by the judge's side only for a second read that differs. What
    /// became of every other arrow that ends currency, the store decides
    /// and notes.
    pub note: Option<VerdictNote>,
    pub columns: PairColumns,
}

/// A relationship between two beads of source content to store: an arrow
/// that does not end currency. Its type is the arrow's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeWrite {
    pub arrow: Arrow,
    /// The bead the arrow's forward name is said of. For a symmetric
    /// arrow, the smaller ID.
    pub from: BeadId,
    pub to: BeadId,
    /// The new bead whose pair said so.
    pub read_for: BeadId,
}

/// A contradiction a first read gave, to hold for its check. One that is
/// not held is an [`EdgeWrite`] like any other relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisputeWrite {
    /// The later of the two statements in time. Its check is shown both.
    pub source: BeadId,
    pub other: BeadId,
    /// The new bead whose pair said so.
    pub read_for: BeadId,
}

/// An arrow that ends currency, to store or to hold for its second read:
/// a later statement that replaces or withdraws one or two beads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainWrite {
    pub arrow: Arrow,
    /// The bead of the later statement, which the arrow runs from.
    pub source: BeadId,
    /// The beads it ends: one or two, each current when the judge was
    /// shown it.
    pub heads: Vec<BeadId>,
    /// The new beads whose pairs said so. The arrow is stored only if each
    /// of them was still owed a judgment.
    pub read_for: Vec<BeadId>,
    /// Whether the arrow waits for a second read that agrees with it.
    pub hold: bool,
}

/// Beads a judge marked as one memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupWrite {
    /// The group some of the members already belonged to when the judge
    /// was shown them. The others join it.
    pub existing: Option<BeadId>,
    /// The ID a new group bead will have, if there is no group to join.
    pub bead_id: BeadId,
    /// Every member, those of an existing group included.
    pub members: Vec<BeadId>,
}

/// Two names a judge linked, as byte ranges of their chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameLinkWrite {
    /// The new bead whose pair this is.
    pub read_for: BeadId,
    pub a_bead: BeadId,
    pub a_start: u64,
    pub a_end: u64,
    pub b_bead: BeadId,
    pub b_start: u64,
    pub b_end: u64,
}

/// Everything a valid reply of a judge says, to be stored in one
/// transaction.
#[derive(Debug, Clone, PartialEq)]
pub struct JudgmentWrite {
    /// 1, or 2 for the second read of a held arrow.
    pub read_no: u8,
    pub rubric_rev: u32,
    pub new_beads: Vec<BeadId>,
    pub window_beads: Vec<BeadId>,
    pub verdicts: Vec<VerdictWrite>,
    pub edges: Vec<EdgeWrite>,
    pub chains: Vec<ChainWrite>,
    /// The contradictions of a first read that wait for their check.
    pub disputes: Vec<DisputeWrite>,
    pub groups: Vec<GroupWrite>,
    pub names: Vec<NameLinkWrite>,
}

/// Judge work to settle without finishing a call.
#[derive(Debug, Clone, Copy)]
pub struct JudgeSettle<'a> {
    /// The lease the claim set on the work.
    pub lease: Timestamp,
    pub work: &'a [WorkUpdate],
}

/// Records how a judge's call ended and what it said, in one transaction.
#[derive(Debug, Clone)]
pub struct JudgmentFinish<'a> {
    pub call_id: CallId,
    pub workspace: &'a str,
    /// The lease the claim set on the work this call was made for. Only
    /// work still held under it is settled or stored for: a worker whose
    /// lease ran out, and whose work was handed to another, changes
    /// nothing.
    pub lease: Timestamp,
    pub result: CallResult,
    pub usage: Option<Usage>,
    /// What to store. `None` unless the reply was valid.
    pub judgment: Option<&'a JudgmentWrite>,
    /// For a check with a valid reply: the source whose held arrows it
    /// settles. Each is written if `judgment` holds it, and dropped
    /// otherwise.
    pub settles: Option<BeadId>,
    pub reader: &'a ReaderRef,
    /// What to do with the work of beads that were not judged.
    pub work: &'a [WorkUpdate],
    pub at: Timestamp,
    /// When the check of an arrow this call holds may first be made.
    pub check_not_before: Timestamp,
}

/// What [`Store::finish_judgment`] stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JudgmentFinished {
    /// New beads whose judgment was stored.
    pub judged: u32,
    pub verdicts: u32,
    /// Relationships written, apart from those that end currency and
    /// those of groups.
    pub edges: u32,
    /// Arrows written that end currency.
    pub chains: u32,
    /// Arrows that end currency held for a second read.
    pub held: u32,
    /// Arrows that end currency not written: one of their beads was no
    /// longer current, or the source already ended beads with an arrow
    /// this one could not join, or waited with another held one.
    pub chains_dropped: u32,
    /// Group beads made or added to.
    pub groups: u32,
    pub names: u32,
    /// Verdicts not stored: one of their beads was erased, its scope
    /// stopped being active, or the new bead was no longer owed a
    /// judgment.
    pub dropped: u32,
}

/// Queue counts for one kind of work.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkCounts {
    pub ready: u64,
    pub leased: u64,
    pub failed: u64,
    /// How many items carry each problem code.
    pub problems: Vec<(String, u64)>,
}

/// One pair of beads an operator names for the judge: a stored bead, to
/// be read as the new memory, and one other, shown beside it. The engine's
/// code picks neither. Nothing else about the read is the caller's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nomination<'a> {
    pub workspace: &'a str,
    /// The operator's own name for the request (see
    /// [`crate::is_request_id`]). One name is one pair, for good.
    pub request: &'a str,
    /// The bead the judge reads as the new memory.
    pub bead: BeadId,
    /// The bead shown beside it.
    pub other: BeadId,
}

/// Asks for the work of a nomination: its read, or the check of an arrow
/// its read gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NominationClaim<'a> {
    pub nomination: Nomination<'a>,
    pub now: Timestamp,
    pub lease_until: Timestamp,
    /// Times a check is handed out at most, as for any judge's work.
    pub max_attempts: u32,
}

/// Why a nomination is not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NominationRefusal {
    /// No workspace has that name.
    UnknownWorkspace,
    /// The request's name was used for another pair.
    RequestReused,
    /// The workspace has no such bead. A bead of another workspace is
    /// answered the same way.
    UnknownBead(BeadId),
    /// The bead is a judge's own, a group, and holds no source content.
    NotSourceContent(BeadId),
    /// The bead was erased.
    Erased(BeadId),
}

impl NominationRefusal {
    /// A short code for the refusal.
    pub fn as_str(self) -> &'static str {
        match self {
            NominationRefusal::UnknownWorkspace => "unknown_workspace",
            NominationRefusal::RequestReused => "request_reused",
            NominationRefusal::UnknownBead(_) => "unknown_bead",
            NominationRefusal::NotSourceContent(_) => "not_source_content",
            NominationRefusal::Erased(_) => "bead_erased",
        }
    }

    /// The bead the refusal is about, if it is about one.
    pub fn bead(self) -> Option<BeadId> {
        match self {
            NominationRefusal::UnknownBead(bead)
            | NominationRefusal::NotSourceContent(bead)
            | NominationRefusal::Erased(bead) => Some(bead),
            NominationRefusal::UnknownWorkspace | NominationRefusal::RequestReused => None,
        }
    }
}

/// The answer to a claim of a nomination's read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NominationClaimed {
    /// The read is the caller's to make, until the lease runs out.
    Leased {
        /// The ID the read's receipt takes.
        call_id: CallId,
        /// The workspace's ID key, for the ID of a group the judge makes.
        id_key: IdKey,
    },
    /// A call was permitted for the request before. It is not read again:
    /// what is stored is its answer.
    Read,
    /// Another worker holds the request's work under a lease that has not
    /// run out.
    InProgress,
    /// A judge is reading in the workspace. One reads at a time.
    Busy,
    /// Nothing is stored and nothing will be sent.
    Refused(NominationRefusal),
}

/// One model call made for a nomination, from its receipt and its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NominatedCall {
    pub call_id: CallId,
    /// [`Purpose::PairRead`], or [`Purpose::SecondRead`] for the check.
    pub purpose: Purpose,
    /// 1, or 2 for the repair of a rejected reply.
    pub attempt: u8,
    /// How the call ended. `None` if that was never recorded: its text may
    /// have been sent.
    pub result: Option<CallResult>,
    /// What the provider counted, where it said.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// What the call was counted as against the day's budget.
    pub reserved_tokens: u64,
    pub permitted_at: Timestamp,
    pub finished_at: Option<Timestamp>,
}

/// Where the read of a nomination stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NominatedState {
    /// Nothing was sent: no call was ever permitted for it. It may be
    /// asked again.
    NotRead,
    /// A worker holds its work under a lease that has not run out.
    Reading,
    /// A call was permitted and how it ended is not known. Nothing was
    /// stored from it, and the request is not read again.
    InDoubt,
    /// The judge's reply was stored.
    Judged,
    /// The reply was valid and nothing could be stored: a bead was erased
    /// or its scope stopped being active while the judge read, or the
    /// lease ran out.
    NotStored,
    /// A call was made and gave nothing to store. The last call's result
    /// says how it ended.
    Failed,
}

impl NominatedState {
    pub fn as_str(self) -> &'static str {
        match self {
            NominatedState::NotRead => "not_read",
            NominatedState::Reading => "reading",
            NominatedState::InDoubt => "in_doubt",
            NominatedState::Judged => "judged",
            NominatedState::NotStored => "not_stored",
            NominatedState::Failed => "failed",
        }
    }

    /// Whether the request is over: asking again makes no read of the
    /// pair, whatever has changed.
    pub fn is_final(self) -> bool {
        !matches!(self, NominatedState::NotRead | NominatedState::Reading)
    }
}

/// Where the check of what a nominated read gave stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NominatedCheck {
    /// The read gave no arrow that waits for a check.
    NotNeeded,
    /// An arrow of the read waits for its check. Nothing it would change
    /// is changed until then.
    Pending {
        /// The statement the arrow runs from, which the check is made for.
        source: BeadId,
        /// Whether the check was set aside as failed, for an operator.
        set_aside: bool,
        /// The code of what last kept the check from being made, if
        /// anything did.
        problem: Option<String>,
        /// Whether the statement waits with an arrow of another read as
        /// well. Its one check then shows the beads of them all, which is
        /// more than the two this request named: the queue makes it, in
        /// its turn, and asking this request again makes no call.
        shared: bool,
    },
    /// A check was made and settled the arrow. What it wrote, if anything,
    /// is among the record's edges, under this call.
    Made { call_id: CallId },
    /// No check was made, and the arrow is not written: it could no longer
    /// be when its turn came.
    Dropped,
    /// A bead of the pair was erased, and what the read said of the pair
    /// went with it. Whether anything waited for a check is no longer
    /// known from this request. An edge that was written stays in the
    /// store, under the ID of the call that wrote it.
    Erased,
}

/// Everything stored for one nomination, read back. IDs, counts and keys
/// of fixed sets. No text.
#[derive(Debug, Clone, PartialEq)]
pub struct NominationRecord {
    pub bead: BeadId,
    pub other: BeadId,
    /// Whether each bead is still live. What a judge said of an erased
    /// bead is erased with it.
    pub bead_live: bool,
    pub other_live: bool,
    pub nominated_at: Timestamp,
    pub state: NominatedState,
    /// The calls of the read, then those of the check that settled it, in
    /// the order they were permitted.
    pub calls: Vec<NominatedCall>,
    /// What the read said of the pair, and then what its check said.
    pub verdicts: Vec<VerdictRecord>,
    /// The edges those calls wrote. An arrow that was already an edge is
    /// not written again, and is not here. Once a bead of the pair is
    /// erased, only the read's own are found from the request.
    pub edges: Vec<EdgeRecord>,
    /// Name links the read wrote.
    pub name_links: u32,
    pub check: NominatedCheck,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinKind {
    SourceProfile,
    Chunker,
}

impl PinKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PinKind::SourceProfile => "source_profile",
            PinKind::Chunker => "chunker",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinResult {
    /// First time this (kind, id, rev) was seen. Now pinned.
    Pinned,
    Matches,
    /// The stored revision has different contents.
    Mismatch {
        stored: Sha256Digest,
    },
}

/// The durable store. Every method is one transaction.
pub trait Store {
    /// The scope's workspace, state and ID key, or `None` if not enrolled.
    fn scope(&mut self, scope: &str) -> Result<Option<ScopeInfo>, StoreError>;

    fn event(&mut self, event_id: &EventId) -> Result<Option<StoredEvent>, StoreError>;

    /// Writes the event, its chunks, their text and its beads, and advances
    /// the checkpoint if one is offered. The scope must be active, and the
    /// event it revises live, when the transaction commits. Writes nothing
    /// unless it returns `Committed`.
    fn commit_admission(
        &mut self,
        write: &AdmissionWrite<'_>,
    ) -> Result<AdmissionCommit, StoreError>;

    /// Advances a checkpoint without admitting anything: used when the
    /// event that carries it is a replay.
    fn advance_checkpoint(
        &mut self,
        scope: &str,
        checkpoint: &Checkpoint,
        at: Timestamp,
    ) -> Result<CheckpointAdvance, StoreError>;

    /// The stored position for `(scope, key)`, if any.
    fn checkpoint(&mut self, scope: &str, key: &str)
    -> Result<Option<CheckpointState>, StoreError>;

    /// Records that `(kind, id, rev)` has contents `hash`, or reports that
    /// it was pinned with different contents.
    fn pin(
        &mut self,
        kind: PinKind,
        id: &str,
        rev: u32,
        hash: &Sha256Digest,
    ) -> Result<PinResult, StoreError>;

    /// Up to `limit` changes to `workspace` whose `seq` is greater than
    /// `after`, in `seq` order: live events with their chunks, reads of
    /// live events, erasures, and what a source revised. `scope` narrows
    /// to one scope. Rows commit
    /// in `seq` order within a workspace, so paging from the last `seq`
    /// returned misses nothing.
    fn export(
        &mut self,
        workspace: &str,
        after: u64,
        limit: u32,
        scope: Option<&str>,
    ) -> Result<Vec<Change>, StoreError>;

    /// The beads of the query's scopes whose text holds its words, best
    /// first, with the current end of each chain that replaced or withdrew
    /// one, the beads reached from them along the judge's arrows, and the
    /// arrows between all of them. One read, on one snapshot. It writes
    /// nothing.
    fn recall(&mut self, query: &RecallQuery) -> Result<RecallAnswer, StoreError>;

    /// The live beads of the query's scopes that match it, best first, as
    /// IDs: what [`Store::recall`] searches for, read as deep as the query
    /// asks. A match that is no longer current is returned as any other,
    /// no arrow is followed and no text is read. One read, on one
    /// snapshot. It writes nothing.
    fn search(&mut self, query: &SearchQuery) -> Result<SearchAnswer, StoreError>;

    /// Runs a caller's query over the statements and links of the scopes it
    /// names, over what each of its searches found, and over what a model
    /// answered for each question it asks: `found` holds an answer for each
    /// search of the query, and `answered` the statements' for each
    /// question, both in order.
    ///
    /// It is one read-only statement, held to the time one search may take.
    /// The rows are the first of what the query gives, at most 1,000 and no
    /// more than fill `max_chars`, and `left_out` says what they are not.
    /// A query the database cannot run, or not in that time, is refused
    /// with what to change.
    fn select(
        &mut self,
        query: &SelectQuery,
        found: &[SearchAnswer],
        answered: &[Vec<AnsweredStatement>],
    ) -> Result<SelectAnswer, SelectError>;

    /// The statements a query comes down to for its question number
    /// `answered.len()`, from 0, once those before it are answered: those
    /// the question is to be asked of. At most `most` are named, and all
    /// are counted. The same read as [`Store::select`] makes, on the same
    /// terms.
    fn select_candidates(
        &mut self,
        query: &SelectQuery,
        found: &[SearchAnswer],
        answered: &[Vec<AnsweredStatement>],
        most: u32,
    ) -> Result<MatchCandidates, SelectError>;

    // ---- model calls ----

    /// Reserves up to `limit` chunks that are due to be read, all of one
    /// scope and one source profile, until `lease_until`. `None` if nothing
    /// is due.
    ///
    /// A chunk is handed out `max_attempts` times at most. One that was
    /// handed out that often and never settled, because a worker died with
    /// it or could not record how its call ended, is set aside as failed
    /// instead of being handed out, and sent, once more.
    fn claim_reads(
        &mut self,
        limit: u32,
        max_attempts: u32,
        now: Timestamp,
        lease_until: Timestamp,
    ) -> Result<Option<ReadBatch>, StoreError>;

    /// Reserves one tool call that is due to be read, until `lease_until`.
    /// `None` if none is due. A call is handed out `max_attempts` times at
    /// most, as a chunk is.
    fn claim_tool_read(
        &mut self,
        max_attempts: u32,
        now: Timestamp,
        lease_until: Timestamp,
    ) -> Result<Option<LeasedToolCall>, StoreError>;

    /// Decides whether chunks may be sent to a model, and if so writes the
    /// call's receipt and reads their text, in one transaction: the scope
    /// must be active and must have granted the destination, and the
    /// budget must allow the call. Nothing is sent without a receipt, and
    /// a revocation that commits first is always seen.
    fn permit(&mut self, request: &PermitRequest<'_>) -> Result<Permit, StoreError>;

    /// Records how a call ended, stores what it read and settles the work
    /// of its chunks, in one transaction. Reads of chunks erased meanwhile
    /// are dropped.
    ///
    /// The end of a call is recorded once. Offering it again changes
    /// nothing and reports what the first time stored, so a caller whose
    /// answer was lost on the way back can ask again.
    fn finish_call(&mut self, finish: &CallFinish<'_>) -> Result<CallFinished, StoreError>;

    /// Settles work that no call was made for: a permit was refused.
    fn update_work(&mut self, work: &[WorkUpdate]) -> Result<(), StoreError>;

    // ---- embedding ----

    /// Reserves up to `limit` chunks that are owed a vector, all of one
    /// scope, until `lease_until`. `None` if nothing is due. A chunk is
    /// handed out `max_attempts` times at most, as it is to be read.
    fn claim_embeddings(
        &mut self,
        limit: u32,
        max_attempts: u32,
        now: Timestamp,
        lease_until: Timestamp,
    ) -> Result<Option<EmbedBatch>, StoreError>;

    /// Records how an embedding call ended, stores its vectors and settles
    /// the work of its chunks, in one transaction. A vector is stored only
    /// for a chunk the call's receipt names, whose text still exists and
    /// whose scope is still active. The end of a call is recorded once, as
    /// [`Store::finish_call`] records it.
    fn finish_embedding(&mut self, finish: &EmbedFinish<'_>) -> Result<CallFinished, StoreError>;

    /// Whether a question asked of `scopes`, of `chunks` alone if any are
    /// named and of `sources` alone, could be compared with vectors of the
    /// embedder `embedder_rev` at all, before anything is sent to have the
    /// question embedded. Only vectors of scopes that allow `destination`
    /// now are compared.
    fn meaning_ready(
        &mut self,
        scopes: &ScopeGrants,
        chunks: Option<&[ChunkId]>,
        sources: &Sources,
        destination: &str,
        embedder_rev: &Sha256Digest,
    ) -> Result<MeaningReady, StoreError>;

    /// Settles a judge's work that no call was made for, or that a call
    /// made before did not judge, when no call is finished with it. Only
    /// work still held under `settle.lease` is changed.
    fn settle_judgment(&mut self, settle: &JudgeSettle<'_>) -> Result<(), StoreError>;

    // ---- judging ----

    /// Reserves work for a judge in one workspace, until the lease runs
    /// out: a held arrow that waits for its second read, or new beads
    /// that are due. `None` if nothing is due, or a judge already reads in
    /// every workspace that has work. One judge reads in a workspace at a
    /// time.
    fn claim_judgment(&mut self, claim: &JudgeClaim) -> Result<Option<JudgeBatch>, StoreError>;

    /// Decides which beads may be shown to a judge, and if any new bead
    /// may, writes the call's receipt and reads what is shown, in one
    /// transaction. A bead is shown only while its scope is active and has
    /// granted the destination.
    fn permit_judgment(
        &mut self,
        request: &JudgePermitRequest<'_>,
    ) -> Result<JudgePermit, StoreError>;

    /// Records how a judge's call ended, stores what it said and settles
    /// the work of its new beads, in one transaction. Nothing is stored
    /// for a bead erased meanwhile, or one whose scope stopped being
    /// active.
    fn finish_judgment(
        &mut self,
        finish: &JudgmentFinish<'_>,
    ) -> Result<JudgmentFinished, StoreError>;

    // ---- asking a question of statements ----

    /// What is known of statements before a question is asked of them. One
    /// read, on one snapshot. It writes nothing.
    fn plan_match(
        &mut self,
        asked: &MatchAsked<'_>,
        statements: &[BeadId],
    ) -> Result<MatchPlan, StoreError>;

    /// Decides which statements may be shown to the model, and if any may,
    /// writes the call's receipt and reads what is shown, in one
    /// transaction. A statement is shown only while its scope is one of the
    /// caller's, is active and has granted the destination.
    fn permit_match(&mut self, request: &MatchPermitRequest<'_>)
    -> Result<MatchPermit, StoreError>;

    /// Records how such a call ended and stores what it answered, in one
    /// transaction: only of statements its receipt names, that are live, in
    /// a scope that is active. The end of a call is recorded once. Returns
    /// what is stored of those statements now. That is another answer than
    /// this call's where one that was made meanwhile was stored first.
    fn finish_match(
        &mut self,
        finish: &MatchFinish<'_>,
    ) -> Result<Vec<(BeadId, Answered)>, StoreError>;

    /// How much work of a kind is queued.
    fn work_counts(&mut self, purpose: Purpose) -> Result<WorkCounts, StoreError>;

    // ---- a pair an operator names ----

    /// Takes a nomination and reserves its read for the caller. A request
    /// not seen before is stored, with its two beads, if both are live
    /// beads of source content of the workspace. One seen before must name
    /// the same two. The read is handed out only if no call was ever
    /// permitted for the request, no other worker holds it, and no judge
    /// is reading in the workspace.
    fn claim_nomination(
        &mut self,
        claim: &NominationClaim<'_>,
    ) -> Result<NominationClaimed, StoreError>;

    /// Reserves the check of an arrow that waits between a nomination's
    /// two beads, if its turn has come and no judge is reading in the
    /// workspace. `None` if no such arrow waits, or its check may not be
    /// made now. The work is a judge's own (see [`Store::claim_judgment`]):
    /// a worker draining the queue makes the same check when it comes to
    /// it.
    ///
    /// Also `None` where the statement waits with an arrow of another
    /// read as well. A statement has one check, which shows the beads of
    /// all its arrows, and a request makes no call that shows more than
    /// its own two beads: that check is the queue's alone.
    fn claim_nominated_check(
        &mut self,
        claim: &NominationClaim<'_>,
    ) -> Result<Option<JudgeBatch>, StoreError>;

    /// What is stored for a request: its calls, what they said of the pair
    /// and what they wrote. `None` if no nomination has that name in the
    /// workspace. `now` decides whether a lease has run out.
    fn nomination(
        &mut self,
        workspace: &str,
        request: &str,
        now: Timestamp,
    ) -> Result<Option<NominationRecord>, StoreError>;
}
