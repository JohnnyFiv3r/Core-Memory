//! What a reader of the store can tell of one memory: whether a model read
//! its text, which comparisons a judge made and what it said of each, and
//! what is still owed. A made-up booking history, a stand-in reader and
//! judge, and a role of the host's that may read some scopes and not
//! others, running the queries the guide gives.
//!
//! The story: someone asks for a trip to be saved for eight. In another
//! session a supplier had said it takes six to a booking. Days later, too
//! far off for a judge to be shown the two together, a traveller cannot
//! resume the trip, and another says the same. The supplier corrects its
//! limit. One message stands alone, months before.

#![cfg(feature = "postgres-tests")]
#![allow(clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use common::{CONFIG, World, chat, crm, documented_sql, engine_with, tool_call};
use core_memory_contract::{
    AdmissionOutcome, BeadId, EventId, ObjectRef, RecallMatch, RecallMeaning, SourceEvent,
};
use core_memory_core::embed::EmbedRound;
use core_memory_core::model::{
    EmbedRequest, EmbedResponse, FnEmbedTransport, FnTransport, ModelRequest, ModelResponse,
    ModelTransport, TransportError, Usage,
};
use core_memory_core::store::{Nomination, NominationClaim, NominationClaimed};
use core_memory_core::{
    Clock, JudgeReport, JudgeRound, MeaningLeg, ReadRound, RecallQuery, ScopeGrants, Search,
    Sources, Store,
};
use core_memory_store_postgres::testing::TestRole;
use postgres::{Client, NoTls};
use serde_json::{Value, json};
use uuid::Uuid;

const READS: &str = "models.test:8080";
const JUDGES: &str = "judge.test:8080";

const ISOLATED: &str = "The spring offsite is pencilled in for March.";
const LIMIT: &str = "Harbour Stays accepts at most six travellers per booking.";
const HIDDEN: &str = "Internal only: the Harbour Stays contract is under review.";
const DECISION: &str = "Please save the Lisbon trip for eight of us.";
const FAILURE: &str = "I cannot resume the Lisbon trip, it is not in my saved trips.";
const CORRECTION: &str = "Correction: Harbour Stays now accepts up to ten travellers per booking.";
const REPEAT: &str = "Same here, the Lisbon trip will not resume for me either.";
const UNREADABLE: &str = "Fwd: itinerary attached, see the scanned page.";
const NEVER_JUDGED: &str = "Can someone look into this today?";
const PENDING: &str = "Any news on the Lisbon trip?";

/// A reader of chunks, a reader of tool calls and a judge. A judge is
/// shown what lies within six hours of a new memory, so that the story's
/// two days are two windows, and its check waits the day a check waits by
/// default.
fn config() -> String {
    format!(
        r#"{CONFIG}
[reader]
binding = "small"
batch_size = 4
max_attempts = 2
retry_backoff_ms = 1000

[tool_reader]
binding = "small"
max_attempts = 2
retry_backoff_ms = 1000

[judge]
binding = "careful"
debounce_ms = 0
max_attempts = 2
retry_backoff_ms = 1000
max_wait_for_reads_ms = 60000
window_ms = 21600000
max_check_later_beads = 2

[[binding]]
id = "small"
provider = "stand-in"
endpoint = "http://Models.Test:8080/v1"
model = "stand-in-1"
max_output_tokens = 512

[[binding]]
id = "careful"
provider = "stand-in"
endpoint = "http://Judge.Test:8080/v1"
model = "stand-in-2"
max_output_tokens = 2000
"#
    )
}

/// A message of a person, in a session, at a time of the source's own.
fn said(scope: &str, id: &str, at: &str, actor: &str, session: &str, text: &str) -> SourceEvent {
    serde_json::from_value(json!({
        "scope": scope,
        "source_ns": "chat/trips",
        "external_id": id,
        "profile_id": "core.chat_transcript",
        "occurred_at": {"at": at, "precision": "second"},
        "actor": {"id": actor, "kind": "human", "role": "user"},
        "media_type": "text/plain",
        "content": {"text": text},
        "structure": {"session": session},
        "parser_contract_version": "fixture/1"
    }))
    .unwrap()
}

/// One call of a tool by the booking agent, in scope `trip`.
fn called(
    id: &str,
    at: &str,
    tool: &str,
    input: Value,
    output: &str,
    is_error: Option<bool>,
) -> SourceEvent {
    let mut call = json!({"tool": tool, "input": input, "output": output});
    if let Some(is_error) = is_error {
        call["is_error"] = json!(is_error);
    }
    serde_json::from_value(json!({
        "scope": "trip",
        "source_ns": "agent/booker",
        "external_id": id,
        "profile_id": "core.tool_call",
        "occurred_at": {"at": at, "precision": "second"},
        "actor": {"id": "agent-booker", "kind": "agent", "role": "assistant"},
        "media_type": "application/json",
        "content": {"tool_call": call},
        "structure": {"session": "session-a"},
        "parser_contract_version": "fixture/1"
    }))
    .unwrap()
}

fn answer(text: String) -> Result<ModelResponse, TransportError> {
    Ok(ModelResponse {
        text,
        usage: Usage {
            input_tokens: 100,
            output_tokens: 20,
            ..Usage::default()
        },
    })
}

/// The stand-in reader of chunks. It gives the request for the trip a type
/// and says where its place and its action stand, finds no type that fits
/// the supplier's limit, and never answers for the scanned page.
fn reads_chunks(request: &ModelRequest) -> Result<ModelResponse, TransportError> {
    let user: Value = serde_json::from_str(request.user.lines().next().unwrap()).unwrap();
    let mut items = Vec::new();
    for chunk in user["chunks"].as_array().unwrap() {
        let text = chunk["text"].as_str().unwrap();
        let handle = &chunk["chunk"];
        if text == UNREADABLE {
            continue;
        }
        items.push(if text == LIMIT {
            json!({"chunk": handle, "abstain": "no_fit"})
        } else if text == DECISION {
            json!({
                "chunk": handle, "type": "decision",
                "entities": [{"text": "Lisbon", "kind": "place"}],
                "actions": [{"text": "save the Lisbon trip for eight of us"}],
                "outcomes": []
            })
        } else {
            json!({"chunk": handle, "type": "outcome"})
        });
    }
    answer(json!({"items": items}).to_string())
}

/// The stand-in reader of tool calls: what each call did and how it ended.
/// It cannot tell how the question to the supplier ended, and gives
/// nothing that can be stored for the calendar sync.
fn reads_tools(request: &ModelRequest) -> Result<ModelResponse, TransportError> {
    let shown: Value = serde_json::from_str(
        request
            .user
            .split("\n\nYour previous reply")
            .next()
            .unwrap(),
    )
    .unwrap();
    let failed = shown["tool_reported_error"] == true;
    let (action, outcome, status) = match (shown["tool"].as_str().unwrap(), failed) {
        ("ask_supplier", _) => (
            "Asked the supplier desk about the group size",
            "No reply came before the timeout",
            "unknown",
        ),
        ("save_trip", true) => (
            "Tried to save the Lisbon trip for eight",
            "The supplier check refused it: at most six travellers",
            "failed",
        ),
        ("save_trip", false) => (
            "Saved the Lisbon trip for eight",
            "Saved as TRIP-4410",
            "succeeded",
        ),
        ("find_trip", _) => (
            "Looked up the saved trip TRIP-4410",
            "No such trip was found",
            "failed",
        ),
        _ => return answer("not a reply".into()),
    };
    answer(json!({"action": action, "outcome": outcome, "status": status}).to_string())
}

/// What a judge is shown of a memory: a message's text, or what a model
/// wrote that a tool call did.
fn label(memory: &Value) -> &str {
    memory["text"]
        .as_str()
        .or_else(|| memory["action"].as_str())
        .unwrap_or_default()
}

/// What a request shows the judge: the stored memories and the new ones.
fn shown(request: &ModelRequest) -> (Vec<Value>, Vec<Value>) {
    let user: Value = serde_json::from_str(
        request
            .user
            .split("\n\nYour previous reply")
            .next()
            .unwrap(),
    )
    .unwrap();
    let of = |prefix: &str| -> Vec<Value> {
        user["memories"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|memory| {
                memory["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(prefix))
            })
            .cloned()
            .collect()
    };
    (of("B"), of("N"))
}

/// What the stand-in judge says of a new memory and another: the arrows
/// that run from the new one, that it cannot tell, or nothing. Nothing is
/// what a judge says of most pairs, by leaving them out of its reply.
enum Says {
    Arrows(&'static [&'static str]),
    Unsure,
    Nothing,
}

fn says(new: &str, other: &str) -> Says {
    let pair = |a: &str, b: &str| new.contains(a) && other.contains(b);
    if pair("Tried to save", "at most six") {
        // The save was refused because of the limit.
        Says::Arrows(&["cause-by"])
    } else if pair("Tried to save", "Please save") || pair("Saved the Lisbon trip", "Please save") {
        // Either save came of the request.
        Says::Arrows(&["result-of"])
    } else if pair("Looked up the saved trip", "Saved the Lisbon trip") {
        Says::Arrows(&["see"])
    } else if pair("Asked the supplier desk", "Please save") {
        // The unanswered question may or may not have been about this trip.
        Says::Unsure
    } else if pair("Please save", "Internal only") {
        Says::Arrows(&["see"])
    } else if pair("Correction:", "at most six") {
        Says::Arrows(&["repl"])
    } else if pair("Same here", "cannot resume") {
        Says::Arrows(&["confirms"])
    } else if pair("cannot resume", "Tried to save") {
        // Read together when an operator names the two.
        Says::Arrows(&["cause-by"])
    } else if pair("cannot resume", "at most six") {
        Says::Unsure
    } else if pair("moves to Friday", "is on Thursday") {
        // The second, smaller history: one statement that changes two
        // others and is explained by a third.
        Says::Arrows(&["repl"])
    } else if pair("never forty thousand", "budget is forty thousand") {
        Says::Arrows(&["!contradicts"])
    } else if pair("the export is why", "export still takes") {
        Says::Arrows(&["cause-by", "see"])
    } else {
        Says::Nothing
    }
}

/// The stand-in judge. Its check gives again what its first read gave, and
/// finds everything else standing. It never gives a reply that can be
/// stored for the one message nobody will have judged.
fn judges(request: &ModelRequest) -> Result<ModelResponse, TransportError> {
    let (listed, new) = shown(request);
    if new.iter().any(|memory| label(memory) == NEVER_JUDGED) {
        return answer("not a reply".into());
    }
    if request.response_schema["properties"]
        .get("standing")
        .is_some()
    {
        let standing: Vec<Value> = listed
            .iter()
            .map(|memory| {
                let now = match says(label(&new[0]), label(memory)) {
                    Says::Arrows(["repl"]) => "replaced",
                    Says::Arrows(["!contradicts"]) => "disputed",
                    _ => "stands",
                };
                json!({"id": memory["id"], "now": now})
            })
            .collect();
        return answer(json!({"standing": standing}).to_string());
    }
    let mut entries = Vec::new();
    for (place, memory) in new.iter().enumerate() {
        let (mut related, mut unsure) = (Vec::new(), Vec::new());
        for other in listed.iter().chain(&new[..place]) {
            match says(label(memory), label(other)) {
                Says::Arrows(arrows) => related.extend(
                    arrows
                        .iter()
                        .map(|arrow| json!({"to": other["id"], "arrow": arrow})),
                ),
                Says::Unsure => unsure.push(other["id"].clone()),
                Says::Nothing => {}
            }
        }
        entries.push(json!({"id": memory["id"], "related": related, "unsure": unsure}));
    }
    answer(json!({"new": entries, "names": []}).to_string())
}

/// A model that must not be asked.
fn unasked(_: &ModelRequest) -> Result<ModelResponse, TransportError> {
    panic!("a model was called");
}

/// What became of the trip once it was asked for, as the agent's tool
/// calls recorded it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trace {
    /// The supplier's check refused the save.
    Refused,
    /// The save went through, and a later lookup did not find the trip.
    SavedThenLost,
    /// No save was recorded.
    Missing,
}

/// The story as stored, with each bead and event under a name.
struct Story {
    w: World,
    beads: BTreeMap<&'static str, BeadId>,
    events: BTreeMap<&'static str, EventId>,
    trace: Trace,
}

impl Story {
    fn bead(&self, name: &str) -> BeadId {
        self.beads[name]
    }

    /// The name a bead was stored under.
    fn name(&self, bead: Uuid) -> &'static str {
        self.beads
            .iter()
            .find_map(|(name, id)| (id.0 == bead).then_some(*name))
            .unwrap_or_else(|| panic!("{bead} is no bead of the story"))
    }

    /// Admits a message of one chunk.
    fn hears(&mut self, name: &'static str, event: &SourceEvent) {
        let (event_id, chunks) = self.w.accept(event);
        assert_eq!(chunks.len(), 1, "{name}");
        self.events.insert(name, event_id);
        self.beads.insert(name, BeadId(chunks[0].0));
    }

    /// Admits a tool call. Its bead is its event.
    fn records(&mut self, name: &'static str, event: &SourceEvent) {
        let (event_id, _) = self.w.accept(event);
        self.events.insert(name, event_id);
        self.beads.insert(name, BeadId(event_id.0));
    }

    /// Makes every read that is due now.
    fn reads(&mut self) {
        for _ in 0..50 {
            let chunks = self
                .w
                .engine
                .read_once(&mut self.w.store, &FnTransport(reads_chunks))
                .unwrap();
            let tools = self
                .w
                .engine
                .read_tool_once(&mut self.w.store, &FnTransport(reads_tools))
                .unwrap();
            if chunks == ReadRound::Idle && tools == ReadRound::Idle {
                return;
            }
        }
        panic!("the readers never came to rest");
    }

    /// Makes every judge's read and check that is due now.
    fn judges(&mut self) -> Vec<JudgeReport> {
        let mut reports = Vec::new();
        for _ in 0..50 {
            match self
                .w
                .engine
                .judge_once(&mut self.w.store, &FnTransport(judges))
                .unwrap()
            {
                JudgeRound::Handled(report) => reports.push(report),
                JudgeRound::Idle => return reports,
            }
        }
        panic!("the judge never came to rest");
    }

    /// Has the judge read `bead` beside `other`, as an operator may ask.
    fn names(
        &mut self,
        transport: &dyn ModelTransport,
        request: &str,
        bead: &str,
        other: &str,
    ) -> core_memory_core::PairRound {
        let nomination = Nomination {
            workspace: "w1",
            request,
            bead: self.bead(bead),
            other: self.bead(other),
        };
        self.w
            .engine
            .judge_pair(&mut self.w.store, transport, &nomination)
            .unwrap()
    }

    /// A store with the story's scopes and no model: what the engine is
    /// when nothing but a database is configured.
    fn open(trace: Trace) -> Story {
        let w = World::with_config(CONFIG);
        w.db.connect()
            .batch_execute(
                "SELECT core_memory.enroll_scope('trip', 'w1');
                 SELECT core_memory.enroll_scope('supplier', 'w1');
                 SELECT core_memory.enroll_scope('ops', 'w1');",
            )
            .unwrap();
        Story {
            w,
            beads: BTreeMap::new(),
            events: BTreeMap::new(),
            trace,
        }
    }

    /// From here on the store has two readers and a judge, and each scope
    /// allows where they send.
    fn equip(&mut self) {
        self.w.engine = engine_with(&config(), &self.w.clock);
        let mut owner = self.w.db.connect();
        for scope in ["trip", "supplier", "ops"] {
            for destination in [READS, JUDGES] {
                owner
                    .batch_execute(&format!(
                        "SELECT core_memory.grant_destination('{scope}', '{destination}')"
                    ))
                    .unwrap();
            }
        }
    }

    /// The story up to the moment the supplier's correction waits for its
    /// check. `with_ops` adds a message in a scope the host's reader is
    /// never allowed.
    fn told(trace: Trace, with_ops: bool) -> Story {
        // The first message arrives while no model is configured.
        let mut story = Story::open(trace);
        story.hears(
            "isolated",
            &said(
                "trip",
                "m-0",
                "2026-07-01T09:00:00Z",
                "traveler-ana",
                "session-0",
                ISOLATED,
            ),
        );
        assert_eq!(story.count("SELECT count(*) FROM core_memory.work"), 0);
        story.equip();

        // Monday morning: the supplier's limit, in a session of its own.
        story.hears(
            "limit",
            &said(
                "supplier",
                "s-1",
                "2026-10-05T09:00:00Z",
                "supplier-desk",
                "supplier-1",
                LIMIT,
            ),
        );
        if with_ops {
            story.hears(
                "hidden",
                &said(
                    "ops",
                    "o-1",
                    "2026-10-05T09:30:00Z",
                    "ops-lead",
                    "ops-1",
                    HIDDEN,
                ),
            );
        }
        story.reads();
        story.judges();

        // An hour later: the request, and what the agent did about it.
        story.hears(
            "decision",
            &said(
                "trip",
                "m-1",
                "2026-10-05T10:00:00Z",
                "traveler-ana",
                "session-a",
                DECISION,
            ),
        );
        story.records(
            "ask",
            &called(
                "t-1",
                "2026-10-05T10:01:00Z",
                "ask_supplier",
                json!({"supplier": "Harbour Stays", "question": "group size"}),
                "timeout after 30s",
                None,
            ),
        );
        match trace {
            Trace::Refused => story.records(
                "save",
                &called(
                    "t-2",
                    "2026-10-05T10:02:00Z",
                    "save_trip",
                    json!({"trip": "Lisbon", "travellers": 8}),
                    "refused: supplier limit is 6 travellers",
                    Some(true),
                ),
            ),
            Trace::SavedThenLost => {
                story.records(
                    "save",
                    &called(
                        "t-2",
                        "2026-10-05T10:02:00Z",
                        "save_trip",
                        json!({"trip": "Lisbon", "travellers": 8}),
                        "saved as TRIP-4410",
                        Some(false),
                    ),
                );
                story.records(
                    "find",
                    &called(
                        "t-3",
                        "2026-10-05T10:03:00Z",
                        "find_trip",
                        json!({"trip": "TRIP-4410"}),
                        "not found",
                        Some(true),
                    ),
                );
            }
            Trace::Missing => {}
        }
        story.reads();
        story.judges();

        // Thursday, in another session: the trip cannot be resumed. No
        // memory lies within the judge's six hours of it.
        story.hears(
            "failure",
            &said(
                "trip",
                "m-2",
                "2026-10-08T08:00:00Z",
                "traveler-ben",
                "session-b",
                FAILURE,
            ),
        );
        story.reads();
        let alone = story.judges();
        assert_eq!(
            alone
                .iter()
                .map(|r| (r.calls, r.problem))
                .collect::<Vec<_>>(),
            [(0, Some("nothing_to_compare"))]
        );

        // The supplier corrects its limit, and its source says which
        // message it answers.
        let mut correction = said(
            "supplier",
            "s-2",
            "2026-10-08T09:00:00Z",
            "supplier-desk",
            "supplier-2",
            CORRECTION,
        );
        correction.structure.reply_to = Some(ObjectRef {
            source_ns: None,
            external_id: "s-1".into(),
            revision: None,
        });
        story.hears("correction", &correction);
        story.reads();
        let held = story.judges();
        assert_eq!(
            held.iter().map(|r| (r.held, r.chains)).collect::<Vec<_>>(),
            [(1, 0)]
        );

        // A second traveller says the same. An operator names it beside
        // the request before the judge has read it by itself.
        story.hears(
            "repeat",
            &said(
                "trip",
                "m-3",
                "2026-10-08T10:00:00Z",
                "traveler-cho",
                "session-c",
                REPEAT,
            ),
        );
        story.reads();
        let named = story.names(&FnTransport(judges), "reopen-3", "repeat", "decision");
        assert_eq!((named.refused, named.made.len()), (None, 1), "{named:?}");
        story.judges();

        // A page no reader can read and a tool call no reader can sum up:
        // each is tried as often as it may be and set aside.
        story.hears(
            "unreadable",
            &said(
                "trip",
                "m-4",
                "2026-10-08T10:40:00Z",
                "traveler-ana",
                "session-a",
                UNREADABLE,
            ),
        );
        story.records(
            "broken",
            &called(
                "t-9",
                "2026-10-08T10:45:00Z",
                "sync_calendar",
                json!({"trip": "Lisbon"}),
                "\u{fffd}\u{fffd}",
                None,
            ),
        );
        for _ in 0..6 {
            story.reads();
            story.w.clock.advance_millis(1_500);
        }
        // A bead waits a minute for its chunk to be read, and is judged
        // without a type after that.
        story.w.clock.advance_millis(61_000);
        story.judges();

        // A message the judge gives nothing that can be stored for.
        story.hears(
            "never_judged",
            &said(
                "trip",
                "m-5",
                "2026-10-08T10:50:00Z",
                "traveler-ana",
                "session-a",
                NEVER_JUDGED,
            ),
        );
        story.reads();
        for _ in 0..6 {
            story.judges();
            story.w.clock.advance_millis(1_500);
        }
        story
    }

    /// An operator has the failure read beside what might explain it, the
    /// correction's check is made a day on, and one more message arrives
    /// that nothing has processed yet.
    fn finish(&mut self) {
        if self.trace == Trace::Refused {
            let named = self.names(&FnTransport(judges), "reopen-1", "failure", "save");
            assert_eq!((named.refused, named.made.len()), (None, 1), "{named:?}");
        }
        let named = self.names(&FnTransport(judges), "reopen-2", "failure", "limit");
        assert_eq!((named.refused, named.made.len()), (None, 1), "{named:?}");

        self.w.clock.advance_millis(86_400_000);
        let checks = self.judges();
        assert_eq!(
            checks
                .iter()
                .map(|r| (r.second_read, r.chains))
                .collect::<Vec<_>>(),
            [(true, 1)]
        );

        self.hears(
            "pending",
            &said(
                "trip",
                "m-6",
                "2026-10-09T11:00:00Z",
                "traveler-ben",
                "session-b",
                PENDING,
            ),
        );
    }

    fn count(&self, sql: &str) -> i64 {
        self.w.count(sql)
    }
}

/// A role of the host's, signed in as itself, with the grants and policies
/// the guide gives and a record of the host's own of which scopes it may
/// read.
struct Reader {
    role: TestRole,
    client: Client,
}

/// The host's side: its own table of who may read what, and the function
/// its policies ask. The engine knows nothing of either.
const HOST: &str = "
    CREATE SCHEMA IF NOT EXISTS app;
    CREATE TABLE IF NOT EXISTS app.reader_scopes (
        reader name NOT NULL, scope text NOT NULL, PRIMARY KEY (reader, scope));
    CREATE OR REPLACE FUNCTION app.may_read_scope(asked text) RETURNS boolean
    LANGUAGE sql STABLE
    AS $$ SELECT EXISTS (SELECT 1 FROM app.reader_scopes AS s
                          WHERE s.reader = current_user AND s.scope = asked) $$;
    GRANT USAGE ON SCHEMA app TO {role};
    GRANT SELECT ON app.reader_scopes TO {role};";

impl Reader {
    fn new(w: &World, scopes: &[&str]) -> Reader {
        let mut role = TestRole::new(&w.db, "history_reader");
        role.grant(HOST);
        role.grant(&documented_sql("coverage-grants").replace("app_reader", "{role}"));
        let client = Client::connect(&role.url, NoTls).unwrap();
        let mut reader = Reader { role, client };
        for scope in scopes {
            reader.allow(scope);
        }
        reader
    }

    /// The host records that the role may read a scope.
    fn allow(&mut self, scope: &str) {
        self.role.grant(&format!(
            "INSERT INTO app.reader_scopes VALUES ('{{role}}', '{scope}')"
        ));
    }

    /// The host records that it no longer may.
    fn forbid(&mut self, scope: &str) {
        self.role.grant(&format!(
            "DELETE FROM app.reader_scopes WHERE reader = '{{role}}' AND scope = '{scope}'"
        ));
    }

    /// The rows one of the guide's queries gives for a bead.
    fn asks(&mut self, query: &str, bead: BeadId) -> Vec<postgres::Row> {
        self.client
            .query(documented_sql(query), &[&bead.0])
            .unwrap_or_else(|e| panic!("{query}: {e}"))
    }

    /// Why a statement is refused.
    fn refused(&mut self, sql: &str) -> String {
        match self.client.batch_execute(sql) {
            Ok(()) => panic!("`{sql}` was allowed"),
            Err(e) => e
                .as_db_error()
                .map_or(e.to_string(), |d| d.message().to_string()),
        }
    }

    fn count(&mut self, sql: &str) -> i64 {
        self.client.query_one(sql, &[]).unwrap().get(0)
    }

    /// Whether a model read a message's text, and what came of it.
    fn read_of(&mut self, bead: BeadId) -> String {
        let rows = self.asks("coverage-read", bead);
        let [row] = rows.as_slice() else {
            return format!("{} rows", rows.len());
        };
        let mut said: String = row.get("read_state");
        for column in ["type_key", "abstained"] {
            if let Some(value) = row.get::<_, Option<String>>(column) {
                said = format!("{said} {value}");
            }
        }
        said
    }

    /// Whether a model read a tool call, and how it said the call ended.
    fn tool_read_of(&mut self, bead: BeadId) -> String {
        let rows = self.asks("coverage-tool", bead);
        let [row] = rows.as_slice() else {
            return format!("{} rows", rows.len());
        };
        let mut said: String = row.get("read_state");
        if let Some(status) = row.get::<_, Option<String>>("status") {
            said = format!("{said} {status}");
        }
        said
    }

    /// The comparisons stored for a bead, each as `other: part, outcome`.
    fn compared(&mut self, story: &Story, bead: &str) -> Vec<String> {
        self.asks("coverage-comparisons", story.bead(bead))
            .iter()
            .map(|row| {
                let mut said = format!(
                    "{}: {}, {}",
                    story.name(row.get("other_bead")),
                    row.get::<_, String>("compared_as"),
                    row.get::<_, String>("outcome"),
                );
                for column in ["arrow", "note", "request_id"] {
                    if let Some(value) = row.get::<_, Option<String>>(column) {
                        said = format!("{said} {value}");
                    }
                }
                said
            })
            .collect()
    }

    /// What is still owed to a bead.
    fn owed(&mut self, story: &Story, bead: &str) -> Vec<String> {
        let mut owed: Vec<String> = self
            .asks("coverage-owed", story.bead(bead))
            .iter()
            .map(|row| {
                let mut said: String = row.get("owed");
                for column in ["state", "arrow"] {
                    if let Some(value) = row.get::<_, Option<String>>(column) {
                        said = format!("{said} {value}");
                    }
                }
                if let Some(about) = row.get::<_, Option<Uuid>>("about") {
                    said = format!("{said} about {}", story.name(about));
                }
                said
            })
            .collect();
        owed.sort();
        owed
    }

    /// Everything the guide's queries say of every bead of the story the
    /// role may read anything of, and how many rows of each table it sees.
    fn everything(&mut self, story: &Story) -> BTreeMap<String, Vec<String>> {
        let mut all = BTreeMap::new();
        for name in story.beads.keys().copied().filter(|name| *name != "hidden") {
            let bead = story.bead(name);
            let read = if matches!(name, "ask" | "save" | "find" | "broken") {
                self.tool_read_of(bead)
            } else {
                self.read_of(bead)
            };
            all.insert(format!("{name} read"), vec![read]);
            all.insert(format!("{name} compared"), self.compared(story, name));
            all.insert(format!("{name} owed"), self.owed(story, name));
        }
        for table in [
            "beads",
            "events",
            "chunks",
            "chunk_text",
            "chunk_reads",
            "chunk_read_spans",
            "tool_outcomes",
            "verdicts",
            "judge_reads",
            "edges",
            "nominations",
            "pending_chains",
            "work",
            "outbound_calls",
            "bead_state",
            "links",
        ] {
            let rows = self.count(&format!("SELECT count(*) FROM core_memory.{table}"));
            all.insert(format!("rows of {table}"), vec![rows.to_string()]);
        }
        all
    }
}

fn strings(rows: &[&str]) -> Vec<String> {
    rows.iter().map(|row| (*row).to_string()).collect()
}

#[test]
fn with_no_model_configured_nothing_is_queued_and_no_call_is_made() {
    // The engine as it runs with no reader, judge or embedder: a message,
    // a tool call and a record of another system are stored whole.
    let mut w = World::new();
    let (_, chunks) = w.accept(&chat("1", "Stored, and sent nowhere."));
    w.accept(&tool_call(
        "toolu_1",
        "Bash",
        json!({"command": "true"}),
        "ok",
        Some(false),
    ));
    w.accept(&crm("opp-1", "Prospecting", 100));
    assert_eq!(w.count("SELECT count(*) FROM core_memory.events"), 3);

    // Nothing is owed to a model, and none is asked.
    let nobody = FnTransport(unasked);
    assert_eq!(w.count("SELECT count(*) FROM core_memory.work"), 0);
    assert_eq!(
        w.engine.read_once(&mut w.store, &nobody).unwrap(),
        ReadRound::Idle
    );
    assert_eq!(
        w.engine.read_tool_once(&mut w.store, &nobody).unwrap(),
        ReadRound::Idle
    );
    assert_eq!(
        w.engine.judge_once(&mut w.store, &nobody).unwrap(),
        JudgeRound::Idle
    );
    for table in [
        "outbound_calls",
        "chunk_reads",
        "tool_outcomes",
        "judge_reads",
        "verdicts",
    ] {
        assert_eq!(
            w.count(&format!("SELECT count(*) FROM core_memory.{table}")),
            0,
            "{table}"
        );
    }

    // The guide's queries say as much of the message: no read is stored
    // and none is queued, nothing was compared, and nothing is owed.
    let bead = BeadId(chunks[0].0);
    let mut owner = w.db.connect();
    let read = owner
        .query_one(documented_sql("coverage-read"), &[&bead.0])
        .unwrap();
    assert_eq!(read.get::<_, String>("read_state"), "unread");
    for query in ["coverage-comparisons", "coverage-owed", "coverage-spans"] {
        assert!(
            owner
                .query(documented_sql(query), &[&bead.0])
                .unwrap()
                .is_empty(),
            "{query}"
        );
    }
}

#[test]
fn a_reader_is_told_what_was_read_what_was_compared_and_what_is_owed() {
    let mut story = Story::told(Trace::Refused, true);
    let mut reader = Reader::new(&story.w, &["trip", "supplier"]);

    // ---- While the correction waits for its check ----
    //
    // The first read gave it as replacing the limit. Nothing is ended
    // until a check gives that again, and the reader can tell: the pair is
    // held, the statement has one arrow and one check outstanding.
    assert_eq!(
        reader.compared(&story, "correction"),
        strings(&[
            "limit: read as new, held for its check repl awaits_second_read",
            "failure: read as new, no relationship recorded",
            "repeat: shown beside a new memory, no relationship recorded",
            "unreadable: shown beside a new memory, no relationship recorded",
        ])
    );
    assert_eq!(
        reader.owed(&story, "correction"),
        strings(&["held arrow repl about limit", "second_read ready"])
    );
    let current = |reader: &mut Reader, story: &Story, bead: &str| -> bool {
        reader
            .client
            .query_one(
                "SELECT current FROM core_memory.bead_state WHERE bead_id = $1",
                &[&story.bead(bead).0],
            )
            .unwrap()
            .get(0)
    };
    assert!(current(&mut reader, &story, "limit"));

    story.finish();

    // ---- Whether each memory's text was read ----
    for (bead, read) in [
        // Stored before there was a reader: no read, and none queued.
        ("isolated", "unread"),
        // The model's own answer that no type fits. A judgment, kept.
        ("limit", "abstained no_fit"),
        ("decision", "typed decision"),
        ("failure", "typed outcome"),
        ("correction", "typed outcome"),
        ("repeat", "typed outcome"),
        // Tried as often as it may be, and set aside.
        ("unreadable", "failed"),
        ("never_judged", "typed outcome"),
        // Queued, and not read yet.
        ("pending", "pending"),
    ] {
        assert_eq!(reader.read_of(story.bead(bead)), read, "{bead}");
    }
    for (bead, read) in [
        // The model could not tell how the call ended. An answer, kept.
        ("ask", "read unknown"),
        ("save", "read failed"),
        // No reply could be stored for the call.
        ("broken", "failed"),
    ] {
        assert_eq!(reader.tool_read_of(story.bead(bead)), read, "{bead}");
    }
    // A message's bead is not a tool call's, and the query says nothing
    // of it.
    assert_eq!(reader.tool_read_of(story.bead("decision")), "0 rows");

    // What the read of the request found, in the order it stands in the
    // text, as ranges of the chunk and of the event, each leading back to
    // the read that found it.
    let spans = reader.asks("coverage-spans", story.bead("decision"));
    let found: Vec<(String, Option<String>, String, i64, i64)> = spans
        .iter()
        .map(|row| {
            (
                row.get("kind"),
                row.get("entity_kind"),
                row.get("quoted"),
                row.get("event_byte_start"),
                row.get("event_byte_end"),
            )
        })
        .collect();
    let at = |part: &str| -> (i64, i64) {
        let start = DECISION.find(part).unwrap() as i64;
        (start, start + part.len() as i64)
    };
    let (place, action) = (at("Lisbon"), at("save the Lisbon trip for eight of us"));
    assert_eq!(
        found,
        [
            (
                "action".into(),
                None,
                "save the Lisbon trip for eight of us".into(),
                action.0,
                action.1
            ),
            (
                "entity".into(),
                Some("place".into()),
                "Lisbon".into(),
                place.0,
                place.1
            ),
        ]
    );
    let read = &reader.asks("coverage-read", story.bead("decision"))[0];
    assert!(
        spans
            .iter()
            .all(|span| span.get::<_, i64>("read_seq") == read.get::<_, i64>("read_seq"))
    );
    assert_eq!(
        (
            read.get::<_, String>("binding_id"),
            read.get::<_, String>("model"),
            read.get::<_, i32>("prompt_rev") > 0,
        ),
        ("small".into(), "stand-in-1".into(), true)
    );

    // ---- Which comparisons were made ----
    //
    // The request was read as a new memory beside the limit, an hour
    // before it, and the judge related the two in no way. That is a
    // comparison that was made and found nothing, and it is stored. The
    // scope the reader may not read is not in the list.
    assert_eq!(
        reader.compared(&story, "decision"),
        strings(&[
            "limit: read as new, no relationship recorded",
            "ask: read as new, unsure",
            "save: read as new, written result",
            "repeat: named pair, no relationship recorded reopen-3",
        ])
    );
    // The limit was never read as new beside anything the reader may
    // see. It was shown beside the memories that followed it, named by an
    // operator once, and checked once.
    assert_eq!(
        reader.compared(&story, "limit"),
        strings(&[
            "decision: shown beside a new memory, no relationship recorded",
            "ask: shown beside a new memory, no relationship recorded",
            "save: shown beside a new memory, written cause",
            "correction: shown beside a new memory, held for its check repl awaits_second_read",
            "failure: named pair, unsure reopen-2",
            "correction: check, written repl",
        ])
    );
    // The failure had no memory near it when it arrived, so no read was
    // made of it as a new memory, and none is stored. What is stored came
    // later: it was shown beside the memories that followed, an operator
    // named it twice, and the correction's check found it standing.
    assert_eq!(
        reader.compared(&story, "failure"),
        strings(&[
            "correction: shown beside a new memory, no relationship recorded",
            "repeat: shown beside a new memory, written confirms",
            "unreadable: shown beside a new memory, no relationship recorded",
            "save: named pair, written cause reopen-1",
            "limit: named pair, unsure reopen-2",
            "correction: check, stands",
        ])
    );
    // Naming the second traveller's message beside the request did not
    // settle its own read: it was read as new all the same.
    assert_eq!(
        reader.compared(&story, "repeat"),
        strings(&[
            "decision: named pair, no relationship recorded reopen-3",
            "failure: read as new, written confirms",
            "correction: read as new, no relationship recorded",
            "unreadable: shown beside a new memory, no relationship recorded",
            "correction: check, stands",
        ])
    );
    // A message no reader could read was judged all the same, without a
    // type, once its wait was over.
    assert_eq!(
        reader.compared(&story, "unreadable"),
        strings(&[
            "failure: read as new, no relationship recorded",
            "correction: read as new, no relationship recorded",
            "repeat: read as new, no relationship recorded",
            "correction: check, stands",
        ])
    );

    // Four ways of having no comparison, which the rows keep apart from
    // one another and from a comparison that found nothing.
    for (bead, owed) in [
        // Never queued: the store had no judge when it arrived.
        ("isolated", vec![]),
        // Its read failed as often as it may, and waits for an operator.
        ("never_judged", strings(&["judge failed"])),
        // Queued, and not yet read.
        ("pending", strings(&["judge ready"])),
        // A tool call no model could sum up is never shown to a judge.
        ("broken", vec![]),
    ] {
        assert_eq!(
            reader.compared(&story, bead),
            Vec::<String>::new(),
            "{bead}"
        );
        assert_eq!(reader.owed(&story, bead), owed, "{bead}");
    }

    // ---- After the check ----
    //
    // The check gave the replacement again and wrote it. Nothing waits,
    // and the limit is no longer current.
    assert_eq!(reader.owed(&story, "correction"), Vec::<String>::new());
    assert!(!current(&mut reader, &story, "limit"));
    assert!(current(&mut reader, &story, "correction"));

    // ---- What a read is, to this role ----
    //
    // Each comparison leads to its read: which of a statement's two reads
    // it was, under which instructions and model, and when.
    let rows = reader.asks("coverage-comparisons", story.bead("limit"));
    let reads: BTreeSet<Uuid> = rows.iter().map(|row| row.get("call_id")).collect();
    assert_eq!(
        reads.len(),
        4,
        "the first reads of two days, a named pair and a check"
    );
    for row in &rows {
        assert_eq!(row.get::<_, String>("binding_id"), "careful");
        assert_eq!(row.get::<_, String>("model"), "stand-in-2");
        assert!(row.get::<_, i32>("rubric_rev") > 0);
        assert_eq!(
            row.get::<_, i32>("read_no"),
            if row.get::<_, String>("compared_as") == "check" {
                2
            } else {
                1
            }
        );
    }
    // The edge a row wrote is the one of its own read: the first read
    // that held the replacement wrote none, and the check wrote it.
    let edge_of = |part: &str, outcome: &str| -> Option<i64> {
        rows.iter()
            .find(|row| {
                row.get::<_, String>("compared_as") == part
                    && row.get::<_, String>("outcome") == outcome
                    && row.get::<_, Option<String>>("arrow").as_deref() == Some("repl")
            })
            .unwrap()
            .get("edge_seq")
    };
    assert_eq!(
        edge_of("shown beside a new memory", "held for its check"),
        None
    );
    assert!(edge_of("check", "written").is_some());

    // The role is given the facts of a read and not its lists, which name
    // every bead of every scope the judge was shown. It can neither read
    // them nor ask by them.
    for sql in [
        "SELECT new_beads FROM core_memory.judge_reads",
        "SELECT * FROM core_memory.judge_reads",
        "SELECT call_id FROM core_memory.judge_reads WHERE cardinality(window_beads) > 0",
        "SELECT problem FROM core_memory.work",
        "SELECT attempts FROM core_memory.work",
        // Of a receipt it is given the call's ID and the ID of the call it
        // repaired, and nothing of what was sent or to whom.
        "SELECT * FROM core_memory.outbound_calls",
        "SELECT bead_ids FROM core_memory.outbound_calls",
        "SELECT call_id FROM core_memory.outbound_calls WHERE purpose = 'pair_read'",
    ] {
        let message = reader.refused(sql);
        assert!(message.contains("permission denied"), "{sql}: {message}");
    }
    // A read is listed only through a verdict the role may read. The
    // first read of Monday morning compared the limit with the message of
    // the scope it may not read and with nothing else: to this role there
    // was no such read.
    let hidden_reads = story.count(&format!(
        "SELECT count(*) FROM core_memory.judge_reads AS r
          WHERE NOT EXISTS (SELECT 1 FROM core_memory.verdicts AS v
                             WHERE v.call_id = r.call_id
                               AND 'ops' NOT IN (v.earlier_scope, v.later_scope))
            AND new_beads @> ARRAY['{}'::uuid]",
        story.bead("limit").0
    ));
    assert_eq!(hidden_reads, 1);
    assert_eq!(
        reader.count("SELECT count(*) FROM core_memory.judge_reads"),
        story.count("SELECT count(*) FROM core_memory.judge_reads") - hidden_reads
    );
    // Nothing of the other scope reaches it: no bead, no text, no
    // verdict, no edge, no queued work.
    let hidden = story.bead("hidden").0;
    for (what, sql) in [
        (
            "beads",
            "SELECT count(*) FROM core_memory.beads WHERE bead_id = $1",
        ),
        (
            "chunk_text",
            "SELECT count(*) FROM core_memory.chunk_text WHERE chunk_id = $1",
        ),
        (
            "chunks",
            "SELECT count(*) FROM core_memory.chunks WHERE chunk_id = $1",
        ),
        (
            "chunk_reads",
            "SELECT count(*) FROM core_memory.chunk_reads WHERE chunk_id = $1",
        ),
        (
            "verdicts",
            "SELECT count(*) FROM core_memory.verdicts WHERE $1 IN (earlier_bead, later_bead)",
        ),
        (
            "edges",
            "SELECT count(*) FROM core_memory.edges WHERE $1 IN (from_bead, to_bead)",
        ),
        (
            "links",
            "SELECT count(*) FROM core_memory.links WHERE $1 IN (bead_id, other_bead)",
        ),
    ] {
        let seen: i64 = reader.client.query_one(sql, &[&hidden]).unwrap().get(0);
        assert_eq!(seen, 0, "{what}");
        let stored: i64 = story
            .w
            .db
            .connect()
            .query_one(sql, &[&hidden])
            .unwrap()
            .get(0);
        assert!(stored > 0, "{what} holds something of it");
    }

    // ---- Where each memory came from ----
    //
    // Who asked for the trip to be saved and who reported that it could
    // not be resumed, each with the source's own time and session.
    for (bead, scope, external_id, actor, session, at) in [
        (
            "decision",
            "trip",
            "m-1",
            "traveler-ana",
            "session-a",
            "2026-10-05T10:00:00Z",
        ),
        (
            "failure",
            "trip",
            "m-2",
            "traveler-ben",
            "session-b",
            "2026-10-08T08:00:00Z",
        ),
        (
            "limit",
            "supplier",
            "s-1",
            "supplier-desk",
            "supplier-1",
            "2026-10-05T09:00:00Z",
        ),
    ] {
        let rows = reader.asks("coverage-provenance", story.bead(bead));
        let [row] = rows.as_slice() else {
            panic!("{bead}: {} rows", rows.len());
        };
        assert_eq!(row.get::<_, String>("workspace_id"), "w1");
        assert_eq!(row.get::<_, String>("scope"), scope);
        assert_eq!(row.get::<_, String>("source_ns"), "chat/trips");
        assert_eq!(row.get::<_, String>("external_id"), external_id);
        assert_eq!(row.get::<_, Uuid>("event_id"), story.events[bead].0);
        assert_eq!(
            row.get::<_, Option<Uuid>>("chunk_id"),
            Some(story.bead(bead).0)
        );
        assert_eq!(
            row.get::<_, Value>("actor"),
            json!({"id": actor, "kind": "human", "role": "user"})
        );
        assert_eq!(row.get::<_, Value>("structure")["session"], session);
        assert_eq!(row.get::<_, Value>("occurred_at")["at"], at);
        assert_eq!(row.get::<_, String>("time_basis"), "source");
        assert_eq!(
            (
                row.get::<_, i32>("ordinal"),
                row.get::<_, i64>("byte_start")
            ),
            (0, 0)
        );
    }
    let rows = reader.asks("coverage-provenance", story.bead("save"));
    assert_eq!(
        (
            rows[0].get::<_, Value>("actor")["id"].clone(),
            rows[0].get::<_, Option<Uuid>>("chunk_id"),
            rows[0].get::<_, Uuid>("event_id"),
        ),
        (json!("agent-booker"), None, story.bead("save").0)
    );
}

#[test]
fn a_scope_the_reader_may_not_read_changes_nothing_it_is_told() {
    // The same history twice: once with a message in a scope the reader
    // is never allowed, and once without it.
    let mut with = Story::told(Trace::Refused, true);
    with.finish();
    let mut without = Story::told(Trace::Refused, false);
    without.finish();
    let mut reader = Reader::new(&with.w, &["trip", "supplier"]);
    let mut other_reader = Reader::new(&without.w, &["trip", "supplier"]);

    // The judge was shown that message. It compared it with the limit in
    // a read of their own and with everything said that morning, and
    // related the request to it.
    let hidden = with.bead("hidden").0;
    let stored = |sql: &str| -> i64 {
        with.w
            .db
            .connect()
            .query_one(sql, &[&hidden])
            .unwrap()
            .get(0)
    };
    assert_eq!(
        stored("SELECT count(*) FROM core_memory.verdicts WHERE $1 IN (earlier_bead, later_bead)"),
        4
    );
    assert_eq!(
        stored("SELECT count(*) FROM core_memory.edges WHERE $1 IN (from_bead, to_bead)"),
        1
    );
    assert_eq!(
        stored(
            "SELECT count(*) FROM core_memory.judge_reads
              WHERE new_beads @> ARRAY[$1::uuid] OR window_beads @> ARRAY[$1::uuid]"
        ),
        2
    );

    // Every answer of the guide's queries, for every bead, and the number
    // of rows the role sees in every table, are the same in both.
    let told = reader.everything(&with);
    assert_eq!(told, other_reader.everything(&without));
    assert_eq!(told["decision compared"].len(), 4);
    assert_eq!(told["rows of judge_reads"], ["8"]);

    // So is what recall answers a caller allowed the same scopes: the
    // same beads in the same order, with the same arrows.
    let recalled = |story: &mut Story| -> Value {
        let answer = story
            .w
            .store
            .recall(&RecallQuery {
                query: "Harbour Stays travellers Lisbon trip".into(),
                scopes: ScopeGrants::Only(["trip", "supplier"].map(String::from).into()),
                limit: 10,
                follow: 2,
                include_ended: false,
                matching: RecallMatch::Any,
                search: Search::Words,
                meaning: MeaningLeg::Without(RecallMeaning::NotAsked),
                sources: Sources::All,
            })
            .unwrap();
        assert!(answer.beads.len() >= 5, "{}", answer.beads.len());
        serde_json::to_value(answer).unwrap()
    };
    assert_eq!(recalled(&mut with), recalled(&mut without));

    // What the role can tell is that something else was written: `seq` is
    // the workspace's counter, and the rows it may read skip numbers where
    // rows it may not read were stored.
    let seqs = |reader: &mut Reader| -> Vec<i64> {
        reader
            .client
            .query("SELECT seq FROM core_memory.beads ORDER BY seq", &[])
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect()
    };
    assert_ne!(seqs(&mut reader), seqs(&mut other_reader));
}

/// A host's own reading of the trace, from rows its reader may see: did
/// the supplier's limit keep the trip from being saved? This is not the
/// engine's. The engine stores what was said, what each tool call came
/// to and what a judge read between them, and concludes nothing.
fn host_concludes(reader: &mut Reader, story: &Story) -> &'static str {
    // The tool calls that came of the request, with how each ended and
    // whether the limit is given as its cause.
    let calls = reader
        .client
        .query(
            "SELECT o.status,
                    EXISTS (SELECT 1 FROM core_memory.edges AS c
                             WHERE c.arrow = 'cause' AND c.from_bead = $2
                               AND c.to_bead = came.to_bead) AS limit_caused_it
               FROM core_memory.edges AS came
               JOIN core_memory.beads AS b ON b.bead_id = came.to_bead AND b.kind = 'tool'
               JOIN LATERAL (SELECT o.status FROM core_memory.tool_outcomes AS o
                              WHERE o.event_id = b.event_id
                              ORDER BY o.seq DESC LIMIT 1) AS o ON true
              WHERE came.arrow = 'result' AND came.from_bead = $1",
            &[&story.bead("decision").0, &story.bead("limit").0],
        )
        .unwrap();
    let of = |status: &str, caused: bool| {
        calls
            .iter()
            .any(|row| row.get::<_, String>(0) == status && row.get::<_, bool>(1) == caused)
    };
    if of("failed", true) {
        "supported"
    } else if of("succeeded", false) || of("succeeded", true) {
        "contradicted"
    } else {
        "unresolved"
    }
}

#[test]
fn the_trace_decides_what_a_host_may_conclude() {
    for (trace, conclusion) in [
        (Trace::Refused, "supported"),
        (Trace::SavedThenLost, "contradicted"),
        (Trace::Missing, "unresolved"),
    ] {
        let mut story = Story::told(trace, true);
        story.finish();
        let mut reader = Reader::new(&story.w, &["trip", "supplier"]);

        // ---- What the engine stored, whatever the trace ----
        //
        // The request and the limit were compared, and nothing was
        // recorded between them. The question nobody answered is kept as
        // one whose end is not known, and the judge could not tell whether
        // it bears on the request. Neither is a no.
        let of_the_request = reader.compared(&story, "decision");
        assert_eq!(
            of_the_request[..2],
            strings(&[
                "limit: read as new, no relationship recorded",
                "ask: read as new, unsure",
            ]),
            "{trace:?}"
        );
        assert_eq!(reader.tool_read_of(story.bead("ask")), "read unknown");

        // ---- What the engine stored of each trace ----
        let of_the_limit = reader.compared(&story, "limit");
        match trace {
            Trace::Refused => {
                // A save that failed, that came of the request, and that
                // the judge gave the limit as the cause of.
                assert_eq!(reader.tool_read_of(story.bead("save")), "read failed");
                assert_eq!(of_the_request[2], "save: read as new, written result");
                assert_eq!(
                    of_the_limit[2],
                    "save: shown beside a new memory, written cause"
                );
            }
            Trace::SavedThenLost => {
                // A save that went through, and a lookup that failed. The
                // limit was compared with both and related to neither.
                assert_eq!(reader.tool_read_of(story.bead("save")), "read succeeded");
                assert_eq!(reader.tool_read_of(story.bead("find")), "read failed");
                assert_eq!(of_the_request[2], "save: read as new, written result");
                assert_eq!(
                    of_the_limit[2..4],
                    strings(&[
                        "save: shown beside a new memory, no relationship recorded",
                        "find: shown beside a new memory, no relationship recorded",
                    ])
                );
                assert_eq!(
                    reader.compared(&story, "find")[3],
                    "save: read as new, written see"
                );
            }
            Trace::Missing => {
                // No save was recorded, so there is none to compare.
                assert!(!story.beads.contains_key("save"));
                assert_eq!(
                    of_the_request[2..],
                    strings(&["repeat: named pair, no relationship recorded reopen-3"])
                );
            }
        }
        // No row anywhere says why the trip cannot be resumed.
        assert_eq!(
            story.count(
                "SELECT count(*) FROM information_schema.columns
                  WHERE table_schema = 'core_memory'
                    AND column_name IN ('explanation', 'hypothesis', 'conclusion')"
            ),
            0
        );

        // ---- What a host makes of it ----
        assert_eq!(host_concludes(&mut reader, &story), conclusion, "{trace:?}");
    }
}

#[test]
fn arrows_that_wait_are_counted_apart_from_the_check_they_share() {
    // A smaller history: three statements, and a fourth that changes one,
    // disputes another and is explained by the third.
    let mut story = Story::open(Trace::Missing);
    story.equip();
    for (name, id, at, text) in [
        (
            "thursday",
            "a-1",
            "2026-10-05T09:00:00Z",
            "The launch is on Thursday.",
        ),
        (
            "budget",
            "a-2",
            "2026-10-05T09:05:00Z",
            "The budget is forty thousand.",
        ),
        (
            "export",
            "a-3",
            "2026-10-05T09:10:00Z",
            "The export still takes three hours.",
        ),
    ] {
        story.hears(name, &said("trip", id, at, "planner", "session-p", text));
    }
    story.reads();
    story.judges();
    story.hears(
        "moved",
        &said(
            "trip",
            "a-4",
            "2026-10-05T09:30:00Z",
            "planner",
            "session-p",
            "The launch moves to Friday, the budget was never forty thousand, \
             and the export is why.",
        ),
    );
    story.reads();
    let read = story.judges();
    assert_eq!(read.iter().map(|r| r.held).collect::<Vec<_>>(), [2]);

    // Read as the owner of the database: nothing here depends on who asks.
    let mut owner = Reader {
        role: TestRole::new(&story.w.db, "history_owner"),
        client: story.w.db.connect(),
    };

    // Two arrows wait, each with what it is about, and one check will
    // settle both. Counting checks would say one thing is proposed.
    assert_eq!(
        owner.owed(&story, "moved"),
        strings(&[
            "held arrow !contradicts about budget",
            "held arrow repl about thursday",
            "second_read ready",
        ])
    );
    // Two memories took two arrows in one read. Each is a row, and both
    // are one comparison.
    let rows = owner.asks("coverage-comparisons", story.bead("moved"));
    let mut said = owner.compared(&story, "moved");
    said.sort();
    assert_eq!(
        said,
        strings(&[
            "budget: read as new, held for its check !contradicts awaits_second_read",
            "export: read as new, written cause",
            "export: read as new, written see",
            "thursday: read as new, held for its check repl awaits_second_read",
        ])
    );
    let comparisons: BTreeSet<(Uuid, Uuid)> = rows
        .iter()
        .map(|row| (row.get("call_id"), row.get("other_bead")))
        .collect();
    assert_eq!((rows.len(), comparisons.len()), (4, 3));

    // A day on the one check is made. It gave both arrows again and wrote
    // them, and found the third statement standing.
    story.w.clock.advance_millis(86_400_000);
    let checks = story.judges();
    assert_eq!(checks.iter().map(|r| r.calls).collect::<Vec<_>>(), [1]);
    assert_eq!(owner.owed(&story, "moved"), Vec::<String>::new());
    let mut checked: Vec<String> = owner
        .compared(&story, "moved")
        .into_iter()
        .filter(|row| row.contains(": check, "))
        .collect();
    checked.sort();
    assert_eq!(
        checked,
        strings(&[
            "budget: check, written !contradicts",
            "export: check, stands",
            "thursday: check, written repl",
        ])
    );
}

#[test]
fn a_named_pair_is_known_by_its_request_when_its_reply_had_to_be_repaired() {
    // Two reports of one failure, days apart: no judge's window holds
    // both, so each was settled with nothing to compare.
    let mut story = Story::open(Trace::Missing);
    story.equip();
    for (name, id, at, actor, session, text) in [
        (
            "failure",
            "m-2",
            "2026-10-08T10:00:00Z",
            "traveler-bo",
            "session-b",
            FAILURE,
        ),
        (
            "repeat",
            "m-3",
            "2026-10-12T10:00:00Z",
            "traveler-cy",
            "session-c",
            REPEAT,
        ),
    ] {
        story.hears(name, &said("trip", id, at, actor, session, text));
    }
    story.reads();
    story.judges();
    assert_eq!(story.count("SELECT count(*) FROM core_memory.verdicts"), 0);

    // An operator names the two. The judge's first reply cannot be used,
    // and the one repair of it can.
    let asked = Mutex::new(0u32);
    let stumbles = FnTransport(|request: &ModelRequest| {
        let mut asked = asked.lock().unwrap();
        *asked += 1;
        if *asked == 1 {
            answer("not a reply".into())
        } else {
            judges(request)
        }
    });
    let named = story.names(&stumbles, "reopen-r", "repeat", "failure");
    assert_eq!(
        (named.refused, named.made.len(), named.calls.len()),
        (None, 1, 2),
        "{named:?}"
    );
    assert_eq!(*asked.lock().unwrap(), 2);

    // What the repair said is stored under the repair's call. The request
    // holds the ID of the first call, which stored nothing.
    assert_eq!(
        story.count(
            "SELECT count(*) FROM core_memory.verdicts AS v
               JOIN core_memory.outbound_calls AS o USING (call_id)
               JOIN core_memory.nominations AS n ON n.call_id = o.repairs
              WHERE n.request_id = 'reopen-r'"
        ),
        1
    );
    assert_eq!(
        story.count(
            "SELECT count(*) FROM core_memory.verdicts AS v
               JOIN core_memory.nominations AS n USING (call_id)"
        ),
        0
    );

    // The comparison is a named pair all the same, with its request, to
    // the role and to the owner of the database, from either bead.
    let mut reader = Reader::new(&story.w, &["trip"]);
    let mut owner = Reader {
        role: TestRole::new(&story.w.db, "history_owner"),
        client: story.w.db.connect(),
    };
    for asks in [&mut reader, &mut owner] {
        assert_eq!(
            asks.compared(&story, "repeat"),
            strings(&["failure: named pair, written confirms reopen-r"])
        );
        assert_eq!(
            asks.compared(&story, "failure"),
            strings(&["repeat: named pair, written confirms reopen-r"])
        );
        assert_eq!(asks.owed(&story, "repeat"), Vec::<String>::new());
    }

    // Of the two receipts the role is shown the one whose reply was
    // stored, as its ID and the ID of the call it repaired.
    assert_eq!(
        story.count("SELECT count(*) FROM core_memory.outbound_calls WHERE purpose = 'pair_read'"),
        2
    );
    assert_eq!(
        reader.count("SELECT count(*) FROM core_memory.outbound_calls"),
        1
    );
    assert_eq!(
        reader.count(
            "SELECT count(*) FROM core_memory.outbound_calls AS o
               JOIN core_memory.nominations AS n ON n.call_id = o.repairs"
        ),
        1
    );
}

#[test]
fn a_named_pair_being_read_is_shown_only_to_a_role_that_may_read_both_of_it() {
    // A request in one scope, and a message in a scope the host's reader
    // is not allowed, days before it.
    let mut story = Story::open(Trace::Missing);
    story.equip();
    story.hears(
        "hidden",
        &said(
            "ops",
            "o-1",
            "2026-10-05T09:30:00Z",
            "ops-lead",
            "ops-1",
            HIDDEN,
        ),
    );
    story.hears(
        "decision",
        &said(
            "trip",
            "m-1",
            "2026-10-08T10:00:00Z",
            "traveler-ana",
            "session-a",
            DECISION,
        ),
    );
    story.reads();
    story.judges();
    assert_eq!(story.count("SELECT count(*) FROM core_memory.work"), 0);
    let mut reader = Reader::new(&story.w, &["trip"]);
    let before = reader.everything(&story);

    // An operator names the two, and a worker has taken the read and not
    // finished it. Its work is queued under the scope of the request.
    let now = story.w.clock.now();
    let claim = NominationClaim {
        nomination: Nomination {
            workspace: "w1",
            request: "across",
            bead: story.bead("decision"),
            other: story.bead("hidden"),
        },
        now,
        lease_until: now.plus_millis(60_000),
        max_attempts: 3,
    };
    let claimed = story.w.store.claim_nomination(&claim).unwrap();
    assert!(
        matches!(claimed, NominationClaimed::Leased { .. }),
        "{claimed:?}"
    );
    assert_eq!(
        story.count(
            "SELECT count(*) FROM core_memory.work
              WHERE kind = 'pair_read' AND scope = 'trip' AND state = 'leased'"
        ),
        1
    );
    assert_eq!(
        story.count("SELECT count(*) FROM core_memory.nominations"),
        1
    );

    // The role may read the request and not what it was named with. To it
    // nothing has happened: no request, no work, nothing owed.
    assert_eq!(reader.everything(&story), before);
    assert_eq!(reader.count("SELECT count(*) FROM core_memory.work"), 0);
    assert_eq!(
        reader.count("SELECT count(*) FROM core_memory.nominations"),
        0
    );
    assert_eq!(reader.owed(&story, "decision"), Vec::<String>::new());

    // Given the other scope by the host, it is shown the request and the
    // read that is owed to it, from either bead.
    reader.allow("ops");
    assert_eq!(
        reader.count("SELECT count(*) FROM core_memory.work WHERE kind = 'pair_read'"),
        1
    );
    assert_eq!(
        reader.owed(&story, "decision"),
        strings(&["named pair leased about hidden"])
    );
    assert_eq!(
        reader.owed(&story, "hidden"),
        strings(&["named pair leased about decision"])
    );
    // And no longer, the moment the host takes the scope back.
    reader.forbid("ops");
    assert_eq!(reader.everything(&story), before);
    assert_eq!(reader.count("SELECT count(*) FROM core_memory.work"), 0);
}

/// What the engine has stored for the workspace: every change in order,
/// and where its counter stands.
fn stored(story: &mut Story) -> (String, i64) {
    (
        format!("{:?}", story.w.changes()),
        story.count("SELECT last_seq FROM core_memory.workspace_seq WHERE workspace_id = 'w1'"),
    )
}

#[test]
fn reading_capture_and_sending_are_three_permissions() {
    let mut story = Story::told(Trace::Refused, true);
    story.finish();
    let mut reader = Reader::new(&story.w, &["trip", "supplier"]);
    let told = reader.everything(&story);
    let before = stored(&mut story);

    // ---- Who may read what is stored: the host's to say ----
    //
    // The host takes one scope from the role. At its next query every
    // answer that needs that scope is gone: the supplier's messages, and
    // each comparison one of them was part of.
    reader.forbid("supplier");
    assert_eq!(reader.read_of(story.bead("limit")), "0 rows");
    assert_eq!(
        reader.compared(&story, "decision"),
        strings(&[
            "ask: read as new, unsure",
            "save: read as new, written result",
            "repeat: named pair, no relationship recorded reopen-3",
        ])
    );
    assert_eq!(reader.compared(&story, "limit"), Vec::<String>::new());
    // The engine was not told and wrote nothing: no row, no number of its
    // counter, nothing an export or a reader paging by `seq` would meet.
    assert_eq!(stored(&mut story), before);
    // Given the scope back, the role is told exactly what it was before.
    reader.allow("supplier");
    assert_eq!(reader.everything(&story), told);
    assert_eq!(stored(&mut story), before);

    // ---- Whether text may be sent to a model: the scope's consent ----
    //
    // The scope takes back its consent to the readers' destination. What
    // is stored is as readable as it was.
    assert!(story.w.store.revoke_destination("trip", READS).unwrap());
    assert_eq!(reader.everything(&story), told);
    // Nothing more of the scope is sent there. The message that waits to
    // be read keeps waiting, and no call is made for it.
    let calls = story.count("SELECT count(*) FROM core_memory.outbound_calls");
    let round = story
        .w
        .engine
        .read_once(&mut story.w.store, &FnTransport(unasked))
        .unwrap();
    let ReadRound::Handled(report) = round else {
        panic!("the waiting read was not looked at");
    };
    assert_eq!((report.problem, report.calls), (Some("no_consent"), 0));
    assert_eq!(
        story.count("SELECT count(*) FROM core_memory.outbound_calls"),
        calls
    );
    assert_eq!(reader.read_of(story.bead("pending")), "pending");
    // The withdrawal is the scope's present state. It is no change of the
    // workspace's history: a consumer learns of it by asking, not by
    // reading on.
    assert_eq!(stored(&mut story).0, before.0);
    assert_eq!(
        story.count(
            "SELECT count(*) FROM core_memory.scope_destinations
              WHERE scope = 'trip' AND state = 'revoked'"
        ),
        1
    );

    // ---- Whether more is taken in: the scope's state ----
    //
    // Pausing the scope stops what is admitted to it and not what may be
    // read of what it holds.
    story
        .w
        .db
        .connect()
        .batch_execute("SELECT core_memory.set_scope_state('trip', 'paused')")
        .unwrap();
    let late = said(
        "trip",
        "m-7",
        "2026-10-09T12:00:00Z",
        "traveler-ben",
        "session-b",
        "Hello?",
    );
    assert!(
        matches!(story.w.admit(&late), AdmissionOutcome::Refused { .. }),
        "a paused scope took a message"
    );
    assert_eq!(reader.everything(&story), told);
    assert_eq!(stored(&mut story).0, before.0);
}

#[test]
fn erasing_a_message_takes_what_depended_on_it_and_nothing_else() {
    let mut story = Story::told(Trace::Refused, true);
    story.finish();
    let mut reader = Reader::new(&story.w, &["trip", "supplier"]);
    let before = reader.everything(&story);
    let limit = story.bead("limit").0;
    let stored = |story: &Story, sql: &str| -> i64 {
        story
            .w
            .db
            .connect()
            .query_one(sql, &[&limit])
            .unwrap()
            .get(0)
    };
    let verdicts =
        "SELECT count(*) FROM core_memory.verdicts WHERE $1 IN (earlier_bead, later_bead)";
    let edges = "SELECT count(*) FROM core_memory.edges WHERE $1 IN (from_bead, to_bead)";
    assert_eq!((stored(&story, verdicts), stored(&story, edges)), (7, 2));

    // The supplier's first message is erased.
    story
        .w
        .store
        .erase_event(&story.events["limit"], "supplier_request", "operator@host")
        .unwrap();

    // Its text, what a model read in it and every verdict it was part of
    // are gone, for the owner of the database as for anyone.
    assert_eq!(stored(&story, verdicts), 0);
    for sql in [
        "SELECT count(*) FROM core_memory.chunk_text WHERE chunk_id = $1",
        "SELECT count(*) FROM core_memory.chunk_reads WHERE chunk_id = $1",
    ] {
        assert_eq!(stored(&story, sql), 0, "{sql}");
    }
    // Its edges stay, as two IDs each, and say nothing of what it held.
    assert_eq!(stored(&story, edges), 2);

    // The reader is no longer told that the request was compared with
    // it. That evidence is unavailable now, which is not the same as a
    // comparison that found nothing, and no row says it was.
    assert_eq!(reader.read_of(story.bead("limit")), "0 rows");
    assert_eq!(reader.compared(&story, "limit"), Vec::<String>::new());
    let state = reader.asks("coverage-provenance", story.bead("limit"));
    assert_eq!(
        (
            state[0].get::<_, String>("state"),
            state[0].get::<_, Option<String>>("external_id"),
            state[0].get::<_, Option<Value>>("actor"),
        ),
        ("erased".into(), None, None)
    );
    // Nothing links to it: a link is shown while both of its beads live.
    assert_eq!(
        reader
            .client
            .query_one(
                "SELECT count(*) FROM core_memory.links WHERE $1 IN (bead_id, other_bead)",
                &[&limit]
            )
            .unwrap()
            .get::<_, i64>(0),
        0
    );

    // Everything that did not depend on it reads as it did: each other
    // bead's read, what is owed to it, and every comparison of it but
    // those with the erased message.
    let after = reader.everything(&story);
    for (key, rows) in &before {
        if key.starts_with("limit ") || key.starts_with("rows of ") {
            continue;
        }
        let kept: Vec<String> = rows
            .iter()
            .filter(|row| !row.starts_with("limit: "))
            .cloned()
            .collect();
        assert_eq!(after[key], kept, "{key}");
    }
    assert!(before["decision compared"].len() > after["decision compared"].len());
}

#[test]
fn what_an_erased_statement_replaced_does_not_become_current_again() {
    let mut story = Story::told(Trace::Refused, true);
    story.finish();
    let mut reader = Reader::new(&story.w, &["trip", "supplier"]);
    let state = |reader: &mut Reader, story: &Story| -> (bool, Option<Uuid>) {
        let row = reader
            .client
            .query_one(
                "SELECT current, ended_by FROM core_memory.bead_state WHERE bead_id = $1",
                &[&story.bead("limit").0],
            )
            .unwrap();
        (row.get(0), row.get(1))
    };
    let ended = (false, Some(story.bead("correction").0));
    assert_eq!(state(&mut reader, &story), ended);

    // The correction that replaced the limit is erased. The limit is not
    // current again: the edge that ended it stays, as two IDs.
    story
        .w
        .store
        .erase_event(
            &story.events["correction"],
            "supplier_request",
            "operator@host",
        )
        .unwrap();
    assert_eq!(state(&mut reader, &story), ended);
    // What was said of the two went with the correction, so the reader
    // can no longer see why: only that it ended.
    assert!(
        !reader
            .compared(&story, "limit")
            .iter()
            .any(|row| row.starts_with("correction: "))
    );
}

impl Reader {
    /// A role that also follows the history, with the guide's grants for
    /// that beside the others.
    fn following(w: &World, scopes: &[&str]) -> Reader {
        let mut reader = Reader::new(w, scopes);
        reader
            .role
            .grant(&documented_sql("follow-grants").replace("app_reader", "{role}"));
        reader
    }
}

/// The guide's list of what changed in the workspace after a number: each
/// change's number and the kind of row it is.
fn changes(client: &mut Client, after: i64, limit: i64) -> Vec<(i64, String)> {
    client
        .query(documented_sql("follow-changes"), &[&"w1", &after, &limit])
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// The table a kind of change is read from.
fn table_of(kind: &str) -> &'static str {
    match kind {
        "event" => "events",
        "chunk_read" => "chunk_reads",
        "tool_outcome" => "tool_outcomes",
        "judge_read" => "judge_reads",
        "verdict" => "verdicts",
        "edge" => "edges",
        "group" => "beads",
        "name_link" => "name_links",
        "nomination" => "nominations",
        "revision" => "revisions",
        "erasure" => "erasures",
        other => panic!("a change of a kind the guide does not list: {other}"),
    }
}

#[test]
fn a_role_follows_the_history_of_the_scopes_it_may_read() {
    let mut story = Story::told(Trace::Refused, true);
    story.finish();
    let mut reader = Reader::following(&story.w, &["trip", "supplier"]);
    let mut owner = story.w.db.connect();

    // Page by page, seven changes at a time, from the start. The role
    // acknowledges the last number of each page and asks for what follows.
    let mut followed: Vec<(i64, String)> = Vec::new();
    let mut acknowledged = 0;
    loop {
        let page = changes(&mut reader.client, acknowledged, 7);
        let Some((last, _)) = page.last() else { break };
        assert!(page.len() <= 7 && page[0].0 > acknowledged);
        acknowledged = *last;
        followed.extend(page);
    }
    // In order, each number once, and the same as one read of it all.
    assert!(followed.windows(2).all(|pair| pair[0].0 < pair[1].0));
    assert_eq!(followed, changes(&mut reader.client, 0, 100_000));
    let kinds: BTreeSet<&str> = followed.iter().map(|(_, kind)| kind.as_str()).collect();
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        [
            "chunk_read",
            "edge",
            "event",
            "judge_read",
            "nomination",
            "tool_outcome",
            "verdict"
        ]
    );
    // Every change listed is a row the role can read, by the workspace
    // and the number.
    for (seq, kind) in &followed {
        let sql = format!(
            "SELECT count(*) FROM core_memory.{} WHERE workspace_id = 'w1' AND seq = {seq}",
            table_of(kind)
        );
        assert_eq!(reader.count(&sql), 1, "{kind} {seq}");
    }

    // The database's owner is listed more: what was written for the scope
    // the role may not read, and what joins that scope to the others. The
    // role's list is the owner's with those left out, so its numbers have
    // gaps and it holds nothing the owner does not. Of the two reads that
    // showed the hidden message, the role is listed the one that also
    // compared two beads it may read, as a read and no more: the other
    // compared nothing it may read.
    let everything = changes(&mut owner, 0, 100_000);
    assert!(followed.iter().all(|change| everything.contains(change)));
    let hidden: Vec<&(i64, String)> = everything
        .iter()
        .filter(|change| !followed.contains(change))
        .collect();
    let of = |kind: &str| hidden.iter().filter(|(_, k)| k == kind).count();
    assert_eq!(
        (
            of("event"),
            of("chunk_read"),
            of("judge_read"),
            of("verdict"),
            of("edge"),
            hidden.len()
        ),
        (1, 1, 1, 4, 1, 8)
    );
    assert!(hidden.iter().any(|(seq, _)| *seq < acknowledged));

    // An erasure is a change like another: one row, after everything the
    // role holds. What it removes is not listed any more, and was deleted
    // where it was.
    let limit = story.bead("limit").0;
    let of_the_limit = |client: &mut Client| -> i64 {
        client
            .query_one(
                "SELECT (SELECT count(*) FROM core_memory.verdicts
                          WHERE $1 IN (earlier_bead, later_bead))
                      + (SELECT count(*) FROM core_memory.chunk_reads WHERE chunk_id = $1)
                      + (SELECT count(*) FROM core_memory.chunk_text WHERE chunk_id = $1)",
                &[&limit],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(of_the_limit(&mut reader.client), 8);
    story
        .w
        .store
        .erase_event(&story.events["limit"], "supplier_request", "operator@host")
        .unwrap();
    let after = changes(&mut reader.client, acknowledged, 7);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].1, "erasure");
    assert_eq!(of_the_limit(&mut reader.client), 0);
    let now = changes(&mut reader.client, 0, 100_000);
    let mut gone: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, kind) in followed.iter().filter(|change| !now.contains(change)) {
        *gone.entry(kind.as_str()).or_default() += 1;
    }
    // Gone from the list: the event, what was read in it, and the six
    // verdicts about it that the role could read. Its two edges are still
    // listed, and so is the pair an operator named it in: IDs. The read
    // of that pair is a row still, which this role was shown through the
    // one verdict it gave, and is shown no longer.
    assert_eq!(
        gone.into_iter().collect::<Vec<_>>(),
        [
            ("chunk_read", 1),
            ("event", 1),
            ("judge_read", 1),
            ("verdict", 6)
        ]
    );
    assert_eq!(now.len(), followed.len() + 1 - 9);
    let erased: Uuid = reader
        .client
        .query_one(
            "SELECT event_id FROM core_memory.erasures WHERE workspace_id = 'w1' AND seq = $1",
            &[&after[0].0],
        )
        .unwrap()
        .get(0);
    assert_eq!(erased, story.events["limit"].0);
    // Who asked for the erasure, and why, is the operator's to read.
    assert!(
        reader
            .refused("SELECT reason, actor FROM core_memory.erasures")
            .contains("permission denied")
    );

    // A pause and a consent taken back are not changes of the history.
    // Nothing follows the erasure, and what they changed is read where it
    // is, by a role that is given it.
    story.w.store.revoke_destination("trip", JUDGES).unwrap();
    owner
        .batch_execute("SELECT core_memory.set_scope_state('supplier', 'paused')")
        .unwrap();
    assert!(changes(&mut reader.client, after[0].0, 7).is_empty());
    assert!(changes(&mut owner, after[0].0, 7).is_empty());
    assert_eq!(
        owner
            .query_one(
                "SELECT (SELECT state FROM core_memory.scopes WHERE scope = 'supplier'),
                        (SELECT state FROM core_memory.scope_destinations
                          WHERE scope = 'trip' AND destination = $1)",
                &[&JUDGES],
            )
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .unwrap(),
        ("paused".to_string(), "revoked".to_string())
    );
}

#[test]
fn a_vector_is_read_in_place_by_a_role_given_it_and_goes_with_its_text() {
    const VECTORS: &str = "vectors.test:8080";
    let mut story = Story::open(Trace::Missing);
    story.w.engine = engine_with(
        &format!(
            "{CONFIG}\n[embedder]\nbinding = \"embed\"\nbatch_size = 4\n\n[[binding]]\n\
             id = \"embed\"\nprovider = \"stand-in\"\n\
             endpoint = \"http://Vectors.Test:8080/v1\"\nmodel = \"stand-in-embed-1\"\n"
        ),
        &story.w.clock,
    );
    let mut owner = story.w.db.connect();
    for scope in ["trip", "ops"] {
        owner
            .batch_execute(&format!(
                "SELECT core_memory.grant_destination('{scope}', '{VECTORS}')"
            ))
            .unwrap();
    }
    story.hears(
        "decision",
        &said(
            "trip",
            "m-1",
            "2026-10-05T10:00:00Z",
            "traveler-ana",
            "session-a",
            DECISION,
        ),
    );
    story.hears(
        "hidden",
        &said(
            "ops",
            "o-1",
            "2026-10-05T09:30:00Z",
            "ops-lee",
            "session-o",
            HIDDEN,
        ),
    );
    let embedder = FnEmbedTransport(|request: &EmbedRequest| {
        Ok(EmbedResponse {
            vectors: request
                .inputs
                .iter()
                .map(|text| vec![text.len() as f32, 0.5])
                .collect(),
            input_tokens: 9,
        })
    });
    while let EmbedRound::Handled(report) = story
        .w
        .engine
        .embed_once(&mut story.w.store, &embedder)
        .unwrap()
    {
        assert_eq!(report.problem, None);
    }
    assert_eq!(
        story.count("SELECT count(*) FROM core_memory.chunk_vectors"),
        2
    );

    // The grants for reading and comparing give no vector.
    let mut reader = Reader::new(&story.w, &["trip"]);
    assert!(
        reader
            .refused("SELECT vector FROM core_memory.chunk_vectors")
            .contains("permission denied")
    );
    // Given the guide's grant, the role reads the vectors of the scopes it
    // may read, in place, with what made each.
    reader
        .role
        .grant(&documented_sql("coverage-vectors").replace("app_reader", "{role}"));
    let rows = reader
        .client
        .query(
            "SELECT chunk_id, vector, dimensions, model, input_bytes
               FROM core_memory.chunk_vectors",
            &[],
        )
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, Uuid>(0), story.bead("decision").0);
    assert_eq!(
        (
            rows[0].get::<_, Vec<f32>>(1),
            rows[0].get::<_, i32>(2),
            rows[0].get::<_, String>(3),
            rows[0].get::<_, i64>(4),
        ),
        (
            vec![DECISION.len() as f32, 0.5],
            2,
            "stand-in-embed-1".to_string(),
            DECISION.len() as i64
        )
    );
    // No export carries one.
    assert!(!format!("{:?}", story.w.changes()).contains("vector"));

    // Erasing the message deletes its vector with its text.
    story
        .w
        .store
        .erase_event(
            &story.events["decision"],
            "traveler_request",
            "operator@host",
        )
        .unwrap();
    assert_eq!(
        reader.count("SELECT count(*) FROM core_memory.chunk_vectors"),
        0
    );
    assert_eq!(
        story.count("SELECT count(*) FROM core_memory.chunk_vectors"),
        1
    );
}
