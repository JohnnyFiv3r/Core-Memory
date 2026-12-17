//! Shared setup for tests that run the engine against PostgreSQL.

#![allow(dead_code, clippy::unwrap_used)]

use std::sync::{Arc, Mutex};

use core_memory_contract::CallId;
use core_memory_contract::{
    AdmissionOutcome, Checkpoint, ChunkId, EventId, Sha256Digest, SourceEvent,
};
use core_memory_core::model::{
    BindingConfig, EmbedRequest, EmbedResponse, EmbedTransport, ModelRequest, ModelResponse,
    ModelTransport, TransportError,
};
use core_memory_core::store::{Change, ExportedEvent, Purpose, Store};
use core_memory_core::{Engine, EngineConfig, ManualClock, ScopeGrants};
use core_memory_store_postgres::testing::TestDb;
use core_memory_store_postgres::{
    CallEvidence, Effective, Evidence, Finding, PostgresStore, Resolution, WorkOwed,
};
use serde_json::json;

pub const T0: i64 = 1_793_000_000_000;

pub const CONFIG: &str = r#"
[vocabulary]
id = "acme.types"
types = [
  { key = "decision", rev = 1 },
  { key = "outcome", rev = 2 },
]

[[profile]]
id = "acme.crm"
rev = 1
source_type = "relational"
source_system = "salesforce"
content = "json"
editable = true
types = ["outcome"]
chunker = { id = "json.whole", rev = 1, max = 4096 }
identifiers = [{ kind = "opportunity", pattern = "006[A-Za-z0-9]{12}" }]

[[profile]]
id = "acme.notes"
rev = 1
source_type = "document"
content = "text"
max_event_bytes = 200
chunker = { id = "text.structural", rev = 1, max = 40 }
"#;

/// A migrated database with workspace `w1`, whose ID key is fixed so IDs
/// are the same on every run, and the active scope `acme`.
pub struct World {
    pub db: TestDb,
    pub store: PostgresStore,
    pub engine: Engine,
    pub clock: Arc<ManualClock>,
}

pub fn engine_with(config: &str, clock: &Arc<ManualClock>) -> Engine {
    let config: EngineConfig = toml::from_str(config).unwrap();
    Engine::new(config, clock.clone()).unwrap()
}

impl World {
    pub fn new() -> Self {
        Self::with_config(CONFIG)
    }

    pub fn with_config(config: &str) -> Self {
        let db = TestDb::create();
        db.connect()
            .batch_execute(
                "INSERT INTO core_memory.workspaces (workspace_id, id_key, created_at)
                 VALUES ('w1', decode(repeat('07', 32), 'hex'), clock_timestamp());
                 INSERT INTO core_memory.workspace_seq (workspace_id, last_seq) VALUES ('w1', 0);
                 SELECT core_memory.enroll_scope('acme', 'w1');",
            )
            .unwrap();
        let clock = Arc::new(ManualClock::at_unix_millis(T0));
        let engine = engine_with(config, &clock);
        let store = db.store();
        Self {
            db,
            store,
            engine,
            clock,
        }
    }

    pub fn admit(&mut self, event: &SourceEvent) -> AdmissionOutcome {
        self.engine
            .admit(&mut self.store, &ScopeGrants::All, event)
            .unwrap()
    }

    pub fn accept(&mut self, event: &SourceEvent) -> (EventId, Vec<ChunkId>) {
        match self.admit(event) {
            AdmissionOutcome::Accepted {
                event_id,
                chunk_ids,
                ..
            } => (event_id, chunk_ids),
            other => panic!("not accepted: {other:?}"),
        }
    }

    /// Every live event of workspace `w1`, in admission order.
    pub fn export(&mut self) -> Vec<ExportedEvent> {
        events(self.changes())
    }

    /// Every change to workspace `w1`, in `seq` order.
    pub fn changes(&mut self) -> Vec<Change> {
        self.store.export("w1", 0, 10_000, None).unwrap()
    }

    /// One value from a query run as the database owner.
    pub fn count(&self, sql: &str) -> i64 {
        self.db.connect().query_one(sql, &[]).unwrap().get(0)
    }
}

pub fn chat(external_id: &str, text: &str) -> SourceEvent {
    chat_in("acme", external_id, text)
}

pub fn chat_in(scope: &str, external_id: &str, text: &str) -> SourceEvent {
    serde_json::from_value(json!({
        "scope": scope,
        "source_ns": "slack/T01",
        "external_id": external_id,
        "profile_id": "core.chat_transcript",
        "occurred_at": {"at": "2026-10-26T14:00:00Z", "precision": "second"},
        "actor": {"id": "U1", "kind": "human", "role": "user"},
        "media_type": "text/plain",
        "content": {"text": text},
        "structure": {"thread": "C1/1"},
        "parser_contract_version": "slack-export/1"
    }))
    .unwrap()
}

pub fn crm(external_id: &str, action: &str, amount: u64) -> SourceEvent {
    serde_json::from_value(json!({
        "scope": "acme",
        "source_ns": "salesforce/prod",
        "external_id": external_id,
        "profile_id": "acme.crm",
        "media_type": "application/json",
        "content": {"json": {"Id": "006AAAAAAAAAAAA", "StageName": action, "Amount": amount}},
        "structure": {"record": {
            "system": "salesforce", "object_type": "Opportunity",
            "object_key": "006AAAAAAAAAAAA", "action": action
        }},
        "parser_contract_version": "sf-cdc/1"
    }))
    .unwrap()
}

pub fn note(external_id: &str, text: &str) -> SourceEvent {
    serde_json::from_value(json!({
        "scope": "acme",
        "source_ns": "notes",
        "external_id": external_id,
        "profile_id": "acme.notes",
        "media_type": "text/plain",
        "content": {"text": text},
        "parser_contract_version": "1"
    }))
    .unwrap()
}

/// One call of a tool by an agent, under the built-in tool-call profile.
pub fn tool_call(
    external_id: &str,
    tool: &str,
    input: serde_json::Value,
    output: &str,
    is_error: Option<bool>,
) -> SourceEvent {
    let mut call = json!({"tool": tool, "input": input, "output": output});
    if let Some(is_error) = is_error {
        call["is_error"] = json!(is_error);
    }
    serde_json::from_value(json!({
        "scope": "acme",
        "source_ns": "agent/session-1",
        "external_id": external_id,
        "profile_id": "core.tool_call",
        "actor": {"id": "agent-1", "kind": "agent", "role": "assistant"},
        "media_type": "application/json",
        "content": {"tool_call": call},
        "parser_contract_version": "agent-log/1"
    }))
    .unwrap()
}

pub fn checkpoint(key: &str, expected: u64, next: u64) -> Checkpoint {
    Checkpoint {
        key: key.into(),
        expected_sequence: expected,
        next_sequence: next,
        hash: Sha256Digest::of(format!("{key}@{next}").as_bytes()),
    }
}

/// The events among `changes`.
pub fn events(changes: Vec<Change>) -> Vec<ExportedEvent> {
    changes
        .into_iter()
        .filter_map(|change| match change {
            Change::Event(event) => Some(*event),
            _ => None,
        })
        .collect()
}

/// What kind of change this is, in a word or two.
pub fn kind_of(change: &Change) -> &'static str {
    match change {
        Change::Event(_) => "event",
        Change::Read { .. } => "read",
        Change::ToolOutcome { .. } => "tool outcome",
        Change::Bead(_) => "bead",
        Change::Edge(_) => "edge",
        Change::Verdict(_) => "verdict",
        Change::NameLink(_) => "name link",
        Change::Erasure { .. } => "erasure",
        Change::Revision { .. } => "revision",
    }
}

/// Runs `call` while a migration holds the schema, and returns what it
/// returned once the migration has gone on to change tables and then
/// rolled back.
///
/// While the call waits it must hold no other lock on the schema's tables.
/// If it did, a migration that changed one of them would wait for the
/// call, the call for the migration, and PostgreSQL would end one of them.
pub fn behind_a_migration<T: Send>(db: &TestDb, what: &str, call: impl FnOnce() -> T + Send) -> T {
    use std::time::{Duration, Instant};

    let mut migrator = db.connect();
    let mut observer = db.connect();
    let mut migration = migrator.transaction().unwrap();
    migration
        .batch_execute("LOCK TABLE core_memory.schema_migrations IN ACCESS EXCLUSIVE MODE")
        .unwrap();
    std::thread::scope(|s| {
        let waiting = s.spawn(call);
        let deadline = Instant::now() + Duration::from_secs(4);
        let pid: i32 = loop {
            let waiter = observer
                .query_opt(
                    "SELECT l.pid FROM pg_locks AS l
                      WHERE NOT l.granted AND l.locktype = 'relation'
                        AND l.relation = 'core_memory.schema_migrations'::regclass
                        AND l.database = (SELECT oid FROM pg_database
                                           WHERE datname = current_database())",
                    &[],
                )
                .unwrap();
            if let Some(row) = waiter {
                break row.get(0);
            }
            assert!(
                !waiting.is_finished(),
                "{what} did not wait for the migration"
            );
            assert!(
                Instant::now() < deadline,
                "{what} never asked for the schema"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        let held: Vec<String> = observer
            .query(
                "SELECT c.relname || ' in ' || l.mode
                   FROM pg_locks AS l JOIN pg_class AS c ON c.oid = l.relation
                  WHERE l.pid = $1 AND l.granted AND l.locktype = 'relation'
                    AND c.relnamespace = 'core_memory'::regnamespace",
                &[&pid],
            )
            .unwrap()
            .iter()
            .map(|row| row.get(0))
            .collect();
        assert!(
            held.is_empty(),
            "{what} waited for the schema holding {held:?}"
        );
        // The migration goes on to change every table. With the call
        // holding one of them, this is where the two would deadlock.
        migration
            .batch_execute(
                "DO $$
                 DECLARE name text;
                 BEGIN
                     FOR name IN SELECT tablename FROM pg_catalog.pg_tables
                                  WHERE schemaname = 'core_memory'
                                    AND tablename <> 'schema_migrations'
                                  ORDER BY tablename
                     LOOP
                         EXECUTE pg_catalog.format(
                             'ALTER TABLE core_memory.%I ADD COLUMN probe integer', name);
                     END LOOP;
                 END $$",
            )
            .unwrap_or_else(|e| panic!("the migration could not go on past {what}: {e}"));
        migration.rollback().unwrap();
        waiting.join().unwrap()
    })
}

/// Everything a host can see of the tables, views and functions of
/// `core_memory` named in `names`: columns, rules, rights and definitions.
pub fn fingerprint(client: &mut postgres::Client, names: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (what, sql) in [
        (
            "column",
            "SELECT c.relname || '.' || a.attname || ' ' ||
                    pg_catalog.format_type(a.atttypid, a.atttypmod) || ' ' || a.attnotnull::text
                    || ' ' || coalesce(a.attstattarget::text, 'default')
               FROM pg_catalog.pg_attribute AS a
               JOIN pg_catalog.pg_class AS c ON c.oid = a.attrelid
              WHERE c.relnamespace = 'core_memory'::regnamespace AND a.attnum > 0
                AND NOT a.attisdropped AND c.relkind IN ('r', 'v') AND c.relname = ANY ($1)",
        ),
        (
            "relation",
            "SELECT c.relname || ' ' || c.relkind::text || ' ' || c.relrowsecurity::text || ' '
                    || coalesce(c.reloptions::text, '') || ' ' || coalesce(c.relacl::text, '')
                    || ' ' || CASE WHEN c.relkind = 'v'
                                   THEN pg_catalog.pg_get_viewdef(c.oid) ELSE '' END
               FROM pg_catalog.pg_class AS c
              WHERE c.relnamespace = 'core_memory'::regnamespace
                AND c.relkind IN ('r', 'v') AND c.relname = ANY ($1)",
        ),
        (
            "constraint",
            "SELECT c.relname || ' ' || k.conname || ' ' || pg_catalog.pg_get_constraintdef(k.oid)
               FROM pg_catalog.pg_constraint AS k
               JOIN pg_catalog.pg_class AS c ON c.oid = k.conrelid
              WHERE c.relnamespace = 'core_memory'::regnamespace AND c.relname = ANY ($1)",
        ),
        (
            "trigger",
            "SELECT c.relname || ' ' || pg_catalog.pg_get_triggerdef(t.oid)
               FROM pg_catalog.pg_trigger AS t
               JOIN pg_catalog.pg_class AS c ON c.oid = t.tgrelid
              WHERE c.relnamespace = 'core_memory'::regnamespace AND NOT t.tgisinternal
                AND c.relname = ANY ($1)",
        ),
        (
            "policy",
            "SELECT p.tablename || ' ' || p.policyname || ' ' || p.roles::text || ' ' || p.cmd
                    || ' ' || coalesce(p.qual, '') || ' ' || coalesce(p.with_check, '')
               FROM pg_catalog.pg_policies AS p
              WHERE p.schemaname = 'core_memory' AND p.tablename = ANY ($1)",
        ),
        (
            "function",
            "SELECT p.proname || ' ' || pg_catalog.pg_get_functiondef(p.oid) || ' '
                    || coalesce(p.proacl::text, '')
               FROM pg_catalog.pg_proc AS p
              WHERE p.pronamespace = 'core_memory'::regnamespace AND p.proname = ANY ($1)",
        ),
    ] {
        for row in client.query(sql, &[&names]).unwrap() {
            out.push(format!("{what} {}", row.get::<_, String>(0)));
        }
    }
    out.sort();
    out
}

/// The header a call carries its ID under in these tests.
pub const ID_HEADER: &str = "x-client-request-id";

/// The end of a worker's process. A test catches it where a restart would
/// find it: it is not a failed assertion.
pub struct Died;

/// Runs what a worker does, up to the point where its process ends.
pub fn dies(work: impl FnOnce()) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(()) => panic!("the worker lived"),
        Err(ended) if ended.is::<Died>() => {}
        Err(failed) => std::panic::resume_unwind(failed),
    }
}

/// A model whose caller dies once its request has been taken in. It keeps
/// what a provider or a gateway would: the ID each request carried under
/// the header its binding names.
#[derive(Debug, Default)]
pub struct TakenIn {
    carried: Mutex<Vec<Option<String>>>,
}

impl TakenIn {
    /// The ID each request it took in carried, in order.
    pub fn carried(&self) -> Vec<Option<String>> {
        self.carried.lock().unwrap().clone()
    }

    fn take(&self, binding: &BindingConfig, call: Option<CallId>) -> ! {
        let carried = binding.request_id(call).map(|(header, id)| {
            assert_eq!(header, ID_HEADER);
            id
        });
        self.carried.lock().unwrap().push(carried);
        std::panic::resume_unwind(Box::new(Died))
    }
}

impl ModelTransport for TakenIn {
    fn send(
        &self,
        binding: &BindingConfig,
        _: &ModelRequest,
        call: Option<CallId>,
    ) -> Result<ModelResponse, TransportError> {
        self.take(binding, call)
    }
}

impl EmbedTransport for TakenIn {
    fn embed(
        &self,
        binding: &BindingConfig,
        _: &EmbedRequest,
        call: Option<CallId>,
    ) -> Result<EmbedResponse, TransportError> {
        self.take(binding, call)
    }
}

/// What holds of a call of any kind once its worker has died with the
/// request taken in, and a new process has started: the call is open, it
/// carried its own ID under the header its binding names, and the engine
/// still owes the `owed` items it was reading. A finding from the model's
/// record is taken, and changes nothing of that work. Returns the call.
pub fn a_dead_call_is_found_and_its_work_stays_owed(
    w: &mut World,
    config: &str,
    model: &TakenIn,
    purpose: Purpose,
    owed: u64,
) -> CallId {
    w.store = w.db.store();
    w.engine = engine_with(config, &w.clock);
    let open = w.store.open_calls("w1", 0, 100).unwrap();
    assert_eq!(open.len(), 1, "{open:?}");
    let call = &open[0];
    assert_eq!(call.purpose, purpose);
    assert_eq!(model.carried(), [Some(call.call_id.to_string())]);
    assert_eq!(call.request_id_header.as_deref(), Some(ID_HEADER));
    assert!(call.held_until > Some(call.permitted_at));
    assert_eq!((call.result, call.input_tokens), (None, None));
    assert_eq!(call.effective, Effective::Unresolved);
    // The engine's clock stands at a day in the past, so by the database's
    // the lease has run out.
    let still_owed = WorkOwed {
        lapsed: owed,
        ..WorkOwed::default()
    };
    assert_eq!(call.work, still_owed);
    let queue = "SELECT string_agg(kind || ' ' || item_id::text || ' ' || state || ' '
                                   || attempts::text || ' ' || leased_until::text, ', '
                                   ORDER BY kind, item_id)
                   FROM core_memory.work";
    let queued = |w: &World| -> String { w.db.connect().query_one(queue, &[]).unwrap().get(0) };
    let before = queued(w);
    let resolved = w
        .store
        .resolve_call(&CallEvidence {
            workspace: "w1",
            call_id: call.call_id,
            purpose,
            binding_rev: call.binding_rev,
            destination: &call.destination,
            attempt: call.attempt,
            finding: Finding::Processed,
            evidence: Evidence::ProviderRecord,
            reference: "request-log:0001",
            actor: "operator@host",
        })
        .unwrap();
    assert_eq!(resolved, Resolution::Resolved);
    assert_eq!(queued(w), before);
    let found = w
        .store
        .call_outcome("w1", call.call_id)
        .unwrap()
        .expect("the call");
    assert_eq!(found.effective, Effective::Found(Finding::Processed));
    assert_eq!(found.work, still_owed);
    assert_eq!(found.reserved_tokens, call.reserved_tokens);
    assert!(w.store.open_calls("w1", 0, 100).unwrap().is_empty());
    call.call_id
}

/// The SQL the guide gives under the marker `<!-- tested: name -->`, so
/// that a test runs what a reader of the guide would copy.
pub fn documented_sql(name: &str) -> &'static str {
    const GUIDE: &str = include_str!("../../../../docs/guide.md");
    let marker = format!("<!-- tested: {name} -->\n```sql\n");
    let start = GUIDE
        .find(&marker)
        .unwrap_or_else(|| panic!("the guide has no SQL marked `{name}`"))
        + marker.len();
    let end = GUIDE[start..].find("\n```").expect("the block is closed");
    &GUIDE[start..start + end]
}

/// Gives the event `external_id` the extra field `y` holding serde_json's
/// marker key as an earlier release stored it: `sibling` is the other key
/// beside it, and PostgreSQL's jsonb writes the shorter of the two first.
/// A sibling of 40 `z` puts the marker first, as read back; `a` puts it
/// second. Only the owner, with the trigger off, can do this.
pub fn plant_reserved_key(db: &TestDb, external_id: &str, sibling: &str) {
    let extra = json!({"y": {sibling: 1, core_memory_contract::json::RESERVED_KEY: "x"}});
    let mut client = db.connect();
    client
        .batch_execute("ALTER TABLE core_memory.events DISABLE TRIGGER events_only_erase")
        .unwrap();
    let changed = client
        .execute(
            "UPDATE core_memory.events SET info = jsonb_set(info, '{extra}', $1::text::jsonb)
              WHERE external_id = $2",
            &[&extra.to_string(), &external_id],
        )
        .unwrap();
    assert_eq!(changed, 1, "no event {external_id}");
    client
        .batch_execute("ALTER TABLE core_memory.events ENABLE TRIGGER events_only_erase")
        .unwrap();
}
