//! Having a model read what is queued: what `core-memory read run` does
//! once, and what runs beside `core-memory serve` for as long as it serves.
//!
//! Four kinds of work are done: chunks are read, in batches; tool calls
//! are read, one to a model call; new beads are judged against the recent
//! ones of their workspace; and chunks are given vectors, in batches. The
//! engine does the work, one round at a time. This module gives each kind a lane: a thread, a store
//! connection and a transport of its own, so that a slow call of one kind
//! holds no other back. Chunks get as many lanes as `reader.workers` says.
//! The store hands each queued item to one lane at a time. What is logged
//! about a round is counts and codes, never text.
//!
//! A count a provider may leave out, as it may what a call read from its
//! prompt cache, is printed as `null` unless every reply counted gave it:
//! `0` is a count the provider gave, and `null` is not known.

use std::sync::mpsc;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use core_memory_core::model::Reported;
use core_memory_core::{
    CompiledJudge, EmbedReport, EmbedRound, EmbedTransport, Engine, EngineError, JudgeReport,
    JudgeRound, ModelTransport, ReadReport, ReadRound, StoreError,
};
use core_memory_store_postgres::PostgresStore;
use serde_json::json;

use crate::config::Loaded;
use crate::report::{self, Stop};
use crate::runtime::{model_roots, open_embed_transport, open_store, open_transport};

/// How long a lane waits before it looks again when nothing is due.
const IDLE_WAIT: Duration = Duration::from_millis(1_000);
/// How long it waits after the store could not be reached.
const STORE_WAIT: Duration = Duration::from_millis(5_000);
/// How long a lane makes no call after the provider turned its binding
/// down, or its server's certificate was not trusted: a wrong key, model or
/// certificate authority fails every call alike. As long as the engine puts
/// the work of that call off.
const REJECTED_WAIT: Duration =
    Duration::from_millis(core_memory_core::reader::BINDING_FAULT_BACKOFF_MS);
/// What a round reports when the provider turned the binding down, when
/// the server's certificate was not trusted, when the binding's sign-in
/// cannot be used, and when its plan's allowance is spent. Each fails every
/// call alike until someone acts, so the lane waits instead of asking again.
const BINDING_FAULTS: [&str; 4] = [
    "binding_rejected",
    "endpoint_untrusted",
    "signin_required",
    "plan_limit_reached",
];

/// A kind of work, with the transport that makes its calls.
#[derive(Debug)]
enum Work {
    Chunks(Box<dyn ModelTransport>),
    ToolCalls(Box<dyn ModelTransport>),
    Judge(Box<dyn ModelTransport>),
    Embed(Box<dyn EmbedTransport>),
}

/// One kind of work, done by one thread with a store connection and a
/// transport of its own.
#[derive(Debug)]
struct Lane {
    work: Work,
    engine: Arc<Engine>,
    store: PostgresStore,
    /// Until when lanes of this kind start no call, after the provider
    /// turned their binding down. Shared by the lanes of one kind: once one
    /// call is turned down, no lane starts another. A lane already calling
    /// may be turned down too, so a wrong key is tried at most once by each
    /// worker, not once a round.
    rejected: Arc<Mutex<Option<Instant>>>,
}

/// The configured readers and judge, each kind in lanes of its own.
#[derive(Debug)]
pub struct Reader {
    engine: Arc<Engine>,
    lanes: Vec<Lane>,
}

/// What one round did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Round {
    /// A batch of chunks or one tool call was read.
    Read(ReadReport),
    /// New beads were judged, or one held arrow was read a second time.
    Judged(JudgeReport),
    /// A batch of chunks was given vectors.
    Embedded(EmbedReport),
}

/// What a run of the reader did, in total.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Totals {
    pub rounds: u64,
    pub chunks: u64,
    pub tool_calls: u64,
    /// Chunks and tool calls of which something was stored.
    pub stored: u64,
    /// New beads whose judgment was stored.
    pub judged: u64,
    /// New beads the judge passed over for their type.
    pub passed_over: u64,
    pub verdicts: u64,
    /// Chunks whose vector was stored.
    pub embedded: u64,
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Of the input tokens of the readers' and the judge's calls, those
    /// read from and written to a provider's prompt cache. Each is known
    /// only if every reply of those calls gave it. An embedding has no such
    /// count: its round neither adds to these nor makes them unknown.
    pub cache_read_tokens: Reported,
    pub cache_write_tokens: Reported,
}

impl Totals {
    fn add(&mut self, round: &Round) {
        self.rounds += 1;
        let none = Reported::NoReply;
        let (calls, input_tokens, output_tokens, cache_read, cache_write) = match round {
            Round::Read(report) => {
                self.chunks += u64::from(report.chunks);
                self.tool_calls += u64::from(report.tool_calls);
                self.stored += u64::from(report.stored);
                (
                    report.calls,
                    report.input_tokens,
                    report.output_tokens,
                    report.cache_read_tokens,
                    report.cache_write_tokens,
                )
            }
            Round::Judged(report) => {
                self.judged += u64::from(report.judged);
                self.passed_over += u64::from(report.passed_over);
                self.verdicts += u64::from(report.verdicts);
                (
                    report.calls,
                    report.input_tokens,
                    report.output_tokens,
                    report.cache_read_tokens,
                    report.cache_write_tokens,
                )
            }
            Round::Embedded(report) => {
                self.embedded += u64::from(report.stored);
                (report.calls, report.input_tokens, 0, none, none)
            }
        };
        self.calls += u64::from(calls);
        self.input_tokens = self.input_tokens.saturating_add(input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(output_tokens);
        self.cache_read_tokens.add(cache_read);
        self.cache_write_tokens.add(cache_write);
    }

    /// A run's totals as a log line.
    pub fn describe(&self) -> serde_json::Value {
        json!({
            "rounds": self.rounds,
            "chunks": self.chunks,
            "tool_calls": self.tool_calls,
            "stored": self.stored,
            "judged": self.judged,
            "passed_over": self.passed_over,
            "verdicts": self.verdicts,
            "embedded": self.embedded,
            "calls": self.calls,
            "input_tokens": self.input_tokens,
            "output_tokens": self.output_tokens,
            "cache_read_tokens": self.cache_read_tokens.known(),
            "cache_write_tokens": self.cache_write_tokens.known(),
        })
    }
}

impl Round {
    fn problem(&self) -> Option<&'static str> {
        match self {
            Round::Read(report) => report.problem,
            Round::Judged(report) => report.problem,
            Round::Embedded(report) => report.problem,
        }
    }
}

/// One round as a log line. A cache count is `null` unless every reply
/// the round counted gave it.
pub fn describe(round: &Round) -> serde_json::Value {
    match round {
        Round::Read(report) => json!({"read": {
            "scope": report.scope,
            "chunks": report.chunks,
            "tool_calls": report.tool_calls,
            "stored": report.stored,
            "dropped": report.dropped,
            "calls": report.calls,
            "input_tokens": report.input_tokens,
            "output_tokens": report.output_tokens,
            "cache_read_tokens": report.cache_read_tokens.known(),
            "cache_write_tokens": report.cache_write_tokens.known(),
            "problem": report.problem,
            "reply_faults": report.reply_faults.iter().map(|fault| fault.as_str()).collect::<Vec<_>>(),
            "quotes_dropped": report.quotes_dropped,
        }}),
        Round::Judged(report) => describe_judged(report),
        Round::Embedded(report) => json!({"embedded": {
            "scope": report.scope,
            "chunks": report.chunks,
            "stored": report.stored,
            "dropped": report.dropped,
            "calls": report.calls,
            "input_tokens": report.input_tokens,
            "problem": report.problem,
        }}),
    }
}

/// One read by a judge as a log line.
pub fn describe_judged(report: &JudgeReport) -> serde_json::Value {
    json!({"judged": {
            "workspace": report.workspace,
            "second_read": report.second_read,
            "new_beads": report.new_beads,
            "window_beads": report.window_beads,
            "judged": report.judged,
            "passed_over": report.passed_over,
            "verdicts": report.verdicts,
            "edges": report.edges,
            "chains": report.chains,
            "held": report.held,
            "chains_dropped": report.chains_dropped,
            "groups": report.groups,
            "names": report.names,
            "names_rejected": report.names_rejected,
            "dropped": report.dropped,
            "calls": report.calls,
            "input_tokens": report.input_tokens,
            "output_tokens": report.output_tokens,
            "cache_read_tokens": report.cache_read_tokens.known(),
            "cache_write_tokens": report.cache_write_tokens.known(),
            "problem": report.problem,
            "reply_faults": report.reply_faults.iter().map(|fault| fault.as_str()).collect::<Vec<_>>(),
    }})
}

/// A judge as a log line: its binding, where it sends text, and the
/// settings that decide what one read costs.
pub fn describe_judge(judge: &CompiledJudge) -> serde_json::Value {
    json!({
        "binding": judge.binding.id,
        "model": judge.binding.model,
        "destination": judge.destination,
        "second_read": judge.settings.second_read,
        "max_new_beads": judge.settings.max_new_beads,
        "max_window_beads": judge.settings.max_window_beads,
        "max_window_bytes": judge.settings.max_window_bytes,
        "pass_over_types": judge.settings.pass_over_types,
    })
}

impl Reader {
    /// The readers and the judge `loaded` configures, or `None` if it
    /// configures none of them. Nothing is sent to a model here.
    pub fn open(loaded: &Loaded, engine: Arc<Engine>) -> Result<Option<Self>, Stop> {
        let roots = model_roots(loaded)?;
        let mut lanes = Vec::new();
        let mut add = |work: &dyn Fn(Box<dyn ModelTransport>) -> Work,
                       binding,
                       count: u32|
         -> Result<(), Stop> {
            let rejected = Arc::new(Mutex::new(None));
            for _ in 0..count {
                lanes.push(Lane {
                    work: work(open_transport(loaded, binding, roots.as_ref())?),
                    engine: Arc::clone(&engine),
                    store: open_store(loaded)?,
                    rejected: Arc::clone(&rejected),
                });
            }
            Ok(())
        };
        if let Some(reader) = engine.reader() {
            add(&Work::Chunks, &reader.binding, reader.settings.workers)?;
        }
        if let Some(reader) = engine.tool_reader() {
            add(&Work::ToolCalls, &reader.binding, 1)?;
        }
        if let Some(judge) = engine.judge() {
            add(&Work::Judge, &judge.binding, 1)?;
        }
        if let Some(embedder) = engine.embedder() {
            lanes.push(Lane {
                work: Work::Embed(open_embed_transport(
                    &embedder.binding,
                    roots.as_ref(),
                    Duration::from_millis(embedder.binding.timeout_ms),
                )?),
                engine: Arc::clone(&engine),
                store: open_store(loaded)?,
                rejected: Arc::new(Mutex::new(None)),
            });
        }
        if lanes.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self { engine, lanes }))
    }

    /// The bindings that read and judge, and where they send text.
    pub fn describe(&self) -> serde_json::Value {
        let mut said = serde_json::Map::new();
        if let Some(reader) = self.engine.reader() {
            said.insert(
                "reader".into(),
                json!({
                    "binding": reader.binding.id,
                    "model": reader.binding.model,
                    "destination": reader.destination,
                    "workers": reader.settings.workers,
                }),
            );
        }
        if let Some(reader) = self.engine.tool_reader() {
            said.insert(
                "tool_reader".into(),
                json!({
                    "binding": reader.binding.id,
                    "model": reader.binding.model,
                    "destination": reader.destination,
                }),
            );
        }
        if let Some(judge) = self.engine.judge() {
            said.insert("judge".into(), describe_judge(judge));
        }
        if let Some(embedder) = self.engine.embedder() {
            said.insert(
                "embedder".into(),
                json!({
                    "binding": embedder.binding.id,
                    "model": embedder.binding.model,
                    "destination": embedder.destination,
                    "dimensions": embedder.settings.dimensions,
                }),
            );
        }
        serde_json::Value::Object(said)
    }

    /// Does everything that is due now, every lane at once, and returns
    /// once no lane has anything left to do. `each` is called on this
    /// thread, once for every round, in the order the rounds ended.
    ///
    /// Work that was put off, because its scope gave no consent or a call
    /// failed, is due later and is not waited for, and neither is work
    /// whose binding was turned down. Nor is a bead that waits to be
    /// judged: for a moment after it arrives, so that what arrives with it
    /// is judged with it. A bead that waits for a model to read its chunk
    /// is judged once that chunk is read, in the same run.
    pub fn drain(&mut self, mut each: impl FnMut(&Round)) -> Result<Totals, Stop> {
        let idle = Idle::new(self.lanes.len());
        let (sent, rounds) = mpsc::channel::<Round>();
        let mut totals = Totals::default();
        let ended = std::thread::scope(|scope| {
            let lanes: Vec<_> = self
                .lanes
                .iter_mut()
                .map(|lane| {
                    let (idle, sent) = (&idle, sent.clone());
                    scope.spawn(move || lane.drain(idle, &sent))
                })
                .collect();
            drop(sent);
            // Ends once every lane has stopped and dropped its sender.
            for round in rounds {
                totals.add(&round);
                each(&round);
            }
            let mut first = Ok(());
            for lane in lanes {
                let ended = lane
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                if first.is_ok() {
                    first = ended;
                }
            }
            first
        });
        ended?;
        Ok(totals)
    }

    /// Works until `stop` is signalled or its sender is dropped, every
    /// lane on a thread of its own, looking again every second while
    /// nothing is due. A store that cannot be reached is waited for, not
    /// given up on. Returns once every lane has finished the round it was
    /// on.
    pub fn run(mut self, stop: &Receiver<()>) {
        let stopping = Stopping::default();
        std::thread::scope(|scope| {
            for lane in &mut self.lanes {
                let stopping = &stopping;
                scope.spawn(move || lane.run(stopping));
            }
            // Nothing is ever sent: the sender is dropped to stop.
            let _ = stop.recv();
            stopping.stop();
        });
    }
}

impl Lane {
    /// One round of this lane's kind of work. `None` when none is due.
    ///
    /// Lanes whose binding the provider turned down make no call for a
    /// while, whatever they have queued: the next call would be turned down
    /// too, and would still count against the day's budget.
    fn round(&mut self) -> Result<Option<Round>, EngineError> {
        let now = Instant::now();
        let rejected = || self.rejected.lock().unwrap_or_else(PoisonError::into_inner);
        if rejected().is_some_and(|until| now < until) {
            return Ok(None);
        }
        let did = match &self.work {
            Work::Chunks(transport) => {
                read(self.engine.read_once(&mut self.store, transport.as_ref())?)
            }
            Work::ToolCalls(transport) => read(
                self.engine
                    .read_tool_once(&mut self.store, transport.as_ref())?,
            ),
            Work::Judge(transport) => {
                match self
                    .engine
                    .judge_once(&mut self.store, transport.as_ref())?
                {
                    JudgeRound::Idle => None,
                    JudgeRound::Handled(report) => Some(Round::Judged(report)),
                }
            }
            Work::Embed(transport) => {
                match self
                    .engine
                    .embed_once(&mut self.store, transport.as_ref())?
                {
                    EmbedRound::Idle => None,
                    EmbedRound::Handled(report) => Some(Round::Embedded(report)),
                }
            }
        };
        if did
            .as_ref()
            .and_then(Round::problem)
            .is_some_and(|problem| BINDING_FAULTS.contains(&problem))
        {
            *self.rejected.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(now + REJECTED_WAIT);
        }
        Ok(did)
    }

    /// This lane's part of [`Reader::drain`].
    fn drain(&mut self, idle: &Idle, rounds: &mpsc::Sender<Round>) -> Result<(), EngineError> {
        drain_lane(idle, || self.round(), rounds)
    }

    /// This lane's part of [`Reader::run`].
    fn run(&mut self, stopping: &Stopping) {
        loop {
            let pause = match self.round() {
                Ok(Some(round)) => {
                    report::log(describe(&round));
                    Duration::ZERO
                }
                Ok(None) => IDLE_WAIT,
                Err(EngineError::Store(StoreError::Unavailable(cause))) => {
                    report::log(json!({"reader_store_unavailable": cause}));
                    STORE_WAIT
                }
                Err(e) => {
                    report::log(json!({"reader_error": e.to_string()}));
                    STORE_WAIT
                }
            };
            if stopping.waited(pause) {
                return;
            }
        }
    }
}

/// One lane's part of a drain: rounds until no lane has anything to do,
/// each sent to `rounds`.
fn drain_lane<E>(
    idle: &Idle,
    mut round: impl FnMut() -> Result<Option<Round>, E>,
    rounds: &mpsc::Sender<Round>,
) -> Result<(), E> {
    // A lane that panics ends the drain, or the others would wait for it
    // for good.
    let _ending = GiveUpOnPanic(idle);
    loop {
        let Some(seen) = idle.done_so_far() else {
            // Another lane failed.
            return Ok(());
        };
        match round() {
            Ok(Some(done)) => {
                idle.did_a_round();
                // The receiver stops only once every lane has ended.
                let _ = rounds.send(done);
            }
            Ok(None) => {
                if !idle.wait_for_more(seen) {
                    return Ok(());
                }
            }
            Err(e) => {
                idle.give_up();
                return Err(e);
            }
        }
    }
}

/// When the lanes of a drain are done: when every one of them has found
/// nothing to do since the last round any lane did. A round of one kind
/// can make work of another due, as reading a chunk does for judging its
/// bead, so a lane that found nothing waits while others work, and looks
/// again each time one of them finishes a round.
#[derive(Debug)]
struct Idle {
    state: Mutex<IdleState>,
    changed: Condvar,
}

#[derive(Debug)]
struct IdleState {
    /// Lanes that are working or about to look again.
    working: usize,
    /// Lanes waiting for a round to be done. A round hands them back to
    /// `working` itself, so that the lane that did it cannot find none
    /// working before they have woken.
    waiting: usize,
    /// Rounds done by all lanes so far.
    rounds: u64,
    /// Whether the drain is over.
    done: bool,
}

impl Idle {
    fn new(lanes: usize) -> Self {
        Self {
            state: Mutex::new(IdleState {
                working: lanes,
                waiting: 0,
                rounds: 0,
                done: lanes == 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, IdleState> {
        // The state is counts, consistent between statements, so a lane
        // that panicked while holding it left nothing half done.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Rounds done so far, to tell later whether any was done since.
    /// `None` once the drain is over.
    fn done_so_far(&self) -> Option<u64> {
        let state = self.lock();
        (!state.done).then_some(state.rounds)
    }

    fn did_a_round(&self) {
        self.count_a_round();
        self.changed.notify_all();
    }

    /// What a round changes, before the lanes waiting for one are woken.
    fn count_a_round(&self) {
        let mut state = self.lock();
        state.rounds += 1;
        state.working += state.waiting;
        state.waiting = 0;
    }

    /// Ends the drain, for a lane that failed.
    fn give_up(&self) {
        self.lock().done = true;
        self.changed.notify_all();
    }

    /// Called by a lane that found nothing to do, having seen `seen`
    /// rounds before it looked. `true` when it should look again, because
    /// another lane did a round since; `false` when the drain is over.
    fn wait_for_more(&self, seen: u64) -> bool {
        let mut state = self.lock();
        if state.done {
            return false;
        }
        if state.rounds != seen {
            return true;
        }
        state.working -= 1;
        if state.working == 0 {
            state.done = true;
            self.changed.notify_all();
            return false;
        }
        state.waiting += 1;
        let state = self
            .changed
            .wait_while(state, |state| !state.done && state.rounds == seen)
            .unwrap_or_else(PoisonError::into_inner);
        // Woken by a round, which has already counted this lane as working.
        !state.done
    }
}

/// Ends a drain when the lane that holds it panics.
struct GiveUpOnPanic<'a>(&'a Idle);

impl Drop for GiveUpOnPanic<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.give_up();
        }
    }
}

/// Tells the lanes of [`Reader::run`] to stop.
#[derive(Debug, Default)]
struct Stopping {
    stopped: Mutex<bool>,
    changed: Condvar,
}

impl Stopping {
    fn stop(&self) {
        *self.stopped.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    /// Waits up to `pause`, or not at all if it is zero. `true` once the
    /// lanes are told to stop.
    fn waited(&self, pause: Duration) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(PoisonError::into_inner);
        if *stopped || pause.is_zero() {
            return *stopped;
        }
        let (stopped, _) = self
            .changed
            .wait_timeout_while(stopped, pause, |stopped| !*stopped)
            .unwrap_or_else(PoisonError::into_inner);
        *stopped
    }
}

fn read(round: ReadRound) -> Option<Round> {
    match round {
        ReadRound::Idle => None,
        ReadRound::Handled(report) => Some(Round::Read(report)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A round of nothing in particular.
    fn a_round() -> Round {
        Round::Read(ReadReport::default())
    }

    /// A round of reading whose one call was answered, with what its reply
    /// said of the cache.
    fn a_read(cache_read: Reported, cache_write: Reported) -> Round {
        Round::Read(ReadReport {
            calls: 1,
            input_tokens: 400,
            output_tokens: 60,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            ..ReadReport::default()
        })
    }

    /// The same of a judge's read.
    fn a_judgment(cache_read: Reported, cache_write: Reported) -> Round {
        Round::Judged(JudgeReport {
            calls: 1,
            input_tokens: 900,
            output_tokens: 70,
            cache_read_tokens: cache_read,
            cache_write_tokens: cache_write,
            ..JudgeReport::default()
        })
    }

    #[test]
    fn a_rounds_line_gives_a_cache_count_the_provider_gave_and_null_for_one_it_did_not() {
        for (round, kind) in [
            (a_read as fn(Reported, Reported) -> Round, "read"),
            (a_judgment, "judged"),
        ] {
            // What the provider counted, a zero included: it said none.
            let line = describe(&round(Reported::ByAll(64), Reported::ByAll(0)));
            assert_eq!(line[kind]["cache_read_tokens"], json!(64), "{line}");
            assert_eq!(line[kind]["cache_write_tokens"], json!(0), "{line}");
            let line = describe(&round(Reported::ByAll(0), Reported::ByAll(5)));
            assert_eq!(line[kind]["cache_read_tokens"], json!(0), "{line}");
            assert!(line.to_string().contains(r#""cache_read_tokens":0,"#));

            // A reply that left the count out: not known, which is null and
            // never zero. The key is still there.
            let line = describe(&round(Reported::NotByAll, Reported::NotByAll));
            for count in ["cache_read_tokens", "cache_write_tokens"] {
                assert_eq!(line[kind].get(count), Some(&json!(null)), "{line}");
            }
            assert!(line.to_string().contains(r#""cache_read_tokens":null,"#));
            assert!(line.to_string().contains(r#""cache_write_tokens":null,"#));

            // Each count by itself: a provider that says what it read and
            // never what it wrote.
            let line = describe(&round(Reported::ByAll(0), Reported::NotByAll));
            assert_eq!(line[kind]["cache_read_tokens"], json!(0), "{line}");
            assert_eq!(line[kind]["cache_write_tokens"], json!(null), "{line}");

            // The other counts are numbers as before.
            assert!(line[kind]["input_tokens"].is_u64(), "{line}");
            assert!(line[kind]["output_tokens"].is_u64(), "{line}");
        }

        // A round that made no call, or whose call got no reply, was told
        // nothing: null, beside token counts of zero.
        let line = describe(&a_round());
        assert_eq!(line["read"]["input_tokens"], json!(0));
        assert_eq!(line["read"]["cache_read_tokens"], json!(null), "{line}");
        assert_eq!(line["read"]["cache_write_tokens"], json!(null), "{line}");
        let line = describe(&Round::Judged(JudgeReport::default()));
        assert_eq!(line["judged"]["cache_read_tokens"], json!(null), "{line}");

        // An embedding has no such count, and its line has no such key.
        let line = describe(&Round::Embedded(EmbedReport::default()));
        assert!(
            line["embedded"].get("cache_read_tokens").is_none(),
            "{line}"
        );
    }

    #[test]
    fn a_runs_totals_give_a_cache_count_only_if_every_reply_gave_it() {
        let totals = |rounds: &[Round]| {
            let mut totals = Totals::default();
            for round in rounds {
                totals.add(round);
            }
            totals.describe()
        };
        let embedded = || {
            Round::Embedded(EmbedReport {
                calls: 1,
                input_tokens: 7,
                ..EmbedReport::default()
            })
        };
        use Reported::{ByAll, NoReply, NotByAll};

        // Nothing was read, so nothing is known.
        let line = totals(&[]);
        assert_eq!(line["cache_read_tokens"], json!(null), "{line}");
        assert_eq!(
            (&line["calls"], &line["input_tokens"]),
            (&json!(0), &json!(0))
        );

        // Every reply gave its count: their sum, zeros and all.
        let line = totals(&[
            a_read(ByAll(0), ByAll(300)),
            a_read(ByAll(300), ByAll(0)),
            a_judgment(ByAll(20), ByAll(0)),
        ]);
        assert_eq!(line["cache_read_tokens"], json!(320), "{line}");
        assert_eq!(line["cache_write_tokens"], json!(300), "{line}");
        assert_eq!(line["input_tokens"], json!(1_700), "{line}");
        let line = totals(&[a_read(ByAll(0), ByAll(0))]);
        assert_eq!(line["cache_read_tokens"], json!(0), "{line}");
        assert!(line.to_string().contains(r#""cache_read_tokens":0,"#));

        // A reader whose provider says and a judge whose provider does not:
        // the sum would count some of the calls beside tokens of them all.
        let line = totals(&[a_read(ByAll(300), ByAll(0)), a_judgment(NotByAll, NotByAll)]);
        assert_eq!(line["cache_read_tokens"], json!(null), "{line}");
        assert_eq!(line["cache_write_tokens"], json!(null), "{line}");
        assert!(line.to_string().contains(r#""cache_read_tokens":null,"#));
        // Each count by itself.
        let line = totals(&[a_read(ByAll(300), NotByAll), a_judgment(ByAll(0), ByAll(9))]);
        assert_eq!(line["cache_read_tokens"], json!(300), "{line}");
        assert_eq!(line["cache_write_tokens"], json!(null), "{line}");

        // A round with no reply, as one that was refused its permit or
        // whose call failed, takes nothing from what the others said.
        let line = totals(&[
            a_round(),
            a_read(ByAll(300), ByAll(0)),
            a_read(NoReply, NoReply),
        ]);
        assert_eq!(line["cache_read_tokens"], json!(300), "{line}");
        assert_eq!(line["rounds"], json!(3), "{line}");

        // Nor does an embedding, which has no such count: its tokens are
        // counted and the cache counts are the readers' and the judge's.
        let line = totals(&[embedded(), a_read(ByAll(300), ByAll(0)), embedded()]);
        assert_eq!(line["cache_read_tokens"], json!(300), "{line}");
        assert_eq!(line["input_tokens"], json!(414), "{line}");
        let line = totals(&[embedded()]);
        assert_eq!(line["cache_read_tokens"], json!(null), "{line}");
        assert_eq!(line["calls"], json!(1), "{line}");
    }

    #[test]
    fn a_round_says_how_many_beads_it_passed_over_and_a_run_counts_them() {
        let passed = |passed_over: u32, calls: u32| {
            Round::Judged(JudgeReport {
                new_beads: 3,
                judged: 3 - passed_over,
                passed_over,
                calls,
                problem: (calls == 0).then_some("passed_over"),
                ..JudgeReport::default()
            })
        };
        // A round that read two and passed one over: a count beside what
        // was judged, and no problem.
        let line = describe(&passed(1, 1));
        assert_eq!(
            (&line["judged"]["judged"], &line["judged"]["passed_over"]),
            (&json!(2), &json!(1)),
            "{line}"
        );
        assert_eq!(line["judged"]["problem"], json!(null), "{line}");
        // A round of nothing else made no call, and says why.
        let line = describe(&passed(3, 0));
        assert_eq!(line["judged"]["problem"], json!("passed_over"), "{line}");
        assert_eq!(line["judged"]["calls"], json!(0), "{line}");
        // The key is there when nothing was passed over.
        let line = describe(&Round::Judged(JudgeReport::default()));
        assert_eq!(line["judged"].get("passed_over"), Some(&json!(0)), "{line}");

        let mut totals = Totals::default();
        for round in [passed(1, 1), passed(3, 0), a_round()] {
            totals.add(&round);
        }
        let line = totals.describe();
        assert_eq!(
            (&line["judged"], &line["passed_over"], &line["calls"]),
            (&json!(2), &json!(4), &json!(1)),
            "{line}"
        );
    }

    /// Drains `lanes` as [`Reader::drain`] does, each a function that
    /// says whether it did a round. Returns the rounds done.
    fn drained(
        lanes: Vec<Box<dyn FnMut() -> Result<bool, &'static str> + Send + '_>>,
    ) -> (usize, Result<(), &'static str>) {
        let idle = Idle::new(lanes.len());
        let (sent, rounds) = mpsc::channel();
        let ended = std::thread::scope(|scope| {
            let handles: Vec<_> = lanes
                .into_iter()
                .map(|mut lane| {
                    let (idle, sent) = (&idle, sent.clone());
                    scope.spawn(move || {
                        drain_lane(idle, || lane().map(|did| did.then(a_round)), &sent)
                    })
                })
                .collect();
            drop(sent);
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .find(Result::is_err)
                .unwrap_or(Ok(()))
        });
        (rounds.iter().count(), ended)
    }

    #[test]
    fn a_lane_waits_while_another_works_and_takes_what_that_work_made_due() {
        // Four chunks to read, and a bead to judge for each, due only once
        // its chunk is read: the judge finds nothing at first.
        let done = Mutex::new((0u32, 0u32));
        let reader = || {
            std::thread::sleep(Duration::from_millis(5));
            let mut done = done.lock().unwrap();
            let more = done.0 < 4;
            done.0 += u32::from(more);
            Ok(more)
        };
        let judge = || {
            let mut done = done.lock().unwrap();
            let more = done.1 < done.0;
            done.1 += u32::from(more);
            Ok(more)
        };
        let (rounds, ended) = drained(vec![Box::new(reader), Box::new(judge)]);
        assert_eq!(ended, Ok(()));
        assert_eq!(rounds, 8);
        assert_eq!(done.into_inner().unwrap(), (4, 4));
    }

    #[test]
    fn a_drain_with_nothing_due_ends_at_once() {
        let (rounds, ended) = drained(vec![Box::new(|| Ok(false)), Box::new(|| Ok(false))]);
        assert_eq!((rounds, ended), (0, Ok(())));
    }

    #[test]
    fn a_lane_that_fails_ends_the_drain_for_every_lane() {
        // The other lane would work for ever.
        let busy = || Ok(true);
        let failing = || Err("the store failed");
        let (_, ended) = drained(vec![Box::new(busy), Box::new(failing)]);
        assert_eq!(ended, Err("the store failed"));
    }

    #[test]
    fn a_lane_already_waiting_looks_again_after_the_last_round_of_another() {
        for _ in 0..200 {
            let idle = Idle::new(2);
            std::thread::scope(|scope| {
                let waiter = scope.spawn(|| {
                    let looks_again = idle.wait_for_more(idle.done_so_far().unwrap());
                    // Its recheck finds nothing more.
                    let ends = looks_again && !idle.wait_for_more(idle.done_so_far().unwrap());
                    (looks_again, ends)
                });
                while idle.lock().working != 1 {
                    std::thread::yield_now();
                }
                idle.did_a_round();
                idle.wait_for_more(idle.done_so_far().unwrap());
                assert_eq!(waiter.join().unwrap(), (true, true));
            });
        }
    }

    #[test]
    fn a_lane_woken_after_another_has_looked_again_still_looks_again() {
        let idle = Idle::new(2);
        std::thread::scope(|scope| {
            // The judge found nothing and waits for a round.
            let judge = scope.spawn(|| {
                let looks_again = idle.wait_for_more(0);
                // Its recheck finds nothing more.
                let ends = looks_again && !idle.wait_for_more(idle.done_so_far().unwrap());
                (looks_again, ends)
            });
            while idle.lock().working != 1 {
                std::thread::yield_now();
            }
            // The reader's round makes judge work due. It is counted, and
            // the judge is not woken yet.
            idle.count_a_round();
            let before = {
                let state = idle.lock();
                (state.working, state.done)
            };
            // The reader looks again and finds nothing, before the judge
            // wakes.
            let reader = scope.spawn(|| idle.wait_for_more(1));
            loop {
                let state = idle.lock();
                if (state.working, state.done) != before {
                    break;
                }
                drop(state);
                std::thread::yield_now();
            }
            idle.changed.notify_all();
            assert_eq!(judge.join().unwrap(), (true, true));
            assert!(!reader.join().unwrap());
        });
    }

    #[test]
    fn a_lane_that_panics_ends_the_drain_for_every_lane() {
        let idle = Idle::new(2);
        let (sent, _rounds) = mpsc::channel();
        let panicked = std::thread::scope(|scope| {
            let waiting = {
                let (idle, sent) = (&idle, sent.clone());
                scope.spawn(move || drain_lane(idle, || Ok::<_, ()>(None), &sent))
            };
            let panicking = {
                let (idle, sent) = (&idle, sent.clone());
                scope.spawn(move || {
                    drain_lane(
                        idle,
                        || -> Result<Option<Round>, ()> {
                            std::thread::sleep(Duration::from_millis(20));
                            panic!("a bug")
                        },
                        &sent,
                    )
                })
            };
            assert_eq!(waiting.join().unwrap(), Ok(()));
            panicking.join().is_err()
        });
        assert!(panicked);
    }

    #[test]
    fn a_lane_told_to_stop_stops_waiting() {
        let stopping = Stopping::default();
        assert!(!stopping.waited(Duration::ZERO));
        assert!(!stopping.waited(Duration::from_millis(1)));
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| stopping.waited(Duration::from_secs(60)));
            std::thread::sleep(Duration::from_millis(20));
            stopping.stop();
            assert!(waiting.join().unwrap());
        });
        assert!(stopping.waited(Duration::ZERO));
    }
}
